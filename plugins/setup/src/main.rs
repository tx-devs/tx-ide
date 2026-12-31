//! `tx setup`: which of the shipped plugins an install takes. It resolves a preset, a list or
//! the wizard's ticks against a directory of bundles, records the result in
//! `<data>/shipped/.selection` for `tx update` to lay out, and prints the result for the
//! installer. It writes nothing under the config directory: `config.yaml` is the user's, and the
//! defaults (the core's own, and the `settings` of each plugin's manifest) are read where they
//! ship.
//!
//! The program opens no core: it only resolves the directories, as every program of tx does.
//! So `tx-setup …` run from a build and `tx setup …` are the same command line.

mod presets;
mod wizard;

use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tx_core::config::SHIPPED_PLUGINS_DIR;
use tx_core::host::args::{Global, parse_global};
use tx_core::host::bundle::Selection;
use tx_core::host::user_config::{self, Config};

use presets::{Bundles, FULL, PRESETS_DIR, Preset, Presets};

/// What every shipped program answers by exiting 0 at once: `tx update` runs it after
/// installing a copy.
const PROBE: &str = "--tx-probe";
/// The plugin a `remotes:` entry in `config.yaml` asks for.
const REMOTE: &str = "remote";
const USAGE: &str =
    "usage: tx setup --bundles DIR [--preset NAME | --plugins a,b,c | --upgrade] [--list]";

/// Where the selection comes from.
#[derive(Debug, PartialEq, Eq)]
enum Mode {
    /// The wizard on a terminal, else `full`.
    Ask,
    Preset(String),
    Plugins(Vec<String>),
    Upgrade,
}

#[derive(Debug, PartialEq, Eq)]
struct Arguments {
    global: Global,
    bundles: PathBuf,
    mode: Mode,
    list: bool,
}

/// Why the run stopped, as printed after `tx setup: `.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// Exit 2.
    Usage(String),
    /// Exit 1.
    Failed(String),
}

fn failed(error: impl std::fmt::Display) -> Failure {
    Failure::Failed(error.to_string())
}

fn parse(arguments: &[String]) -> Result<Arguments, Failure> {
    let usage = |message: String| Failure::Usage(format!("{message}\n{USAGE}"));
    let (global, first) = parse_global(arguments).map_err(|error| usage(error.to_string()))?;
    let mut bundles = None;
    let mut mode = Mode::Ask;
    let mut list = false;
    let mut words = arguments[first..].iter();
    while let Some(flag) = words.next() {
        let mut value = || {
            words
                .next()
                .ok_or_else(|| usage(format!("{flag} needs a value")))
        };
        let chosen = match flag.as_str() {
            "--bundles" => {
                bundles = Some(PathBuf::from(value()?));
                continue;
            }
            "--list" => {
                list = true;
                continue;
            }
            "--preset" => Mode::Preset(value()?.clone()),
            "--plugins" => {
                let ids: Vec<String> = value()?
                    .split(',')
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect();
                if ids.is_empty() {
                    return Err(usage("--plugins needs at least one id".to_owned()));
                }
                Mode::Plugins(ids)
            }
            "--upgrade" => Mode::Upgrade,
            _ => return Err(usage(format!("unexpected argument {flag:?}"))),
        };
        if mode != Mode::Ask {
            return Err(usage(
                "--preset, --plugins and --upgrade exclude each other".to_owned(),
            ));
        }
        mode = chosen;
    }
    let bundles = bundles.ok_or_else(|| usage("--bundles DIR is required".to_owned()))?;
    Ok(Arguments {
        global,
        bundles,
        mode,
        list,
    })
}

/// What was chosen.
struct Choice {
    selection: Selection,
    link_dotfiles: bool,
}

impl Choice {
    fn of(preset: Option<&str>, plugins: BTreeSet<String>) -> Self {
        Self {
            selection: Selection {
                preset: preset.map(str::to_owned),
                plugins: plugins.into_iter().collect(),
            },
            link_dotfiles: false,
        }
    }
}

fn note(message: &str) {
    eprintln!("tx setup: {message}");
}

/// Whether `config.yaml` asks for `remote`: it names a host under `remotes:` and does not turn
/// the plugin off. Leaving `remote` out of its `plugins:` is no choice against it.
fn wants_remote(file: &Config) -> bool {
    !file.remotes.is_empty()
        && user_config::entries(&file.plugins)
            .get(REMOTE)
            .is_none_or(|entry| entry.enabled)
}

/// What `preset` selects of `bundles`. When `config.yaml` wants `remote` and the preset neither
/// has nor excludes it, `remote` and what it requires come too, so someone with hosts keeps
/// them: the notes say so.
fn preset_plugins(
    preset: &Preset,
    bundles: &Bundles,
    remote: bool,
) -> Result<(BTreeSet<String>, Vec<String>), String> {
    let mut plugins = preset.resolve(bundles)?;
    let mut notes = Vec::new();
    if remote
        && bundles.manifests.contains_key(REMOTE)
        && !plugins.contains(REMOTE)
        && !preset.exclude.iter().any(|id| id == REMOTE)
    {
        plugins.insert(REMOTE.to_owned());
        notes.push(format!("{REMOTE} added: config.yaml names hosts under remotes:"));
        notes.extend(bundles.require(REMOTE, &mut plugins));
    }
    Ok((plugins, notes))
}

/// [`preset_plugins`] recorded under the preset's name, its notes said.
fn preset_selection(
    name: &str,
    presets: &Presets,
    bundles: &Bundles,
    remote: bool,
) -> Result<Choice, String> {
    let (plugins, notes) = preset_plugins(presets.named(name)?, bundles, remote)?;
    for message in &notes {
        note(message);
    }
    Ok(Choice::of(Some(name), plugins))
}

/// What the preset `name` selects of `bundles`; a preset that selects no plugin is no choice.
fn preset_choice(
    name: &str,
    presets: &Presets,
    bundles: &Bundles,
    remote: bool,
) -> Result<Choice, String> {
    let choice = preset_selection(name, presets, bundles, remote)?;
    if choice.selection.plugins.is_empty() {
        return Err(format!(
            "preset {name:?} selects no plugin in {}",
            bundles.directory.display()
        ));
    }
    Ok(choice)
}

/// The wizard's choice; `None` when the person left it.
fn ask(bundles: &Bundles, presets: &Presets, remote: bool) -> Result<Option<Choice>, Failure> {
    // A preset that names a plugin without a bundle selects nothing here: it is not offered.
    let resolved: Vec<(String, BTreeSet<String>)> = presets
        .0
        .iter()
        .filter_map(|(name, preset)| {
            let (plugins, _) = preset_plugins(preset, bundles, remote).ok()?;
            Some((name.clone(), plugins))
        })
        .collect();
    let mut wizard = wizard::Wizard::new(bundles, &resolved, FULL, wizard::on_path);
    if !wizard::run(&mut wizard).map_err(failed)? {
        return Ok(None);
    }
    let mut choice = Choice::of(wizard.preset(), wizard.ticked.clone());
    choice.link_dotfiles = wizard.link_dotfiles;
    Ok(Some(choice))
}

/// What an upgrade selects: the recorded preset resolved again; a recorded list, or the list of
/// a preset that is gone or whose file does not read, as it is without what has no bundle any
/// more; and `full` for an
/// install that recorded nothing.
fn upgrade(
    shipped: &Path,
    recorded: Option<Selection>,
    bundles: &Bundles,
    presets: &Presets,
    remote: bool,
) -> Result<Choice, String> {
    let Some(recorded) = recorded else {
        return preset_selection(FULL, presets, bundles, remote);
    };
    if let Some(name) = &recorded.preset {
        if let Some(message) = presets.1.get(name) {
            // The user's file of that name does not read: the shipped preset is not its stand-in.
            note(&format!(
                "{message}: keeping the plugins of preset {name:?}"
            ));
        } else if presets.0.iter().any(|(known, _)| known == name) {
            return preset_selection(name, presets, bundles, remote);
        } else if name == "ide" && presets.0.iter().any(|(known, _)| known == "ui") {
            note("preset \"ide\" was renamed to \"ui\"");
            return preset_selection("ui", presets, bundles, remote);
        } else {
            // The user removed the preset's file: that never stops an upgrade.
            note(&format!(
                "preset {name:?} no longer exists: keeping its plugins"
            ));
        }
    }
    let mut kept = BTreeSet::new();
    for id in recorded.plugins {
        if bundles.manifests.contains_key(&id) {
            kept.insert(id);
        } else if id == "ide" && bundles.manifests.contains_key("ui") {
            note("ide was renamed to ui");
            kept.insert("ui".to_owned());
        } else {
            note(&format!(
                "{id} has no bundle in {}: dropped",
                bundles.directory.display()
            ));
        }
    }
    // Older explicit selections received Neovim through ide. Check the previous
    // bundle, including a dangling --link, so a later deliberate omission sticks.
    let entry = shipped.join("ide/nvim/plugin/tx.lua");
    if kept.contains("ui")
        && bundles.manifests.contains_key("nvim")
        && (entry.is_file() || entry.is_symlink())
        && kept.insert("nvim".to_owned())
    {
        note("ide's Neovim runtime moved to nvim: added");
    }
    Ok(Choice::of(None, kept))
}

fn run(arguments: &[String]) -> Result<ExitCode, Failure> {
    let arguments = parse(arguments)?;
    let config = tx_core::host::setup::core_config(&arguments.global).map_err(failed)?;
    let directories = &config.directories;
    let (bundles, skipped) = Bundles::read(&arguments.bundles)
        .map_err(|error| failed(format!("{}: {error}", arguments.bundles.display())))?;
    let presets_directory = directories.config.join(PRESETS_DIR);
    let presets = Presets::read(&presets_directory)
        .map_err(|error| failed(format!("{}: {error}", presets_directory.display())))?;
    for message in skipped.iter().chain(&presets.skipped()) {
        note(message);
    }
    let remote = wants_remote(
        &tx_core::host::setup::load_config(&arguments.global, &config).map_err(failed)?,
    );

    if arguments.list {
        let mut lines = Vec::new();
        for (name, preset) in &presets.0 {
            let (plugins, _) = preset_plugins(preset, &bundles, remote).map_err(Failure::Failed)?;
            let ids: Vec<String> = plugins.into_iter().collect();
            lines.push(format!("{name}\t{}", ids.join(" ")));
        }
        for line in lines {
            println!("{line}");
        }
        return Ok(ExitCode::SUCCESS);
    }

    let shipped = directories.data.join(SHIPPED_PLUGINS_DIR);
    let choice = match &arguments.mode {
        Mode::Preset(name) => preset_choice(name, &presets, &bundles, remote),
        Mode::Plugins(ids) => bundles.named(ids).map(|named| {
            let mut selected = named.clone();
            for id in &named {
                for message in bundles.require(id, &mut selected) {
                    note(&message);
                }
            }
            Choice::of(None, selected)
        }),
        Mode::Upgrade => {
            let recorded = Selection::read(&shipped).map_err(failed)?;
            upgrade(&shipped, recorded, &bundles, &presets, remote)
        }
        Mode::Ask if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() => {
            match ask(&bundles, &presets, remote)? {
                Some(choice) => Ok(choice),
                // Left: nothing is written.
                None => return Ok(ExitCode::FAILURE),
            }
        }
        Mode::Ask => preset_choice(FULL, &presets, &bundles, remote),
    }
    .map_err(Failure::Failed)?;

    choice.selection.write(&shipped).map_err(failed)?;
    for id in &choice.selection.plugins {
        println!("plugin\t{id}");
    }
    if choice.link_dotfiles {
        println!("option\tlink-dotfiles\ttrue");
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let arguments: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect()
    {
        Ok(arguments) => arguments,
        Err(bad) => {
            note(&format!("argument is not UTF-8: {bad:?}"));
            return ExitCode::from(2);
        }
    };
    if arguments == [PROBE] {
        return ExitCode::SUCCESS;
    }
    match run(&arguments) {
        Ok(code) => code,
        Err(Failure::Usage(message)) => {
            note(&message);
            ExitCode::from(2)
        }
        Err(Failure::Failed(message)) => {
            note(&message);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn the_flags_are_read_after_the_global_ones() {
        let arguments = parse(&words("--data-dir /d --bundles /b --plugins a,,b --list")).unwrap();
        assert_eq!(arguments.global.data_dir, Some(PathBuf::from("/d")));
        assert_eq!(arguments.bundles, PathBuf::from("/b"));
        assert_eq!(
            arguments.mode,
            Mode::Plugins(vec!["a".to_owned(), "b".to_owned()])
        );
        assert!(arguments.list);
        assert_eq!(parse(&words("--bundles /b")).unwrap().mode, Mode::Ask);
        assert_eq!(
            parse(&words("--upgrade --bundles /b")).unwrap().mode,
            Mode::Upgrade
        );
    }

    #[test]
    fn misuse_is_a_usage_error() {
        for (line, message) in [
            ("--list", "--bundles DIR is required"),
            ("--bundles", "--bundles needs a value"),
            ("--bundles /b --preset", "--preset needs a value"),
            (
                "--bundles /b --preset a --upgrade",
                "--preset, --plugins and --upgrade exclude each other",
            ),
            ("--bundles /b extra", "unexpected argument \"extra\""),
            (
                "--bundles /b --plugins ,",
                "--plugins needs at least one id",
            ),
        ] {
            assert_eq!(
                parse(&words(line)).unwrap_err(),
                Failure::Usage(format!("{message}\n{USAGE}")),
                "{line}"
            );
        }
    }
}
