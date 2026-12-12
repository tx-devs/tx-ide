//! Switches `plugins.<id>.enabled` in the text of `config.yaml`. `yaml-edit` edits the text in
//! place, so the user's comments and layout survive, in block style and in flow style alike, and
//! only the plugin's own `enabled` is touched: a setting named `enabled` under `settings:` is
//! another key. Only overrides are written: switching a plugin off writes `enabled: false`, while
//! switching it back on removes `enabled:` and prunes the plugin entry (and `plugins:`) when that
//! leaves them empty. The result is parsed back by the caller.

use std::str::FromStr;

use yaml_edit::{Document, Mapping, YamlError, YamlFile};

/// The text with `id` switched to `enabled`. `text` is a config that reads, so `plugins:` and
/// the plugin's entry are each a mapping, empty or missing.
pub fn set_enabled(text: &str, id: &str, enabled: bool) -> Result<String, YamlError> {
    let file = YamlFile::from_str(text)?;
    let document = file.ensure_document();
    let plugins = document
        .get_mapping("plugins")
        .filter(|plugins| !plugins.is_empty());
    let entry = plugins
        .as_ref()
        .and_then(|plugins| plugins.get_mapping(id))
        .filter(|entry| !entry.is_empty());
    if !enabled {
        match (plugins, entry) {
            (_, Some(entry)) => entry.set("enabled", false),
            (Some(plugins), None) => plugins.set(id, switched_off()),
            (None, None) => {
                let plugins = Mapping::new();
                plugins.set(id, switched_off());
                document.set("plugins", plugins);
            }
        }
        return Ok(file.to_string());
    }
    let (Some(plugins), Some(entry)) = (plugins, entry) else {
        return Ok(text.to_owned());
    };
    if entry.remove("enabled").is_some() && entry.is_empty() {
        plugins.remove(id);
        if plugins.is_empty() {
            document.remove("plugins");
        }
    }
    let mut text = file.to_string();
    if document.is_empty() {
        // `yaml-edit` writes a document that lost its last key as `{}`: the file keeps only
        // its comments.
        let root = document
            .as_mapping()
            .expect("a config is a mapping")
            .byte_range();
        let end = root.end as usize;
        let end = end + usize::from(text[end..].starts_with('\n'));
        text.replace_range(root.start as usize..end, "");
    }
    Ok(text)
}

/// The entry of a plugin that had none, in the style the rest of tx writes one.
fn switched_off() -> Mapping {
    Document::from_str("{ enabled: false }")
        .expect("YAML that reads")
        .as_mapping()
        .expect("a mapping")
}

#[cfg(test)]
mod tests {
    fn set_enabled(text: &str, id: &str, enabled: bool) -> String {
        super::set_enabled(text, id, enabled).unwrap()
    }

    #[test]
    fn every_form_of_entry_is_switched_and_the_rest_is_kept() {
        let text = "# mine\nagent:\n  engine: claude\nplugins:\n  board: { enabled: true }   # b\n  \
                    home: {}\n  tour: { settings: { a: 1 } }\n  assistant:\n    enabled: true\n    \
                    settings: { model: opus }\n  mockup:\n    settings: {}\n";
        let text = set_enabled(text, "board", false);
        let text = set_enabled(&text, "home", false);
        let text = set_enabled(&text, "tour", false);
        let text = set_enabled(&text, "assistant", false);
        let text = set_enabled(&text, "mockup", false);
        let text = set_enabled(&text, "graph", false);
        assert_eq!(
            text,
            "# mine\nagent:\n  engine: claude\nplugins:\n  board: { enabled: false }   # b\n  \
             home: { enabled: false }\n  tour: { settings: { a: 1 }, enabled: false }\n  assistant:\n    \
             enabled: false\n    settings: { model: opus }\n  mockup:\n    settings: {}\n    \
             enabled: false\n  graph: { enabled: false }\n"
        );
        // Switching on a plugin that has no entry writes nothing.
        assert_eq!(set_enabled("agent: {}\n", "board", true), "agent: {}\n");
        // An entry or a `plugins:` without a value is filled in.
        assert_eq!(
            set_enabled("plugins:\n  board:\ntheme: x\n", "board", false),
            "plugins:\n  board: { enabled: false }\ntheme: x\n"
        );
        assert_eq!(
            set_enabled("plugins:\ntheme: x\n", "board", false),
            "plugins:\n  board: { enabled: false }\ntheme: x\n"
        );
    }

    #[test]
    fn switching_back_on_removes_enabled_and_prunes_empty_entries() {
        let text = "# mine\nagent:\n  engine: claude\nplugins:\n  \
                    board: { enabled: false }   # b\n  \
                    tour: { enabled: false, settings: { a: 1 } }\n  \
                    labels: { settings: { x: 1 }, enabled: false }   # l\n  \
                    assistant:\n    enabled: false\n    settings: { model: opus }\n  \
                    solo:\n    enabled: false\n";
        let text = set_enabled(text, "board", true);
        let text = set_enabled(&text, "tour", true);
        let text = set_enabled(&text, "labels", true);
        let text = set_enabled(&text, "assistant", true);
        let text = set_enabled(&text, "solo", true);
        assert_eq!(
            text,
            "# mine\nagent:\n  engine: claude\nplugins:\n  \
             tour: { settings: { a: 1 } }\n  \
             labels: { settings: { x: 1 }}   # l\n  \
             assistant:\n    settings: { model: opus }\n"
        );
        // Removing the last disabled plugin prunes `plugins:` too, and what is left of the
        // file is its comments.
        assert_eq!(
            set_enabled("plugins:\n  timeline: { enabled: false }\n", "timeline", true),
            ""
        );
        assert_eq!(
            set_enabled(
                "# mine\n\nplugins:\n  timeline: { enabled: false }\n# end\n",
                "timeline",
                true
            ),
            "# mine\n\n# end\n"
        );
        assert_eq!(
            set_enabled(
                "agent:\n  model: sonnet\nplugins:\n  timeline:\n    enabled: false\n",
                "timeline",
                true
            ),
            "agent:\n  model: sonnet\n"
        );
    }

    #[test]
    fn a_setting_named_enabled_in_block_style_is_never_touched() {
        let nested = "plugins:\n  mytool:\n    settings:\n      enabled: false   # mine\n";
        // Nothing switches the plugin off here, so switching it on changes nothing.
        assert_eq!(set_enabled(nested, "mytool", true), nested);
        let off = set_enabled(nested, "mytool", false);
        assert_eq!(
            off,
            "plugins:\n  mytool:\n    settings:\n      enabled: false   # mine\n    \
             enabled: false\n"
        );
        assert_eq!(set_enabled(&off, "mytool", true), nested);
        // The plugin's own `enabled` above its settings.
        assert_eq!(
            set_enabled(
                "plugins:\n  mytool:\n    enabled: false\n    settings:\n      enabled: true\n",
                "mytool",
                true
            ),
            "plugins:\n  mytool:\n    settings:\n      enabled: true\n"
        );
        assert_eq!(
            set_enabled(
                "plugins:\n  mytool:\n    enabled: true\n    settings:\n      enabled: true\n",
                "mytool",
                false
            ),
            "plugins:\n  mytool:\n    enabled: false\n    settings:\n      enabled: true\n"
        );
    }

    #[test]
    fn a_setting_named_enabled_in_flow_style_is_never_touched() {
        let nested = "plugins:\n  mytool: { settings: { enabled: true } }   # mine\n";
        assert_eq!(set_enabled(nested, "mytool", true), nested);
        let off = set_enabled(nested, "mytool", false);
        assert_eq!(
            off,
            "plugins:\n  mytool: { settings: { enabled: true }, enabled: false }   # mine\n"
        );
        assert_eq!(
            set_enabled(&off, "mytool", true),
            "plugins:\n  mytool: { settings: { enabled: true }}   # mine\n"
        );
        // The plugin's own `enabled` before its settings.
        assert_eq!(
            set_enabled(
                "plugins:\n  mytool: { enabled: false, settings: { enabled: false } }\n",
                "mytool",
                true
            ),
            "plugins:\n  mytool: { settings: { enabled: false } }\n"
        );
        assert_eq!(
            set_enabled(
                "plugins:\n  mytool: { enabled: true, settings: { enabled: true } }\n",
                "mytool",
                false
            ),
            "plugins:\n  mytool: { enabled: false, settings: { enabled: true } }\n"
        );
    }

    #[test]
    fn a_flow_style_plugins_is_switched_off_in_place() {
        let text = "# mine\nplugins: { timeline: { enabled: false } }   # p\ntheme: x\n";
        assert_eq!(
            set_enabled(text, "board", false),
            "# mine\nplugins: { timeline: { enabled: false }, board: { enabled: false } }   # p\n\
             theme: x\n"
        );
        assert_eq!(
            set_enabled(
                "plugins: { timeline: { enabled: true, settings: { window: 2h } } }\n",
                "timeline",
                false
            ),
            "plugins: { timeline: { enabled: false, settings: { window: 2h } } }\n"
        );
        assert_eq!(
            set_enabled("plugins: {}\ntheme: x\n", "board", false),
            "plugins:\n  board: { enabled: false }\ntheme: x\n"
        );
    }

    #[test]
    fn a_flow_style_plugins_is_switched_on_and_pruned() {
        assert_eq!(
            set_enabled(
                "# mine\nplugins: { timeline: { enabled: false }, board: { enabled: false } }   # p\n",
                "timeline",
                true
            ),
            "# mine\nplugins: { board: { enabled: false } }   # p\n"
        );
        assert_eq!(
            set_enabled(
                "plugins: { timeline: { enabled: false, settings: { window: 2h } } }\n",
                "timeline",
                true
            ),
            "plugins: { timeline: { settings: { window: 2h } } }\n"
        );
        // The last plugin switched back on takes `plugins:` with it.
        assert_eq!(
            set_enabled(
                "# mine\nplugins: { timeline: { enabled: false } }\ntheme: x\n",
                "timeline",
                true
            ),
            "# mine\ntheme: x\n"
        );
        assert_eq!(
            set_enabled(
                "plugins: { timeline: { enabled: false } }\n",
                "timeline",
                true
            ),
            ""
        );
    }
}
