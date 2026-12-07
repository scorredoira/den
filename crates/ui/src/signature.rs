//! The signature of the call being typed, above the cursor, with the
//! parameter it's on in bold (VS Code's parameter hints). It's asked for on
//! `(` and `,`, and again on each change or move along the line while shown;
//! it closes outside the call, on another line and with Escape.

use gpui_kit::component::{ActiveTheme as _, input::{EditorState, Position, Rope, RopeExt as _}};
use gpui_kit::{prelude::FluentBuilder as _, *};
use proto::LspSignature;

pub struct SignatureHint {
    pub editor: Entity<EditorState>,
    pub signature: LspSignature,
}

/// Whether typing just before `cursor` opens the hint. Only its line is
/// looked at: this is asked on every key.
pub fn opens(text: &Rope, cursor: Position) -> bool {
    if cursor.line as usize >= text.lines_len() {
        return false;
    }
    let line = text.slice_line(cursor.line as usize);
    let before = cursor.character.checked_sub(1).and_then(|ix| line.chars().nth(ix as usize));
    matches!(before, Some('(' | ','))
}

/// Above the cursor, in window coordinates like the editor's layout; nothing
/// if the cursor isn't in view.
pub fn render(hint: &SignatureHint, cx: &App) -> Option<AnyElement> {
    let state = hint.editor.read(cx);
    let cursor = state.cursor();
    let at = state.range_to_bounds(&(cursor..cursor))?;
    let area = state.input_bounds();
    if at.origin.y < area.top() || at.bottom() > area.bottom() {
        return None;
    }
    let theme = cx.theme();
    let signature = &hint.signature;
    let highlights = signature
        .active
        .map(|(start, end)| {
            let byte = |chars: u32| signature.label.char_indices().nth(chars as usize).map_or(signature.label.len(), |(ix, _)| ix);
            let style = HighlightStyle { font_weight: Some(FontWeight::BOLD), color: Some(theme.blue), ..Default::default() };
            // In order, even if the server gives it backwards.
            vec![(byte(start.min(end))..byte(start.max(end)), style)]
        })
        .unwrap_or_default();
    let (bg, border) = if theme.mode.is_dark() {
        (rgb(0x252526), rgb(0x454545))
    } else {
        (rgb(0xf3f3f3), rgb(0xc8c8c8))
    };
    let popover = div()
        .occlude()
        .bg(bg)
        .text_color(theme.popover_foreground)
        .border_1()
        .border_color(border)
        .rounded(px(5.))
        .shadow_md()
        .max_w(px(640.))
        .px_2()
        .py_1()
        .font_family(theme.mono_font_family.clone())
        .text_xs()
        .child(StyledText::new(signature.label.clone()).with_highlights(highlights))
        .when_some(signature.documentation.clone(), |this, documentation| {
            this.child(div().pt_1().text_color(theme.muted_foreground).font_family(theme.font_family.clone()).child(documentation))
        });
    Some(
        anchored()
            .anchor(Anchor::BottomLeft)
            .position(point(at.origin.x - px(8.), at.origin.y - px(2.)))
            .snap_to_window()
            .child(popover)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::input::{Position, Rope};

    use super::opens;

    #[test]
    fn opens_after_paren_or_comma() {
        let text = &Rope::from("a\n  getDB(x, ñ)");
        assert!(opens(text, Position::new(1, 8)));
        assert!(opens(text, Position::new(1, 10)));
        assert!(!opens(text, Position::new(1, 11)));
        assert!(!opens(text, Position::new(1, 7)));
        assert!(!opens(text, Position::new(1, 0)));
        assert!(!opens(text, Position::new(5, 1)));
    }
}
