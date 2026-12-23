//! A host that ssh reaches but where tx can't run. A stand-in `ssh` runs what it is given on a
//! stand-in host whose tx can be taken away and put back.

use std::path::PathBuf;
use std::process::Output;

use tx_tests::{Cli, shim_path_in};

/// The host's `tx`, with one running agent.
const HOST_TX: &str = r#"
agent='{"version": 2, "id": "id-1", "name": "worker", "engine": "claude", "working_directory": "/repo", "roles": [], "state": "idle", "created_at": 1.0, "last_modified_at": 1.0, "tags": []}'
case "$*" in
  *--ended*) echo '[]' ;;
  "ls --json") echo "[$agent]" ;;
  ls) printf 'id-1\tworker\n' ;;
  show*) echo "$agent" ;;
  _timeline-json*) echo '{}' ;;
esac"#;

struct Host {
    local: Cli,
    path: String,
}

impl Host {
    fn new() -> Self {
        let local = Cli::with_plugins(&["remote", "ui"]);
        local.write_yaml(
            "remotes:\n  rbox: rbox.example\n  rbox-typo: { ssh: rbox.example, appname: os-258 }\n",
        );
        let path = local.shim_path(&[(
            "ssh",
            &format!(
                r#"[ -e '{home}/unreachable' ] && exit 255
case "$*" in *"-O check"*) exit 0 ;; esac
while [ "$1" != "--" ]; do shift; done
shift 2
echo session >> '{home}/sessions'
exec env -i HOME='{home}' TMPDIR='{home}' SHELL=/bin/sh PATH='{home}/bin:/usr/bin:/bin' /bin/sh -c "$*""#,
                home = local.state().join("host").display()
            ),
        )]);
        let host = Self { local, path };
        std::fs::create_dir_all(host.home()).unwrap();
        host.install_tx();
        host
    }

    fn home(&self) -> PathBuf {
        self.local.state().join("host")
    }

    fn install_tx(&self) {
        shim_path_in(&self.home().join("bin"), &[("tx", HOST_TX)]);
    }

    fn remove_tx(&self) {
        std::fs::remove_file(self.home().join("bin/tx")).unwrap();
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.local.run(arguments, &[("PATH", &self.path)], "")
    }

    fn cached_agents(&self) -> String {
        std::fs::read_to_string(self.local.state().join("remotes/rbox.json")).unwrap_or_default()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.local.end_background_programs();
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn every_command_says_that_tx_is_missing_on_the_host() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.remove_tx();
    for arguments in [
        &["remote", "agents", "rbox"][..],
        &["remote", "artifacts", "rbox:worker"],
        &["remote", "create", "rbox:new", "--cwd", "/repo"],
        &["remote", "send", "rbox:worker", "--", "hello"],
        &["remote", "open", "rbox:worker", "--detach"],
        &["_remote-sync", "--host", "rbox"],
        &["_remote-artifact-fetch", "rbox", "art-1"],
    ] {
        let output = host.run(arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        let stderr = stderr(&output);
        assert!(
            stderr.contains("tx is not available there: ") && stderr.contains("not found"),
            "{arguments:?}: {stderr}"
        );
    }
}

#[test]
fn a_host_that_loses_its_tx_keeps_its_cached_agents() {
    let host = Host::new();
    assert!(host.run(&["_remote-sync", "--host", "rbox"]).status.success());
    assert!(host.cached_agents().contains("worker"));

    host.remove_tx();
    host.run(&["_remote-sync", "--host", "rbox"]);

    assert!(host.cached_agents().contains("worker"));
}
