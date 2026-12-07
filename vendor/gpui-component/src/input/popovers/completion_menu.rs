use std::{ops::Range, rc::Rc};

use gpui::{
    Action, AnyElement, App, AppContext, AvailableSpace, Bounds, Context, DismissEvent, Element,
    ElementId, Empty, Entity, EventEmitter, HighlightStyle, Hsla, InteractiveElement as _,
    IntoElement, LayoutId, MouseDownEvent, ParentElement, Pixels, Point, Position, Render,
    RenderOnce, SharedString, StatefulInteractiveElement as _, Style, Styled, StyledText,
    Subscription, WeakEntity, Window, deferred, div, prelude::FluentBuilder, px, rgb, white,
};
use gpui_base::input::{CompletionHighlighter, RopeExt as _};
use lsp_types::{CompletionItem, CompletionItemKind};

const MAX_VISIBLE_ROWS: usize = 12;
const DEFAULT_MENU_WIDTH: Pixels = px(420.);
const DOC_MAX_WIDTH: Pixels = px(360.);
const POPOVER_GAP: Pixels = px(4.);
const SNAP_TO_EDGE: Pixels = px(8.);
const ROW_PAD_X: Pixels = px(6.);
const ICON_SIZE: Pixels = px(14.);
const ICON_GAP: Pixels = px(6.);

/// Drop ranges a custom highlighter cannot safely paint, then order the rest.
///
/// A range past the label, or one that begins or ends inside a character,
/// would split a glyph. Empty ranges paint nothing, so they go too. What
/// remains is sorted and merged: GPUI builds text runs assuming highlights
/// are ordered and do not overlap, and an overlap makes the run longer than
/// the label.
#[allow(dead_code)]
fn retained_highlight_ranges(
    label: &str,
    ranges: impl IntoIterator<Item = Range<usize>>,
) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = ranges
        .into_iter()
        .filter(|range| {
            range.start < range.end
                && range.end <= label.len()
                && label.is_char_boundary(range.start)
                && label.is_char_boundary(range.end)
        })
        .collect();
    ranges.sort_by_key(|range| range.start);

    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if range.start <= last.end {
                last.end = last.end.max(range.end);
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

use crate::{
    ActiveTheme, Icon, IndexPath, Selectable, actions, h_flex,
    input::{
        self, EditorState,
        popovers::{render_markdown, vscode_popover},
    },
    list::{List, ListDelegate, ListEvent, ListState},
};

/// (den) Row height matching the editor's line height and VS Code's 22 px default.
fn row_height(cx: &App) -> Pixels {
    (cx.theme().mono_font_size * 1.65).round().max(px(22.))
}

struct ContextMenuDelegate {
    query: SharedString,
    /// (den) Weak: the menu owns this list, and a strong handle back would
    /// keep both alive after the menu goes.
    menu: WeakEntity<CompletionMenu>,
    /// (den) The menu's editor, kept here so resolving doesn't read the menu.
    editor: WeakEntity<EditorState>,
    items: Vec<Rc<CompletionItem>>,
    selected_ix: usize,
    #[allow(dead_code)]
    highlight: Rc<CompletionHighlighter>,
    /// (den) Items already asked for their detail and documentation.
    resolved: std::collections::HashSet<usize>,
}

impl ContextMenuDelegate {
    fn set_items(&mut self, mut items: Vec<CompletionItem>) {
        // (den) Preserve resolved detail/documentation across filtering keystrokes
        // so the selected row's detail and doc popover don't blink out and back in.
        if !self.items.is_empty() {
            let prev: std::collections::HashMap<_, _> = self
                .items
                .iter()
                .filter(|item| item.detail.is_some() || item.documentation.is_some())
                .map(|item| {
                    (
                        item.label.as_str(),
                        (item.kind, &item.detail, &item.documentation),
                    )
                })
                .collect();
            if !prev.is_empty() {
                for item in &mut items {
                    if item.detail.is_none() && item.documentation.is_none() {
                        if let Some((prev_kind, detail, documentation)) =
                            prev.get(item.label.as_str())
                        {
                            if *prev_kind == item.kind {
                                item.detail = (*detail).clone();
                                item.documentation = (*documentation).clone();
                            }
                        }
                    }
                }
            }
        }
        self.items = items.into_iter().map(Rc::new).collect();
        self.selected_ix = 0;
        self.resolved.clear();
    }

    /// (den) Asks the provider once for the rest of the selected item (the
    /// detail and documentation some servers leave out of the list).
    fn resolve_selected(&mut self, cx: &mut Context<ListState<Self>>) {
        let ix = self.selected_ix;
        let Some(item) = self.items.get(ix).cloned() else {
            return;
        };
        if item.detail.is_some() || item.documentation.is_some() || !self.resolved.insert(ix) {
            return;
        }
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let Some(provider) = editor.read(cx).lsp().completion_provider.clone() else {
            return;
        };
        let task = provider.resolve_completion(&item, cx);
        let menu = self.menu.clone();
        cx.spawn(async move |list, cx| {
            let Ok(resolved) = task.await else {
                return;
            };
            let _ = list.update(cx, |list, cx| {
                let delegate = list.delegate_mut();
                if delegate
                    .items
                    .get(ix)
                    .is_some_and(|current| Rc::ptr_eq(current, &item))
                {
                    delegate.items[ix] = Rc::new(resolved);
                }
                cx.notify();
            });
            let _ = menu.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    fn selected_item(&self) -> Option<&Rc<CompletionItem>> {
        self.items.get(self.selected_ix)
    }
}

#[derive(IntoElement)]
struct CompletionMenuItem {
    ix: usize,
    item: Rc<CompletionItem>,
    children: Vec<AnyElement>,
    selected: bool,
    query: SharedString,
    #[allow(dead_code)]
    highlight: Rc<CompletionHighlighter>,
}

impl CompletionMenuItem {
    fn new(
        ix: usize,
        item: Rc<CompletionItem>,
        query: SharedString,
        #[allow(dead_code)]
    highlight: Rc<CompletionHighlighter>,
    ) -> Self {
        Self {
            ix,
            item,
            children: vec![],
            selected: false,
            query,
            highlight,
        }
    }
}
impl Selectable for CompletionMenuItem {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl ParentElement for CompletionMenuItem {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}
impl RenderOnce for CompletionMenuItem {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let item = self.item;
        let dark = cx.theme().mode.is_dark();
        let font_size = cx.theme().mono_font_size;
        let row_h = row_height(cx);

        let deprecated = item.deprecated.unwrap_or(false);
        // (den) VS Code Modern suggest widget palette (light & dark).
        let (selected_bg, hover_bg, match_color, detail_color) = if dark {
            let match_c: Hsla = rgb(0x2aaaff).into();
            (rgb(0x04395e), rgb(0x2a2d2e), match_c, white().opacity(0.75))
        } else {
            let match_c: Hsla = if self.selected {
                rgb(0xbbe7ff).into()
            } else {
                rgb(0x0066bf).into()
            };
            (rgb(0x0060c0), rgb(0xe8e8e8), match_c, white().opacity(0.85))
        };
        let highlight = HighlightStyle {
            color: Some(match_color),
            font_weight: Some(gpui::FontWeight::BOLD),
            ..Default::default()
        };
        let highlights = matched(&item.label, &self.query)
            .into_iter()
            .map(|range| (range, highlight))
            .collect::<Vec<_>>();
        let (icon, color) = kind_icon(item.kind, cx);
        let icon_color = if self.selected && !dark {
            white()
        } else {
            color
        };

        h_flex()
            .id(self.ix)
            .w_full()
            .h(row_h)
            .px(ROW_PAD_X)
            .gap(ICON_GAP)
            .items_center()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(font_size)
            .line_height(row_h)
            .when(deprecated, |this| this.line_through())
            .when(!self.selected, |this| {
                this.hover(move |this| this.bg(hover_bg))
            })
            .when(self.selected, |this| {
                this.bg(selected_bg).text_color(white())
            })
            .child(
                Icon::default()
                    .path(icon)
                    .size(ICON_SIZE)
                    .flex_none()
                    .text_color(icon_color),
            )
            .child(
                div()
                    .flex_none()
                    .child(StyledText::new(item.label.clone()).with_highlights(highlights)),
            )
            // (den) The detail only on the selected one, at the right, as VS Code.
            .when_some(
                item.detail.clone().filter(|_| self.selected),
                |this, detail| {
                    this.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pl_4()
                            .truncate()
                            .text_right()
                            .text_color(detail_color)
                            .when(deprecated, |this| this.line_through())
                            .child(detail),
                    )
                },
            )
            .children(self.children)
    }
}

/// (den) Byte ranges of `label` matching `query`: its start if it starts with
/// it, or else each letter of it in order (case ignored).
fn matched(label: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    if label.to_lowercase().starts_with(&query.to_lowercase()) {
        // As many characters as the query has: lowercase may change byte
        // lengths (`İ`), so the query's length in bytes may end mid-character.
        let end = label
            .char_indices()
            .nth(query.chars().count())
            .map_or(label.len(), |(ix, _)| ix);
        return vec![0..end];
    }
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut wanted = query.chars().flat_map(char::to_lowercase).peekable();
    for (ix, ch) in label.char_indices() {
        let Some(next) = wanted.peek() else { break };
        if ch.to_lowercase().eq(std::iter::once(*next)) {
            wanted.next();
            let end = ix + ch.len_utf8();
            match ranges.last_mut() {
                Some(last) if last.end == ix => last.end = end,
                _ => ranges.push(ix..end),
            }
        }
    }
    ranges
}

/// (den) The icon and color of a `CompletionItemKind`, after VS Code's.
fn kind_icon(kind: Option<CompletionItemKind>, cx: &App) -> (&'static str, Hsla) {
    let theme = cx.theme();
    let dark = theme.mode.is_dark();
    let purple: Hsla = if dark { rgb(0xb180d7) } else { rgb(0x652d90) }.into();
    let blue: Hsla = if dark { rgb(0x75beff) } else { rgb(0x007acc) }.into();
    let orange: Hsla = if dark { rgb(0xee9d28) } else { rgb(0xd67e00) }.into();
    match kind {
        Some(
            CompletionItemKind::METHOD
            | CompletionItemKind::FUNCTION
            | CompletionItemKind::CONSTRUCTOR,
        ) => ("icons/box.svg", purple),
        Some(CompletionItemKind::FIELD | CompletionItemKind::PROPERTY) => ("icons/tag.svg", blue),
        Some(
            CompletionItemKind::VARIABLE
            | CompletionItemKind::VALUE
            | CompletionItemKind::REFERENCE,
        ) => ("icons/variable.svg", blue),
        Some(CompletionItemKind::CONSTANT) => ("icons/pi.svg", blue),
        Some(CompletionItemKind::CLASS | CompletionItemKind::STRUCT) => ("icons/shapes.svg", orange),
        Some(CompletionItemKind::INTERFACE | CompletionItemKind::TYPE_PARAMETER) => {
            ("icons/type.svg", blue)
        }
        Some(CompletionItemKind::ENUM | CompletionItemKind::ENUM_MEMBER) => {
            ("icons/list.svg", orange)
        }
        Some(CompletionItemKind::MODULE) => ("icons/package.svg", theme.muted_foreground),
        Some(CompletionItemKind::KEYWORD | CompletionItemKind::OPERATOR) => {
            ("icons/key.svg", theme.muted_foreground)
        }
        Some(CompletionItemKind::SNIPPET) => ("icons/code.svg", theme.muted_foreground),
        Some(CompletionItemKind::FILE) => ("icons/file.svg", theme.muted_foreground),
        Some(CompletionItemKind::FOLDER) => ("icons/folder.svg", theme.muted_foreground),
        Some(CompletionItemKind::EVENT) => ("icons/zap.svg", orange),
        _ => ("icons/type.svg", theme.muted_foreground),
    }
}

impl EventEmitter<DismissEvent> for ContextMenuDelegate {}

impl ListDelegate for ContextMenuDelegate {
    type Item = CompletionMenuItem;

    fn items_count(&self, _: usize, _: &gpui::App) -> usize {
        self.items.len()
    }

    fn render_item(
        &mut self,
        ix: crate::IndexPath,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let item = self.items.get(ix.row)?;
        Some(CompletionMenuItem::new(
            ix.row,
            item.clone(),
            self.query.clone(),
            self.highlight.clone(),
        ))
    }

    fn set_selected_index(
        &mut self,
        ix: Option<crate::IndexPath>,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        self.selected_ix = ix.map(|i| i.row).unwrap_or(0);
        // (den) Resolved once the current update is over: the selection
        // changes while the editor (arrow keys) or the menu (`show`) is
        // leased, and resolving reads the editor. Skip scheduling when the
        // selected item already has detail/documentation or was requested.
        let needs_resolve = self.items.get(self.selected_ix).is_some_and(|item| {
            item.detail.is_none()
                && item.documentation.is_none()
                && !self.resolved.contains(&self.selected_ix)
        });
        if needs_resolve {
            let list = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = list.update(cx, |list, cx| list.delegate_mut().resolve_selected(cx));
            });
        }
        cx.notify();
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(item) = self.selected_item() else {
            return;
        };

        let _ = self.menu.update(cx, |this, cx| {
            this.select_item(&item, window, cx);
        });
    }
}

/// A context menu for code completions and code actions.
pub struct CompletionMenu {
    offset: usize,
    editor: WeakEntity<EditorState>,
    list: Entity<ListState<ContextMenuDelegate>>,
    open: bool,

    /// The offset of the first character that triggered the completion.
    pub(crate) trigger_start_offset: Option<usize>,
    query: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl CompletionMenu {
    /// Creates a new `CompletionMenu` with the given offset and completion items.
    ///
    /// NOTE: This element should not call from EditorState::new, unless that will stack overflow.
    pub(crate) fn new(
        editor: Entity<EditorState>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let menu = ContextMenuDelegate {
                query: SharedString::default(),
                // (den) Weak, and the editor to read the typed word from.
                menu: cx.entity().downgrade(),
                editor: editor.downgrade(),
                items: vec![],
                selected_ix: 0,
                highlight: Rc::new(gpui_base::input::highlight_prefix),
                resolved: Default::default(),
            };

            let list = cx.new(|cx| ListState::new(menu, window, cx));

            let _subscriptions =
                vec![
                    cx.subscribe(&list, |this: &mut Self, _, ev: &ListEvent, cx| {
                        match ev {
                            ListEvent::Confirm(_) => {
                                this.dismiss(cx);
                            }
                            _ => {}
                        }
                        cx.notify();
                    }),
                ];

            Self {
                offset: 0,
                editor: editor.downgrade(),
                list,
                open: false,
                trigger_start_offset: None,
                query: SharedString::default(),
                _subscriptions,
            }
        })
    }

    fn select_item(&mut self, item: &CompletionItem, window: &mut Window, cx: &mut Context<Self>) {
        let item = item.clone();
        let range = self.trigger_start_offset.unwrap_or(self.offset)..self.offset;

        let editor = self.editor.clone();

        cx.spawn_in(window, async move |_, cx| {
            editor.update_in(cx, |editor, window, cx| {
                editor.insert_completion(&item, range, window, cx);
            })
        })
        .detach();

        self.dismiss(cx);
    }

    pub(crate) fn handle_action(
        &mut self,
        action: Box<dyn Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.open {
            return false;
        }

        cx.propagate();
        if input::Enter::is_primary(&*action) {
            self.on_action_enter(window, cx);
        } else if action.partial_eq(&input::Escape) {
            self.on_action_escape(window, cx);
        } else if action.partial_eq(&input::MoveUp) {
            self.on_action_up(window, cx);
        } else if action.partial_eq(&input::MoveDown) {
            self.on_action_down(window, cx);
        } else {
            return false;
        }

        true
    }

    fn on_action_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.list.read(cx).delegate().selected_item().cloned() else {
            return;
        };
        self.select_item(&item, window, cx);
    }

    fn on_action_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.dismiss(cx);
    }

    fn on_action_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list.update(cx, |this, cx| {
            this.on_action_select_prev(&actions::SelectUp, window, cx)
        });
    }

    fn on_action_down(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list.update(cx, |this, cx| {
            this.on_action_select_next(&actions::SelectDown, window, cx)
        });
    }

    /// Synchronize a hidden editor menu without dismissing a newer response.
    pub(crate) fn hide(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.trigger_start_offset = None;
        cx.notify();
    }

    /// Dismiss the menu in response to a user action.
    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.hide(cx);
        let editor = self.editor.clone();
        cx.spawn(async move |_, cx| {
            let _ = editor.update(cx, |editor, cx| editor.dismiss_completion_overlay(cx));
        })
        .detach();
    }

    /// Sets the trigger start offset if it is not already set.
    pub(crate) fn update_query(&mut self, start_offset: usize, query: impl Into<SharedString>) {
        if self.trigger_start_offset.is_none() {
            self.trigger_start_offset = Some(start_offset);
        }
        self.query = query.into();
    }

    pub(crate) fn show(
        &mut self,
        offset: usize,
        items: impl Into<Vec<CompletionItem>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = items.into();
        self.offset = offset;
        self.open = true;
        // (den) What's highlighted is the word typed before the cursor.
        if let Some(editor) = self.editor.upgrade() {
            let text = editor.read(cx).text();
            let position = text.offset_to_position(offset);
            let before: Vec<char> = text
                .slice_line(position.line as usize)
                .chars()
                .take(position.character as usize)
                .collect();
            let word = before
                .iter()
                .rev()
                .take_while(|ch| ch.is_alphanumeric() || **ch == '_' || **ch == '$')
                .count();
            self.query = before[before.len() - word..].iter().collect::<String>().into();
        }
        self.list.update(cx, |this, cx| {
            this.delegate_mut().query = self.query.clone();
            this.delegate_mut().set_items(items);
            this.set_selected_index(Some(IndexPath::new(0)), window, cx);
            // (den) Reset scroll to top when items update so shrinking a
            // scrolled list never flashes blank rows.
            let scroll_handle = this.scroll_handle().base_handle();
            let mut scroll_offset = scroll_handle.offset();
            if scroll_offset.y != px(0.) {
                scroll_offset.y = px(0.);
                scroll_handle.set_offset(scroll_offset);
            }
        });

        cx.notify();
    }

    /// Replace the label highlighter and repaint an open menu.
    pub(crate) fn set_highlight(
        &mut self,
        #[allow(dead_code)]
    highlight: Rc<CompletionHighlighter>,
        cx: &mut Context<Self>,
    ) {
        self.list.update(cx, |list, cx| {
            if Rc::ptr_eq(&list.delegate().highlight, &highlight) {
                return;
            }
            list.delegate_mut().highlight = highlight;
            cx.notify();
        });
    }
    /// (den) Window-coordinate bounds of the word start being completed, read
    /// inside deferred prepaint (after `InputElement::prepaint`) so the first
    /// frame after typing `.` already has the exact new caret position.
    fn anchor_bounds(
        editor: &Entity<EditorState>,
        offset: usize,
        query_len: usize,
        cx: &App,
    ) -> Option<Bounds<Pixels>> {
        let editor = editor.read(cx);
        let word_start = offset.saturating_sub(query_len);
        if let Some(bounds) = editor.range_to_bounds(&(word_start..word_start)) {
            return Some(bounds);
        }
        let (cursor_bounds, line_height) = editor.cursor_layout()?;
        // `cursor_bounds.origin.x` already includes horizontal scroll; `y` does not.
        let origin = Point::new(
            cursor_bounds.origin.x,
            cursor_bounds.origin.y + editor.scroll_offset().y,
        );
        Some(Bounds::new(origin, gpui::size(px(0.), line_height)))
    }
}

/// (den) Deferred element that lays out and positions the completion menu and
/// its documentation panel in `prepaint`, after `InputElement::prepaint` has
/// updated the editor's `last_layout`. Eliminates the 1-frame jump on `.` and
/// keeps the menu fixed in place when resolved documentation appears.
struct AnchoredCompletion {
    menu: WeakEntity<CompletionMenu>,
    editor: Entity<EditorState>,
    list: Entity<ListState<ContextMenuDelegate>>,
    offset: usize,
    query_len: usize,
    items_len: usize,
    documentation: Option<lsp_types::Documentation>,
}

struct AnchoredCompletionPrepaint {
    menu: Option<(AnyElement, Bounds<Pixels>)>,
    doc: Option<(AnyElement, Bounds<Pixels>)>,
}

impl Element for AnchoredCompletion {
    type RequestLayoutState = ();
    type PrepaintState = AnchoredCompletionPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some("completion-menu-anchor".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = Style {
            position: Position::Absolute,
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let Some(anchor) =
            CompletionMenu::anchor_bounds(&self.editor, self.offset, self.query_len, cx)
        else {
            return AnchoredCompletionPrepaint {
                menu: None,
                doc: None,
            };
        };

        let configured_max = self.editor.read(cx).lsp().completion_menu.max_width;
        let win = window.bounds().size;

        let menu_width = DEFAULT_MENU_WIDTH
            .min(configured_max)
            .min((win.width - SNAP_TO_EDGE * 2.).max(px(160.)));
        let row_h = row_height(cx);
        let max_list_h = row_h * MAX_VISIBLE_ROWS as f32;
        let natural_h = row_h * self.items_len.min(MAX_VISIBLE_ROWS) as f32 + px(2.);

        // Align label text directly under the typed word (border + pad + icon + gap).
        let label_inset = px(1.) + ROW_PAD_X + ICON_SIZE + ICON_GAP;
        let max_x = (win.width - menu_width - SNAP_TO_EDGE).max(SNAP_TO_EDGE);
        let abs_x = (anchor.origin.x - label_inset).clamp(SNAP_TO_EDGE, max_x);

        // Flip above the cursor line when near the bottom of the window, as VS Code.
        let space_below = (win.height - anchor.bottom() - SNAP_TO_EDGE).max(px(0.));
        let space_above = (anchor.top() - SNAP_TO_EDGE).max(px(0.));
        let (abs_y, box_h) = if natural_h <= space_below || space_below >= space_above {
            let h = natural_h.min(space_below).max(row_h + px(2.));
            (anchor.bottom() + px(1.), h)
        } else {
            let h = natural_h.min(space_above).max(row_h + px(2.));
            (anchor.top() - h - px(1.), h)
        };
        let list_h = (box_h - px(2.)).min(max_list_h).max(row_h);

        let mut menu_el = vscode_popover("completion-menu", cx)
            .debug_selector(|| "completion-menu".into())
            .w(menu_width)
            .h(box_h)
            .overflow_hidden()
            .child(List::new(&self.list).size_full().scroll_bounce(false))
            .into_any_element();
        let menu_origin = Point::new(abs_x, abs_y);
        let menu_size = menu_el.layout_as_root(AvailableSpace::min_size(), window, cx);
        window.with_absolute_element_offset(menu_origin, |window| {
            menu_el.prepaint(window, cx);
        });
        let menu_bounds = Bounds::new(menu_origin, menu_size);

        // Place docs independently beside the menu (right if room, else left),
        // so appearing/disappearing docs never shift the menu itself.
        let right_space = win.width - (abs_x + menu_width + POPOVER_GAP) - SNAP_TO_EDGE;
        let left_space = abs_x - POPOVER_GAP - SNAP_TO_EDGE;
        let doc = self.documentation.clone().and_then(|documentation| {
            let (doc_x, doc_w) = if right_space >= px(200.) {
                (
                    abs_x + menu_width + POPOVER_GAP,
                    DOC_MAX_WIDTH.min(right_space),
                )
            } else if left_space >= px(200.) {
                let w = DOC_MAX_WIDTH.min(left_space);
                (abs_x - w - POPOVER_GAP, w)
            } else {
                return None;
            };
            let doc_text = match documentation {
                lsp_types::Documentation::String(s) => s,
                lsp_types::Documentation::MarkupContent(mc) => mc.value,
            };
            let mut doc_el = vscode_popover("completion-doc", cx)
                .w(doc_w)
                .max_h(list_h.max(px(180.)))
                .overflow_y_scroll()
                .px_2p5()
                .py_1p5()
                .font_family(cx.theme().font_family.clone())
                .text_size(cx.theme().mono_font_size)
                .child(render_markdown("doc", doc_text, window, cx))
                .into_any_element();
            let doc_origin = Point::new(doc_x, abs_y);
            let doc_size = doc_el.layout_as_root(AvailableSpace::min_size(), window, cx);
            window.with_absolute_element_offset(doc_origin, |window| {
                doc_el.prepaint(window, cx);
            });
            Some((doc_el, Bounds::new(doc_origin, doc_size)))
        });

        AnchoredCompletionPrepaint {
            menu: Some((menu_el, menu_bounds)),
            doc,
        }
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((menu_el, menu_bounds)) = prepaint.menu.as_mut() else {
            return;
        };
        menu_el.paint(window, cx);
        let doc_bounds = if let Some((doc_el, doc_bounds)) = prepaint.doc.as_mut() {
            doc_el.paint(window, cx);
            Some(*doc_bounds)
        } else {
            None
        };
        let menu_bounds = *menu_bounds;
        let menu = self.menu.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, _, _, cx| {
            let inside = menu_bounds.contains(&event.position)
                || doc_bounds.is_some_and(|b| b.contains(&event.position));
            if !inside {
                let _ = menu.update(cx, |this, cx| this.dismiss(cx));
            }
        });
    }
}

impl Render for CompletionMenu {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return Empty.into_any_element();
        }

        let items_len = self.list.read(cx).delegate().items.len();
        if items_len == 0 {
            self.open = false;
            return Empty.into_any_element();
        }

        let Some(editor) = self.editor.upgrade() else {
            return Empty.into_any_element();
        };

        let documentation = self
            .list
            .read(cx)
            .delegate()
            .selected_item()
            .and_then(|item| item.documentation.clone());

        deferred(AnchoredCompletion {
            menu: cx.entity().downgrade(),
            editor,
            list: self.list.clone(),
            offset: self.offset,
            query_len: self.query.len(),
            items_len,
            documentation,
        })
        .with_priority(gpui_base::POPUP_PRIORITY)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_ranges_are_ordered_and_do_not_overlap() {
        assert_eq!(
            retained_highlight_ranges("flag", [2..3, 0..1]),
            vec![0..1, 2..3]
        );
        assert_eq!(retained_highlight_ranges("flag", [0..3, 2..4]), vec![0..4]);
        assert_eq!(
            retained_highlight_ranges("flag", [0..1, 1..2, 5..9, 2..3]),
            vec![0..3]
        );
        assert_eq!(retained_highlight_ranges("你", [0..1, 0..3]), vec![0..3]);
    }

    #[gpui::test]
    fn hiding_an_old_menu_does_not_dismiss_a_new_completion_response(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::init);
        let window = cx.add_empty_window();
        let (editor, menu) = window.update(|window, cx| {
            let editor = cx.new(|cx| EditorState::new(window, cx).default_value("co"));
            let menu = CompletionMenu::new(editor.clone(), window, cx);
            let old_items = vec![CompletionItem {
                label: "const".into(),
                ..Default::default()
            }];
            editor.update(cx, |editor, cx| {
                editor.present_completion_items(0, "c", old_items.clone(), cx);
            });
            menu.update(cx, |menu, cx| {
                menu.update_query(0, "c");
                menu.show(1, old_items, window, cx);
                // The overlay observes the old request being hidden while a
                // replacement request is pending. Its deferred dismissal must
                // not act on the replacement response that arrives next.
                menu.hide(cx);
            });
            editor.update(cx, |editor, cx| {
                editor.present_completion_items(
                    0,
                    "co",
                    vec![CompletionItem {
                        label: "const".into(),
                        ..Default::default()
                    }],
                    cx,
                );
            });
            (editor, menu)
        });

        cx.run_until_parked();

        cx.read(|cx| {
            let completion = editor.read(cx).completion_menu_state();
            assert!(completion.open, "an old menu dismissed the new response");
            assert_eq!(completion.query, "co");
            assert_eq!(completion.items.len(), 1);
            assert_eq!(completion.items[0].label, "const");
        });
        drop(menu);
    }
}
