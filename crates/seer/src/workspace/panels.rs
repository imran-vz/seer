//! The window's small sheets: About, Settings, and the guide to what Seer
//! can do (which is also the first-run welcome), and the titlebar's Tools
//! menu, which names every tool in one place.

use super::*;

/// One of the window's small sheets. Only one is open at a time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Panel {
    About,
    Settings,
    /// What Seer can do, and where each tool is.
    Guide,
    /// The guide as shown once, at the first launch.
    Welcome,
}

/// One entry of the guide: a tool, what it does, and the command that
/// opens it (for its shortcut).
struct Topic {
    name: &'static str,
    what: &'static str,
    /// Where it is on screen, for someone who doesn't use shortcuts.
    place: &'static str,
    command: Option<Command>,
}

/// The guide, in the order a folder of media is dealt with: look, tidy,
/// shrink, then what runs alongside.
const GUIDE: &[(&str, &[Topic])] = &[
    (
        "Look",
        &[
            Topic {
                name: "Media columns",
                what: "Every video and audio file shows its resolution, codec, channels and \
                       length in the list. Click a column title to sort by it.",
                place: "The file list",
                command: None,
            },
            Topic {
                name: "Inspector",
                what: "Select a file for its streams, tags and a tidier name. With nothing \
                       selected it sums up the folder.",
                place: "The pane on the right",
                command: Some(Command::ToggleInspector),
            },
            Topic {
                name: "Quick Look",
                what: "Previews the selected file: video, audio, images, PDFs, text. The arrows \
                       move through the folder while it is open.",
                place: "Select a file and press Space",
                command: Some(Command::QuickLook),
            },
            Topic {
                name: "Bit rate",
                what: "Charts how a file’s bit rate changes over its length, and how much of it \
                       each stream takes.",
                place: "Inspector › Bit Rate",
                command: Some(Command::AnalyzeBitrate),
            },
        ],
    ),
    (
        "Tidy",
        &[
            Topic {
                name: "Rename Files",
                what: "Turns release names into “Title (Year)” for every video in a folder. \
                       Review the list, untick what to keep, and rename the rest together.",
                place: "Names, above the list",
                command: Some(Command::RenameFiles),
            },
            Topic {
                name: "Clean Up",
                what: "Fixes stream names and removes the subtitles and duplicate tracks you \
                       don’t want, across a folder. Nothing is re-encoded.",
                place: "Streams, above the list",
                command: Some(Command::CleanUp),
            },
            Topic {
                name: "One file’s streams",
                what: "Tick the tracks to drop from a single file, or keep only one language.",
                place: "Inspector › Streams",
                command: None,
            },
        ],
    ),
    (
        "Shrink",
        &[Topic {
            name: "Re-encode",
            what: "Shows what encoding each video again would save, and how long it would take, \
                   before anything starts. It carries on if you quit Seer.",
            place: "Re-encode, above the list",
            command: Some(Command::Reencode),
        }],
    ),
    (
        "Alongside",
        &[
            Topic {
                name: "Activity",
                what: "Copies, rewrites and re-encodes run in the background. The status bar \
                       shows their progress; click it for each file.",
                place: "The status bar",
                command: Some(Command::ShowActivity),
            },
            Topic {
                name: "Right-click",
                what: "A row’s menu has the file’s commands, then the tools for its folder. \
                       Right-click a folder to run a tool on just that folder.",
                place: "Any row",
                command: Some(Command::ContextMenu),
            },
            Topic {
                name: "Settings",
                what: "Light or dark, and whether Seer suggests what a folder’s tools would \
                       change.",
                place: "Tools › Settings…",
                command: Some(Command::Settings),
            },
        ],
    ),
];

const APPEARANCES: [(Appearance, &str); 3] = [
    (Appearance::System, "System"),
    (Appearance::Light, "Light"),
    (Appearance::Dark, "Dark"),
];

impl Workspace {
    pub(super) fn show_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal() {
            return;
        }
        self.close_places(false, window, cx);
        self.remember_focus(window, cx);
        self.panel = Some(panel);
        self.about_focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn close_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel.take() else {
            return;
        };
        // The welcome is shown once.
        if panel == Panel::Welcome && !self.welcomed {
            self.welcomed = true;
            self.schedule_save(window, cx);
        }
        self.restore_focus(window, cx);
        cx.notify();
    }

    /// Shows the welcome the first time Seer is opened.
    pub(super) fn welcome_once(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.welcomed {
            self.show_panel(Panel::Welcome, window, cx);
        }
    }

    fn set_appearance(
        &mut self,
        appearance: Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.appearance = appearance;
        // The window's appearance follows, and the theme with it.
        native::set_appearance(appearance.dark());
        self.schedule_save(window, cx);
        cx.notify();
    }

    fn set_hints(&mut self, hints: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.hints = hints;
        self.inspector
            .update(cx, |inspector, cx| inspector.set_hints(hints, cx));
        self.schedule_save(window, cx);
        cx.notify();
    }

    pub(super) fn render_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        Some(match self.panel? {
            Panel::About => self.render_about(cx),
            Panel::Settings => self.render_settings(cx),
            Panel::Guide => self.render_guide(false, cx),
            Panel::Welcome => self.render_guide(true, cx),
        })
    }

    /// A sheet's Escape and Return: close it.
    fn closer(cx: &mut Context<Self>) -> impl Fn(&mut Window, &mut App) + Clone + 'static {
        let this = cx.entity().downgrade();
        move |window: &mut Window, cx: &mut App| {
            this.update(cx, |this, cx| this.close_panel(window, cx))
                .ok();
        }
    }

    /// Settings: each one applies as it is changed.
    fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let close = Self::closer(cx);
        let this = cx.entity().downgrade();
        let appearance = ui::segmented(
            "appearance",
            &APPEARANCES,
            self.appearance,
            {
                let this = this.clone();
                move |appearance, window, cx| {
                    this.update(cx, |this, cx| this.set_appearance(appearance, window, cx))
                        .ok();
                }
            },
            cx,
        )
        .w(size::MODE_SWITCH);
        let hints = ui::Checkbox::new("hints", self.hints)
            .label("Suggest what a folder’s tools would change")
            .accessible_label("Suggest what a folder’s tools would change")
            .on_toggle(move |on, window, cx| {
                this.update(cx, |this, cx| this.set_hints(on, window, cx))
                    .ok();
            });
        let row = |label: &'static str, control: AnyElement, detail: &'static str| {
            div()
                .flex()
                .items_start()
                .gap(size::GAP_GROUP)
                .child(
                    div()
                        .flex_none()
                        .w(size::SETTINGS_LABEL)
                        .h(size::CONTROL_SMALL)
                        .flex()
                        .items_center()
                        .text_size(text::BODY)
                        .line_height(text::BODY_LINE)
                        .text_color(t.secondary_label)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(size::GAP_SMALL)
                        .child(
                            div()
                                .min_h(size::CONTROL_SMALL)
                                .flex()
                                .items_center()
                                .child(control),
                        )
                        .child(
                            div()
                                .text_size(text::SMALL)
                                .line_height(text::SMALL_LINE)
                                .text_color(t.secondary_label)
                                .child(detail),
                        ),
                )
        };
        ui::Sheet::new("settings", "Settings")
            .status("Changes apply as you make them.")
            .body(
                div()
                    .flex()
                    .flex_col()
                    .gap(size::GAP_GROUP)
                    .child(row(
                        "Appearance",
                        appearance.into_any_element(),
                        "System follows your computer’s light or dark setting.",
                    ))
                    .child(row(
                        "Suggestions",
                        hints.into_any_element(),
                        "With nothing selected, the inspector says how many names, streams \
                         and videos in the folder could be tidied or made smaller.",
                    )),
            )
            .focus(&self.about_focus)
            .on_dismiss(close.clone())
            .on_confirm(close)
            .button(
                ui::Button::new("close-settings", "Done")
                    .primary()
                    .on_click(cx.listener(|this, _, window, cx| this.close_panel(window, cx))),
            )
            .into_any_element()
    }

    /// The guide: every tool, what it does, where it is and its shortcut.
    /// `welcome` is the same list under a greeting, shown once.
    fn render_guide(&self, welcome: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let close = Self::closer(cx);
        let topic = |topic: &Topic| {
            div()
                .flex()
                .items_start()
                .gap(size::GAP_GROUP)
                .child(
                    div()
                        .flex_none()
                        .w(size::GUIDE_NAME)
                        .text_size(text::BODY)
                        .line_height(text::BODY_LINE)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.label)
                        .child(topic.name),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(size::GAP_TINY)
                        .child(
                            div()
                                .text_size(text::BODY)
                                .line_height(text::BODY_LINE)
                                .text_color(t.label)
                                .child(topic.what),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(size::GAP)
                                .text_size(text::SMALL)
                                .line_height(text::SMALL_LINE)
                                .text_color(t.secondary_label)
                                .font_features(theme::tabular())
                                .child(topic.place)
                                .children(
                                    topic
                                        .command
                                        .and_then(platform::shortcut)
                                        .map(|keys| div().child(format!("·  {keys}"))),
                                ),
                        ),
                )
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(size::GAP_GROUP)
            .children(GUIDE.iter().map(|(group, topics)| {
                div()
                    .flex()
                    .flex_col()
                    .gap(size::GAP)
                    .child(ui::section_header(*group, cx))
                    .children(topics.iter().map(topic))
            }));
        let (title, status, done) = match welcome {
            true => (
                "Welcome to Seer",
                "See what your media files really contain, then put them in order.",
                "Get Started",
            ),
            false => (
                "Seer Guide",
                "What Seer can do, and where each tool is.",
                "Done",
            ),
        };
        ui::Sheet::new("guide", title)
            .status(status)
            .accessory(ui::trace_glyph(cx))
            .body(body)
            .note(match welcome {
                true => "Originals go to the Trash. This is in Help › Seer Guide.",
                false => "Originals go to the Trash, and nothing is overwritten.",
            })
            .focus(&self.about_focus)
            .on_dismiss(close.clone())
            .on_confirm(close)
            .button(
                ui::Button::new("close-guide", done)
                    .primary()
                    .on_click(cx.listener(|this, _, window, cx| this.close_panel(window, cx))),
            )
            .into_any_element()
    }

    /// The titlebar's Tools menu: every tool by name with its shortcut,
    /// then Settings and the guide, sent to the file list as if it had
    /// focus. Enabled states come from the window when the menu opens.
    pub(super) fn tools_menu(&self, labelled: bool, cx: &mut Context<Self>) -> AnyElement {
        let list = self.browser.read(cx).focus_handle(cx);
        let workspace = cx.entity().downgrade();
        let button = match labelled {
            true => ui::MenuButton::labelled("tools", IconName::BrushCleaning, TOOLS),
            false => ui::MenuButton::new("tools", IconName::BrushCleaning, TOOLS),
        };
        button
            .menu_from_end(move |menu, window, cx| {
                let can = workspace
                    .upgrade()
                    .map_or(Availability::EVERYTHING, |workspace| {
                        workspace.read(cx).availability(window, cx)
                    });
                let item = |command: Command, action: Box<dyn Action>, needs: Needs| {
                    ui::menu_item(
                        platform::label(command),
                        action,
                        Some(command),
                        !can.allows(needs),
                    )
                };
                menu.action_context(list.clone())
                    .item(item(
                        Command::RenameFiles,
                        Box::new(RenameFiles),
                        Needs::CleanUp,
                    ))
                    .item(item(Command::CleanUp, Box::new(CleanUp), Needs::CleanUp))
                    .item(item(Command::Reencode, Box::new(Reencode), Needs::CleanUp))
                    .separator()
                    .item(item(
                        Command::AnalyzeBitrate,
                        Box::new(AnalyzeBitrate),
                        Needs::SingleMedia,
                    ))
                    .item(item(
                        Command::ShowActivity,
                        Box::new(ShowActivity),
                        Needs::Activity,
                    ))
                    .separator()
                    .item(item(
                        Command::Settings,
                        Box::new(ShowSettings),
                        Needs::Nothing,
                    ))
                    .item(item(Command::Guide, Box::new(ShowGuide), Needs::Nothing))
            })
            .into_any_element()
    }
}

/// The Tools button's label, and its name when it is only an icon.
pub(super) const TOOLS: &str = "Tools";
