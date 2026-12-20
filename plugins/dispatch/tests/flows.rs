//! End-to-end flows of the dispatcher against a fake `Tx` (agents in memory, forks as real git
//! worktrees) and a scripted classifier: confirm-first, spawn approval with a parked follow-up,
//! busy-agent forks and merge-back (cherry-pick, conflict-abort, dirty parent, queued merge), Q&A
//! forks, redirects, and queue/cursor idempotency.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use tx_core::state::{IdleReason, LlmEngineState};
use tx_dispatch::route::classifier::{Classifier, ClassifierInput};
use tx_dispatch::settings::AskLaunch;
use tx_dispatch::store::Store;
use tx_dispatch::tx::{AgentInfo, InboxItem, InboxPost, Tx};
use tx_dispatch::types::{
    Action, Classification, ClassifierKind, Correction, Cursor, ForkKind, LedgerEntry,
    ThreadEventKind, ThreadStatus,
};
use tx_dispatch::worker::{self, Dispatcher, Line};
use tx_dispatch::{Error, Result, Settings, ask, fork_merge};

// ----- a fake tx ---------------------------------------------------------------------------------

#[derive(Default)]
struct FakeTx {
    agents: RefCell<Vec<AgentInfo>>,
    sent: RefCell<Vec<(String, String)>>,
    posts: RefCell<Vec<InboxPost>>,
    /// Dispatch ids whose inbox item was resolved.
    resolved: RefCell<Vec<u64>>,
    /// Agent → the final reply its transcript holds (none: not flushed yet).
    replies: RefCell<BTreeMap<String, String>>,
    /// The answering agents started: name and prompt.
    asked: RefCell<Vec<(String, String)>>,
    /// How each answering agent was launched.
    ask_launches: RefCell<Vec<String>>,
    stopped: RefCell<Vec<String>>,
    /// The TX-ASSISTANT jobs started: name and prompt.
    jobs: RefCell<Vec<(String, String)>>,
    inbox: Vec<InboxItem>,
    /// Where fork worktrees go.
    worktrees: PathBuf,
}

impl FakeTx {
    fn new(worktrees: &Path) -> Self {
        Self {
            worktrees: worktrees.to_owned(),
            ..Self::default()
        }
    }

    fn add(&self, name: &str, state: LlmEngineState, directory: &Path) {
        self.agents.borrow_mut().push(AgentInfo {
            id: format!("{name}-id"),
            name: name.to_owned(),
            state,
            idle_reason: (state == LlmEngineState::Idle).then_some(IdleReason::Finished),
            working_directory: directory.to_owned(),
            tags: vec![],
            parent_id: None,
            created_at: 0.0,
            last_activity_at: Some(1.0),
            engine: "claude".to_owned(),
            model: None,
        });
    }

    /// Moves `name` to `state`, its activity stamped `at`.
    fn set(&self, name: &str, state: LlmEngineState, at: f64) {
        let mut agents = self.agents.borrow_mut();
        let agent = agents
            .iter_mut()
            .rev()
            .find(|agent| agent.name == name)
            .expect("an agent");
        agent.state = state;
        agent.last_activity_at = Some(at);
    }

    /// The record is gone altogether.
    fn remove(&self, name: &str) {
        self.agents.borrow_mut().retain(|agent| agent.name != name);
    }

    fn sent_to(&self, name: &str) -> Vec<String> {
        self.sent
            .borrow()
            .iter()
            .filter(|(to, _)| to == name)
            .map(|(_, text)| text.clone())
            .collect()
    }

    fn new_agent(
        &self,
        name: &str,
        directory: PathBuf,
        tags: Vec<String>,
        parent: Option<String>,
    ) -> AgentInfo {
        let agent = AgentInfo {
            id: format!("{name}-id"),
            name: name.to_owned(),
            state: LlmEngineState::Starting,
            idle_reason: None,
            working_directory: directory,
            tags,
            parent_id: parent,
            created_at: 100.0,
            last_activity_at: None,
            engine: "claude".to_owned(),
            model: None,
        };
        self.agents.borrow_mut().push(agent.clone());
        agent
    }
}

impl Tx for FakeTx {
    fn agents(&self) -> Result<Vec<AgentInfo>> {
        Ok(self
            .agents
            .borrow()
            .iter()
            .filter(|agent| agent.state != LlmEngineState::Ended)
            .cloned()
            .collect())
    }

    fn agent(&self, name: &str) -> Result<Option<AgentInfo>> {
        Ok(self
            .agents
            .borrow()
            .iter()
            .rev()
            .find(|agent| agent.name == name)
            .cloned())
    }

    fn send(&self, agent: &str, text: &str) -> Result<()> {
        self.sent
            .borrow_mut()
            .push((agent.to_owned(), text.to_owned()));
        Ok(())
    }

    fn fork(&self, source: &str, name: &str, tag: &str, _prompt: &str) -> Result<AgentInfo> {
        let parent = self
            .agent(source)?
            .ok_or_else(|| Error::failed("no source"))?;
        let directory = self.worktrees.join(name);
        git(
            &parent.working_directory,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                directory.to_str().unwrap(),
                "HEAD",
            ],
        );
        Ok(self.new_agent(name, directory, vec![tag.to_owned()], Some(parent.id)))
    }

    fn job(&self, name: &str, prompt: &str) -> Result<AgentInfo> {
        self.jobs
            .borrow_mut()
            .push((name.to_owned(), prompt.to_owned()));
        Ok(self.new_agent(
            name,
            PathBuf::from("/assistant-home"),
            vec!["dispatch-job".to_owned()],
            None,
        ))
    }

    fn ask(&self, name: &str, prompt: &str, launch: AskLaunch<'_>) -> Result<AgentInfo> {
        self.asked
            .borrow_mut()
            .push((name.to_owned(), prompt.to_owned()));
        self.ask_launches.borrow_mut().push(format!(
            "--agent {} --model {} --effort {}",
            launch.agent,
            launch.model.unwrap_or("-"),
            launch.effort.unwrap_or("-")
        ));
        Ok(self.new_agent(
            name,
            PathBuf::from("/assistant-home"),
            vec!["dispatch-ask".to_owned()],
            None,
        ))
    }

    fn last_reply(&self, agent: &str) -> Option<String> {
        self.replies.borrow().get(agent).cloned()
    }

    fn set_tags(&self, agent: &str, tags: Vec<String>) -> Result<()> {
        let mut agents = self.agents.borrow_mut();
        agents
            .iter_mut()
            .rev()
            .find(|info| info.name == agent)
            .expect("an agent")
            .tags = tags;
        Ok(())
    }

    fn stop(&self, agent: &str) -> Result<()> {
        self.set(agent, LlmEngineState::Ended, 999.0);
        self.stopped.borrow_mut().push(agent.to_owned());
        Ok(())
    }

    fn remove_worktree(&self, agent: &str) -> bool {
        let Some(info) = self
            .agents
            .borrow()
            .iter()
            .rev()
            .find(|info| info.name == agent)
            .cloned()
        else {
            return false;
        };
        let is_helper = info
            .tags
            .iter()
            .any(|tag| tx_dispatch::tx::HELPER_TAGS.contains(&tag.as_str()));
        if !is_helper {
            return false;
        }
        tx_dispatch::git::remove_linked_worktree(&info.working_directory)
    }

    fn inbox_items(&self) -> Vec<InboxItem> {
        self.inbox.clone()
    }

    fn inbox_post(&self, post: &InboxPost) {
        self.posts.borrow_mut().push(post.clone());
    }

    fn inbox_resolve(&self, dispatch_id: u64) {
        self.resolved.borrow_mut().push(dispatch_id);
    }
}

// ----- a scripted classifier ---------------------------------------------------------------------

struct Scripted(BTreeMap<String, Classification>);

impl Classifier for Scripted {
    fn kind(&self) -> ClassifierKind {
        ClassifierKind::Jev
    }

    fn classify(&self, input: &ClassifierInput<'_>) -> std::result::Result<Classification, String> {
        self.0
            .get(input.line)
            .cloned()
            .ok_or_else(|| format!("no script for {:?}", input.line))
    }
}

fn classification(is_read: f64, action: &str, targets: &[(&str, f64)]) -> Classification {
    let mut actions: BTreeMap<String, f64> =
        ["existing_agent", "new_agent", "ide_chore", "unclear"]
            .iter()
            .map(|action| ((*action).to_owned(), 0.01))
            .collect();
    actions.insert(action.to_owned(), 0.97);
    Classification {
        classifier: ClassifierKind::Jev,
        is_read,
        action: actions,
        target: targets
            .iter()
            .map(|(key, value)| ((*key).to_owned(), *value))
            .collect(),
        spawn_project: [("UNKNOWN".to_owned(), 1.0)].into(),
        spawn_effort: 2.0,
    }
}

// ----- git ---------------------------------------------------------------------------------------

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A checkout with one commit of `file.txt`.
fn repository(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["config", "user.name", "Test"]);
    git(path, &["config", "user.email", "test@localhost"]);
    std::fs::write(path.join("file.txt"), "one\ntwo\nthree\n").unwrap();
    git(path, &["add", "file.txt"]);
    git(path, &["commit", "-q", "-m", "initial"]);
    path.to_owned()
}

fn commit(directory: &Path, file: &str, content: &str, message: &str) {
    std::fs::write(directory.join(file), content).unwrap();
    git(directory, &["add", file]);
    git(directory, &["commit", "-q", "-m", message]);
}

// ----- the harness -------------------------------------------------------------------------------

struct Harness {
    _root: tempfile::TempDir,
    root: PathBuf,
    store: Store,
    tx: FakeTx,
    settings: Settings,
    script: Scripted,
}

impl Harness {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        Self {
            store: Store::new(path.join("dispatch")),
            tx: FakeTx::new(&path.join("worktrees")),
            settings: Settings::default(),
            script: Scripted(BTreeMap::new()),
            root: path,
            _root: root,
        }
    }

    fn script(&mut self, line: &str, classification: Classification) {
        self.script.0.insert(line.to_owned(), classification);
    }

    fn dispatcher(&self) -> Dispatcher<'_> {
        Dispatcher {
            store: &self.store,
            tx: &self.tx,
            settings: &self.settings,
            classifier: Some(&self.script),
        }
    }

    /// Queues `text` and drains; its id.
    fn dispatch(&self, text: &str) -> u64 {
        let item = worker::enqueue(
            &self.store,
            Line {
                text: text.to_owned(),
                ..Line::default()
            },
            10.0,
        )
        .unwrap();
        self.dispatcher().drain(&|| 10.0).unwrap();
        item.id
    }

    fn status(&self, id: u64) -> ThreadStatus {
        self.store.thread(id).unwrap().status
    }

    fn corrections(&self) -> Vec<(u64, Correction)> {
        self.store
            .ledger()
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry {
                LedgerEntry::Correction { id, correction, .. } => Some((id, correction)),
                LedgerEntry::Decision { .. } => None,
            })
            .collect()
    }
}

// ----- flows -------------------------------------------------------------------------------------

#[test]
fn confirm_first_holds_a_classified_write_until_confirmed() {
    let mut harness = Harness::new();
    harness
        .tx
        .add("alpha", LlmEngineState::Idle, Path::new("/wt/alpha"));
    harness.script(
        "add jitter to retries",
        classification(0.02, "existing_agent", &[("alpha", 0.96), ("NONE", 0.04)]),
    );
    let id = harness.dispatch("add jitter to retries");
    assert_eq!(harness.status(id), ThreadStatus::Confirming);
    assert!(
        harness.tx.sent.borrow().is_empty(),
        "nothing typed before confirm"
    );
    assert!(
        harness.tx.posts.borrow().is_empty(),
        "dispatch decisions stay in dispatch, never land in tx-inbox"
    );
    let LedgerEntry::Decision {
        shadowed, decision, ..
    } = &harness.store.ledger().unwrap()[0]
    else {
        panic!()
    };
    assert!(*shadowed);
    assert_eq!(
        decision.classification.as_ref().unwrap().classifier,
        ClassifierKind::Jev
    );

    assert!(harness.tx.resolved.borrow().is_empty());
    let thread = harness.dispatcher().confirm(id, None, 20.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::Sent);
    assert_eq!(
        *harness.tx.resolved.borrow(),
        [id],
        "the question leaves the inbox"
    );
    assert_eq!(
        harness.tx.sent_to("alpha"),
        [format!("[via dispatch #{id}] add jitter to retries")]
    );
    assert_eq!(harness.corrections(), [(id, Correction::Confirm)]);
    assert_eq!(harness.store.sticky().unwrap().unwrap().agent, "alpha");
    assert!(
        harness.dispatcher().confirm(id, None, 21.0).is_err(),
        "confirmed once"
    );
}

#[test]
fn confirm_first_holds_explicit_writes_and_busy_forks_and_says_which() {
    let mut harness = Harness::new();
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Idle, &checkout);
    harness.tx.add("beta", LlmEngineState::Working, &checkout);
    harness.script("add jitter", classification(0.02, "existing_agent", &[]));
    let id = harness.dispatch("@alpha add jitter");
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(
        thread.status,
        ThreadStatus::Confirming,
        "an @agent write is held too"
    );
    assert_eq!(thread.target_working, Some(false));
    assert!(harness.tx.sent.borrow().is_empty());
    assert!(harness.tx.posts.borrow().is_empty());
    let thread = harness.dispatcher().confirm(id, None, 20.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::Sent);

    harness.script("add retries", classification(0.02, "existing_agent", &[]));
    let busy = harness.dispatch("@beta add retries");
    let thread = harness.store.thread(busy).unwrap();
    assert_eq!(
        thread.status,
        ThreadStatus::Confirming,
        "a busy agent's fork is held too"
    );
    assert_eq!(thread.target_working, Some(true));
    assert!(thread.fork.is_none(), "nothing forked before confirm");
    assert!(harness.tx.posts.borrow().is_empty());
    let thread = harness.dispatcher().confirm(busy, None, 21.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::ChangeFork);
    assert_eq!(
        thread.fork.unwrap().fork_agent,
        format!("beta-change-{busy}")
    );
    assert!(
        harness.tx.sent_to("beta").is_empty(),
        "the busy agent is never typed into"
    );

    // Off: writes go straight through, explicit or classified.
    harness.settings.confirm_first = false;
    harness.script(
        "bump the timeout",
        classification(0.02, "existing_agent", &[("alpha", 0.95), ("NONE", 0.05)]),
    );
    let id = harness.dispatch("bump the timeout");
    assert_eq!(harness.status(id), ThreadStatus::Sent);
    assert_eq!(harness.tx.sent_to("alpha").len(), 2);
}

#[test]
fn the_fallback_classifier_runs_without_a_key_and_is_logged() {
    let harness = Harness::new();
    harness
        .tx
        .add("alpha", LlmEngineState::Idle, Path::new("/wt/alpha"));
    let dispatcher = Dispatcher {
        classifier: None,
        ..harness.dispatcher()
    };
    worker::enqueue(
        &harness.store,
        Line {
            text: "what is alpha doing?".to_owned(),
            ..Line::default()
        },
        10.0,
    )
    .unwrap();
    dispatcher.drain(&|| 10.0).unwrap();
    let LedgerEntry::Decision { decision, .. } = &harness.store.ledger().unwrap()[0] else {
        panic!()
    };
    assert_eq!(
        decision.classification.as_ref().unwrap().classifier,
        ClassifierKind::Fallback
    );
    let thread = harness.store.thread(1).unwrap();
    assert_eq!(
        thread.status,
        ThreadStatus::Answered,
        "a status question: Tier 0, no fork"
    );
    assert!(thread.answer.unwrap().starts_with("alpha: idle"));
}

#[test]
fn a_spawn_waits_for_approval_then_an_assistant_job_starts_it_and_parked_writes_follow() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Idle, &checkout);
    harness.script(
        "fix flaky login",
        classification(0.0, "new_agent", &[("NONE", 1.0)]),
    );
    let spawn = harness.dispatch("/new fix flaky login");
    assert_eq!(harness.status(spawn), ThreadStatus::AwaitingApproval);
    let thread = harness.store.thread(spawn).unwrap();
    let Some(Action::Spawn { name, .. }) = &thread.action else {
        panic!("{thread:?}")
    };
    assert_eq!(name, "fix-flaky-login");
    assert!(
        harness.tx.jobs.borrow().is_empty(),
        "never without approval"
    );

    // The pending card takes a follow-up at once; it parks until the session exists and is idle.
    harness.script(
        "also test expired tokens",
        classification(0.02, "existing_agent", &[]),
    );
    let follow_up = harness.dispatch("@fix-flaky-login also test expired tokens");
    assert_eq!(harness.status(follow_up), ThreadStatus::WaitingForAgent);

    // Confirmed (with the operator's --cwd): a TX-ASSISTANT job starts the session.
    let thread = harness
        .dispatcher()
        .confirm(spawn, Some(checkout.clone()), 20.0)
        .unwrap();
    assert_eq!(thread.status, ThreadStatus::Running);
    let job = thread.job.unwrap().agent;
    assert_eq!(job, format!("dispatch-spawn-{spawn}"));
    let context_path = harness.store.path(&format!("asks/ask-{spawn}.md"));
    let (name, prompt) = harness.tx.jobs.borrow()[0].clone();
    assert_eq!(name, job);
    assert!(
        prompt.contains(&context_path.display().to_string()),
        "{prompt}"
    );
    let context = std::fs::read_to_string(&context_path).unwrap();
    assert!(context.contains("> /new fix flaky login"), "{context}");
    assert!(
        context.contains(&format!(
            "`--cwd {}` (the operator chose it)",
            checkout.display()
        )),
        "{context}"
    );
    assert_eq!(harness.corrections(), [(spawn, Correction::Confirm)]);
    harness.dispatcher().tick(21.0).unwrap();
    assert_eq!(
        harness.status(follow_up),
        ThreadStatus::WaitingForAgent,
        "still waiting while the job works"
    );

    // The job starts `login-flake-fixer` and says so.
    harness.tx.set(&job, LlmEngineState::Working, 101.5);
    harness.dispatcher().tick(102.0).unwrap();
    harness
        .tx
        .add("login-flake-fixer", LlmEngineState::Starting, &checkout);
    {
        let mut agents = harness.tx.agents.borrow_mut();
        let spawned = agents
            .iter_mut()
            .find(|agent| agent.name == "login-flake-fixer")
            .unwrap();
        spawned.tags = vec!["backend".to_owned(), "auth".to_owned()];
        spawned.model = Some("opus".to_owned());
    }
    harness.tx.set(&job, LlmEngineState::Idle, 104.0);
    let reply = format!(
        "Spawned login-flake-fixer on claude/opus, tag backend, group backend, in {}.",
        checkout.display()
    );
    harness
        .tx
        .replies
        .borrow_mut()
        .insert(job.clone(), reply.clone());
    harness.dispatcher().tick(105.0).unwrap();
    let thread = harness.store.thread(spawn).unwrap();
    assert_eq!(thread.status, ThreadStatus::Done);
    assert_eq!(
        thread.answer.unwrap(),
        format!(
            "Spawned login-flake-fixer [tags: backend, auth] (claude/opus, {})\n{reply}",
            checkout.display()
        ),
        "the ground truth from tx, then the job's words"
    );
    assert_eq!(thread.target.as_deref(), Some("login-flake-fixer"));
    assert_eq!(
        harness.tx.stopped.borrow().as_slice(),
        std::slice::from_ref(&job)
    );
    assert_eq!(
        harness.store.thread(follow_up).unwrap().target.as_deref(),
        Some("login-flake-fixer"),
        "the parked write follows the real name"
    );
    assert_eq!(
        harness.store.sticky().unwrap().unwrap().agent,
        "login-flake-fixer"
    );

    // Its first turn done: delivered.
    harness
        .tx
        .set("login-flake-fixer", LlmEngineState::Idle, 130.0);
    harness.dispatcher().tick(131.0).unwrap();
    assert_eq!(harness.status(follow_up), ThreadStatus::Sent);
    assert_eq!(
        harness.tx.sent_to("login-flake-fixer"),
        [format!(
            "[via dispatch #{follow_up}] @fix-flaky-login also test expired tokens"
        )]
    );
}

#[test]
fn a_spawn_job_that_does_not_name_its_session_is_checked_against_tx() {
    let mut harness = Harness::new();
    harness.settings.confirm_first = false;
    let checkout = repository(&harness.root.join("backend"));
    harness.script(
        "write the docs site",
        classification(0.0, "new_agent", &[("NONE", 1.0)]),
    );
    let run_job = |harness: &Harness, spawn: u64, reply: &str, at: f64| -> String {
        harness
            .dispatcher()
            .confirm(spawn, Some(checkout.clone()), at)
            .unwrap();
        let job = format!("dispatch-spawn-{spawn}");
        harness.tx.set(&job, LlmEngineState::Working, at + 101.5);
        harness.dispatcher().tick(at + 102.0).unwrap();
        harness.tx.set(&job, LlmEngineState::Idle, at + 104.0);
        harness
            .tx
            .replies
            .borrow_mut()
            .insert(job.clone(), reply.to_owned());
        job
    };

    // The reply names nothing, but tx knows the job's child: that is the session.
    let spawn = harness.dispatch("/new write the docs site");
    let job = run_job(&harness, spawn, "Done, the docs session is up.", 20.0);
    harness
        .tx
        .add("docs-site", LlmEngineState::Starting, &checkout);
    {
        let mut agents = harness.tx.agents.borrow_mut();
        let child = agents
            .iter_mut()
            .find(|agent| agent.name == "docs-site")
            .unwrap();
        child.parent_id = Some(format!("{job}-id"));
        child.engine = "codex".to_owned();
    }
    harness.dispatcher().tick(130.0).unwrap();
    let thread = harness.store.thread(spawn).unwrap();
    assert_eq!(thread.status, ThreadStatus::Done);
    assert!(
        thread.answer.as_deref().unwrap().starts_with(&format!(
            "Spawned docs-site [tags: none] (codex/default model, {})",
            checkout.display()
        )),
        "{thread:?}"
    );
    assert_eq!(thread.target.as_deref(), Some("docs-site"));

    // Nothing started: said plainly, the job's words kept.
    harness.script(
        "write the api guide",
        classification(0.0, "new_agent", &[("NONE", 1.0)]),
    );
    let second = harness.dispatch("/new write the api guide");
    run_job(
        &harness,
        second,
        "I could not find a checkout for it.",
        200.0,
    );
    harness.dispatcher().tick(310.0).unwrap();
    let thread = harness.store.thread(second).unwrap();
    assert_eq!(thread.status, ThreadStatus::Done);
    assert_eq!(
        thread.answer.as_deref(),
        Some(
            "No new session could be verified. The assistant said: I could not find a checkout for it."
        )
    );
    assert!(
        harness.tx.posts.borrow().is_empty(),
        "dispatch posts nothing to tx-inbox"
    );
}

#[test]
fn a_question_whose_fork_fails_goes_to_an_answering_agent() {
    let mut harness = Harness::new();
    // Not a repository: the fork cannot start (as a fresh agent with no conversation cannot).
    harness.tx.add(
        "alpha",
        LlmEngineState::Working,
        Path::new("/not-a-repo/alpha"),
    );
    harness.script(
        "why linear backoff",
        classification(0.9, "existing_agent", &[]),
    );
    let id = harness.dispatch("? @alpha why linear backoff");
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(
        thread.status,
        ThreadStatus::Reading,
        "not failed: {thread:?}"
    );
    assert_eq!(thread.target.as_deref(), Some("alpha"));
    assert!(thread.fork.is_none());
    let asker = thread.job.unwrap().agent;
    assert_eq!(asker, format!("dispatch-ask-{id}"));
    let context =
        std::fs::read_to_string(harness.store.path(&format!("asks/ask-{id}.md"))).unwrap();
    assert!(
        context.contains(
            "Note: alpha could not be forked yet (most likely it has no conversation recorded)"
        ),
        "{context}"
    );

    harness.tx.set(&asker, LlmEngineState::Working, 101.5);
    harness.dispatcher().tick(102.0).unwrap();
    harness.tx.set(&asker, LlmEngineState::Idle, 104.0);
    harness.tx.replies.borrow_mut().insert(
        asker.clone(),
        "alpha uses linear backoff because the upstream limit resets each second.".to_owned(),
    );
    harness.dispatcher().tick(104.5).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Answered);
    assert_eq!(
        thread.answer.as_deref(),
        Some("alpha uses linear backoff because the upstream limit resets each second.")
    );
    assert_eq!(
        harness.tx.stopped.borrow().as_slice(),
        std::slice::from_ref(&asker)
    );
}

#[test]
fn the_duplicate_guard_and_ambiguity_ask_and_redirect_answers() {
    let mut harness = Harness::new();
    harness
        .tx
        .add("auth-refactor", LlmEngineState::Idle, Path::new("/wt/a"));
    harness
        .tx
        .add("login-tests", LlmEngineState::Idle, Path::new("/wt/b"));
    harness.script(
        "start an agent for auth retries",
        classification(0.0, "new_agent", &[("auth-refactor", 0.4), ("NONE", 0.6)]),
    );
    let duplicate = harness.dispatch("start an agent for auth retries");
    assert_eq!(harness.status(duplicate), ThreadStatus::Asking);
    assert!(harness.tx.posts.borrow().is_empty());
    let Some(Action::Ask { question, .. }) = harness.store.thread(duplicate).unwrap().action else {
        panic!("expected Ask action");
    };
    assert!(
        question.contains("auth-refactor already works on this"),
        "{question}"
    );

    harness.script(
        "fix the login bug",
        classification(
            0.04,
            "existing_agent",
            &[
                ("auth-refactor", 0.62),
                ("login-tests", 0.31),
                ("NONE", 0.07),
            ],
        ),
    );
    let ambiguous = harness.dispatch("fix the login bug");
    assert_eq!(harness.status(ambiguous), ThreadStatus::Asking);
    let thread = harness
        .dispatcher()
        .redirect(ambiguous, "login-tests", 30.0)
        .unwrap();
    assert_eq!(thread.status, ThreadStatus::Sent);
    assert_eq!(harness.tx.resolved.borrow().last(), Some(&ambiguous));
    assert_eq!(
        harness.tx.sent_to("login-tests"),
        [format!("[via dispatch #{ambiguous}] fix the login bug")]
    );
    assert!(harness.tx.sent_to("auth-refactor").is_empty());
}

#[test]
fn no_beta_redirects_a_sent_line_and_tells_the_first_agent_to_ignore_it() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    harness
        .tx
        .add("alpha", LlmEngineState::Idle, Path::new("/wt/a"));
    harness
        .tx
        .add("beta", LlmEngineState::Idle, Path::new("/wt/b"));
    harness.script("use redis", classification(0.02, "existing_agent", &[]));
    let first = harness.dispatch("@alpha use redis");
    let redirect = harness.dispatch("no, beta");
    assert_eq!(harness.status(redirect), ThreadStatus::Done);
    assert_eq!(harness.status(first), ThreadStatus::Sent);
    assert_eq!(
        harness.store.thread(first).unwrap().target.as_deref(),
        Some("beta")
    );
    assert_eq!(
        harness.tx.sent_to("alpha"),
        [
            format!("[via dispatch #{first}] @alpha use redis"),
            format!("[via dispatch #{first}] ignore #{first}: it was meant for beta")
        ]
    );
    assert_eq!(
        harness.tx.sent_to("beta"),
        [format!("[via dispatch #{first}] @alpha use redis")]
    );
    assert_eq!(
        harness.corrections(),
        [(
            first,
            Correction::Redirect {
                target: "beta".to_owned()
            }
        )]
    );
}

#[test]
fn a_question_forks_the_agent_and_the_thread_follows_the_fork() {
    let mut harness = Harness::new();
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Working, &checkout);
    harness.script(
        "why linear backoff",
        classification(0.9, "existing_agent", &[]),
    );
    let id = harness.dispatch("? @alpha why linear backoff");
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::QaFork);
    let fork = thread.fork.unwrap();
    assert_eq!(fork.kind, ForkKind::Qa);
    assert_eq!(fork.fork_agent, format!("alpha-qa-{id}"));
    assert_eq!(fork.base_sha, git(&checkout, &["rev-parse", "HEAD"]));
    assert_eq!(thread.answer, None, "no status dump while the fork works");
    assert!(
        harness.tx.sent.borrow().is_empty(),
        "the parent is never typed into"
    );

    // The parent moves on: the thread shows it.
    harness.tx.set("alpha", LlmEngineState::Idle, 50.0);
    harness
        .tx
        .set(&fork.fork_agent, LlmEngineState::Working, 101.0);
    harness.dispatcher().tick(30.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::QaFork);
    assert!(thread.fork.as_ref().unwrap().parent_updated);
    harness
        .tx
        .set(&fork.fork_agent, LlmEngineState::Idle, 104.0);
    harness.dispatcher().tick(31.0).unwrap();
    assert_eq!(
        harness.status(id),
        ThreadStatus::QaFork,
        "the turn is over, its reply not in the transcript yet"
    );
    assert!(harness.dispatcher().has_followups(31.5).unwrap());
    harness.tx.replies.borrow_mut().insert(
        fork.fork_agent.clone(),
        "Linear because the upstream rate limit resets every second.".to_owned(),
    );
    harness.dispatcher().tick(32.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Answered);
    assert_eq!(
        thread.answer.as_deref(),
        Some("Linear because the upstream rate limit resets every second.")
    );
    assert!(
        harness.tx.posts.borrow().is_empty(),
        "the answer is in the dispatch chat, not the inbox"
    );

    // A follow-up goes to the fork; promotion makes it a change fork.
    let thread = ask::followup(&harness.store, &harness.tx, id, "and for timeouts?", 40.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::QaFork);
    assert_eq!(
        harness.tx.sent_to(&fork.fork_agent),
        [format!("[via dispatch #{id}] and for timeouts?")]
    );
    let thread = ask::promote(&harness.store, &harness.tx, id, 41.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::ChangeFork);
    assert!(thread.fork.unwrap().promoted);
    assert_eq!(
        harness.tx.agent(&fork.fork_agent).unwrap().unwrap().tags,
        ["dispatch-change"]
    );
}

#[test]
fn an_idle_qa_fork_is_reaped_after_its_ttl_and_close_stops_it() {
    let mut harness = Harness::new();
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Idle, &checkout);
    harness.script("why", classification(0.9, "existing_agent", &[]));
    let id = harness.dispatch("? @alpha why");
    let fork = harness.store.thread(id).unwrap().fork.unwrap().fork_agent;
    harness.tx.set(&fork, LlmEngineState::Idle, 200.0);
    let ttl = harness.settings.qa_idle_ttl_mins * 60;
    assert!(
        ask::reap_idle(
            &harness.store,
            &harness.tx,
            harness.settings.qa_idle_ttl_mins,
            200.0 + ttl as f64 - 1.0
        )
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        ask::reap_idle(
            &harness.store,
            &harness.tx,
            harness.settings.qa_idle_ttl_mins,
            200.0 + ttl as f64
        )
        .unwrap(),
        [id]
    );
    assert_eq!(harness.status(id), ThreadStatus::Closed);
    assert_eq!(*harness.tx.stopped.borrow(), [fork]);

    let second = harness.dispatch("? @alpha why");
    let fork = harness
        .store
        .thread(second)
        .unwrap()
        .fork
        .unwrap()
        .fork_agent;
    ask::close_thread(&harness.store, &harness.tx, second, 300.0).unwrap();
    assert_eq!(harness.status(second), ThreadStatus::Closed);
    assert_eq!(harness.tx.resolved.borrow().last(), Some(&second));
    assert!(harness.tx.stopped.borrow().contains(&fork));
}

#[test]
fn a_write_to_a_busy_agent_forks_and_merges_back_by_cherry_pick() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Working, &checkout);
    harness.script(
        "make backoff exponential",
        classification(0.02, "existing_agent", &[]),
    );
    let id = harness.dispatch("@alpha make backoff exponential");
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::ChangeFork);
    let fork = thread.fork.unwrap();
    assert_eq!(fork.kind, ForkKind::Change);
    assert!(
        harness.tx.sent_to("alpha").is_empty(),
        "a working agent is never interrupted"
    );
    let fork_directory = harness
        .tx
        .agent(&fork.fork_agent)
        .unwrap()
        .unwrap()
        .working_directory;
    commit(
        &fork_directory,
        "backoff.txt",
        "exponential\n",
        "exponential backoff",
    );
    commit(
        &fork_directory,
        "file.txt",
        "one\ntwo\nthree\nfour\n",
        "a fourth line",
    );

    // Parent still working: queued, worktree untouched.
    let thread = fork_merge::merge_fork(&harness.store, &harness.tx, id, 50.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::MergeQueued);
    assert!(!checkout.join("backoff.txt").exists());

    // Idle: the tick merges.
    harness.tx.set("alpha", LlmEngineState::Idle, 60.0);
    harness.dispatcher().tick(61.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Merged, "{:?}", thread.merge);
    let merge = thread.merge.unwrap();
    assert_eq!(merge.commits.len(), 2);
    assert_eq!(merge.files, ["backoff.txt", "file.txt"]);
    assert_eq!(
        std::fs::read_to_string(checkout.join("backoff.txt")).unwrap(),
        "exponential\n"
    );
    assert_eq!(
        git(&checkout, &["log", "-1", "--format=%s"]),
        "a fourth line"
    );
    let summary = harness.tx.sent_to("alpha").pop().unwrap();
    assert!(
        summary.contains(&format!("Merged fork {}", fork.fork_agent)),
        "{summary}"
    );
    assert!(
        summary.contains("exponential backoff") && summary.contains("Re-read"),
        "{summary}"
    );
    assert_eq!(*harness.tx.stopped.borrow(), [fork.fork_agent.as_str()]);
    assert_eq!(
        fork_merge::resolve(&harness.store, &fork.fork_agent).unwrap(),
        id
    );
}

#[test]
fn a_conflicting_merge_is_aborted_with_a_note_and_a_dirty_parent_blocks() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Working, &checkout);
    harness.script(
        "rewrite line two",
        classification(0.02, "existing_agent", &[]),
    );
    let id = harness.dispatch("@alpha rewrite line two");
    let fork = harness.store.thread(id).unwrap().fork.unwrap();
    let fork_directory = harness
        .tx
        .agent(&fork.fork_agent)
        .unwrap()
        .unwrap()
        .working_directory;
    commit(
        &fork_directory,
        "file.txt",
        "one\nTWO (fork)\nthree\n",
        "fork edit",
    );
    commit(
        &checkout,
        "file.txt",
        "one\nTWO (parent)\nthree\n",
        "parent edit",
    );
    harness.tx.set("alpha", LlmEngineState::Idle, 60.0);

    // Uncommitted parent changes: stop before touching anything.
    std::fs::write(checkout.join("file.txt"), "dirty\n").unwrap();
    let thread = fork_merge::merge_fork(&harness.store, &harness.tx, id, 61.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::MergeBlocked);
    assert!(thread.merge.unwrap().note.unwrap().contains("uncommitted"));
    git(&checkout, &["checkout", "--", "file.txt"]);

    let parent_head = git(&checkout, &["rev-parse", "HEAD"]);
    let thread = fork_merge::merge_fork(&harness.store, &harness.tx, id, 62.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::MergeConflict);
    let note_path = thread.merge.unwrap().note_path.unwrap();
    assert!(
        std::fs::read_to_string(&note_path)
            .unwrap()
            .contains("Merge conflict: dispatch")
    );
    assert_eq!(
        git(&checkout, &["rev-parse", "HEAD"]),
        parent_head,
        "aborted: HEAD unchanged"
    );
    assert_eq!(
        git(
            &checkout,
            &["status", "--porcelain", "--untracked-files=no"]
        ),
        "",
        "aborted: clean"
    );
    assert!(
        harness.tx.stopped.borrow().is_empty(),
        "the fork is kept for resolution"
    );
}

#[test]
fn a_fork_with_nothing_committed_does_not_merge() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Working, &checkout);
    harness.script("x", classification(0.02, "existing_agent", &[]));
    let id = harness.dispatch("@alpha x");
    harness.tx.set("alpha", LlmEngineState::Idle, 60.0);
    let fork = harness.store.thread(id).unwrap().fork.unwrap();
    let fork_directory = harness
        .tx
        .agent(&fork.fork_agent)
        .unwrap()
        .unwrap()
        .working_directory;
    std::fs::write(fork_directory.join("file.txt"), "edited, not committed\n").unwrap();
    let thread = fork_merge::merge_fork(&harness.store, &harness.tx, id, 61.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::MergeBlocked);
    assert!(
        thread
            .merge
            .unwrap()
            .note
            .unwrap()
            .contains("ask it to commit")
    );
    git(&fork_directory, &["checkout", "--", "file.txt"]);
    let thread = fork_merge::merge_fork(&harness.store, &harness.tx, id, 62.0).unwrap();
    assert!(thread.merge.unwrap().note.unwrap().contains("no commits"));
}

#[test]
fn the_queue_is_decided_once_even_across_a_crash() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    harness
        .tx
        .add("alpha", LlmEngineState::Idle, Path::new("/wt/a"));
    harness.script("one", classification(0.02, "existing_agent", &[]));
    let id = harness.dispatch("@alpha one");
    assert_eq!(harness.store.cursor().unwrap(), Cursor { decided: id });
    // Draining again does nothing.
    assert_eq!(harness.dispatcher().drain(&|| 11.0).unwrap(), 0);
    assert_eq!(harness.tx.sent_to("alpha").len(), 1);

    // A crash after the decision but before the cursor moved: the item is skipped, not resent.
    {
        let _lock = harness.store.lock().unwrap();
        harness.store.set_cursor(Cursor { decided: 0 }).unwrap();
    }
    assert_eq!(harness.dispatcher().drain(&|| 12.0).unwrap(), 1);
    assert_eq!(harness.tx.sent_to("alpha").len(), 1);
    assert_eq!(harness.store.cursor().unwrap(), Cursor { decided: id });
    let decisions = harness
        .store
        .ledger()
        .unwrap()
        .iter()
        .filter(|entry| matches!(entry, LedgerEntry::Decision { .. }))
        .count();
    assert_eq!(decisions, 1);

    // A crash mid-action: the next worker marks the thread failed instead of acting again.
    harness
        .store
        .update_thread(id, 13.0, |thread| thread.status = ThreadStatus::Executing)
        .unwrap();
    harness.dispatcher().recover(14.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Failed);
    assert!(thread.error.unwrap().contains("check the target"));
}

#[test]
fn writes_to_one_agent_keep_their_order_while_it_starts() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    harness
        .tx
        .add("alpha", LlmEngineState::Starting, Path::new("/wt/a"));
    harness.script("first", classification(0.02, "existing_agent", &[]));
    harness.script("second", classification(0.02, "existing_agent", &[]));
    let first = harness.dispatch("@alpha first");
    let second = harness.dispatch("@alpha second");
    assert_eq!(harness.status(first), ThreadStatus::WaitingForAgent);
    assert_eq!(harness.status(second), ThreadStatus::WaitingForAgent);
    harness.tx.set("alpha", LlmEngineState::Idle, 5.0);
    harness.dispatcher().tick(20.0).unwrap();
    assert_eq!(harness.status(first), ThreadStatus::Sent);
    assert_eq!(
        harness.status(second),
        ThreadStatus::WaitingForAgent,
        "one per agent per tick"
    );
    harness.dispatcher().tick(21.0).unwrap();
    assert_eq!(harness.status(second), ThreadStatus::Sent);
    let sent = harness.tx.sent_to("alpha");
    assert!(sent[0].ends_with("first") && sent[1].ends_with("second"));
}

#[test]
fn a_global_question_is_answered_by_a_temporary_agent_from_its_transcript() {
    let mut harness = Harness::new();
    harness
        .tx
        .add("alpha", LlmEngineState::Idle, Path::new("/wt/alpha"));
    harness.script(
        "what is everyone doing",
        classification(0.95, "existing_agent", &[("NONE", 0.9), ("alpha", 0.1)]),
    );
    let id = harness.dispatch("what is everyone doing");
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Reading);
    assert_eq!(thread.answer, None, "no status dump");
    let asker = thread.job.unwrap().agent;
    assert_eq!(asker, format!("dispatch-ask-{id}"));
    let (name, prompt) = harness.tx.asked.borrow()[0].clone();
    assert_eq!(name, asker);
    assert_eq!(
        harness.tx.ask_launches.borrow()[0],
        "--agent claude --model claude-sonnet-5-5 --effort 1",
        "a light, quick answering agent by default"
    );
    let context_path = harness.store.path(&format!("asks/ask-{id}.md"));
    assert!(
        prompt.contains(&context_path.display().to_string()),
        "{prompt}"
    );
    assert!(
        prompt.contains(&harness.store.path("threads.json").display().to_string()),
        "a pointer to the full history: {prompt}"
    );
    assert!(
        prompt.len() < 1024,
        "the prompt stays far under the tmux limit"
    );
    let context = std::fs::read_to_string(&context_path).unwrap();
    assert!(context.contains("what is everyone doing"), "{context}");
    assert!(context.contains("- alpha: idle"), "{context}");
    assert!(harness.dispatcher().has_followups(11.0).unwrap());

    harness.tx.set(&asker, LlmEngineState::Working, 101.5);
    harness.dispatcher().tick(102.0).unwrap();
    harness.tx.set(&asker, LlmEngineState::Idle, 104.0);
    harness.dispatcher().tick(104.5).unwrap();
    assert_eq!(
        harness.status(id),
        ThreadStatus::Reading,
        "reply not flushed yet"
    );
    assert!(harness.tx.stopped.borrow().is_empty());
    harness.tx.replies.borrow_mut().insert(
        asker.clone(),
        "alpha is idle on fix/x; nothing is waiting on you.".to_owned(),
    );
    harness.dispatcher().tick(105.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Answered);
    assert_eq!(
        thread.answer.as_deref(),
        Some("alpha is idle on fix/x; nothing is waiting on you.")
    );
    assert_eq!(
        harness.tx.stopped.borrow().as_slice(),
        std::slice::from_ref(&asker),
        "stopped once read"
    );
    assert!(
        harness.tx.posts.borrow().is_empty(),
        "no dispatch chatter in the inbox"
    );

    // No reply ever reaches the transcript: a fallback after the wait, and the agent stops.
    harness.script(
        "anything blocked",
        classification(0.95, "existing_agent", &[("NONE", 0.9), ("alpha", 0.1)]),
    );
    let second = harness.dispatch("anything blocked");
    let silent = format!("dispatch-ask-{second}");
    let follow_up_prompt =
        std::fs::read_to_string(harness.store.path(&format!("asks/ask-{second}.md"))).unwrap();
    assert!(
        follow_up_prompt.contains(&format!(
            "- #{id} operator: what is everyone doing → alpha is idle on fix/x; nothing is waiting on you."
        )),
        "the follow-up recalls the chat: {follow_up_prompt}"
    );
    harness.tx.set(&silent, LlmEngineState::Working, 101.5);
    harness.dispatcher().tick(102.0).unwrap();
    harness.tx.set(&silent, LlmEngineState::Idle, 104.0);
    harness.dispatcher().tick(110.0).unwrap();
    assert_eq!(harness.status(second), ThreadStatus::Reading);
    harness
        .dispatcher()
        .tick(110.0 + worker::REPLY_WAIT)
        .unwrap();
    let thread = harness.store.thread(second).unwrap();
    assert_eq!(thread.status, ThreadStatus::Answered);
    assert!(
        thread.answer.unwrap().contains("could not be read"),
        "a clear fallback"
    );
    assert_eq!(harness.tx.stopped.borrow().last(), Some(&silent));

    // The answering agent ends first: the thread fails.
    harness.script(
        "who is idle",
        classification(0.95, "existing_agent", &[("NONE", 0.9), ("alpha", 0.1)]),
    );
    let third = harness.dispatch("who is idle");
    harness.tx.remove(&format!("dispatch-ask-{third}"));
    harness.dispatcher().tick(120.0).unwrap();
    let thread = harness.store.thread(third).unwrap();
    assert_eq!(thread.status, ThreadStatus::Failed);
    assert!(thread.error.unwrap().contains("ended before answering"));
}

#[test]
fn startup_idle_at_2_5s_does_not_kill_answering_agent_early() {
    let mut harness = Harness::new();
    harness
        .tx
        .add("alpha", LlmEngineState::Idle, Path::new("/wt/alpha"));
    harness.script(
        "what is alpha working on",
        classification(0.95, "existing_agent", &[("NONE", 0.9), ("alpha", 0.1)]),
    );
    let id = harness.dispatch("what is alpha working on");
    let asker = format!("dispatch-ask-{id}");
    // Startup starting -> idle fires at created_at + 2.5s (102.5) before working starts.
    harness.tx.set(&asker, LlmEngineState::Idle, 102.5);
    for at in [103.0, 105.0, 109.0] {
        harness.dispatcher().tick(at).unwrap();
        let thread = harness.store.thread(id).unwrap();
        assert_eq!(
            thread.status,
            ThreadStatus::Reading,
            "must not terminate early on startup idle at tick {at}"
        );
        assert_eq!(thread.answer, None);
        assert!(
            harness.tx.stopped.borrow().is_empty(),
            "must not kill {asker} before it answers"
        );
    }
    // The real turn runs and writes its answer.
    harness.tx.set(&asker, LlmEngineState::Working, 110.0);
    harness.dispatcher().tick(110.5).unwrap();
    harness.tx.set(&asker, LlmEngineState::Idle, 112.0);
    harness.tx.replies.borrow_mut().insert(
        asker.clone(),
        "alpha is idle on the repo checkout.".to_owned(),
    );
    harness.dispatcher().tick(112.5).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Answered);
    assert_eq!(
        thread.answer.as_deref(),
        Some("alpha is idle on the repo checkout.")
    );
    assert_eq!(
        harness.tx.stopped.borrow().as_slice(),
        std::slice::from_ref(&asker)
    );
}

#[test]
fn an_ide_chore_runs_as_a_job_behind_its_envelope() {
    let mut harness = Harness::new();
    harness.settings.confirm_first = false;
    harness.script(
        "open my pair layout",
        classification(0.05, "ide_chore", &[("NONE", 1.0)]),
    );
    let item = worker::enqueue(
        &harness.store,
        Line {
            text: "open my pair layout".to_owned(),
            focus_envelope: Some("<tx-command-prompt session-name='home'/>".to_owned()),
            ..Line::default()
        },
        10.0,
    )
    .unwrap();
    harness.dispatcher().drain(&|| 10.0).unwrap();
    let thread = harness.store.thread(item.id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Running);
    let job = thread.job.unwrap().agent;
    assert_eq!(job, format!("dispatch-job-{}", item.id));
    harness.tx.set(&job, LlmEngineState::Working, 101.5);
    harness.dispatcher().tick(102.0).unwrap();
    harness.tx.set(&job, LlmEngineState::Idle, 104.0);
    harness.dispatcher().tick(104.5).unwrap();
    assert_eq!(
        harness.status(item.id),
        ThreadStatus::Running,
        "waits for the reply"
    );
    harness.tx.replies.borrow_mut().insert(
        job.clone(),
        "Opened the pair layout in session home.".to_owned(),
    );
    harness.dispatcher().tick(105.0).unwrap();
    let thread = harness.store.thread(item.id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Done);
    assert_eq!(
        thread.answer.as_deref(),
        Some("Opened the pair layout in session home."),
        "what the job actually did"
    );
    assert!(
        harness.dispatcher().has_followups(105.0).unwrap(),
        "the job is still to stop"
    );
    harness
        .dispatcher()
        .tick(104.5 + worker::JOB_STOP_GRACE)
        .unwrap();
    assert_eq!(*harness.tx.stopped.borrow(), [job]);
}

// ----- agents that end before their turn ---------------------------------------------------------

#[test]
fn a_qa_fork_that_ends_before_answering_fails_the_thread_and_refuses_follow_ups() {
    let mut harness = Harness::new();
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Idle, &checkout);
    harness.script("why", classification(0.9, "existing_agent", &[]));
    let id = harness.dispatch("? @alpha why");
    let fork = harness.store.thread(id).unwrap().fork.unwrap().fork_agent;
    // Died while starting: never seen working, no activity.
    harness.tx.set(&fork, LlmEngineState::Ended, 100.5);
    harness.dispatcher().tick(30.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Failed);
    assert!(thread.error.unwrap().contains("ended before answering"));
    assert!(
        harness.tx.posts.borrow().is_empty(),
        "the failure shows in the chat only"
    );
    assert!(
        !harness.dispatcher().has_followups(31.0).unwrap(),
        "nothing left to follow"
    );
    let refused = ask::followup(&harness.store, &harness.tx, id, "again?", 32.0).unwrap_err();
    assert!(refused.to_string().contains("has ended"), "{refused}");
    let refused = ask::promote(&harness.store, &harness.tx, id, 33.0).unwrap_err();
    assert!(refused.to_string().contains("has ended"), "{refused}");
    assert!(harness.tx.sent_to(&fork).is_empty());

    // A fork whose record vanished altogether fails the same way.
    let second = harness.dispatch("? @alpha why");
    let fork = harness
        .store
        .thread(second)
        .unwrap()
        .fork
        .unwrap()
        .fork_agent;
    harness.tx.remove(&fork);
    harness.dispatcher().tick(40.0).unwrap();
    assert_eq!(harness.status(second), ThreadStatus::Failed);
}

#[test]
fn a_change_fork_that_ends_early_fails_but_its_commits_still_merge() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Working, &checkout);
    harness.script("add a file", classification(0.02, "existing_agent", &[]));
    let id = harness.dispatch("@alpha add a file");
    let fork = harness.store.thread(id).unwrap().fork.unwrap();
    let fork_directory = harness
        .tx
        .agent(&fork.fork_agent)
        .unwrap()
        .unwrap()
        .working_directory;
    commit(&fork_directory, "added.txt", "added\n", "add a file");
    harness
        .tx
        .set(&fork.fork_agent, LlmEngineState::Ended, 101.0);
    harness.dispatcher().tick(30.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Failed);
    assert!(
        thread
            .error
            .unwrap()
            .contains(&format!("tx dispatch merge-fork {id}"))
    );
    assert!(!harness.dispatcher().has_followups(31.0).unwrap());

    harness.tx.set("alpha", LlmEngineState::Idle, 60.0);
    let thread = fork_merge::merge_fork(&harness.store, &harness.tx, id, 61.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::Merged, "{:?}", thread.merge);
    assert!(checkout.join("added.txt").exists());
    assert!(
        harness.tx.stopped.borrow().is_empty(),
        "an ended fork is not stopped again"
    );
}

#[test]
fn an_ide_job_that_ends_before_finishing_fails_the_thread() {
    let mut harness = Harness::new();
    harness.settings.confirm_first = false;
    harness.script(
        "rename alpha to retry-fix",
        classification(0.05, "ide_chore", &[("NONE", 1.0)]),
    );
    let id = harness.dispatch("rename alpha to retry-fix");
    assert_eq!(harness.status(id), ThreadStatus::Running);
    let job = harness.store.thread(id).unwrap().job.unwrap().agent;
    harness.tx.set(&job, LlmEngineState::Ended, 100.5);
    harness.dispatcher().tick(30.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::Failed);
    assert!(thread.error.unwrap().contains("ended before finishing"));
    assert!(!harness.dispatcher().has_followups(31.0).unwrap());
    harness
        .dispatcher()
        .tick(30.0 + 2.0 * worker::JOB_STOP_GRACE)
        .unwrap();
    assert!(
        harness.tx.stopped.borrow().is_empty(),
        "an ended job is not stopped again"
    );
}

#[test]
fn a_parked_write_or_a_queued_merge_whose_agent_ended_does_not_wait_forever() {
    let mut harness = Harness::new();
    // Not about confirm-first: writes go straight through.
    harness.settings.confirm_first = false;
    harness
        .tx
        .add("starting", LlmEngineState::Starting, Path::new("/wt/s"));
    harness.script("hello", classification(0.02, "existing_agent", &[]));
    let parked = harness.dispatch("@starting hello");
    assert_eq!(harness.status(parked), ThreadStatus::WaitingForAgent);
    harness.tx.set("starting", LlmEngineState::Ended, 5.0);
    harness.dispatcher().tick(20.0).unwrap();
    let thread = harness.store.thread(parked).unwrap();
    assert_eq!(thread.status, ThreadStatus::Failed);
    assert!(
        thread
            .error
            .unwrap()
            .contains("ended before this was delivered")
    );

    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Working, &checkout);
    harness.script("change it", classification(0.02, "existing_agent", &[]));
    let id = harness.dispatch("@alpha change it");
    let thread = fork_merge::merge_fork(&harness.store, &harness.tx, id, 30.0).unwrap();
    assert_eq!(thread.status, ThreadStatus::MergeQueued);
    harness.tx.set("alpha", LlmEngineState::Ended, 31.0);
    harness.dispatcher().tick(32.0).unwrap();
    let thread = harness.store.thread(id).unwrap();
    assert_eq!(thread.status, ThreadStatus::MergeBlocked);
    assert!(thread.merge.unwrap().note.unwrap().contains("not running"));
}

#[test]
fn thread_events_record_read_fork_fallback_spawn_confirm_cancel_and_merge() {
    let mut harness = Harness::new();
    let checkout = repository(&harness.root.join("backend"));
    harness.tx.add("alpha", LlmEngineState::Idle, &checkout);
    harness.tx.add(
        "nofork",
        LlmEngineState::Working,
        Path::new("/not-a-repo/nofork"),
    );
    {
        let mut agents = harness.tx.agents.borrow_mut();
        agents[0].model = Some("claude-opus-5-5".to_owned());
    }

    // 1. Global read: Queued -> Routed -> Started(ask) -> Answered -> Stopped.
    harness.script(
        "who is idle?",
        classification(0.99, "existing_agent", &[("NONE", 1.0)]),
    );
    let read_id = harness.dispatch("who is idle?");
    let asker = format!("dispatch-ask-{read_id}");
    harness.tx.set(&asker, LlmEngineState::Working, 101.5);
    harness.dispatcher().tick(102.0).unwrap();
    harness.tx.set(&asker, LlmEngineState::Idle, 104.0);
    harness
        .tx
        .replies
        .borrow_mut()
        .insert(asker.clone(), "alpha is idle.".to_owned());
    harness.dispatcher().tick(104.5).unwrap();
    let read_events: Vec<ThreadEventKind> = harness
        .store
        .thread(read_id)
        .unwrap()
        .events
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(
        read_events,
        vec![
            ThreadEventKind::Queued,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "read".to_owned(),
                target: None,
                confidence: Some(0.99),
            },
            ThreadEventKind::Started {
                kind: "ask".to_owned(),
                agent: asker.clone(),
                parent: None,
                model: None,
                fallback: None,
            },
            ThreadEventKind::Answered {
                agent: asker.clone(),
                model: None,
            },
            ThreadEventKind::Stopped {
                agent: asker,
                worktree_removed: false,
            },
        ]
    );

    // 2. Fork fallback to ask: Started(ask) carries parent + fallback reason.
    harness.script(
        "why linear backoff?",
        classification(0.9, "existing_agent", &[]),
    );
    let fallback_id = harness.dispatch("? @nofork why linear backoff?");
    let fallback_thread = harness.store.thread(fallback_id).unwrap();
    assert!(fallback_thread.events.iter().any(|event| matches!(
        &event.kind,
        ThreadEventKind::Started {
            kind,
            parent: Some(parent),
            fallback: Some(reason),
            ..
        } if kind == "ask" && parent == "nofork" && reason.contains("fork nofork failed")
    )));

    // 3. Confirm-first write: AwaitingDecision(confirm) -> DecisionResolved(confirmed) -> Started(send).
    harness.script(
        "add jitter",
        classification(0.02, "existing_agent", &[("alpha", 0.96), ("NONE", 0.04)]),
    );
    let confirm_id = harness.dispatch("add jitter");
    harness
        .dispatcher()
        .confirm(confirm_id, None, 20.0)
        .unwrap();
    let confirm_events: Vec<ThreadEventKind> = harness
        .store
        .thread(confirm_id)
        .unwrap()
        .events
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(
        confirm_events,
        vec![
            ThreadEventKind::Queued,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "forward".to_owned(),
                target: Some("alpha".to_owned()),
                confidence: Some(0.96),
            },
            ThreadEventKind::AwaitingDecision {
                kind: "confirm".to_owned(),
            },
            ThreadEventKind::DecisionResolved {
                choice: "confirmed".to_owned(),
                target: Some("alpha".to_owned()),
            },
            ThreadEventKind::Started {
                kind: "send".to_owned(),
                agent: "alpha".to_owned(),
                parent: None,
                model: Some("claude-opus-5-5".to_owned()),
                fallback: None,
            },
        ]
    );

    // 4. Cancelled proposal: AwaitingDecision(confirm) -> DecisionResolved(cancelled).
    harness.script(
        "drop cache",
        classification(0.02, "existing_agent", &[("alpha", 0.95), ("NONE", 0.05)]),
    );
    let cancel_id = harness.dispatch("drop cache");
    ask::close_thread(&harness.store, &harness.tx, cancel_id, 25.0).unwrap();
    let cancel_events: Vec<ThreadEventKind> = harness
        .store
        .thread(cancel_id)
        .unwrap()
        .events
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert!(cancel_events.contains(&ThreadEventKind::AwaitingDecision {
        kind: "confirm".to_owned(),
    }));
    assert!(cancel_events.contains(&ThreadEventKind::DecisionResolved {
        choice: "cancelled".to_owned(),
        target: None,
    }));

    // 5. Spawn flow: AwaitingDecision(spawn) -> confirmed -> spawn-job -> Spawned -> Stopped.
    harness.script(
        "audit readme",
        classification(0.0, "new_agent", &[("NONE", 1.0)]),
    );
    let spawn_id = harness.dispatch("/new audit readme");
    harness
        .dispatcher()
        .confirm(spawn_id, Some(checkout.clone()), 30.0)
        .unwrap();
    let spawn_job = format!("dispatch-spawn-{spawn_id}");
    harness.tx.set(&spawn_job, LlmEngineState::Working, 101.5);
    harness.dispatcher().tick(102.0).unwrap();
    harness
        .tx
        .add("readme-audit-summary", LlmEngineState::Starting, &checkout);
    {
        let mut agents = harness.tx.agents.borrow_mut();
        let spawned = agents
            .iter_mut()
            .find(|agent| agent.name == "readme-audit-summary")
            .unwrap();
        spawned.tags = vec!["project".to_owned()];
        spawned.model = Some("gemini-4-neon".to_owned());
    }
    harness.tx.set(&spawn_job, LlmEngineState::Idle, 104.0);
    harness.tx.replies.borrow_mut().insert(
        spawn_job.clone(),
        "Spawned readme-audit-summary on antigravity/gemini-4-neon.".to_owned(),
    );
    harness.dispatcher().tick(105.0).unwrap();
    let spawn_events: Vec<ThreadEventKind> = harness
        .store
        .thread(spawn_id)
        .unwrap()
        .events
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(
        spawn_events,
        vec![
            ThreadEventKind::Queued,
            ThreadEventKind::Routed {
                classifier: "jev".to_owned(),
                intent: "spawn".to_owned(),
                target: None,
                confidence: Some(0.97),
            },
            ThreadEventKind::AwaitingDecision {
                kind: "spawn".to_owned(),
            },
            ThreadEventKind::DecisionResolved {
                choice: "confirmed".to_owned(),
                target: None,
            },
            ThreadEventKind::Started {
                kind: "spawn-job".to_owned(),
                agent: spawn_job.clone(),
                parent: None,
                model: None,
                fallback: None,
            },
            ThreadEventKind::Spawned {
                agent: "readme-audit-summary".to_owned(),
                model: Some("gemini-4-neon".to_owned()),
                tags: vec!["project".to_owned()],
            },
            ThreadEventKind::Stopped {
                agent: spawn_job,
                worktree_removed: false,
            },
        ]
    );
}

#[test]
fn helper_worktree_cleanup_removes_merged_and_closed_helpers_without_touching_real_agents() {
    let mut harness = Harness::new();
    let repo = repository(&harness.root.join("repo"));
    harness.settings.confirm_first = false;
    harness.tx.add("alpha", LlmEngineState::Working, &repo);

    // 1. Busy write spawns change-fork worktree; merging removes the helper worktree, not alpha.
    harness.script(
        "add retry jitter",
        classification(0.02, "existing_agent", &[("alpha", 0.96), ("NONE", 0.04)]),
    );
    let change_id = harness.dispatch("add retry jitter");
    let change_fork = harness
        .store
        .thread(change_id)
        .unwrap()
        .fork
        .unwrap()
        .fork_agent;
    let change_dir = harness
        .tx
        .agent(&change_fork)
        .unwrap()
        .unwrap()
        .working_directory;
    assert!(change_dir.exists());
    std::fs::write(change_dir.join("jitter.txt"), "jitter\n").unwrap();
    git(&change_dir, &["add", "jitter.txt"]);
    git(&change_dir, &["commit", "-q", "-m", "add jitter"]);
    harness.tx.set("alpha", LlmEngineState::Idle, 200.0);
    let merged = fork_merge::merge_fork(&harness.store, &harness.tx, change_id, 210.0).unwrap();
    assert_eq!(merged.status, ThreadStatus::Merged);
    assert!(!change_dir.exists(), "merged change-fork worktree removed");
    assert!(repo.exists(), "real agent checkout untouched");
    assert!(merged.events.iter().any(|event| {
        event.kind
            == ThreadEventKind::Stopped {
                agent: change_fork.clone(),
                worktree_removed: true,
            }
    }));

    // 2. Closed Q&A fork removes its worktree and records worktree_removed = true.
    let qa_id = harness.dispatch("? @alpha how does retry work?");
    let qa_fork = harness
        .store
        .thread(qa_id)
        .unwrap()
        .fork
        .unwrap()
        .fork_agent;
    let qa_dir = harness
        .tx
        .agent(&qa_fork)
        .unwrap()
        .unwrap()
        .working_directory;
    assert!(qa_dir.exists());
    let closed_qa = ask::close_thread(&harness.store, &harness.tx, qa_id, 220.0).unwrap();
    assert_eq!(closed_qa.status, ThreadStatus::Closed);
    assert!(!qa_dir.exists(), "closed qa-fork worktree removed");
    assert!(closed_qa.events.iter().any(|event| {
        event.kind
            == ThreadEventKind::Stopped {
                agent: qa_fork.clone(),
                worktree_removed: true,
            }
    }));

    // 3. Reaped idle Q&A fork removes its worktree and records worktree_removed = true.
    let qa_reap_id = harness.dispatch("? @alpha check backoff constants");
    let qa_reap_fork = harness
        .store
        .thread(qa_reap_id)
        .unwrap()
        .fork
        .unwrap()
        .fork_agent;
    let qa_reap_dir = harness
        .tx
        .agent(&qa_reap_fork)
        .unwrap()
        .unwrap()
        .working_directory;
    assert!(qa_reap_dir.exists());
    harness.tx.set(&qa_reap_fork, LlmEngineState::Idle, 300.0);
    let reaped = ask::reap_idle(&harness.store, &harness.tx, 45, 300.0 + 45.0 * 60.0).unwrap();
    assert_eq!(reaped, vec![qa_reap_id]);
    assert!(!qa_reap_dir.exists(), "reaped qa-fork worktree removed");
    let reaped_thread = harness.store.thread(qa_reap_id).unwrap();
    assert!(reaped_thread.events.iter().any(|event| {
        event.kind
            == ThreadEventKind::Stopped {
                agent: qa_reap_fork.clone(),
                worktree_removed: true,
            }
    }));

    // 4. Unmerged change-fork closed via close_thread does NOT delete its worktree.
    harness.tx.set("alpha", LlmEngineState::Working, 400.0);
    harness.script(
        "rewrite parser",
        classification(0.02, "existing_agent", &[("alpha", 0.96), ("NONE", 0.04)]),
    );
    let unmerged_id = harness.dispatch("rewrite parser");
    let unmerged_fork = harness
        .store
        .thread(unmerged_id)
        .unwrap()
        .fork
        .unwrap()
        .fork_agent;
    let unmerged_dir = harness
        .tx
        .agent(&unmerged_fork)
        .unwrap()
        .unwrap()
        .working_directory;
    assert!(unmerged_dir.exists());
    let closed_unmerged =
        ask::close_thread(&harness.store, &harness.tx, unmerged_id, 410.0).unwrap();
    assert!(
        unmerged_dir.exists(),
        "unmerged change-fork worktree preserved"
    );
    assert!(closed_unmerged.events.iter().any(|event| {
        event.kind
            == ThreadEventKind::Stopped {
                agent: unmerged_fork.clone(),
                worktree_removed: false,
            }
    }));

    // 5. Real agent worktree is never removed even if remove_worktree is called directly.
    assert!(!harness.tx.remove_worktree("alpha"));
    assert!(repo.exists());
}

#[test]
fn worker_samples_fresh_timestamps_across_sequential_events() {
    let mut harness = Harness::new();
    harness.script(
        "who is idle?",
        classification(0.99, "existing_agent", &[("NONE", 1.0)]),
    );
    let item = worker::enqueue(
        &harness.store,
        Line {
            text: "who is idle?".to_owned(),
            ..Line::default()
        },
        100.0,
    )
    .unwrap();

    // Stepping clock advances on every sample, mimicking wall-clock time spent in routing and
    // spawning the ask agent during a single `drain` call.
    let clock = std::cell::Cell::new(100.0);
    let tick_clock = || {
        let next = clock.get() + 0.5;
        clock.set(next);
        next
    };
    harness.dispatcher().drain(&tick_clock).unwrap();

    let after_drain = harness.store.thread(item.id).unwrap();
    let ask_agent = after_drain.job.as_ref().unwrap().agent.clone();
    assert_eq!(after_drain.events.len(), 3);
    let queued_at = after_drain.events[0].at;
    let routed_at = after_drain.events[1].at;
    let started_at = after_drain.events[2].at;
    assert!(
        queued_at < routed_at && routed_at < started_at,
        "expected strictly advancing timestamps across Queued -> Routed -> Started: {:?}",
        after_drain.events
    );

    // Move the ask agent through working -> idle with a reply, then run a single `tick_with`
    // call with a stepping clock so `Answered` and `Stopped` capture distinct timestamps.
    harness
        .tx
        .set(&ask_agent, LlmEngineState::Working, started_at + 1.0);
    harness.dispatcher().tick(started_at + 1.5).unwrap();
    harness
        .tx
        .set(&ask_agent, LlmEngineState::Idle, started_at + 5.0);
    harness
        .tx
        .replies
        .borrow_mut()
        .insert(ask_agent.clone(), "alpha is idle.".to_owned());

    clock.set(started_at + 5.0);
    harness.dispatcher().tick_with(&tick_clock).unwrap();

    let finished = harness.store.thread(item.id).unwrap();
    assert_eq!(finished.status, ThreadStatus::Answered);
    assert_eq!(finished.events.len(), 5);
    let answered_at = finished.events[3].at;
    let stopped_at = finished.events[4].at;
    assert!(
        started_at < answered_at && answered_at < stopped_at,
        "expected strictly advancing timestamps across Started -> Answered -> Stopped: {:?}",
        finished.events
    );
}
