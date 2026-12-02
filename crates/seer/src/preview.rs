//! Quick Look: the selected file at the size of the window, in a filling
//! sheet (`ui::Sheet::fill`) over it. Space opens and closes it, as does
//! Escape; Up and Down move through the list underneath and the preview
//! follows, as in Finder.
//!
//! What is drawn follows `seer_core::preview::look`:
//! - pictures through ImageIO (`pictures::image`), so HEIC and RAW show,
//!   turned upright; GIFs animate;
//! - PDFs page by page as they scroll into view (`pictures::pdf_page`);
//!   Page Up and Page Down scroll them, and text;
//! - video and audio the system plays, with Seer's own transport
//!   (`player`): Return plays and pauses, Left and Right skip; other video
//!   as stills spread across it (`seer_core::frames`), and audio with its
//!   cover art;
//! - text and code with line numbers and syntax colours
//!   (`seer_core::highlight`); Markdown rendered or as its text;
//! - folders and other documents as their icon and what is known of them.
//!
//! Decoding runs off the main thread, and a file that is no longer shown
//! is let go: its pictures are given back to the GPU and its playback
//! stops.

use crate::player::{Player, Status};
use crate::theme::{self, Theme, motion, size, text};
use crate::{native, pictures, platform, ui};
use gpui_kit::assets::IconName;
use gpui_kit::component::text::TextView;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, Context, EventEmitter, FocusHandle, Focusable, Global, HighlightStyle,
    ImageSource, KeyDownEvent, ListAlignment, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, ObjectFit, Pixels, RenderImage, Resource, SharedString, StyledText, Task,
    Window, canvas, div, img, list, px, surface,
};
use seer_core::format;
use seer_core::frames::{self, Still};
use seer_core::fs::Entry;
use seer_core::highlight::{self, Line};
use seer_core::mtp;
use seer_core::preview::{self as look, Look};
use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub enum PreviewEvent {
    /// Space or Escape closed it.
    Close,
    /// Return or the Open button: the file is opened as a double-click
    /// would, which for a folder means going into it.
    Open,
}

pub struct Preview {
    entry: Entry,
    look: Option<Look>,
    focus: FocusHandle,
    body: Body,
    /// "Preview" in "Open with Preview".
    opener: Option<String>,
    /// Pictures on the GPU for this file, given back when it changes.
    textures: Vec<Arc<RenderImage>>,
    /// Counts the files shown, so work for an earlier one is dropped.
    shown: usize,
    /// Tells stills being decoded for an earlier file to stop.
    stop: Arc<AtomicBool>,
    _load: Option<Task<()>>,
}

enum Body {
    Loading,
    Picture(Arc<RenderImage>),
    /// Drawn by GPUI from the file, which animates it.
    Animated(PathBuf),
    Pdf(Pdf),
    Play(Play),
    /// Frames from a video the system can't play, as they are decoded.
    Stills(Vec<(f64, Arc<RenderImage>)>),
    Text(TextBody),
    /// An icon and what is known: for folders, documents and what can't be
    /// read.
    Facts {
        icon: Option<Arc<RenderImage>>,
        lines: Vec<String>,
    },
}

struct Pdf {
    path: PathBuf,
    /// Each page's shown size in points.
    pages: Vec<(f32, f32)>,
    list: ListState,
    /// Pages drawn so far, with the pixel width each was drawn at.
    drawn: HashMap<usize, (usize, Arc<RenderImage>)>,
    /// Pages being drawn, at that width.
    drawing: HashMap<usize, usize>,
}

struct Play {
    player: Player,
    video: bool,
    /// Cover art, for audio.
    cover: Option<Arc<RenderImage>>,
    /// Started once ready, so it plays as soon as it can.
    started: bool,
    /// Where the scrubber was drawn, for turning a click into a time.
    track: Rc<Cell<Bounds<Pixels>>>,
    scrubbing: bool,
    /// What the last render showed: position, status, playing.
    drawn: (f64, Status, bool),
    /// A check for something new to draw is waiting on the next frame.
    watching: bool,
}

struct TextBody {
    text: SharedString,
    /// What is drawn as rows: lines, with a long one broken into pieces.
    rows: Vec<Row>,
    lines: usize,
    colours: Option<Arc<Vec<Line>>>,
    truncated: bool,
    list: ListState,
}

struct Row {
    /// Bytes of `text`.
    range: Range<usize>,
    /// Which line, from zero; the first piece of a line shows its number.
    line: usize,
    /// Bytes of the line before this piece: zero for its first.
    offset: usize,
}

/// Rendered Markdown or its text: chosen in the header, kept for the next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkdownMode {
    Rendered,
    Source,
}

struct ChosenMarkdownMode(MarkdownMode);
impl Global for ChosenMarkdownMode {}

/// Bytes of a text file read for the preview.
const TEXT_LIMIT: usize = 4 << 20;
/// Bytes of a line drawn as one row; longer ones continue on the next.
const ROW_BYTES: usize = 2000;
/// How many stills stand for a video the system can't play.
const STILLS: usize = 9;
/// PDF pages kept drawn; those farthest from view go first.
const PAGES_KEPT: usize = 8;
/// The most a PDF page is enlarged to fill the width.
const PAGE_ZOOM: f32 = 1.25;
/// How far past the visible rows and pages lists lay out, so a scroll
/// finds them ready.
const OVERDRAW: Pixels = px(1000.);
/// What Left and Right skip in a video, in seconds.
const SKIP: f64 = 5.;

impl EventEmitter<PreviewEvent> for Preview {}

impl Focusable for Preview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Preview {
    pub fn new(entry: Entry, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut preview = Preview {
            entry: entry.clone(),
            look: None,
            focus: cx.focus_handle(),
            body: Body::Loading,
            opener: None,
            textures: Vec::new(),
            shown: 0,
            stop: Arc::new(AtomicBool::new(false)),
            _load: None,
        };
        preview.show(entry, window, cx);
        preview
    }

    /// Shows `entry` instead of what is shown now.
    pub fn show(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown > 0 && entry.path == self.entry.path {
            return;
        }
        self.let_go(window, cx);
        self.shown += 1;
        self.stop = Arc::new(AtomicBool::new(false));
        self.entry = entry;
        self.look = None;
        self.body = Body::Loading;
        let path = self.entry.path.clone();
        // A folder opens in Seer itself, so no app is named for it.
        self.opener = (!self.entry.is_dir() && !mtp::is_device_path(&path))
            .then(|| platform::default_app(&path))
            .flatten();
        if mtp::is_device_path(&path) {
            // Nothing on a device can be read without copying it first.
            self.body = self.facts(vec!["Copy it to this computer to preview it.".into()]);
            cx.notify();
            return;
        }

        let is_dir = self.entry.is_dir();
        let name = self.entry.name.clone();
        let shown = self.shown;
        let max = picture_pixels(window);
        let stop = self.stop.clone();
        self._load = Some(cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move { load(&path, is_dir, &name, max) })
                .await;
            this.update(cx, |this, cx| {
                if this.shown == shown {
                    this.loaded(loaded, stop, cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Gives back what the file on show holds: its pictures and playback.
    /// Called before the preview goes away, however it is closed, as GPUI
    /// keeps a dropped picture's texture until it is told.
    pub fn let_go(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop.store(true, Ordering::Relaxed);
        let mut textures = std::mem::take(&mut self.textures);
        match std::mem::replace(&mut self.body, Body::Loading) {
            Body::Picture(image) => textures.push(image),
            Body::Pdf(pdf) => textures.extend(pdf.drawn.into_values().map(|(_, image)| image)),
            Body::Stills(stills) => textures.extend(stills.into_iter().map(|(_, image)| image)),
            Body::Play(play) => textures.extend(play.cover),
            Body::Facts { icon, .. } => textures.extend(icon),
            _ => {}
        }
        for texture in textures {
            cx.drop_image(texture, Some(window));
        }
    }

    /// Takes what [`load`] read, on the main thread: players are made here.
    fn loaded(&mut self, loaded: Loaded, stop: Arc<AtomicBool>, cx: &mut Context<Self>) {
        let path = self.entry.path.clone();
        self.look = Some(loaded.look());
        self.body = match loaded {
            Loaded::Look(look @ (Look::Video | Look::Audio)) => {
                let video = look == Look::Video;
                match plays(&path).then(|| Player::open(&path, video)).flatten() {
                    Some(player) => {
                        if !video {
                            self.cover(stop, cx);
                        }
                        Body::Play(Play {
                            player,
                            video,
                            cover: None,
                            started: false,
                            track: Rc::default(),
                            scrubbing: false,
                            drawn: (0., Status::Loading, false),
                            watching: false,
                        })
                    }
                    None if video => {
                        self.stills(stop, cx);
                        Body::Stills(Vec::new())
                    }
                    None => self.facts(vec!["This audio can’t be played here.".into()]),
                }
            }
            Loaded::Look(_) => self.facts(Vec::new()),
            Loaded::Picture(image) => Body::Picture(image),
            Loaded::Animated => Body::Animated(path),
            Loaded::Pdf(pages) => {
                let count = pages.len();
                Body::Pdf(Pdf {
                    path,
                    pages,
                    list: ListState::new(count, ListAlignment::Top, OVERDRAW),
                    drawn: HashMap::new(),
                    drawing: HashMap::new(),
                })
            }
            Loaded::Text {
                text,
                rows,
                lines,
                truncated,
                ..
            } => {
                self.colour(text.clone(), cx);
                let count = rows.len();
                Body::Text(TextBody {
                    text,
                    rows,
                    lines,
                    colours: None,
                    truncated,
                    list: ListState::new(count, ListAlignment::Top, OVERDRAW),
                })
            }
            Loaded::Folder(items) => self.facts(vec![match items {
                Some(n) => format::count(n, "item"),
                None => "It can’t be opened.".into(),
            }]),
            Loaded::Unreadable(_, why) => self.facts(vec![why.into()]),
        };
        cx.notify();
    }

    /// The icon body, with `lines` under the file's facts.
    fn facts(&self, lines: Vec<String>) -> Body {
        Body::Facts {
            icon: native::file_icon(&self.entry.path, self.entry.is_dir(), ICON_PIXELS),
            lines,
        }
    }

    /// Colours the text in the background, then redraws it.
    fn colour(&mut self, text: SharedString, cx: &mut Context<Self>) {
        let (name, shown) = (self.entry.name.clone(), self.shown);
        cx.spawn(async move |this, cx| {
            let colours = cx
                .background_spawn(async move { highlight::highlight(&text, &name) })
                .await;
            this.update(cx, |this, cx| {
                if let (true, Body::Text(body), Some(colours)) =
                    (this.shown == shown, &mut this.body, colours)
                {
                    body.colours = Some(Arc::new(colours));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Decodes stills across the video, showing each as it comes.
    fn stills(&mut self, stop: Arc<AtomicBool>, cx: &mut Context<Self>) {
        let (path, shown) = (self.entry.path.clone(), self.shown);
        let (tx, rx) = smol::channel::unbounded::<Still>();
        cx.background_spawn(async move {
            let result = frames::stills(&path, STILLS, STILL_PIXELS, |still| {
                !stop.load(Ordering::Relaxed) && tx.send_blocking(still).is_ok()
            });
            if let Err(e) = result {
                log::info!("no stills from {}: {e:#}", path.display());
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Ok(still) = rx.recv().await {
                let at = still.at;
                let Some(image) = still_image(still) else {
                    continue;
                };
                let alive = this.update(cx, |this, cx| {
                    if let (true, Body::Stills(stills)) = (this.shown == shown, &mut this.body) {
                        stills.push((at, image));
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
            // None at all: say so rather than show an empty grid.
            this.update(cx, |this, cx| {
                if let (true, Body::Stills(stills)) = (this.shown == shown, &this.body)
                    && stills.is_empty()
                {
                    this.body =
                        this.facts(vec!["No picture could be read from this video.".into()]);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Finds the cover art of the audio on show.
    fn cover(&mut self, stop: Arc<AtomicBool>, cx: &mut Context<Self>) {
        let (path, shown) = (self.entry.path.clone(), self.shown);
        cx.spawn(async move |this, cx| {
            let cover = cx
                .background_spawn(async move {
                    let side = ARTWORK_PIXELS;
                    frames::cover(&path, side)
                        .ok()
                        .flatten()
                        .and_then(still_image)
                })
                .await;
            this.update(cx, |this, cx| match (&mut this.body, cover) {
                (Body::Play(play), Some(cover))
                    if this.shown == shown && !stop.load(Ordering::Relaxed) =>
                {
                    play.cover = Some(cover);
                    cx.notify();
                }
                (_, Some(cover)) => this.textures.push(cover),
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.let_go(window, cx);
        cx.emit(PreviewEvent::Close);
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.let_go(window, cx);
        cx.emit(PreviewEvent::Open);
    }

    /// Return, Left and Right for a video or audio file; Page Up and Page
    /// Down for pages and text. Up and Down stay with the list.
    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        if keys.modifiers.modified() {
            return;
        }
        let key = keys.key.as_str();
        match &self.body {
            Body::Play(play) => {
                let player = &play.player;
                match key {
                    "enter" => player.toggle(),
                    "left" => player.seek(player.position() - SKIP),
                    "right" => player.seek(player.position() + SKIP),
                    _ => return,
                }
            }
            Body::Pdf(Pdf { list, .. }) | Body::Text(TextBody { list, .. }) => {
                // A page less a line, so the reader keeps their place.
                let page = list.viewport_bounds().size.height - text::CODE_LINE;
                match key {
                    "pagedown" => list.scroll_by(page),
                    "pageup" => list.scroll_by(-page),
                    _ => return,
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// "PDF · 12 pages · 1.2 MB · Modified 2 Dec 2026".
    fn status(&self, cx: &App) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.push(
            match self.look {
                Some(Look::Folder) => "Folder",
                Some(Look::Image) => "Image",
                Some(Look::Pdf) => "PDF",
                Some(Look::Video) => "Video",
                Some(Look::Audio) => "Audio",
                Some(Look::Markdown) => "Markdown",
                Some(Look::Text) => "Text",
                Some(Look::Document) | None => self.entry.kind.label(),
            }
            .into(),
        );
        match &self.body {
            Body::Pdf(pdf) => parts.push(format::count(pdf.pages.len(), "page")),
            Body::Text(body) => parts.push(format::count(body.lines, "line")),
            _ => {}
        }
        // Media says how long it runs and what it holds, from its probe,
        // whether or not it can be played here.
        if let Some(info) = crate::library::Library::global(cx)
            .read(cx)
            .info(&self.entry.path)
        {
            if info.duration > 0. {
                parts.push(format::duration(info.duration));
            }
            let video = info
                .primary_video()
                .filter(|_| self.look == Some(Look::Video));
            match (video, info.primary_audio()) {
                (Some(v), _) => parts.push(format::video_name(&v.codec, v.width, v.height)),
                (None, Some(a)) => parts.push(format::audio_name(&a.codec, a.channels)),
                _ => {}
            }
        }
        if !self.entry.is_dir() {
            parts.push(format::size(self.entry.size));
        }
        if let Some(modified) = self.entry.modified {
            parts.push(format!("Modified {}", format::date(modified)));
        }
        parts.join(" · ")
    }

    /// What the footer says about what is shown, when it isn't everything.
    fn note(&self) -> Option<String> {
        match &self.body {
            Body::Text(body) if body.truncated => Some(format!(
                "Showing the first {}.",
                format::size(TEXT_LIMIT as u64)
            )),
            Body::Stills(stills) if !stills.is_empty() => Some(format!(
                "{} can’t play this video, so {} from it {} shown.",
                platform::os_name(),
                format::count(stills.len(), "moment"),
                if stills.len() == 1 { "is" } else { "are" },
            )),
            _ => None,
        }
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let markdown = cx
            .try_global::<ChosenMarkdownMode>()
            .map_or(MarkdownMode::Rendered, |m| m.0);
        let rendered = self.look == Some(Look::Markdown) && markdown == MarkdownMode::Rendered;
        match &mut self.body {
            Body::Loading => div().flex_1().into_any_element(),
            Body::Picture(image) => centred(
                img(image.clone())
                    .size_full()
                    .object_fit(ObjectFit::ScaleDown),
            ),
            Body::Animated(path) => centred(
                img(ImageSource::Resource(Resource::Path(path.as_path().into())))
                    .size_full()
                    .object_fit(ObjectFit::ScaleDown),
            ),
            Body::Text(body) if rendered => {
                render_markdown(&body.text, &self.entry.path, self.shown)
            }
            Body::Text(_) => self.render_text(window, cx),
            Body::Pdf(_) => self.render_pdf(window, cx),
            Body::Play(_) => self.render_play(window, cx),
            Body::Stills(stills) => render_stills(stills, window, cx),
            Body::Facts { icon, lines } => {
                let icon = icon.clone();
                let lines = lines.clone();
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(size::GAP)
                    .p(size::SHEET_PADDING)
                    .text_color(t.secondary_label)
                    .when_some(icon, |this, icon| {
                        this.child(img(icon).size(size::PREVIEW_ICON))
                    })
                    .children(
                        lines
                            .into_iter()
                            .map(|line| div().text_center().child(line)),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_text(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Body::Text(body) = &self.body else {
            unreachable!()
        };
        let t = Theme::of(cx).clone();
        let mono = SharedString::new_static(platform::mono_font(platform::os()));
        let digits = body.lines.max(1).ilog10() as usize + 1;
        let gutter = digit_width(&mono, window) * digits as f32;
        let list_state = body.list.clone();
        let rows = cx.processor(move |this, index: usize, _, cx| {
            let Body::Text(body) = &this.body else {
                return div().into_any_element();
            };
            let t = Theme::of(cx);
            let row = &body.rows[index];
            let content = SharedString::from(body.text[row.range.clone()].to_owned());
            let runs = body
                .colours
                .as_ref()
                .and_then(|c| c.get(row.line))
                .map(|runs| {
                    let piece = row.offset..row.offset + row.range.len();
                    runs.iter()
                        .filter(|(r, _)| r.start < piece.end && r.end > piece.start)
                        .map(|(r, token)| {
                            let start = r.start.max(piece.start) - piece.start;
                            let end = r.end.min(piece.end) - piece.start;
                            let style = HighlightStyle {
                                color: Some(t.code(*token)),
                                ..Default::default()
                            };
                            (start..end, style)
                        })
                        .collect::<Vec<_>>()
                });
            let number = (row.offset == 0).then(|| (row.line + 1).to_string());
            let text = match runs {
                Some(runs) => StyledText::new(content).with_highlights(runs),
                None => StyledText::new(content),
            };
            div()
                .flex()
                .w_full()
                .px(size::SHEET_PADDING)
                .child(
                    div()
                        .flex_none()
                        .w(gutter)
                        .mr(size::GAP)
                        .text_right()
                        .text_color(t.tertiary_label)
                        .children(number),
                )
                .child(div().flex_1().min_w_0().child(text))
                .into_any_element()
        });
        div()
            .flex_1()
            .min_h_0()
            .py(size::GAP)
            .bg(t.surface_content)
            .font_family(mono)
            .text_size(text::CODE)
            .line_height(text::CODE_LINE)
            .text_color(t.label)
            .child(list(list_state, rows).size_full())
            .into_any_element()
    }

    fn render_pdf(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let content = sheet_content(window);
        let scale = window.scale_factor();
        // Keep only the pages near the one in view.
        if let Body::Pdf(pdf) = &mut self.body
            && pdf.drawn.len() > PAGES_KEPT
        {
            let top = pdf.list.logical_scroll_top().item_ix;
            let mut far: Vec<usize> = pdf.drawn.keys().copied().collect();
            far.sort_by_key(|page| std::cmp::Reverse(page.abs_diff(top)));
            for page in far.into_iter().take(pdf.drawn.len() - PAGES_KEPT) {
                if let Some((_, image)) = pdf.drawn.remove(&page) {
                    cx.drop_image(image, Some(window));
                }
            }
        }
        let Body::Pdf(pdf) = &self.body else {
            unreachable!()
        };
        let t = Theme::of(cx).clone();
        let list_state = pdf.list.clone();
        let pages = cx.processor(move |this, index: usize, _, cx| {
            let shown = this.shown;
            let Body::Pdf(pdf) = &mut this.body else {
                return div().into_any_element();
            };
            let (w, h) = pdf.pages[index];
            let width = content.min(px(w * PAGE_ZOOM));
            let height = width * (h / w);
            let pixels = (f32::from(width) * scale).round() as usize;
            let drawn = pdf
                .drawn
                .get(&index)
                .map(|(at, image)| (*at, image.clone()));
            let wanted = drawn.as_ref().is_none_or(|(at, _)| *at != pixels);
            if wanted && pdf.drawing.get(&index) != Some(&pixels) {
                pdf.drawing.insert(index, pixels);
                let path = pdf.path.clone();
                cx.spawn(async move |this, cx| {
                    let image = cx
                        .background_spawn(async move { pictures::pdf_page(&path, index, pixels) })
                        .await;
                    this.update(cx, |this, cx| {
                        let Body::Pdf(pdf) = &mut this.body else {
                            return;
                        };
                        if this.shown != shown || pdf.drawing.get(&index) != Some(&pixels) {
                            this.textures.extend(image);
                            return;
                        }
                        pdf.drawing.remove(&index);
                        if let Some(image) = image
                            && let Some((_, old)) = pdf.drawn.insert(index, (pixels, image))
                        {
                            this.textures.push(old);
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            let t = Theme::of(cx);
            div()
                .flex()
                .w_full()
                .justify_center()
                .pb(size::PREVIEW_PAGE_GAP)
                .child(
                    div()
                        .w(width)
                        .h(height)
                        .flex_none()
                        .bg(gpui_kit::white())
                        .border(size::HAIRLINE)
                        .border_color(t.separator)
                        .when_some(drawn, |this, (_, image)| {
                            this.child(img(image).size_full().object_fit(ObjectFit::Fill))
                        }),
                )
                .into_any_element()
        });
        div()
            .flex_1()
            .min_h_0()
            .pt(size::PREVIEW_PAGE_GAP)
            .bg(t.surface_raised)
            .child(list(list_state, pages).size_full())
            .into_any_element()
    }

    fn watch(window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            this.update(cx, |this, cx| this.frame_due(window, cx)).ok();
        });
    }

    /// Runs each display frame while something plays, and renders only
    /// when there is something new to draw: a new video frame, or for audio
    /// a visible step of the playhead. So a 24 fps film costs 24 renders a
    /// second, not the display's 120.
    fn frame_due(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Body::Play(play) = &mut self.body else {
            return;
        };
        play.watching = false;
        let player = &play.player;
        let (at, status, playing) = play.drawn;
        let changed = player.status() != status
            || player.playing() != playing
            || play.scrubbing
            || match play.video {
                true => player.has_new_frame(),
                false => (player.position() - at).abs() >= motion::PLAYHEAD_STEP.as_secs_f64(),
            };
        if changed {
            cx.notify();
        } else {
            play.watching = true;
            Self::watch(window, cx);
        }
    }

    /// Plays what is paused, and pauses what plays.
    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if let Body::Play(play) = &self.body {
            play.player.toggle();
            cx.notify();
        }
    }

    fn render_play(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let Body::Play(play) = &mut self.body else {
            unreachable!()
        };
        match play.player.status() {
            Status::Failed if play.video => {
                // The system turned it down after all: show its stills.
                let stop = self.stop.clone();
                self.body = Body::Stills(Vec::new());
                self.stills(stop, cx);
                cx.notify();
                return div().flex_1().into_any_element();
            }
            Status::Failed => {
                // The cover is let go with the rest when the file changes.
                self.textures.extend(play.cover.take());
                self.body = self.facts(vec!["This audio can’t be played here.".into()]);
                cx.notify();
                return div().flex_1().into_any_element();
            }
            Status::Ready if !play.started => {
                play.started = true;
                play.player.play();
            }
            _ => {}
        }
        // While something moves, each display frame checks for something
        // new to draw; see `frame_due`.
        let player = &play.player;
        play.drawn = (player.position(), player.status(), player.playing());
        let moving = player.status() == Status::Loading
            || player.playing()
            || player.awaiting_frame()
            || play.scrubbing;
        if moving && !play.watching {
            play.watching = true;
            Self::watch(window, cx);
        }
        let picture = match play.video {
            true => match play.player.frame() {
                Some(frame) => surface(frame)
                    .object_fit(ObjectFit::Contain)
                    .size_full()
                    .into_any_element(),
                None => div().size_full().into_any_element(),
            },
            false => match &play.cover {
                Some(cover) => img(cover.clone())
                    .size(size::PREVIEW_ARTWORK)
                    .object_fit(ObjectFit::Contain)
                    .rounded(size::RADIUS_CONTROL)
                    .into_any_element(),
                None => div()
                    .size(size::PREVIEW_ARTWORK)
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(size::RADIUS_CONTROL)
                    .bg(t.fill)
                    .child(ui::kind_glyph_large(ui::Glyph::Audio, cx))
                    .into_any_element(),
            },
        };
        let playing = play.player.playing();
        let (position, duration) = (play.player.position(), play.player.duration());
        let fraction = duration.map_or(0., |d| (position / d).clamp(0., 1.)) as f32;
        let hue = match play.video {
            true => t.data_video,
            false => t.data_audio,
        };
        let track = play.track.clone();
        let seek_to = move |x: Pixels, this: &mut Preview| {
            let Body::Play(play) = &this.body else {
                return;
            };
            let bounds = track.get();
            if let Some(duration) = play.player.duration()
                && bounds.size.width > px(0.)
            {
                let f = ((x - bounds.origin.x) / bounds.size.width).clamp(0., 1.);
                play.player.seek(duration * f as f64);
            }
        };
        let seek_on_move = seek_to.clone();
        let track = play.track.clone();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(match play.video {
                true => gpui_kit::black(),
                false => t.surface_raised,
            })
            .child(
                div()
                    .id("picture")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)))
                    .child(picture),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(size::GAP)
                    .h(size::PREVIEW_TRANSPORT)
                    .px(size::SHEET_PADDING)
                    .bg(t.surface_overlay)
                    .border_t(size::HAIRLINE)
                    .border_color(t.separator)
                    .font_features(theme::tabular())
                    .text_size(text::SMALL)
                    .text_color(t.secondary_label)
                    .child(
                        ui::IconButton::new(
                            "play",
                            if playing {
                                IconName::Pause
                            } else {
                                IconName::Play
                            },
                            if playing { "Pause" } else { "Play" },
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx))),
                    )
                    .child(format::duration(position))
                    .child(
                        div()
                            .id("scrubber")
                            .flex_1()
                            .h(size::PREVIEW_TRANSPORT)
                            .flex()
                            .items_center()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    seek_to(event.position.x, this);
                                    if let Body::Play(play) = &mut this.body {
                                        play.scrubbing = true;
                                    }
                                    cx.notify();
                                }),
                            )
                            .on_mouse_move(cx.listener(
                                move |this, event: &MouseMoveEvent, _, cx| {
                                    let scrubbing =
                                        matches!(&this.body, Body::Play(p) if p.scrubbing);
                                    if scrubbing && event.pressed_button == Some(MouseButton::Left)
                                    {
                                        seek_on_move(event.position.x, this);
                                        cx.notify();
                                    }
                                },
                            ))
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    if let Body::Play(play) = &mut this.body {
                                        play.scrubbing = false;
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .h(size::PREVIEW_SCRUBBER)
                                    .rounded_full()
                                    .bg(t.fill_pressed)
                                    .child(
                                        div()
                                            .absolute()
                                            .left_0()
                                            .top_0()
                                            .h_full()
                                            .w(gpui_kit::relative(fraction))
                                            .rounded_full()
                                            .bg(hue),
                                    )
                                    .child(
                                        canvas(
                                            move |bounds, _, _| track.set(bounds),
                                            |_, _, _, _| {},
                                        )
                                        .absolute()
                                        .size_full(),
                                    ),
                            ),
                    )
                    .child(duration.map(format::duration).unwrap_or_default()),
            )
            .into_any_element()
    }
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let markdown = cx
            .try_global::<ChosenMarkdownMode>()
            .map_or(MarkdownMode::Rendered, |m| m.0);
        let accessory = (self.look == Some(Look::Markdown)).then(|| {
            div().w(size::PREVIEW_MODE_SWITCH).child(ui::segmented(
                "markdown-mode",
                &[
                    (MarkdownMode::Rendered, "Rendered"),
                    (MarkdownMode::Source, "Text"),
                ],
                markdown,
                |mode, window, cx| {
                    cx.set_global(ChosenMarkdownMode(mode));
                    window.refresh();
                },
                cx,
            ))
        });
        let body = self.render_body(window, cx);
        let status = self.status(cx);
        let note = self.note();
        let this = cx.entity().downgrade();
        let opener = self.opener.clone();
        let open_label = match &opener {
            Some(app) => format!("Open with {app}"),
            None => platform::label(platform::Command::OpenSelection).to_owned(),
        };
        div()
            .absolute()
            .inset_0()
            .key_context("Preview")
            .on_key_down(cx.listener(Self::key_down))
            .on_action(
                cx.listener(|this, _: &crate::actions::QuickLook, window, cx| {
                    this.close(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::actions::OpenSelection, window, cx| {
                    this.open(window, cx)
                }),
            )
            .child(
                ui::Sheet::new("preview", self.entry.name.clone())
                    .status(status)
                    .fill()
                    .when_some(accessory, |sheet, accessory| sheet.accessory(accessory))
                    .body(body)
                    .when_some(note, |sheet, note| sheet.note(note))
                    .focus(&self.focus)
                    .on_dismiss(move |window, cx| {
                        this.update(cx, |this, cx| this.close(window, cx)).ok();
                    })
                    .button(
                        ui::Button::new("preview-open", open_label)
                            .primary()
                            .disabled(!self.entry.is_dir() && mtp::is_device_path(&self.entry.path))
                            .tip(
                                platform::label(platform::Command::OpenSelection),
                                Some(platform::Command::OpenSelection),
                            )
                            .on_click(cx.listener(|this, _, window, cx| this.open(window, cx))),
                    ),
            )
    }
}

/// What [`load`] found, to be turned into a body on the main thread.
enum Loaded {
    /// Played on the main thread, or shown by its icon.
    Look(Look),
    Picture(Arc<RenderImage>),
    Animated,
    Pdf(Vec<(f32, f32)>),
    Text {
        look: Look,
        text: SharedString,
        rows: Vec<Row>,
        lines: usize,
        truncated: bool,
    },
    Folder(Option<usize>),
    Unreadable(Look, &'static str),
}

impl Loaded {
    /// How the file is shown.
    fn look(&self) -> Look {
        match self {
            Loaded::Look(look) | Loaded::Text { look, .. } | Loaded::Unreadable(look, _) => *look,
            Loaded::Picture(_) | Loaded::Animated => Look::Image,
            Loaded::Pdf(_) => Look::Pdf,
            Loaded::Folder(_) => Look::Folder,
        }
    }
}

/// Reads what the preview of `path` needs. Blocks; run it in the background.
fn load(path: &Path, is_dir: bool, name: &str, max_pixels: usize) -> Loaded {
    let found = look::look(path, is_dir);
    match found {
        Look::Folder => Loaded::Folder(std::fs::read_dir(path).ok().map(|dir| dir.count())),
        Look::Image if name.to_ascii_lowercase().ends_with(".gif") => Loaded::Animated,
        Look::Image => match pictures::image(path, max_pixels) {
            Some(image) => Loaded::Picture(image),
            None => Loaded::Unreadable(found, "This image can’t be read."),
        },
        Look::Pdf => match pictures::pdf_pages(path) {
            pages if pages.is_empty() => {
                Loaded::Unreadable(found, "This PDF can’t be opened. It may be locked.")
            }
            pages => Loaded::Pdf(pages),
        },
        Look::Text | Look::Markdown => match look::read_text(path, TEXT_LIMIT) {
            Ok(Some(text)) => {
                let (rows, lines) = rows(&text.body);
                Loaded::Text {
                    look: found,
                    text: text.body.into(),
                    rows,
                    lines,
                    truncated: text.truncated,
                }
            }
            Ok(None) => Loaded::Look(Look::Document),
            Err(_) => Loaded::Unreadable(found, "It can’t be read."),
        },
        Look::Video | Look::Audio | Look::Document => Loaded::Look(found),
    }
}

/// Splits text into rows: one per line, a long line in pieces of at most
/// `ROW_BYTES`, cut between characters. Also counts the lines.
fn rows(text: &str) -> (Vec<Row>, usize) {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut line = 0;
    for piece in text.split_inclusive('\n') {
        let content = piece.trim_end_matches(['\n', '\r']);
        let mut offset = 0;
        loop {
            let mut end = (offset + ROW_BYTES).min(content.len());
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            rows.push(Row {
                range: start + offset..start + end,
                line,
                offset,
            });
            offset = end;
            if offset >= content.len() {
                break;
            }
        }
        start += piece.len();
        line += 1;
    }
    (rows, line)
}

/// Whether the system plays this kind of file. Others go straight to
/// stills rather than waiting for AVFoundation to turn them down.
fn plays(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    [
        "mp4", "m4v", "mov", "3gp", "m4a", "mp3", "wav", "aiff", "aif", "aac", "flac", "alac",
        "ac3", "eac3", "caf",
    ]
    .contains(&ext.as_str())
}

/// Width of a sheet that fills the window, as `ui::Sheet` lays it out.
fn sheet_width(window: &Window) -> Pixels {
    size::SHEET_FILL_MAX.min(window.viewport_size().width - size::SHEET_GUTTER * 2.)
}

/// Width inside a filling sheet's border and margins.
fn sheet_content(window: &Window) -> Pixels {
    sheet_width(window) - size::SHEET_PADDING * 2. - size::HAIRLINE * 2.
}

/// The longest side, in pixels, a picture needs to be sharp in the sheet.
fn picture_pixels(window: &Window) -> usize {
    let side = sheet_width(window).max(window.viewport_size().height);
    (f32::from(side) * window.scale_factor()).ceil() as usize
}

/// Pixels of a stand-in icon, for 2× at the size it is drawn.
const ICON_PIXELS: usize = 256;
/// Width a video still is decoded at.
const STILL_PIXELS: u32 = 640;
/// Side cover art is decoded at.
const ARTWORK_PIXELS: u32 = 480;

fn still_image(still: Still) -> Option<Arc<RenderImage>> {
    pictures::render_image(still.width, still.height, still.bgra)
}

fn digit_width(mono: &SharedString, window: &Window) -> Pixels {
    let system = window.text_system();
    let id = system.resolve_font(&gpui_kit::font(mono.clone()));
    system
        .advance(id, text::CODE, '0')
        .map(|advance| advance.width)
        .unwrap_or(text::CODE * 0.6)
}

fn centred(element: impl IntoElement) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .p(size::SHEET_PADDING)
        .flex()
        .items_center()
        .justify_center()
        .child(element)
        .into_any_element()
}

fn render_markdown(text: &SharedString, path: &Path, shown: usize) -> AnyElement {
    // Pictures in a README are named from the folder it is in.
    let folder: Arc<Path> = path.parent().unwrap_or(Path::new("/")).into();
    div()
        .id(("markdown", shown))
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px(size::SHEET_PADDING)
        .py(size::PANE_PADDING)
        .child(
            TextView::markdown(("markdown-text", shown), text.clone())
                .selectable(true)
                .image_source(move |uri| {
                    let uri = uri.to_string();
                    match uri.contains("://") {
                        true => ImageSource::Resource(Resource::Uri(uri.into())),
                        false => ImageSource::Resource(Resource::Path(folder.join(uri).into())),
                    }
                }),
        )
        .into_any_element()
}

fn render_stills(stills: &[(f64, Arc<RenderImage>)], window: &Window, cx: &App) -> AnyElement {
    let t = Theme::of(cx);
    let content = sheet_content(window);
    let columns = if content < size::PREVIEW_STILLS_NARROW {
        2.
    } else {
        3.
    };
    let cell = ((content - size::GAP * (columns - 1.)) / columns).floor();
    let span = stills.last().map_or(0., |(at, _)| *at);
    div()
        .id("stills")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(size::SHEET_PADDING)
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(size::GAP)
                .children(stills.iter().map(|(at, image)| {
                    let shape = {
                        let s = image.size(0);
                        s.height.0 as f32 / s.width.0.max(1) as f32
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap(size::GAP_TINY)
                        .w(cell)
                        .child(
                            img(image.clone())
                                .w(cell)
                                .h(cell * shape)
                                .rounded(size::RADIUS_CONTROL),
                        )
                        .child(
                            div()
                                .text_size(text::SMALL)
                                .text_color(t.secondary_label)
                                .font_features(theme::tabular())
                                .child(format::timestamp(*at, span)),
                        )
                })),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_continue_on_rows_without_numbers() {
        let long = "é".repeat(ROW_BYTES); // two bytes each
        let text = format!("short\r\n{long}\nend");
        let (rows, lines) = rows(&text);
        assert_eq!(lines, 3);
        assert_eq!(rows.len(), 4);
        assert_eq!(&text[rows[0].range.clone()], "short");
        assert!(rows[1].offset == 0 && rows[2].offset > 0);
        assert_eq!(rows[2].line, 1);
        assert_eq!(rows[1].range.len() + rows[2].range.len(), long.len());
        assert_eq!(rows[2].offset, rows[1].range.len());
        assert_eq!(&text[rows[3].range.clone()], "end");
    }

    #[test]
    fn only_formats_the_system_plays_get_a_player() {
        assert!(plays(Path::new("a.MP4")));
        assert!(plays(Path::new("b.flac")));
        assert!(!plays(Path::new("c.mkv")));
        assert!(!plays(Path::new("d.avi")));
    }
}
