//! `plugins.dispatch.settings` in `config.yaml`.

use serde::Deserialize;
use tx_core::PluginError;

use crate::PLUGIN_ID;
use crate::route::jev::{DEFAULT_JEV_API_KEY_ENV, DEFAULT_JEV_API_URL, DEFAULT_JEV_MODEL};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Shadow mode: a write the classifier routed waits for `tx dispatch confirm <id>`.
    pub confirm_first: bool,
    pub jev_api_url: String,
    /// Pinned, so the calibrated thresholds never drift with an alias.
    pub jev_model: String,
    /// The environment variable holding the TypeSafe AI key; unset → the fallback classifier.
    pub jev_api_key_env: String,
    /// How long the last write's agent is offered to the classifier as a follow-up target.
    pub sticky_ttl_secs: u64,
    /// An unpromoted Q&A fork idle this long is stopped.
    pub qa_idle_ttl_mins: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            confirm_first: true,
            jev_api_url: DEFAULT_JEV_API_URL.to_owned(),
            jev_model: DEFAULT_JEV_MODEL.to_owned(),
            jev_api_key_env: DEFAULT_JEV_API_KEY_ENV.to_owned(),
            sticky_ttl_secs: 60,
            qa_idle_ttl_mins: 45,
        }
    }
}

impl Settings {
    /// No settings (`null`) are the defaults; an unknown key or a wrong type is refused. `keys`,
    /// the plugin's key table, is the IDE's to read and is left alone here.
    pub fn from_value(value: &serde_json::Value) -> Result<Self, PluginError> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let mut value = value.clone();
        if let Some(settings) = value.as_object_mut() {
            settings.remove(tx_core::keys::KEYS);
        }
        serde_json::from_value(value).map_err(|error| PluginError::Register {
            plugin: PLUGIN_ID.to_owned(),
            reason: format!("settings: {error}"),
        })
    }

    /// The Jev key from `jev_api_key_env`; `None` when unset or empty.
    pub fn jev_api_key(&self) -> Option<String> {
        std::env::var(&self.jev_api_key_env)
            .ok()
            .filter(|key| !key.trim().is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_and_overrides() {
        let settings = Settings::from_value(&serde_json::Value::Null).unwrap();
        assert!(settings.confirm_first);
        assert_eq!(settings.jev_model, "jev-1.16.0");
        assert_eq!(settings.jev_api_key_env, "TYPESAFE_API_KEY");
        assert_eq!(settings.sticky_ttl_secs, 60);
        let settings = Settings::from_value(
            &json!({"confirm_first": false, "keys": {"open": "D"}, "qa_idle_ttl_mins": 5}),
        )
        .unwrap();
        assert!(!settings.confirm_first);
        assert_eq!(settings.qa_idle_ttl_mins, 5);
        assert!(Settings::from_value(&json!({"confirm_frist": false})).is_err());
    }

    /// `tx config --defaults` documents the manifest's settings: they must be these defaults.
    #[test]
    fn the_manifest_names_every_setting_with_its_default() {
        let manifest = tx_core::plugin::Manifest::read(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.yaml"),
        )
        .expect("the manifest reads");
        assert_eq!(
            Settings::from_value(&manifest.settings).unwrap(),
            Settings::default()
        );
    }
}
