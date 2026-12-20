//! The operations every front end shares (the verbs, the message viewer): they read and write
//! the [`Store`] and reach the agents through the core.

use serde_json::{Value, json};
use tx_client::message::{resolve_via, send_as_operator};
use tx_client::tmux::Ui;
use tx_core::{Agent, LlmEngineState, TxCore};

use crate::PLUGIN_ID;
use crate::bar;
use crate::last_reply::last_reply;
use crate::store::{Inbox, Item, Post, Source, Status, Store};

/// A state summary that came from the agent's state, not its transcript, is retried this long
/// (seconds) after it was written: an engine's stop hook can run before its transcript flush.
pub const FALLBACK_RETRY_SECONDS: f64 = 60.0;
/// What `snooze` defaults to, in minutes.
pub const DEFAULT_SNOOZE_MINUTES: f64 = 60.0;
const SUMMARY_SOURCE: &str = "summary_source";
const FALLBACK: &str = "fallback";
/// The `via` of a reply sent from outside any view.
const VIA: &str = "inbox";

pub fn store(core: &TxCore) -> Store {
    Store::new(core.config().plugin_data_dir(PLUGIN_ID))
}

/// The `meta` of a state item: where its summary came from.
pub fn state_meta(fallback: bool) -> Value {
    json!({ SUMMARY_SOURCE: if fallback { FALLBACK } else { "transcript" } })
}

fn is_fallback(item: &Item) -> bool {
    item.meta
        .as_ref()
        .and_then(|meta| meta.get(SUMMARY_SOURCE))
        .is_some_and(|source| source == FALLBACK)
}

/// The agent record `agent_id` names, if it is still there.
pub fn agent_of(core: &TxCore, agent_id: &str) -> Option<Agent> {
    core.resolve(agent_id)
        .and_then(|id| core.get_agent(&id))
        .ok()
}

/// Brings the items up to date with the agents, for every reader: snoozes that are due wake;
/// state items whose agent works again or has ended close (an event a sink never got); a
/// recent state fallback summary is read again from the transcript, and open items missing
/// `prompt` backfill it while the transcript is readable. Then the status line.
pub fn reconcile(core: &TxCore, store: &Store, now: f64) -> std::io::Result<Inbox> {
    let inbox = store.update(|inbox| {
        inbox.wake(now);
        for index in 0..inbox.items.len() {
            let item = &inbox.items[index];
            if !item.status.is_open() {
                continue;
            }
            let Some(agent_id) = item.agent_id.clone() else {
                continue;
            };
            let needs_prompt = item.prompt.is_none();
            if item.source != Source::State {
                if needs_prompt
                    && let Some(agent) = agent_of(core, &agent_id)
                    && agent.state == LlmEngineState::Idle
                {
                    let reply = last_reply(core, &agent);
                    if reply.prompt.is_some() {
                        inbox.items[index].prompt = reply.prompt;
                    }
                }
                continue;
            }
            let agent_name = item.agent.clone();
            let retry = is_fallback(item) && now - item.updated_at < FALLBACK_RETRY_SECONDS;
            match agent_of(core, &agent_id) {
                None => {
                    inbox.resolve_state_item(
                        &agent_name,
                        Status::Dismissed,
                        now,
                        "agent record gone",
                    );
                }
                Some(agent) => match agent.state {
                    LlmEngineState::Working | LlmEngineState::Starting => {
                        inbox.resolve_state_item(
                            &agent_name,
                            Status::Answered,
                            now,
                            "agent working again",
                        );
                    }
                    LlmEngineState::Ended => {
                        inbox.resolve_state_item(
                            &agent_name,
                            Status::Dismissed,
                            now,
                            "agent ended",
                        );
                    }
                    LlmEngineState::Idle if retry || needs_prompt => {
                        let reply = last_reply(core, &agent);
                        let item = &mut inbox.items[index];
                        if retry && !reply.is_fallback() {
                            item.summary = reply.summary;
                            item.meta = Some(state_meta(false));
                        }
                        if item.prompt.is_none() {
                            item.prompt = reply.prompt;
                        }
                    }
                    LlmEngineState::Idle => {}
                },
            }
        }
        inbox.clone()
    })?;
    bar::refresh(&Ui::from_core(core), &inbox);
    Ok(inbox)
}

/// Adds or updates the item of `post`'s key: the item as it now is.
pub fn post(core: &TxCore, store: &Store, post: Post, now: f64) -> std::io::Result<Item> {
    let (item, inbox) = store.update(|inbox| {
        let id = inbox.upsert(post, now);
        let index = inbox.find(&id).expect("the item just written");
        (inbox.items[index].clone(), inbox.clone())
    })?;
    bar::refresh(&Ui::from_core(core), &inbox);
    Ok(item)
}

/// Moves the item `query` names to `status`, noting why: the item as it now is.
pub fn set_status(
    core: &TxCore,
    store: &Store,
    query: &str,
    status: Status,
    note: Option<String>,
    now: f64,
) -> Result<Item, String> {
    let (item, inbox) = store
        .update(|inbox| {
            let index = inbox.find(query).map_err(|error| error.to_string())?;
            inbox.set_status(index, status, now, note);
            Ok::<_, String>((inbox.items[index].clone(), inbox.clone()))
        })
        .map_err(|error| error.to_string())??;
    bar::refresh(&Ui::from_core(core), &inbox);
    Ok(item)
}

pub fn snooze(
    core: &TxCore,
    store: &Store,
    query: &str,
    minutes: f64,
    now: f64,
) -> Result<Item, String> {
    let (item, inbox) = store
        .update(|inbox| {
            let index = inbox.find(query).map_err(|error| error.to_string())?;
            inbox.snooze(index, now + minutes * 60.0, now);
            Ok::<_, String>((inbox.items[index].clone(), inbox.clone()))
        })
        .map_err(|error| error.to_string())??;
    bar::refresh(&Ui::from_core(core), &inbox);
    Ok(item)
}

/// Answers the item `query` names. An item about a running agent delivers `text` to it as the
/// operator (`<from-user>`), and is `answered`, or `discussing` while the agent still works on
/// something else. Any other item (a dispatch's, an ended agent's) only keeps the reply in its
/// history. The item as it now is.
pub fn reply(
    core: &TxCore,
    store: &Store,
    query: &str,
    text: &str,
    now: f64,
) -> Result<Item, String> {
    let inbox = store.read().map_err(|error| error.to_string())?;
    let index = inbox.find(query).map_err(|error| error.to_string())?;
    let item = &inbox.items[index];
    let agent = item
        .agent_id
        .as_deref()
        .and_then(|agent_id| agent_of(core, agent_id))
        .filter(|agent| agent.state != LlmEngineState::Ended);
    let status = match &agent {
        Some(agent) => {
            let via = resolve_via(core).or_else(|| Some(VIA.to_owned()));
            send_as_operator(core, &agent.id, text, via)
                .map_err(|error| format!("{}: {error}", agent.name))?;
            if agent.state == LlmEngineState::Working {
                Status::Discussing
            } else {
                Status::Answered
            }
        }
        None => Status::Answered,
    };
    let id = item.id.clone();
    set_status(
        core,
        store,
        &id,
        status,
        Some(format!("reply: {text}")),
        now,
    )
}

/// The first item the operator has not dealt with, marked seen: none when the inbox is clear.
pub fn next(core: &TxCore, store: &Store, now: f64) -> Result<Option<Item>, String> {
    let inbox = reconcile(core, store, now).map_err(|error| error.to_string())?;
    let Some(first) = inbox
        .sorted(false)
        .into_iter()
        .find(|item| item.is_active())
    else {
        return Ok(None);
    };
    if first.status == Status::New {
        return set_status(core, store, &first.id.clone(), Status::Seen, None, now).map(Some);
    }
    Ok(Some(first.clone()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::json;
    use tx_core::{
        Agent, AgentId, AgentStore, CoreConfig, Directories, EngineError, EngineKind, IdleReason,
        LaunchPlan, LaunchRequest, LlmEngine, LlmEngineChange, LlmEngineHook, LlmEngineState,
        TxCore,
    };

    use super::*;
    use crate::store::{Kind, Priority};

    struct ClaudeStub;

    impl LlmEngine for ClaudeStub {
        fn on_hook(&self, _: &Agent, _: &LlmEngineHook) -> LlmEngineChange {
            LlmEngineChange::NONE
        }

        fn kind(&self) -> EngineKind {
            EngineKind::CLAUDE
        }

        fn ext_key(&self) -> &'static str {
            "claude"
        }

        fn configure(
            &self,
            _: &Agent,
            options: &serde_json::Value,
        ) -> Result<serde_json::Value, EngineError> {
            Ok(options.clone())
        }

        fn start(&self, _: &LaunchRequest<'_>, _: &str) -> Result<LaunchPlan, EngineError> {
            Ok(LaunchPlan::default())
        }

        fn resume(&self, _: &LaunchRequest<'_>) -> Result<LaunchPlan, EngineError> {
            Ok(LaunchPlan::default())
        }

        fn fork(
            &self,
            _: &LaunchRequest<'_>,
            _: &Agent,
            _: &str,
        ) -> Result<LaunchPlan, EngineError> {
            Ok(LaunchPlan::default())
        }
    }

    #[test]
    fn reconcile_backfills_missing_prompt_from_readable_transcript() {
        let directory = tempfile::Builder::new()
            .prefix("tx-inbox-reconcile-")
            .tempdir_in("/tmp")
            .unwrap();
        let transcript = directory.path().join("claude.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","uuid":"u1","isSidechain":false,"message":{"role":"user","content":"<from-user session=\"dispatch\">Migrate the schema.</from-user>"}}"#,
                "\n",
                r#"{"type":"assistant","uuid":"a1","isSidechain":false,"message":{"id":"m1","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Schema migrated."}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut core = TxCore::open(CoreConfig::new(Directories::under(
            directory.path().join("state"),
        )))
        .unwrap();
        core.register_engine(Box::new(ClaudeStub)).unwrap();

        let mut ext = BTreeMap::new();
        ext.insert(
            "claude".to_owned(),
            json!({
                "conversation_id": "conv-1",
                "transcript_path": transcript.to_string_lossy(),
            }),
        );
        let agent = Agent {
            id: "agent-alpha".parse::<AgentId>().unwrap(),
            name: "alpha".to_owned(),
            engine: EngineKind::CLAUDE,
            working_directory: PathBuf::from("/tmp"),
            roles: Vec::new(),
            definition: None,
            state: LlmEngineState::Idle,
            idle_reason: Some(IdleReason::Finished),
            created_at: 1.0,
            last_modified_at: 1.0,
            last_activity_at: Some(2.0),
            tags: Vec::new(),
            env: Vec::new(),
            parent_id: None,
            ext,
            other: Default::default(),
        };
        AgentStore::new(core.config().directories.data.join("agents"))
            .save(&agent)
            .unwrap();

        let inbox_store = store(&core);
        // Existing open state item from before prompt capture (no fallback retry needed).
        inbox_store
            .update(|inbox| {
                inbox.upsert(
                    Post {
                        agent: "alpha".to_owned(),
                        agent_id: Some(agent.id.to_string()),
                        kind: Kind::Done,
                        title: None,
                        summary: "Schema migrated.".to_owned(),
                        prompt: None,
                        artifacts: Vec::new(),
                        priority: Priority::Normal,
                        meta: Some(state_meta(false)),
                        source: Source::State,
                    },
                    10.0,
                );
            })
            .unwrap();

        let updated = reconcile(&core, &inbox_store, 1000.0).unwrap();
        assert_eq!(
            updated.items[0].prompt.as_deref(),
            Some("Migrate the schema.")
        );

        // Also backfills open posted items missing prompt without closing them.
        inbox_store
            .update(|inbox| {
                inbox.items.clear();
                inbox.upsert(
                    Post {
                        agent: "alpha".to_owned(),
                        agent_id: Some(agent.id.to_string()),
                        kind: Kind::Done,
                        title: Some("Migration complete".to_owned()),
                        summary: "All tables updated.".to_owned(),
                        prompt: None,
                        artifacts: Vec::new(),
                        priority: Priority::Normal,
                        meta: None,
                        source: Source::Post,
                    },
                    20.0,
                );
            })
            .unwrap();
        let updated_post = reconcile(&core, &inbox_store, 1000.0).unwrap();
        assert_eq!(
            updated_post.items[0].prompt.as_deref(),
            Some("Migrate the schema.")
        );
        assert_eq!(updated_post.items[0].status, Status::New);
    }
}
