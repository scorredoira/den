//! Completions as you type, from the task's language server: the agent asks
//! it once per word, and while the word grows the menu filters what came back
//! (unless the server said the list was incomplete).

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};

use anyhow::Result;
use gpui_kit::component::input::{CompletionProvider, EditorState, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, Documentation,
    MarkupContent, MarkupKind, Position, Range, TextEdit,
};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use proto::{LspCompletion, LspOp, Request, Response};

use crate::workspace::Workspace;

/// The menu shows at most this many.
const SHOWN: usize = 200;
/// Pause before asking the server to refresh an incomplete completion list.
const INCOMPLETE_REFRESH_DELAY: Duration = Duration::from_millis(80);
/// Cap for cached `completionItem/resolve` answers per editor.
const RESOLVED_CACHE_CAP: usize = 256;

type ResolvedKey = (u64, String, Option<u32>);
type ResolvedValue = (Option<String>, Option<String>);
type ResolvedCache = Rc<RefCell<HashMap<ResolvedKey, ResolvedValue>>>;

pub struct Completions {
    workspace: WeakEntity<Workspace>,
    editor: WeakEntity<EditorState>,
    last: Rc<RefCell<Option<Answer>>>,
    resolved: ResolvedCache,
    in_flight: Rc<RefCell<Option<InFlight>>>,
    refresh_task: Rc<RefCell<Task<()>>>,
    next_flight: Cell<u64>,
}

/// The server's answer (its `list`) for the word at `line`, `start` when it
/// was `prefix`, after `before` on its line.
struct Answer {
    list: u64,
    line: u32,
    start: usize,
    before: String,
    prefix: String,
    items: Vec<LspCompletion>,
    incomplete: bool,
}

/// The latest keystroke waiting on an in-flight completion request.
struct Waiter {
    tx: smol::channel::Sender<Result<CompletionResponse>>,
    prefix: String,
    line: u32,
    column: u32,
}

/// An LSP completion request currently in flight for `(line, start, before)`.
struct InFlight {
    id: u64,
    line: u32,
    start: usize,
    before: String,
    prefix: String,
    waiter: Option<Waiter>,
    _task: Task<()>,
}

impl Completions {
    pub fn new(workspace: WeakEntity<Workspace>, editor: WeakEntity<EditorState>) -> Self {
        Self {
            workspace,
            editor,
            last: Default::default(),
            resolved: Default::default(),
            in_flight: Default::default(),
            refresh_task: Rc::new(RefCell::new(Task::ready(()))),
            next_flight: Cell::new(0),
        }
    }

    fn schedule_incomplete_refresh(
        workspace: WeakEntity<Workspace>,
        editor: WeakEntity<EditorState>,
        last: Rc<RefCell<Option<Answer>>>,
        resolved: ResolvedCache,
        refresh_task: &Rc<RefCell<Task<()>>>,
        target: WordTarget,
        cx: &mut App,
    ) {
        let WordTarget { line, start, before, prefix } = target;
        let task = cx.spawn(async move |cx| {
            cx.background_executor().timer(INCOMPLETE_REFRESH_DELAY).await;
            let (Some(workspace), Some(editor)) = (workspace.upgrade(), editor.upgrade()) else {
                return;
            };
            let current = editor.read_with(cx, |editor, _| {
                if !editor.completion_menu_state().open {
                    return None;
                }
                let offset = editor.cursor();
                let word = word_at(editor.text(), offset);
                if (word.line, word.start, &word.before) != (line, start, &before) || word.prefix != prefix {
                    return None;
                }
                Some((editor.text().to_string(), word.column))
            });
            let Some((text, column)) = current else {
                return;
            };
            let Some((client, root, path)) = workspace.read_with(cx, |ws, _| ws.completion_target(&editor)) else {
                return;
            };
            let request = Request::Lsp { root, path, text, line, column, op: LspOp::Completion };
            let response = client.request(request).await;
            workspace.update(cx, |workspace, cx| workspace.report_lsp(&editor, &response, cx));
            let Ok(Response::Completions { server, list, items, incomplete }) = response else {
                return;
            };
            if server.is_none() {
                return;
            }
            *last.borrow_mut() = Some(Answer {
                list,
                line,
                start,
                before: before.clone(),
                prefix: prefix.clone(),
                items: items.clone(),
                incomplete,
            });
            editor.update(cx, |editor, cx| {
                if !editor.completion_menu_state().open {
                    return;
                }
                let offset = editor.cursor();
                let word = word_at(editor.text(), offset);
                if (word.line, word.start, &word.before) != (line, start, &before) || !word.prefix.starts_with(&prefix) {
                    return;
                }
                let shown = matching(list, &items, &word.prefix, word.line, word.column, &resolved.borrow());
                if same_displayed_items(&editor.completion_menu_state().items, &shown) {
                    return;
                }
                let trigger_start = offset.saturating_sub(word.prefix.len());
                editor.present_completion_items(trigger_start, word.prefix, shown, cx);
            });
        });
        *refresh_task.borrow_mut() = task;
    }
}

impl CompletionProvider for Completions {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let none = || Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        let word = word_at(text, offset);
        let after_trigger = [".", "::", "->"].iter().any(|trigger| word.before.ends_with(trigger));
        if (word.prefix.is_empty() && !after_trigger) || word.prefix.starts_with(|ch: char| ch.is_ascii_digit()) {
            *self.last.borrow_mut() = None;
            *self.in_flight.borrow_mut() = None;
            *self.refresh_task.borrow_mut() = Task::ready(());
            return none();
        }

        // Filter locally whenever we already have a cached answer for this
        // word. For `incomplete: true` lists, show local matches immediately
        // and schedule a single debounced refresh once typing pauses; if no
        // local match survives on an incomplete list, ask the server right away.
        let cached = self.last.borrow().as_ref().and_then(|last| {
            if (last.line, last.start, &last.before) != (word.line, word.start, &word.before)
                || !word.prefix.starts_with(&last.prefix)
            {
                return None;
            }
            let shown = matching(last.list, &last.items, &word.prefix, word.line, word.column, &self.resolved.borrow());
            if last.incomplete && shown.is_empty() && word.prefix != last.prefix {
                return None;
            }
            let needs_refresh = last.incomplete && word.prefix != last.prefix;
            Some((shown, needs_refresh))
        });
        if let Some((shown, needs_refresh)) = cached {
            if needs_refresh {
                Self::schedule_incomplete_refresh(
                    self.workspace.clone(),
                    self.editor.clone(),
                    self.last.clone(),
                    self.resolved.clone(),
                    &self.refresh_task,
                    WordTarget {
                        line: word.line,
                        start: word.start,
                        before: word.before,
                        prefix: word.prefix,
                    },
                    cx,
                );
            } else {
                *self.refresh_task.borrow_mut() = Task::ready(());
            }
            return Task::ready(Ok(CompletionResponse::Array(shown)));
        }

        // Coalesce rapid typing right after `.` (or the first letter of a word)
        // while the initial LSP request for this word is still in flight.
        if let Some(flight) = self.in_flight.borrow_mut().as_mut()
            && (flight.line, flight.start, &flight.before) == (word.line, word.start, &word.before)
            && word.prefix.starts_with(&flight.prefix)
        {
            let (tx, rx) = smol::channel::bounded(1);
            flight.waiter = Some(Waiter { tx, prefix: word.prefix, line: word.line, column: word.column });
            return cx.spawn(async move |_| {
                rx.recv().await.unwrap_or_else(|_| Ok(CompletionResponse::Array(Vec::new())))
            });
        }

        *self.refresh_task.borrow_mut() = Task::ready(());
        let (Some(workspace), Some(editor)) = (self.workspace.upgrade(), self.editor.upgrade()) else {
            return none();
        };
        let Some((client, root, path)) = workspace.read(cx).completion_target(&editor) else {
            return none();
        };
        let request = Request::Lsp {
            root,
            path,
            text: text.to_string(),
            line: word.line,
            column: word.column,
            op: LspOp::Completion,
        };
        let id = self.next_flight.get().wrapping_add(1);
        self.next_flight.set(id);
        let (tx, rx) = smol::channel::bounded(1);

        let last = self.last.clone();
        let resolved = self.resolved.clone();
        let in_flight = self.in_flight.clone();
        let refresh_task = self.refresh_task.clone();
        let weak_workspace = self.workspace.clone();
        let weak_editor = self.editor.clone();
        let req_line = word.line;
        let req_start = word.start;
        let req_before = word.before.clone();
        let req_prefix = word.prefix.clone();

        let task = cx.spawn(async move |cx| {
            let response = client.request(request).await;
            workspace.update(cx, |workspace, cx| workspace.report_lsp(&editor, &response, cx));
            let waiter = {
                let mut slot = in_flight.borrow_mut();
                if slot.as_ref().is_some_and(|flight| flight.id == id) {
                    slot.take().and_then(|flight| flight.waiter)
                } else {
                    None
                }
            };
            let result = match response {
                Ok(Response::Completions { server, list, items, incomplete }) => {
                    let (shown, typed_further) = match waiter.as_ref() {
                        Some(w) => (
                            matching(list, &items, &w.prefix, w.line, w.column, &resolved.borrow()),
                            incomplete && w.prefix != req_prefix,
                        ),
                        None => (Vec::new(), false),
                    };
                    // A missing server isn't a cacheable empty completion list:
                    // typing again must retry and allow the status to recover.
                    if server.is_some() {
                        *last.borrow_mut() = Some(Answer {
                            list,
                            line: req_line,
                            start: req_start,
                            before: req_before.clone(),
                            prefix: req_prefix.clone(),
                            items,
                            incomplete,
                        });
                    }
                    if typed_further && let Some(w) = waiter.as_ref() {
                        let target = WordTarget {
                            line: req_line,
                            start: req_start,
                            before: req_before,
                            prefix: w.prefix.clone(),
                        };
                        cx.update(|cx| {
                            Self::schedule_incomplete_refresh(
                                weak_workspace,
                                weak_editor,
                                last,
                                resolved,
                                &refresh_task,
                                target,
                                cx,
                            );
                        });
                    }
                    Ok(CompletionResponse::Array(shown))
                }
                Ok(_) => Ok(CompletionResponse::Array(Vec::new())),
                Err(err) => Err(err),
            };
            if let Some(waiter) = waiter {
                let _ = waiter.tx.send(result).await;
            }
        });

        *self.in_flight.borrow_mut() = Some(InFlight {
            id,
            line: word.line,
            start: word.start,
            before: word.before,
            prefix: word.prefix.clone(),
            waiter: Some(Waiter { tx, prefix: word.prefix, line: word.line, column: word.column }),
            _task: task,
        });

        cx.spawn(async move |_| rx.recv().await.unwrap_or_else(|_| Ok(CompletionResponse::Array(Vec::new()))))
    }

    fn resolve_completion(&self, item: &CompletionItem, cx: &mut App) -> Task<Result<CompletionItem>> {
        let mut item = item.clone();
        let target = (self.workspace.upgrade(), self.editor.upgrade());
        let (Some(workspace), Some(editor)) = target else {
            return Task::ready(Ok(item));
        };
        let Some((client, root, path)) = workspace.read(cx).completion_target(&editor) else {
            return Task::ready(Ok(item));
        };
        let (list, ix) = {
            let from_item = item
                .data
                .as_ref()
                .and_then(|data| Some((data["list"].as_u64()?, data["item"].as_u64()? as usize)));
            let last = self.last.borrow();
            match (from_item, last.as_ref()) {
                (Some((l, i)), Some(ans)) if ans.list == l && i < ans.items.len() => (l, i),
                (_, Some(ans)) => {
                    let Some(i) = ans
                        .items
                        .iter()
                        .position(|cand| cand.label == item.label && item_kind(cand.kind) == item.kind)
                    else {
                        return Task::ready(Ok(item));
                    };
                    (ans.list, i)
                }
                (Some((l, i)), None) => (l, i),
                (None, None) => return Task::ready(Ok(item)),
            }
        };
        let key = (list, item.label.clone(), kind_code(item.kind));
        if let Some((detail, documentation)) = self.resolved.borrow().get(&key).cloned() {
            item.detail = detail;
            item.documentation = documentation.map(markdown);
            return Task::ready(Ok(item));
        }
        let last = self.last.clone();
        let resolved = self.resolved.clone();
        cx.spawn(async move |cx| {
            let request = Request::LspResolve { root, path, list, item: ix as u32 };
            let response = client.request(request).await;
            workspace.update(cx, |workspace, cx| workspace.report_lsp(&editor, &response, cx));
            if let Response::Resolved { detail, documentation } = response? {
                if let Some(ans) = last.borrow_mut().as_mut()
                    && ans.list == list
                    && let Some(entry) = ans.items.get_mut(ix)
                {
                    entry.detail = detail.clone();
                    entry.documentation = documentation.clone();
                }
                {
                    let mut cache = resolved.borrow_mut();
                    if cache.len() >= RESOLVED_CACHE_CAP {
                        cache.clear();
                    }
                    cache.insert(key, (detail.clone(), documentation.clone()));
                }
                item.detail = detail;
                item.documentation = documentation.map(markdown);
            }
            Ok(item)
        })
    }

    /// One character typed or deleted: the menu follows the word. A paste
    /// closes it.
    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        new_text.chars().count() <= 1 && new_text != "\n"
    }
}

struct WordTarget {
    line: u32,
    start: usize,
    before: String,
    prefix: String,
}

struct WordAt {
    line: u32,
    column: u32,
    start: usize,
    before: String,
    prefix: String,
}

fn word_at(text: &Rope, offset: usize) -> WordAt {
    let position = text.offset_to_position(offset);
    let (line, column) = (position.line, position.character);
    let chars: Vec<char> = text.slice_line(line as usize).chars().take(column as usize).collect();
    let start = chars.len() - chars.iter().rev().take_while(|ch| is_word(**ch)).count();
    let before: String = chars[..start].iter().collect();
    let prefix: String = chars[start..].iter().collect();
    WordAt { line, column, start, before, prefix }
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn item_kind(kind: Option<u32>) -> Option<CompletionItemKind> {
    kind.and_then(|kind| serde_json::from_value(kind.into()).ok())
}

fn kind_code(kind: Option<CompletionItemKind>) -> Option<u32> {
    kind.and_then(|kind| serde_json::to_value(kind).ok()?.as_u64())
        .and_then(|code| u32::try_from(code).ok())
}

fn same_displayed_items(a: &[CompletionItem], b: &[CompletionItem]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.label == y.label
                && x.kind == y.kind
                && x.detail == y.detail
                && x.documentation == y.documentation
                && x.text_edit == y.text_edit
                && x.data == y.data
        })
}

/// Those that match what's typed, best first, as the menu's items: each one
/// replaces from where it starts up to the cursor.
fn matching(
    list: u64,
    items: &[LspCompletion],
    prefix: &str,
    line: u32,
    column: u32,
    resolved: &HashMap<ResolvedKey, ResolvedValue>,
) -> Vec<CompletionItem> {
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(prefix, CaseMatching::Smart, Normalization::Smart);
    let prefix_lower = prefix.to_lowercase();
    let mut buf = Vec::new();
    // Rank like VS Code: exact > case-sensitive prefix > case-insensitive exact
    // > case-insensitive prefix (preserving the server's `sortText` order in
    // each prefix tier so local `b` beats auto-import `BookingScreen`) > fuzzy.
    let mut scored: Vec<(u8, u32, usize, &LspCompletion)> = items
        .iter()
        .enumerate()
        .filter_map(|(ix, item)| {
            if prefix.is_empty() {
                return Some((0, 0, ix, item));
            }
            let filter = &item.filter;
            let tier = if filter == prefix {
                0
            } else if filter.starts_with(prefix) {
                1
            } else {
                let filter_lower = filter.to_lowercase();
                if filter_lower == prefix_lower {
                    2
                } else if filter_lower.starts_with(&prefix_lower) {
                    3
                } else {
                    let score = pattern.score(Utf32Str::new(filter, &mut buf), &mut matcher)?;
                    return Some((4, score, ix, item));
                }
            };
            Some((tier, 0, ix, item))
        })
        .collect();
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| (&a.3.sort, &a.3.label).cmp(&(&b.3.sort, &b.3.label)))
    });
    scored
        .into_iter()
        .take(SHOWN)
        .map(|(_, _, ix, item)| {
            let kind = item_kind(item.kind);
            let (detail, documentation) = if item.detail.is_some() || item.documentation.is_some() {
                (item.detail.clone(), item.documentation.clone())
            } else if let Some((detail, documentation)) = resolved.get(&(list, item.label.clone(), item.kind)) {
                (detail.clone(), documentation.clone())
            } else {
                (None, None)
            };
            CompletionItem {
                label: item.label.clone(),
                kind,
                detail,
                documentation: documentation.map(markdown),
                data: Some(serde_json::json!({ "list": list, "item": ix })),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: Range::new(Position::new(line, item.start.min(column)), Position::new(line, column)),
                    new_text: item.text.clone(),
                })),
                ..Default::default()
            }
        })
        .collect()
}

fn markdown(value: String) -> Documentation {
    Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value })
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, rc::Rc, sync::atomic::{AtomicUsize, Ordering}};

    use anyhow::Result;
    use gpui_kit::component::input::{CompletionProvider, Editor, EditorState, Rope};
    use gpui_kit::{
        App, AppContext as _, Entity, EntityInputHandler as _, IntoElement, ParentElement, Render, Styled, Task,
        VisualTestContext, Window, div, px,
    };
    use lsp_types::{CompletionContext, CompletionItem, CompletionResponse};
    use proto::LspCompletion;

    use super::{ResolvedKey, ResolvedValue, matching};

    fn item(label: &str, sort: &str) -> LspCompletion {
        LspCompletion {
            label: label.into(),
            kind: None,
            detail: None,
            documentation: None,
            text: label.into(),
            start: 4,
            filter: label.into(),
            sort: sort.into(),
        }
    }

    #[test]
    fn best_first_then_by_sort_and_label() {
        let items = [item("save", "11"), item("addTable", "11"), item("MAX_SIZE", "11"), item("getDB", "10")];
        let resolved = HashMap::new();
        let labels = |shown: Vec<CompletionItem>| shown.into_iter().map(|item| item.label).collect::<Vec<_>>();
        assert_eq!(labels(matching(1, &items, "", 0, 4, &resolved)), ["getDB", "MAX_SIZE", "addTable", "save"]);
        assert_eq!(labels(matching(1, &items, "gd", 0, 6, &resolved)), ["getDB"]);
        let shown = matching(7, &items, "sa", 0, 6, &resolved);
        assert_eq!(shown[0].data, Some(serde_json::json!({ "list": 7, "item": 0 })));
    }

    #[test]
    fn exact_and_case_matching_prefix_beat_camel_case_fuzzy() {
        let items = [item("BookingScreen", "16"), item("back", "11"), item("b", "11")];
        let resolved = HashMap::new();
        let labels = |shown: Vec<CompletionItem>| shown.into_iter().map(|item| item.label).collect::<Vec<_>>();
        assert_eq!(labels(matching(1, &items, "b", 0, 5, &resolved)), ["b", "back", "BookingScreen"]);
        assert_eq!(labels(matching(1, &items, "B", 0, 5, &resolved)), ["BookingScreen", "b", "back"]);
    }

    #[test]
    fn matching_preserves_cached_resolved_detail_and_documentation() {
        let items = [item("const", "10"), item("continue", "11")];
        let mut resolved: HashMap<ResolvedKey, ResolvedValue> = HashMap::new();
        resolved.insert((1, "const".into(), None), (Some("keyword".into()), Some("Constant binding".into())));
        let shown = matching(1, &items, "con", 0, 7, &resolved);
        assert_eq!(shown[0].label, "const");
        assert_eq!(shown[0].detail.as_deref(), Some("keyword"));
        assert!(shown[0].documentation.is_some());
        assert_eq!(shown[1].label, "continue");
        assert!(shown[1].detail.is_none());
    }

    #[gpui_kit::test]
    fn cached_keystroke_updates_completion_menu_synchronously_on_first_frame(cx: &mut gpui_kit::TestAppContext) {
        struct SyncProvider {
            resolve_calls: Rc<AtomicUsize>,
        }
        impl CompletionProvider for SyncProvider {
            fn completions(
                &self,
                text: &Rope,
                offset: usize,
                _: CompletionContext,
                _: &mut Window,
                _: &mut App,
            ) -> Task<Result<CompletionResponse>> {
                let prefix = text.slice(0..offset).to_string();
                let all = ["const", "continue", "class"];
                let items = all
                    .into_iter()
                    .filter(|label| label.starts_with(&prefix))
                    .map(|label| CompletionItem { label: label.into(), ..Default::default() })
                    .collect();
                Task::ready(Ok(CompletionResponse::Array(items)))
            }

            fn resolve_completion(&self, item: &CompletionItem, _: &mut App) -> Task<Result<CompletionItem>> {
                self.resolve_calls.fetch_add(1, Ordering::Relaxed);
                let mut item = item.clone();
                item.detail = Some(format!("detail:{}", item.label));
                Task::ready(Ok(item))
            }

            fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
                new_text.chars().count() <= 1 && new_text != "\n"
            }
        }

        struct Harness {
            editor: Entity<EditorState>,
        }
        impl Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui_kit::Context<Self>) -> impl IntoElement {
                div().size_full().child(Editor::new(&self.editor))
            }
        }

        cx.update(gpui_kit::init);
        let resolve_calls = Rc::new(AtomicUsize::new(0));
        let provider = Rc::new(SyncProvider { resolve_calls: resolve_calls.clone() });
        let (harness, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| {
                let mut state = EditorState::new(window, cx).language("typescript");
                state.lsp_mut().completion_provider = Some(provider);
                state.focus(window, cx);
                state
            });
            Harness { editor }
        });
        let editor = harness.read_with(cx, |h, _| h.editor.clone());
        VisualTestContext::update(cx, |window, cx| window.draw(cx).clear(cx));

        // Typing 'c' must populate completions synchronously before any async tick.
        editor.update_in(cx, |state, window, cx| {
            state.replace_text_in_range(Some(0..0), "c", window, cx);
            let menu = state.completion_menu_state();
            assert!(menu.open, "completion menu must open synchronously on ready provider");
            let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, vec!["const", "continue", "class"]);
        });

        // Draw frame 1 + run deferred resolve for "const".
        VisualTestContext::update(cx, |window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert_eq!(resolve_calls.load(Ordering::Relaxed), 1, "selected item resolved once");

        // Typing 'o' must narrow completions synchronously in the same update and
        // preserve "const"'s already-resolved detail without re-resolving it.
        editor.update_in(cx, |state, window, cx| {
            state.replace_text_in_range(Some(1..1), "o", window, cx);
            let menu = state.completion_menu_state();
            assert!(menu.open);
            let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, vec!["const", "continue"]);
        });
        VisualTestContext::update(cx, |window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert_eq!(
            resolve_calls.load(Ordering::Relaxed),
            1,
            "refiltering must carry over resolved detail instead of re-resolving"
        );
    }

    #[gpui_kit::test]
    fn dot_completion_has_final_bounds_on_first_frame(cx: &mut gpui_kit::TestAppContext) {
        struct Harness {
            editor: Entity<EditorState>,
        }
        impl Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui_kit::Context<Self>) -> impl IntoElement {
                div().size_full().child(Editor::new(&self.editor))
            }
        }

        cx.update(gpui_kit::init);
        let (harness, cx) = cx.add_window_view(|window, cx| Harness {
            editor: cx.new(|cx| EditorState::new(window, cx).language("typescript").default_value("        b")),
        });
        let editor = harness.read_with(cx, |h, _| h.editor.clone());
        VisualTestContext::update(cx, |window, cx| window.draw(cx).clear(cx));

        let before_dot = editor.read_with(cx, |e, _| e.range_to_bounds(&(9..9)).unwrap());

        // Type `.` and present completions before the next frame paints, simulating
        // a fast LSP response arriving within the same frame as the keystroke.
        editor.update_in(cx, |state, window, cx| {
            state.replace_text_in_range(Some(9..9), ".", window, cx);
            state.present_completion_items(
                10,
                "",
                vec![
                    CompletionItem { label: "cancelledAt".into(), ..Default::default() },
                    CompletionItem { label: "end".into(), ..Default::default() },
                ],
                cx,
            );
        });

        VisualTestContext::update(cx, |window, cx| window.draw(cx).clear(cx));
        let frame1 = cx.debug_bounds("completion-menu").expect("completion-menu drawn on frame 1");
        let after_dot = editor.read_with(cx, |e, _| e.range_to_bounds(&(10..10)).unwrap());

        VisualTestContext::update(cx, |window, cx| window.draw(cx).clear(cx));
        let frame2 = cx.debug_bounds("completion-menu").expect("completion-menu drawn on frame 2");

        assert!(after_dot.origin.x > before_dot.origin.x, "caret moved right after '.'");
        assert!(
            (frame1.origin.x - (after_dot.origin.x - px(27.))).abs() <= px(0.5),
            "frame 1 already aligned after '.': got {:?}, expected {:?}",
            frame1.origin.x,
            after_dot.origin.x - px(27.),
        );
        assert_eq!(frame1, frame2, "completion menu must not reposition between frame 1 and frame 2");
    }
}
