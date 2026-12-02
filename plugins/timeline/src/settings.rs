//! The timeline's settings: what `C` shows and `config.yaml`'s `plugins.timeline.settings`
//! holds. [`declarations`] lists them;
//! [`Settings::parse`] turns values (saved, plus this run's keys and flags) into what the view
//! uses. Every setting is optional; the defaults are the view as it always was.

use serde_json::{Value, json};
use tx_client::settings::{Kind, Setting, Values, value_of};

use crate::verbs::parse_duration_minutes;

pub const WINDOWS: [&str; 10] = [
    "15m", "30m", "1h", "2h", "4h", "8h", "12h", "1d", "2d", "7d",
];
pub const DEFAULT_WINDOW: &str = "30m";

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Minutes.
    pub window: f64,
    pub hide_ended: bool,
    pub arrows: bool,
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// Every setting, in the panel's order.
pub fn declarations() -> Vec<Setting> {
    vec![
        Setting {
            key: "window",
            section: "time",
            label: "Window",
            description: "How far back the view reaches from now (--last overrides it for a run).",
            kind: Kind::Choice(names(&WINDOWS)),
            default: json!(DEFAULT_WINDOW),
        },
        Setting {
            key: "hide_ended",
            section: "lanes",
            label: "Hide ended lanes",
            description: "Hide lanes whose agents have all ended (the × lanes).",
            kind: Kind::Toggle,
            default: json!(false),
        },
        Setting {
            key: "arrows",
            section: "details",
            label: "Message arrows",
            description: "Draw message and spawn arrows between lanes (a selected one always shows).",
            kind: Kind::Toggle,
            default: json!(true),
        },
    ]
}

fn bad(key: &str, expected: &str, value: &Value) -> String {
    format!("plugins.timeline.settings.{key}: expected {expected}, got {value}")
}

impl Settings {
    /// `values` over the declared defaults. `Err` names the first key that is unknown or holds
    /// the wrong kind of value: the file is the operator's, so this is the boundary.
    pub fn parse(declarations: &[Setting], values: &Values) -> Result<Self, String> {
        if let Some(unknown) = values.keys().find(|key| {
            !declarations
                .iter()
                .any(|setting| setting.key == key.as_str())
        }) {
            return Err(format!(
                "plugins.timeline.settings.{unknown}: unknown setting"
            ));
        }
        let get = |key: &str| value_of(declarations, values, key);
        let toggle = |key: &str| {
            get(key)
                .as_bool()
                .ok_or_else(|| bad(key, "true or false", get(key)))
        };
        let window = get("window")
            .as_str()
            .and_then(parse_duration_minutes)
            .ok_or_else(|| bad("window", "a duration like 30m, 2h or 1d", get("window")))?;
        Ok(Self {
            window,
            hide_ended: toggle("hide_ended")?,
            arrows: toggle("arrows")?,
        })
    }

    pub fn defaults() -> Self {
        Self::parse(&declarations(), &Values::new()).expect("the declared defaults parse")
    }
}
