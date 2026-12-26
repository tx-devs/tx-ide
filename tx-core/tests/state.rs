//! `TxCore::hook`: the adapter decides, core writes and logs; core alone ends it.

mod common;

use common::{Harness, STUB_ID, STUB_KIND, agent};
use serde_json::json;
use tx_core::{
    AgentId, CreateOptions, EventType, LaunchOptions, LlmEngineHook, LlmEngineState, WaitingOn,
};

fn hook(name: &str, payload: serde_json::Value, at: f64) -> LlmEngineHook {
    LlmEngineHook {
        name: name.into(),
        payload,
        at,
    }
}

fn state_lines(h: &Harness) -> Vec<String> {
    h.log_lines()
        .into_iter()
        .filter(|line| line["type"] == EventType::StateChanged.as_str())
        .map(|line| line["msg"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn hooks_move_an_agent_and_core_ends_it() {
    require_tmux!();
    let h = Harness::new();
    let core = h.open_with_engine();
    let id = core.create_agent(agent("a", &h.repository("a"))).unwrap();
    let state = |core: &tx_core::TxCore| core.get_agent(&id).unwrap().state;
    assert_eq!(state(&core), LlmEngineState::Starting);

    let moved = core.hook(&id, hook("idle", json!({}), 10.0)).unwrap();
    assert_eq!(moved, Some(LlmEngineState::Idle));
    // Unknown to the adapter: nothing changes, nothing is logged.
    let unchanged = core.hook(&id, hook("bogus", json!({}), 11.0)).unwrap();
    assert_eq!(unchanged, Some(LlmEngineState::Idle));
    // The same state again: nothing is written or logged.
    core.hook(&id, hook("idle", json!({}), 12.0)).unwrap();
    core.hook(&id, hook("working", json!({}), 13.0)).unwrap();
    core.hook(&id, hook("idle", json!({}), 14.0)).unwrap();
    assert_eq!(state(&core), LlmEngineState::Idle);

    assert_eq!(
        state_lines(&h),
        ["starting → idle", "idle → working", "working → idle"]
    );

    let stopped = core.stop_agent(&id).unwrap();
    assert_eq!(stopped.state, LlmEngineState::Ended);
    // A stale hook after the end is ignored.
    assert_eq!(core.hook(&id, hook("idle", json!({}), 20.0)).unwrap(), None);
    assert_eq!(state(&core), LlmEngineState::Ended);
    assert_eq!(
        state_lines(&h).len(),
        3,
        "stop logs `stopped`, not a state change"
    );
}

fn data_lines(h: &Harness) -> Vec<String> {
    h.log_lines()
        .into_iter()
        .filter(|line| line["type"] == EventType::EngineDataChanged.as_str())
        .map(|line| line["msg"].as_str().unwrap().to_owned())
        .collect()
}

/// The engine's data from a hook lands under `ext[<ext key>]`, logged as `engine-data-changed`
/// with the key; an unchanged value writes and logs nothing; a plugin's own `ext` entry and the
/// engine's coexist.
#[test]
fn hooks_write_engine_data_under_the_engines_key() {
    require_tmux!();
    let h = Harness::new();
    let core = h.open_with_engine();
    let id = core.create_agent(agent("a", &h.repository("a"))).unwrap();
    // No options: the engine's key holds the empty object `configure` returned.
    assert_eq!(
        core.get_agent(&id).unwrap().ext.get(STUB_ID),
        Some(&json!({}))
    );

    let first = json!({"conversation_id": "c-1", "transcript_path": "/t/c-1.jsonl"});
    core.hook(&id, hook("data", first.clone(), 10.0)).unwrap();
    let session = core.get_agent(&id).unwrap();
    assert_eq!(session.ext.get(STUB_ID), Some(&first));
    assert_eq!(
        session.state,
        LlmEngineState::Starting,
        "data alone moves no state"
    );

    // The same value again: nothing is written or logged.
    let before = session.last_modified_at;
    std::thread::sleep(std::time::Duration::from_millis(5));
    core.hook(&id, hook("data", first.clone(), 11.0)).unwrap();
    assert_eq!(core.get_agent(&id).unwrap().last_modified_at, before);

    // Another plugin's entry survives the engine's rewrite, and the reverse.
    core.update_ext(&id, "other", |value| *value = json!({"x": 1}))
        .unwrap();
    let second = json!({"conversation_id": "c-2", "transcript_path": "/t/c-2.jsonl"});
    core.hook(&id, hook("data", second.clone(), 12.0)).unwrap();
    core.hook(&id, hook("idle", json!({}), 13.0)).unwrap();
    let session = core.get_agent(&id).unwrap();
    assert_eq!(session.ext.get(STUB_ID), Some(&second));
    assert_eq!(session.ext.get("other"), Some(&json!({"x": 1})));
    assert_eq!(session.state, LlmEngineState::Idle);

    assert_eq!(data_lines(&h), [STUB_ID, STUB_ID]);
    assert_eq!(state_lines(&h), ["starting → idle"]);
}

/// `waiting_on` rides with `Waiting`: changing what is awaited is a state change of its own, any
/// other state clears it, and the record carries it only while it is set.
#[test]
fn waiting_on_lives_only_while_waiting() {
    require_tmux!();
    let h = Harness::new();
    let core = h.open_with_engine();
    let id = core.create_agent(agent("a", &h.repository("a"))).unwrap();
    let waiting_on = |core: &tx_core::TxCore| core.get_agent(&id).unwrap().waiting_on;
    let operator = json!({"waiting_on": {"operator": true}});
    let shell = json!({"waiting_on": {"shells": 1}});

    core.hook(&id, hook("idle", json!({}), 10.0)).unwrap();
    assert_eq!(waiting_on(&core), None);
    core.hook(&id, hook("working", json!({}), 11.0)).unwrap();
    assert_eq!(waiting_on(&core), None);
    core.hook(&id, hook("waiting", operator.clone(), 12.0))
        .unwrap();
    // The same state and waiting_on again: nothing is written or logged.
    core.hook(&id, hook("waiting", operator.clone(), 13.0))
        .unwrap();
    assert_eq!(waiting_on(&core), Some(WaitingOn::operator()));
    let record = String::from_utf8(h.record_bytes(&id)).unwrap();
    assert!(record.contains(r#""operator": true"#), "{record}");
    // A waiting_on on a state other than `Waiting` is dropped.
    core.hook(&id, hook("working", operator.clone(), 14.0))
        .unwrap();
    assert_eq!(waiting_on(&core), None);
    core.hook(&id, hook("waiting", operator, 15.0)).unwrap();
    core.hook(&id, hook("waiting", shell, 16.0)).unwrap();
    // No waiting_on given: cleared.
    core.hook(&id, hook("waiting", json!({}), 17.0)).unwrap();
    assert_eq!(waiting_on(&core), None);

    assert_eq!(
        state_lines(&h),
        [
            "starting → idle",
            "idle → working",
            "working → waiting · needs you",
            "waiting · needs you → working",
            "working → waiting · needs you",
            "waiting · needs you → waiting · 1 shell",
            "waiting · 1 shell → waiting",
        ]
    );

    core.hook(&id, hook("waiting", json!({"waiting_on": {"operator": true}}), 18.0))
        .unwrap();
    let stopped = core.stop_agent(&id).unwrap();
    assert_eq!(stopped.state, LlmEngineState::Ended);
    assert_eq!(stopped.waiting_on, None);
    let record = String::from_utf8(h.record_bytes(&id)).unwrap();
    assert!(!record.contains("waiting_on"), "{record}");
}

#[test]
fn an_exited_agent_reads_ended() {
    require_tmux!();
    let h = Harness::new();
    let core = h.open_with_engine();
    let id = core.create_agent(agent("a", &h.repository("a"))).unwrap();
    core.hook(&id, hook("working", json!({}), 10.0)).unwrap();
    let live = core.get_execution_location(&id).unwrap();
    h.tmux_ok(&["kill-session", "-t", &live.session_target]);
    core.refresh_all().unwrap();
    let session = core.get_agent(&id).unwrap();
    assert_eq!(session.state, LlmEngineState::Ended);
}

#[test]
fn a_hook_for_an_unregistered_engine_is_ignored() {
    require_tmux!();
    let h = Harness::new();
    let id = h
        .open_with_engine()
        .create_agent(agent("a", &h.repository("a")))
        .unwrap();
    let bare = h.open();
    assert_eq!(bare.hook(&id, hook("idle", json!({}), 1.0)).unwrap(), None);
    assert_eq!(bare.get_agent(&id).unwrap().state, LlmEngineState::Starting);
}

#[test]
fn a_hook_for_an_unknown_session_is_not_found() {
    let h = Harness::new();
    let core = h.open_with_engine();
    let id = "nope".parse().unwrap();
    assert!(matches!(
        core.hook(&id, hook("idle", json!({}), 1.0)),
        Err(tx_core::CoreError::NotFound(_))
    ));
}

#[test]
fn every_write_stamps_last_modified_at() {
    require_tmux!();
    let h = Harness::new();
    let core = h.open_with_engine();
    let id = core.create_agent(agent("a", &h.repository("a"))).unwrap();
    let created = core.get_agent(&id).unwrap();
    assert!(created.last_modified_at >= created.created_at);
    let pause = || std::thread::sleep(std::time::Duration::from_millis(5));

    pause();
    let renamed = core.rename_agent(&id, "b").unwrap();
    assert!(
        renamed.last_modified_at > created.last_modified_at,
        "rename"
    );
    pause();
    let tagged = core.set_agent_tags(&id, vec!["t".into()]).unwrap();
    assert!(tagged.last_modified_at > renamed.last_modified_at, "tag");
    pause();
    core.hook(&id, hook("idle", json!({}), 1.0)).unwrap();
    let changed = core.get_agent(&id).unwrap();
    assert!(
        changed.last_modified_at > tagged.last_modified_at,
        "state change"
    );
    pause();
    // A hook that changes nothing writes nothing.
    core.hook(&id, hook("idle", json!({}), 2.0)).unwrap();
    let unchanged = core.get_agent(&id).unwrap();
    assert_eq!(unchanged.last_modified_at, changed.last_modified_at);
    pause();
    let stopped = core.stop_agent(&id).unwrap();
    assert!(stopped.last_modified_at > changed.last_modified_at, "stop");
}

/// Rewrites the record as one that ended before `ended_at`, last written at `last_modified_at`.
fn without_ended_at(h: &Harness, id: &AgentId, last_modified_at: f64) {
    let mut record: serde_json::Value = serde_json::from_slice(&h.record_bytes(id)).unwrap();
    record.as_object_mut().unwrap().remove("ended_at");
    record["last_modified_at"] = json!(last_modified_at);
    let path = h.data_dir().join(format!("agents/{id}/agent.json"));
    std::fs::write(path, record.to_string()).unwrap();
}

#[test]
fn a_write_after_the_end_keeps_ended_at() {
    require_tmux!();
    let h = Harness::new();
    let core = h.open_with_engine();
    let id = core.create_agent(agent("a", &h.repository("a"))).unwrap();
    let ended_at = core.stop_agent(&id).unwrap().ended_at;
    assert!(ended_at.is_some());

    let tag = || drop(core.set_agent_tags(&id, vec!["t".into()]).unwrap());
    let rename = || {
        let name = core.get_agent(&id).unwrap().name + "x";
        core.rename_agent(&id, &name).unwrap();
    };
    let update_ext = || {
        core.update_ext(&id, "edit", |value| {
            *value = json!({ "group": value["group"].as_str().unwrap_or("").to_owned() + "g" });
        })
        .unwrap();
    };
    let writes: [(&str, &dyn Fn()); 3] =
        [("tag", &tag), ("rename", &rename), ("update_ext", &update_ext)];

    for (label, write) in writes {
        write();
        assert_eq!(core.get_agent(&id).unwrap().ended_at, ended_at, "{label}");
    }
    // A record from before `ended_at` keeps the time it showed until its first later write.
    for (label, write) in writes {
        without_ended_at(&h, &id, 1000.0);
        write();
        let written = core.get_agent(&id).unwrap();
        assert_eq!(written.ended_at, Some(1000.0), "old record, {label}");
        assert!(written.last_modified_at > 1000.0, "old record, {label}");
    }
}

#[test]
fn every_way_to_end_stamps_ended_at_and_a_respawn_clears_it() {
    require_tmux!();
    let h = Harness::new();
    let core = h.open_with_engine();
    let before = tx_core::events::now();
    let stamped = |id: &AgentId, way: &str| {
        let ended_at = core.get_agent(id).unwrap().ended_at;
        assert!(
            ended_at.is_some_and(|at| at >= before),
            "{way}: {ended_at:?}"
        );
    };
    // `data`: the record names its conversation, which a respawn needs.
    let options = CreateOptions::new(
        "stopped",
        h.repository("stopped"),
        LaunchOptions::agent(STUB_KIND)
            .initial_prompt("start")
            .option("model", "data"),
    );
    let stopped = core.create_agent(options).unwrap();
    assert_eq!(core.get_agent(&stopped).unwrap().ended_at, None);
    core.stop_agent(&stopped).unwrap();
    stamped(&stopped, "stop");

    // Respawned: running again, and the next end replaces the earlier one.
    without_ended_at(&h, &stopped, 1000.0);
    core.set_agent_tags(&stopped, vec!["t".into()]).unwrap();
    assert_eq!(core.respawn_agent(&stopped).unwrap().ended_at, None);
    core.stop_agent(&stopped).unwrap();
    stamped(&stopped, "stop after a respawn");

    // As Claude's `SessionEnd` does.
    let hooked = core
        .create_agent(agent("hooked", &h.repository("hooked")))
        .unwrap();
    core.hook(&hooked, hook("ended", json!({}), 1.0)).unwrap();
    stamped(&hooked, "hook");

    let vanished = core
        .create_agent(agent("vanished", &h.repository("vanished")))
        .unwrap();
    h.tmux_ok(&["kill-session", "-t", "=vanished"]);
    core.refresh_agent(&vanished).unwrap();
    stamped(&vanished, "refresh");
}
