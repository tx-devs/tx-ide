//! Where the probed engine runs: a detached session of a private tmux server, as an agent runs
//! in a session of tx's own. The server has its own socket and its own configuration, takes only
//! the environment it is given, and is killed when the [`Session`] is dropped.

use std::path::{Path, PathBuf};
use std::process::Command;

const TMUX: &str = "tmux";
const SESSION: &str = "probe";
/// The pane outlives its program, so that what the program last printed can still be read.
const CONFIGURATION: &str = "set-option -g remain-on-exit on\n";
/// The size of the detached window: wide enough that an engine's interface does not wrap.
const COLUMNS: &str = "200";
const ROWS: &str = "50";

pub struct Session {
    socket: PathBuf,
}

impl Session {
    /// Starts `program arguments…` in `working_directory`, in a new server on `socket`, with
    /// exactly `environment`. `configuration` is where the server's configuration is written.
    pub fn start(
        socket: &Path,
        configuration: &Path,
        working_directory: &Path,
        program: &str,
        arguments: &[String],
        environment: &[(String, String)],
    ) -> Result<Self, String> {
        std::fs::write(configuration, CONFIGURATION)
            .map_err(|error| format!("{}: {error}", configuration.display()))?;
        let output = Command::new(TMUX)
            .arg("-S")
            .arg(socket)
            .arg("-f")
            .arg(configuration)
            .args([
                "new-session",
                "-d",
                "-s",
                SESSION,
                "-x",
                COLUMNS,
                "-y",
                ROWS,
            ])
            .arg("-c")
            .arg(working_directory)
            .arg("--")
            .arg(program)
            .args(arguments)
            .env_clear()
            .envs(environment.iter().map(|(key, value)| (key, value)))
            .output()
            .map_err(|error| format!("{TMUX}: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "{TMUX} new-session: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(Self {
            socket: socket.to_owned(),
        })
    }

    fn tmux(&self, arguments: &[&str]) -> Option<String> {
        let output = Command::new(TMUX)
            .arg("-S")
            .arg(&self.socket)
            .args(arguments)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Whether the program has exited.
    pub fn exited(&self) -> bool {
        self.tmux(&["display-message", "-p", "-t", SESSION, "#{pane_dead}"])
            .is_none_or(|dead| dead.trim() == "1")
    }

    /// What the pane shows and what scrolled out of it, without the blank lines.
    pub fn screen(&self) -> String {
        self.tmux(&["capture-pane", "-p", "-S", "-", "-t", SESSION])
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        let _ = std::fs::remove_file(&self.socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A short path for the socket: a temporary directory of the test would be too long.
    fn socket(name: &str) -> PathBuf {
        PathBuf::from(format!("/tmp/tx-tune-{name}-{}.sock", std::process::id()))
    }

    fn environment() -> Vec<(String, String)> {
        vec![
            ("PATH".to_owned(), std::env::var("PATH").unwrap_or_default()),
            ("TUNE_PROBE_TEST".to_owned(), "given".to_owned()),
        ]
    }

    fn wait_for(session: &Session, condition: impl Fn(&Session) -> bool) {
        let started = Instant::now();
        while !condition(session) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "screen: {}",
                session.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_program_gets_the_environment_and_its_last_screen_outlives_it() {
        if !tx_core::program::on_path(TMUX) {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let socket = socket("environment");
        let session = Session::start(
            &socket,
            &directory.path().join("tmux.conf"),
            directory.path(),
            "sh",
            &[
                "-c".to_owned(),
                "echo \"saw $TUNE_PROBE_TEST and ${HOME:-no home} in $(pwd -P)\"".to_owned(),
            ],
            &environment(),
        )
        .unwrap();
        wait_for(&session, Session::exited);
        let screen = session.screen();
        let directory = std::fs::canonicalize(directory.path()).unwrap();
        assert!(
            screen.contains(&format!("saw given and no home in {}", directory.display())),
            "{screen}"
        );
        drop(session);
        assert!(!socket.exists());
    }
}
