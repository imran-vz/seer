//! Clean Up's File Names tab. The walk, file indices and job belong to the
//! sheet. This tab needs only the paths, even when probing a video fails.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Streams,
    FileNames,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum By {
    #[default]
    Current,
    Suggested,
}

#[derive(Default)]
pub(super) struct NameReview {
    recursive: bool,
    sort: By,
    descending: bool,
}

impl Cleanup {
    pub(super) fn switch_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.applying() || self.tab == tab {
            return;
        }
        self.scan = None;
        self.tab = tab;
        self.tick_anchor = None;
        self.scroll = UniformListScrollHandle::new();
        // A failed job belongs to its own tab. Its receipt stays in Activity.
        for file in &mut self.files {
            if matches!(
                file.state,
                FileState::Failed(_) | FileState::Waiting | FileState::Unreadable
            ) {
                file.state = if tab == Tab::Streams && file.info.is_none() {
                    FileState::Unreadable
                } else {
                    FileState::Waiting
                };
            }
        }
        std::mem::swap(&mut self.show, &mut self.other_show);
        match tab {
            Tab::Streams => self.scan_streams(cx),
            Tab::FileNames => self.check_names(cx),
        }
    }

    pub(super) fn in_scope(&self, file: &Video) -> bool {
        self.names.recursive || file.path.parent() == Some(&self.root)
    }

    pub(super) fn includes_unread(&self, place: &Unread) -> bool {
        self.names.recursive
            || place.path == self.root
            || (!place.folder && place.path.parent() == Some(&self.root))
    }

    /// Recheck the destinations on entry and when the scope changes. The
    /// task owns the result, so leaving this tab discards a pending check.
    pub(super) fn check_names(&mut self, cx: &mut Context<Self>) {
        self.scanning = true;
        self.order.clear();
        self.rows.clear();
        let mut paths = Vec::new();
        let mut indices = Vec::new();
        for (f, file) in self
            .files
            .iter()
            .enumerate()
            .filter(|(_, file)| self.in_scope(file))
        {
            paths.push(file.path.clone());
            indices.push(f);
        }
        self.scan = Some(cx.spawn(async move |this, cx| {
            let suggestions = cx
                .background_spawn(async move { cleanup::suggestions(&paths) })
                .await;
            this.update(cx, |this, cx| {
                for (f, suggestion) in indices.into_iter().zip(suggestions) {
                    this.files[f].suggestion = suggestion;
                }
                this.scanning = false;
                this.sort_names();
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub(super) fn sort_names(&mut self) {
        if self.scanning {
            return;
        }
        self.order = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, file)| {
                self.in_scope(file)
                    && (self.show == Show::All || file.suggestion.is_some() || file.renamed)
            })
            .map(|(f, _)| f)
            .collect();
        self.order.sort_by(|&a, &b| {
            let (a, b) = (&self.files[a], &self.files[b]);
            let current = || natural_cmp(&a.place, &b.place);
            let order = match self.names.sort {
                By::Current => current(),
                By::Suggested => {
                    fn key(file: &Video) -> &str {
                        file.suggestion
                            .as_ref()
                            .map(|s| s.name.as_str())
                            .unwrap_or(&file.place)
                    }
                    natural_cmp(key(a), key(b)).then_with(current)
                }
            };
            if self.names.descending {
                order.reverse()
            } else {
                order
            }
        });
        self.rebuild_rows();
    }

    pub(super) fn name_status(&self, folder: &str) -> String {
        let n = self.files.iter().filter(|file| self.in_scope(file)).count();
        let scope = if self.names.recursive {
            ", including subfolders"
        } else {
            ""
        };
        let mut line = format!("{} in “{folder}”{scope}", videos(n));
        let unread = self
            .unread
            .iter()
            .filter(|place| self.includes_unread(place))
            .count();
        if unread > 0 {
            line.push_str(&format!(
                " · {} couldn’t be read",
                format::count(unread, "item")
            ));
        }
        line
    }

    pub(super) fn empty_names(&self) -> &'static str {
        if !self.names.recursive && !self.files.iter().any(|file| self.in_scope(file)) {
            "No videos in this folder. Turn on Include subfolders to look inside them."
        } else {
            "No suggested changes. Show All lists every video."
        }
    }

    pub(super) fn name_options(&self, cx: &mut Context<Self>) -> Div {
        let weak = cx.entity().downgrade();
        let subfolders = ui::Checkbox::new("include-subfolders", self.names.recursive)
            .accessible_label("Include subfolders")
            .label(div().child("Include subfolders"))
            .disabled(self.applying())
            .on_toggle(move |on, _, cx| {
                weak.update(cx, |this, cx| {
                    this.names.recursive = on;
                    this.tick_anchor = None;
                    this.scroll = UniformListScrollHandle::new();
                    this.check_names(cx);
                })
                .ok();
            });
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(size::GAP)
            .px(size::SHEET_PADDING)
            .pb(size::PANE_PADDING)
            .child(subfolders)
            .child(div().flex_1())
            .child(
                div()
                    .text_size(text::SMALL)
                    .text_color(Theme::of(cx).secondary_label)
                    .child("Show"),
            )
            .child(div().w(size::MODE_SWITCH_SMALL).child(self.show_switch(cx)))
    }

    pub(super) fn name_columns(&self, header: Div, cx: &mut Context<Self>) -> Div {
        header.children(
            [
                (By::Current, "Current name"),
                (By::Suggested, "Suggested name"),
            ]
            .map(|(by, title)| {
                let sorted = (self.names.sort == by).then_some(!self.names.descending);
                ui::column_title(title, title, false, sorted, true, cx)
                    .flex_1()
                    .min_w_0()
                    .when(by == By::Suggested, |col| col.ml(size::COLUMN_GAP))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.names.descending = this.names.sort == by && !this.names.descending;
                        this.names.sort = by;
                        this.sort_names();
                        cx.notify();
                    }))
            }),
        )
    }

    pub(super) fn render_name(&self, f: usize, row: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let file = &self.files[f];
        let proposal = file.suggestion.as_ref();
        let conflict = proposal.and_then(|s| s.conflict).map(|why| match why {
            cleanup::Conflict::Taken => "Name already in use",
            cleanup::Conflict::Duplicate => "Same suggested name",
        });
        let selected = conflict.is_none()
            && file.rename_chosen
            && (self.available(f)
                || matches!(file.state, FileState::Queued | FileState::Rewriting(_)));
        let check = proposal.map(|s| {
            let weak = cx.entity().downgrade();
            ui::Checkbox::new(("rename-file", f), selected)
                .accessible_label(spoken_edit("Rename", &file.place, &s.name, conflict))
                .disabled(self.applying() || !self.choosable(f))
                .on_toggle(move |on, window, cx| {
                    weak.update(cx, |this, cx| {
                        this.choose(f, on, window.modifiers().shift, cx)
                    })
                    .ok();
                })
        });
        let state = match &file.state {
            FileState::Queued => Some(("Waiting", t.secondary_label)),
            FileState::Rewriting(_) => Some(("Renaming…", t.secondary_label)),
            FileState::Elsewhere | FileState::Reading => Some(("In use", t.secondary_label)),
            FileState::Failed(_) => Some(("Not changed", t.red)),
            _ if conflict.is_some() => conflict.map(|reason| (reason, t.orange)),
            _ if file.renamed => Some(("Renamed", t.green)),
            _ if proposal.is_none() => Some(("No change", t.secondary_label)),
            _ => None,
        };
        let old = StyledText::new(file.place.clone()).with_highlights(
            proposal
                .filter(|_| selected)
                .and_then(|s| removed(&file.place, &s.name))
                .map(|range| {
                    (
                        range,
                        HighlightStyle {
                            strikethrough: Some(StrikethroughStyle {
                                thickness: size::HAIRLINE,
                                color: None,
                            }),
                            ..Default::default()
                        },
                    )
                }),
        );
        div()
            .flex()
            .items_center()
            .w_full()
            .h(size::ROW)
            .px(size::SHEET_PADDING)
            .font_features(theme::tabular())
            .bg(if row.is_multiple_of(2) {
                t.surface_content
            } else {
                t.alternate_row
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CHECKBOX)
                    .mr(size::GAP)
                    .children(check),
            )
            .child(
                div()
                    .id(("current-name", f))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(t.secondary_label)
                    .child(old)
                    .tip(file.place.clone(), None),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(size::GAP)
                    .ml(size::COLUMN_GAP)
                    .when_some(proposal, |cell, s| {
                        cell.child(
                            div()
                                .id(("suggested-name", f))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .when(!selected, |d| d.text_color(t.secondary_label))
                                .child(s.name.clone())
                                .tip(s.name.clone(), None),
                        )
                    })
                    .when_some(state, |cell, (message, color)| {
                        cell.child(
                            div()
                                .id(("name-state", f))
                                .flex_none()
                                .text_size(text::SMALL)
                                .text_color(color)
                                .child(message)
                                .when_some(
                                    match &file.state {
                                        FileState::Failed(reason) => Some(reason.clone()),
                                        _ => None,
                                    },
                                    |d, reason| d.tip(reason, None),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    pub(super) fn name_footer(
        &self,
        sheet: ui::Sheet,
        count: usize,
        cx: &mut Context<Self>,
    ) -> ui::Sheet {
        let conflicts = self
            .order
            .iter()
            .filter(|&&f| {
                self.files[f]
                    .suggestion
                    .as_ref()
                    .is_some_and(|s| s.conflict.is_some())
            })
            .count();
        let done = self
            .order
            .iter()
            .filter(|&&f| self.files[f].renamed)
            .count();
        let mut note = if self.scanning {
            "Checking file names…".to_owned()
        } else if count == 0 && done > 0 {
            format!("Renamed {}.", format::count(done, "file"))
        } else {
            format!("{} selected.", format::count(count, "file"))
        };
        if !self.scanning {
            if conflicts > 0 {
                note.push_str(&format!(
                    " {} skipped due to name conflicts.",
                    format::count(conflicts, "file")
                ));
            } else if count > 0 {
                note.push_str(" Audio, video and subtitles stay as they are.");
            }
        }
        let close = |label: &'static str, cx: &mut Context<Self>| {
            ui::Button::new("close-cleanup", label)
                .on_click(cx.listener(|this, _, _, cx| this.close(cx)))
        };
        let sheet = sheet.note(note);
        if done > 0 && count == 0 && !self.scanning {
            return sheet.button(close("Done", cx).primary());
        }
        // Cancel stops the check; with nothing renamed yet there is nothing
        // else to leave, and Files and Escape do that.
        let close = match (self.scanning, done) {
            (true, _) => Some(close("Cancel", cx)),
            (false, 0) => None,
            (false, _) => Some(close("Done", cx)),
        };
        let label = if self.scanning || count == 0 {
            "Rename".to_owned()
        } else {
            format!("Rename {}", format::count(count, "File"))
        };
        sheet
            .when_some(close, |sheet, close| sheet.button(close))
            .button(
                ui::Button::new("apply-cleanup", label)
                    .primary()
                    .disabled(self.scanning || count == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
            )
    }
}

/// Strike just the deleted text when the change is a single deletion.
/// A reformatted name is shown as a full replacement.
fn removed(place: &str, new: &str) -> Option<Range<usize>> {
    let old = Path::new(place).file_name()?.to_str()?;
    let offset = place.len() - old.len();
    let start = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    match old[start..].strip_suffix(&new[start..]) {
        Some(cut) if !cut.is_empty() => Some(offset + start..offset + start + cut.len()),
        _ => Some(offset..place.len()),
    }
}
