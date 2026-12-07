//! Connected Android devices and the items waiting to be pasted. Views
//! observe this entity and repaint. Copies and moves themselves are jobs
//! (`jobs`).

use crate::browser::folder_name;
use crate::theme::{self, Theme, size, text};
use gpui_kit::prelude::*;
use gpui_kit::{App, Context, Entity, EventEmitter, Global, Task, Window, div};
use seer_core::mtp::{self, Device};
use seer_core::transfer::Mode;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub enum DevicesEvent {
    /// A device was plugged in or unplugged.
    Changed,
}

/// Rows being dragged from the file list, on their way to a folder.
#[derive(Clone)]
pub struct Dragged(pub Rc<Vec<PathBuf>>);

impl Dragged {
    /// What dropping these on `dest` does, as in Finder: a move within one
    /// disk or one device, a copy when they cross to another.
    pub fn mode(&self, dest: &Path) -> Mode {
        use std::os::unix::fs::MetadataExt as _;
        let Some(first) = self.0.first() else {
            return Mode::Copy;
        };
        let same_place = match (mtp::is_device_path(first), mtp::is_device_path(dest)) {
            (true, true) => first.components().nth(2) == dest.components().nth(2),
            (false, false) => {
                let disk = |path: &Path| std::fs::metadata(path).map(|m| m.dev()).ok();
                disk(first).is_some_and(|first| disk(dest) == Some(first))
            }
            _ => false,
        };
        if same_place { Mode::Move } else { Mode::Copy }
    }
}

/// The label that follows the pointer during a drag.
impl Render for Dragged {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::of(cx);
        let label = match self.0.as_slice() {
            [only] => folder_name(only),
            many => format!("{} items", many.len()),
        };
        div()
            .flex()
            .items_center()
            .h(size::CONTROL)
            .px(size::ROW_INSET)
            .rounded(size::RADIUS_CONTROL)
            .bg(t.selection)
            .text_color(t.on_selection)
            .font_family(theme::font(cx))
            .text_size(text::SMALL)
            .child(label)
    }
}

pub struct Devices {
    devices: Vec<Device>,
    /// What Copy last picked up.
    clipboard: Vec<PathBuf>,
    _watch: Task<()>,
}

struct GlobalDevices(Entity<Devices>);
impl Global for GlobalDevices {}

impl EventEmitter<DevicesEvent> for Devices {}

impl Devices {
    pub fn init(cx: &mut App) {
        let devices = cx.new(|cx| {
            let (tx, rx) = smol::channel::unbounded();
            // USB arrival and removal are reported on a thread of their own
            // for as long as the app runs.
            std::thread::spawn(move || {
                let watched = mtp::watch(|devices| {
                    tx.send_blocking(devices).ok();
                });
                if let Err(e) = watched {
                    log::warn!("devices are not being watched: {e:#}");
                }
            });
            let watch = cx.spawn(async move |this, cx| {
                while let Ok(devices) = rx.recv().await {
                    let alive = this.update(cx, |this: &mut Devices, cx| {
                        this.devices = devices;
                        cx.emit(DevicesEvent::Changed);
                        cx.notify();
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            });
            Devices {
                devices: Vec::new(),
                clipboard: Vec::new(),
                _watch: watch,
            }
        });
        cx.set_global(GlobalDevices(devices));
    }

    pub fn global(cx: &App) -> Entity<Devices> {
        cx.global::<GlobalDevices>().0.clone()
    }

    pub fn connected(&self) -> &[Device] {
        &self.devices
    }

    pub fn copy(&mut self, paths: Vec<PathBuf>) {
        self.clipboard = paths;
    }

    pub fn clipboard(&self) -> &[PathBuf] {
        &self.clipboard
    }

    /// Forgets what Copy picked up: after a move, those items are no
    /// longer where they were.
    pub fn clear_clipboard(&mut self) {
        self.clipboard.clear();
    }
}
