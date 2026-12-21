//! Shared focus channel linking `tx timeline` (producer) and `tx timeline follow` (consumer).
//!
//! Stored as a tmux server global option (`@tx-timeline-focus` for the default key, or
//! `@tx-timeline-focus-<key>` for named channels), so focus state stays scoped to the `tx`
//! server instance with zero disk I/O and sub-millisecond reads/writes.

use serde_json::{Value, json};
use tx_client::tmux::Ui;

use crate::model::Lane;

pub const DEFAULT_KEY: &str = "default";
const FOCUS_OPTION_PREFIX: &str = "@tx-timeline-focus";
const FOLLOW_SESSION_PREFIX: &str = "timeline-follow";
const MAX_KEY_LENGTH: usize = 32;

/// Validates a `--key` channel name (`[A-Za-z0-9_-]`, 1..=32 bytes).
pub fn validate_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KEY_LENGTH {
        return Err(format!(
            "focus key must be 1..={MAX_KEY_LENGTH} characters, got {key:?}"
        ));
    }
    if !key
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(format!(
            "focus key may only contain letters, digits, '-' or '_', got {key:?}"
        ));
    }
    Ok(())
}

/// Normalizes `None` / `"default"` to `None` so the default channel has one canonical name.
pub fn normalize_key(key: Option<&str>) -> Option<&str> {
    key.filter(|value| !value.is_empty() && *value != DEFAULT_KEY)
}

/// Global tmux option holding the focused lane for `key`.
pub fn focus_option(key: Option<&str>) -> String {
    match normalize_key(key) {
        Some(channel) => format!("{FOCUS_OPTION_PREFIX}-{channel}"),
        None => FOCUS_OPTION_PREFIX.to_owned(),
    }
}

/// Managed `tx` session name for `tx timeline follow --open [--key <key>]`.
pub fn follow_session_name(key: Option<&str>) -> String {
    match normalize_key(key) {
        Some(channel) => format!("{FOLLOW_SESSION_PREFIX}-{channel}"),
        None => FOLLOW_SESSION_PREFIX.to_owned(),
    }
}

/// Snapshot of the lane currently under the timeline's cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusEntry {
    pub name: String,
    pub sid: String,
    pub live: bool,
    pub state: String,
    pub meta: String,
}

impl FocusEntry {
    pub fn from_lane(lane: &Lane) -> Self {
        Self {
            name: lane.name.clone(),
            sid: lane.sid.clone(),
            live: lane.live,
            state: lane.state.clone(),
            meta: lane.meta.clone(),
        }
    }

    pub fn to_json_string(&self) -> String {
        json!({
            "name": self.name,
            "sid": self.sid,
            "live": self.live,
            "state": self.state,
            "meta": self.meta,
        })
        .to_string()
    }

    pub fn from_json_str(raw: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(raw).ok()?;
        let object = value.as_object()?;
        let name = object.get("name")?.as_str()?.to_owned();
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name,
            sid: object
                .get("sid")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            live: object.get("live").and_then(Value::as_bool).unwrap_or(false),
            state: object
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            meta: object
                .get("meta")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }
}

/// Writes `entry` to the tmux server's global focus option (best effort when no server runs).
pub fn publish(ui: &Ui, key: Option<&str>, entry: &FocusEntry) {
    let option = focus_option(key);
    let _ = ui.set_server_option(&option, &entry.to_json_string());
}

/// Reads the currently published focus entry for `key`, if any.
pub fn read(ui: &Ui, key: Option<&str>) -> Option<FocusEntry> {
    let option = focus_option(key);
    let raw = ui.server_option(&option)?;
    FocusEntry::from_json_str(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_validation_and_naming() {
        assert!(validate_key("work").is_ok());
        assert!(validate_key("screen_2-main").is_ok());
        assert!(validate_key("").is_err());
        assert!(validate_key("bad key").is_err());
        assert!(validate_key("bad:key").is_err());
        assert!(validate_key(&"a".repeat(33)).is_err());

        assert_eq!(focus_option(None), "@tx-timeline-focus");
        assert_eq!(focus_option(Some("default")), "@tx-timeline-focus");
        assert_eq!(focus_option(Some("left")), "@tx-timeline-focus-left");

        assert_eq!(follow_session_name(None), "timeline-follow");
        assert_eq!(follow_session_name(Some("default")), "timeline-follow");
        assert_eq!(follow_session_name(Some("left")), "timeline-follow-left");
    }

    #[test]
    fn focus_entry_round_trips_json() {
        let entry = FocusEntry {
            name: "vps:worker".to_owned(),
            sid: "vps__abc".to_owned(),
            live: true,
            state: "working".to_owned(),
            meta: "claude · working · 4 msgs".to_owned(),
        };
        let encoded = entry.to_json_string();
        assert_eq!(FocusEntry::from_json_str(&encoded), Some(entry));
        assert_eq!(FocusEntry::from_json_str("not json"), None);
        assert_eq!(FocusEntry::from_json_str(r#"{"name":""}"#), None);
    }
}
