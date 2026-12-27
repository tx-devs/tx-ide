//! `packaging/install.sh`, the one-line installer, against a release made of stand-ins: scripts
//! that note how they were called in `$HOME/calls`. The real programs go through it in
//! `packaging/smoke-test.sh`, on every platform of a release.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const SYSTEM_PATH: &str = "/usr/bin:/bin";

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/install.sh")
}

fn write_program(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn run(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// A home, a release to install into it, and a `PATH` with nothing of the machine's own tx.
struct Machine {
    directory: tempfile::TempDir,
}

struct Outcome {
    succeeded: bool,
    printed: String,
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            directory: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(machine.home()).unwrap();
        machine.release("1.0.0");
        machine
    }

    fn home(&self) -> PathBuf {
        self.directory.path().join("home")
    }

    fn installed(&self, program: &str) -> PathBuf {
        self.home().join(".local/bin").join(program)
    }

    fn archive(&self) -> PathBuf {
        let architecture = std::env::consts::ARCH;
        let system = match std::env::consts::OS {
            "macos" => "apple-darwin",
            _ => "unknown-linux-gnu",
        };
        self.directory
            .path()
            .join(format!("release/tx-ide-{architecture}-{system}.tar.xz"))
    }

    /// Publishes `version`, replacing the release before it.
    fn release(&self, version: &str) {
        let tree = self.directory.path().join("tree");
        for program in ["tx", "txi", "tx-harness", "tx-setup"] {
            let body = format!(
                "[ \"$1\" = --version ] && echo \"tx {version}\" && exit\n\
                 echo \"{version} {program} $*\" >>\"$HOME/calls\""
            );
            write_program(&tree.join("tx-ide/bin").join(program), &body);
        }
        std::fs::create_dir_all(tree.join("tx-ide/plugins")).unwrap();
        let archive = self.archive();
        let release = archive.parent().unwrap();
        std::fs::create_dir_all(release).unwrap();
        run(Command::new("tar")
            .arg("-C")
            .arg(&tree)
            .arg("-cJf")
            .arg(&archive)
            .arg("tx-ide"));
        let name = archive.file_name().unwrap();
        let checksum = run(Command::new("shasum")
            .args(["-a", "256"])
            .arg(name)
            .current_dir(release));
        std::fs::write(format!("{}.sha256", archive.display()), checksum).unwrap();
    }

    /// An install that has to stop without having installed anything; what it printed.
    fn refuses(&self, path: &str) -> String {
        let outcome = self.install_with_path(path);
        assert!(!outcome.succeeded, "{}", outcome.printed);
        assert!(!self.installed("tx").exists(), "{}", outcome.printed);
        assert_eq!(self.calls(), "", "{}", outcome.printed);
        outcome.printed
    }

    fn install_with_path(&self, path: &str) -> Outcome {
        let output = Command::new("sh")
            .arg(script())
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", path)
            .env(
                "TX_RELEASE_URL",
                format!("file://{}", self.archive().parent().unwrap().display()),
            )
            .output()
            .unwrap();
        Outcome {
            succeeded: output.status.success(),
            printed: String::from_utf8([output.stdout, output.stderr].concat()).unwrap(),
        }
    }

    /// The programs the installer started, one per line: version, name and arguments.
    fn calls(&self) -> String {
        std::fs::read_to_string(self.home().join("calls")).unwrap_or_default()
    }

    /// An install that has to succeed; what it printed.
    fn installs(&self) -> String {
        let outcome = self.install_with_path(SYSTEM_PATH);
        assert!(outcome.succeeded, "{}", outcome.printed);
        outcome.printed
    }
}

#[test]
fn a_fresh_install_puts_three_programs_in_place_and_lays_out_the_plugins() {
    let machine = Machine::new();
    let printed = machine.installs();

    for program in ["tx", "txi", "tx-harness"] {
        assert!(machine.installed(program).is_file(), "{program}");
    }
    assert!(
        !machine.installed("tx-setup").exists(),
        "a plugin's program"
    );
    let calls = machine.calls();
    let [setup, update] = calls.lines().collect::<Vec<_>>()[..] else {
        panic!("{calls}");
    };
    // `--upgrade` keeps a recorded selection; without one it takes every plugin.
    assert!(
        setup.starts_with("1.0.0 tx-setup --bundles ") && setup.ends_with("/plugins --upgrade"),
        "{setup}"
    );
    assert!(
        update.starts_with("1.0.0 tx update --bundles ") && update.contains(" --binaries "),
        "{update}"
    );
    assert!(printed.contains("tx ui attach"), "{printed}");
}

#[test]
fn the_end_says_how_to_reach_tx_and_where_its_code_is() {
    let machine = Machine::new();
    let bin = machine.home().join(".local/bin");
    let printed = machine.installs();
    assert!(
        printed.contains(&format!("export PATH=\"{}:$PATH\"", bin.display())),
        "{printed}"
    );
    let last = printed.trim_end().lines().last().unwrap();
    assert!(last.contains("https://github.com/tx-devs/tx-ide"), "{last}");

    let on_path = machine.install_with_path(&format!("{}:{SYSTEM_PATH}", bin.display()));
    assert!(
        on_path.succeeded && !on_path.printed.contains("export PATH"),
        "{}",
        on_path.printed
    );
}

#[test]
fn running_it_again_upgrades() {
    let machine = Machine::new();
    machine.installs();
    machine.release("1.1.0");
    machine.installs();

    let version = run(Command::new(machine.installed("tx")).arg("--version"));
    assert_eq!(version, "tx 1.1.0\n");
    assert!(
        machine.calls().contains("1.1.0 tx update"),
        "{}",
        machine.calls()
    );
}

#[test]
fn an_archive_that_does_not_match_its_checksum_is_not_installed() {
    let machine = Machine::new();
    let mut archive = std::fs::read(machine.archive()).unwrap();
    archive.push(0);
    std::fs::write(machine.archive(), archive).unwrap();

    let printed = machine.refuses(SYSTEM_PATH);
    assert!(printed.contains("checksum"), "{printed}");
}

/// Two `tx` on `PATH` would take turns, depending on the shell.
#[test]
fn a_source_install_is_left_alone() {
    let machine = Machine::new();
    let cargo_bin = machine.home().join(".cargo/bin");
    write_program(&cargo_bin.join("tx"), "echo source");
    let elsewhere = machine.home().join("elsewhere");
    write_program(&elsewhere.join("tx"), "echo source");

    let printed = machine.refuses(SYSTEM_PATH);
    assert!(
        printed.contains(&cargo_bin.join("tx").display().to_string()),
        "{printed}"
    );
    assert!(printed.contains("cargo uninstall --root"), "{printed}");

    std::fs::remove_file(cargo_bin.join("tx")).unwrap();
    let printed = machine.refuses(&format!("{}:{SYSTEM_PATH}", elsewhere.display()));
    assert!(
        printed.contains(&elsewhere.join("tx").display().to_string()),
        "{printed}"
    );
}

/// `CARGO_INSTALL_ROOT=~/.local` puts cargo's tx exactly where this installer puts its own.
#[test]
fn a_source_install_in_the_same_directory_is_left_alone() {
    let machine = Machine::new();
    write_program(&machine.installed("tx"), "echo source");
    let list = machine.home().join(".local/.crates.toml");
    std::fs::write(
        &list,
        "[v1]\n\"tx-core 0.3.1 (path+file:///x)\" = [\"tx\"]\n",
    )
    .unwrap();
    let outcome = machine.install_with_path(SYSTEM_PATH);
    assert!(
        !outcome.succeeded && outcome.printed.contains("cargo uninstall --root"),
        "{}",
        outcome.printed
    );
    assert_eq!(run(&mut Command::new(machine.installed("tx"))), "source\n");
}

/// The tx from before the Rust one: `~/.local/bin/tx` was a link into its checkout.
#[test]
fn the_link_of_the_old_install_is_left_alone() {
    let machine = Machine::new();
    let old = machine.home().join("checkout/bin/tx");
    write_program(&old, "echo old");
    std::fs::create_dir_all(machine.installed("tx").parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&old, machine.installed("tx")).unwrap();
    let outcome = machine.install_with_path(SYSTEM_PATH);
    assert!(
        !outcome.succeeded && outcome.printed.contains("tx-old"),
        "{}",
        outcome.printed
    );
    assert!(machine.installed("tx").is_symlink());
}

#[test]
fn its_own_tx_is_known_by_another_path_too() {
    let machine = Machine::new();
    machine.installs();
    let linked = machine.directory.path().join("linked-home");
    std::os::unix::fs::symlink(machine.home(), &linked).unwrap();
    for bin in [
        linked.join(".local/bin"),
        machine.home().join(".local/bin/"),
    ] {
        let outcome = machine.install_with_path(&format!("{}:{SYSTEM_PATH}", bin.display()));
        assert!(outcome.succeeded, "{}", outcome.printed);
        assert!(
            !outcome.printed.contains("export PATH"),
            "{}",
            outcome.printed
        );
    }
}

#[test]
fn a_platform_without_an_archive_is_sent_to_the_source_install() {
    let machine = Machine::new();
    let tools = machine.home().join("tools");
    write_program(&tools.join("uname"), "echo Plan9");
    let printed = machine.refuses(&format!("{}:{SYSTEM_PATH}", tools.display()));
    assert!(
        printed.contains("Plan9") && printed.contains("CONTRIBUTING.md"),
        "{printed}"
    );
}
