//! Settings, in a modal (Cmd-, or the gear): they're app-wide, not per task.
//! At the top a search box that searches everything; on the left an index of
//! sections; on the right the chosen section, as its own page (while
//! searching, every section with a match). Keyboard Shortcuts is the same
//! modal with only the shortcuts, so a search there finds nothing else.

use gpui_kit::component::{input::InputEvent, kbd::Kbd, switch::Switch};

use super::*;
use crate::shortcuts::{self, SHORTCUTS, Shortcut};

/// Sections, in index order.
const SECTIONS: [&str; 6] = ["Appearance", "Editor", "Workspaces", "Terminals", "Git", "Updates"];

pub(super) struct Settings {
    focus: FocusHandle,
    /// Keyboard Shortcuts instead of Settings.
    shortcuts: bool,
    search: Entity<InputState>,
    /// The extensions formatted on save, as typed.
    format_on_save: Entity<InputState>,
    /// The page, to start each one at its top.
    scroll: ScrollHandle,
    section: usize,
    /// Shortcut waiting for its new key combination, and what intercepts keys
    /// meanwhile (before they do what they already do).
    recording: Option<(&'static str, Subscription)>,
    /// The chosen combination already belongs to another shortcut: ask before
    /// taking it away (a shortcut is never removed silently).
    conflict: Option<Conflict>,
    /// The search's and the extensions' (they go when Settings closes).
    _subscriptions: [Subscription; 2],
}

struct Conflict {
    id: &'static str,
    keys: String,
    other: &'static Shortcut,
}

impl Settings {
    #[cfg(test)]
    pub(super) fn shortcuts_only(&self) -> bool {
        self.shortcuts
    }
}

impl Den {
    /// Opens settings (or focuses them if already open).
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_as(false, window, cx);
    }

    /// Opens Keyboard Shortcuts (or goes to it from Settings).
    pub(super) fn open_keyboard_shortcuts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_as(true, window, cx);
    }

    fn open_settings_as(&mut self, shortcuts: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.new_task = None;
        self.confirm_remove = None;
        self.confirm_force_remove = None;
        self.error = None;
        if self.settings.is_none() {
            let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
            let subscription = cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            });
            let typed = Config::get(cx).format_on_save.join(", ");
            let format_on_save =
                cx.new(|cx| InputState::new(window, cx).placeholder("json, ts, go").default_value(typed));
            let format_subscription = cx.subscribe(&format_on_save, |_, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let extensions = extensions(&input.read(cx).value());
                    Config::update(cx, |config| config.format_on_save = extensions);
                }
            });
            self.settings = Some(Settings {
                focus: cx.focus_handle(),
                shortcuts,
                search,
                format_on_save,
                scroll: ScrollHandle::new(),
                section: 0,
                recording: None,
                conflict: None,
                _subscriptions: [subscription, format_subscription],
            });
        }
        if let Some(settings) = &mut self.settings {
            if settings.shortcuts != shortcuts {
                settings.shortcuts = shortcuts;
                settings.scroll.set_offset(point(px(0.), px(0.)));
                settings.search.update(cx, |search, cx| search.set_value("", window, cx));
            }
            let placeholder = if shortcuts { "Search shortcuts by name or keys" } else { "Search settings" };
            settings.search.update(cx, |search, cx| {
                search.set_placeholder(placeholder, window, cx);
                search.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Shows a section's page; a search in progress ends.
    fn go_to_section(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(settings) = &mut self.settings {
            settings.section = ix;
            settings.scroll.set_offset(point(px(0.), px(0.)));
            settings.search.update(cx, |search, cx| search.set_value("", window, cx));
            cx.notify();
        }
    }

    /// "Change": the next combination pressed (without doing what it already
    /// does) becomes this shortcut's. Esc cancels.
    fn record_shortcut(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let den = cx.entity().downgrade();
        let interceptor = cx.intercept_keystrokes(move |event, _, cx| {
            let keystroke = &event.keystroke;
            // Only modifiers: not a combination yet.
            if matches!(keystroke.key.as_str(), "shift" | "control" | "alt" | "platform" | "function" | "cmd" | "ctrl" | "fn") {
                return;
            }
            cx.stop_propagation();
            let keystroke = keystroke.clone();
            den.update(cx, |this, cx| this.recorded(id, keystroke, cx)).ok();
        });
        if let Some(settings) = &mut self.settings {
            settings.recording = Some((id, interceptor));
            settings.conflict = None;
        }
        cx.notify();
    }

    fn recorded(&mut self, id: &'static str, keystroke: Keystroke, cx: &mut Context<Self>) {
        let Some(settings) = &mut self.settings else {
            return;
        };
        settings.recording = None;
        let plain_escape = keystroke.key == "escape" && !keystroke.modifiers.modified();
        if !plain_escape {
            self.set_shortcut(id, Some(keystroke.unparse(shortcuts::host_os())), cx);
        }
        cx.notify();
    }

    /// Changes a shortcut's combination (`None`: no shortcut). If it belongs to
    /// another, changes nothing and asks.
    fn set_shortcut(&mut self, id: &'static str, keys: Option<String>, cx: &mut Context<Self>) {
        let keys = keys.unwrap_or_default();
        let conflict = shortcuts::set(id, &keys, cx).err().map(|other| Conflict { id, keys, other });
        if let Some(settings) = &mut self.settings {
            settings.conflict = conflict;
        }
        cx.notify();
    }

    /// "Reassign It Here": the other shortcut is left without a combination and this one goes to the chosen one.
    fn resolve_conflict(&mut self, cx: &mut Context<Self>) {
        let Some(conflict) = self.settings.as_mut().and_then(|settings| settings.conflict.take()) else {
            return;
        };
        self.set_shortcut(conflict.other.id, None, cx);
        self.set_shortcut(conflict.id, Some(conflict.keys), cx);
    }

    pub(super) fn render_settings(&self, settings: &Settings, cx: &mut Context<Self>) -> impl IntoElement {
        let query = settings.search.read(cx).value().trim().to_lowercase();
        let matches = |text: &str| query.is_empty() || text.to_lowercase().contains(&query);

        let searching = !query.is_empty();
        if settings.shortcuts {
            let rows = self.render_shortcuts(settings, &matches, cx);
            let nothing = rows.is_empty();
            let theme = cx.theme();
            let content = v_flex()
                .id("settings-sections")
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_y_scroll()
                .track_scroll(&settings.scroll)
                .pb_8()
                .gap_1()
                .children(rows)
                .when(nothing, |el| {
                    el.child(div().pt_4().px_3().text_color(theme.muted_foreground).child("No shortcuts match your search."))
                });
            return self.settings_modal(settings, "Keyboard Shortcuts", content, cx).into_any_element();
        }
        let sections: Vec<(AnyElement, bool)> = vec![
            self.render_appearance(&matches, cx),
            self.render_editor(settings, &matches, cx),
            self.render_workspaces(&matches, cx),
            self.render_terminals(&matches, cx),
            self.render_git(&matches, cx),
            self.render_updates(&matches, cx),
        ];
        let visible: Vec<bool> = sections.iter().map(|(_, visible)| *visible).collect();
        let nothing = !visible.iter().any(|visible| *visible);
        // A page per section; searching, every section with a match.
        let shown: Vec<AnyElement> = sections
            .into_iter()
            .enumerate()
            .filter(|(ix, (_, visible))| if searching { *visible } else { *ix == settings.section })
            .map(|(_, (section, _))| section)
            .collect();

        let theme = cx.theme();
        let index = v_flex()
            .w(px(200.))
            .flex_none()
            .pt_2()
            .pr_2()
            .gap_0p5()
            .border_r_1()
            .border_color(theme.border)
            .children(SECTIONS.iter().enumerate().map(|(ix, title)| {
                let selected = !searching && settings.section == ix;
                div()
                    .id(("settings-index", ix))
                    .px_3()
                    .py_1()
                    .rounded(theme.radius)
                    .when(selected, |el| el.font_semibold().text_color(theme.foreground))
                    .when(!selected, |el| el.text_color(theme.muted_foreground))
                    .when(searching && !visible[ix], |el| el.opacity(0.4))
                    .hover(|style| style.bg(theme.accent))
                    .child(*title)
                    .on_click(cx.listener(move |this, _, window, cx| this.go_to_section(ix, window, cx)))
            }))
            .child(
                div()
                    .id("settings-index-shortcuts")
                    .px_3()
                    .py_1()
                    .rounded(theme.radius)
                    .text_color(theme.muted_foreground)
                    .hover(|style| style.bg(theme.accent))
                    .child("Keyboard Shortcuts →")
                    .on_click(cx.listener(|this, _, window, cx| this.open_keyboard_shortcuts(window, cx))),
            );

        let content = v_flex()
            .id("settings-sections")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .track_scroll(&settings.scroll)
            .pl_6()
            .pr_4()
            .pb_8()
            .children(shown)
            .when(nothing, |el| {
                el.child(div().pt_4().text_color(theme.muted_foreground).child("No settings match your search."))
            });
        let body = h_flex().items_start().size_full().child(index).child(content);
        self.settings_modal(settings, "Settings", body, cx).into_any_element()
    }

    /// The modal around a page: its title, the search and `body`.
    fn settings_modal(&self, settings: &Settings, title: &'static str, body: impl IntoElement, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui_kit::black().opacity(0.25))
            .occlude()
            .child(
                v_flex()
                    .id("settings")
                    .track_focus(&settings.focus)
                    .w(relative(0.9))
                    .max_w(px(1100.))
                    .h(relative(0.85))
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .text_ui(cx)
                    // A click outside closes it.
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_settings(window, cx)))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" {
                            this.close_settings(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        h_flex()
                            .h(px(40.))
                            .flex_none()
                            .px_4()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(div().flex_1().font_semibold().child(title))
                            .child(
                                icon_button("settings-close", "icons/tab-close.svg", cx)
                                    .on_click(cx.listener(|this, _, window, cx| this.close_settings(window, cx))),
                            ),
                    )
                    .child(div().px_4().py_3().flex_none().child(Input::new(&settings.search)))
                    .child(h_flex().items_start().flex_1().min_h_0().px_4().child(body)),
            )
    }

    /// Section title and its rows, and whether anything in it matches the search.
    fn section(title: &'static str, rows: Vec<AnyElement>, visible: bool, cx: &App) -> (AnyElement, bool) {
        let theme = cx.theme();
        let element = v_flex()
            .when(visible, |el| {
                el.pt_5()
                    .gap_1()
                    .child(div().pb_1().text_lg().font_semibold().text_color(theme.foreground).child(title))
                    .children(rows)
            })
            .into_any_element();
        (element, visible)
    }

    fn render_appearance(&self, matches: &dyn Fn(&str) -> bool, cx: &mut Context<Self>) -> (AnyElement, bool) {
        let sizes = [
            (TextArea::Interface, "Interface Font Size", "File tree, tabs, lists and panels."),
            (TextArea::Editor, "Editor Font Size", "Code and diffs."),
            (TextArea::Preview, "Markdown Preview Font Size", "Rendered Markdown files."),
            (TextArea::Terminal, "Terminal Font Size", "Every terminal."),
        ];
        let visible = ["Appearance", "Theme", "System", "Light", "Dark", "text"]
            .iter()
            .chain(sizes.iter().map(|(_, title, _)| title))
            .any(|text| matches(text));
        let current = Config::get(cx).theme;
        let choices = h_flex().gap_2().children(
            [(ThemeChoice::System, "System"), (ThemeChoice::Light, "Light"), (ThemeChoice::Dark, "Dark")]
                .into_iter()
                .map(|(choice, label)| {
                    chip(label, label, current == choice, cx)
                        .on_click(cx.listener(move |this, _, window, cx| this.set_theme(choice, window, cx)))
                }),
        );
        let step = |id: String, label: &'static str, area: TextArea, size: f32| {
            step(id, label, cx).on_click(cx.listener(move |this, _, _, cx| this.set_font_size(area, Some(size), cx)))
        };
        let mut rows = vec![setting("Theme", "Light, dark, or match the system.", choices, cx)];
        for (ix, (area, title, description)) in sizes.into_iter().enumerate() {
            let size = Config::get(cx).font_size(area);
            let control = h_flex()
                .gap_2()
                .child(step(format!("font-smaller-{ix}"), "−", area, size - 1.))
                .child(div().w(px(48.)).flex().justify_center().child(format!("{size} px")))
                .child(step(format!("font-larger-{ix}"), "+", area, size + 1.))
                .when(size != area.default_size(), |el| {
                    el.child(
                        link(format!("font-reset-{ix}"), "↺", cx)
                            .on_click(cx.listener(move |this, _, _, cx| this.set_font_size(area, None, cx))),
                    )
                });
            rows.push(setting(title, description, control, cx));
        }
        Self::section(SECTIONS[0], rows, visible, cx)
    }

    fn render_editor(&self, settings: &Settings, matches: &dyn Fn(&str) -> bool, cx: &mut Context<Self>) -> (AnyElement, bool) {
        let visible = [SECTIONS[1], "Auto Save", "autosave", "focus", "Format on Save", "Format Document", "json", "Diff Layout", "Side by Side", "One Column", "Tab Size", "Indent with Tabs", "indentation", "spaces"]
            .iter().any(|text| matches(text));
        let layout = Config::get(cx).diff_layout;
        let layouts = h_flex().gap_2().children(
            [(DiffLayout::OneColumn, "One Column"), (DiffLayout::SideBySide, "Side by Side")]
                .into_iter()
                .map(|(choice, label)| {
                    chip(label, label, layout == choice, cx)
                        .on_click(cx.listener(move |_, _, _, cx| crate::workspace::set_diff_layout(choice, cx)))
                }),
        );
        let tab = Config::get(cx).tab();
        let set_tab_size = |size: Option<usize>| {
            cx.listener(move |_, _, _, cx| {
                Config::update(cx, |config| config.tab_size = size.map(|size| size.clamp(1, 8)).filter(|size| *size != config::DEFAULT_TAB_SIZE));
                cx.refresh_windows();
            })
        };
        let tab_size = h_flex()
            .gap_2()
            .child(step("tab-size-smaller".into(), "−", cx).on_click(set_tab_size(Some(tab.tab_size.saturating_sub(1)))))
            .child(div().w(px(48.)).flex().justify_center().child(tab.tab_size.to_string()))
            .child(step("tab-size-larger".into(), "+", cx).on_click(set_tab_size(Some(tab.tab_size + 1))))
            .when(tab.tab_size != config::DEFAULT_TAB_SIZE, |el| el.child(link("tab-size-reset", "↺", cx).on_click(set_tab_size(None))));
        let hard_tabs = Switch::new("indent-with-tabs")
            .accessibility_label("Indent with Tabs")
            .checked(tab.hard_tabs)
            .on_click(cx.listener(|_, checked, _, cx| {
                Config::update(cx, |config| config.indent_with_tabs = *checked);
                cx.refresh_windows();
            }));
        let input = div().max_w(px(480.)).child(Input::new(&settings.format_on_save));
        let auto_save = Switch::new("auto-save-on-focus-loss")
            .accessibility_label("Auto Save on Focus Loss")
            .checked(Config::get(cx).auto_save_on_focus_loss)
            .on_click(cx.listener(|_, checked, _, cx| {
                Config::update(cx, |config| config.auto_save_on_focus_loss = *checked);
                cx.notify();
            }));
        let rows = vec![setting(
            "Tab Size",
            "Spaces per indentation level, for new files and files with nothing indented yet. A file that's already indented keeps its own, with spaces or tabs.",
            tab_size,
            cx,
        ), setting(
            "Indent with Tabs",
            "Tabs instead of spaces, for the same files.",
            hard_tabs,
            cx,
        ), setting(
            "Auto Save on Focus Loss",
            "Save changed files when switching editor tabs, moving focus to another panel, or leaving the window. Uses Format on Save when enabled for the file type.",
            auto_save,
            cx,
        ), setting(
            "Format on Save",
            "File types formatted when saved, separated by commas. Formatting (also Format Document, Shift-Opt-F) uses the repo's .den/format if it has one, else the language server; JSON works without either.",
            input,
            cx,
        ), setting(
            "Diff Layout",
            "Diffs in one column or side by side. Also in a diff's right-click menu and with its shortcut.",
            layouts,
            cx,
        )];
        Self::section(SECTIONS[1], rows, visible, cx)
    }

    fn render_workspaces(&self, matches: &dyn Fn(&str) -> bool, cx: &mut Context<Self>) -> (AnyElement, bool) {
        let visible = [SECTIONS[2], "Only My Worktrees", "worktree", "agent", "Agents Switch Workspace", "switch"].iter().any(|text| matches(text));
        let only = Switch::new("only-own-worktrees")
            .accessibility_label("Only My Worktrees")
            .checked(Config::get(cx).only_own_worktrees)
            .on_click(cx.listener(|_, checked, _, cx| {
                Config::update(cx, |config| config.only_own_worktrees = *checked);
                cx.notify();
            }));
        let switch = Switch::new("agents-switch-workspace")
            .accessibility_label("Agents Switch Workspace")
            .checked(!Config::get(cx).agents_stay_behind)
            .on_click(cx.listener(|_, checked: &bool, _, cx| {
                Config::update(cx, |config| config.agents_stay_behind = !checked);
                cx.notify();
            }));
        let rows = vec![
            setting(
                "Only My Worktrees",
                "The workspaces column shows only the worktrees made with New Worktree, not those the agents make on their own. One in front, or with an agent running in it, always shows.",
                only,
                cx,
            ),
            setting(
                "Agents Switch Workspace",
                "An agent showing you something from its terminal (den show, den diff, den doc…) brings its workspace to the front. Off, it opens there and you stay where you are, until you go to it; its dot in the column says when the agent is done.",
                switch,
                cx,
            ),
        ];
        Self::section(SECTIONS[2], rows, visible, cx)
    }

    fn render_terminals(&self, matches: &dyn Fn(&str) -> bool, cx: &mut Context<Self>) -> (AnyElement, bool) {
        let visible = [SECTIONS[3], "Pane Titles", "split", "title", "Ask Before Closing", "close"].iter().any(|text| matches(text));
        let titles = Switch::new("pane-titles")
            .accessibility_label("Pane Titles")
            .checked(!Config::get(cx).hide_pane_titles)
            .on_click(cx.listener(|_, checked: &bool, _, cx| {
                Config::update(cx, |config| config.hide_pane_titles = !checked);
                cx.refresh_windows();
            }));
        let ask = Switch::new("ask-before-closing")
            .accessibility_label("Ask Before Closing")
            .checked(!Config::get(cx).close_terminals_without_asking)
            .on_click(cx.listener(|_, checked: &bool, _, cx| {
                Config::update(cx, |config| config.close_terminals_without_asking = !checked);
                cx.notify();
            }));
        let rows = vec![
            setting(
                "Pane Titles",
                "A split terminal tab shows each pane's title above it, the one with the focus brighter; a pane is dragged elsewhere by its title. Off, the panes go without.",
                titles,
                cx,
            ),
            setting(
                "Ask Before Closing",
                "Closing a terminal that runs something, such as Claude Code or a server, asks first: closing ends it, and a closed terminal can't be reopened. Off, it closes at once.",
                ask,
                cx,
            ),
        ];
        Self::section(SECTIONS[3], rows, visible, cx)
    }

    fn render_git(&self, matches: &dyn Fn(&str) -> bool, cx: &mut Context<Self>) -> (AnyElement, bool) {
        let visible = [SECTIONS[4], "Author Emails", "email", "graph", "history", "author"].iter().any(|text| matches(text));
        let emails = Switch::new("history-emails")
            .accessibility_label("Author Emails")
            .checked(Config::get(cx).history_emails)
            .on_click(cx.listener(|_, checked: &bool, _, cx| {
                Config::update(cx, |config| config.history_emails = *checked);
                cx.refresh_windows();
            }));
        let rows = vec![setting(
            "Author Emails",
            "The Graph's author column shows each author's email after the name. Off, only the name, and the email in its tooltip.",
            emails,
            cx,
        )];
        Self::section(SECTIONS[4], rows, visible, cx)
    }

    fn render_updates(&self, matches: &dyn Fn(&str) -> bool, cx: &mut Context<Self>) -> (AnyElement, bool) {
        let visible = [SECTIONS[5], "Check for Updates", "automatically", "release", "version"].iter().any(|text| matches(text));
        let check = Switch::new("check-for-updates")
            .accessibility_label("Check for Updates Automatically")
            .checked(Config::get(cx).checks_for_updates())
            .on_click(cx.listener(|_, checked, _, cx| {
                Config::update(cx, |config| config.check_for_updates = Some(*checked));
                if *checked {
                    crate::update::check_now(cx);
                }
                cx.notify();
            }));
        let rows = vec![setting(
            "Check for Updates Automatically",
            "Every few hours, look for a new release and install it in the background. The title bar shows when it's ready; it restarts only when you choose, asking first. Off, Check for Updates in the menu still works.",
            check,
            cx,
        )];
        Self::section(SECTIONS[5], rows, visible, cx)
    }

    /// The shortcuts that match, under their sections.
    fn render_shortcuts(&self, settings: &Settings, matches: &dyn Fn(&str) -> bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let recording = settings.recording.as_ref().map(|(id, _)| *id);
        let mut sections = Vec::new();
        for section in shortcuts::SECTIONS {
            let mut rows = Vec::new();
            for shortcut in SHORTCUTS.iter().filter(|shortcut| shortcut.section == *section) {
                let keys = shortcuts::keys(shortcut, cx);
                let keys_text = keys.as_ref().map(Kbd::format).unwrap_or_default();
                if !matches(shortcut.label) && !matches(&keys_text) {
                    continue;
                }
                rows.push(self.shortcut_row(shortcut, keys, recording, settings, cx));
            }
            if !rows.is_empty() {
                sections.push(Self::section(section, rows, true, cx).0);
            }
        }
        sections
    }

    fn shortcut_row(
        &self,
        shortcut: &'static Shortcut,
        keys: Option<Keystroke>,
        recording: Option<&'static str>,
        settings: &Settings,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let id = shortcut.id;
        let changed = shortcuts::changed(shortcut, cx);
        let keys_element = if recording == Some(id) {
            div().text_color(theme.primary).child("Press a key combination… (Esc to cancel)").into_any_element()
        } else {
            match keys {
                Some(keys) => Kbd::new(keys).into_any_element(),
                None => div().text_color(theme.muted_foreground).child("no shortcut").into_any_element(),
            }
        };
        let conflict = settings.conflict.as_ref().filter(|conflict| conflict.id == id).map(|conflict| {
            let keys = shortcuts::parse(&conflict.keys).map(|keys| Kbd::format(&keys)).unwrap_or_default();
            h_flex()
                .pl_3()
                .pb_1()
                .gap_2()
                .text_ui_small(cx)
                .child(div().text_color(theme.warning).child(format!("{keys} is already “{}”.", conflict.other.label)))
                .child(link(format!("conflict-yes-{id}"), "Reassign It Here", cx).on_click(
                    cx.listener(|this, _, _, cx| this.resolve_conflict(cx)),
                ))
                .child(link(format!("conflict-no-{id}"), "Cancel", cx).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(settings) = &mut this.settings {
                        settings.conflict = None;
                    }
                    cx.notify();
                })))
        });
        v_flex()
            .child(
                h_flex()
                    .id(SharedString::from(format!("shortcut-{id}")))
                    .group("shortcut")
                    .h(px(30.))
                    .px_3()
                    .gap_3()
                    .rounded(theme.radius)
                    .hover(|style| style.bg(theme.accent.opacity(0.5)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(shortcut.label)
                            .when(changed, |el| el.font_semibold()),
                    )
                    .child(keys_element)
                    .child(
                        link(format!("shortcut-change-{id}"), "Change", cx)
                            .on_click(cx.listener(move |this, _, _, cx| this.record_shortcut(id, cx))),
                    )
                    .child(
                        link(format!("shortcut-remove-{id}"), "Remove", cx)
                            .on_click(cx.listener(move |this, _, _, cx| this.set_shortcut(id, None, cx))),
                    )
                    .when(changed, |el| {
                        el.child(
                            link(format!("shortcut-reset-{id}"), "↺", cx)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_shortcut(id, Some(shortcut.default.to_string()), cx)
                                })),
                        )
                    }),
            )
            .children(conflict)
            .into_any_element()
    }
}

/// A setting: bold name, description and its control below, as in VS Code.
fn setting(title: &'static str, description: &'static str, control: impl IntoElement, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .py_2()
        .gap_1()
        .child(div().font_semibold().child(title))
        .child(div().text_color(theme.muted_foreground).child(description))
        .child(div().pt_1().child(control))
        .into_any_element()
}

/// One of a row of choices, highlighted if it's the current one.
fn chip(id: &'static str, label: &'static str, selected: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .when(selected, |el| el.bg(theme.accent).font_semibold())
        .hover(|style| style.bg(theme.accent))
        .child(label)
}

/// The − or + beside a number.
fn step(id: String, label: &'static str, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    div()
        .id(SharedString::from(id))
        .w(px(28.))
        .py_1()
        .flex()
        .justify_center()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .hover(|style| style.bg(theme.accent))
        .child(label)
}

fn link(id: impl Into<SharedString>, label: &'static str, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    div()
        .id(ElementId::Name(id.into()))
        .flex_none()
        .text_ui_small(cx)
        .text_color(theme.link)
        .hover(|style| style.underline())
        .child(label)
}

/// `"JSON, .ts ,go"` → `["json", "ts", "go"]`.
fn extensions(text: &str) -> Vec<String> {
    text.split([',', ' '])
        .map(|ext| ext.trim().trim_start_matches('.').to_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect()
}
