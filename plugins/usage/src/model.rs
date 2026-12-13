//! What the screen shows: each engine's [`Reading`], kept in a cache file under the plugin's data
//! directory so the popup draws at once and an engine is asked again only once its reading is
//! older than [`Engine::minimum_age`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const CACHE_FILE: &str = "cache.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Engine {
    Claude,
    Codex,
    Antigravity,
    Cursor,
}

impl Engine {
    pub const ALL: [Engine; 4] = [
        Engine::Claude,
        Engine::Codex,
        Engine::Antigravity,
        Engine::Cursor,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Engine::Claude => "claude",
            Engine::Codex => "codex",
            Engine::Antigravity => "antigravity",
            Engine::Cursor => "cursor",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|engine| engine.name() == name)
    }

    /// Seconds a reading is good for. Claude's usage endpoint answers about seven calls per few
    /// minutes and then refuses for five, so it is asked at most every five minutes, `r` or not.
    pub fn minimum_age(self) -> f64 {
        match self {
            Engine::Claude => 300.0,
            _ => 60.0,
        }
    }

    /// Whether `r` asks again before [`Self::minimum_age`] has passed.
    pub fn forceable(self) -> bool {
        self != Engine::Claude
    }
}

/// One limit window: how much of it is used, and when it starts over.
#[derive(Clone, Debug, PartialEq)]
pub struct Meter {
    pub label: String,
    /// 0.0 to 1.0.
    pub used: f64,
    /// Epoch seconds; `None` when the window is not running.
    pub resets_at: Option<f64>,
    /// The window's length in seconds; `None` when the engine does not say.
    pub window: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// The limits, and the plan they come with when the engine says (`max 20x`, `prolite`).
    Meters {
        plan: Option<String>,
        meters: Vec<Meter>,
    },
    /// Not installed or not signed in.
    NotUsed(String),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// Epoch seconds.
    pub fetched_at: f64,
    pub outcome: Outcome,
}

impl Reading {
    pub fn to_json(&self) -> Value {
        let outcome = match &self.outcome {
            Outcome::Meters { plan, meters } => {
                json!({"plan": plan, "meters": meters.iter().map(|meter| json!({
                "label": meter.label,
                "used": meter.used,
                "resets_at": meter.resets_at,
                "window": meter.window,
            })).collect::<Vec<_>>()})
            }
            Outcome::NotUsed(reason) => json!({"not_used": reason}),
            Outcome::Failed(reason) => json!({"failed": reason}),
        };
        json!({"fetched_at": self.fetched_at, "outcome": outcome})
    }

    /// `None` for an entry this version does not read (the cache is ours, but may be older).
    fn from_json(value: &Value) -> Option<Self> {
        let outcome = &value["outcome"];
        let outcome = if let Some(meters) = outcome["meters"].as_array() {
            Outcome::Meters {
                plan: outcome["plan"].as_str().map(str::to_owned),
                meters: meters
                    .iter()
                    .map(|meter| {
                        Some(Meter {
                            label: meter["label"].as_str()?.to_owned(),
                            used: meter["used"].as_f64()?,
                            resets_at: meter["resets_at"].as_f64(),
                            window: meter["window"].as_f64(),
                        })
                    })
                    .collect::<Option<_>>()?,
            }
        } else if let Some(reason) = outcome["not_used"].as_str() {
            Outcome::NotUsed(reason.to_owned())
        } else {
            Outcome::Failed(outcome["failed"].as_str()?.to_owned())
        };
        Some(Self {
            fetched_at: value["fetched_at"].as_f64()?,
            outcome,
        })
    }
}

/// The readings on disk, by engine.
pub struct Cache {
    path: PathBuf,
}

impl Cache {
    pub fn new(directory: &Path) -> Self {
        Self {
            path: directory.join(CACHE_FILE),
        }
    }

    /// A missing or unreadable cache is an empty one: every engine is then asked.
    pub fn load(&self) -> BTreeMap<Engine, Reading> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return BTreeMap::new();
        };
        let Ok(Value::Object(entries)) = serde_json::from_str::<Value>(&text) else {
            return BTreeMap::new();
        };
        entries
            .iter()
            .filter_map(|(name, value)| {
                Some((Engine::from_name(name)?, Reading::from_json(value)?))
            })
            .collect()
    }

    /// Writes `reading` over the file's current entry for `engine`, keeping the others (another
    /// popup may have written them meanwhile).
    pub fn store(&self, engine: Engine, reading: &Reading) -> std::io::Result<()> {
        let mut readings = self.load();
        readings.insert(engine, reading.clone());
        let document: serde_json::Map<String, Value> = readings
            .iter()
            .map(|(engine, reading)| (engine.name().to_owned(), reading.to_json()))
            .collect();
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, Value::Object(document).to_string())?;
        std::fs::rename(&temporary, &self.path)
    }
}

/// Whether `engine` is asked again: no reading yet, or one older than its minimum age (any age,
/// for an engine `r` may force).
pub fn stale(engine: Engine, reading: Option<&Reading>, now: f64, forced: bool) -> bool {
    match reading {
        None => true,
        Some(_) if forced && engine.forceable() => true,
        Some(reading) => now - reading.fetched_at >= engine.minimum_age(),
    }
}
