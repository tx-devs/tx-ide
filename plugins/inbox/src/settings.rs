//! The plugin's settings block of `config.yaml`: every key optional, a wrong value refused by name.

use serde_json::Value;

/// Which finished turns become inbox items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finished {
    /// The agents the operator started: no parent, or the assistant as parent.
    Own,
    All,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub finished: Finished,
    /// Whether `Idle(Waiting)` state transitions automatically create `waiting` items.
    pub waiting: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            finished: Finished::None,
            waiting: false,
        }
    }
}

impl Settings {
    pub fn parse(settings: &Value) -> Result<Self, String> {
        let finished = match settings.get("finished") {
            None => Finished::None,
            Some(value) => match value.as_str() {
                Some("own") => Finished::Own,
                Some("all") => Finished::All,
                Some("none") => Finished::None,
                _ => {
                    return Err(format!(
                        "settings.finished must be one of: own, all, none, got {value}"
                    ));
                }
            },
        };
        let waiting = match settings.get("waiting") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| format!("settings.waiting must be a boolean, got {value}"))?,
        };
        Ok(Self { finished, waiting })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn defaults_and_values() {
        assert_eq!(
            Settings::default(),
            Settings {
                finished: Finished::None,
                waiting: false,
            }
        );
        assert_eq!(Settings::parse(&Value::Null), Ok(Settings::default()));
        assert_eq!(
            Settings::parse(&json!({"finished": "none", "waiting": false})),
            Ok(Settings::default())
        );
        assert_eq!(
            Settings::parse(&json!({"finished": "own", "waiting": true})),
            Ok(Settings {
                finished: Finished::Own,
                waiting: true,
            })
        );
        assert_eq!(
            Settings::parse(&json!({"finished": "all"}))
                .unwrap()
                .finished,
            Finished::All
        );
        assert_eq!(
            Settings::parse(&json!({"finished": "mine"})).unwrap_err(),
            r#"settings.finished must be one of: own, all, none, got "mine""#
        );
        assert_eq!(
            Settings::parse(&json!({"waiting": "yes"})).unwrap_err(),
            r#"settings.waiting must be a boolean, got "yes""#
        );
    }
}
