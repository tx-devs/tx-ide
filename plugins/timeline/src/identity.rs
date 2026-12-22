//! Per-`focus_key` manual lane importance levels (`1` top level, `2` indented, `3` deep).
//!
//! Stored under `$TX_DATA_DIR/plugins/timeline/identity-<key>.json` (alongside `group-order.json`)
//! so local and remote lanes behave identically with zero SSH writes and state survives tmux
//! restarts.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::focus;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Importance level for a session lane (1 = top level, 2 = secondary, 3 = deep/background).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Importance {
    /// Level 1: top-level session (flush left, no toggle icon).
    #[default]
    Top,
    /// Level 2: secondary session (indented 1 step).
    Mid,
    /// Level 3: low-priority / deep session (indented 2 steps).
    Low,
}

impl Importance {
    pub fn number(self) -> u8 {
        match self {
            Self::Top => 1,
            Self::Mid => 2,
            Self::Low => 3,
        }
    }

    pub fn from_number(number: u8) -> Option<Self> {
        match number {
            1 => Some(Self::Top),
            2 => Some(Self::Mid),
            3 => Some(Self::Low),
            _ => None,
        }
    }

    pub fn indent_depth(self) -> usize {
        usize::from(self.number() - 1)
    }

    pub fn next_deeper(self) -> Self {
        match self {
            Self::Top => Self::Mid,
            Self::Mid | Self::Low => Self::Low,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Mid => "level 2",
            Self::Low => "level 3",
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Top => "L1",
            Self::Mid => "L2",
            Self::Low => "L3",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "l1" | "top" | "focus" | "high" | "primary" => Some(Self::Top),
            "2" | "l2" | "mid" | "normal" | "secondary" => Some(Self::Mid),
            "3" | "l3" | "low" | "deep" | "background" | "bg" => Some(Self::Low),
            _ => None,
        }
    }
}

/// Manual level and per-session fold state for a single lane (`sid`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Importance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
}

impl LaneIdentity {
    pub fn is_empty(&self) -> bool {
        self.level.is_none() && self.collapsed.is_none()
    }
}

/// Per-`focus_key` persistent store of manual lane importance levels, fold states, and per-group
/// lane ordering.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityStore {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessions: BTreeMap<String, LaneIdentity>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub group_order: BTreeMap<String, Vec<String>>,
}

/// File path for a focus key's identity store under the timeline plugin's data directory.
pub fn store_path(data_dir: &Path, focus_key: Option<&str>) -> PathBuf {
    let channel = focus::normalize_key(focus_key).unwrap_or(focus::DEFAULT_KEY);
    data_dir.join(format!("identity-{channel}.json"))
}

impl IdentityStore {
    pub fn load(data_dir: &Path, focus_key: Option<&str>) -> Self {
        let path = store_path(data_dir, focus_key);
        let Ok(text) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path, focus_key: Option<&str>) -> io::Result<()> {
        let path = store_path(data_dir, focus_key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let temp_name = format!(
            ".{}.{}.{}.tmp",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("identity"),
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let temp_path = path.with_file_name(temp_name);
        fs::write(&temp_path, content)?;
        fs::rename(&temp_path, &path)?;
        Ok(())
    }

    pub fn get(&self, sid: &str) -> Option<&LaneIdentity> {
        self.sessions.get(sid)
    }

    pub fn level_of(&self, sid: &str) -> Option<Importance> {
        self.sessions.get(sid).and_then(|entry| entry.level)
    }

    pub fn is_collapsed(&self, sid: &str) -> bool {
        self.sessions
            .get(sid)
            .and_then(|entry| entry.collapsed)
            .unwrap_or(false)
    }

    pub fn set_level(&mut self, sid: &str, level: Option<Importance>) {
        let entry = self.sessions.entry(sid.to_owned()).or_default();
        entry.level = level;
        if entry.is_empty() {
            self.sessions.remove(sid);
        }
    }

    pub fn set_collapsed(&mut self, sid: &str, collapsed: Option<bool>) {
        let entry = self.sessions.entry(sid.to_owned()).or_default();
        entry.collapsed = collapsed.filter(|value| *value);
        if entry.is_empty() {
            self.sessions.remove(sid);
        }
    }

    pub fn clear(&mut self, sid: &str) {
        self.sessions.remove(sid);
    }

    pub fn group_order(&self, group: &str) -> Option<&[String]> {
        self.group_order.get(group).map(Vec::as_slice)
    }

    pub fn set_group_order(&mut self, group: &str, order: Vec<String>) {
        if order.is_empty() {
            self.group_order.remove(group);
        } else {
            self.group_order.insert(group.to_owned(), order);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_round_trips_per_focus_key_and_prunes_empty_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut default_store = IdentityStore::default();
        default_store.set_level("sid-a", Some(Importance::Top));
        default_store.set_level("sid-b", Some(Importance::Low));
        default_store.set_group_order("tx-ide", vec!["sid-b".into(), "sid-a".into()]);
        default_store.save(dir.path(), None).unwrap();

        let mut work_store = IdentityStore::default();
        work_store.set_level("sid-a", Some(Importance::Mid));
        work_store.save(dir.path(), Some("work")).unwrap();

        let loaded_default = IdentityStore::load(dir.path(), None);
        assert_eq!(loaded_default.level_of("sid-a"), Some(Importance::Top));
        assert_eq!(loaded_default.level_of("sid-b"), Some(Importance::Low));
        assert_eq!(
            loaded_default.group_order("tx-ide"),
            Some(&["sid-b".to_owned(), "sid-a".to_owned()][..])
        );

        let loaded_work = IdentityStore::load(dir.path(), Some("work"));
        assert_eq!(loaded_work.level_of("sid-a"), Some(Importance::Mid));
        assert_eq!(loaded_work.level_of("sid-b"), None);

        let mut cleared = loaded_default;
        cleared.set_level("sid-a", None);
        assert_eq!(cleared.get("sid-a"), None);
    }

    #[test]
    fn importance_parses_and_maps_indentation() {
        assert_eq!(Importance::parse("1"), Some(Importance::Top));
        assert_eq!(Importance::parse("2"), Some(Importance::Mid));
        assert_eq!(Importance::parse("3"), Some(Importance::Low));
        assert_eq!(Importance::parse("invalid"), None);
        assert_eq!(Importance::Top.indent_depth(), 0);
        assert_eq!(Importance::Mid.indent_depth(), 1);
        assert_eq!(Importance::Low.indent_depth(), 2);
    }
}
