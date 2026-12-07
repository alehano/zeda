//! Per-project sidebar preferences: pinning and a color tag.
//!
//! They are keyed by the project group (its host and main worktree paths) and
//! stored app-wide, so a project keeps its pin and color in every window.

use collections::HashMap;
use db::kvp::KeyValueStore;
use gpui::{App, AppContext as _, BorrowAppContext as _, Global, Hsla, TaskExt as _, hsla};
use project::ProjectGroupKey;
use serde::{Deserialize, Serialize};
use util::ResultExt as _;

const KVP_KEY: &str = "zeda_project_group_prefs";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectColor {
    Red,
    Orange,
    Yellow,
    Green,
    Teal,
    Blue,
    Purple,
    Pink,
}

impl ProjectColor {
    pub const ALL: [ProjectColor; 8] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Teal,
        Self::Blue,
        Self::Purple,
        Self::Pink,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Teal => "Teal",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
            Self::Pink => "Pink",
        }
    }

    /// A saturated, mid-lightness color that reads on light and dark themes.
    pub fn hsla(self) -> Hsla {
        let hue = match self {
            Self::Red => 0.,
            Self::Orange => 28.,
            Self::Yellow => 48.,
            Self::Green => 135.,
            Self::Teal => 175.,
            Self::Blue => 215.,
            Self::Purple => 272.,
            Self::Pink => 325.,
        };
        hsla(hue / 360., 0.7, 0.55, 1.)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupPrefs {
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub color: Option<ProjectColor>,
}

#[derive(Default)]
pub struct ProjectGroupPrefs {
    by_key: HashMap<String, GroupPrefs>,
}

impl Global for ProjectGroupPrefs {}

fn key_id(key: &ProjectGroupKey) -> String {
    let paths = key.path_list().serialize().paths;
    match key.host() {
        Some(host) => format!("{host:?}|{paths}"),
        None => paths,
    }
}

impl ProjectGroupPrefs {
    /// Loads the preferences once per app; later calls are no-ops.
    pub fn init(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }
        let by_key = KeyValueStore::global(cx)
            .read_kvp(KVP_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).log_err())
            .unwrap_or_default();
        cx.set_global(Self { by_key });
    }

    pub fn get(key: &ProjectGroupKey, cx: &App) -> GroupPrefs {
        cx.try_global::<Self>()
            .and_then(|prefs| prefs.by_key.get(&key_id(key)).copied())
            .unwrap_or_default()
    }

    pub fn set_pinned(key: &ProjectGroupKey, pinned: bool, cx: &mut App) {
        Self::update(key, |prefs| prefs.pinned = pinned, cx);
    }

    pub fn set_color(key: &ProjectGroupKey, color: Option<ProjectColor>, cx: &mut App) {
        Self::update(key, |prefs| prefs.color = color, cx);
    }

    fn update(key: &ProjectGroupKey, update: impl FnOnce(&mut GroupPrefs), cx: &mut App) {
        Self::init(cx);
        let id = key_id(key);
        // `update_global` notifies observers, which re-sort and repaint the
        // sidebars of all windows.
        let json = cx.update_global::<Self, _>(|this, _cx| {
            let prefs = this.by_key.entry(id.clone()).or_default();
            update(prefs);
            if *prefs == GroupPrefs::default() {
                this.by_key.remove(&id);
            }
            serde_json::to_string(&this.by_key).log_err()
        });
        let Some(json) = json else {
            return;
        };
        let db = KeyValueStore::global(cx);
        cx.background_spawn(async move { db.write_kvp(KVP_KEY.to_string(), json).await })
            .detach_and_log_err(cx);
    }
}
