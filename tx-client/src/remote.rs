//! Other machines' agents, from contrib/remote's `remote_agents.sh` when it is installed: the
//! picker lists them, a view of one carries its header, prefix+a lists and opens their artifacts
//! from a local mirror of that machine's artifact store. The script answers from its cache and
//! refreshes it in the background, so nothing here waits on the network but opening an artifact.

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use tx_core::{Agent, TxCore};

use crate::views::{View, parse_views};

/// A view's session option naming the other machine's agent it shows, as `<host> <agent>`
/// (contrib/remote's input box view): the tile header is that agent's.
pub const AGENT_OPTION: &str = "@tx-remote-agent";

/// A view's session option naming the machine whose artifact it mirrors (an artifact view opened
/// by prefix+a on another machine's agent).
pub const HOST_OPTION: &str = "@tx-remote-host";

/// The mirror's file of session names, `<id> TAB <name>` per line, the last one winning.
const NAMES_FILE: &str = ".names";

/// contrib/remote's lister of other machines' agents, linked into the data directory by the
/// installer.
pub fn script(core: &TxCore) -> PathBuf {
    core.config()
        .directories
        .data
        .join("remote")
        .join("remote_agents.sh")
}

/// Every remote host's running agents, with their host (`remote_agents.sh list`); none without
/// the script.
pub fn agents(core: &TxCore) -> Vec<(String, Agent)> {
    records(core, &["list"])
}

/// Every remote host's views (shell, editor, diff…), with their host (`remote_agents.sh views`);
/// none without the script.
pub fn views(core: &TxCore) -> Vec<(String, View)> {
    lines(core, &["views"])
        .into_iter()
        .flat_map(|(host, session)| {
            parse_views(&session)
                .into_iter()
                .map(move |view| (host.clone(), view))
        })
        .collect()
}

/// The view that shows `host`'s agent or view here.
pub fn view(host: &str, agent: &str) -> String {
    format!("{host}-{agent}")
}

/// Opens the view of `host`'s agent or view ([`view`]); its first open takes one ssh round trip.
pub fn open(core: &TxCore, host: &str, agent: &str) -> std::io::Result<()> {
    Command::new(script(core))
        .args(["open", host, agent])
        .status()
        .map(drop)
}

/// The configured remote hosts; none without the script.
pub fn hosts(core: &TxCore) -> Vec<String> {
    host_names(core, "hosts")
}

/// The hosts whose agents are still loading: no answer from them in the last few seconds
/// (`remote_agents.sh loading`); none without the script.
pub fn loading(core: &TxCore) -> Vec<String> {
    host_names(core, "loading")
}

/// The script's host names for `subcommand`, one per line; none without the script.
fn host_names(core: &TxCore, subcommand: &str) -> Vec<String> {
    let script = script(core);
    if !script.exists() {
        return Vec::new();
    }
    Command::new(&script)
        .arg(subcommand)
        .stderr(Stdio::null())
        .output()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `host`'s timeline lanes over the last `days` days, live (`remote_agents.sh
/// follow-timeline`): its stdout gives one line of that host's `_timeline-follow` each time they
/// change, and an empty line now and then. It runs in its own process group, so [`stop`] ends
/// the script and its ssh together.
pub fn follow_timeline(core: &TxCore, host: &str, days: &str) -> std::io::Result<Child> {
    Command::new(script(core))
        .args(["follow-timeline", host, days])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

/// Ends a process started by [`follow_timeline`], with everything it started.
pub fn stop(child: &mut Child) {
    let group = i32::try_from(child.id()).expect("a pid fits an i32");
    // SAFETY: kill(2) on the child's own process group, which it leads.
    unsafe {
        libc::kill(-group, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// `host`'s artifact store as mirrored here: the records of the artifacts its running agents
/// touched, plus the working copies of those opened here (`remote_agents.sh mirror`).
pub fn mirror(core: &TxCore, host: &str) -> PathBuf {
    let output = Command::new(script(core))
        .args(["mirror", host])
        .output()
        .expect("remote_agents.sh runs");
    PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
}

/// The names of `host`'s sessions that touched a mirrored artifact, by id.
pub fn names(core: &TxCore, host: &str) -> HashMap<String, String> {
    std::fs::read_to_string(mirror(core, host).join(NAMES_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, name)| (id.to_owned(), name.to_owned()))
        .collect()
}

/// Brings one of `host`'s artifacts into the mirror as it is now, ready to open: its record and
/// working copy; for a diff, a local repository holding its base (`remote_agents.sh artifact`,
/// one ssh round trip).
pub fn fetch_artifact(core: &TxCore, host: &str, id: &str) -> std::io::Result<()> {
    let status = Command::new(script(core))
        .args(["artifact", host, id])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "could not fetch artifact {id} from {host}"
        )))
    }
}

/// Keeps the mirror of `host`'s artifact `id` in step with that machine while the view `view`
/// is open: its changes come here, an edit here goes back (`remote_agents.sh sync`, in the
/// background).
pub fn sync(core: &TxCore, host: &str, id: &str, view: &str) -> std::io::Result<()> {
    Command::new(script(core))
        .args(["sync", host, id, view])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

/// One agent of `host` as last seen (`remote_agents.sh show`); none when it is not in the cache.
pub fn agent(core: &TxCore, host: &str, name: &str) -> Option<Agent> {
    records(core, &["show", host, name])
        .pop()
        .map(|(_, agent)| agent)
}

/// The script's `<host> TAB <tx show record>` lines; a line that is not an agent record
/// (another tx's format) is skipped.
fn records(core: &TxCore, arguments: &[&str]) -> Vec<(String, Agent)> {
    lines(core, arguments)
        .into_iter()
        .filter_map(|(host, record)| Some((host, serde_json::from_str(&record).ok()?)))
        .collect()
}

/// The script's `<host> TAB <rest of the line>` lines; none without the script.
fn lines(core: &TxCore, arguments: &[&str]) -> Vec<(String, String)> {
    let script = script(core);
    if !script.exists() {
        return Vec::new();
    }
    let Ok(output) = Command::new(&script)
        .args(arguments)
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (host, json) = line.split_once('\t')?;
            Some((host.to_owned(), json.to_owned()))
        })
        .collect()
}
