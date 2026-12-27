//! `tx setup --check`: the programs the active plugins run and `PATH` does not have, what does
//! not work without each, and the offer to install them.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Write};
use std::process::Command;

/// The first tmux whose control clients neither stall nor crash the server under tx's load.
const TMUX_WANTED: (u32, u32) = (3, 8);
const TMUX_HOW: &str = "https://github.com/tmux/tmux/wiki/Installing";

/// What an active plugin runs.
pub struct Needs {
    pub plugin: String,
    pub programs: Vec<String>,
    /// Whether the plugin is an engine: one engine whose programs are all there is enough.
    pub engine: bool,
}

/// One thing to install, or to upgrade.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    /// What is wrong and what does not work because of it.
    pub text: String,
    /// Shell commands of which any one puts it right; none where tx knows no command.
    pub commands: Vec<String>,
}

/// The package managers a command can be given for, in the order they are preferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packager {
    Brew,
    Apt,
    Dnf,
    Pacman,
}

impl Packager {
    pub fn found(on_path: impl Fn(&str) -> bool) -> Option<Self> {
        [
            ("brew", Self::Brew),
            ("apt-get", Self::Apt),
            ("dnf", Self::Dnf),
            ("pacman", Self::Pacman),
        ]
        .into_iter()
        .find_map(|(program, packager)| on_path(program).then_some(packager))
    }

    /// The command that installs `program`; `None` where the package is known to be too old for
    /// tx.
    fn install(self, program: &str) -> Option<String> {
        if matches!(self, Self::Apt | Self::Dnf) && matches!(program, "nvim" | "tmux") {
            return None;
        }
        let package = match (self, program) {
            (_, "nvim") => "neovim",
            (Self::Apt, "ssh") => "openssh-client",
            (Self::Dnf, "ssh") => "openssh-clients",
            (_, "ssh") => "openssh",
            (Self::Pacman, "gh") => "github-cli",
            (Self::Pacman, "python3") => "python",
            (_, program) => program,
        };
        Some(match self {
            Self::Brew => format!("brew install {package}"),
            Self::Apt => format!("sudo apt-get install -y {package}"),
            Self::Dnf => format!("sudo dnf install -y {package}"),
            Self::Pacman => format!("sudo pacman -S --noconfirm {package}"),
        })
    }
}

/// The makers' own installers of the engines' CLIs.
fn engine_command(program: &str, packager: Option<Packager>) -> Option<String> {
    match (program, packager) {
        ("claude", _) => Some("curl -fsSL https://claude.ai/install.sh | bash".to_owned()),
        ("codex", Some(Packager::Brew)) => Some("brew install --cask codex".to_owned()),
        ("codex", _) => Some("npm install -g @openai/codex".to_owned()),
        _ => None,
    }
}

/// Where to read how to install a program whose packages can be too old.
fn how(program: &str) -> Option<&'static str> {
    match program {
        "tmux" => Some(TMUX_HOW),
        "nvim" => Some("https://github.com/neovim/neovim/blob/master/INSTALL.md"),
        _ => None,
    }
}

/// What to install for `active`; the engine comes first, because no agent starts without one.
/// `tmux_version` is what `tmux -V` printed.
pub fn findings(
    active: &[Needs],
    on_path: impl Fn(&str) -> bool,
    tmux_version: Option<&str>,
    packager: Option<Packager>,
) -> Vec<Finding> {
    let (engines, others): (Vec<&Needs>, Vec<&Needs>) =
        active.iter().partition(|needs| needs.engine);
    let missing = |needs: &[&Needs]| {
        let mut users: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for needs in needs {
            for program in needs.programs.iter().filter(|program| !on_path(program)) {
                users
                    .entry(program.clone())
                    .or_default()
                    .push(needs.plugin.clone());
            }
        }
        users
    };

    // A command that starts with a program this machine lacks can only fail.
    let runnable = |command: &String| command.split(' ').next().is_some_and(&on_path);

    let mut findings = Vec::new();
    let mut engine_programs = BTreeSet::new();
    let installed = |engine: &&Needs| engine.programs.iter().all(|program| on_path(program));
    if !engines.iter().any(installed) {
        // An engine's CLI is the first program it names; the others are its helpers.
        let clis = engines.iter().filter_map(|engine| engine.programs.first());
        engine_programs = clis.filter(|program| !on_path(program)).collect();
        let names: Vec<&str> = engine_programs.iter().map(|name| name.as_str()).collect();
        findings.push(Finding {
            text: match names[..] {
                [] => "no engine plugin is active, so no agent can start".to_owned(),
                _ => format!(
                    "no engine is installed, so no agent can start. One is enough: {}",
                    names.join(", ")
                ),
            },
            commands: names
                .iter()
                .filter_map(|program| engine_command(program, packager))
                .filter(runnable)
                .collect(),
        });
    }
    for (program, plugins) in missing(&others) {
        if engine_programs.contains(&program) {
            continue;
        }
        let command = engine_command(&program, packager)
            .or_else(|| packager.and_then(|packager| packager.install(&program)))
            .filter(runnable);
        let how = match command {
            None => how(&program).map_or(String::new(), |how| format!(". {how}")),
            Some(_) => String::new(),
        };
        findings.push(Finding {
            text: format!(
                "{program} is missing. Without it: {}{how}",
                plugins.join(", ")
            ),
            commands: command.into_iter().collect(),
        });
    }
    if let Some(version) = tmux_version
        && tmux_number(version).is_some_and(|number| number < TMUX_WANTED)
    {
        findings.push(Finding {
            text: format!(
                "{version} is too old: before 3.8 its server can crash under tx. {TMUX_HOW}"
            ),
            commands: match packager {
                Some(Packager::Brew) => vec!["brew upgrade tmux".to_owned()],
                _ => Vec::new(),
            },
        });
    }
    findings
}

/// Asks before each command of `finding`, until one that was run succeeds.
pub fn offer(
    finding: &Finding,
    answers: &mut impl BufRead,
    out: &mut impl Write,
    mut run: impl FnMut(&str) -> io::Result<bool>,
) -> io::Result<()> {
    for command in &finding.commands {
        write!(out, "  Run `{command}` now? [y/N] ")?;
        out.flush()?;
        let mut answer = String::new();
        answers.read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            continue;
        }
        if run(command)? {
            return Ok(());
        }
        writeln!(out, "  `{command}` failed")?;
    }
    Ok(())
}

/// Runs `command` on this terminal; whether every part of it succeeded.
pub fn run(command: &str) -> io::Result<bool> {
    let status = Command::new("bash")
        .args(["-o", "pipefail", "-c", command])
        .status()?;
    Ok(status.success())
}

/// `(3, 8)` of `tmux 3.8a` and `tmux next-3.8`; `None` for a build that names no release
/// (`tmux master`).
fn tmux_number(version: &str) -> Option<(u32, u32)> {
    let number = version.strip_prefix("tmux ")?;
    let (major, minor) = number
        .strip_prefix("next-")
        .unwrap_or(number)
        .split_once('.')?;
    let digits = minor
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(minor.len());
    Some((major.parse().ok()?, minor[..digits].parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn needs(plugin: &str, programs: &[&str], engine: bool) -> Needs {
        Needs {
            plugin: plugin.to_owned(),
            programs: programs.iter().map(|&program| program.to_owned()).collect(),
            engine,
        }
    }

    fn active() -> Vec<Needs> {
        vec![
            needs("artifacts", &["git", "nvim"], false),
            needs("assistant", &["claude"], false),
            needs("engine-claude", &["claude"], true),
            needs("engine-codex", &["codex"], true),
            needs("engine-neywa", &["claude", "curl"], true),
            needs("spawn", &["nvim"], false),
        ]
    }

    /// The findings on a machine that has `programs`.
    fn found(programs: &[&str], tmux: &str, packager: Option<Packager>) -> Vec<Finding> {
        let tools = ["brew", "curl", "sudo"];
        let on_path = |program: &str| programs.contains(&program) || tools.contains(&program);
        findings(&active(), on_path, Some(tmux), packager)
    }

    fn finding(text: &str, commands: &[&str]) -> Finding {
        Finding {
            text: text.to_owned(),
            commands: commands.iter().map(|&command| command.to_owned()).collect(),
        }
    }

    #[test]
    fn a_missing_program_is_named_once_with_what_needs_it_and_its_command() {
        assert_eq!(
            found(&["claude", "git"], "tmux 3.8a", Some(Packager::Brew)),
            [finding(
                "nvim is missing. Without it: artifacts, spawn",
                &["brew install neovim"]
            )]
        );
        assert_eq!(
            found(&["claude", "git"], "tmux 3.8a", None)[0].commands,
            [""; 0]
        );
    }

    #[test]
    fn one_engine_is_enough() {
        let programs = ["codex", "git", "nvim"];
        // The assistant runs claude itself.
        assert_eq!(
            found(&programs, "tmux 3.8", None),
            [finding(
                "claude is missing. Without it: assistant",
                &["curl -fsSL https://claude.ai/install.sh | bash"]
            )]
        );
        assert_eq!(found(&["claude", "git", "nvim"], "tmux 3.8", None), []);
    }

    #[test]
    fn without_an_engine_it_says_that_no_agent_can_start_and_offers_each() {
        assert_eq!(
            found(&["git", "nvim"], "tmux 3.8", Some(Packager::Brew)),
            [finding(
                "no engine is installed, so no agent can start. One is enough: claude, codex",
                &[
                    "curl -fsSL https://claude.ai/install.sh | bash",
                    "brew install --cask codex"
                ]
            )]
        );
    }

    #[test]
    fn an_engines_helper_is_no_engine_and_no_command_needs_a_missing_program() {
        let git_only = |program: &str| program == "git";
        let findings = findings(&active(), git_only, None, None);
        assert_eq!(
            findings[0],
            finding(
                "no engine is installed, so no agent can start. One is enough: claude, codex",
                &[]
            )
        );
    }

    #[test]
    fn a_package_that_is_too_old_is_not_offered() {
        let programs = ["claude", "git"];
        assert_eq!(
            found(&programs, "tmux 3.8", Some(Packager::Apt)),
            [finding(
                "nvim is missing. Without it: artifacts, spawn. \
                 https://github.com/neovim/neovim/blob/master/INSTALL.md",
                &[]
            )]
        );
    }

    #[test]
    fn without_an_engine_plugin_it_names_no_program() {
        let active = [needs("artifacts", &["git"], false)];
        assert_eq!(
            findings(&active, |_| true, None, None),
            [finding(
                "no engine plugin is active, so no agent can start",
                &[]
            )]
        );
    }

    /// What a download piped into a shell needs: the shell alone would succeed on nothing.
    #[test]
    fn a_command_whose_download_fails_has_failed() {
        assert!(run("true | true").unwrap());
        assert!(!run("false | true").unwrap());
    }

    #[test]
    fn a_tmux_older_than_3_8_is_reported() {
        let programs = ["claude", "git", "nvim"];
        for version in ["tmux 3.7b", "tmux 2.9", "tmux next-3.7"] {
            let findings = found(&programs, version, Some(Packager::Brew));
            assert!(findings[0].text.starts_with(version), "{findings:?}");
            assert_eq!(findings[0].commands, ["brew upgrade tmux"]);
            // A distribution's own package is what is too old.
            assert_eq!(
                found(&programs, version, Some(Packager::Apt))[0].commands,
                [""; 0]
            );
        }
        for version in ["tmux 3.8", "tmux 3.10", "tmux next-3.9", "tmux master"] {
            assert_eq!(found(&programs, version, None), [], "{version}");
        }
    }

    /// The commands run for `answers`, of which those in `failing` fail.
    fn accepted(answers: &str, failing: &[&str]) -> Vec<String> {
        let mut ran = Vec::new();
        let finding = finding("two ways", &["first", "second"]);
        offer(
            &finding,
            &mut answers.as_bytes(),
            &mut Vec::new(),
            |command| {
                ran.push(command.to_owned());
                Ok(!failing.contains(&command))
            },
        )
        .unwrap();
        ran
    }

    #[test]
    fn nothing_runs_without_a_yes() {
        for answers in ["", "\n\n", "n\nno\n", "maybe\n"] {
            assert_eq!(accepted(answers, &[]), [""; 0], "{answers:?}");
        }
        assert_eq!(accepted("y\ny\n", &[]), ["first"]);
        assert_eq!(accepted("n\ny\n", &[]), ["second"]);
        assert_eq!(accepted("y\ny\n", &["first"]), ["first", "second"]);
    }
}
