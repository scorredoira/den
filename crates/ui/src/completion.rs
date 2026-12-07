//! Completions as you type, from the task's language server: the agent asks
//! it once per word, and while the word grows the menu filters what came back
//! (unless the server said the list was incomplete).

use std::{cell::RefCell, rc::Rc};

use anyhow::Result;
use gpui_kit::component::input::{CompletionProvider, EditorState, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{
    CompletionContext, CompletionItem, CompletionResponse, CompletionTextEdit, Documentation, MarkupContent, MarkupKind,
    Position, Range, TextEdit,
};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use proto::{LspCompletion, LspOp, Request, Response};

use crate::workspace::Workspace;

/// The menu shows at most this many.
const SHOWN: usize = 200;

pub struct Completions {
    workspace: WeakEntity<Workspace>,
    editor: WeakEntity<EditorState>,
    last: Rc<RefCell<Option<Answer>>>,
}

/// The server's complete answer (its `list`) for the word at `line`, `start`
/// when it was `prefix`, after `before` on its line.
struct Answer {
    list: u64,
    line: u32,
    start: usize,
    before: String,
    prefix: String,
    items: Vec<LspCompletion>,
}

impl Completions {
    pub fn new(workspace: WeakEntity<Workspace>, editor: WeakEntity<EditorState>) -> Self {
        Self { workspace, editor, last: Default::default() }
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
        let position = text.offset_to_position(offset);
        let (line, column) = (position.line, position.character);
        let chars: Vec<char> = text.slice_line(line as usize).chars().take(column as usize).collect();
        let start = chars.len() - chars.iter().rev().take_while(|ch| is_word(**ch)).count();
        let before: String = chars[..start].iter().collect();
        let prefix: String = chars[start..].iter().collect();
        let after_trigger = [".", "::", "->"].iter().any(|trigger| before.ends_with(trigger));
        if (prefix.is_empty() && !after_trigger) || prefix.starts_with(|ch: char| ch.is_ascii_digit()) {
            *self.last.borrow_mut() = None;
            return none();
        }
        if let Some(last) = self.last.borrow().as_ref()
            && (last.line, last.start, &last.before) == (line, start, &before)
            && prefix.starts_with(&last.prefix)
        {
            return Task::ready(Ok(CompletionResponse::Array(matching(last.list, &last.items, &prefix, line, column))));
        }
        let (Some(workspace), Some(editor)) = (self.workspace.upgrade(), self.editor.upgrade()) else {
            return none();
        };
        let Some((client, root, path)) = workspace.read(cx).completion_target(&editor) else {
            return none();
        };
        let request = Request::Lsp { root, path, text: text.to_string(), line, column, op: LspOp::Completion };
        let last = self.last.clone();
        cx.spawn(async move |cx| {
            let response = client.request(request).await;
            workspace.update(cx, |workspace, cx| workspace.report_lsp(&editor, &response, cx));
            let Response::Completions { server, list, items, incomplete } = response? else {
                return Ok(CompletionResponse::Array(Vec::new()));
            };
            let shown = matching(list, &items, &prefix, line, column);
            // A missing server isn't a cacheable empty completion list:
            // typing again must retry and allow the status to recover.
            *last.borrow_mut() = (server.is_some() && !incomplete).then_some(Answer { list, line, start, before, prefix, items });
            Ok(CompletionResponse::Array(shown))
        })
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
        let Some((list, ix)) = item.data.as_ref().and_then(|data| Some((data["list"].as_u64()?, data["item"].as_u64()?))) else {
            return Task::ready(Ok(item));
        };
        cx.spawn(async move |cx| {
            let request = Request::LspResolve { root, path, list, item: ix as u32 };
            let response = client.request(request).await;
            workspace.update(cx, |workspace, cx| workspace.report_lsp(&editor, &response, cx));
            if let Response::Resolved { detail, documentation } = response? {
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

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

/// Those that match what's typed, best first, as the menu's items: each one
/// replaces from where it starts up to the cursor.
fn matching(list: u64, items: &[LspCompletion], prefix: &str, line: u32, column: u32) -> Vec<CompletionItem> {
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
            } else if filter.to_lowercase() == prefix_lower {
                2
            } else if filter.to_lowercase().starts_with(&prefix_lower) {
                3
            } else {
                let score = pattern.score(Utf32Str::new(filter, &mut buf), &mut matcher)?;
                return Some((4, score, ix, item));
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
        .map(|(_, _, ix, item)| CompletionItem {
            label: item.label.clone(),
            kind: item.kind.and_then(|kind| serde_json::from_value(kind.into()).ok()),
            detail: item.detail.clone(),
            documentation: item.documentation.clone().map(markdown),
            data: Some(serde_json::json!({ "list": list, "item": ix })),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                range: Range::new(Position::new(line, item.start.min(column)), Position::new(line, column)),
                new_text: item.text.clone(),
            })),
            ..Default::default()
        })
        .collect()
}

fn markdown(value: String) -> Documentation {
    Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value })
}

#[cfg(test)]
mod tests {
    use lsp_types::CompletionItem;
    use proto::LspCompletion;

    use super::matching;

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
        let labels = |shown: Vec<CompletionItem>| shown.into_iter().map(|item| item.label).collect::<Vec<_>>();
        assert_eq!(labels(matching(1, &items, "", 0, 4)), ["getDB", "MAX_SIZE", "addTable", "save"]);
        assert_eq!(labels(matching(1, &items, "gd", 0, 6)), ["getDB"]);
        let shown = matching(7, &items, "sa", 0, 6);
        assert_eq!(shown[0].data, Some(serde_json::json!({ "list": 7, "item": 0 })));
    }

    #[test]
    fn exact_and_case_matching_prefix_beat_camel_case_fuzzy() {
        let items = [item("BookingScreen", "16"), item("back", "11"), item("b", "11")];
        let labels = |shown: Vec<CompletionItem>| shown.into_iter().map(|item| item.label).collect::<Vec<_>>();
        assert_eq!(labels(matching(1, &items, "b", 0, 5)), ["b", "back", "BookingScreen"]);
        assert_eq!(labels(matching(1, &items, "B", 0, 5)), ["BookingScreen", "b", "back"]);
    }

    #[gpui_kit::test]
    fn dot_completion_has_final_bounds_on_first_frame(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::input::{Editor, EditorState};
        use gpui_kit::{AppContext as _, Entity, EntityInputHandler as _, IntoElement, ParentElement, Render, Styled, VisualTestContext, Window, div, px};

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
