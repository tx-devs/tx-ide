//! The `state-changed` sink: optionally turns agent state transitions into items (disabled by
//! default: `finished: none`, `waiting: false`), and closes existing state items when their agent
//! works again or ends. The event carries only the agent's id (`{ts,type,id,name,actor,detail}`),
//! so its fresh record says what changed. It never waits: one bounded transcript read, one store
//! write, the status line.
//!
//! - idle, waiting (when `settings.waiting` is `true`): a `waiting` item, summarised by
//!   [`last_reply`].
//! - idle, finished after working, for the agents `settings.finished` covers (`own`: the
//!   operator's, the assistant's and dispatch jobs' starts; `all`; or `none`): a `done` item,
//!   unless the agent posted an open item itself (its own words beat a transcript excerpt). The
//!   dispatcher's temporary helpers ([`HELPER_TAGS`]) never get one.
//! - working again, or ended: its open state item closes (`answered` / `dismissed`).

use tx_client::tmux::Ui;
use tx_core::{Agent, CoreConfig, Event, EventSink, IdleReason, LlmEngineState, TxCore};

use crate::bar;
use crate::last_reply::last_reply;
use crate::service::{state_meta, store};
use crate::settings::{Finished, Settings};
use crate::store::{Kind, Post, Priority, Source, Status};

/// What marks the assistant's session (`tx_assistant::TAG` and `ROLE`), repeated as attention
/// does so that this plugin does not link the assistant.
const ASSISTANT_TAG: &str = "tx-system";
const ASSISTANT_ROLE: &str = "TX-ASSISTANT";
/// The dispatcher's temporary helper agents (answering agents, Q&A forks, IDE jobs), repeated
/// here so that this plugin does not link dispatch.
pub const HELPER_TAGS: [&str; 3] = ["dispatch-ask", "dispatch-qa", DISPATCH_JOB_TAG];
/// Dispatch's IDE and spawn jobs: helpers themselves, but what they start is the operator's.
const DISPATCH_JOB_TAG: &str = "dispatch-job";

/// Whether `agent` is one of the dispatcher's temporary helpers.
pub fn is_helper(agent: &Agent) -> bool {
    agent
        .tags
        .iter()
        .any(|tag| HELPER_TAGS.contains(&tag.as_str()))
}

pub struct Sink {
    settings: Settings,
    config: CoreConfig,
}

impl Sink {
    pub fn new(settings: Settings, config: CoreConfig) -> Self {
        Self { settings, config }
    }

    fn handle(&self, event: &Event) -> Result<(), String> {
        let core = TxCore::open(self.config.clone()).map_err(|error| error.to_string())?;
        let agent = core
            .get_agent(&event.id)
            .map_err(|error| error.to_string())?;
        let finished_covers = !is_helper(&agent)
            && match self.settings.finished {
                Finished::All => true,
                Finished::None => false,
                Finished::Own => is_own(&core, &agent)?,
            };
        let change = change_for(
            &agent,
            worked(event),
            finished_covers,
            self.settings.waiting,
        );
        let Some(change) = change else {
            return Ok(());
        };
        let summary = match change {
            Change::Upsert(_) => Some(last_reply(&core, &agent)),
            Change::Resolve(..) => None,
        };
        let now = tx_core::events::now();
        let inbox = store(&core)
            .update(|inbox| {
                match change {
                    Change::Upsert(kind) => {
                        let reply = summary.expect("read for an upsert");
                        let open = inbox.open_index(&format!("agent:{}", agent.name));
                        if kind == Kind::Done
                            && let Some(index) = open
                            && inbox.items[index].source == Source::Post
                        {
                            if inbox.items[index].prompt.is_none() {
                                inbox.items[index].prompt = reply.prompt;
                            }
                            return inbox.clone();
                        }
                        inbox.upsert(
                            Post {
                                agent: agent.name.clone(),
                                agent_id: Some(agent.id.to_string()),
                                kind,
                                summary: reply.summary.clone(),
                                title: None,
                                prompt: reply.prompt.clone(),

                                artifacts: Vec::new(),
                                priority: Priority::Normal,
                                meta: Some(state_meta(reply.is_fallback())),
                                source: Source::State,
                            },
                            now,
                        );
                    }
                    Change::Resolve(status, note) => {
                        inbox.resolve_state_item(&agent.name, status, now, note);
                    }
                }
                inbox.clone()
            })
            .map_err(|error| error.to_string())?;
        bar::refresh(&Ui::from_core(&core), &inbox);
        Ok(())
    }
}

/// What an agent's fresh record asks of the inbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Upsert(Kind),
    Resolve(Status, &'static str),
}

/// The change for `agent` after a state event; `worked`: the event left `working`;
/// `finished_covers`: the `finished` setting covers this agent; `waiting_covers`: the `waiting`
/// setting is enabled.
pub fn change_for(
    agent: &Agent,
    worked: bool,
    finished_covers: bool,
    waiting_covers: bool,
) -> Option<Change> {
    match (agent.state, agent.idle_reason) {
        (LlmEngineState::Idle, Some(IdleReason::Waiting)) => {
            waiting_covers.then_some(Change::Upsert(Kind::Waiting))
        }
        (LlmEngineState::Idle, _) => {
            (worked && finished_covers).then_some(Change::Upsert(Kind::Done))
        }
        (LlmEngineState::Working, _) => {
            Some(Change::Resolve(Status::Answered, "agent working again"))
        }
        (LlmEngineState::Ended, _) => Some(Change::Resolve(Status::Dismissed, "agent ended")),
        (LlmEngineState::Starting, _) => None,
    }
}

/// Whether `event` is a state change away from `working`: its detail is `<from> → <to>`.
fn worked(event: &Event) -> bool {
    event.detail.starts_with(LlmEngineState::Working.as_str())
}

/// Whether the operator started `agent`: nobody did it for them, or the assistant did.
fn is_own(core: &TxCore, agent: &Agent) -> Result<bool, String> {
    match &agent.parent_id {
        None => Ok(true),
        Some(parent) => core
            .get_agent(parent)
            .map(|parent| starts_for_the_operator(&parent))
            .map_err(|error| error.to_string()),
    }
}

/// Whether what `parent` starts is the operator's own: the assistant, and dispatch's jobs (a
/// confirmed spawn is a `dispatch-job` that runs `tx create` for the operator).
pub fn starts_for_the_operator(parent: &Agent) -> bool {
    let assistant = parent.tags.iter().any(|tag| tag == ASSISTANT_TAG)
        && parent.roles.iter().any(|role| role == ASSISTANT_ROLE);
    assistant || parent.tags.iter().any(|tag| tag == DISPATCH_JOB_TAG)
}

impl EventSink for Sink {
    fn on_event(&self, event: &Event) {
        if let Err(error) = self.handle(event) {
            eprintln!("tx inbox: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tx_core::AgentId;

    use super::*;

    fn agent(state: LlmEngineState, idle_reason: Option<IdleReason>) -> Agent {
        Agent {
            id: "id-alpha".parse::<AgentId>().unwrap(),
            name: "alpha".into(),
            engine: tx_core::EngineKind::CLAUDE,
            working_directory: PathBuf::from("/r"),
            roles: vec![],
            definition: None,
            state,
            idle_reason,
            created_at: 1.0,
            last_modified_at: 1.0,
            last_activity_at: None,
            tags: vec![],
            env: Vec::new(),
            parent_id: None,
            ext: Default::default(),
            other: Default::default(),
        }
    }

    #[test]
    fn what_each_state_asks_of_the_inbox() {
        let waiting = agent(LlmEngineState::Idle, Some(IdleReason::Waiting));
        assert_eq!(change_for(&waiting, false, false, false), None);
        assert_eq!(
            change_for(&waiting, false, false, true),
            Some(Change::Upsert(Kind::Waiting))
        );
        let finished = agent(LlmEngineState::Idle, Some(IdleReason::Finished));
        assert_eq!(
            change_for(&finished, true, true, false),
            Some(Change::Upsert(Kind::Done))
        );
        // idle straight from starting, or not covered by `finished`: nothing
        assert_eq!(change_for(&finished, false, true, false), None);
        assert_eq!(change_for(&finished, true, false, false), None);
        // no reason reads as finished, as attention does
        let unknown = agent(LlmEngineState::Idle, None);
        assert_eq!(
            change_for(&unknown, true, true, false),
            Some(Change::Upsert(Kind::Done))
        );
        let working = agent(LlmEngineState::Working, None);
        assert_eq!(
            change_for(&working, false, false, false),
            Some(Change::Resolve(Status::Answered, "agent working again"))
        );
        let ended = agent(LlmEngineState::Ended, None);
        assert_eq!(
            change_for(&ended, false, false, false),
            Some(Change::Resolve(Status::Dismissed, "agent ended"))
        );
        assert_eq!(
            change_for(&agent(LlmEngineState::Starting, None), false, true, true),
            None
        );
    }

    #[test]
    fn default_settings_create_zero_state_items_and_still_resolve_existing() {
        let directory = tempfile::Builder::new()
            .prefix("tx-inbox-sink-")
            .tempdir_in("/tmp")
            .unwrap();
        let config = CoreConfig::new(tx_core::Directories::under(directory.path().join("state")));
        let core = TxCore::open(config.clone()).unwrap();
        let agents_store = tx_core::AgentStore::new(core.config().directories.data.join("agents"));
        let sink = Sink::new(Settings::default(), config);

        let waiting = agent(LlmEngineState::Idle, Some(IdleReason::Waiting));
        agents_store.save(&waiting).unwrap();
        sink.on_event(&Event::new(
            tx_core::EventType::StateChanged,
            waiting.id.clone(),
            waiting.name.clone(),
            None,
            "working → idle",
        ));
        assert!(store(&core).read().unwrap().items.is_empty());

        let finished = agent(LlmEngineState::Idle, Some(IdleReason::Finished));
        agents_store.save(&finished).unwrap();
        sink.on_event(&Event::new(
            tx_core::EventType::StateChanged,
            finished.id.clone(),
            finished.name.clone(),
            None,
            "working → idle",
        ));
        assert!(store(&core).read().unwrap().items.is_empty());

        // An existing state item (e.g. if the operator had opted in) still resolves when the
        // agent works again.
        store(&core)
            .update(|inbox| {
                inbox.upsert(
                    Post {
                        agent: "alpha".into(),
                        agent_id: Some(waiting.id.to_string()),
                        kind: Kind::Waiting,
                        title: None,
                        summary: "Waiting.".into(),
                        prompt: None,
                        artifacts: Vec::new(),
                        priority: Priority::Normal,
                        meta: Some(state_meta(false)),
                        source: Source::State,
                    },
                    3.0,
                );
            })
            .unwrap();
        let working = agent(LlmEngineState::Working, None);
        agents_store.save(&working).unwrap();
        sink.on_event(&Event::new(
            tx_core::EventType::StateChanged,
            working.id.clone(),
            working.name.clone(),
            None,
            "idle → working",
        ));
        let items = store(&core).read().unwrap().items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, Status::Answered);
    }

    #[test]
    fn the_dispatchers_helpers_are_told_apart_by_tag() {
        let mut helper = agent(LlmEngineState::Idle, Some(IdleReason::Finished));
        assert!(!is_helper(&helper));
        for tag in HELPER_TAGS {
            helper.tags = vec!["other".to_owned(), tag.to_owned()];
            assert!(is_helper(&helper), "{tag}");
        }
        helper.tags = vec!["dispatch-change".to_owned()];
        assert!(
            !is_helper(&helper),
            "a change fork is real work, reported as usual"
        );
    }

    #[test]
    fn the_assistant_and_dispatch_jobs_start_agents_for_the_operator() {
        let mut parent = agent(LlmEngineState::Idle, None);
        assert!(
            !starts_for_the_operator(&parent),
            "another agent's fork is not the operator's"
        );
        parent.tags = vec!["dispatch-job".to_owned()];
        assert!(starts_for_the_operator(&parent), "a dispatch spawn job");
        parent.tags = vec![ASSISTANT_TAG.to_owned()];
        assert!(
            !starts_for_the_operator(&parent),
            "the tag alone is not the assistant"
        );
        parent.roles = vec![ASSISTANT_ROLE.to_owned()];
        assert!(starts_for_the_operator(&parent), "the assistant");
    }
}
