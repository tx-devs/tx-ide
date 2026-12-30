//! The remote agents cache: its format, where it lives and the one reader of it.
//!
//! The `remote` plugin writes `<cache>/remotes/<host>.json` and `<cache>/remotes/<host>-timeline.json`
//! through `tx _remote-sync`; `tx ls --all` and the screens (through `tx_client::remote`) read
//! them here. Pure local disk reads: nothing here runs ssh or blocks on the network.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::{Agent, AgentId, TxCore};

/// The `remote` plugin's verb: its presence says the plugin is active.
pub const REMOTE_VERB: &str = "remote";
const REMOTES_CACHE_DIR: &str = "remotes";

/// One cached remote agent mirrored from a remote host's `tx` store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CachedRemoteAgent {
    pub host: String,
    /// User-facing qualified address `<host>:<agent>`.
    pub target: String,
    /// Distinct tag marking the agent as remote (e.g. `remote:studio`).
    pub remote_tag: String,
    pub agent: Agent,
}

impl CachedRemoteAgent {
    /// Converts this cached entry into a display [`Agent`] suitable for local UI surfaces:
    /// - `name` becomes `<host>:<agent>` (internal routing target)
    /// - `tags` remain the agent's own remote tags (host is kept separate from tags)
    /// - `id` and `parent_id` are host-scoped so they never collide with local UUIDs while
    ///   preserving remote lineage edges.
    pub fn to_display_agent(&self) -> Agent {
        let mut agent = self.agent.clone();
        agent.id = scoped_agent_id(&self.host, &self.agent.id);
        agent.parent_id = self
            .agent
            .parent_id
            .as_ref()
            .map(|parent| scoped_agent_id(&self.host, parent));
        agent.name = self.target.clone();
        agent
    }

    /// The local tmux proxy session name (`<agent>@<host>`).
    pub fn proxy_session(&self) -> String {
        proxy_session_name(&self.host, &self.agent.name)
    }
}

/// On-disk snapshot for one configured remote host (`<cache>/remotes/<host>.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostCache {
    pub host: String,
    pub ssh: String,
    pub fetched_at: f64,
    pub agents: Vec<CachedRemoteAgent>,
}

/// tmux-safe local proxy session name for `<host>:<agent>` (`<agent>@<host>`, since tmux forbids `:` in session names).
pub fn proxy_session_name(host: &str, agent: &str) -> String {
    format!("{agent}@{host}")
}

/// Host-scoped [`AgentId`] guaranteed `<= 64` ASCII `[A-Za-z0-9_-]` bytes.
pub fn scoped_agent_id(host: &str, original: &AgentId) -> AgentId {
    let direct = format!("{host}__{original}");
    if let Ok(id) = direct.parse::<AgentId>() {
        return id;
    }
    let hash = fnv1a_64(host.as_bytes());
    let fallback = format!("r{hash:08x}_{original}");
    fallback
        .parse::<AgentId>()
        .unwrap_or_else(|_| original.clone())
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Directory holding per-host remote agent caches (`<cache>/remotes`).
pub fn cache_directory(core: &TxCore) -> PathBuf {
    core.config().directories.cache.join(REMOTES_CACHE_DIR)
}

pub fn host_cache_path(directory: &Path, host: &str) -> PathBuf {
    directory.join(format!("{host}.json"))
}

pub fn host_timeline_cache_path(directory: &Path, host: &str) -> PathBuf {
    directory.join(format!("{host}-timeline.json"))
}

/// Reads `<cache>/remotes/<host>.json` if present and valid.
pub fn read_host_cache(core: &TxCore, host: &str) -> Option<HostCache> {
    read_host_cache_in(&cache_directory(core), host)
}

pub fn read_host_cache_in(directory: &Path, host: &str) -> Option<HostCache> {
    let path = host_cache_path(directory, host);
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Whether the `remote` plugin is active and at least one remote host is enabled in `config.yaml`.
pub fn available(core: &TxCore) -> bool {
    core.verb(REMOTE_VERB).is_some() && core.config().remotes.values().any(|host| host.enabled)
}

/// Reads cached remote agents for all currently enabled hosts. Pure local disk reads — never
/// spawns SSH or blocks on the network.
pub fn cached_agents(core: &TxCore) -> Vec<CachedRemoteAgent> {
    if !available(core) {
        return Vec::new();
    }
    let directory = cache_directory(core);
    let mut entries = Vec::new();
    for (host_name, host) in &core.config().remotes {
        if !host.enabled {
            continue;
        }
        let path = host_cache_path(&directory, host_name);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(cache) = serde_json::from_slice::<HostCache>(&bytes) else {
            continue;
        };
        let effective_tag = host.effective_tag(host_name);
        for mut item in cache.agents {
            item.remote_tag = effective_tag.clone();
            entries.push(item);
        }
    }
    entries
}

/// Reads cached timeline JSON payloads for all currently enabled hosts as
/// `(host_name, remote_tag, payload)`. Pure local disk reads — never blocks on SSH.
pub fn cached_timelines(core: &TxCore) -> Vec<(String, String, serde_json::Value)> {
    if !available(core) {
        return Vec::new();
    }
    let directory = cache_directory(core);
    let mut timelines = Vec::new();
    for (host_name, host) in &core.config().remotes {
        if !host.enabled {
            continue;
        }
        let path = host_timeline_cache_path(&directory, host_name);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        timelines.push((host_name.clone(), host.effective_tag(host_name), payload));
    }
    timelines
}

/// Cheap local `stat`-only fingerprint across enabled hosts' cached agent and timeline files.
pub fn cache_fingerprint(core: &TxCore) -> u64 {
    if !available(core) {
        return 0;
    }
    let directory = cache_directory(core);
    let mut hash: u64 = 0xcbf29ce484222325;
    for (host_name, host) in &core.config().remotes {
        if !host.enabled {
            continue;
        }
        for path in [
            host_cache_path(&directory, host_name),
            host_timeline_cache_path(&directory, host_name),
        ] {
            let (nanos, size) = std::fs::metadata(&path)
                .map(|metadata| {
                    let nanos = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                        .map_or(0u64, |duration| duration.as_nanos() as u64);
                    (nanos, metadata.len())
                })
                .unwrap_or((0, 0));
            for value in [nanos, size] {
                for byte in value.to_le_bytes() {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    hash
}
