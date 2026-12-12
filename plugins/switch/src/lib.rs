//! tx-core plugin `switch`: plugins on and off without editing `config.yaml` by hand.
//! `tx switch <id> on|off` writes `plugins.<id>.enabled` ([`edit`]) and runs `tx update`, which
//! publishes or retires the plugin's keys and files; `tx switch` alone picks in a list
//! ([`list`]), the popup of prefix+P. A config file that can't be written (a read-only config)
//! is an error that carries the lines to add by hand. Publishes `keys/switch.tmux`.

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
        let outcome = apply(core, io, &changes);
        if !argv.is_empty() {
            return outcome;
        }
        // The popup of prefix+P closes when this program exits, so what happened, a failure
        // included, stays on screen until Enter.
        let code = outcome.unwrap_or_else(|error| {
            let _ = writeln!(io.stdout, "tx switch: {error}");
            1
        });
        let _ = write!(io.stdout, "\nEnter closes ");
        let _ = io.stdout.flush();
        let _ = io.stdin.read(&mut [0]);
        Ok(code)
    }
}

/// Writes `changes` into the config file, then runs `tx update` and passes its output on.
fn apply(core: &TxCore, io: &mut VerbIo<'_>, changes: &[(String, bool)]) -> Result<i32, VerbError> {
    let path = tx_core::host::setup::config_file(&Global::default(), core.config());
    write_changes(&path, changes)
        .map_err(|error| failed(format!("{error}\n{}", by_hand(changes))))?;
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

/// What the user can do in the config file by hand when tx could not write `changes` there:
/// the YAML that switches a plugin off, as [`edit::set_enabled`] writes it into an empty file,
/// and the line to delete for one switched on.
fn by_hand(changes: &[(String, bool)]) -> String {
    let mut lines = Vec::new();
    let off = changes
        .iter()
        .filter(|(_, enabled)| !enabled)
        .fold(String::new(), |text, (id, _)| {
            edit::set_enabled(&text, id, false).expect("YAML that tx wrote")
        });
    if !off.is_empty() {
        lines.push("to switch by hand, add to that file:".to_owned());
        lines.push(off.trim_end().to_owned());
    }
    for (id, _) in changes.iter().filter(|(_, enabled)| *enabled) {
        lines.push(format!(
            "to switch {id} on by hand, delete `enabled: false` under plugins.{id} in that file"
        ));
    }
    lines.push("then run `tx update`".to_owned());
    lines.join("\n")
}

/// Switches `changes` in the config file at `path`, which is left as it was unless the new
/// text reads back with every one of them.
fn write_changes(path: &Path, changes: &[(String, bool)]) -> Result<(), VerbError> {
    let at_path = |error: &dyn std::fmt::Display| failed(format!("{}: {error}", path.display()));
    let mut text = match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        read => read.map_err(|error| at_path(&error))?,
    };
    // A config that does not read is the user's to mend: the edit below counts on its shape.
    tx_core::host::user_config::parse(&text, path).map_err(failed)?;
    for (id, enabled) in changes {
        text = edit::set_enabled(&text, id, *enabled).map_err(|error| at_path(&error))?;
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
    replace(path, &text).map_err(|error| at_path(&error))
}

/// The new text lands by a rename next to the real file (a symlinked `config.yaml` keeps its
/// link), with the old file's permissions, so a crash never leaves half a file. A file the user
/// made read-only is refused as a write into it would be: the rename alone would replace it.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let permissions = match std::fs::OpenOptions::new().append(true).open(&target) {
        Ok(file) => Some(file.metadata()?.permissions()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let temporary = target.with_file_name(format!(
        ".{}.{}.tmp",
        target
            .file_name()
            .expect("a config file has a name")
            .to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&temporary, text)?;
    let landed = permissions
        .map_or(Ok(()), |permissions| {
            std::fs::set_permissions(&temporary, permissions)
        })
        .and_then(|()| std::fs::rename(&temporary, &target));
    if landed.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    landed
}

#[cfg(test)]
mod tests {
    use super::{by_hand, write_changes};

    #[test]
    fn by_hand_names_the_lines_to_add_and_to_delete() {
        assert_eq!(
            by_hand(&[
                ("board".to_owned(), false),
                ("graph".to_owned(), true),
                ("tune".to_owned(), false),
            ]),
            "to switch by hand, add to that file:\n\
             plugins:\n  board: { enabled: false }\n  tune: { enabled: false }\n\
             to switch graph on by hand, delete `enabled: false` under plugins.graph in that file\n\
             then run `tx update`"
        );
        assert_eq!(
            by_hand(&[("graph".to_owned(), true)]),
            "to switch graph on by hand, delete `enabled: false` under plugins.graph in that file\n\
             then run `tx update`"
        );
    }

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

    #[test]
    fn a_setting_named_enabled_survives_a_switch_off_and_on() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        let text = "plugins:\n  timeline:\n    settings:\n      enabled: false\n";
        std::fs::write(&path, text).unwrap();
        write_changes(&path, &[("timeline".to_owned(), true)]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        write_changes(&path, &[("timeline".to_owned(), false)]).unwrap();
        write_changes(&path, &[("timeline".to_owned(), true)]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn a_flow_style_plugins_is_switched_in_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        std::fs::write(&path, "plugins: { timeline: { enabled: false } }   # p\n").unwrap();
        write_changes(
            &path,
            &[("board".to_owned(), false), ("timeline".to_owned(), true)],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "plugins: { board: { enabled: false } }   # p\n"
        );
    }

    #[test]
    fn a_config_that_does_not_read_is_left_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        std::fs::write(&path, "plugins: [timeline]\n").unwrap();
        let error = write_changes(&path, &[("timeline".to_owned(), false)]).unwrap_err();
        assert!(error.to_string().contains("plugins"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "plugins: [timeline]\n"
        );
    }

    /// The names in `directory`, sorted.
    fn names(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_read_only_config_is_an_error_and_is_left_as_it_was() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &std::path::Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        std::fs::write(&path, "theme: { name: terminal }\n").unwrap();
        let denied = format!("{}: Permission denied (os error 13)", path.display());
        // A read-only file in a directory that can be written: a rename alone would go through.
        mode(&path, 0o444);
        let error = write_changes(&path, &[("timeline".to_owned(), false)]).unwrap_err();
        assert_eq!(error.to_string(), denied);
        // A read-only directory, as a config linked into a read-only store is.
        mode(&path, 0o644);
        mode(directory.path(), 0o555);
        let error = write_changes(&path, &[("timeline".to_owned(), false)]).unwrap_err();
        mode(directory.path(), 0o755);
        assert_eq!(error.to_string(), denied);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "theme: { name: terminal }\n"
        );
        assert_eq!(names(directory.path()), ["config.yaml"]);
    }

    #[test]
    fn the_new_text_lands_by_a_rename_that_keeps_a_link_and_the_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("dotfiles/config.yaml");
        let path = directory.path().join("config/config.yaml");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&real, "# mine\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        write_changes(&path, &[("timeline".to_owned(), false)]).unwrap();
        assert_eq!(std::fs::read_link(&path).unwrap(), real);
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            "# mine\nplugins:\n  timeline: { enabled: false }\n"
        );
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(names(real.parent().unwrap()), ["config.yaml"]);
        assert_eq!(names(path.parent().unwrap()), ["config.yaml"]);
    }
}
