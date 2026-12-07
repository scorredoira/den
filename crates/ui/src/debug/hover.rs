//! Hovering a name in the code: while stopped in the debugger, shows its
//! runtime value in a card; otherwise asks the language server (`textDocument/hover`).

use anyhow::Result;
use gpui_kit::component::input::{EditorState, HoverProvider, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind};
use proto::{LspOp, Request, Response};

use super::{Debugger, expression_span};
use crate::workspace::Workspace;

pub struct DebugHover {
    pub debugger: WeakEntity<Debugger>,
    pub workspace: WeakEntity<Workspace>,
    pub editor: WeakEntity<EditorState>,
}

impl HoverProvider for DebugHover {
    fn hover(&self, text: &Rope, offset: usize, _: &mut Window, cx: &mut App) -> Task<Result<Option<Hover>>> {
        if let Some(debugger) = self.debugger.upgrade() {
            if debugger.read(cx).is_halted() {
                let row = text.offset_to_point(offset).row;
                let start = text.line_start_offset(row);
                let line = text.slice_line(row).to_string();
                let span = expression_span(&line, offset - start)
                    // keywords are names too, but have no value
                    .filter(|span| {
                        !matches!(
                            &line[span.clone()],
                            "let"
                                | "const"
                                | "var"
                                | "function"
                                | "return"
                                | "if"
                                | "else"
                                | "for"
                                | "while"
                                | "new"
                                | "export"
                                | "import"
                                | "true"
                                | "false"
                                | "null"
                                | "undefined"
                        )
                    });
                let Some(span) = span else {
                    debugger.update(cx, |debugger, cx| debugger.leave_hover(cx));
                    return Task::ready(Ok(None));
                };
                let expr = line[span.clone()].to_string();
                let range = start + span.start..start + span.end;
                let editor = self.editor.clone();
                // The editor is being updated while it asks: where the name is
                // drawn is read once it is done.
                return cx.spawn(async move |cx| {
                    let anchor = editor.read_with(cx, |editor, _| editor.range_to_bounds(&range)).ok().flatten();
                    if let Some(anchor) = anchor {
                        debugger.update(cx, |debugger, cx| debugger.show_hover(expr, anchor, cx));
                    }
                    Ok(None)
                });
            }
            debugger.update(cx, |debugger, cx| debugger.leave_hover(cx));
        }

        if text.word_range(offset).is_none() {
            return Task::ready(Ok(None));
        }
        let (Some(workspace), Some(editor)) = (self.workspace.upgrade(), self.editor.upgrade()) else {
            return Task::ready(Ok(None));
        };
        let Some((client, root, path)) = workspace.read(cx).completion_target(&editor) else {
            return Task::ready(Ok(None));
        };
        let position = text.offset_to_position(offset);
        let request = Request::Lsp {
            root,
            path,
            text: text.to_string(),
            line: position.line,
            column: position.character,
            op: LspOp::Hover,
        };
        let editor = self.editor.clone();
        // The editor is being updated while it asks: read its completion menu
        // state once the update finishes.
        cx.spawn(async move |cx| {
            if editor.read_with(cx, |editor, _| editor.completion_menu_state().open).unwrap_or(false) {
                return Ok(None);
            }
            let Ok(Response::Hover(Some(value))) = client.request(request).await else {
                return Ok(None);
            };
            Ok(Some(Hover {
                contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value }),
                range: None,
            }))
        })
    }
}

/// The hover's card, over everything: the Debugger draws it.
pub struct HoverCard {
    debugger: Entity<Debugger>,
    _observe: Subscription,
}

impl HoverCard {
    pub fn new(debugger: Entity<Debugger>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&debugger, |_, _, cx| cx.notify());
        Self { debugger, _observe: observe }
    }
}

impl Render for HoverCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.debugger.update(cx, |debugger, cx| debugger.render_hover(cx)) {
            Some(card) => card,
            None => Empty.into_any_element(),
        }
    }
}
