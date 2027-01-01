//! The writers of the remote agents cache (`<cache>/remotes/<host>.json` and
//! `<cache>/remotes/<host>-timeline.json`). Its format and its one reader are in
//! [`tx_core::remote`]; only this plugin writes it.

use std::io;
use std::path::Path;

use tx_client::remote::{
    CACHE_FORMAT, CachedRemoteAgent, HostCache, cache_directory, host_cache_path,
    host_timeline_cache_path, parse_host_cache, read_host_cache,
};
use tx_core::{Agent, AgentId, LlmEngineState, TxCore};

use crate::mirror::atomic_write_bytes;

/// Atomically writes `<directory>/<host>.json`.
pub fn write_host_cache(directory: &Path, cache: &HostCache) -> io::Result<()> {
    let encoded = serde_json::to_vec_pretty(cache)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write_bytes(&host_cache_path(directory, &cache.host), &encoded)
}

/// Atomically writes `<directory>/<host>-timeline.json`.
pub fn write_host_timeline_cache(
    directory: &Path,
    host: &str,
    payload: &serde_json::Value,
) -> io::Result<()> {
    let mut payload = payload.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert("format".to_owned(), CACHE_FORMAT.into());
    }
    let encoded = serde_json::to_vec(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write_bytes(&host_timeline_cache_path(directory, host), &encoded)
}

/// Removes `<directory>/<host>.json`, `<directory>/<host>-timeline.json`, and the per-host
/// artifact mirror directory `<directory>/<host>/` when a host is disabled or removed.
pub fn remove_host_cache(directory: &Path, host: &str) {
    let _ = std::fs::remove_file(host_cache_path(directory, host));
    let _ = std::fs::remove_file(host_timeline_cache_path(directory, host));
    let _ = std::fs::remove_dir_all(directory.join(host));
}

/// Reads `<cache>/remotes/<host>.json` to change it: `None` without the file. A file it can't read
/// ([`parse_host_cache`]) is reported as [`io::ErrorKind::InvalidData`] and left as it is, since
/// one agent must not replace the host's others: the caller refreshes the host whole.
fn read_for_update(core: &TxCore, host_name: &str) -> io::Result<Option<HostCache>> {
    match std::fs::read(host_cache_path(&cache_directory(core), host_name)) {
        Ok(bytes) => parse_host_cache(&bytes)
            .map(Some)
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Upserts one live remote agent into `<cache>/remotes/<host>.json` atomically, starting the file
/// when there is none ([`read_for_update`]). An ended agent of the same name on the host is
/// dropped: the name is this agent's now, and a lookup by name must find it (#372).
pub fn upsert_host_cache_agent(
    core: &TxCore,
    host_name: &str,
    ssh: &str,
    remote_tag: &str,
    agent: Agent,
) -> io::Result<()> {
    let mut cache = read_for_update(core, host_name)?.unwrap_or_else(|| HostCache {
        format: CACHE_FORMAT,
        host: host_name.to_owned(),
        ssh: ssh.to_owned(),
        fetched_at: tx_core::events::now(),
        agents: Vec::new(),
    });
    cache.fetched_at = tx_core::events::now();
    cache.agents.retain(|candidate| {
        candidate.agent.id == agent.id
            || candidate.agent.name != agent.name
            || candidate.agent.state != LlmEngineState::Ended
    });
    let entry = CachedRemoteAgent {
        host: host_name.to_owned(),
        target: format!("{host_name}:{}", agent.name),
        remote_tag: remote_tag.to_owned(),
        agent,
    };
    if let Some(existing) = cache
        .agents
        .iter_mut()
        .find(|candidate| candidate.agent.id == entry.agent.id)
    {
        *existing = entry;
    } else {
        cache.agents.push(entry);
    }
    write_host_cache(&cache_directory(core), &cache)
}

/// Puts the ended record of a cached agent in place of its live one, so that the screens end it now
/// rather than at the next full sync (#463). An agent the cache doesn't hold, such as one that
/// ended long ago, stays out; one whose name a live agent on the host has taken is dropped (#372).
pub fn record_ended_agent(core: &TxCore, host_name: &str, agent: Agent) -> io::Result<()> {
    let Some(mut cache) = read_for_update(core, host_name)? else {
        return Ok(());
    };
    let Some(index) = cache
        .agents
        .iter()
        .position(|candidate| candidate.agent.id == agent.id)
    else {
        return Ok(());
    };
    let name_taken = cache.agents.iter().any(|candidate| {
        candidate.agent.id != agent.id
            && candidate.agent.name == agent.name
            && candidate.agent.state != LlmEngineState::Ended
    });
    if name_taken {
        cache.agents.remove(index);
    } else {
        cache.agents[index].agent = agent;
    }
    cache.fetched_at = tx_core::events::now();
    write_host_cache(&cache_directory(core), &cache)
}

/// Marks a cached remote agent as ended in `<cache>/remotes/<host>.json` when present so picker
/// reloads and timeline refreshes reflect an explicit stop without waiting for the next sync.
pub fn mark_cached_agent_ended(
    core: &TxCore,
    host_name: &str,
    agent_id: &AgentId,
    ended_at: f64,
) -> io::Result<()> {
    let Some(mut cache) = read_host_cache(core, host_name) else {
        return Ok(());
    };
    let Some(entry) = cache
        .agents
        .iter_mut()
        .find(|candidate| candidate.agent.id == *agent_id)
    else {
        return Ok(());
    };
    entry.agent.state = LlmEngineState::Ended;
    entry.agent.ended_at = Some(ended_at);
    entry.agent.last_modified_at = ended_at;
    entry.agent.waiting_on = None;
    cache.fetched_at = tx_core::events::now();
    write_host_cache(&cache_directory(core), &cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_core(temporary: &tempfile::TempDir, host: &str) -> TxCore {
        let directories = tx_core::Directories::under(temporary.path());
        let mut config = tx_core::CoreConfig::new(directories);
        config
            .remotes
            .insert(host.to_owned(), tx_core::RemoteHost::new("example.host"));
        TxCore::open(config).unwrap()
    }

    fn sample_agent(id: &str, name: &str) -> Agent {
        Agent::from_json(
            &serde_json::json!({
                "version": 2,
                "id": id,
                "name": name,
                "engine": "claude",
                "working_directory": "/remote/repo",
                "roles": [],
                "state": "idle",
                "created_at": 100.0,
                "last_modified_at": 100.0,
                "tags": []
            })
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn host_cache_round_trips_and_removing_it_takes_the_mirror_too() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path();
        let cache = HostCache {
            format: CACHE_FORMAT,
            host: "studio".to_owned(),
            ssh: "studio.example".to_owned(),
            fetched_at: 1234.5,
            agents: vec![CachedRemoteAgent {
                host: "studio".to_owned(),
                target: "studio:fidget-neon".to_owned(),
                remote_tag: "remote:studio".to_owned(),
                agent: sample_agent("agent-1", "fidget-neon"),
            }],
        };
        write_host_cache(directory, &cache).unwrap();
        let raw = std::fs::read(host_cache_path(directory, "studio")).unwrap();
        assert_eq!(serde_json::from_slice::<HostCache>(&raw).unwrap(), cache);
        let timeline = serde_json::json!({ "epoch_ms": 0, "sessions": [] });
        write_host_timeline_cache(directory, "studio", &timeline).unwrap();
        let raw = std::fs::read(host_timeline_cache_path(directory, "studio")).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(written["format"], CACHE_FORMAT);
        std::fs::create_dir_all(directory.join("studio").join("artifacts")).unwrap();

        remove_host_cache(directory, "studio");
        assert!(!host_cache_path(directory, "studio").exists());
        assert!(!host_timeline_cache_path(directory, "studio").exists());
        assert!(!directory.join("studio").exists());
    }

    #[test]
    fn an_upsert_starts_a_missing_cache_and_leaves_one_it_cannot_read() {
        let temporary = tempfile::tempdir().unwrap();
        let core = test_core(&temporary, "vps");
        let path = host_cache_path(&cache_directory(&core), "vps");
        let upsert = |id: &str, name: &str| {
            let agent = sample_agent(id, name);
            upsert_host_cache_agent(&core, "vps", "example.host", "remote:vps", agent)
        };

        upsert("a1", "worker").unwrap();
        let started = read_host_cache(&core, "vps").unwrap();
        assert_eq!(started.format, CACHE_FORMAT);
        assert_eq!(started.agents.len(), 1);

        for unreadable in [
            br#"{"host": "vps", "agents": ["#.to_vec(),
            serde_json::to_vec(&serde_json::json!({
                "format": CACHE_FORMAT + 1,
                "host": "vps",
                "agents": { "another": "shape" },
            }))
            .unwrap(),
        ] {
            std::fs::write(&path, &unreadable).unwrap();
            let error = upsert("a2", "other").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read(&path).unwrap(), unreadable);
        }
    }

    #[test]
    fn an_ended_record_changes_only_an_agent_the_cache_holds() {
        let temporary = tempfile::tempdir().unwrap();
        let core = test_core(&temporary, "vps");
        let path = host_cache_path(&cache_directory(&core), "vps");
        let ended = |id: &str, name: &str| {
            let mut agent = sample_agent(id, name);
            agent.state = LlmEngineState::Ended;
            agent.ended_at = Some(200.0);
            agent
        };

        // No cache yet: none is started for an agent that has ended.
        record_ended_agent(&core, "vps", ended("a9", "long-gone")).unwrap();
        assert!(!path.exists());

        upsert_host_cache_agent(&core, "vps", "example.host", "remote:vps", sample_agent("a1", "w1"))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        // An agent that ended long ago, retagged on the host, is not added.
        record_ended_agent(&core, "vps", ended("a9", "long-gone")).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);

        record_ended_agent(&core, "vps", ended("a1", "w1")).unwrap();
        let cache = read_host_cache(&core, "vps").unwrap();
        assert_eq!(cache.agents.len(), 1);
        assert_eq!(cache.agents[0].agent.state, LlmEngineState::Ended);
        assert_eq!(cache.agents[0].agent.ended_at, Some(200.0));
    }

    #[test]
    fn mark_cached_agent_ended_updates_state_and_ended_at() {
        let temporary = tempfile::tempdir().unwrap();
        let core = test_core(&temporary, "vps");
        let agent = sample_agent("agent-1", "worker");
        upsert_host_cache_agent(&core, "vps", "example.host", "remote:vps", agent.clone()).unwrap();

        mark_cached_agent_ended(&core, "vps", &agent.id, 999.0).unwrap();
        let cache = read_host_cache(&core, "vps").unwrap();
        assert_eq!(cache.agents.len(), 1);
        assert_eq!(cache.agents[0].agent.state, LlmEngineState::Ended);
        assert_eq!(cache.agents[0].agent.ended_at, Some(999.0));
        assert_eq!(cache.agents[0].agent.last_modified_at, 999.0);
        assert!(cache.agents[0].agent.waiting_on.is_none());
    }
}
