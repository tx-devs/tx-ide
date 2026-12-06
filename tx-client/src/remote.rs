//! Other machines' agents, from contrib/remote's `remote_agents.sh` when it is installed: the
//! picker lists them, a view of one carries its header. The script answers from its cache and
//! refreshes it in the background, so nothing here waits on the network.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use tx_core::{Agent, TxCore};

/// A view's session option naming the other machine's agent it shows, as `<host> <agent>`
/// (contrib/remote's input box view): the tile header is that agent's.
pub const AGENT_OPTION: &str = "@tx-remote-agent";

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

/// One agent of `host` as last seen (`remote_agents.sh show`); none when it is not in the cache.
pub fn agent(core: &TxCore, host: &str, name: &str) -> Option<Agent> {
    records(core, &["show", host, name])
        .pop()
        .map(|(_, agent)| agent)
}

/// The script's `<host> TAB <tx show record>` lines; a line that is not an agent record
/// (another tx's format) is skipped.
fn records(core: &TxCore, arguments: &[&str]) -> Vec<(String, Agent)> {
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
            let (host, record) = line.split_once('\t')?;
            let agent = serde_json::from_str(record).ok()?;
            Some((host.to_owned(), agent))
        })
        .collect()
}
