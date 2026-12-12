//! tx-core plugin `switch`: plugins on and off without editing `config.yaml` by hand.
//! `tx switch <id> on|off` writes `plugins.<id>.enabled` ([`edit`]) and runs `tx update`, which
//! publishes or retires the plugin's keys and files; `tx switch` alone picks in a list
//! ([`list`]), the popup of prefix+P. Publishes `keys/switch.tmux`.

pub mod edit;
pub mod list;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tx_core::host::args::Global;
use tx_core::{Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

pub const PLUGIN_ID: &str = "switch";

#[derive(Clone, Copy, Debug, Default)]
pub struct SwitchPlugin;

impl Plugin for SwitchPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        r.verb(Arc::new(Switch));
        Ok(())
    }
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

pub struct Switch;

impl Verb for Switch {
    fn name(&self) -> &'static str {
        "switch"
    }

    fn usage(&self) -> &'static str {
        "switch [<id> on|off]   switch a plugin in config.yaml, then tx update; no arguments: pick in a list (prefix+P)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let mut plugins = core.plugin_status().to_vec();
        plugins.sort_by(|left, right| left.0.cmp(&right.0));
        let changes = match argv {
            [] => {
                let index = tx_core::plugin::Index::read(core.config(), tx_core::VERSION);
                let user_plugins = index.user_plugin_ids();
                let items: Vec<list::Item> = plugins
                    .iter()
                    .map(|(id, status)| list::Item {
                        id: id.clone(),
                        status: status.clone(),
                        user: user_plugins.contains(id.as_str()),
                    })
                    .collect();
                let changes = list::run(&items).map_err(failed)?;
                if changes.is_empty() {
                    return Ok(0);
                }
                changes
            }
            [id, state] if matches!(state.as_str(), "on" | "off") => {
                if !plugins.iter().any(|(known, _)| known == id) {
                    let _ = writeln!(io.stderr, "tx switch: no plugin named {id:?}");
                    return Ok(1);
                }
                vec![(id.clone(), state == "on")]
            }
            _ => {
                let _ = writeln!(io.stderr, "usage: tx switch [<id> on|off]");
                return Ok(2);
            }
        };
        let code = apply(core, io, &changes)?;
        if argv.is_empty() {
            let _ = write!(io.stdout, "\nEnter closes ");
            let _ = io.stdout.flush();
            let _ = io.stdin.read(&mut [0]);
        }
        Ok(code)
    }
}

/// Writes `changes` into the config file, then runs `tx update` and passes its output on.
fn apply(core: &TxCore, io: &mut VerbIo<'_>, changes: &[(String, bool)]) -> Result<i32, VerbError> {
    let path = tx_core::host::setup::config_file(&Global::default(), core.config());
    write_changes(&path, changes)?;
    for (id, enabled) in changes {
        let _ = writeln!(io.stdout, "{id}: {}", if *enabled { "on" } else { "off" });
    }
    let output = std::process::Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .arg("update")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| failed(format!("tx update: {error}")))?;
    let _ = io.stdout.write_all(&output.stdout);
    let _ = io.stdout.write_all(&output.stderr);
    Ok(output.status.code().unwrap_or(1))
}

fn write_changes(path: &Path, changes: &[(String, bool)]) -> Result<(), VerbError> {
    let mut text = match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        read => read.map_err(|error| failed(format!("{}: {error}", path.display())))?,
    };
    for (id, enabled) in changes {
        text = edit::set_enabled(&text, id, *enabled);
    }
    let entries = tx_core::host::user_config::entries(
        &tx_core::host::user_config::parse(&text, path)
            .map_err(failed)?
            .plugins,
    );
    if let Some((id, _)) = changes.iter().find(|(id, enabled)| {
        entries.get(id).is_none_or(|entry| entry.enabled) != *enabled
    }) {
        return Err(failed(format!(
            "{}: could not switch {id}; edit it by hand",
            path.display()
        )));
    }
    let directory = path.parent().expect("a config file has a directory");
    std::fs::create_dir_all(directory)
        .map_err(|error| failed(format!("{}: {error}", directory.display())))?;
    std::fs::write(path, text).map_err(|error| failed(format!("{}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::write_changes;

    #[test]
    fn switching_creates_a_missing_config_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing/config.yaml");
        write_changes(&path, &[("timeline".to_owned(), false)]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "plugins:\n  timeline: { enabled: false }\n"
        );
        write_changes(&path, &[("timeline".to_owned(), true)]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }
}
