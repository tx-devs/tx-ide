//! [`Tx`]: every side effect the dispatcher has on agents and the inbox, behind one trait so the
//! flows run in tests against a fake. [`CoreTx`] is the real one: records are read in-process
//! from the core; agents are forked, typed into, tagged and stopped through the core as `tx`
//! does; an answering agent goes through `tx create` (so the `agent:` defaults of the config
//! apply), and a confirmed spawn is a TX-ASSISTANT job that runs `tx create` itself; the inbox is the `inbox` plugin's CLI, skipped when the plugin is not active. An agent's last reply
//! is read from its transcript (`TxCore::conversation`) with the inbox's W0-A classifier.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::Value;
use tx_core::state::{IdleReason, LlmEngineState};
use tx_core::{
    Agent, CoreError, CreateOptions, EngineKind, ForkOptions, LaunchOptions, SendOptions, Sender,
    TxCore,
};

use crate::settings::AskLaunch;
use crate::types::{DispatchId, ForkKind};
use crate::{Error, Result};

/// Where dispatch says a message came from (`<from-user session="dispatch">`).
pub const VIA: &str = "dispatch";
/// The tag of IDE-chore job agents.
pub const JOB_TAG: &str = "dispatch-job";
/// The tag of the temporary agents that answer global questions.
pub const ASK_TAG: &str = "dispatch-ask";
/// Tags that identify throwaway dispatch helper agents whose linked worktrees may be cleaned up.
pub const HELPER_TAGS: [&str; 4] = [ASK_TAG, JOB_TAG, ForkKind::Qa.tag(), ForkKind::Change.tag()];
/// The `inbox` plugin's verb.
const INBOX_VERB: &str = "inbox";

/// What the dispatcher reads of an agent record.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentInfo {
    pub id: String,
    pub name: String,
    pub state: LlmEngineState,
    pub idle_reason: Option<IdleReason>,
    pub working_directory: PathBuf,
    pub tags: Vec<String>,
    pub parent_id: Option<String>,
    pub created_at: f64,
    pub last_activity_at: Option<f64>,
    /// `claude`, `codex`, …
    pub engine: String,
    /// The model it was launched with (its engine data's `model`); `None`: the engine's default.
    pub model: Option<String>,
}

impl AgentInfo {
    pub fn from_agent(agent: &Agent) -> Self {
        Self {
            id: agent.id.to_string(),
            name: agent.name.clone(),
            state: agent.state,
            idle_reason: agent.idle_reason,
            working_directory: agent.working_directory.clone(),
            tags: agent.tags.clone(),
            parent_id: agent.parent_id.as_ref().map(ToString::to_string),
            created_at: agent.created_at,
            last_activity_at: agent.last_activity_at,
            engine: agent.engine.to_string(),
            model: agent
                .ext
                .get(agent.engine.as_str())
                .and_then(|data| data.get("model"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }

    /// `idle`, `waiting` (idle on the operator), `working`, `starting` or `ended`.
    pub fn state_label(&self) -> &'static str {
        match (self.state, self.idle_reason) {
            (LlmEngineState::Idle, Some(IdleReason::Waiting)) => "waiting",
            (state, _) => state.as_str(),
        }
    }
}

/// An open inbox item, as `tx inbox ls --json` lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct InboxItem {
    pub id: String,
    /// `agent:<name>`, or `dispatch:<id>` for a dispatch item.
    pub key: String,
    pub agent: String,
    pub kind: String,
    pub summary: String,
}

/// A dispatch item for the inbox, keyed by its dispatch id so it never replaces the agent's own
/// state item. Kept on [`Tx`] for backwards compatibility; dispatch decisions live in dispatch.
#[derive(Clone, Debug, PartialEq)]
pub struct InboxPost {
    pub dispatch_id: DispatchId,
    /// The agent it is about; `dispatch` when none.
    pub agent: String,
    pub kind: &'static str,
    pub summary: String,
}

pub trait Tx {
    /// The running agents, checked live.
    fn agents(&self) -> Result<Vec<AgentInfo>>;
    /// The running agent called `name`, else its latest ended record, checked live; `None` when
    /// there is none.
    fn agent(&self, name: &str) -> Result<Option<AgentInfo>>;
    /// Typed into `agent` as the operator, via dispatch.
    fn send(&self, agent: &str, text: &str) -> Result<()>;
    /// `tx fork <source> --name <name> --tag <tag> --prompt <prompt>`.
    fn fork(&self, source: &str, name: &str, tag: &str, prompt: &str) -> Result<AgentInfo>;
    /// A fresh headless TX-ASSISTANT job (COMMON + TX-ASSISTANT, in the assistant's home).
    fn job(&self, name: &str, prompt: &str) -> Result<AgentInfo>;
    /// `tx create <name> --cwd <assistant home> --tag dispatch-ask --agent <agent> --role COMMON
    /// [--model M] [--effort E] --prompt <prompt>`: a light temporary agent that answers one
    /// global question.
    fn ask(&self, name: &str, prompt: &str, launch: AskLaunch<'_>) -> Result<AgentInfo>;
    /// The final reply of `agent`'s current turn, read from its transcript; `None` while there is
    /// none (still working, not flushed yet, an unsupported engine, no transcript).
    fn last_reply(&self, agent: &str) -> Option<String>;
    /// Replaces `agent`'s tags.
    fn set_tags(&self, agent: &str, tags: Vec<String>) -> Result<()>;
    fn stop(&self, agent: &str) -> Result<()>;
    /// Best-effort removal of a throwaway helper's linked git worktree after `stop`. Never fails
    /// or removes real operator agent worktrees.
    fn remove_worktree(&self, agent: &str) -> bool;
    /// The open inbox items; none when the inbox plugin is not there.
    fn inbox_items(&self) -> Vec<InboxItem>;
    /// Best effort: nothing happens when the inbox plugin is not there.
    fn inbox_post(&self, post: &InboxPost);
    /// Best effort: dismisses the open `dispatch:<id>` item, so a thread the operator resolved
    /// (confirm, redirect, close-thread) no longer asks for a reply. Nothing happens when there
    /// is none or the inbox plugin is not there.
    fn inbox_resolve(&self, dispatch_id: DispatchId);
}

/// The open inbox item of dispatch thread `dispatch_id`, if any.
pub fn dispatch_item(items: &[InboxItem], dispatch_id: DispatchId) -> Option<&InboxItem> {
    let key = format!("dispatch:{dispatch_id}");
    items.iter().find(|item| item.key == key)
}

/// `tx <cli arguments> <arguments>`: how a plugin program runs tx again.
pub fn tx_command(core: &TxCore, arguments: &[&str]) -> Command {
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command.args(core.config().cli_arguments());
    command.args(arguments);
    command
}

pub struct CoreTx<'a> {
    core: &'a TxCore,
}

impl<'a> CoreTx<'a> {
    pub fn new(core: &'a TxCore) -> Self {
        Self { core }
    }

    fn id(&self, name: &str) -> Result<tx_core::AgentId> {
        Ok(self.core.resolve(name)?)
    }

    fn info(&self, id: &tx_core::AgentId) -> Result<AgentInfo> {
        Ok(AgentInfo::from_agent(&self.core.get_agent(id)?))
    }

    /// The `inbox` plugin is active: its verb is in the core (as a proxy to its program).
    fn has_inbox(&self) -> bool {
        self.core.verb(INBOX_VERB).is_some()
    }

    /// `tx <arguments>`: stdout, or `Err` naming the command and its stderr.
    fn run_tx(&self, arguments: &[&str]) -> Result<String> {
        let output = tx_command(self.core, arguments)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| Error::failed(format!("tx {}: {error}", arguments[0])))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
        }
        Err(Error::failed(format!(
            "tx {}: {}",
            arguments[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

impl Tx for CoreTx<'_> {
    /// Refreshed first: a record whose tmux session is gone (an agent that died while
    /// `starting`) reads `ended`, not its stale state.
    fn agents(&self) -> Result<Vec<AgentInfo>> {
        let (records, _skipped) = self.core.refresh_all_records()?;
        Ok(records
            .iter()
            .filter(|agent| agent.state != LlmEngineState::Ended)
            .map(AgentInfo::from_agent)
            .collect())
    }

    /// Refreshed first, as [`Tx::agents`].
    fn agent(&self, name: &str) -> Result<Option<AgentInfo>> {
        match self.core.resolve(name) {
            Ok(id) => Ok(Some(AgentInfo::from_agent(
                self.core.refresh_agent(&id)?.agent(),
            ))),
            Err(CoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn send(&self, agent: &str, text: &str) -> Result<()> {
        let options = SendOptions::from(Sender::User {
            via: Some(VIA.to_owned()),
        });
        self.core.send_message(&self.id(agent)?, text, options)?;
        Ok(())
    }

    fn fork(&self, source: &str, name: &str, tag: &str, prompt: &str) -> Result<AgentInfo> {
        let options = ForkOptions::new(prompt).name(name).tags([tag]);
        let id = self.core.fork_agent(&self.id(source)?, options)?;
        self.info(&id)
    }

    fn job(&self, name: &str, prompt: &str) -> Result<AgentInfo> {
        let launch = LaunchOptions::agent(EngineKind::CLAUDE)
            .profile([tx_assistant::COMMON_ROLE, tx_assistant::ROLE])
            .option("model", tx_assistant::DEFAULT_MODEL)
            .option("effort", tx_assistant::DEFAULT_EFFORT)
            .initial_prompt(prompt);
        let home = tx_assistant::ensure_home(self.core)?;
        let id = self
            .core
            .create_agent(CreateOptions::new(name, home, launch).tags([JOB_TAG]))?;
        self.info(&id)
    }

    fn ask(&self, name: &str, prompt: &str, launch: AskLaunch<'_>) -> Result<AgentInfo> {
        let home = tx_assistant::ensure_home(self.core)?;
        let home = home.to_string_lossy();
        let mut arguments = vec![
            "create",
            name,
            "--cwd",
            &home,
            "--tag",
            ASK_TAG,
            "--agent",
            launch.agent,
            "--role",
            tx_assistant::COMMON_ROLE,
        ];
        if let Some(model) = launch.model {
            arguments.extend(["--model", model]);
        }
        if let Some(effort) = launch.effort {
            arguments.extend(["--effort", effort]);
        }
        arguments.extend(["--prompt", prompt]);
        let id = self.run_tx(&arguments)?;
        self.info(&self.id(id.trim())?)
    }

    fn last_reply(&self, agent: &str) -> Option<String> {
        use tx_inbox::last_reply::{Engine, TAIL_BUDGET, read_tail, scan, select};
        let id = self.core.resolve(agent).ok()?;
        let record = self.core.refresh_agent(&id).ok()?.agent().clone();
        let engine = Engine::of(&record.engine)?;
        let conversation = self.core.conversation(&id).ok()??;
        let (bytes, truncated) = read_tail(&conversation.transcript_path, TAIL_BUDGET).ok()?;
        select(
            &scan(engine, &bytes, truncated),
            record.state,
            record.idle_reason,
        )
        .ok()
        .map(|candidate| candidate.text)
    }

    fn set_tags(&self, agent: &str, tags: Vec<String>) -> Result<()> {
        self.core.set_agent_tags(&self.id(agent)?, tags)?;
        Ok(())
    }

    fn stop(&self, agent: &str) -> Result<()> {
        self.core.stop_agent(&self.id(agent)?)?;
        Ok(())
    }

    fn remove_worktree(&self, agent: &str) -> bool {
        let Ok(id) = self.core.resolve(agent) else {
            return false;
        };
        let Ok(record) = self.core.get_agent(&id) else {
            return false;
        };
        let is_helper = record
            .tags
            .iter()
            .any(|tag| HELPER_TAGS.contains(&tag.as_str()));
        if !is_helper {
            return false;
        }
        crate::git::remove_linked_worktree(&record.working_directory)
    }

    fn inbox_items(&self) -> Vec<InboxItem> {
        if !self.has_inbox() {
            return Vec::new();
        }
        match self.run_tx(&["inbox", "ls", "--json"]) {
            Ok(text) => parse_inbox_items(&text),
            Err(_) => Vec::new(),
        }
    }

    fn inbox_post(&self, post: &InboxPost) {
        if !self.has_inbox() {
            return;
        }
        let dispatch_id = post.dispatch_id.to_string();
        let meta = serde_json::json!({ "dispatch_id": post.dispatch_id }).to_string();
        let posted = self.run_tx(&[
            "inbox",
            "post",
            "--agent",
            &post.agent,
            "--kind",
            post.kind,
            "--summary",
            &post.summary,
            "--dispatch-id",
            &dispatch_id,
            "--meta",
            &meta,
        ]);
        if let Err(error) = posted {
            let first_line = error
                .to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned();
            eprintln!(
                "tx dispatch: inbox post #{}: {first_line}",
                post.dispatch_id
            );
        }
    }

    fn inbox_resolve(&self, dispatch_id: DispatchId) {
        let items = self.inbox_items();
        let Some(item) = dispatch_item(&items, dispatch_id) else {
            return;
        };
        if let Err(error) = self.run_tx(&["inbox", "dismiss", &item.id]) {
            let first_line = error
                .to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned();
            eprintln!("tx dispatch: inbox dismiss #{dispatch_id}: {first_line}");
        }
    }
}

/// `tx inbox ls --json`: another plugin's output, read leniently. An item missing a field is
/// skipped; ids may be numbers or strings.
pub fn parse_inbox_items(text: &str) -> Vec<InboxItem> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let field = |item: &Value, key: &str| match &item[key] {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    items
        .iter()
        .filter_map(|item| {
            Some(InboxItem {
                id: field(item, "id")?,
                key: field(item, "key").unwrap_or_default(),
                agent: field(item, "agent")?,
                kind: field(item, "kind").unwrap_or_default(),
                summary: field(item, "summary").unwrap_or_default(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_items_are_read_leniently() {
        let items = parse_inbox_items(
            r#"[{"id": 17, "agent": "alpha", "kind": "waiting", "summary": "needs a decision"},
                {"id": "b", "key": "dispatch:4", "agent": "beta"},
                {"agent": "no-id"}]"#,
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "17");
        assert_eq!(
            dispatch_item(&items, 4).map(|item| item.id.as_str()),
            Some("b")
        );
        assert_eq!(dispatch_item(&items, 17), None);
        assert_eq!(items[0].summary, "needs a decision");
        assert_eq!(items[1].kind, "");
        assert!(parse_inbox_items("tx: not a verb").is_empty());
    }
}
