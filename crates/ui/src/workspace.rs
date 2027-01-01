use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use client::Client;
use gpui_base::input::{ExecutionLine, GutterMark, LineStyle, ScrollbarMark, TabSize};
use proto::{CommitInfo, GitOp, LspLocation, LspOp, PortInfo, Request, Response, SearchHit};

use gpui_kit::component::{
    ActiveTheme as _, h_flex, h_resizable, v_resizable,
    input::{self, Editor, EditorState, InputEvent, Position, RangeDecoration, RangeDecorationCollection, RangeDecorationStyle, RopeExt as _},
    menu::{ContextMenuExt as _, PopupMenu},
    native_menu::NativeMenu,
    resizable_panel,
    text::{TextView, TextViewState},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{prelude::FluentBuilder as _, *};

use crate::{
    CloseAllTabs, CloseTab, CollapseFileTree, RefreshFiles, MaximizeTerminals, MoveTerminals, NewTerminal, NextTab, PrevTab, Save, SaveAs, ShowChanges, ShowFiles, ShowGraph,
    OpenChanges, ShowFileHistory,
    FocusNext, FocusPrevious, FocusPaneDown, FocusPaneLeft, FocusPaneRight, FocusPaneUp, ShowOutline, ShowReferences, ShowSearch,
    SplitDown, SplitRight, ToggleMarkdownSource, ToggleSidePanel, ZoomInPreview, ZoomOutPreview, ResetPreviewZoom, ExportPreviewPdf, FitPreviewDiagrams,
    ToggleTerminals, OpenFileFinder, OpenFile, NewFile, NextResult, PrevResult, FindNext, FindPrevious, GoToDefinition, FindReferences, RenameSymbol, NavigateBack, NavigateForward,
    GoToLine, GoToSymbol, GoToWorkspaceSymbol, OpenPreviewToSide, SplitEditorDown, SplitEditorRight, ToggleWordWrap, FormatDocument,
    DiffLayoutOneColumn, DiffLayoutSideBySide, OpenDiffFile, ToggleWholeFile,
    changes::{self, ChangesEvent, ChangesPanel},
    history::{HistoryEvent, HistoryView},
    commit_view::CommitViewEvent,
    definition,
    completion::Completions,
    editing::{self, DuplicateLineDown, DuplicateLineUp, MoveLineDown, MoveLineUp, SelectNextOccurrence},
    config::{self, Config, DiffLayout, Panel, SavedTab, Session, TextArea, UiText},
    debug::{self, DebugEvent, DebugView, Debugger, EditKind},
    notes::NotesPanel,
    DebugContinue, DebugPause, DebugRestart, DebugStop, RunToCursor, SetNextStatement, StepInto, StepOut, StepOver,
    AddConditionalBreakpoint, AddLogpoint, AddToWatch, EvaluateInConsole, ToggleBreakpoint, ToggleDebugPanel, ToggleNotes,
    diff,
    picker::{Picker, PickerEvent},
    search::{SearchEvent, SearchPanel},
    signature::{self, SignatureHint},
    outline::{OutlineEvent, OutlinePanel},
    symbol_picker::{self, SymbolPicker, SymbolPickerEvent},
    file_tree::{FileTree, FileTreeEvent},
    language, menu,
    splits::{Axis, Direction},
    terminals::{PanelTab, TerminalArea, TerminalAreaEvent},
};

mod tab_drag;
mod layout;
mod activity;
mod markdown_images;
mod diagram;
mod pdf;
mod commands;
mod pages;
mod debugging;
mod diffs;
mod edits;
pub(crate) use edits::EditEvent;
mod files;
mod navigation;
mod render;
mod preview_find;
mod tabs;
mod untitled;
#[cfg(test)]
pub(crate) mod autosave_tests;
#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod files_tests;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod new_file_tests;
#[cfg(test)]
mod tab_menu_tests;
use tab_drag::{EditorDrop, TabDrag, TabDragPreview};
use layout::Panels;
pub(crate) use layout::{WorkspacesPanel, title as panel_title};
pub(crate) use activity::{ACTIVITY_WIDTH, Badge, Item, OnActivity, TaskBadges, activity_bar};

actions!(preview, [PageUp, PageDown]);

/// Keys for a Markdown preview: they only apply while one has focus.
pub fn preview_keymap() -> Vec<KeyBinding> {
    let context = Some("TextView");
    vec![
        KeyBinding::new("pageup", PageUp, context),
        KeyBinding::new("pagedown", PageDown, context),
    ]
}

/// Scrolls a Markdown preview by `pages` of its height, up if negative.
pub(crate) fn scroll_preview_page(view: &Entity<TextViewState>, pages: f32, cx: &mut App) {
    view.update(cx, |text, cx| {
        let list = text.list_state();
        let height = list.viewport_bounds().size.height;
        if height <= px(0.) {
            return;
        }
        let current = -list.scroll_px_offset_for_scrollbar().y;
        let max = list.max_offset_for_scrollbar().y;
        let target = (current + height * 0.9 * pages).clamp(px(0.), max);
        list.scroll_by(target - current);
        cx.notify();
    });
}

enum Content {
    Loading,
    Ready,
    Failed(SharedString),
}

/// An empty result is normal (no definition, no suggestions, outside a call).
/// Only a missing server or a failed request makes the LSP unavailable.
#[derive(Default)]
struct LspStatus {
    problem: Option<SharedString>,
}

impl LspStatus {
    fn observe(&mut self, response: &anyhow::Result<Response>) {
        match response {
            Err(error) => self.problem = Some(format!("{error:#}").into()),
            Ok(
                Response::Lsp { server, .. }
                | Response::Completions { server, .. }
                | Response::Symbols { server, .. },
            ) => {
                self.problem = server.is_none().then(|| "No language server is available for this file.".into());
            }
            Ok(Response::Signature(Some(_))) => self.problem = None,
            Ok(Response::Resolved { detail, documentation }) if detail.is_some() || documentation.is_some() => {
                self.problem = None;
            }
            // Signature(None) and an unresolved item don't say whether a
            // server exists, so they mustn't hide a previous failure.
            _ => {}
        }
    }
}

impl FileTab {
    fn rendered(&self) -> Option<&Entity<TextViewState>> {
        self.markdown.as_ref().filter(|_| !self.show_source)
    }

    /// The tab that holds the file itself (its saved text, whether it has
    /// changes, its blame): not a diff or another view of it.
    fn is_file(&self) -> bool {
        self.diff.is_none() && !self.view && !self.doc
    }

    /// The file or one of its views, in either group.
    fn shows_file(&self, path: &Path) -> bool {
        self.diff.is_none() && self.path == path
    }

    /// The rendered Markdown's text size, zoomed.
    fn preview_font_size(&self, cx: &App) -> f32 {
        Config::get(cx).font_size(TextArea::Preview) * self.zoom.get()
    }

    /// A doc's text, rendered.
    fn show_doc(&mut self, text: String, window: &mut Window, cx: &mut App) {
        self.content = Content::Ready;
        self.saved = text.clone();
        self.show_source = false;
        self.preview(&text, window, cx);
        self.editor.update(cx, |state, cx| state.set_value(text, window, cx));
    }

    /// Shows Markdown `text` in its rendered view, and lets go of the
    /// diagrams it no longer shows: each edit of one is a new image.
    fn preview(&self, text: &str, window: &mut Window, cx: &mut App) {
        let Some(markdown) = &self.markdown else { return };
        let fit = self.fit.get().then(|| self.fitted.get()).filter(|width| *width > 0.0);
        let text = diagram::with_diagrams(text, self.preview_font_size(cx), fit);
        self.previewed.update(cx, |images, cx| images.keep_shown(&text, window, cx));
        markdown.update(cx, |view, cx| view.set_text(&text, cx));
    }
}

struct FileTab {
    path: PathBuf,
    /// An image is shown instead of the text.
    image: Option<Arc<RenderImage>>,
    /// Its encoded bytes and format, kept to copy to the clipboard.
    image_source: Option<Arc<Image>>,
    /// The images its Markdown's previews loaded, shared with its other
    /// views like `markdown`.
    previewed: Entity<markdown_images::PreviewImages>,
    editor: Entity<EditorState>,
    /// Rendered view of a Markdown file.
    markdown: Option<Entity<TextViewState>>,
    /// For Markdown, the source is shown instead of the rendered view.
    show_source: bool,
    /// How much its rendered Markdown is zoomed, shared with its other
    /// views like `markdown`.
    zoom: Rc<Cell<f32>>,
    /// Its diagrams wider than the preview are drawn to fit it, shared
    /// like `zoom`.
    fit: Rc<Cell<bool>>,
    /// The width of its preview's text as last drawn: its own, as each
    /// view of the file has its width.
    column: Cell<f32>,
    /// The width its diagrams were drawn to fit, shared like `zoom`: the
    /// narrowest of its views shown (see `fit_previews`); 0, none yet.
    fitted: Rc<Cell<f32>>,
    content: Content,
    lsp_status: LspStatus,
    /// Text as it is on disk, to tell whether there are unsaved changes.
    saved: String,
    /// The text on disk, if it changed there while this had unsaved
    /// changes: saving asks before overwriting it.
    on_disk: Option<String>,
    /// Its file was deleted on disk while open: the tab says so, as VS
    /// Code's, until it's there again (saving puts it back).
    deleted: bool,
    /// Serialize writes so rapid focus changes cannot save an older version last.
    save_lock: Arc<smol::lock::Mutex<()>>,
    dirty: bool,
    preview: bool,
    /// Closing it with unsaved changes is asking whether to save them.
    asking_close: bool,
    /// Where to put the cursor once loading finishes.
    goto: Option<Position>,
    /// And, with it, the other end of a range to select (`den show`).
    select_to: Option<Position>,
    /// Once loaded, focus goes to this tab (not if it was opened as a preview
    /// from the tree, which keeps the keyboard).
    grab_focus: bool,
    /// Tab showing a file's diff (read-only), not the file itself.
    diff: Option<DiffOf>,
    /// A file's diff shown side by side: `editor` has the new side.
    old: Option<OldSide>,
    /// A view of its own instead of a file (it's a `doc` too).
    page: Option<pages::Page>,
    /// Reopened on returning to the task: if the file is gone, it closes itself.
    restored: bool,
    /// Who last changed each line, as it was on disk when read or saved.
    blame: Option<Arc<Blame>>,
    /// Highlight of the occurrences of the word under the cursor, and the
    /// selections it was computed for.
    occurrences: Option<RangeDecorationCollection>,
    occurrences_for: Vec<editing::Selection>,
    /// Looking for them, in the background: a big file doesn't slow typing.
    occurrences_task: Option<Task<()>>,
    /// What the workspace last drew from the editor.
    look: EditorLook,
    /// How many reads of its file (or diff) and of its blame were asked
    /// for: only the answer to the last one is shown (see `begin_read`).
    reading: u64,
    blaming: u64,
    /// The editor group it's in: 0, or 1 for the second one of a split.
    group: usize,
    /// When it was last shown: a group shows its most recent tab.
    shown: u64,
    /// Another view of a file open in another tab (the other group): its own
    /// editor, kept in sync with the file's, and the same rendered Markdown.
    view: bool,
    /// A page of the app's own (the shortcuts guide), with no file behind
    /// it: read-only, never saved, not reopened with the session.
    doc: bool,
    /// A doc a program showed (`den doc`): reopened with the session, its
    /// text kept with it.
    kept: bool,
    /// Text of a `den edit`, with no file behind it: saving hands it back.
    external: Option<edits::External>,
    /// The text as of its last change, once read: what an edit changed
    /// moves the breakpoints.
    text: Option<input::Rope>,
    /// The preview it took the place of, still drawn while this one loads:
    /// the area doesn't go blank between one file and the next.
    stand_in: Option<Box<FileTab>>,
    _subscriptions: Vec<Subscription>,
}

/// What the workspace draws from an editor: the cursor's place in the
/// status bar, the blame at its line, the debugger's values by the lines in
/// view, all placed by its layout. The text's length stands for the text:
/// an edit that keeps the length almost always moves the cursor.
#[derive(Default, PartialEq)]
struct EditorLook {
    selections: Vec<editing::Selection>,
    scroll: Point<Pixels>,
    bounds: Bounds<Pixels>,
    len: usize,
}

impl EditorLook {
    fn of(state: &EditorState) -> Self {
        Self {
            selections: state.selections(),
            scroll: state.scroll_offset(),
            bounds: state.input_bounds(),
            len: state.text().len(),
        }
    }
}

/// The old side of a side-by-side diff, which scrolls with the new one, and
/// the changes within lines of both.
struct OldSide {
    editor: Entity<EditorState>,
    marks: Option<(RangeDecorationCollection, RangeDecorationCollection)>,
    /// Both sides in one column, shown unless side by side is chosen.
    inline: Entity<EditorState>,
    inline_marks: Option<RangeDecorationCollection>,
    /// Whether the old side, the new one and the column have text selected,
    /// for their menus' Copy (see `diff_menu`).
    selected: [Rc<Cell<bool>>; 3],
    /// The diff with the whole file, and whether it shows so: by default
    /// only the changes, with what's far from them folded.
    sides: diff::SideBySide,
    whole: bool,
    _subscriptions: Vec<Subscription>,
}

/// Shows every diff as `layout` from now on, those open too.
pub(crate) fn set_diff_layout(layout: DiffLayout, cx: &mut App) {
    Config::update(cx, |config| config.diff_layout = layout);
    cx.refresh_windows();
}

/// How diffs show, checked as chosen: their menus start with this.
fn diff_layouts(cx: &App) -> [(&'static str, bool, Box<dyn Action>); 2] {
    let layout = Config::get(cx).diff_layout;
    [
        ("Side by Side", layout == DiffLayout::SideBySide, Box::new(DiffLayoutSideBySide)),
        ("One Column", layout == DiffLayout::OneColumn, Box::new(DiffLayoutOneColumn)),
    ]
}

/// The right-click menu of a diff's text: how diffs show (`layouts`, if
/// it has two sides, and `whole`, the file around the changes), Open File
/// (`open`) and what reads it; nothing that edits. The menu is built while the editor is mid-update and can't read
/// it: whether it has text selected comes in `selected`, or Copy is always
/// enabled.
fn diff_menu(mut menu: NativeMenu, layouts: Option<bool>, open: bool, selected: Option<&Cell<bool>>, cx: &App) -> NativeMenu {
    if let Some(whole) = layouts {
        for (label, checked, action) in diff_layouts(cx) {
            menu = menu.menu_with_check(label, checked, action);
        }
        menu = menu.separator().menu(if whole { "Show Only Changes" } else { "Show Whole File" }, Box::new(ToggleWholeFile)).separator();
    }
    if open {
        menu = menu.menu("Open File", Box::new(OpenDiffFile)).separator();
    }
    menu.menu_with_disabled("Copy", selected.is_some_and(|selected| !selected.get()), Box::new(input::Copy))
        .menu("Select All", Box::new(input::SelectAll))
}

/// `git blame` of a file: `lines[i]` indexes `commits`, `None` if uncommitted.
struct Blame {
    commits: Vec<CommitInfo>,
    lines: Vec<Option<u32>>,
}

/// A place in the jump history.
#[derive(Clone, PartialEq)]
struct Place {
    path: PathBuf,
    position: Position,
}

/// An editor, its selections and its scroll.
type Origin = (Entity<EditorState>, Vec<(usize, usize)>, Point<Pixels>);

/// Cmd-Shift-O or Cmd-Shift-T, while open.
struct SymbolSearch {
    picker: Entity<SymbolPicker>,
    /// The editor in front, its selections and scroll: what Esc goes back to.
    origin: Option<Origin>,
    /// The workspace's symbols being asked for.
    request: Task<()>,
    _subscription: Subscription,
}

/// What the language servers are asked about the code in front, as it's
/// typed or with F12 and Shift-F12.
struct Lsp {
    /// The signature of the call being typed, and where it was last asked for.
    signature: Option<SignatureHint>,
    signature_at: Option<Position>,
    signature_task: Task<()>,
    /// The file last sent to `LspOp::Warm` on the current agent connection.
    warmed: Option<PathBuf>,
    /// The last F12 or Shift-F12, and the search for the word when there's
    /// no language server: a new one drops them, so a slow answer doesn't
    /// move the cursor or replace the References after a newer one.
    request: Task<()>,
    word_search: Task<()>,
}

impl Default for Lsp {
    fn default() -> Self {
        Self {
            signature: None,
            signature_at: None,
            signature_task: Task::ready(()),
            warmed: None,
            request: Task::ready(()),
            word_search: Task::ready(()),
        }
    }
}

/// Places remembered for going back.
const MAX_PLACES: usize = 100;

/// How faint the logo of an empty editor (and of a window with none) is.
pub(crate) const EMPTY_LOGO_OPACITY: f32 = 0.3;

/// What an empty editor offers below the logo, as VS Code does: a few
/// shortcuts, with the keys they have now (those a plain editor has, in one).
fn empty_hints(plain: bool, cx: &App) -> impl IntoElement {
    const HINTS: &[(&str, &str)] = &[
        ("OpenCommandPalette", "Show All Commands"),
        ("OpenFileFinder", "Go to File"),
        ("ShowSearch", "Find in Files"),
        ("NewFile", "New File"),
        ("NewTerminal", "New Terminal"),
    ];
    let theme = cx.theme();
    v_flex().w(px(320.)).max_w_full().gap_2().text_ui(cx).text_color(theme.muted_foreground).children(
        HINTS.iter().filter(|(id, _)| !plain || crate::shortcuts::in_plain_editor(id)).filter_map(|(id, label)| {
            let shortcut = crate::shortcuts::SHORTCUTS.iter().find(|shortcut| shortcut.id == *id)?;
            let keys = crate::shortcuts::keys(shortcut, cx)?;
            Some(h_flex().justify_between().gap_4().child(*label).child(component::kbd::Kbd::new(keys)))
        }),
    )
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct DiffOf {
    /// Relative to the task's folder.
    file: String,
    /// What changed in a commit (hash and short hash), not in the folder.
    commit: Option<(String, String)>,
    /// The file as it was in `commit`, not its diff.
    source: bool,
}

impl DiffOf {
    fn commit(commit: String, short: String, file: String, source: bool) -> Self {
        Self { file, commit: Some((commit, short)), source }
    }
}

pub struct Workspace {
    root: PathBuf,
    /// What was read of commits (they don't change): going back to one, or
    /// to one read ahead, shows it at once.
    commit_texts: HashMap<DiffOf, String>,
    /// The commit HEAD was at when last looked: the blames are of it.
    head: Option<String>,
    /// What of it shows (see `layout::Panels`).
    panels: Panels,
    /// A debug session runs (connecting or connected): the debugging layout
    /// and panels are in use.
    debugging: bool,
    /// What the panels are shown for: editing, debugging or the history.
    mode: layout::Mode,
    /// The panels of the modes not in use, as they left them.
    kept_shown: HashMap<layout::Mode, layout::Shown>,
    /// The task's key in `config.json`, to remember what was open.
    session_key: String,
    /// Last session's tabs were already reopened (nothing is saved before that).
    restored: bool,
    focus_handle: FocusHandle,
    /// The app's workspaces panel.
    workspaces: Option<Entity<WorkspacesPanel>>,
    /// The app's agents panel (see `set_agents`).
    agents: Option<Entity<WorkspacesPanel>>,
    /// The app's tasks' state, on the activity bar's icons.
    badges: TaskBadges,
    file_tree: Entity<FileTree>,
    terminals: Entity<TerminalArea>,
    terminals_maximized: bool,
    /// The window's Terminal Mode, shared with it and its other workspaces
    /// (see `set_terminal_mode`): only the terminals, with the workspaces
    /// and the agents beside them.
    terminal_mode: Rc<Cell<bool>>,
    /// A plain editor (see `set_plain`), and the side panel it shows: the
    /// files, the search or none.
    plain: bool,
    /// The find bar of a Markdown preview, while it's open.
    preview_find: Option<preview_find::PreviewFind>,
    plain_side: Option<Panel>,
    /// The columns.
    split: config::Split,
    /// The code and, while it's their place, the terminals under it.
    rows: config::Split,
    width: Pixels,
    /// The checked-out branch, from the workspaces list (see `set_branch`).
    branch: Option<String>,
    client: Option<Arc<Client>>,
    /// The file and selections Claude Code in this workspace's terminals
    /// was last told of, and the telling, a moment after they change (see
    /// `report_ide_selection`).
    ide_reported: Option<(PathBuf, Vec<(usize, usize)>)>,
    ide_report: Option<Task<()>>,
    /// The agent reports the root's changes while this lives.
    fs_watch: Option<client::Watch>,
    /// And those of each open file, which the root's may not report: git
    /// ignores it, or it's elsewhere.
    file_watches: HashMap<PathBuf, client::Watch>,
    /// The window it's drawn in: what a save finds changed on disk asks there.
    window: AnyWindowHandle,
    /// On this machine (not on a server).
    local: bool,
    changes: Entity<ChangesPanel>,
    /// The Graph tab.
    graph: Entity<HistoryView>,
    search: Entity<SearchPanel>,
    /// References panel: the latest F12 (with several targets) or Shift-F12.
    references: Entity<SearchPanel>,
    outline: Entity<OutlinePanel>,
    /// What the outline's symbols were last asked for: the editor, its
    /// `revision` and length (which a load changes).
    outline_of: Option<(EntityId, u64, usize)>,
    outline_task: Task<()>,
    /// Counts the edits of every tab, for the outline to know it's out of date.
    revision: u64,
    finder: Option<(Entity<Picker>, Subscription)>,
    /// Cmd-Shift-O or Cmd-Shift-T, while open.
    symbols: Option<SymbolSearch>,
    /// Where you were before each jump (F12, results, Cmd-P…), to go back
    /// with Ctrl-Opt-←; and what was undone, to go forward with Ctrl-Opt-→.
    back: Vec<Place>,
    forward: Vec<Place>,
    /// Going back or forward: that jump isn't recorded.
    navigating: bool,
    /// The task's file list for Cmd-P (refreshed each time it opens).
    files: Arc<Vec<String>>,
    /// The list was asked for once already: the first Cmd-P finds it ready.
    files_asked: bool,
    tabs: Vec<FileTab>,
    /// What each `den edit` hears from its tab.
    edits: HashMap<u64, smol::channel::Receiver<edits::EditEvent>>,
    /// The active tab of the focused group (the one keys and commands act on).
    active: Option<usize>,
    /// The code area split in two groups of tabs, and which one has the focus.
    editor_split: Option<Axis>,
    /// Preview of a tab drop over an editor group's content.
    editor_drop: Option<(usize, EditorDrop)>,
    group: usize,
    /// Counter for `FileTab::shown`.
    shown: u64,
    /// Word wrap as applied to the tabs (it follows the config).
    word_wrap: bool,
    /// The indentation applied to files that don't show their own (see
    /// `apply_tab`): its size and whether it's tabs.
    tab: (usize, bool),
    message: Option<SharedString>,
    /// The wheel's or the pinch's zoom not yet a whole step, and the
    /// editor of the preview it's over.
    zoom_gesture: (Option<EntityId>, f32),
    /// The previews shown that fit their width, as last seen; when what
    /// they fit last changed; and a fit waiting for widths to stop
    /// changing.
    fit_shown: Vec<tabs::FitView>,
    fit_moved: Option<std::time::Instant>,
    refit: Option<Task<()>>,
    /// On a server, ports the task's terminals are listening on.
    ports: Vec<PortInfo>,
    lsp: Lsp,
    debugger: Entity<Debugger>,
    /// Its parts with a panel or a tab of their own.
    debug_view: Entity<DebugView>,
    debug_hover: Entity<debug::hover::HoverCard>,
    notes: Entity<NotesPanel>,
    /// The terminal the tests run in, reused by the next one.
    test_term: Option<proto::TermId>,
    _subscriptions: Vec<Subscription>,
}

/// How often a task on a server checks which ports its terminals opened.
const PORTS_REFRESH: std::time::Duration = std::time::Duration::from_secs(3);

impl Workspace {
    pub fn new(
        root: PathBuf,
        agent: Option<Arc<Client>>,
        local: bool,
        session_key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let file_tree = cx.new(|cx| FileTree::new(root.clone(), agent.clone(), local, cx));
        let has_agent = agent.is_some();
        let terminals = cx.new(|cx| TerminalArea::new(root.clone(), agent.clone(), local, cx));
        let changes = cx.new(|_| ChangesPanel::new(root.clone(), agent.clone(), local));
        let graph = cx.new(|cx| HistoryView::new(root.clone(), agent.clone(), window, cx));
        let search = cx.new(|cx| SearchPanel::new(root.clone(), agent.clone(), window, cx));
        let references = cx.new(|cx| SearchPanel::references(root.clone(), window, cx));
        let outline = cx.new(|_| OutlinePanel::new());
        let debugger = cx.new(|cx| Debugger::new(root.clone(), agent.clone(), session_key.clone(), window, cx));
        let debug_hover = cx.new(|cx| debug::hover::HoverCard::new(debugger.clone(), cx));
        let debug_view = layout::debug_view(&debugger, cx);
        let notes = cx.new(|cx| NotesPanel::new(session_key.clone(), window, cx));
        // The tests' Run and Debug come from the launch file.
        debugger.update(cx, |debugger, cx| debugger.refresh_launches(cx));
        let subscriptions = vec![
            cx.subscribe_in(&debugger, window, Self::on_debug_event),
            cx.subscribe_in(&outline, window, Self::on_outline),
            cx.observe(&debugger, |this, debugger, cx| {
                let debugging = debugger.read(cx).is_shown();
                this.debug_changed(debugging, cx);
                cx.notify();
            }),
            // The dot on its tab and icon, when it fills or empties.
            cx.observe(&notes, |_, _, cx| cx.notify()),
            // The count on the changes' icon.
            cx.observe(&changes, {
                let mut last = 0;
                move |_, changes, cx| {
                    let count = changes.read(cx).count();
                    if count != last {
                        last = count;
                        cx.notify();
                    }
                }
            }),
            cx.observe_self(|this, cx| this.remember(cx)),
            // Its tabs' images go with it (see `release_image`).
            cx.on_release(|this, cx| {
                for tab in &this.tabs {
                    if let Some(image) = &tab.image {
                        cx.drop_image(image.clone(), None);
                    }
                    if let Some(image) = tab.stand_in.as_ref().and_then(|stand_in| stand_in.image.as_ref()) {
                        cx.drop_image(image.clone(), None);
                    }
                }
            }),
            cx.subscribe_in(
                &file_tree,
                window,
                |this, _, event: &FileTreeEvent, window, cx| match event {
                    FileTreeEvent::SaveAs { path } => this.named_in_tree(path.clone(), window, cx),
                    FileTreeEvent::Open { path, pin } => this.open_with(path.clone(), *pin, *pin, window, cx),
                    FileTreeEvent::Renamed { from, to } => this.renamed(from, to, cx),
                    FileTreeEvent::Trashed { path } => this.trashed(path, window, cx),
                    FileTreeEvent::ShowHistory { path, dir } => this.show_history(path, *dir, window, cx),
                    FileTreeEvent::OpenTerminal { dir } => {
                        this.show_panel(Panel::Terminals, cx);
                        this.terminals.update(cx, |terminals, cx| terminals.new_terminal_in(dir.clone(), window, cx));
                    }
                    FileTreeEvent::OpenToSide { path } => this.open_to_side(path.clone(), window, cx),
                    FileTreeEvent::FindInFolder { dir } => this.find_in_folder(dir, window, cx),
                    FileTreeEvent::Error(message) => {
                        this.message = Some(message.clone());
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &terminals,
                window,
                |this, _, event: &TerminalAreaEvent, window, cx| match event {
                    TerminalAreaEvent::Hide => this.set_terminals_visible(false, window, cx),
                    TerminalAreaEvent::OpenPath { path, line, column, end } => {
                        this.open_terminal_path(path.clone(), *line, *column, *end, window, cx)
                    }
                    TerminalAreaEvent::Message(message) => {
                        this.message = Some(message.clone());
                        cx.notify();
                    }
                    TerminalAreaEvent::ShowPanel(Some(panel)) => this.show_panel(*panel, cx),
                    TerminalAreaEvent::ShowPanel(None) => this.show_panel(Panel::Terminals, cx),
                    TerminalAreaEvent::ClosePanel(panel) => this.hide_panel(*panel, cx),
                    // In Terminal Mode, the code isn't there to take it.
                    TerminalAreaEvent::FocusLeft if this.is_shown(Panel::Code, cx) => this.focus_ide(window, cx),
                    TerminalAreaEvent::FocusLeft => this.focus_handle.focus(window, cx),
                    TerminalAreaEvent::DebugTerminal(view) => {
                        this.debugger.update(cx, |debugger, cx| debugger.set_terminal_view(view.clone(), cx));
                    }
                },
            ),
            cx.subscribe_in(&changes, window, Self::on_git_event),
            cx.subscribe_in(&graph, window, Self::on_graph_event),
            cx.subscribe_in(&search, window, |this, search, event: &SearchEvent, window, cx| match event {
                SearchEvent::Open { file, line, column, pin } => {
                    let goto = Position::new(line.saturating_sub(1), *column);
                    this.open_at_with(this.root.join(file), goto, *pin, *pin, window, cx);
                }
                SearchEvent::Reveal { file } => this.reveal_in_tree(&this.root.join(file), cx),
                SearchEvent::Replace { files } => {
                    let dirty: HashSet<PathBuf> = this.tabs.iter().filter(|tab| tab.dirty).map(|tab| tab.path.clone()).collect();
                    let (skipped, files): (Vec<String>, Vec<String>) =
                        files.iter().cloned().partition(|file| dirty.contains(&this.root.join(file)));
                    search.update(cx, |search, cx| search.replace(files, skipped.len(), cx));
                }
            }),
            // Paths outside the task (the standard library) are absolute.
            cx.subscribe_in(&references, window, |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Open { file, line, column, pin } => {
                    let goto = Position::new(line.saturating_sub(1), *column);
                    this.open_at_with(this.root.join(file), goto, *pin, *pin, window, cx);
                }
                SearchEvent::Reveal { file } => this.reveal_in_tree(&this.root.join(file), cx),
                SearchEvent::Replace { .. } => {}
            }),
        ];
        // the debugger's terminal goes to its console, not to a tab
        let debug_term = debugger.read(cx).terminal();
        terminals.update(cx, |terminals, cx| {
            terminals.set_debug_term(debug_term);
            terminals.restore(window, cx);
        });
        if has_agent {
            changes.update(cx, |changes, cx| changes.mark_stale(cx));
        }
        let focus_handle = cx.focus_handle();
        // Disk changes are watched by the agent on the task's machine.
        let fs_watch = agent.as_ref().map(|client| Self::watch_fs(&root, client, window, cx));
        let message = (!has_agent).then(|| "No agent: no files or terminals".into());
        if !local {
            Self::watch_ports(cx);
        }
        Self {
            commit_texts: HashMap::new(),
            head: None,
            root,
            panels: Panels::new(),
            debugging: false,
            mode: layout::Mode::Editing,
            kept_shown: HashMap::new(),
            session_key,
            restored: false,
            ide_reported: None,
            ide_report: None,
            focus_handle,
            workspaces: None,
            agents: None,
            badges: TaskBadges::default(),
            file_tree,
            terminals,
            terminals_maximized: false,
            terminal_mode: Rc::new(Cell::new(false)),
            plain: false,
            preview_find: None,
            plain_side: None,
            split: config::Split::new(cx),
            rows: config::Split::new(cx),
            width: px(0.),
            branch: None,
            client: agent,
            fs_watch,
            file_watches: HashMap::new(),
            window: window.window_handle(),
            local,
            changes,
            graph,
            search,
            references,
            outline,
            outline_of: None,
            outline_task: Task::ready(()),
            revision: 0,
            finder: None,
            symbols: None,
            back: Vec::new(),
            forward: Vec::new(),
            navigating: false,
            files: Arc::default(),
            files_asked: false,
            tabs: Vec::new(),
            edits: HashMap::new(),
            active: None,
            editor_split: None,
            editor_drop: None,
            group: 0,
            shown: 0,
            word_wrap: Config::get(cx).word_wrap,
            tab: (Config::get(cx).tab().tab_size, Config::get(cx).tab().hard_tabs),
            message,
            zoom_gesture: (None, 0.0),
            fit_shown: Vec::new(),
            fit_moved: None,
            refit: None,
            ports: Vec::new(),
            lsp: Lsp::default(),
            debugger,
            debug_view,
            debug_hover,
            notes,
            test_term: None,
            _subscriptions: subscriptions,
        }
    }

    /// Keeps `ports` up to date with what the task's terminals listen on,
    /// for as long as the workspace lives.
    fn watch_ports(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((client, group)) = this.update(cx, |this, _| {
                    (this.client.clone(), this.root.to_string_lossy().into_owned())
                }) else {
                    break;
                };
                if let Some(client) = client
                    && let Ok(Response::Ports(ports)) = client.request(Request::Ports).await
                {
                    let ports: Vec<PortInfo> = ports.into_iter().filter(|info| info.group == group).collect();
                    let alive = this.update(cx, |this, cx| {
                        if this.ports != ports {
                            this.ports = ports;
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(PORTS_REFRESH).await;
            }
        })
        .detach();
    }

    /// Opens a port of the server in the browser, forwarded over SSH.
    fn open_port(&mut self, port: u16, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let url = format!("http://localhost:{port}/");
            let result = cx.background_spawn(async move { client.local_url(&url) }).await;
            this.update(cx, |this, cx| match result {
                Ok(url) => cx.open_url(&url),
                Err(err) => {
                    this.message = Some(format!("{err:#}").into());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reopens what was open last time, without stealing focus. A plain
    /// editor neither reopens nor saves anything.
    pub fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.plain {
            return;
        }
        let session = Config::get(cx)
            .sessions
            .get(&self.session_key)
            .cloned()
            .unwrap_or_default();
        self.editor_split = session.split;
        self.restore_panels(session.shows);
        // The changes, if they show from the start, read now, not when shown.
        if self.client.is_some() && self.is_shown(Panel::Changes, cx) {
            self.changes.update(cx, |changes, cx| changes.shown(cx));
        }
        for saved in session.tabs {
            if self.restore_page(&saved, window, cx) {
                continue;
            }
            if let Some(text) = saved.doc {
                let mut tab = self.doc_tab(&saved.path, true, window, cx);
                tab.group = saved.group.min(1);
                tab.show_doc(text, window, cx);
                self.tabs.push(tab);
                continue;
            }
            // The same file twice: the second is a view of the first.
            if let Some(file) = self.tabs.iter().position(|tab| tab.path == saved.path) {
                let view = self.new_view(file, saved.group.min(1), true, window, cx);
                self.tabs[view].goto = Some(Position::new(saved.line, saved.column));
                continue;
            }
            let mut tab = self.new_tab(saved.path.clone(), false, window, cx);
            tab.grab_focus = false;
            tab.restored = true;
            tab.goto = Some(Position::new(saved.line, saved.column));
            tab.group = saved.group.min(1);
            self.tabs.push(tab);
            self.load(saved.path, false, window, cx);
        }
        self.normalize_groups();
        self.active = session
            .active
            .filter(|ix| *ix < self.tabs.len())
            .or((!self.tabs.is_empty()).then_some(0));
        if let Some(ix) = self.active {
            self.group = self.tabs[ix].group;
            self.mark_shown(ix);
            let (path, doc) = (self.tabs[ix].path.clone(), self.tabs[ix].doc);
            if !doc {
                self.file_tree.update(cx, |tree, cx| tree.reveal(&path, cx));
            }
        }
        // The graph, if it reopened in front, reads now.
        if self.graph_visible() {
            self.graph.update(cx, |graph, cx| graph.shown(cx));
        }
        self.restored = true;
        cx.notify();
    }

    /// What is open now (excluding diff tabs).
    fn session(&self, cx: &App) -> Session {
        let mut session = Session {
            split: self.editor_split,
            shows: Some(self.saved_panels()),
            ..Session::default()
        };
        // A page is a doc that opens again; the shortcuts guide isn't.
        // So is a `den doc`, with its text.
        for (ix, tab) in self.tabs.iter().enumerate().filter(|(_, tab)| tab.diff.is_none() && !tab.has_no_file() && (!tab.doc || tab.page.is_some() || tab.kept)) {
            if self.active == Some(ix) {
                session.active = Some(session.tabs.len());
            }
            if let Some(page) = &tab.page {
                session.tabs.push(SavedTab { path: page.saved_path(), line: 0, column: 0, group: tab.group, doc: None });
                continue;
            }
            if tab.kept {
                session.tabs.push(SavedTab { path: tab.path.clone(), line: 0, column: 0, group: tab.group, doc: Some(tab.saved.clone()) });
                continue;
            }
            // If it hasn't loaded yet, the right cursor is the one it's headed to.
            let cursor = tab.goto.unwrap_or_else(|| tab.editor.read(cx).cursor_position());
            session.tabs.push(SavedTab {
                path: tab.path.clone(),
                line: cursor.line,
                column: cursor.character,
                group: tab.group,
                doc: None,
            });
        }
        session
    }

    /// Checks whether `saved` already matches the current session without
    /// cloning tab paths or `den doc` contents.
    fn session_matches(&self, saved: &Session, cx: &App) -> bool {
        if saved.split != self.editor_split || saved.shows.as_ref() != Some(&self.saved_panels()) {
            return false;
        }
        let mut active = None;
        let mut saved_iter = saved.tabs.iter();
        for (ix, tab) in self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.diff.is_none() && !tab.has_no_file() && (!tab.doc || tab.page.is_some() || tab.kept))
        {
            let Some(saved_tab) = saved_iter.next() else {
                return false;
            };
            if self.active == Some(ix) {
                active = Some(saved.tabs.len() - saved_iter.len() - 1);
            }
            if saved_tab.group != tab.group {
                return false;
            }
            if let Some(page) = &tab.page {
                if saved_tab.path != page.saved_path() || saved_tab.line != 0 || saved_tab.column != 0 || saved_tab.doc.is_some() {
                    return false;
                }
                continue;
            }
            if tab.kept {
                if saved_tab.path != tab.path
                    || saved_tab.line != 0
                    || saved_tab.column != 0
                    || saved_tab.doc.as_deref() != Some(tab.saved.as_str())
                {
                    return false;
                }
                continue;
            }
            let cursor = tab.goto.unwrap_or_else(|| tab.editor.read(cx).cursor_position());
            if saved_tab.path != tab.path
                || saved_tab.line != cursor.line
                || saved_tab.column != cursor.character
                || saved_tab.doc.is_some()
            {
                return false;
            }
        }
        saved_iter.next().is_none() && saved.active == active
    }

    /// Saves what's open if it changed. Opening, closing or switching tabs is
    /// saved right away; cursor moves, with the next save.
    fn remember(&mut self, cx: &mut Context<Self>) {
        if !self.restored {
            return;
        }
        // Most notifications change nothing that's kept: compare in place
        // without cloning paths or `den doc` strings.
        let default = Session::default();
        let saved = Config::get(cx).sessions.get(&self.session_key).unwrap_or(&default);
        if self.session_matches(saved, cx) {
            return;
        }
        let session = self.session(cx);
        let moved_only = saved.active == session.active
            && saved.split == session.split
            && saved.tabs.iter().map(|tab| (&tab.path, tab.group)).eq(session.tabs.iter().map(|tab| (&tab.path, tab.group)));
        let key = self.session_key.clone();
        let change = move |config: &mut Config| {
            config.sessions.insert(key, session);
        };
        if moved_only {
            Config::update_quietly(cx, change);
        } else {
            Config::update(cx, change);
        }
    }

    /// Removes a tab without moving focus.
    fn forget(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.active = self.remove_tab(ix);
        if let Some(ix) = self.active {
            self.mark_shown(ix);
        }
        cx.notify();
    }

    /// Removes a tab and returns the tab to make active: the same one if it
    /// was another (its index may have moved), or the neighbor in its group,
    /// or the other group's if its group was left empty (the split closes).
    fn remove_tab(&mut self, ix: usize) -> Option<usize> {
        let group = self.tabs[ix].group;
        let active = self.active;
        self.tabs.remove(ix);
        self.unwatch_closed();
        let groups_before = self.editor_split.is_some();
        self.normalize_groups();
        let collapsed = groups_before && self.editor_split.is_none();
        match active {
            _ if self.tabs.is_empty() => None,
            Some(active) if active > ix => Some(active - 1),
            Some(active) if active < ix => Some(active),
            _ if collapsed => self.shown_in(0),
            _ => {
                let same = |i: &usize| self.tabs[*i].group == group;
                (ix..self.tabs.len()).find(same).or_else(|| (0..ix).rev().find(same)).or(self.shown_in(self.group))
            }
        }
    }

    /// With a group left empty the split closes and everything goes to group 0.
    fn normalize_groups(&mut self) {
        let split = self.editor_split.is_some()
            && self.tabs.iter().any(|tab| tab.group == 0)
            && self.tabs.iter().any(|tab| tab.group == 1);
        if !split {
            self.editor_split = None;
            self.group = 0;
            for tab in &mut self.tabs {
                tab.group = 0;
            }
        }
    }

    /// The tab a group shows: the active one for the focused group, the
    /// most recently shown for the other.
    fn shown_in(&self, group: usize) -> Option<usize> {
        if group == self.group && self.active.is_some_and(|ix| self.tabs.get(ix).is_some_and(|tab| tab.group == group)) {
            return self.active;
        }
        (0..self.tabs.len()).filter(|ix| self.tabs[*ix].group == group).max_by_key(|ix| self.tabs[*ix].shown)
    }

    fn mark_shown(&mut self, ix: usize) {
        self.shown += 1;
        self.tabs[ix].shown = self.shown;
    }

    /// Asks the agent to report changes inside `root`, until the returned
    /// `Watch` is dropped (with the workspace, or for another connection's).
    fn watch_fs(root: &Path, client: &Arc<Client>, window: &mut Window, cx: &mut Context<Self>) -> client::Watch {
        Self::watch_path(root, client, window, cx, Self::on_fs_changed)
    }

    /// Asks the agent to report changes to the open file at `path` (see
    /// `file_watches`), unless it does already.
    fn watch_file(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.unwatch_closed();
        if !self.file_watches.contains_key(path) {
            let watch = Self::watch_path(path, &client, window, cx, Self::reload_changed);
            self.file_watches.insert(path.to_path_buf(), watch);
        }
    }

    /// Stops watching the files no tab has open anymore.
    fn unwatch_closed(&mut self) {
        let tabs = &self.tabs;
        self.file_watches.retain(|path, _| tabs.iter().any(|tab| tab.path == *path && tab.is_file()));
    }

    /// Calls `changed` with what the agent reports changed at `path`.
    fn watch_path(
        root: &Path,
        client: &Arc<Client>,
        window: &mut Window,
        cx: &mut Context<Self>,
        changed: fn(&mut Self, HashSet<PathBuf>, &mut Window, &mut Context<Self>),
    ) -> client::Watch {
        // The paths that changed, or (`true`) the folders where something
        // git ignores did, for the tree.
        let (tx, rx) = smol::channel::unbounded::<(Vec<PathBuf>, bool)>();
        let watched = root.to_path_buf();
        let watch = client.watch_fs(root, move |event| match event {
            proto::Event::FsChanged { root, paths } if *root == watched => {
                let _ = tx.try_send((paths.clone(), false));
            }
            proto::Event::FsIgnoredChanged { root, dirs } if *root == watched => {
                let _ = tx.try_send((dirs.clone(), true));
            }
            _ => {}
        });
        cx.spawn_in(window, async move |this, cx| {
            while let Ok((paths, ignored)) = rx.recv().await {
                let paths: HashSet<PathBuf> = paths.into_iter().collect();
                let updated = this.update_in(cx, |this, window, cx| {
                    if ignored {
                        this.file_tree.update(cx, |tree, cx| tree.invalidate_ignored(&paths, cx));
                    } else {
                        changed(this, paths, window, cx);
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        watch
    }

    /// Switches to a new connection with the agent (after reconnecting): the
    /// tree, panels and terminals carry on with it, and open files are reread.
    pub fn set_client(&mut self, client: Arc<Client>, window: &mut Window, cx: &mut Context<Self>) {
        self.client = Some(client.clone());
        self.lsp.warmed = None;
        // Whatever failed with the lost connection ("Couldn't open terminal")
        // is retried with this one.
        self.message = None;
        self.fs_watch = Some(Self::watch_fs(&self.root, &client, window, cx));
        self.file_watches.clear();
        self.file_tree
            .update(cx, |tree, cx| tree.set_client(client.clone(), cx));
        self.changes.update(cx, |changes, cx| changes.set_client(client.clone(), cx));
        let visible = self.graph_visible();
        self.graph.update(cx, |graph, cx| graph.set_client(client.clone(), visible, cx));
        self.search.update(cx, |search, _| search.set_client(client.clone()));
        self.debugger.update(cx, |debugger, cx| {
            debugger.set_client(client.clone(), cx);
            debugger.refresh_launches(cx);
        });
        self.terminals
            .update(cx, |terminals, cx| terminals.set_client(client, window, cx));
        // Reopened files that couldn't be read while offline are read now for the first time.
        let reload: Vec<(PathBuf, bool)> = self
            .tabs
            .iter()
            .filter(|tab| tab.is_file() && (matches!(tab.content, Content::Ready) || tab.restored))
            .map(|tab| (tab.path.clone(), !tab.restored))
            .collect();
        for (path, reload) in reload {
            self.load(path, reload, window, cx);
        }
        cx.notify();
    }

    pub fn open(&mut self, path: PathBuf, pin: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open_with(path, pin, true, window, cx);
    }

    /// A link clicked in rendered Markdown: URLs go to the browser; paths
    /// (relative to the file's folder; starting with `/`, absolute if they
    /// are, else relative to the task's root) open as a terminal opens them.
    /// Anchors (`#section`) are ignored.
    fn follow_link(&mut self, url: &str, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        // Cmd-click on text that isn't a link: a `path[:line[:column]]` or a
        // URL, like in a terminal, from the task's folder or the document's.
        if let Some(word) = url.strip_prefix("word:") {
            match self.link_in(word, 0, dir) {
                Some((ui_term::links::Link::Url(url), _)) => cx.open_url(&url),
                Some((ui_term::links::Link::Path { path, line, column, end }, _)) => {
                    self.open_terminal_path(path, line, column, end, window, cx);
                }
                None => {}
            }
            return;
        }
        if url.contains("://") || url.starts_with("mailto:") {
            cx.open_url(url);
            return;
        }
        let (path, fragment) = url.split_once('#').unwrap_or((url, ""));
        let path = path.split('?').next().unwrap_or_default();
        if path.is_empty() {
            return;
        }
        let path = percent_decode(path);
        // `file.rs:12` or `file.rs#L12`: at that line.
        let (path, line) = match path.rsplit_once(':').map(|(path, line)| (path, line.parse::<u32>())) {
            Some((path, Ok(line))) => (path.to_string(), Some(line)),
            _ => (path.clone(), fragment.strip_prefix('L').and_then(|line| line.parse::<u32>().ok())),
        };
        let path = match path.strip_prefix('/') {
            Some(rest) if !self.is_absolute_link(Path::new(&path)) => self.root.join(rest),
            Some(_) => PathBuf::from(path),
            None => dir.join(path),
        };
        self.open_terminal_path(path, line, None, None, window, cx);
    }

    /// Whether a link's `/path` is that path and not one from the task's
    /// root: it's inside the task, or here, it exists.
    fn is_absolute_link(&self, path: &Path) -> bool {
        if path.starts_with(&self.root) {
            return true;
        }
        self.local && path.exists()
    }

    /// The path (`path[:line[:column]]`) or URL around character `column`
    /// of `line`, and the characters it spans, as a terminal finds them: a
    /// relative path from the task's folder or from `dir`.
    fn link_in(&self, line: &str, column: usize, dir: &Path) -> Option<(ui_term::links::Link, std::ops::Range<usize>)> {
        [&self.root, dir].into_iter().find_map(|from| ui_term::links::link_at(line, column, Some(from), self.local))
    }

    /// Context needed to resolve a link for `editor`'s tab off the UI thread.
    pub(crate) fn link_context(&self, editor: &Entity<EditorState>) -> Option<(PathBuf, PathBuf, bool)> {
        let tab = self.tabs.iter().find(|tab| &tab.editor == editor)?;
        let dir = tab.path.parent().unwrap_or(&self.root).to_path_buf();
        Some((self.root.clone(), dir, self.local))
    }

    /// `link_in` for the text of `editor`'s tab, from its file's folder.
    pub(crate) fn link_at(
        &self,
        editor: &Entity<EditorState>,
        line: &str,
        column: usize,
    ) -> Option<(ui_term::links::Link, std::ops::Range<usize>)> {
        let tab = self.tabs.iter().find(|tab| &tab.editor == editor)?;
        let dir = tab.path.parent().unwrap_or(&self.root);
        let (link, chars) = self.link_in(line, column, dir)?;
        // On a server nothing says whether it exists: in code, `config.save`
        // would pass for a file. A path there has a folder or a line.
        if let ui_term::links::Link::Path { line: number, .. } = &link
            && !self.local
        {
            let word: String = line.chars().skip(chars.start).take(chars.len()).collect();
            if number.is_none() && !word.contains('/') {
                return None;
            }
        }
        Some((link, chars))
    }

    /// Opens `path` at `goto` from a Cmd-click in the editor: Navigate Back
    /// returns to where it was clicked.
    pub(crate) fn open_at_place(&mut self, path: PathBuf, goto: Position, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_place(cx);
        self.open_at(normalize(&path), goto, window, cx);
    }

    /// Shows `text`, Markdown, in a tab called `title` of its own (the
    /// shortcuts guide, a `den doc`): rendered, read-only, with no file
    /// behind it. Open already, it gets the new text. One `kept` opens
    /// again with the session.
    pub fn open_doc(&mut self, title: &str, text: String, kept: bool, window: &mut Window, cx: &mut Context<Self>) {
        let path = PathBuf::from(title);
        let ix = match self.tabs.iter().position(|tab| tab.doc && tab.path == path) {
            Some(ix) => ix,
            None => {
                let tab = self.doc_tab(&path, kept, window, cx);
                self.place_tab(tab, true)
            }
        };
        self.tabs[ix].show_doc(text, window, cx);
        self.activate_with(ix, false, window, cx);
        cx.notify();
    }

    fn doc_tab(&mut self, title: &Path, kept: bool, window: &mut Window, cx: &mut Context<Self>) -> FileTab {
        let mut tab = self.new_tab_with(title.to_path_buf(), false, "markdown", window, cx);
        tab.doc = true;
        tab.kept = kept;
        tab.grab_focus = false;
        tab
    }

    /// Opens `path`; with `focus`, the keyboard goes to the editor.
    fn open_with(&mut self, path: PathBuf, pin: bool, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        let group = self.group;
        let found = self
            .tabs
            .iter()
            .position(|tab| tab.shows_file(&path) && tab.group == group)
            .or_else(|| self.tabs.iter().position(|tab| tab.path == path && tab.is_file()));
        if let Some(ix) = found {
            if pin {
                self.tabs[ix].preview = false;
            }
            // Opened again: what's on disk, in case a change went unseen.
            if self.tabs.iter().any(|tab| tab.path == path && tab.is_file() && matches!(tab.content, Content::Ready)) {
                self.load(path.clone(), true, window, cx);
            }
            self.tabs[ix].grab_focus = focus;
            self.activate_with(ix, focus, window, cx);
            return;
        }

        let mut tab = self.new_tab(path.clone(), !pin, window, cx);
        tab.grab_focus = focus;
        // A preview reuses the previous preview's tab.
        let ix = self.place_tab(tab, pin);
        self.load(path, false, window, cx);
        self.activate_with(ix, focus, window, cx);
    }

    /// Puts a new tab in the focused group: over that group's preview tab
    /// (unless `pin`), or after the active one.
    fn place_tab(&mut self, tab: FileTab, pin: bool) -> usize {
        let group = self.group;
        let reuse = self
            .tabs
            .iter()
            .position(|tab| tab.preview && !tab.dirty && tab.group == group)
            .filter(|_| !pin);
        match reuse {
            Some(ix) => {
                let mut old = std::mem::replace(&mut self.tabs[ix], tab);
                // A preview replaced before it loaded: what it stood in for.
                let old = match old.stand_in.take() {
                    Some(stand_in) if !matches!(old.content, Content::Ready) => stand_in,
                    _ => Box::new(old),
                };
                if matches!(old.content, Content::Ready) {
                    self.tabs[ix].stand_in = Some(old);
                }
                ix
            }
            None => {
                let ix = self.active.map_or(self.tabs.len(), |active| active + 1);
                self.tabs.insert(ix, tab);
                ix
            }
        }
    }

    /// The active tab's file and cursor position.
    fn place(&self, cx: &App) -> Option<Place> {
        let tab = &self.tabs[self.active?];
        if !tab.is_file() {
            return None;
        }
        let position = tab.goto.unwrap_or_else(|| tab.editor.read(cx).cursor_position());
        Some(Place { path: tab.path.clone(), position })
    }

    /// Before a jump: records where you were (unless it's the last one recorded).
    fn remember_place(&mut self, cx: &App) {
        let Some(place) = self.place(cx) else {
            return;
        };
        if self.back.last() != Some(&place) {
            self.back.push(place);
            if self.back.len() > MAX_PLACES {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }

    /// Ctrl-Opt-← and Ctrl-Opt-→: to the last place on one side; the current one moves to the other.
    fn navigate(&mut self, backward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let place = if backward { self.back.pop() } else { self.forward.pop() };
        let Some(place) = place else {
            return;
        };
        let current = self.place(cx);
        if backward {
            self.forward.extend(current);
        } else {
            self.back.extend(current);
        }
        self.navigating = true;
        self.open_at_with(place.path, place.position, true, true, window, cx);
        self.navigating = false;
    }

    /// A path Cmd-clicked in a terminal or clicked in rendered Markdown. A folder of the task opens in the
    /// files panel, one outside it in the file browser (Explorer or Finder); a file Den can't show (a PDF)
    /// in its app; any other file in a tab, at its line.
    fn open_terminal_path(
        &mut self,
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
        end: Option<(u32, Option<u32>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A terminal's cwd may still be loading on the first click.
        let path = if path.is_relative() { self.root.join(path) } else { path };
        let path = normalize(&path);
        let is_dir = match self.local {
            true => path.is_dir(),
            false => self.file_tree.read(cx).is_dir(&path).unwrap_or(false),
        };
        if is_dir && path.starts_with(&self.root) {
            self.show_panel(Panel::Files, cx);
            self.file_tree.update(cx, |tree, cx| tree.reveal_folder(&path, cx));
        } else if self.local && (is_dir || (line.is_none() && ui_term::links::html_page(&path) && path.is_file()) || !shown_in_den(&path)) {
            crate::file_viewer::open(&path, cx);
        } else {
            let (from, to) = link_place(line, column, end);
            self.show(path, from, to, true, window, cx);
        }
    }

    /// Opens a pinned file with the cursor at `goto` (Cmd-click in a terminal).
    fn open_at(&mut self, path: PathBuf, goto: Position, window: &mut Window, cx: &mut Context<Self>) {
        self.open_at_with(path, goto, true, true, window, cx);
    }

    /// Opens `path` with the cursor at `goto`; without `focus`, the keyboard
    /// stays where it was (a search result in preview, F4).
    fn open_at_with(
        &mut self,
        path: PathBuf,
        goto: Position,
        pin: bool,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.navigating {
            self.remember_place(cx);
        }
        self.terminals_maximized = false;
        let focused = window.focused(cx);
        self.open_with(path.clone(), pin, focus, window, cx);
        let Some(tab) = self.active.map(|ix| &mut self.tabs[ix]).filter(|tab| tab.path == path) else {
            return;
        };
        // Going to a line makes sense in the source, not in the rendered view.
        if tab.markdown.is_some() {
            tab.show_source = true;
        }
        match tab.content {
            Content::Ready => {
                tab.editor
                    .update(cx, |state, cx| state.set_cursor_position(goto, window, cx));
                reveal_centered(&tab.editor, goto.line, false, cx);
            }
            _ => tab.goto = Some(goto),
        }
        if focus {
            self.focus_active(window, cx);
        } else if let Some(focused) = focused {
            focused.focus(window, cx);
        }
    }

    /// Reloads every open file's blame if HEAD isn't the commit it was.
    fn check_head(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let request = Request::Git { path: self.root.clone(), op: GitOp::Log { skip: 0, limit: 1 } };
        cx.spawn(async move |this, cx| {
            let head = match client.request(request).await {
                Ok(Response::Commits(commits)) => commits.into_iter().next().map(|commit| commit.hash),
                _ => None,
            };
            this.update(cx, |this, cx| {
                if head.is_some() && this.head == head {
                    return;
                }
                this.head = head;
                let files: Vec<PathBuf> = this.tabs.iter().filter(|tab| tab.is_file()).map(|tab| tab.path.clone()).collect();
                for path in files {
                    this.load_blame(path, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reads the file's blame from the agent (silently: outside a repo, or
    /// with an agent that doesn't know `Blame`, there's none).
    fn load_blame(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let (Some(client), Ok(file)) = (self.client.clone(), path.strip_prefix(&self.root)) else {
            return;
        };
        let request = Request::Git { path: self.root.clone(), op: GitOp::Blame { file: file.to_string_lossy().into_owned() } };
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.path == path && tab.is_file()) else {
            return;
        };
        tab.blaming += 1;
        let generation = tab.blaming;
        cx.spawn(async move |this, cx| {
            let blame = match client.request(request).await {
                Ok(Response::Blame { commits, lines }) => Some(Arc::new(Blame { commits, lines })),
                _ => None,
            };
            this.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.iter_mut().find(|tab| tab.path == path && tab.is_file() && tab.blaming == generation) {
                    tab.blame = blame;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Highlights the other occurrences of the word under the cursor, when
    /// the selections changed.
    fn highlight_occurrences(&mut self, editor: &Entity<EditorState>, cx: &mut Context<Self>) {
        /// Larger texts are searched in the background, so typing doesn't wait.
        const AT_ONCE: usize = 256 * 1024;
        let Some(tab) = self.tabs.iter_mut().find(|tab| &tab.editor == editor) else {
            return;
        };
        let state = editor.read(cx);
        let selections = state.selections();
        if selections == tab.occurrences_for {
            return;
        }
        tab.occurrences_for = selections.clone();
        // A copy of the text costs nothing: it's shared.
        let text = state.text().clone();
        if text.len() <= AT_ONCE {
            tab.occurrences_task = None;
            let ranges = editing::occurrences(&text.to_string(), &selections);
            Self::show_occurrences(tab, editor, ranges, cx);
            return;
        }
        let editor = editor.clone();
        tab.occurrences_task = Some(cx.spawn(async move |this, cx| {
            let found = selections.clone();
            let ranges = cx.background_spawn(async move { editing::occurrences(&text.to_string(), &found) }).await;
            this.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.iter_mut().find(|tab| tab.editor == editor && tab.occurrences_for == selections) {
                    Self::show_occurrences(tab, &editor, ranges, cx);
                }
            })
            .ok();
        }));
    }

    fn show_occurrences(tab: &mut FileTab, editor: &Entity<EditorState>, ranges: Vec<std::ops::Range<usize>>, cx: &mut App) {
        let color = cx.theme().selection.opacity(0.45);
        let decorations: Vec<RangeDecoration> = ranges
            .into_iter()
            .map(|range| RangeDecoration::new(range).with_style(RangeDecorationStyle::Fill).with_color(color))
            .collect();
        match &tab.occurrences {
            Some(collection) => collection.set(decorations, cx),
            None if decorations.is_empty() => {}
            None => {
                let collection = editor.update(cx, |state, cx| state.create_range_decorations_collection(decorations, cx));
                tab.occurrences = Some(collection);
            }
        }
    }

    /// The editor of the active tab, if it shows text (not an image or rendered Markdown).
    fn active_editor(&self) -> Option<Entity<EditorState>> {
        let tab = &self.tabs[self.active?];
        (tab.image.is_none() && tab.rendered().is_none()).then(|| tab.editor.clone())
    }

    /// F3 and Shift-F3, as VS Code's: the next or previous match of the
    /// file's find, opening its find bar first if it is closed.
    fn find_next(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.step_preview_find(forward, cx) {
            return;
        }
        let Some(editor) = self.active_editor() else {
            return;
        };
        editor.update(cx, |state, cx| {
            if !state.search_session().open {
                state.open_search(false, cx);
            }
            if forward {
                state.next_search_match(cx);
            } else {
                state.previous_search_match(cx);
            }
        });
    }

    fn select_next_occurrence(&mut self, _: &SelectNextOccurrence, _: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor() else {
            return;
        };
        editor.update(cx, |state, cx| {
            let case_insensitive = state.search_session().options.case_insensitive;
            if let Some(selections) = editing::select_next_occurrence(&state.value(), &state.selections(), case_insensitive) {
                let reveal = selections[0].1;
                state.set_selections(&selections, cx);
                state.reveal_offset(reveal, cx);
            }
        });
    }

    /// Moves (`duplicate` false) or duplicates the selected lines.
    fn edit_lines(&mut self, up: bool, duplicate: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor() else {
            return;
        };
        editor.update(cx, |state, cx| {
            let (text, selections) = (state.value(), state.selections());
            let edit = if duplicate {
                Some(editing::duplicate_lines(&text, &selections, up))
            } else {
                editing::move_lines(&text, &selections, up)
            };
            if let Some(edit) = edit {
                state.edit(&edit.edits, &edit.selections, true, window, cx);
            }
        });
    }

    fn new_terminal(&mut self, _: &NewTerminal, window: &mut Window, cx: &mut Context<Self>) {
        if self.plain {
            return;
        }
        self.show_panel(Panel::Terminals, cx);
        self.terminals
            .update(cx, |terminals, cx| terminals.new_terminal(window, cx));
        cx.notify();
    }

    fn split(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        if self.plain {
            return;
        }
        self.show_panel(Panel::Terminals, cx);
        self.terminals
            .update(cx, |terminals, cx| terminals.split(axis, window, cx));
        cx.notify();
    }

    /// Cmd-Option-arrows: only when focus is in a terminal.
    fn focus_pane(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminals.read(cx).contains_focus(window, cx) {
            self.terminals
                .update(cx, |terminals, cx| terminals.focus_neighbor(direction, window, cx));
        }
    }

    /// Ctrl-Tab (Shift back): the focus to the next of what's in sight, in a
    /// round: the code's groups, then the terminal panes. Nothing shows or hides.
    fn cycle_focus(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let groups = if !self.is_shown(Panel::Code, cx) || (self.terminals_maximized && self.is_shown(Panel::Terminals, cx)) {
            0
        } else if self.editor_split.is_some() {
            2
        } else {
            1
        };
        let panes = if self.is_shown(Panel::Terminals, cx) {
            self.terminals.read(cx).panes_in_sight(cx)
        } else {
            Vec::new()
        };
        let current = match panes.iter().position(|pane| pane.contains_focused(window, cx)) {
            Some(ix) => Some(groups + ix),
            None => (groups > 0).then_some(self.group.min(groups - 1)),
        };
        let Some(next) = next_stop(groups + panes.len(), current, back) else {
            return;
        };
        if next >= groups {
            return panes[next - groups].focus(window, cx);
        }
        match self.shown_in(next) {
            Some(ix) => self.activate_with(ix, true, window, cx),
            None => self.focus_ide(window, cx),
        }
    }

    /// Toggles terminal visibility regardless of focus, including just after
    /// entering a workspace while its terminals are still being restored.
    fn toggle_terminals(&mut self, _: &ToggleTerminals, window: &mut Window, cx: &mut Context<Self>) {
        if self.plain {
            return;
        }
        // In Terminal Mode, back to the code.
        if self.leave_terminal_mode(cx) {
            return self.focus_ide(window, cx);
        }
        self.set_terminals_visible(!self.is_shown(Panel::Terminals, cx), window, cx);
    }

    /// Shows the terminals and focuses them, or hides them and focus returns to
    /// the IDE. Used by both the shortcut and the activity bar's icon.
    pub fn set_terminals_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        if visible {
            self.show_panel(Panel::Terminals, cx);
            self.terminals
                .update(cx, |terminals, cx| terminals.focus(window, cx));
        } else {
            self.hide_panel(Panel::Terminals, cx);
            self.focus_ide(window, cx);
        }
        cx.notify();
    }

    fn maximize_terminals(&mut self, _: &MaximizeTerminals, window: &mut Window, cx: &mut Context<Self>) {
        if self.plain {
            return;
        }
        // In Terminal Mode, back to the code and the terminals.
        if self.leave_terminal_mode(cx) {
            return self.show_panel(Panel::Terminals, cx);
        }
        self.terminals_maximized = !self.terminals_maximized;
        if self.terminals_maximized {
            self.show_panel(Panel::Terminals, cx);
            self.terminals
                .update(cx, |terminals, cx| terminals.focus(window, cx));
        }
        cx.notify();
    }

    /// The window's width. When it changes, the other columns keep their
    /// width and the code's takes the difference.
    pub fn set_width(&mut self, width: Pixels, cx: &mut Context<Self>) {
        if self.width != width {
            self.width = width;
            cx.notify();
        }
    }

    /// The branch the workspaces list knows for this folder (refreshed every
    /// few seconds); `None` for a folder outside the known repos, which
    /// shows the one the Changes panel last read.
    pub fn set_branch(&mut self, branch: Option<String>, cx: &mut Context<Self>) {
        if self.branch != branch {
            self.branch = branch;
            cx.notify();
        }
    }

    /// Files with unsaved changes, relative to the task's folder.
    pub fn unsaved(&self) -> Vec<PathBuf> {
        self.tabs.iter().filter(|tab| tab.dirty).map(|tab| self.unsaved_name(tab)).collect()
    }

    /// How `unsaved` names a tab: its file from the task's folder, or the
    /// tab's name if it has no file.
    fn unsaved_name(&self, tab: &FileTab) -> PathBuf {
        match tab.has_no_file() {
            true => PathBuf::from(file_name(&tab.path)),
            false => tab.path.strip_prefix(&self.root).unwrap_or(&tab.path).to_path_buf(),
        }
    }

    /// Goes to the tab of `file`, as `unsaved` names it.
    pub fn show_unsaved(&mut self, file: &Path, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.iter().position(|tab| tab.dirty && self.unsaved_name(tab) == file) {
            Some(ix) => self.activate(ix, window, cx),
            None => self.open(self.root.join(file), true, window, cx),
        }
    }

    /// Focus on entering the task: the terminal if there is one, otherwise the
    /// IDE. In Terminal Mode, always a terminal: a new one if there's none.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_shown(Panel::Terminals, cx) && (self.in_terminal_mode() || !self.terminals.read(cx).is_empty()) {
            self.terminals.update(cx, |terminals, cx| terminals.focus(window, cx));
        } else {
            self.focus_ide(window, cx);
        }
    }

    fn focus_ide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active.is_some() {
            self.focus_active(window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    pub fn notes(&self) -> Entity<NotesPanel> {
        self.notes.clone()
    }

    /// Cmd-Alt-N, or their icon: the notes, to write in them; written in,
    /// back to the code.
    pub(crate) fn toggle_notes(&mut self, _: &ToggleNotes, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_shown(Panel::Notes, cx) {
            return self.show_notes(window, cx);
        }
        self.hide_notes(window, cx);
        self.focus_ide(window, cx);
    }

    /// What the Changes panel asks to open.
    fn on_git_event(&mut self, _: &Entity<ChangesPanel>, event: &ChangesEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ChangesEvent::OpenFile { file } => self.open(self.root.join(file), true, window, cx),
            ChangesEvent::OpenDiff { file, pin } => {
                let deleted = self.changes.read(cx).is_deleted(file);
                if *pin && !deleted {
                    self.open(self.root.join(file), true, window, cx);
                } else {
                    let of = DiffOf { file: file.clone(), commit: None, source: false };
                    self.open_diff(of, *pin, window, cx);
                }
            }
            ChangesEvent::RevealInTree { file } => self.reveal_in_tree(&self.root.join(file), cx),
            ChangesEvent::ShowHistory { file } => self.open_history(Some((file.clone(), false)), window, cx),
        }
    }

    /// What the Graph tab's open commit asks of one of its files.
    fn on_graph_event(&mut self, _: &Entity<HistoryView>, event: &HistoryEvent, window: &mut Window, cx: &mut Context<Self>) {
        match &event.event {
            CommitViewEvent::OpenFile(file) | CommitViewEvent::OpenFileAt(file) => {
                let source = matches!(event.event, CommitViewEvent::OpenFileAt(_));
                let of = DiffOf::commit(event.commit.clone(), event.short.clone(), file.clone(), source);
                self.open_diff(of, true, window, cx);
            }
            CommitViewEvent::OpenSource(file) => self.open(self.root.join(file), true, window, cx),
            CommitViewEvent::ShowHistory(file) => self.open_history(Some((file.clone(), false)), window, cx),
            CommitViewEvent::RevealInTree(file) => self.reveal_in_tree(&self.root.join(file), cx),
            CommitViewEvent::CopyPath(file) => cx.write_to_clipboard(ClipboardItem::new_string(self.root.join(file).to_string_lossy().into_owned())),
            CommitViewEvent::Selected => self.report_graph_selection(cx),
            // The history opens it itself.
            CommitViewEvent::OpenCommit(_) => {}
        }
    }

    /// The Graph tab with the commits that changed `path`.
    fn show_history(&mut self, path: &Path, dir: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(file) = self.repo_path(path) {
            self.open_history(Some((file, dir)), window, cx);
        }
    }

}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A file's image format, by its extension.
fn image_format(path: &Path) -> Option<ImageFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "svg" => ImageFormat::Svg,
        "bmp" => ImageFormat::Bmp,
        "tif" | "tiff" => ImageFormat::Tiff,
        _ => return None,
    })
}

/// The format a picture's bytes say they are, which wins over its extension:
/// a .png that holds a JPEG still opens, as in Preview or a browser. Bytes
/// with no known signature (an SVG is text) keep the extension's.
fn content_format(by_extension: ImageFormat, bytes: &[u8]) -> ImageFormat {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => ImageFormat::Png,
        [0xff, 0xd8, 0xff, ..] => ImageFormat::Jpeg,
        [b'G', b'I', b'F', b'8', ..] => ImageFormat::Gif,
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => ImageFormat::Webp,
        [b'B', b'M', ..] => ImageFormat::Bmp,
        [b'I', b'I', 0x2a, 0x00, ..] | [b'M', b'M', 0x00, 0x2a, ..] => ImageFormat::Tiff,
        _ => by_extension,
    }
}

/// Whether two texts are the same, telling most apart by their length.
fn same_text(a: &input::Rope, b: &input::Rope) -> bool {
    a.len() == b.len() && a == b
}

/// Whether a tab can show the file on this disk: a picture, or text (what
/// its start says, as `decode_text` judges the whole).
fn shown_in_den(path: &Path) -> bool {
    use std::io::Read as _;
    if image_format(path).is_some() {
        return true;
    }
    let mut start = Vec::new();
    let Ok(file) = std::fs::File::open(path) else {
        return true;
    };
    if file.take(8000).read_to_end(&mut start).is_err() {
        return true;
    }
    // A character cut at the end of what was read is still text.
    !start.contains(&0) && std::str::from_utf8(&start).map_or_else(|e| e.error_len().is_none(), |_| true)
}

/// What a file read: its text, or the image it is.
enum Read {
    Text(String),
    Image(Arc<RenderImage>, Arc<Image>),
}

fn decode_text(bytes: Vec<u8>) -> Result<String, String> {
    if bytes.iter().take(8000).any(|&b| b == 0) {
        return Err("Binary file: not shown.".into());
    }
    String::from_utf8(bytes).map_err(|_| "The file isn't UTF-8: not shown.".into())
}

/// The values of the variables of the frame stopped at, at the end of the
/// lines of its function above where it stopped, like Visual Studio's
/// inline values; and the exception, at the line that raised it.
fn debug_inline_values(editor: &Entity<EditorState>, path: &Path, debugger: &Entity<Debugger>, cx: &App) -> Vec<AnyElement> {
    let debugger = debugger.read(cx);
    let Some((at, stop_line, _)) = debugger.execution() else {
        return Vec::new();
    };
    if at != path {
        return Vec::new();
    }
    let locals = debugger.frame_locals();
    let state = editor.read(cx);
    let Some(visible) = state.visible_row_range() else {
        return Vec::new();
    };
    let text = state.text();
    let stop_line = stop_line as usize;
    if stop_line >= text.lines_len() {
        return Vec::new();
    }

    // the function: up from the line stopped at to its declaration
    let mut first = stop_line;
    while first > 0 && stop_line - first < 200 {
        let line = text.slice_line(first).to_string();
        if debug::starts_function(&line) {
            break;
        }
        first -= 1;
    }

    let theme = cx.theme();
    let area = state.input_bounds();
    let mut labels = Vec::new();
    for row in first.max(visible.start)..=stop_line.min(visible.end.saturating_sub(1)) {
        let line = text.slice_line(row).to_string();
        let mut parts = Vec::new();
        for name in debug::names_in(&line) {
            if let Some(var) = locals.iter().find(|var| var.name == name) {
                let mut value = var.value.clone();
                if value.chars().count() > 60 {
                    value = value.chars().take(60).collect::<String>() + "…";
                }
                parts.push(format!("{name} = {value}"));
            }
        }
        let exception = (row == stop_line).then(|| debugger.exception()).flatten();
        if parts.is_empty() && exception.is_none() {
            continue;
        }
        let end = text.line_start_offset(row) + line.trim_end_matches(['\n', '\r']).len();
        let Some(bounds) = state.range_to_bounds(&(end..end)) else {
            continue;
        };
        let origin = point(bounds.origin.x + px(24.), bounds.origin.y);
        let width = area.right() - origin.x;
        if bounds.origin.y < area.top() || bounds.bottom() > area.bottom() || width < px(40.) {
            continue;
        }
        let (text, color) = match exception {
            Some(message) => (format!("⚠ {message}"), theme.danger),
            None => (parts.join("   "), theme.info.opacity(0.85)),
        };
        labels.push(
            anchored()
                .position(origin)
                .child(
                    div()
                        .h(bounds.size.height)
                        .max_w(width)
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(color)
                        .font_family(theme.mono_font_family.clone())
                        .child(text),
                )
                .into_any_element(),
        );
    }
    labels
}

/// The editor of a breakpoint's condition, under its line.
fn breakpoint_edit_box(editor: &Entity<EditorState>, path: &Path, debugger: &Entity<Debugger>, cx: &App) -> Option<AnyElement> {
    let edit = debugger.read(cx).edit.as_ref()?;
    if edit.path != path {
        return None;
    }
    let state = editor.read(cx);
    let text = state.text();
    let line = edit.line as usize;
    if line >= text.lines_len() {
        return None;
    }
    let start = text.line_start_offset(line);
    let bounds = state.range_to_bounds(&(start..start))?;
    let origin = point(state.input_bounds().left() + px(8.), bounds.bottom() + px(2.));
    let body = debug::panel::breakpoint_editor(debugger, cx)?;
    Some(anchored().position(origin).child(body).into_any_element())
}

/// How a file's text indents: its own, else the settings'.
fn indentation(text: &str, cx: &App) -> TabSize {
    editing::indentation(text).unwrap_or_else(|| Config::get(cx).tab())
}

/// At the end of the cursor's line, in gray: the commit that last changed it.
/// Positioned from the editor's last layout; nothing if the line isn't visible.
fn inline_blame(editor: &Entity<EditorState>, blame: &Blame, cx: &App) -> Option<AnyElement> {
    let state = editor.read(cx);
    if state.selections().len() != 1 {
        return None;
    }
    let line = state.cursor_position().line as usize;
    let commit = &blame.commits[(*blame.lines.get(line)?)? as usize];
    let text = state.text();
    let content = text.slice_line(line).to_string();
    // A blank line says nothing worth blaming, like VS Code.
    if content.trim().is_empty() {
        return None;
    }
    let end = text.line_start_offset(line) + content.trim_end_matches('\r').len();
    let at = state.range_to_bounds(&(end..end))?;
    let area = state.input_bounds();
    let origin = point(at.origin.x + px(48.), at.origin.y);
    let width = area.right() - origin.x;
    if at.origin.y < area.top() || at.bottom() > area.bottom() || width < px(40.) {
        return None;
    }
    let theme = cx.theme();
    let label = div()
        .h(at.size.height)
        .max_w(width)
        .flex()
        .items_center()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .text_color(theme.muted_foreground.opacity(0.65))
        .font_family(theme.mono_font_family.clone())
        .child(format!("{}, {} ({})", commit.subject, commit.author, changes::ago(commit.time)));
    // In window coordinates, like the editor's layout.
    Some(anchored().position(origin).child(label).into_any_element())
}

/// The symbols in a `Symbols` response, or why there are none: `no_server`
/// if no language server answered.
fn symbols_of(response: anyhow::Result<Response>, no_server: &'static str) -> Result<Vec<proto::LspSymbol>, SharedString> {
    match response {
        Ok(Response::Symbols { server: None, .. }) => Err(no_server.into()),
        Ok(Response::Symbols { symbols, .. }) => Ok(symbols),
        Ok(other) => Err(format!("Unexpected response: {other:?}").into()),
        Err(err) => Err(format!("{err:#}").into()),
    }
}

/// Where a jump leaves its line: a third of the way down, with what leads
/// to it above and room for what follows.
const JUMP_AT: f32 = 1. / 3.;

/// Where a clicked `path[:line[:column]][-line[:column]]` puts the cursor
/// and, for a range, where its selection ends: to the end of the line
/// without a column. Lines and columns there are 1-based.
fn link_place(line: Option<u32>, column: Option<u32>, end: Option<(u32, Option<u32>)>) -> (Position, Option<Position>) {
    let from = Position::new(line.unwrap_or(1).saturating_sub(1), column.unwrap_or(1).saturating_sub(1));
    let to = end.map(|(line, column)| {
        let column = match column {
            Some(column) => column.saturating_sub(1),
            None => u32::MAX,
        };
        Position::new(line.saturating_sub(1), column)
    });
    (from, to)
}

/// After a jump: if `line` wasn't well inside the view, scrolls to put it
/// at `JUMP_AT`. With `always`, it moves even if it's visible: a freshly
/// loaded file already scrolled the cursor in at the edge on its own, so
/// being visible there doesn't mean it was. Done on the editor's next
/// layout, in rows as drawn: wrapped lines above it take more than one.
fn reveal_centered(editor: &Entity<EditorState>, line: u32, always: bool, cx: &mut App) {
    // Lines at the edge may be half visible: they count as outside.
    editor.update(cx, |state, cx| state.reveal_row(line as usize, JUMP_AT, (!always).then_some(1), cx));
}

/// How far inside the view a line where the debugger stopped is left
/// where it is: closer to an edge, it goes to the middle, so a step that
/// moves a line down isn't missed at the bottom (VS Code's
/// revealLineInCenterIfOutsideViewport, with a margin).
const STOP_MARGIN: usize = 5;

/// Scrolls `line` to the middle of the view, unless it's `margin` rows or
/// more inside it (None: always).
fn reveal_in_center(editor: &Entity<EditorState>, line: u32, margin: Option<usize>, cx: &mut App) {
    editor.update(cx, |state, cx| state.reveal_row(line as usize, 0.5, margin, cx));
}

/// Whether `editor` has text selected.
fn has_selection(editor: &Entity<EditorState>, cx: &App) -> bool {
    editor.read(cx).selections().iter().any(|(anchor, cursor)| anchor != cursor)
}

/// Keeps the other side of a diff at the same height.
fn follow_scroll(from: &Entity<EditorState>, to: &Entity<EditorState>, cx: &mut App) {
    let y = from.read(cx).target_scroll_offset().y;
    let offset = to.read(cx).target_scroll_offset();
    if offset.y != y {
        to.update(cx, |state, cx| state.set_scroll_offset(point(offset.x, y), cx));
    }
}

/// How a diff in one column shows each line: both numbers, removed lines in
/// `removed` and with `−`, added ones in `added` and with `+`, the rows of
/// lines left out as bands in `skipped`.
fn inline_line_styles(inline: &diff::Inline, removed: Hsla, added: Hsla, skipped: Hsla) -> Vec<LineStyle> {
    let digits = inline.lines.iter().filter_map(|line| line.old.max(line.new)).max().unwrap_or(1).to_string().len();
    let number = |number: Option<u32>| number.map_or_else(|| " ".repeat(digits), |number| format!("{number:>digits$}"));
    inline
        .lines
        .iter()
        .map(|line| {
            if let Some(count) = line.skipped {
                return LineStyle { background: Some(skipped), band: Some(skipped_label(count)), ..Default::default() };
            }
            let (background, marker) = match (line.old, line.new) {
                (Some(_), None) => (Some(removed), '−'),
                (None, Some(_)) => (Some(added), '+'),
                _ => (None, ' '),
            };
            let number = Some(format!("{} {}{marker}", number(line.old), number(line.new)).into());
            LineStyle { background, number, ..Default::default() }
        })
        .collect()
}

/// What the row of `count` lines a diff leaves out says.
fn skipped_label(count: u32) -> SharedString {
    format!("⋯  {count} unchanged lines").into()
}

/// The scrollbar marks of a diff: each run of lines of one color, by line.
fn scrollbar_marks(colors: impl Iterator<Item = Option<Hsla>>) -> Vec<ScrollbarMark> {
    let mut marks: Vec<ScrollbarMark> = Vec::new();
    for (line, color) in colors.enumerate() {
        let Some(color) = color else {
            continue;
        };
        match marks.last_mut() {
            Some(mark) if mark.lines.end == line && mark.color == color => mark.lines.end += 1,
            _ => marks.push(ScrollbarMark { lines: line..line + 1, color }),
        }
    }
    marks
}

/// How a side of a diff shows each line: changed ones in `color` and with
/// `marker` after the number, gaps hatched, the rows of lines left out as
/// bands in `skipped`.
fn line_styles(side: &diff::Side, marker: char, color: Hsla, skipped: Hsla) -> Vec<LineStyle> {
    side.lines
        .iter()
        .map(|line| {
            let changed = line.kind == diff::Kind::Changed;
            LineStyle {
                background: match line.kind {
                    diff::Kind::Changed => Some(color),
                    diff::Kind::Skipped(_) => Some(skipped),
                    _ => None,
                },
                band: match line.kind {
                    diff::Kind::Skipped(count) => Some(skipped_label(count)),
                    _ => None,
                },
                hatched: line.kind == diff::Kind::Gap,
                number: line.number.map(|number| format!("{number}{}", if changed { marker } else { ' ' }).into()),
            }
        })
        .collect()
}

/// The stop after `current` among `len`, going round (before it, `back`);
/// from none of them, the first. `None` with nowhere else to go.
fn next_stop(len: usize, current: Option<usize>, back: bool) -> Option<usize> {
    match current {
        _ if len == 0 => None,
        None => Some(0),
        Some(_) if len == 1 => None,
        Some(ix) if back => Some((ix + len - 1) % len),
        Some(ix) => Some((ix + 1) % len),
    }
}

/// The name (letters, digits and `_`) at `column` of `line`, or just before
/// it: a cursor at the end of a word counts too.
fn word_at(text: &str, line: u32, column: u32) -> String {
    let Some(line) = text.lines().nth(line as usize) else {
        return String::new();
    };
    let chars: Vec<char> = line.chars().collect();
    let is_word = |ch: &char| ch.is_alphanumeric() || *ch == '_';
    let column = (column as usize).min(chars.len());
    let at = if chars.get(column).is_some_and(is_word) {
        column
    } else if column > 0 && is_word(&chars[column - 1]) {
        column - 1
    } else {
        return String::new();
    };
    let start = chars[..at].iter().rposition(|ch| !is_word(ch)).map_or(0, |ix| ix + 1);
    let end = chars[at..].iter().position(|ch| !is_word(ch)).map_or(chars.len(), |ix| at + ix);
    chars[start..end].iter().collect()
}

/// `%20` and friends back to their characters; invalid sequences stay as they are.
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| text.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolves `.` and `..` without touching the disk (the file may be on a server).
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{LspStatus, next_stop, normalize, percent_decode, scrollbar_marks, shown_in_den, word_at};
    use gpui_kit::{blue, red};
    use proto::Response;

    #[test]
    fn focus_goes_round_what_is_in_sight() {
        // The code, then two terminals.
        assert_eq!(next_stop(3, Some(0), false), Some(1));
        assert_eq!(next_stop(3, Some(2), false), Some(0));
        assert_eq!(next_stop(3, Some(0), true), Some(2));
        assert_eq!(next_stop(3, None, false), Some(0));
        assert_eq!(next_stop(1, Some(0), false), None);
        assert_eq!(next_stop(0, None, true), None);
    }

    #[test]
    fn a_pdf_is_not_shown_in_den_but_text_and_pictures_are() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        assert!(!shown_in_den(&file("a.pdf", b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj\x00")));
        assert!(!shown_in_den(&file("a.bin", b"\xff\xfe\xfd")));
        assert!(shown_in_den(&file("a.png", b"\x00\x00")));
        assert!(shown_in_den(&file("a.rs", "fn main() {} // ñ".as_bytes())));
        // An accent cut at the 8000th byte.
        let mut long = vec![b'a'; 7999];
        long.extend("ñ".as_bytes());
        assert!(shown_in_den(&file("long.txt", &long)));
    }

    #[test]
    fn scrollbar_marks_join_runs_of_one_color() {
        let (r, b) = (Some(red()), Some(blue()));
        let marks = scrollbar_marks([None, r, r, b, None, r].into_iter());
        let runs: Vec<_> = marks.iter().map(|mark| (mark.lines.clone(), mark.color)).collect();
        assert_eq!(runs, [(1..3, red()), (3..4, blue()), (5..6, red())]);
    }

    #[test]
    fn lsp_failure_persists_until_a_server_responds() {
        let mut status = LspStatus::default();
        let failure = anyhow::anyhow!("env: node: No such file or directory").context("typescript did not start");
        status.observe(&Err(failure));
        assert_eq!(status.problem.as_deref(), Some("typescript did not start: env: node: No such file or directory"));

        // Ambiguous replies mustn't clear this failure.
        status.observe(&Ok(Response::Signature(None)));
        status.observe(&Ok(Response::Resolved { detail: None, documentation: None }));
        assert!(status.problem.is_some());

        // A working server can legitimately return no suggestions.
        status.observe(&Ok(Response::Completions {
            server: Some("typescript".into()), list: 1, items: Vec::new(), incomplete: false,
        }));
        assert!(status.problem.is_none());
    }

    #[test]
    fn lsp_missing_server_differs_from_no_definition() {
        let mut status = LspStatus::default();
        status.observe(&Ok(Response::Lsp { server: None, locations: Vec::new() }));
        assert!(status.problem.is_some());
        status.observe(&Ok(Response::Lsp { server: Some("typescript".into()), locations: Vec::new() }));
        assert!(status.problem.is_none());
        status.observe(&Ok(Response::Completions {
            server: None, list: 0, items: Vec::new(), incomplete: false,
        }));
        assert!(status.problem.is_some());
    }

    #[test]
    fn word_under_cursor() {
        let text = "fn main() {\n    let año = twice(1);\n}";
        assert_eq!(word_at(text, 1, 9), "año");
        assert_eq!(word_at(text, 1, 11), "año");
        // After a space there's no word; after `twice`, just before the `(`, there is.
        assert_eq!(word_at(text, 1, 12), "");
        assert_eq!(word_at(text, 1, 16), "twice");
        assert_eq!(word_at(text, 1, 19), "twice");
        assert_eq!(word_at(text, 1, 22), "");
        assert_eq!(word_at(text, 9, 0), "");
    }

    #[test]
    fn resolves_relative_links() {
        assert_eq!(percent_decode("my%20notes.md"), "my notes.md");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(
            normalize(&Path::new("/repo/docs").join("../README.md")),
            PathBuf::from("/repo/README.md")
        );
        assert_eq!(normalize(&Path::new("/repo/docs").join("./a/b.md")), PathBuf::from("/repo/docs/a/b.md"));
    }
}
