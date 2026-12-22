//! Per-`focus_key` manual lane identification: importance levels (`Focus` / `Normal` / `Low`),
//! free-form operator labels, per-parent fold state, and the active disclosure level (`Compact` /
//! `Label` / `Full`).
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

/// Manual importance tier for a session lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Importance {
    /// Level 1: session the operator is actively working on.
    Focus,
    /// Level 2: standard session.
    Normal,
    /// Level 3: low-priority / background session.
    Low,
}

impl Importance {
    pub fn number(self) -> u8 {
        match self {
            Self::Focus => 1,
            Self::Normal => 2,
            Self::Low => 3,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Focus => "focus",
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Focus => "L1",
            Self::Normal => "L2",
            Self::Low => "L3",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "l1" | "focus" | "high" | "primary" => Some(Self::Focus),
            "2" | "l2" | "normal" | "default" => Some(Self::Normal),
            "3" | "l3" | "low" | "background" | "bg" => Some(Self::Low),
            _ => None,
        }
    }

    pub fn cycle_next(current: Option<Self>) -> Option<Self> {
        match current {
            None => Some(Self::Focus),
            Some(Self::Focus) => Some(Self::Normal),
            Some(Self::Normal) => Some(Self::Low),
            Some(Self::Low) => None,
        }
    }

    pub fn cycle_prev(current: Option<Self>) -> Option<Self> {
        match current {
            None => Some(Self::Low),
            Some(Self::Low) => Some(Self::Normal),
            Some(Self::Normal) => Some(Self::Focus),
            Some(Self::Focus) => None,
        }
    }
}

/// How much lane identification detail is shown across the timeline (`H` steps back, `L` steps out).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdentityLevel {
    /// Compact default: session name (+ parent/importance triangle cue).
    #[default]
    Compact,
    /// Mid level: manual label + session name + parent cue when helpful.
    Label,
    /// Full level: manual label + session name + importance tag + parent + tags + host.
    Full,
}

pub const IDENTITY_LEVELS: [&str; 3] = ["compact", "label", "full"];
pub const DEFAULT_IDENTITY_LEVEL: &str = "compact";

impl IdentityLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Label => "label",
            Self::Full => "full",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compact" | "0" => Some(Self::Compact),
            "label" | "1" => Some(Self::Label),
            "full" | "2" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn step_out(self) -> Self {
        match self {
            Self::Compact => Self::Label,
            Self::Label | Self::Full => Self::Full,
        }
    }

    pub fn step_back(self) -> Self {
        match self {
            Self::Compact | Self::Label => Self::Compact,
            Self::Full => Self::Label,
        }
    }
}

/// Manual identification overrides for a single lane (`sid`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Importance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
}

impl LaneIdentity {
    pub fn is_empty(&self) -> bool {
        self.level.is_none() && self.label.is_none() && self.collapsed.is_none()
    }

    pub fn has_manual_identity(&self) -> bool {
        self.level.is_some() || self.label.is_some()
    }
}

/// Per-`focus_key` persistent store of lane importance levels, labels, and fold states.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityStore {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessions: BTreeMap<String, LaneIdentity>,
}

/// File path for a focus key's identity store under the timeline plugin's data directory.
pub fn store_path(data_dir: &Path, focus_key: Option<&str>) -> PathBuf {
    let channel = focus::normalize_key(focus_key).unwrap_or(focus::DEFAULT_KEY);
    data_dir.join(format!("identity-{channel}.json"))
}

/// Normalizes a user-typed label: trims whitespace, collapses newlines, returns `None` if empty.
pub fn normalize_label(raw: &str) -> Option<String> {
    let cleaned = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!cleaned.is_empty()).then_some(cleaned)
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

    pub fn label_of(&self, sid: &str) -> Option<&str> {
        self.sessions
            .get(sid)
            .and_then(|entry| entry.label.as_deref())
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

    pub fn set_label(&mut self, sid: &str, label: Option<String>) {
        let normalized = label.as_deref().and_then(normalize_label);
        let entry = self.sessions.entry(sid.to_owned()).or_default();
        entry.label = normalized;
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

    pub fn set_entry(&mut self, sid: &str, mut entry: LaneIdentity) {
        entry.label = entry.label.as_deref().and_then(normalize_label);
        entry.collapsed = entry.collapsed.filter(|value| *value);
        if entry.is_empty() {
            self.sessions.remove(sid);
        } else {
            self.sessions.insert(sid.to_owned(), entry);
        }
    }

    pub fn clear(&mut self, sid: &str) {
        self.sessions.remove(sid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_round_trips_per_focus_key_and_prunes_empty_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut default_store = IdentityStore::default();
        default_store.set_level("sid-a", Some(Importance::Focus));
        default_store.set_label("sid-a", Some("  auth   refactor \n".into()));
        default_store.set_collapsed("sid-b", Some(true));
        default_store.save(dir.path(), None).unwrap();

        let mut work_store = IdentityStore::default();
        work_store.set_level("sid-a", Some(Importance::Low));
        work_store.save(dir.path(), Some("work")).unwrap();

        let loaded_default = IdentityStore::load(dir.path(), None);
        assert_eq!(loaded_default.level_of("sid-a"), Some(Importance::Focus));
        assert_eq!(loaded_default.label_of("sid-a"), Some("auth refactor"));
        assert!(loaded_default.is_collapsed("sid-b"));

        let loaded_work = IdentityStore::load(dir.path(), Some("work"));
        assert_eq!(loaded_work.level_of("sid-a"), Some(Importance::Low));
        assert_eq!(loaded_work.label_of("sid-a"), None);

        let mut cleared = loaded_default;
        cleared.set_level("sid-a", None);
        cleared.set_label("sid-a", Some("   ".into()));
        assert_eq!(cleared.get("sid-a"), None);
    }

    #[test]
    fn identity_level_steps_and_parses() {
        assert_eq!(IdentityLevel::Compact.step_out(), IdentityLevel::Label);
        assert_eq!(IdentityLevel::Label.step_out(), IdentityLevel::Full);
        assert_eq!(IdentityLevel::Full.step_out(), IdentityLevel::Full);
        assert_eq!(IdentityLevel::Full.step_back(), IdentityLevel::Label);
        assert_eq!(IdentityLevel::Label.step_back(), IdentityLevel::Compact);
        assert_eq!(IdentityLevel::Compact.step_back(), IdentityLevel::Compact);

        assert_eq!(IdentityLevel::parse("compact"), Some(IdentityLevel::Compact));
        assert_eq!(IdentityLevel::parse("label"), Some(IdentityLevel::Label));
        assert_eq!(IdentityLevel::parse("full"), Some(IdentityLevel::Full));
        assert_eq!(IdentityLevel::parse("bogus"), None);
    }

    #[test]
    fn importance_parses_and_cycles() {
        assert_eq!(Importance::parse("1"), Some(Importance::Focus));
        assert_eq!(Importance::parse("focus"), Some(Importance::Focus));
        assert_eq!(Importance::parse("2"), Some(Importance::Normal));
        assert_eq!(Importance::parse("low"), Some(Importance::Low));
        assert_eq!(Importance::parse("invalid"), None);

        assert_eq!(Importance::cycle_next(None), Some(Importance::Focus));
        assert_eq!(
            Importance::cycle_next(Some(Importance::Focus)),
            Some(Importance::Normal)
        );
        assert_eq!(
            Importance::cycle_next(Some(Importance::Normal)),
            Some(Importance::Low)
        );
        assert_eq!(Importance::cycle_next(Some(Importance::Low)), None);
    }
}
