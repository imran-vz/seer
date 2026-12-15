//! What the app remembers between launches.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Light, dark, or whatever the system is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    /// Dark or light when forced, `None` to follow the system.
    pub fn dark(self) -> Option<bool> {
        match self {
            Appearance::System => None,
            Appearance::Light => Some(false),
            Appearance::Dark => Some(true),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub folder: Option<PathBuf>,
    pub sidebar_width: f32,
    pub inspector_width: f32,
    pub sidebar_visible: bool,
    pub inspector_visible: bool,
    pub show_hidden: bool,
    /// "name", "size", "modified", "duration", "video" or "audio".
    pub sort: String,
    pub ascending: bool,
    /// x, y, width, height of the window in points.
    pub window: Option<[f32; 4]>,
    /// The rules Clean Up was last run with.
    pub clean_up: seer_core::cleanup::Options,
    /// The rules Re-encode was last run with.
    pub reencode: seer_core::reencode::Options,
    /// Settings › Appearance.
    pub appearance: Appearance,
    /// Settings › Suggestions: the inspector says what a folder's tools
    /// would change.
    pub hints: bool,
    /// The welcome has been shown once.
    pub welcomed: bool,
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            folder: None,
            sidebar_width: f32::from(crate::theme::size::SIDEBAR.1),
            inspector_width: f32::from(crate::theme::size::INSPECTOR.1),
            sidebar_visible: true,
            inspector_visible: true,
            show_hidden: false,
            sort: "name".into(),
            ascending: true,
            window: None,
            clean_up: Default::default(),
            reencode: Default::default(),
            appearance: Appearance::System,
            hints: true,
            welcomed: false,
        }
    }
}

impl Saved {
    pub fn load() -> Saved {
        load_json("state.json")
    }

    pub fn save(&self) {
        save_json("state.json", self, "state");
    }
}

/// `name` in Seer's folder of the user's data.
pub fn data_file(name: &str) -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("Seer").join(name))
}

/// Reads the JSON file `name` from Seer's data folder; the default when it
/// is missing or unreadable.
pub fn load_json<T: DeserializeOwned + Default>(name: &str) -> T {
    data_file(name)
        .and_then(|f| std::fs::read(f).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Writes `value` as the JSON file `name` in Seer's data folder. A failure
/// is logged as not saving `what`, and otherwise ignored.
pub fn save_json<T: Serialize>(name: &str, value: &T, what: &str) {
    let Some(file) = data_file(name) else { return };
    let write = || -> anyhow::Result<()> {
        std::fs::create_dir_all(file.parent().unwrap_or(&file))?;
        std::fs::write(&file, serde_json::to_vec_pretty(value)?)?;
        Ok(())
    };
    if let Err(e) = write() {
        log::warn!("could not save {what}: {e:#}");
    }
}
