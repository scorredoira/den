//! The editor's tabs and its two groups: activating, closing, splitting
//! and moving them.

use super::*;

/// Each step of a rendered Markdown's zoom, and how far it goes.
const ZOOM_STEP: f32 = 1.25;
const MIN_ZOOM: f32 = 0.5;
const MAX_ZOOM: f32 = 3.0;
/// A step of zooming with the wheel or the trackpad.
const ZOOM_GESTURE: f32 = 1.1;
/// How long a preview's width stays put before its diagrams fit it again.
const REFIT_AFTER: std::time::Duration = std::time::Duration::from_millis(150);

/// A preview shown that fits its width: its rendered view, shared by the
/// views of its file, the view's editor and its width.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct FitView {
    markdown: EntityId,
    editor: EntityId,
    width: f32,
}

impl Workspace {
    /// Opens another view of tab `of`'s file in `group`, with the same text
    /// and cursor, showing the source or the rendered Markdown.
    pub(super) fn new_view(&mut self, of: usize, group: usize, show_source: bool, window: &mut Window, cx: &mut Context<Self>) -> usize {
        let path = self.tabs[of].path.clone();
        let language = language::for_path(&path);
        let mut view = self.new_tab_with(path, false, language, window, cx);
        let source = &self.tabs[of];
        view.view = true;
        view.group = group;
        view.show_source = show_source;
        view.markdown = source.markdown.clone();
        view.previewed = source.previewed.clone();
        view.zoom = source.zoom.clone();
        view.fit = source.fit.clone();
        view.fitted = source.fitted.clone();
        view.image = source.image.clone();
        view.image_source = source.image_source.clone();
        view.grab_focus = false;
        if matches!(source.content, Content::Ready) {
            view.content = Content::Ready;
            let (text, cursor) = {
                let state = source.editor.read(cx);
                (state.value(), state.cursor_position())
            };
            let focused = window.focused(cx);
            view.editor.update(cx, |state, cx| {
                state.set_tab_size(indentation(&text, cx), cx);
                state.set_value(text, window, cx);
                state.set_cursor_position(cursor, window, cx);
            });
            if let Some(focused) = focused {
                focused.focus(window, cx);
            }
        }
        self.tabs.push(view);
        let ix = self.tabs.len() - 1;
        self.mark_shown(ix);
        ix
    }

    pub(super) fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_with(ix, true, window, cx);
    }

    pub(super) fn activate_with(&mut self, ix: usize, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_shown(Panel::Code, cx) {
            self.show_panel(Panel::Code, cx);
        }
        self.active = Some(ix);
        self.group = self.tabs[ix].group;
        self.mark_shown(ix);
        self.message = None;
        let tab = &self.tabs[ix];
        let (path, doc) = (tab.path.clone(), tab.doc || tab.has_no_file());
        // The graph rereads what changed while it was out of sight.
        if matches!(tab.page, Some(pages::Page::Graph)) {
            self.graph.update(cx, |graph, cx| graph.shown(cx));
        }
        if focus {
            self.focus_active(window, cx);
        }
        // A page of the app's own isn't in the tree.
        if !doc {
            self.file_tree.update(cx, |tree, cx| tree.reveal(&path, cx));
        }
        self.warm_lsp(cx);
        cx.notify();
    }

    /// Keys go to the source only if it's visible; with the rendered view they
    /// go to it, so hidden text isn't edited.
    pub(super) fn focus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active.map(|ix| &self.tabs[ix]) else {
            return;
        };
        if let Some(page) = &tab.page {
            let focus = page.focus_handle(self, cx);
            focus.focus(window, cx);
        } else if !matches!(tab.content, Content::Ready) || tab.image.is_some() {
            self.focus_handle.focus(window, cx);
        } else if let Some(markdown) = tab.rendered() {
            let focus = markdown.read(cx).focus_handle().clone();
            focus.focus(window, cx);
        } else if let Some(old) = tab.old.as_ref().filter(|_| !Config::get(cx).diff_side_by_side()) {
            // A diff in one column shows neither side's editor.
            old.inline.update(cx, |state, cx| state.focus(window, cx));
        } else {
            tab.editor.update(cx, |state, cx| state.focus(window, cx));
        }
    }

    pub(super) fn toggle_markdown_source(
        &mut self,
        _: &ToggleMarkdownSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.active.map(|ix| &mut self.tabs[ix]) else {
            return;
        };
        if tab.markdown.is_none() {
            return;
        }
        tab.show_source = !tab.show_source;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Tabs of renamed items follow the file.
    pub(super) fn renamed(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        for tab in &mut self.tabs {
            if let Ok(rest) = tab.path.strip_prefix(from) {
                tab.path = if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
            }
        }
        cx.notify();
    }

    /// Closes the tabs of whatever was moved to the Trash, except those with
    /// unsaved changes.
    pub(super) fn trashed(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(ix) = self
            .tabs
            .iter()
            .position(|tab| tab.path.starts_with(path) && !tab.dirty)
        {
            self.close(ix, window, cx);
        }
        if self.tabs.iter().any(|tab| tab.path.starts_with(path)) {
            self.message = Some("A file with unsaved changes was moved to the Trash; its tab stays open".into());
        }
        cx.notify();
    }

    pub(super) fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.tabs[ix].path.clone();
        let other_view = (0..self.tabs.len()).find(|other| *other != ix && self.tabs[*other].view && self.tabs[*other].path == path);
        let tab = &mut self.tabs[ix];
        if tab.dirty && other_view.is_none() {
            return self.ask_close(ix, window, cx);
        }
        // The file stays open in its other view, which takes over.
        if tab.is_file()
            && let Some(view) = other_view
        {
            let (saved, dirty, blame, external) = (std::mem::take(&mut tab.saved), tab.dirty, tab.blame.clone(), tab.external.take());
            // And with them, what moves its breakpoints, what's on disk if
            // it changed there, the writes on their way (one more waits for
            // them), and the reads (their answers are the view's now).
            let (text, on_disk, save_lock) = (tab.text.take(), tab.on_disk.take(), tab.save_lock.clone());
            let (reading, blaming) = (tab.reading, tab.blaming);
            let view = &mut self.tabs[view];
            view.view = false;
            view.external = external;
            view.saved = saved;
            view.dirty = dirty;
            view.blame = blame;
            view.text = text;
            view.on_disk = on_disk;
            view.save_lock = save_lock;
            view.reading = reading;
            view.blaming = blaming;
        }
        let was_active = self.active == Some(ix);
        let image = self.tabs[ix].image.take();
        let next = self.remove_tab(ix);
        if let Some(image) = image {
            self.release_image(image, window, cx);
        }
        self.message = None;
        match next {
            None => {
                self.active = None;
                self.focus_handle.focus(window, cx);
                cx.notify();
            }
            Some(next) if was_active => self.activate(next, window, cx),
            Some(next) => {
                self.active = Some(next);
                self.group = self.tabs[next].group;
                if self.graph_visible() {
                    self.graph.update(cx, |graph, cx| graph.shown(cx));
                }
                cx.notify();
            }
        }
    }

    /// Closing a tab with unsaved changes asks in a dialog whether to save
    /// them first, lose them, or keep the tab.
    fn ask_close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[ix];
        if tab.asking_close {
            return;
        }
        tab.asking_close = true;
        let editor = tab.editor.clone();
        // An untitled tab saved goes on as its file's: only losing it closes it.
        let can_save = !tab.is_untitled();
        let mut buttons = vec![PromptButton::new("Cancel"), PromptButton::new("Don't Save")];
        if can_save {
            buttons.push(PromptButton::new("Save"));
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Do you want to save the changes you made to {}?", file_name(&tab.path)),
            Some("Your changes will be lost if you don't save them."),
            &buttons,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let save = this.update_in(cx, |this, window, cx| {
                let ix = this.tab_index(&editor)?;
                this.tabs[ix].asking_close = false;
                match answer {
                    Ok(1) => {
                        this.tabs[ix].dirty = false;
                        this.close(ix, window, cx);
                        None
                    }
                    Ok(2) => Some(this.save_tab(ix, cx)),
                    _ => None,
                }
            });
            let Ok(Some(save)) = save else {
                return;
            };
            if !save.await {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                if let Some(ix) = this.tab_index(&editor).filter(|ix| !this.tabs[*ix].dirty) {
                    this.close(ix, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Takes an image no tab shows any more off the GPU, where gpui keeps
    /// it until the app quits otherwise.
    pub(super) fn release_image(&self, image: Arc<RenderImage>, window: &mut Window, cx: &mut App) {
        let still_shown = self.tabs.iter().any(|tab| {
            tab.image.as_ref() == Some(&image)
                || tab.stand_in.as_ref().and_then(|stand_in| stand_in.image.as_ref()) == Some(&image)
        });
        if !still_shown {
            cx.drop_image(image, Some(window));
        }
    }

    /// Closes all tabs except `keep` (those with unsaved changes stay, with a
    /// warning).
    pub(super) fn close_others(&mut self, keep: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let keep = keep.map(|ix| self.tabs[ix].editor.clone());
        while let Some(ix) = self
            .tabs
            .iter()
            .position(|tab| Some(&tab.editor) != keep.as_ref() && !tab.dirty)
        {
            self.close(ix, window, cx);
        }
        if let Some(ix) = keep.and_then(|editor| self.tabs.iter().position(|tab| tab.editor == editor)) {
            self.activate(ix, window, cx);
        }
        if self.tabs.iter().any(|tab| tab.dirty) {
            self.message = Some("Tabs with unsaved changes remain open".into());
        }
        cx.notify();
    }

    /// Closes the tabs after `ix` in its group, and shows it (those with
    /// unsaved changes stay, with a warning).
    pub(super) fn close_to_the_right(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (keep, group) = (self.tabs[ix].editor.clone(), self.tabs[ix].group);
        let right: Vec<_> = self.tabs[ix + 1..]
            .iter()
            .filter(|tab| tab.group == group)
            .map(|tab| tab.editor.clone())
            .collect();
        self.close_saved_of(&right, window, cx);
        if let Some(ix) = self.tab_index(&keep) {
            self.activate(ix, window, cx);
        }
        if right.iter().any(|editor| self.tab_index(editor).is_some()) {
            self.message = Some("Tabs with unsaved changes remain open".into());
        }
        cx.notify();
    }

    /// Closes the tabs of `group` without unsaved changes.
    pub(super) fn close_saved(&mut self, group: usize, window: &mut Window, cx: &mut Context<Self>) {
        let editors: Vec<_> = self.tabs.iter().filter(|tab| tab.group == group).map(|tab| tab.editor.clone()).collect();
        self.close_saved_of(&editors, window, cx);
        cx.notify();
    }

    /// Closes the tabs of these editors but those with unsaved changes.
    pub(super) fn close_saved_of(&mut self, editors: &[Entity<EditorState>], window: &mut Window, cx: &mut Context<Self>) {
        for editor in editors {
            if let Some(ix) = self.tab_index(editor).filter(|ix| !self.tabs[*ix].dirty) {
                self.close(ix, window, cx);
            }
        }
    }

    /// Keeps a preview tab open: the next preview gets a tab of its own.
    pub(super) fn keep_open(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.tabs[ix].preview = false;
        cx.notify();
    }

    /// The uncommitted changes of `path`, side by side, as the Changes panel
    /// and `den diff` show them.
    pub(super) fn open_changes(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(file) = self.repo_path(path) {
            self.open_diff(DiffOf { file, commit: None, source: false }, true, window, cx);
        }
    }

    /// `path` from the task's folder with `/`, as git and a server name it:
    /// a Windows path's `\` would name nothing on a Linux server.
    pub(super) fn repo_path(&self, path: &Path) -> Option<String> {
        let relative = path.strip_prefix(&self.root).ok()?;
        Some(relative.to_string_lossy().replace('\\', "/"))
    }

    /// Whether `path` has uncommitted changes, as the Changes panel last read
    /// them: for a menu, built when it opens.
    pub(super) fn has_changes(&self, path: &Path) -> impl Fn(&App) -> bool + 'static {
        let changes = self.changes.downgrade();
        let file = self.repo_path(path);
        move |cx| {
            file.as_ref()
                .zip(changes.upgrade())
                .is_some_and(|(file, changes)| changes.read(cx).is_changed(file))
        }
    }

    /// A tab's index by its editor, which is unique (paths aren't: a file,
    /// its diff and its side preview share one).
    pub(super) fn tab_index(&self, editor: &Entity<EditorState>) -> Option<usize> {
        self.tabs.iter().position(|tab| &tab.editor == editor)
    }

    pub(super) fn reveal_in_tree(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.show_panel(Panel::Files, cx);
        self.file_tree.update(cx, |tree, cx| tree.reveal(path, cx));
    }

    /// The file of the active tab (which may be a view of it).
    pub(super) fn active_file(&self) -> Option<usize> {
        let active = self.active?;
        if !self.tabs[active].view {
            return Some(active);
        }
        let path = &self.tabs[active].path;
        self.tabs.iter().position(|tab| &tab.path == path && tab.is_file())
    }

    pub(super) fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminals.read(cx).contains_focus(window, cx) {
            self.terminals
                .update(cx, |terminals, cx| terminals.close_focused(window, cx));
            // The last one: the panel stays, saying Cmd-T opens another.
            if self.terminals.read(cx).is_empty() {
                self.focus_ide(window, cx);
            }
            return;
        }
        if let Some(ix) = self.active {
            self.close(ix, window, cx);
        }
    }

    pub(super) fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.step_tab(1, window, cx);
    }

    pub(super) fn prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        self.step_tab(-1, window, cx);
    }

    /// To the next or previous tab of the focused group.
    pub(super) fn step_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active else {
            return;
        };
        let group: Vec<usize> = (0..self.tabs.len()).filter(|ix| self.tabs[*ix].group == self.group).collect();
        let Some(at) = group.iter().position(|ix| *ix == active) else {
            return;
        };
        let next = group[(at as isize + delta).rem_euclid(group.len() as isize) as usize];
        self.activate(next, window, cx);
    }

    /// Split Editor Right/Down: the active tab's file also opens on the
    /// other side, as in VS Code (a Markdown file, with its preview there).
    /// With the split already there, it only changes direction (Move to Other
    /// Side moves tabs).
    pub(super) fn split_editor(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor_split.is_some() {
            self.editor_split = Some(axis);
            return cx.notify();
        }
        let Some(ix) = self.active else {
            return;
        };
        if self.tabs[ix].diff.is_some() {
            self.message = Some("A diff can't be split; move it with Move to Other Side".into());
            return cx.notify();
        }
        self.editor_split = Some(axis);
        if self.tabs[ix].markdown.is_some() {
            return self.open_preview_to_side(&OpenPreviewToSide, window, cx);
        }
        let group = self.tabs[ix].group;
        let view = self.new_view(ix, 1 - group, true, window, cx);
        self.activate(view, window, cx);
    }

    /// Moves a tab to the other group (creating it side by side if there's
    /// no split); if its group is left empty, the split closes.
    pub(super) fn move_to_other_group(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_split.get_or_insert(Axis::Row);
        let from = self.tabs[ix].group;
        let tab = self.tabs.remove(ix);
        let mut tab = tab;
        tab.group = 1 - from;
        self.tabs.push(tab);
        let ix = self.tabs.len() - 1;
        let editor = self.tabs[ix].editor.clone();
        // The group it left shows its most recent tab.
        self.active = None;
        self.normalize_groups();
        let ix = self.tab_index(&editor).unwrap_or(ix);
        self.activate(ix, window, cx);
    }

    /// Open to the Side: `path` in the other group, splitting the editor if
    /// it isn't; open on this side already, as a view of it.
    pub(super) fn open_to_side(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // With nothing open there's no side to put it beside.
        if self.tabs.is_empty() {
            return self.open(path, true, window, cx);
        }
        let other = 1 - self.group;
        if let Some(ix) = self.tabs.iter().position(|tab| tab.shows_file(&path) && tab.group == other) {
            self.tabs[ix].preview = false;
            return self.activate(ix, window, cx);
        }
        self.editor_split.get_or_insert(Axis::Row);
        if let Some(ix) = self.tabs.iter().position(|tab| tab.path == path && tab.is_file()) {
            let view = self.new_view(ix, other, true, window, cx);
            return self.activate(view, window, cx);
        }
        self.group = other;
        self.open(path, true, window, cx);
    }

    /// Markdown: the rendered view in the other group, next to the source,
    /// updating as you type.
    pub(super) fn open_preview_to_side(&mut self, _: &OpenPreviewToSide, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.active else {
            return;
        };
        let tab = &self.tabs[ix];
        if tab.markdown.is_none() || tab.diff.is_some() {
            return;
        }
        let (path, other) = (tab.path.clone(), 1 - tab.group);
        self.tabs[ix].show_source = true;
        self.editor_split.get_or_insert(Axis::Row);
        // A view already on the other side switches to the preview.
        match self.tabs.iter().position(|tab| tab.shows_file(&path) && tab.group == other) {
            Some(view) => {
                self.tabs[view].show_source = false;
                self.mark_shown(view);
            }
            None => {
                self.new_view(ix, other, false, window, cx);
            }
        }
        self.activate(ix, window, cx);
    }

    pub(super) fn zoom_in_preview(&mut self, _: &ZoomInPreview, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_active_preview(|zoom| zoom * ZOOM_STEP, window, cx);
    }

    pub(super) fn zoom_out_preview(&mut self, _: &ZoomOutPreview, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_active_preview(|zoom| zoom / ZOOM_STEP, window, cx);
    }

    pub(super) fn reset_preview_zoom(&mut self, _: &ResetPreviewZoom, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_active_preview(|_| 1.0, window, cx);
    }

    /// The active tab, if it shows rendered Markdown.
    fn active_preview(&self) -> Option<usize> {
        self.active.filter(|&ix| self.tabs[ix].rendered().is_some())
    }

    /// Markdown: the active tab's diagrams wider than its preview are drawn
    /// to fit it, or again at their size, scrolling sideways.
    pub(super) fn fit_preview_diagrams(&mut self, _: &FitPreviewDiagrams, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.active_preview() else {
            return;
        };
        let tab = &self.tabs[ix];
        tab.fit.set(!tab.fit.get());
        if tab.fit.get() {
            // Fitting nothing yet: drawn once, to fit what's shown.
            self.fit_previews(true, window, cx);
        } else {
            tab.fitted.set(0.0);
            self.preview_again(ix, window, cx);
        }
    }

    /// The preview of the tab with `editor` is `width` wide for its text.
    pub(super) fn preview_resized(&mut self, editor: &Entity<EditorState>, width: f32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tab_index(editor) else {
            return;
        };
        if (self.tabs[ix].column.replace(width) - width).abs() >= 1.0 {
            self.fit_previews(false, window, cx);
        }
    }

    /// Draws again the diagrams of the previews shown that fit their width,
    /// if it changed: to the narrowest view of the file shown, as its views
    /// share what they render. At once if its views shown changed (one
    /// opened, hidden or closed), with `now`, or if the widths had been
    /// still a while; a width changing on every frame (a window or a split
    /// dragged) fits again once it stops.
    pub(super) fn fit_previews(&mut self, now: bool, window: &mut Window, cx: &mut Context<Self>) {
        let groups = [Some(0), self.editor_split.map(|_| 1)];
        let shown = groups.map(|group| group.and_then(|group| self.shown_in(group)));
        // A preview not shown (another tab, or its source) forgets its
        // width, which may change meanwhile: shown again, it fits once it's
        // drawn.
        for (ix, tab) in self.tabs.iter().enumerate() {
            if !shown.contains(&Some(ix)) || tab.rendered().is_none() {
                tab.column.set(0.0);
            }
        }
        // It runs after every render: nothing fits, nor did, nothing to do.
        if self.fit_shown.is_empty() && !self.tabs.iter().any(|tab| tab.fit.get()) {
            return;
        }
        let fitting = |ix: usize| {
            let tab = &self.tabs[ix];
            let markdown = tab.rendered()?.entity_id();
            let view = FitView { markdown, editor: tab.editor.entity_id(), width: tab.column.get() };
            (tab.fit.get() && view.width > 0.0).then_some((ix, view))
        };
        let fits = shown.map(|ix| ix.and_then(fitting));
        // As it was: drawn, or waiting for its widths to stop changing.
        if !now && fits.iter().flatten().map(|(_, view)| view).eq(self.fit_shown.iter()) {
            return;
        }
        let shown: Vec<(usize, FitView)> = fits.into_iter().flatten().collect();
        let was = std::mem::replace(&mut self.fit_shown, shown.iter().map(|(_, view)| *view).collect());
        let views = |list: &[FitView], markdown: EntityId| list.iter().filter(|view| view.markdown == markdown).copied().collect::<Vec<_>>();
        let time = cx.background_executor().now();
        let still = self.fit_moved.is_none_or(|at| time.duration_since(at) >= REFIT_AFTER);
        let (mut moved, mut waiting) = (false, false);
        for &(ix, FitView { markdown, .. }) in &shown {
            let (before, after) = (views(&was, markdown), views(&self.fit_shown, markdown));
            let width = after.iter().map(|view| view.width).fold(f32::INFINITY, f32::min);
            let fitted = &self.tabs[ix].fitted;
            if (fitted.get() - width).abs() < 1.0 {
                continue;
            }
            moved |= before != after;
            let same_views = before.iter().map(|view| view.editor).eq(after.iter().map(|view| view.editor));
            if now || still || !same_views {
                fitted.set(width);
                self.preview_again(ix, window, cx);
            } else {
                waiting = true;
            }
        }
        if moved {
            self.fit_moved = Some(time);
        }
        // Each change puts it off again (a render that changed nothing has
        // returned above); with nothing waiting, it's not drawn again for
        // nothing (the timer's own call, `now`, is ending anyway).
        if waiting {
            self.refit = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(REFIT_AFTER).await;
                this.update_in(cx, |this, window, cx| this.fit_previews(true, window, cx)).ok();
            }));
        } else if !now {
            self.refit = None;
        }
    }

    /// A tab's preview, made again for its zoom or its width.
    fn preview_again(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &self.tabs[ix];
        let text = tab.editor.read(cx).value().to_string();
        tab.preview(&text, window, cx);
        cx.notify();
    }

    /// Cmd and the wheel, or a pinch, over the preview of the tab with
    /// `editor` zoom it by `steps` of ZOOM_GESTURE, a line of the wheel
    /// each: whole ones, as the wheel or the fingers add up to them, so
    /// each draws the diagrams once.
    pub(super) fn zoom_preview_by(&mut self, editor: &Entity<EditorState>, steps: f32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tab_index(editor) else {
            return;
        };
        // What another preview's gesture left is not this one's.
        let (on, gesture) = &mut self.zoom_gesture;
        if *on != Some(editor.entity_id()) {
            *on = Some(editor.entity_id());
            *gesture = 0.0;
        }
        *gesture += steps;
        let whole = gesture.trunc();
        if whole != 0.0 {
            *gesture -= whole;
            self.zoom_preview(ix, |zoom| zoom * ZOOM_GESTURE.powf(whole), window, cx);
        }
    }

    /// A pinch of `delta` (0.1 is 10% larger) in steps of ZOOM_GESTURE.
    pub(super) fn pinch_preview(&mut self, editor: &Entity<EditorState>, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_preview_by(editor, (1.0 + delta).max(0.01).ln() / ZOOM_GESTURE.ln(), window, cx);
    }

    fn zoom_active_preview(&mut self, change: impl FnOnce(f32) -> f32, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.active {
            self.zoom_preview(ix, change, window, cx);
        }
    }

    /// Markdown: a tab's rendered view, its text and its diagrams, larger
    /// or smaller; a diagram is drawn again at its new size.
    fn zoom_preview(&mut self, ix: usize, change: impl FnOnce(f32) -> f32, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &self.tabs[ix];
        if tab.rendered().is_none() {
            return;
        }
        let zoom = change(tab.zoom.get()).clamp(MIN_ZOOM, MAX_ZOOM);
        // Steps back and forth land on 100% again.
        let zoom = if (zoom - 1.0).abs() < 0.01 { 1.0 } else { zoom };
        if zoom == tab.zoom.get() {
            return;
        }
        tab.zoom.set(zoom);
        self.preview_again(ix, window, cx);
    }

    /// Markdown: saves the active tab's rendered view as a PDF where the
    /// user says, and says how it went.
    pub(super) fn export_preview_pdf(&mut self, _: &ExportPreviewPdf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_preview().map(|ix| &self.tabs[ix]) else {
            return;
        };
        let text = tab.editor.read(cx).value().to_string();
        // A doc's path is its title, dots and slashes and all.
        let title = if tab.doc {
            tab.path.to_string_lossy().into_owned()
        } else {
            tab.path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default()
        };
        // A doc's title can have a `:` or a `/`, which Finder's names can't.
        let name = title.replace([':', '/'], " -");
        let page = pdf::html(&diagram::with_diagrams(&text, Config::get(cx).font_size(TextArea::Preview), None), &title);
        // A remote file's folder is not on this Mac, and a doc's path is its
        // title: their images are not found, and the PDF goes to the home
        // folder.
        let folder = tab.path.parent().filter(|folder| self.local && folder.is_absolute()).map(Path::to_path_buf);
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let to = cx.prompt_for_new_path(folder.as_deref().unwrap_or(&home), Some(&format!("{name}.pdf")));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(to))) = to.await else {
                return;
            };
            let name = to.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            let saved = async {
                let export = pdf::Export::start(&page, folder.as_deref(), &to)?;
                let started = std::time::Instant::now();
                while !export.loaded() {
                    if started.elapsed() > std::time::Duration::from_secs(20) {
                        return Err("the page did not load".to_string());
                    }
                    cx.background_executor().timer(std::time::Duration::from_millis(50)).await;
                }
                export.print();
                loop {
                    match export.done() {
                        Some(true) => return Ok(()),
                        Some(false) => return Err("printing failed".to_string()),
                        None => cx.background_executor().timer(std::time::Duration::from_millis(50)).await,
                    }
                }
            }
            .await;
            this.update(cx, |this, cx| {
                this.message = Some(match saved {
                    Ok(()) => format!("Saved {name}").into(),
                    Err(error) => format!("Couldn't save {name}: {error}").into(),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn toggle_word_wrap(&mut self, _: &ToggleWordWrap, _: &mut Window, cx: &mut Context<Self>) {
        Config::update(cx, |config| config.word_wrap = !config.word_wrap);
        crate::app_menu::set(cx);
        cx.notify();
    }

    /// Applies the config's indentation to the files that don't show their
    /// own, if it changed (in any task).
    pub(super) fn apply_tab(&mut self, cx: &mut Context<Self>) {
        let tab = Config::get(cx).tab();
        if (tab.tab_size, tab.hard_tabs) == self.tab {
            return;
        }
        self.tab = (tab.tab_size, tab.hard_tabs);
        for tab in self.tabs.iter().filter(|tab| tab.is_file()) {
            tab.editor.update(cx, |state, cx| {
                let tab = indentation(&state.value(), cx);
                state.set_tab_size(tab, cx);
            });
        }
    }

    /// Applies the config's word wrap to the tabs if it changed (in any task).
    pub(super) fn apply_word_wrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wrap = Config::get(cx).word_wrap;
        if wrap == self.word_wrap {
            return;
        }
        self.word_wrap = wrap;
        // The sides of a diff don't wrap, to stay aligned.
        for tab in self.tabs.iter().filter(|tab| tab.old.is_none()) {
            tab.editor.update(cx, |state, cx| state.set_soft_wrap(wrap, window, cx));
        }
    }
}
