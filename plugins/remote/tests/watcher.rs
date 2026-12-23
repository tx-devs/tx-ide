//! The watcher of a remote host ends when it is told to, also while the host is silent.

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use tx_tests::Cli;

/// A watcher whose `ssh` says `greeting` and then nothing more, for as long as it runs.
struct Watcher {
    local: Cli,
    watcher: Child,
}

impl Watcher {
    fn start(greeting: &str) -> Self {
        let local = Cli::with_plugins(&["remote", "ui"]);
        local.write_yaml("remotes:\n  rbox: rbox.example\n");
        let path = local.shim_path(&[(
            "ssh",
            &format!(
                "case \"$*\" in *'-O check'*) exit 1 ;; esac\necho $$ > '{}'\nprintf '{greeting}'\nexec sleep 60",
                local.state().join("ssh.pid").display()
            ),
        )]);
        let watcher = local
            .command(&["_remote-artifact-watch", "rbox"], &[("PATH", &path)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { local, watcher }
    }

    fn has(&self, file: &str) -> bool {
        self.local.state().join("remotes/rbox").join(file).exists()
    }

    fn ssh_runs(&self) -> bool {
        std::fs::read_to_string(self.local.state().join("ssh.pid")).is_ok_and(|pid| {
            Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        })
    }

    fn terminate(&mut self) -> Option<ExitStatus> {
        // SAFETY: the watcher is a child of this test that is not reaped yet.
        unsafe { libc::kill(self.watcher.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(status) = self.watcher.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.watcher.kill();
        let _ = self.watcher.wait();
        self.local.end_background_programs();
    }
}

#[test]
fn a_connected_watcher_ends_on_sigterm_and_so_does_its_ssh() {
    let mut watcher = Watcher::start("SYNCED\\n");
    assert!(watcher.local.wait_for(10, || watcher.has(".watch.connected")));
    assert!(watcher.ssh_runs());

    let status = watcher.terminate();

    assert!(status.is_some_and(|status| status.success()), "{status:?}");
    assert!(!watcher.ssh_runs());
    assert!(!watcher.has(".watch.pid") && !watcher.has(".watch.connected"));
}

#[test]
fn a_watcher_ends_on_sigterm_before_the_host_said_anything() {
    let mut watcher = Watcher::start("");
    assert!(watcher.local.wait_for(10, || watcher.ssh_runs()));

    let status = watcher.terminate();

    assert!(status.is_some_and(|status| status.success()), "{status:?}");
    assert!(!watcher.ssh_runs());
}
