//! Lenses: the bar above the file list that switches it between the files
//! themselves and the tools that work on them. A tool lens docks its view
//! (Clean Up's two tabs, Re-encode) where the list was; the sidebar, the
//! titlebar and the inspector stay, and going to another folder gives the
//! list back.

use super::*;

/// What the content pane shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Lens {
    Files,
    /// Clean Up › File Names.
    Names,
    /// Clean Up › Streams.
    Streams,
    Reencode,
}

const LENSES: [(Lens, &str); 4] = [
    (Lens::Files, "Files"),
    (Lens::Names, "Names"),
    (Lens::Streams, "Streams"),
    (Lens::Reencode, "Re-encode"),
];

impl Workspace {
    /// The lens showing, from the tool that is docked.
    pub(super) fn lens(&self, cx: &App) -> Lens {
        match (&self.cleanup, &self.reencode) {
            (Some(cleanup), _) => match cleanup.read(cx).tab() {
                CleanUpTab::FileNames => Lens::Names,
                CleanUpTab::Streams => Lens::Streams,
            },
            (None, Some(_)) => Lens::Reencode,
            (None, None) => Lens::Files,
        }
    }

    /// A tool is docked in the list's place.
    pub(super) fn tool_docked(&self) -> bool {
        self.cleanup.is_some() || self.reencode.is_some()
    }

    pub(super) fn set_lens(&mut self, lens: Lens, window: &mut Window, cx: &mut Context<Self>) {
        match lens {
            Lens::Files => self.show_files(window, cx),
            Lens::Names => self.open_clean_up(CleanUpTab::FileNames, window, cx),
            Lens::Streams => self.open_clean_up(CleanUpTab::Streams, window, cx),
            Lens::Reencode => self.open_reencode(window, cx),
        }
    }

    /// Back to the file list, with the keyboard on it.
    pub(super) fn show_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_lens = None;
        self.leave_tool(cx);
        self.browser.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Undocks the tool. Its job, if it started one, carries on; a
    /// re-encode's view is kept for Show Re-encode while it runs.
    pub(super) fn leave_tool(&mut self, cx: &mut Context<Self>) {
        self.cleanup = None;
        if let Some(sheet) = self.reencode.take()
            && sheet.read(cx).running(cx)
        {
            self.parked_reencode = Some(sheet);
        }
    }

    /// Docks `lens` on `root`. A folder other than the one shown is gone
    /// to first, so the breadcrumb says what the tool looks through; the
    /// lens follows when it is reached ([`Workspace::retarget_tool`]).
    /// False when it went there instead of docking.
    pub(super) fn reach(&mut self, lens: Lens, root: &Path, cx: &mut Context<Self>) -> bool {
        if root == self.browser.read(cx).dir() {
            // A tool lens looks at the folder, not at a file in it.
            self.browser
                .update(cx, |browser, cx| browser.select_none(cx));
            return true;
        }
        self.pending_lens = Some(lens);
        let root = root.to_owned();
        self.browser
            .update(cx, |browser, cx| browser.navigate(root, cx));
        false
    }

    /// The folder shown changed. A tool waiting for this folder is docked
    /// on it; one docked on another folder gives the list back, because a
    /// tool reads everything below its folder and going somewhere should
    /// not start that. A device has no tools.
    pub(super) fn retarget_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = self.browser.read(cx).dir().to_owned();
        let Some(lens) = self.pending_lens.take() else {
            let elsewhere = match (&self.cleanup, &self.reencode) {
                (Some(cleanup), _) => cleanup.read(cx).root() != dir,
                (None, Some(sheet)) => sheet.read(cx).root() != dir,
                (None, None) => false,
            };
            if elsewhere {
                self.leave_tool(cx);
                cx.notify();
            }
            return;
        };
        if mtp::is_device_path(&dir) {
            self.show_files(window, cx);
            return;
        }
        match lens {
            Lens::Files => {}
            Lens::Names => self.dock_clean_up(dir, CleanUpTab::FileNames, window, cx),
            Lens::Streams => self.dock_clean_up(dir, CleanUpTab::Streams, window, cx),
            Lens::Reencode => self.present_reencode(dir, window, cx),
        }
    }

    /// The lens bar: Files, then each tool with how many of the videos
    /// listed here it would change.
    pub(super) fn render_lens_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::of(cx);
        let counts = self.browser.read(cx).tool_counts(cx);
        let this = cx.entity().downgrade();
        // A tool has no status bar, so what is running shows here.
        let activity = self
            .tool_docked()
            .then(|| self.browser.read(cx).render_activity(cx))
            .flatten();
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(size::GAP)
            .h(size::LENS_BAR)
            .px(size::ROW_INSET * 2.)
            .border_b(size::HAIRLINE)
            .border_color(t.separator)
            .child(
                ui::counted_tabs(
                    "lens",
                    &LENSES,
                    &[
                        None,
                        Some(counts.names),
                        Some(counts.streams),
                        Some(counts.smaller),
                    ],
                    self.lens(cx),
                    move |lens, window, cx| {
                        this.update(cx, |this, cx| this.set_lens(lens, window, cx))
                            .ok();
                    },
                    cx,
                )
                .flex_none()
                .w(size::LENS_SWITCH),
            )
            .children(activity.map(|activity| {
                div()
                    .flex_shrink(1.)
                    .min_w_0()
                    .mr(-size::TRIGGER_PADDING)
                    .text_size(text::SMALL)
                    .line_height(text::SMALL_LINE)
                    .text_color(t.secondary_label)
                    .child(activity)
            }))
    }
}
