//! Paints the terminal grid. Follows the approach of Zed's `terminal_element.rs`
//! (GPL-3.0-or-later): cells grouped into runs of the same style, and each run
//! with the cell width forced so everything lines up in columns.

use std::{
    cell::Cell as StdCell,
    collections::HashMap,
    ops::{Range, RangeInclusive},
    rc::Rc,
};

use alacritty_terminal::{
    index::{Line, Point as AlacPoint},
    term::{
        TermMode,
        cell::{Cell, Flags},
    },
    vte::ansi::CursorShape,
};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

use crate::{
    colors::Palette,
    terminal::{GridSize, Terminal},
    view::{PADDING_X, PADDING_Y, TerminalView},
};

/// Line height relative to the font size.
const LINE_HEIGHT: f32 = 1.3;

pub struct TerminalElement {
    terminal: Entity<Terminal>,
    view: Entity<TerminalView>,
    focus: FocusHandle,
    focused: bool,
    font_size: Pixels,
    /// Where the grid ended up, so the view can translate the mouse to cells.
    layout: Rc<StdCell<Option<GridLayout>>>,
    /// Cells of the link under the mouse (with Cmd), which get underlined.
    link_cells: Vec<(Line, Range<usize>)>,
    /// The find bar's matches in view, and whether each is the active one.
    matches: Vec<(RangeInclusive<AlacPoint>, bool)>,
}

#[derive(Clone, Copy)]
pub struct GridLayout {
    pub origin: Point<Pixels>,
    pub size: GridSize,
}

impl TerminalElement {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        terminal: Entity<Terminal>,
        view: Entity<TerminalView>,
        focus: FocusHandle,
        focused: bool,
        font_size: Pixels,
        layout: Rc<StdCell<Option<GridLayout>>>,
        link_cells: Vec<(Line, Range<usize>)>,
        matches: Vec<(RangeInclusive<AlacPoint>, bool)>,
    ) -> Self {
        Self {
            terminal,
            view,
            focus,
            focused,
            font_size,
            layout,
            link_cells,
            matches,
        }
    }
}

struct TextRun_ {
    line: usize,
    col: usize,
    text: String,
    cells: usize,
    run: TextRun,
    /// A wide character's (two cells): shaped alone, as each glyph of a run
    /// takes one cell.
    wide: bool,
}

struct Background {
    line: usize,
    cols: Range<usize>,
    color: Hsla,
}

struct CursorLayout {
    bounds: Bounds<Pixels>,
    shape: CursorShape,
    text: Option<ShapedLine>,
}

struct Block {
    line: usize,
    col: usize,
    /// Part of the cell that's filled, as fractions: x0, y0, x1, y1.
    rect: [f32; 4],
    color: Hsla,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct RunCacheKey {
    text: String,
    bold: bool,
    italic: bool,
    color: [u32; 4],
    underline: u8,
    strikethrough: bool,
}

/// Per-run `ShapedLine` cache kept on `Terminal` across frames so CoreText
/// only re-shapes runs whose text or style actually changed.
#[derive(Default)]
pub(crate) struct ShapeCache {
    font: Option<Font>,
    font_size: Pixels,
    cell_width: Pixels,
    generation: u64,
    entries: HashMap<RunCacheKey, (u64, Rc<ShapedLine>)>,
}

impl ShapeCache {
    fn begin_frame(&mut self, font: &Font, font_size: Pixels, cell_width: Pixels) -> u64 {
        if self.font.as_ref() != Some(font) || self.font_size != font_size || self.cell_width != cell_width {
            self.font = Some(font.clone());
            self.font_size = font_size;
            self.cell_width = cell_width;
            self.entries.clear();
        }
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn shape(
        &mut self,
        run: TextRun_,
        font_size: Pixels,
        cell_width: Pixels,
        window: &Window,
    ) -> (usize, usize, Rc<ShapedLine>) {
        let key = RunCacheKey {
            text: run.text,
            bold: run.run.font.weight == FontWeight::BOLD,
            italic: run.run.font.style == FontStyle::Italic,
            color: [
                run.run.color.h.to_bits(),
                run.run.color.s.to_bits(),
                run.run.color.l.to_bits(),
                run.run.color.a.to_bits(),
            ],
            underline: match &run.run.underline {
                None => 0,
                Some(u) if u.wavy => 2,
                Some(_) => 1,
            },
            strikethrough: run.run.strikethrough.is_some(),
        };
        let generation = self.generation;
        if let Some((last_used, shaped)) = self.entries.get_mut(&key) {
            *last_used = generation;
            return (run.line, run.col, shaped.clone());
        }
        let shaped = Rc::new(window.text_system().shape_line(
            key.text.clone().into(),
            font_size,
            &[run.run],
            Some(cell_width),
        ));
        self.entries.insert(key, (generation, shaped.clone()));
        (run.line, run.col, shaped)
    }

    fn prune(&mut self) {
        if self.entries.len() > 256 {
            let generation = self.generation;
            self.entries.retain(|_, (last_used, _)| generation.wrapping_sub(*last_used) <= 2);
        }
    }
}

pub struct Prepaint {
    size: GridSize,
    blocks: Vec<Block>,
    link_underlines: Vec<Bounds<Pixels>>,
    palette: Rc<Palette>,
    backgrounds: Vec<Background>,
    lines: Vec<(usize, usize, Rc<ShapedLine>)>,
    cursor: Option<CursorLayout>,
    marked: Option<ShapedLine>,
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            ..Default::default()
        };
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepaint {
        let theme = cx.theme();
        let font = Font {
            family: theme.mono_font_family.clone(),
            ..Font::default()
        };
        let colors = (theme.is_dark(), theme.foreground, theme.background, theme.selection);
        let font_size = self.font_size;
        let grid = grid_size(bounds.size, &font, font_size, window);
        let GridSize {
            cell_width,
            line_height,
            ..
        } = grid;
        self.layout.set(Some(GridLayout {
            origin: bounds.origin,
            size: grid,
        }));
        let palette = self.terminal.update(cx, |terminal, _| {
            terminal.resize(grid);
            let (dark, foreground, background, selection) = colors;
            terminal.palette(dark, foreground, background, selection)
        });

        let terminal = self.terminal.read(cx);
        let term = terminal.term();
        let content = term.renderable_content();
        let display_offset = content.display_offset as i32;
        let overrides = content.colors;

        let mut runs: Vec<TextRun_> = Vec::new();
        let mut backgrounds: Vec<Background> = Vec::new();
        let mut blocks: Vec<Block> = Vec::new();
        let mut cursor_cell: Option<(Cell, Hsla, Hsla)> = None;
        let cursor_point = content.cursor.point;
        let mut next_match = 0;

        for indexed in content.display_iter {
            let cell = &*indexed;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let line = (indexed.point.line.0 + display_offset) as usize;
            let col = indexed.point.column.0;

            let mut fg = palette.resolve(&cell.fg, overrides);
            let mut bg = palette.resolve(&cell.bg, overrides);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.intersects(Flags::DIM) {
                fg = fg.opacity(0.7);
            }
            if cell.flags.contains(Flags::HIDDEN) {
                fg = bg;
            }
            let selected = content
                .selection
                .is_some_and(|selection| selection.contains(indexed.point));
            // As the editor's: the matches a faint selection, the active one a full one.
            let found = match_at(&self.matches, &mut next_match, indexed.point);
            if selected || found.is_some_and(|(_, active)| *active) {
                bg = palette.selection;
            } else if found.is_some() {
                bg = Hsla { s: 0.1, ..palette.selection };
            }
            if indexed.point == cursor_point {
                cursor_cell = Some((Cell::clone(cell), fg, bg));
            }

            let wide = cell.flags.contains(Flags::WIDE_CHAR);
            let width = if wide { 2 } else { 1 };
            if bg != palette.background {
                match backgrounds.last_mut() {
                    Some(last) if last.line == line && last.cols.end == col && last.color == bg => {
                        last.cols.end = col + width;
                    }
                    _ => backgrounds.push(Background {
                        line,
                        cols: col..col + width,
                        color: bg,
                    }),
                }
            }

            // Block characters are painted as rectangles that fill the cell,
            // with no gaps between rows.
            if let Some((parts, count)) = block_parts(cell.c) {
                for (rect, alpha) in &parts[..count] {
                    blocks.push(Block {
                        line,
                        col,
                        rect: *rect,
                        color: fg.opacity(*alpha),
                    });
                }
                continue;
            }

            let plain_space = cell.c == ' ' && !cell.flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT);
            let appended = match runs.last_mut() {
                Some(last)
                    if !wide
                        && !last.wide
                        && last.line == line
                        && last.col + last.cells == col
                        && ((plain_space && !decorated(&last.run)) || matches_run(&last.run, cell, fg, &font)) =>
                {
                    last.text.push(cell.c);
                    last.run.len += cell.c.len_utf8();
                    last.cells += 1;
                    true
                }
                _ => false,
            };
            if !appended {
                if plain_space {
                    continue;
                }
                runs.push(TextRun_ {
                    line,
                    col,
                    text: cell.c.to_string(),
                    cells: width,
                    run: cell_run(cell, fg, &font),
                    wide,
                });
            }
            if let Some(zerowidth) = cell.zerowidth() {
                let last = runs.last_mut().expect("just added");
                for c in zerowidth {
                    last.text.push(*c);
                    last.run.len += c.len_utf8();
                }
            }
        }

        let mut shape_cache = terminal.shape_cache.borrow_mut();
        shape_cache.begin_frame(&font, font_size, cell_width);
        let lines = runs
            .into_iter()
            .map(|run| shape_cache.shape(run, font_size, cell_width, window))
            .collect();
        shape_cache.prune();
        drop(shape_cache);

        let cursor_visible = content.cursor.shape != CursorShape::Hidden
            && term.mode().contains(TermMode::SHOW_CURSOR);
        let cursor_line = cursor_point.line.0 + display_offset;
        let cursor = (cursor_visible && cursor_line >= 0 && cursor_line < grid.rows as i32).then(|| {
            let (cell, _, bg) = cursor_cell.unwrap_or((Cell::default(), palette.foreground, palette.background));
            let width = if cell.flags.contains(Flags::WIDE_CHAR) { 2. } else { 1. };
            let origin = point(
                bounds.origin.x + cell_width * cursor_point.column.0 as f32,
                bounds.origin.y + line_height * cursor_line as f32,
            );
            let shape = if self.focused {
                content.cursor.shape
            } else {
                CursorShape::HollowBlock
            };
            // Under a block cursor, the glyph is repainted with the background color.
            let text = (shape == CursorShape::Block && cell.c != ' ').then(|| {
                let run = cell_run(&cell, bg, &font);
                window.text_system().shape_line(
                    cell.c.to_string().into(),
                    font_size,
                    &[run],
                    Some(cell_width),
                )
            });
            CursorLayout {
                bounds: Bounds::new(origin, size(cell_width * width, line_height)),
                shape,
                text,
            }
        });

        let marked = self.view.read(cx).marked_text().map(|text| {
            let run = TextRun {
                len: text.len(),
                font: font.clone(),
                color: palette.foreground,
                background_color: Some(palette.background),
                underline: Some(UnderlineStyle {
                    color: Some(palette.foreground),
                    thickness: px(1.),
                    wavy: false,
                }),
                strikethrough: None,
            };
            window
                .text_system()
                .shape_line(text.to_string().into(), font_size, &[run], Some(cell_width))
        });

        let link_underlines = self
            .link_cells
            .iter()
            .filter_map(|(line, cols)| {
                let row = line.0 + display_offset;
                (row >= 0 && row < grid.rows as i32).then(|| {
                    Bounds::new(
                        point(
                            bounds.origin.x + cell_width * cols.start as f32,
                            bounds.origin.y + line_height * (row + 1) as f32 - px(1.),
                        ),
                        size(cell_width * cols.len() as f32, px(1.)),
                    )
                })
            })
            .collect();

        Prepaint {
            size: grid,
            blocks,
            link_underlines,
            palette,
            backgrounds,
            lines,
            cursor,
            marked,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepaint: &mut Prepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let GridSize {
            cell_width,
            line_height,
            ..
        } = prepaint.size;
        let origin = bounds.origin;
        let cell_origin =
            |line: usize, col: usize| point(origin.x + cell_width * col as f32, origin.y + line_height * line as f32);

        window.paint_quad(fill(bounds, prepaint.palette.background));
        for background in &prepaint.backgrounds {
            let bounds = Bounds::new(
                cell_origin(background.line, background.cols.start),
                size(cell_width * background.cols.len() as f32, line_height),
            );
            window.paint_quad(fill(bounds, background.color));
        }
        for block in &prepaint.blocks {
            let [x0, y0, x1, y1] = block.rect;
            let cell = cell_origin(block.line, block.col);
            let bounds = Bounds::from_corners(
                point(cell.x + cell_width * x0, cell.y + line_height * y0),
                point(cell.x + cell_width * x1, cell.y + line_height * y1),
            );
            window.paint_quad(fill(bounds, block.color));
        }
        for (line, col, shaped) in &prepaint.lines {
            let _ = shaped.paint(cell_origin(*line, *col), line_height, TextAlign::Left, None, window, cx);
        }

        for underline in &prepaint.link_underlines {
            window.paint_quad(fill(*underline, prepaint.palette.foreground));
        }

        let mut cursor_bounds = None;
        if let Some(cursor) = &prepaint.cursor {
            let b = cursor.bounds;
            cursor_bounds = Some(b);
            let color = prepaint.palette.cursor;
            match cursor.shape {
                CursorShape::Block => {
                    window.paint_quad(fill(b, color));
                    if let Some(text) = &cursor.text {
                        let _ = text.paint(b.origin, line_height, TextAlign::Left, None, window, cx);
                    }
                }
                CursorShape::Beam => {
                    window.paint_quad(fill(Bounds::new(b.origin, size(px(2.), b.size.height)), color));
                }
                CursorShape::Underline => {
                    let y = b.origin.y + b.size.height - px(2.);
                    window.paint_quad(fill(
                        Bounds::new(point(b.origin.x, y), size(b.size.width, px(2.))),
                        color,
                    ));
                }
                CursorShape::HollowBlock => {
                    window.paint_quad(outline(b, color, BorderStyle::Solid));
                }
                CursorShape::Hidden => {}
            }
        }
        if let (Some(marked), Some(b)) = (&prepaint.marked, cursor_bounds) {
            let _ = marked.paint(b.origin, line_height, TextAlign::Left, None, window, cx);
        }

        // While selecting, the drag goes on outside the view (it scrolls past
        // the edges) and a release out there ends it too; inside, the view's
        // own mouse up does. The release is never swallowed: whoever else
        // waits for it (a drag, a click) has to see it.
        if self.view.read(cx).selecting() {
            let view_bounds = Bounds::new(
                point(bounds.origin.x - px(PADDING_X), bounds.origin.y - px(PADDING_Y)),
                size(bounds.size.width + px(2. * PADDING_X), bounds.size.height + px(2. * PADDING_Y)),
            );
            let view = self.view.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture {
                    view.update(cx, |view, cx| match event.pressed_button {
                        Some(MouseButton::Left) => view.drag_selection(event.position, cx),
                        _ => view.end_selection(cx),
                    });
                }
            });
            let view = self.view.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && !view_bounds.contains(&event.position)
                {
                    view.update(cx, |view, cx| view.end_selection(cx));
                }
            });
        }

        window.handle_input(
            &self.focus,
            TerminalInputHandler {
                view: self.view.clone(),
                cursor_bounds,
            },
            cx,
        );
    }
}

type BlockPart = ([f32; 4], f32);

/// Parts of the cell covered by a block character (U+2580–U+259F), with their
/// opacity; `None` if it isn't one of them. Fixed array avoids per-cell heap
/// allocations on every frame.
fn block_parts(c: char) -> Option<([BlockPart; 4], usize)> {
    let one = |rect: [f32; 4], alpha: f32| {
        let mut out = [([0.; 4], 0.); 4];
        out[0] = (rect, alpha);
        Some((out, 1))
    };
    let full = |rect: [f32; 4]| one(rect, 1.);
    let eighth = |n: u32| n as f32 / 8.;
    let quadrants = |mask: u8| {
        let quads = [[0., 0., 0.5, 0.5], [0.5, 0., 1., 0.5], [0., 0.5, 0.5, 1.], [0.5, 0.5, 1., 1.]];
        let mut out = [([0.; 4], 0.); 4];
        let mut n = 0;
        for (ix, rect) in quads.into_iter().enumerate() {
            if mask & (1 << ix) != 0 {
                out[n] = (rect, 1.);
                n += 1;
            }
        }
        Some((out, n))
    };
    let code = c as u32;
    match code {
        0x2580 => full([0., 0., 1., 0.5]),
        0x2581..=0x2587 => full([0., 1. - eighth(code - 0x2580), 1., 1.]),
        0x2588 => full([0., 0., 1., 1.]),
        0x2589..=0x258F => full([0., 0., eighth(8 - (code - 0x2588)), 1.]),
        0x2590 => full([0.5, 0., 1., 1.]),
        0x2591..=0x2593 => one([0., 0., 1., 1.], (code - 0x2590) as f32 * 0.25),
        0x2594 => full([0., 0., 1., eighth(1)]),
        0x2595 => full([eighth(7), 0., 1., 1.]),
        // Quadrants: bit 0 top left, 1 top right, 2 bottom left, 3 bottom right.
        0x2596 => quadrants(0b0100),
        0x2597 => quadrants(0b1000),
        0x2598 => quadrants(0b0001),
        0x2599 => quadrants(0b1101),
        0x259A => quadrants(0b1001),
        0x259B => quadrants(0b0111),
        0x259C => quadrants(0b1011),
        0x259D => quadrants(0b0010),
        0x259E => quadrants(0b0110),
        0x259F => quadrants(0b1110),
        _ => None,
    }
}

/// Columns and rows that fit in `size` with the terminal font.
pub fn grid_size(size: Size<Pixels>, font: &Font, font_size: Pixels, window: &Window) -> GridSize {
    let text_system = window.text_system();
    let font_id = text_system.resolve_font(font);
    let cell_width = text_system
        .advance(font_id, font_size, 'm')
        .map(|advance| advance.width)
        .unwrap_or(font_size * 0.6);
    let line_height = (font_size * LINE_HEIGHT).round();
    GridSize {
        cols: ((size.width / cell_width).floor() as u16).max(2),
        rows: ((size.height / line_height).floor() as u16).max(1),
        cell_width,
        line_height,
    }
}

fn cell_run(cell: &Cell, color: Hsla, font: &Font) -> TextRun {
    let underline = cell
        .flags
        .intersects(Flags::ALL_UNDERLINES)
        .then(|| UnderlineStyle {
            color: Some(color),
            thickness: px(1.),
            wavy: cell.flags.contains(Flags::UNDERCURL),
        });
    let strikethrough = cell
        .flags
        .contains(Flags::STRIKEOUT)
        .then(|| StrikethroughStyle {
            color: Some(color),
            thickness: px(1.),
        });
    TextRun {
        len: cell.c.len_utf8(),
        font: Font {
            weight: if cell.flags.contains(Flags::BOLD) {
                FontWeight::BOLD
            } else {
                font.weight
            },
            style: if cell.flags.contains(Flags::ITALIC) {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            ..font.clone()
        },
        color,
        background_color: None,
        underline,
        strikethrough,
    }
}

/// A space can't join an underlined or struck-through run: it would inherit the line.
fn decorated(run: &TextRun) -> bool {
    run.underline.is_some() || run.strikethrough.is_some()
}

/// Compares a cell's style against an existing `TextRun` without cloning `Font`.
fn matches_run(run: &TextRun, cell: &Cell, color: Hsla, base_font: &Font) -> bool {
    if run.color != color {
        return false;
    }
    let weight = if cell.flags.contains(Flags::BOLD) {
        FontWeight::BOLD
    } else {
        base_font.weight
    };
    let style = if cell.flags.contains(Flags::ITALIC) {
        FontStyle::Italic
    } else {
        FontStyle::Normal
    };
    if run.font.weight != weight || run.font.style != style {
        return false;
    }
    let underlined = cell.flags.intersects(Flags::ALL_UNDERLINES);
    let undercurl = cell.flags.contains(Flags::UNDERCURL);
    match &run.underline {
        Some(u) if underlined && u.wavy == undercurl => {}
        None if !underlined => {}
        _ => return false,
    }
    let strikeout = cell.flags.contains(Flags::STRIKEOUT);
    run.strikethrough.is_some() == strikeout
}

/// Receives the text the user types, including what the system composes
/// (accents and dead keys).
struct TerminalInputHandler {
    view: Entity<TerminalView>,
    cursor_bounds: Option<Bounds<Pixels>>,
}

impl InputHandler for TerminalInputHandler {
    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut App) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.view
            .read(cx)
            .marked_text()
            .map(|text| 0..text.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| view.commit_text(text, cx));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.view.update(cx, |view, cx| view.set_marked_text(text, cx));
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| view.set_marked_text("", cx));
    }

    fn bounds_for_range(&mut self, _: Range<usize>, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        self.cursor_bounds
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut App) -> Option<usize> {
        None
    }

    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

/// Alacritty point for a mouse position, and the side of the cell.
pub fn grid_point(
    layout: GridLayout,
    position: Point<Pixels>,
    display_offset: usize,
) -> (AlacPoint, alacritty_terminal::index::Side) {
    use alacritty_terminal::index::{Column, Line, Side};
    let GridSize {
        cols,
        rows,
        cell_width,
        line_height,
    } = layout.size;
    let x = (position.x - layout.origin.x).max(px(0.));
    let y = (position.y - layout.origin.y).max(px(0.));
    let cell = x / cell_width;
    let col = (cell as usize).min(cols as usize - 1);
    let row = ((y / line_height) as usize).min(rows as usize - 1);
    // Past the last column (the right margin) counts as its right half, or
    // dragging there would leave the last column out of the selection.
    let side = if cell >= cols as f32 || cell.fract() > 0.5 { Side::Right } else { Side::Left };
    (
        AlacPoint::new(Line(row as i32 - display_offset as i32), Column(col)),
        side,
    )
}

/// The match `point` is in, if any. The cells are asked for in order, as
/// the matches are: `next`, the first not yet passed, only moves on, so
/// each match is looked at once a frame, not once a cell.
fn match_at<'a>(
    matches: &'a [(RangeInclusive<AlacPoint>, bool)],
    next: &mut usize,
    point: AlacPoint,
) -> Option<&'a (RangeInclusive<AlacPoint>, bool)> {
    while matches.get(*next).is_some_and(|(found, _)| *found.end() < point) {
        *next += 1;
    }
    matches.get(*next).filter(|(found, _)| found.contains(&point))
}

#[cfg(test)]
mod tests {
    use super::{AlacPoint, GridLayout, GridSize, Line, grid_point, match_at};
    use alacritty_terminal::index::{Column, Side};
    use gpui_kit::{point, px};

    #[test]
    fn cells_in_order_find_their_matches() {
        let at = |line, col| AlacPoint::new(Line(line), Column(col));
        let matches = vec![(at(0, 2)..=at(0, 4), false), (at(0, 9)..=at(1, 1), true), (at(3, 0)..=at(3, 0), false)];
        let mut next = 0;
        let found: Vec<Option<bool>> = [at(0, 0), at(0, 2), at(0, 4), at(0, 5), at(0, 9), at(1, 0), at(1, 1), at(2, 5), at(3, 0), at(3, 1)]
            .into_iter()
            .map(|point| match_at(&matches, &mut next, point).map(|(_, active)| *active))
            .collect();
        assert_eq!(found, [None, Some(false), Some(false), None, Some(true), Some(true), Some(true), None, Some(false), None]);
    }

    #[test]
    fn the_right_margin_selects_the_last_column_whole() {
        let layout = GridLayout {
            origin: point(px(0.), px(0.)),
            size: GridSize { cols: 10, rows: 5, cell_width: px(8.), line_height: px(16.) },
        };
        let at = |x: f32| grid_point(layout, point(px(x), px(1.)), 0);
        assert_eq!(at(81.), (AlacPoint::new(Line(0), Column(9)), Side::Right));
        assert_eq!(at(100.), (AlacPoint::new(Line(0), Column(9)), Side::Right));
        assert_eq!(at(73.), (AlacPoint::new(Line(0), Column(9)), Side::Left));
        assert_eq!(at(78.), (AlacPoint::new(Line(0), Column(9)), Side::Right));
    }
}
