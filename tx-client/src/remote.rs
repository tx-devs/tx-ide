//! Shared read-only remote-agent cache and verb-dispatch helpers for UI plugins.
//!
//! Keeps plugins decoupled from `plugins/remote` (plugin rule D3): zero SSH code and zero Cargo
//! dependency on `tx-remote`. The `remote` plugin writes `<cache>/remotes/<host>.json` via
//! `tx _remote-sync`; UI plugins (`picker`, `home`, `graph`, `attention`, `kill`) read those
//! cached snapshots locally in sub-millisecond time and dispatch actions back through `tx remote`.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use tx_core::{TxCore, validate_remote_name};

use crate::background;
use crate::tmux::Ui;
use crate::views::{REMOTE_AGENT_ID_OPTION, REMOTE_AGENT_OPTION, REMOTE_HOST_OPTION};

pub use tx_core::remote::{
    CACHE_FORMAT, CachedRemoteAgent, HostCache, HostProblem, REMOTE_VERB, RemoteAgents,
    RemoteTimelines, available, cache_directory, cache_fingerprint, cached_agents,
    cached_timelines, host_cache_path, host_timeline_cache_path, parse_host_cache, problems_line,
    proxy_session_name, read_agents, read_host_cache, read_host_cache_in, scoped_agent_id,
};

pub const REMOTE_PROXY_VERB: &str = "_remote-proxy";
pub const REMOTE_SYNC_VERB: &str = "_remote-sync";
pub const REMOTE_ARTIFACT_BOUND_PREFIX: &str = "remote-artifact:";
const REFRESH_STAMP_FILE: &str = ".refresh";
const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// Whether `artifact_id` is a safe remote artifact id fragment (`[A-Za-z0-9_-]{1,128}`).
pub fn is_valid_artifact_id(artifact_id: &str) -> bool {
    !artifact_id.is_empty()
        && artifact_id.len() <= 128
        && artifact_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// `@tx-view-bound` value for a local view showing `<artifact_id>` from `<host>`.
pub fn remote_artifact_bound(host: &str, artifact_id: &str) -> String {
    format!("{REMOTE_ARTIFACT_BOUND_PREFIX}{host}:{artifact_id}")
}

/// Parses `@tx-view-bound` of a remote artifact view into `(host, artifact_id)`.
pub fn parse_remote_artifact_bound(bound: &str) -> Option<(&str, &str)> {
    let rest = bound.strip_prefix(REMOTE_ARTIFACT_BOUND_PREFIX)?;
    let (host, artifact_id) = rest.split_once(':')?;
    validate_remote_name(host).ok()?;
    is_valid_artifact_id(artifact_id).then_some((host, artifact_id))
}

/// Parses a `<host>:<agent>` remote target token.
pub fn parse_target(token: &str) -> Result<(&str, &str), String> {
    let Some((host, agent)) = token.split_once(':') else {
        return Err(format!(
            "remote target {token:?} must have the form <host>:<agent> (e.g. studio:tx-assistant)"
        ));
    };
    validate_remote_name(host)?;
    if agent.is_empty()
        || agent.contains(':')
        || agent
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!("invalid remote agent name in {token:?}"));
    }
    Ok((host, agent))
}

/// Returns `Some((host, agent))` when `token` is a valid `<host>:<agent>` remote target.
pub fn split_target(token: &str) -> Option<(&str, &str)> {
    parse_target(token).ok()
}

/// Per-host cache directory (`<cache>/remotes/<host>`).
pub fn host_directory(core: &TxCore, host: &str) -> PathBuf {
    cache_directory(core).join(host)
}

/// Triggers an asynchronous background refresh (`tx _remote-sync`) at most once every
/// [`REFRESH_MIN_INTERVAL`], and never while the last one runs. Never blocks the caller, and is a
/// no-op when `remote` is disabled or no hosts are enabled. The sync starts the artifact watchers
/// that are missing, so a host that can't be reached gets a new one once per sync at most.
pub fn trigger_refresh(core: &TxCore) {
    if !available(core) || core.verb(REMOTE_SYNC_VERB).is_none() {
        return;
    }
    start_refresh(
        core,
        &cache_directory(core).join(REFRESH_STAMP_FILE),
        REFRESH_MIN_INTERVAL,
        &[REMOTE_SYNC_VERB],
    );
}

/// Starts `tx <arguments>` unless the last refresh with this `stamp` began less than
/// `minimum_interval` ago or still runs, in this process or another.
///
/// The refresh holds a lock on the stamp for as long as it lives, because the locked file is its
/// standard input. Nothing it leaves running may inherit that input, such as a watcher or an ssh
/// `ControlPersist` master: the lock would stay with it and silently hold back later refreshes.
pub fn start_refresh(core: &TxCore, stamp: &Path, minimum_interval: Duration, arguments: &[&str]) {
    if is_younger_than(stamp, minimum_interval) {
        return;
    }
    if let Ok(locked) = lock_stamp(stamp) {
        start_detached(core, arguments, Stdio::from(locked));
    }
}

/// Whether the file `path` exists and was modified less than `age` ago.
pub fn is_younger_than(path: &Path, age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| {
            SystemTime::now()
                .duration_since(modified)
                .is_ok_and(|elapsed| elapsed < age)
        })
}

/// Dates `stamp` now and locks it; an error, without waiting, while another process has the lock.
fn lock_stamp(stamp: &Path) -> io::Result<File> {
    if let Some(parent) = stamp.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(stamp)?;
    file.try_lock()?;
    file.set_modified(SystemTime::now())?;
    Ok(file)
}

/// Starts `tx <arguments>` in a session of its own, so that it survives the popup it was started
/// from. A failed start is not reported: the next refresh tries again.
pub fn start_detached(core: &TxCore, arguments: &[&str], stdin: Stdio) {
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command
        .args(core.config().cli_arguments())
        .args(arguments)
        .env_remove("TX_SESSION_ID")
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and touches no memory of the parent.
    unsafe {
        command.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let _ = background::start(&mut command);
}

/// Resolves either `<host>:<agent>` or a host-scoped cached remote [`AgentId`] (such as
/// `<host>__<uuid>` from `home` or `graph`) into `(host, agent_name)`.
pub fn resolve_target(core: &TxCore, token: &str) -> Option<(String, String)> {
    if let Some((host, agent)) = split_target(token) {
        return Some((host.to_owned(), agent.to_owned()));
    }
    for entry in cached_agents(core) {
        if scoped_agent_id(&entry.host, &entry.agent.id).as_str() == token {
            return Some((entry.host, entry.agent.name));
        }
    }
    None
}

/// The local proxy session of `<host>:<agent>` when it can be shown as it is. `None` when none is
/// open, or when the last sync knows another agent under that name: `tx remote open` settles that.
/// `cache_directory` is [`cache_directory`]'s.
pub fn reusable_proxy(
    ui: &Ui,
    cache_directory: &Path,
    host: &str,
    agent: &str,
) -> Option<String> {
    let session = proxy_session_name(host, agent);
    if !ui.has_session(&session) {
        return None;
    }
    let Some(proxied_id) = ui.session_option(&session, REMOTE_AGENT_ID_OPTION) else {
        return Some(session);
    };
    let mut named = read_host_cache_in(cache_directory, host)
        .into_iter()
        .flat_map(|cache| cache.agents)
        .filter(|entry| entry.agent.name == agent)
        .peekable();
    (named.peek().is_none() || named.any(|entry| entry.agent.id.as_str() == proxied_id))
        .then_some(session)
}

/// Ensures the local tmux proxy session for `<host>:<agent>` exists, returning its local tmux
/// session name (`<agent>@<host>`). No `tx` process is run for a [`reusable_proxy`].
pub fn ensure_proxy(core: &TxCore, ui: &Ui, target: &str) -> Result<String, String> {
    let (host, agent) = parse_target(target)?;
    if let Some(session) = reusable_proxy(ui, &cache_directory(core), host, agent) {
        return Ok(session);
    }
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["open", target, "--detach"])?;
    Ok(proxy_session_name(host, agent))
}

/// Ensures the local proxy exists using only a `tx` command prefix (for callers like `graph`'s
/// `perform_after` that hold `Ui` and `tx` path rather than `TxCore`).
pub fn ensure_proxy_via(
    ui: &Ui,
    tx_program: &Path,
    tx_arguments: &[String],
    cache_directory: &Path,
    target: &str,
) -> Result<String, String> {
    let (host, agent) = parse_target(target)?;
    if let Some(session) = reusable_proxy(ui, cache_directory, host, agent) {
        return Ok(session);
    }
    let output = Command::new(tx_program)
        .args(tx_arguments)
        .args([REMOTE_VERB, "open", target, "--detach"])
        .env_remove("TX_SESSION_ID")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("tx remote open: {error}"))?;
    if !output.status.success() {
        return Err(stderr_summary(&output.stderr, "tx remote open failed"));
    }
    Ok(proxy_session_name(host, agent))
}

/// Delivers an operator message to `<host>:<agent>` through `tx remote send`. For a screen,
/// which must not freeze: `--no-wait`.
pub fn send_message(core: &TxCore, target: &str, text: &str) -> Result<(), String> {
    let _ = parse_target(target)?;
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["send", "--no-wait", target, "--", text]).map(drop)
}

/// The `<host>:<agent>` target of the agent behind the local proxy `session`; `None` when it is
/// not a proxy. By id where the proxy has one, since the agent may have been renamed.
pub fn proxy_target(ui: &Ui, session: &str) -> Option<String> {
    let host = ui.session_option(session, REMOTE_HOST_OPTION)?;
    let agent = ui
        .session_option(session, REMOTE_AGENT_ID_OPTION)
        .or_else(|| ui.session_option(session, REMOTE_AGENT_OPTION))?;
    Some(format!("{host}:{agent}"))
}

/// Stops `<host>:<agent>` on its remote host through `tx remote stop`, which also closes its
/// local proxy sessions.
pub fn stop_agent(core: &TxCore, target: &str) -> Result<(), String> {
    let _ = parse_target(target)?;
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["stop", target]).map(drop)
}

pub fn run_remote_verb(core: &TxCore, arguments: &[&str]) -> Result<String, String> {
    let output = Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .arg(REMOTE_VERB)
        .args(arguments)
        .env_remove("TX_SESSION_ID")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("tx remote: {error}"))?;
    if !output.status.success() {
        return Err(stderr_summary(&output.stderr, "tx remote failed"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn stderr_summary(stderr: &[u8], fallback: &str) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use tx_core::Agent;

    use super::*;

    fn sample_agent(id: &str, name: &str, tags: &[&str]) -> Agent {
        let payload = serde_json::json!({
            "version": 2,
            "id": id,
            "name": name,
            "engine": "claude",
            "working_directory": "/remote/repo",
            "roles": [],
            "state": "idle",
            "created_at": 100.0,
            "last_modified_at": 100.0,
            "tags": tags,
        });
        Agent::from_json(&payload.to_string()).unwrap()
    }

    #[test]
    fn parses_targets_and_builds_display_agents_with_distinct_remote_tag() {
        assert_eq!(
            split_target("studio:tx-assistant"),
            Some(("studio", "tx-assistant"))
        );
        assert_eq!(split_target("tx-assistant"), None);

        let entry = CachedRemoteAgent {
            host: "studio".to_owned(),
            target: "studio:tx-assistant".to_owned(),
            remote_tag: "remote:studio".to_owned(),
            agent: sample_agent(
                "3f6d79d9-c63a-496f-a722-74bf42b48120",
                "tx-assistant",
                &["tx-system"],
            ),
        };
        let display = entry.to_display_agent();
        assert_eq!(display.name, "studio:tx-assistant");
        assert_eq!(display.tags, vec!["tx-system"]);
        assert_ne!(display.id, entry.agent.id);
        assert_eq!(entry.proxy_session(), "tx-assistant@studio");
    }

    #[test]
    fn remote_artifact_bound_round_trips_and_validates() {
        let bound = remote_artifact_bound("vps-wiktor", "b41aa300-e43c-4070-894b-ccb02af41f4c");
        assert_eq!(
            bound,
            "remote-artifact:vps-wiktor:b41aa300-e43c-4070-894b-ccb02af41f4c"
        );
        assert_eq!(
            parse_remote_artifact_bound(&bound),
            Some(("vps-wiktor", "b41aa300-e43c-4070-894b-ccb02af41f4c"))
        );
        assert_eq!(parse_remote_artifact_bound("vps-wiktor:agent"), None);
        assert_eq!(parse_remote_artifact_bound("remote-artifact:vps-wiktor:"), None);
        assert_eq!(
            parse_remote_artifact_bound("remote-artifact:vps-wiktor:../etc/passwd"),
            None
        );
    }

    /// Writes `cache` where the remote plugin would.
    fn write_test_cache(core: &TxCore, cache: &HostCache) {
        let path = host_cache_path(&cache_directory(core), &cache.host);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(cache).unwrap()).unwrap();
    }

    fn test_core(temporary: &tempfile::TempDir, host: &str) -> TxCore {
        let directories = tx_core::Directories {
            config: temporary.path().join("config"),
            data: temporary.path().join("data"),
            state: temporary.path().join("state"),
            cache: temporary.path().join("cache"),
            run: temporary.path().join("run"),
        };
        let mut config = tx_core::CoreConfig::new(directories);
        config
            .remotes
            .insert(host.to_owned(), tx_core::RemoteHost::new("example.host"));
        TxCore::open(config).unwrap()
    }

    #[test]
    fn an_open_proxy_is_not_reused_once_its_name_is_another_agents() {
        // Directly under /tmp: the socket path has to fit in `sun_path`.
        let temporary = tempfile::Builder::new()
            .prefix("txep")
            .tempdir_in("/tmp")
            .unwrap();
        let core = test_core(&temporary, "vps");
        std::fs::create_dir_all(&core.config().directories.run).unwrap();
        let configuration = core.config().tmux_conf_path();
        std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
        std::fs::write(&configuration, "").unwrap();
        let ui = Ui::from_core(&core);
        if ui
            .run(&["new-session", "-d", "-s", "worker@vps", "sleep", "60"])
            .is_err()
        {
            eprintln!("tmux not available; skipping");
            return;
        }
        ui.set_session_option("worker@vps", REMOTE_AGENT_ID_OPTION, "a1")
            .unwrap();
        let synced = |agents: &[(&str, &str)]| {
            let agents = agents
                .iter()
                .map(|(id, name)| CachedRemoteAgent {
                    host: "vps".to_owned(),
                    target: format!("vps:{name}"),
                    remote_tag: "remote:vps".to_owned(),
                    agent: sample_agent(id, name, &[]),
                })
                .collect();
            write_test_cache(
                &core,
                &HostCache {
                    format: CACHE_FORMAT,
                    host: "vps".to_owned(),
                    ssh: "example.host".to_owned(),
                    fetched_at: 100.0,
                    agents,
                },
            );
        };
        let reused = Ok("worker@vps".to_owned());

        // Nothing synced yet, then the proxy's own agent under the name.
        assert_eq!(ensure_proxy(&core, &ui, "vps:worker"), reused);
        synced(&[("a1", "worker")]);
        assert_eq!(ensure_proxy(&core, &ui, "vps:worker"), reused);

        synced(&[("a1", "renamed"), ("a2", "worker")]);
        // Left to `tx remote open`, which this core has no plugin for.
        assert_eq!(
            ensure_proxy(&core, &ui, "vps:worker"),
            Err("remote plugin is not active".to_owned())
        );
        ui.quiet(&["kill-server"]);
    }
}
