//! Reads. A global question (no target) goes to a temporary `dispatch-ask` agent given the live
//! Agent Cards and open inbox summaries ([`ask_prompt`]); its real reply, read from its
//! transcript, is the answer. A question about a named agent that needs no research gets a Tier 0
//! line from its card. Tier 1 forks the owning agent with `tx fork --tag dispatch-qa`
//! (its model inherited, its own worktree, so it may read files, run tests and spawn
//! subagents without touching the live agent) and keeps the thread: follow-ups go to the fork,
//! staleness compares the parent's activity with what it was at fork time, promotion re-tags the
//! fork `dispatch-change` so it can be merged back, and closing or the idle TTL stops it.

use std::path::Path;

use crate::forking;
use crate::store::Store;
use crate::tx::{AgentInfo, InboxItem, Tx};
use crate::types::{
    AgentCard, Correction, DispatchId, ForkKind, ForkThread, LedgerEntry, Thread, ThreadEventKind,
    ThreadStatus,
};
use crate::{Error, Result};
use tx_core::state::LlmEngineState;
use tx_inbox::last_reply::summarize_line;

/// Recent dispatch turns a global question's context recalls.
pub const MEMORY_TURNS: usize = 60;
/// The longest outcome a recalled turn shows, in characters.
const MEMORY_CHARACTERS: usize = 200;
/// How a global question's answering agent replies: briefly, in plain words.
pub const ANSWER_STYLE: &str = "Skip any self-introduction. Reply in 1-3 short, direct sentences \
     max (plain text, no headers, no bullet essays, no filler). Only inspect files if strictly \
     needed.";
/// Agents listed in a global question's context.
const GLOBAL_LIMIT: usize = 12;

fn card_line(card: &AgentCard) -> String {
    let mut line = format!("{}: {}", card.name, card.state);
    if let Some(branch) = &card.branch {
        line.push_str(&format!(" on {branch}"));
    }
    if !card.project.is_empty() {
        line.push_str(&format!(" ({})", card.project));
    }
    if let Some(summary) = &card.latest_summary {
        line.push_str(&format!(" — {summary}"));
    }
    line
}

/// The Tier 0 answer about the named agent `target`, from its card.
pub fn tier0_answer(target: &str, cards: &[AgentCard]) -> String {
    let Some(card) = cards.iter().find(|card| card.name == target) else {
        return format!("{target} is not running.");
    };
    let mut answer = card_line(card);
    if card.latest_summary.is_none() {
        answer.push_str(" — no inbox summary yet");
    }
    if !card.recent_dispatches.is_empty() {
        answer.push_str(&format!("; recent: {}", card.recent_dispatches.join(" | ")));
    }
    answer
}

/// The first message of a global question's answering agent: what tx knows now (the cards, the
/// open inbox items) and the question, to answer briefly without changing anything.
/// One recalled dispatch turn: what the operator wrote, and what came of it in brief.
fn memory_line(thread: &Thread) -> String {
    let outcome = match (&thread.answer, &thread.error) {
        (Some(answer), _) => summarize_line(answer),
        (None, Some(error)) => format!("failed: {}", summarize_line(error)),
        (None, None) => {
            let status = serde_json::to_value(thread.status).expect("a status serializes");
            let status = status.as_str().unwrap_or_default().to_owned();
            match &thread.target {
                Some(target) => format!("{status} ({target})"),
                None => status,
            }
        }
    };
    let outcome: String = outcome.chars().take(MEMORY_CHARACTERS).collect();
    format!(
        "- #{} operator: {} → {outcome}",
        thread.id,
        summarize_line(&thread.text)
    )
}

/// `lines` one per row, or `empty` when there are none.
fn section(lines: Vec<String>, empty: &str) -> String {
    if lines.is_empty() {
        empty.to_owned()
    } else {
        lines.join("\n")
    }
}

fn agents_section(cards: &[AgentCard]) -> String {
    section(
        cards
            .iter()
            .take(GLOBAL_LIMIT)
            .map(|card| format!("- {}", card_line(card)))
            .collect(),
        "(no agents running)",
    )
}

fn memory_section(recent: &[Thread]) -> String {
    section(
        recent[recent.len().saturating_sub(MEMORY_TURNS)..]
            .iter()
            .map(memory_line)
            .collect(),
        "(none)",
    )
}

/// The context file of a global question (`asks/ask-<id>.md`): the question (and `note`, when
/// dispatch has something to say about it), the live Agent Cards, the open inbox items, and the
/// last [`MEMORY_TURNS`] of `recent` (the dispatch chat so far, oldest first, so a follow-up
/// knows what was just asked). A file, not the prompt: the prompt reaches the agent through
/// `tmux new-session`, whose whole command must stay under ~16 KiB.
pub fn ask_context(
    id: DispatchId,
    text: &str,
    note: Option<&str>,
    cards: &[AgentCard],
    inbox: &[InboxItem],
    recent: &[Thread],
) -> String {
    let note = note
        .map(|note| format!("Note: {note}\n\n"))
        .unwrap_or_default();
    let items = section(
        inbox
            .iter()
            .map(|item| format!("- {} ({}): {}", item.agent, item.kind, item.summary))
            .collect(),
        "(none)",
    );
    format!(
        "# Dispatch #{id}: the operator's question\n\n{text}\n\n{note}\
         ## How to answer\n\n{ANSWER_STYLE}\n\n\
         ## How tx-dispatch works\n\n\
         - Routing: pre-router (`@agent`, `?`, `!`, `/new`, redirects) → Jev (`jev-1.16.0` via TypeSafe AI, or heuristic fallback when `TYPESAFE_API_KEY` is unset) → calibrated policy table.\n\
         - Reads: global questions spawn a lightweight read-only `dispatch-ask-*` agent (stopped after answering); targeted questions `tx fork` the owning agent as `dispatch-qa-*` (falling back to `dispatch-ask-*` if fork fails).\n\
         - Writes & spawns: idle writes use `tx send`, busy writes fork `dispatch-change-*` (merged back with `/merge`), and spawns run a `TX-ASSISTANT` `dispatch-spawn-*` job; `confirm_first` holds writes/IDE chores and all spawns in a Decision Card.\n\
         - Observability: every thread records a typed event trace (`events`) shown as a live-timed breadcrumb and expandable via `/trace [N|all]` or `t` in NORMAL mode.\n\n\
         ## Agents (live Agent Cards)\n\n{}\n\n\
         ## Open inbox items\n\n{items}\n\n\
         ## Recent dispatch chat (oldest first, for follow-ups)\n\n{}\n",
        agents_section(cards),
        memory_section(recent)
    )
}

/// The context file of a confirmed spawn (`asks/ask-<id>.md`) for its TX-ASSISTANT job: the
/// operator's request, what to run (`tx create` with a clean name, the asked engine/model/effort,
/// a working directory, a tag, then `tx group`), how to reply, and what it may need to choose:
/// the focus envelope, the known checkouts, the live agents and the recent chat.
pub fn spawn_context(
    thread: &Thread,
    cards: &[AgentCard],
    recent: &[Thread],
    cwd: Option<&Path>,
) -> String {
    let id = thread.id;
    let directory = match cwd {
        Some(cwd) => format!("`--cwd {}` (the operator chose it)", cwd.display()),
        None => "`--cwd`: the known checkout below that the request is about; choose the best \
                 match yourself"
            .to_owned(),
    };
    let mut checkouts: Vec<String> = cards
        .iter()
        .filter_map(|card| {
            card.checkout
                .as_ref()
                .map(|checkout| format!("- {} ({})", checkout.display(), card.project))
        })
        .collect();
    checkouts.sort();
    checkouts.dedup();
    let focus = thread.focus_envelope.as_deref().unwrap_or("(none)");
    format!(
        "# Dispatch #{id}: start a new agent session\n\n\
         The operator asked:\n\n> {}\n\n\
         ## What to do\n\n\
         Start exactly one new tx agent session for this request with `tx create` (see `tx help`, \
         `tx engines` and the tx-sessions skill):\n\
         - a clean, descriptive kebab-case name of 2-4 words saying what it works on;\n\
         - the engine, model and effort the request asks for (`--engine`, `--model`, `--effort`), \
           else the defaults;\n\
         - {directory};\n\
         - a meaningful, non-empty `--tag` (required: the project or the topic) and `--prompt` \
           carrying the operator's request;\n\
         - then always group it (required): `tx group <name> <group>`.\n\n\
         Start nothing else and edit no files. Reply in 1-2 sentences that begin exactly with \
         `Spawned <name>`, then give its engine/model, tag/group and working directory.\n\n\
         ## Focus envelope\n\n{focus}\n\n\
         ## Known checkouts\n\n{}\n\n\
         ## Agents (live Agent Cards)\n\n{}\n\n\
         ## Recent dispatch chat (oldest first)\n\n{}\n",
        sanitize_quote(&thread.text),
        section(checkouts, "(none known)"),
        agents_section(cards),
        memory_section(recent)
    )
}

/// The request as one quoted paragraph.
fn sanitize_quote(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join("\n> ")
}

/// The one-line first message of a confirmed spawn's TX-ASSISTANT job.
pub fn spawn_prompt(id: DispatchId, context: &Path) -> String {
    format!(
        "[dispatch #{id}] Read {} and do what it says: start the new agent session the operator \
         asked for, then reply as it asks.",
        context.display()
    )
}

/// The agent a spawn job reports starting: the word after `Spawned` in its reply, without quotes
/// or punctuation around it.
pub fn spawned_name(reply: &str) -> Option<String> {
    let at = reply.find("Spawned ")?;
    let word = reply[at + "Spawned ".len()..].split_whitespace().next()?;
    let name = word.trim_matches(|character: char| {
        !(character.is_alphanumeric() || character == '-' || character == '_' || character == '.')
    });
    let name = name.trim_end_matches('.');
    (!name.is_empty()).then(|| name.to_owned())
}

/// The one-line first message of a global question's answering agent: where its context is, where
/// older history is, and to answer briefly without changing anything.
pub fn ask_prompt(id: DispatchId, context: &Path, threads: &Path) -> String {
    format!(
        "[dispatch #{id}] Read {} (the operator's question, the live agents, the open inbox and the \
         recent dispatch chat; older dispatch history is in {}) and answer the question. \
         {ANSWER_STYLE} Read-only: do not edit, create or delete any files, and do not start, \
         message or stop agents.",
        context.display(),
        threads.display()
    )
}

/// The Q&A fork's first message: the question, framed as research on the fork's own copy.
pub fn qa_prompt(id: DispatchId, text: &str) -> String {
    format!(
        "[via dispatch #{id}] The operator forked your session to ask a question while you work. \
         Research it here (read files, run tests or subagents as needed) without changing the \
         original task's code unless asked, and answer concisely.\n\n{text}"
    )
}

/// Tier 1: forks `parent` with the question.
pub fn start_qa(
    tx: &dyn Tx,
    id: DispatchId,
    parent: &AgentInfo,
    text: &str,
    now: f64,
) -> Result<ForkThread> {
    forking::start_fork(tx, ForkKind::Qa, id, parent, &qa_prompt(id, text), now)
}

/// The parent has moved since the fork: its activity stamp passed the one recorded.
pub fn parent_updated(fork: &ForkThread, parent: &AgentInfo) -> bool {
    match (parent.last_activity_at, fork.parent_activity_at) {
        (Some(now), Some(then)) => now > then,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn fork_of(thread: &Thread) -> Result<&ForkThread> {
    thread
        .fork
        .as_ref()
        .ok_or_else(|| Error::failed(format!("#{} has no fork", thread.id)))
}

/// The thread's fork agent, refused when it has ended or is gone: a follow-up or a promotion
/// needs a live conversation.
fn running_fork(tx: &dyn Tx, thread: &Thread, fork: &ForkThread) -> Result<AgentInfo> {
    match tx.agent(&fork.fork_agent)? {
        Some(agent) if agent.state != LlmEngineState::Ended => Ok(agent),
        _ => Err(Error::failed(format!(
            "#{}: fork {} has ended; ask again to open a new one: tx dispatch '? @{} …'",
            thread.id, fork.fork_agent, fork.parent_agent
        ))),
    }
}

/// `tx dispatch followup <id> -- <text>`: typed into the thread's fork; the thread waits for
/// that turn again.
pub fn followup(
    store: &Store,
    tx: &dyn Tx,
    id: DispatchId,
    text: &str,
    now: f64,
) -> Result<Thread> {
    let thread = store.thread(id)?;
    let fork = fork_of(&thread)?;
    let agent = running_fork(tx, &thread, fork)?;
    tx.send(&fork.fork_agent, &format!("[via dispatch #{id}] {text}"))?;
    store.update_thread(id, now, |thread| {
        let fork = thread.fork.as_mut().expect("checked above");
        fork.turn = forking::new_turn(&fork.fork_agent, now);
        let kind = match fork.kind {
            ForkKind::Qa => {
                thread.status = ThreadStatus::QaFork;
                "qa-fork"
            }
            ForkKind::Change => {
                thread.status = ThreadStatus::ChangeFork;
                "change-fork"
            }
        };
        let fork_agent = fork.fork_agent.clone();
        let parent_agent = fork.parent_agent.clone();
        thread.push_event(
            now,
            ThreadEventKind::Started {
                kind: kind.to_owned(),
                agent: fork_agent,
                parent: Some(parent_agent),
                model: agent.model,
                fallback: None,
            },
        );
    })
}

/// `tx dispatch promote <id>`: the Q&A fork becomes a change fork (tag `dispatch-change`, no idle
/// reaping), ready for `merge-fork` once it has committed.
pub fn promote(store: &Store, tx: &dyn Tx, id: DispatchId, now: f64) -> Result<Thread> {
    let thread = store.thread(id)?;
    let fork = fork_of(&thread)?;
    if fork.kind == ForkKind::Change {
        return Err(Error::failed(format!("#{id} is already a change fork")));
    }
    let agent = running_fork(tx, &thread, fork)?;
    let tags: Vec<String> = agent
        .tags
        .into_iter()
        .filter(|tag| tag != ForkKind::Qa.tag())
        .chain([ForkKind::Change.tag().to_owned()])
        .collect();
    tx.set_tags(&fork.fork_agent, tags)?;
    store.update_thread(id, now, |thread| {
        let fork = thread.fork.as_mut().expect("checked above");
        fork.kind = ForkKind::Change;
        fork.promoted = true;
        thread.status = ThreadStatus::ChangeFork;
    })
}

/// `tx dispatch close-thread <id>`: stops the thread's fork or job when it still runs, and
/// closes it. Closing a proposal (confirming, approval, asking) is logged as "not wanted".
pub fn close_thread(store: &Store, tx: &dyn Tx, id: DispatchId, now: f64) -> Result<Thread> {
    let thread = store.thread(id)?;
    let target = match (&thread.fork, &thread.job, thread.status) {
        (Some(fork), _, _) => Some((fork.fork_agent.clone(), fork.kind == ForkKind::Qa)),
        (None, Some(job), ThreadStatus::Running | ThreadStatus::Reading) => {
            Some((job.agent.clone(), true))
        }
        _ => None,
    };
    let mut stopped_agent = None;
    if let Some((agent, cleanup_worktree)) = target
        && let Some(info) = tx.agent(&agent)?
        && info.state != LlmEngineState::Ended
    {
        tx.stop(&agent)?;
        let worktree_removed = if cleanup_worktree {
            tx.remove_worktree(&agent)
        } else {
            false
        };
        stopped_agent = Some((agent, worktree_removed));
    }
    let was_pending = matches!(
        thread.status,
        ThreadStatus::Confirming | ThreadStatus::AwaitingApproval | ThreadStatus::Asking
    );
    if was_pending {
        store.append_ledger(&LedgerEntry::Correction {
            id,
            at: now,
            correction: Correction::Close,
        })?;
    }
    let closed = store.update_thread(id, now, |thread| {
        thread.status = ThreadStatus::Closed;
        if was_pending {
            thread.push_event(
                now,
                ThreadEventKind::DecisionResolved {
                    choice: "cancelled".to_owned(),
                    target: None,
                },
            );
        }
        if let Some((agent, worktree_removed)) = stopped_agent {
            thread.push_event(
                now,
                ThreadEventKind::Stopped {
                    agent,
                    worktree_removed,
                },
            );
        }
    })?;
    tx.inbox_resolve(id);
    Ok(closed)
}

/// Stops unpromoted Q&A forks idle for `ttl_mins` (their answer read or not) and closes their
/// threads; the ids closed.
pub fn reap_idle(store: &Store, tx: &dyn Tx, ttl_mins: u64, now: f64) -> Result<Vec<DispatchId>> {
    let mut reaped = Vec::new();
    for thread in store.threads()?.into_values() {
        let Some(fork) = &thread.fork else { continue };
        if fork.kind != ForkKind::Qa
            || !matches!(thread.status, ThreadStatus::QaFork | ThreadStatus::Answered)
        {
            continue;
        }
        let Some(agent) = tx.agent(&fork.fork_agent)? else {
            continue;
        };
        let idle_since = agent.last_activity_at.unwrap_or(agent.created_at);
        if agent.state == LlmEngineState::Idle && now - idle_since >= (ttl_mins * 60) as f64 {
            tx.stop(&fork.fork_agent)?;
            let worktree_removed = tx.remove_worktree(&fork.fork_agent);
            let fork_agent = fork.fork_agent.clone();
            store.update_thread(thread.id, now, |thread| {
                thread.status = ThreadStatus::Closed;
                thread
                    .answer
                    .get_or_insert_with(|| "closed after its idle TTL".to_owned());
                thread.push_event(
                    now,
                    ThreadEventKind::Stopped {
                        agent: fork_agent,
                        worktree_removed,
                    },
                );
            })?;
            reaped.push(thread.id);
        }
    }
    Ok(reaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, state: &str, summary: Option<&str>) -> AgentCard {
        AgentCard {
            name: name.to_owned(),
            project: "backend".to_owned(),
            branch: Some("fix/rate-limiter".to_owned()),
            tags: vec![],
            state: state.to_owned(),
            latest_summary: summary.map(str::to_owned),
            recent_dispatches: vec!["add jitter".to_owned()],
            checkout: None,
        }
    }

    #[test]
    fn tier0_answers_about_one_named_agent() {
        let cards = [
            card("alpha", "idle", Some("6 regression tests passing")),
            card("beta", "waiting", None),
        ];
        assert_eq!(
            tier0_answer("alpha", &cards),
            "alpha: idle on fix/rate-limiter (backend) — 6 regression tests passing; recent: add jitter"
        );
        assert_eq!(tier0_answer("gamma", &cards), "gamma is not running.");
    }

    #[test]
    fn the_ask_context_carries_the_cards_the_inbox_the_chat_and_the_question() {
        let cards = [card("alpha", "idle", Some("6 regression tests passing"))];
        let inbox = [InboxItem {
            id: "i1".to_owned(),
            key: "agent:beta".to_owned(),
            agent: "beta".to_owned(),
            kind: "waiting".to_owned(),
            summary: "approve the migration?".to_owned(),
        }];
        let mut earlier = Thread::queued(&crate::types::QueueItem {
            id: 5,
            text: "what is alpha doing?".to_owned(),
            inbox_item: None,
            pane: None,
            focus_envelope: None,
            cwd: None,
            mock: false,
            created_at: 1.0,
        });
        earlier.status = ThreadStatus::Answered;
        earlier.answer = Some("alpha is running the\nregression suite.".to_owned());
        let mut sent = earlier.clone();
        sent.id = 6;
        sent.text = "@alpha add jitter".to_owned();
        sent.status = ThreadStatus::Sent;
        sent.answer = None;
        sent.target = Some("alpha".to_owned());
        let context = ask_context(
            7,
            "who is waiting on me?",
            None,
            &cards,
            &inbox,
            &[earlier, sent],
        );
        assert!(
            context
                .starts_with("# Dispatch #7: the operator's question\n\nwho is waiting on me?\n"),
            "{context}"
        );
        for expected in [
            "- #5 operator: what is alpha doing? → alpha is running the regression suite.",
            "- #6 operator: @alpha add jitter → sent (alpha)",
            "- alpha: idle on fix/rate-limiter (backend) — 6 regression tests passing",
            "- beta (waiting): approve the migration?",
        ] {
            assert!(context.contains(expected), "{expected}: {context}");
        }
        let empty = ask_context(
            8,
            "status?",
            Some("alpha could not be forked yet."),
            &[],
            &[],
            &[],
        );
        assert!(
            empty.contains(&format!("## How to answer\n\n{ANSWER_STYLE}")),
            "{empty}"
        );
        for expected in [
            "## How tx-dispatch works",
            "jev-1.16.0",
            "dispatch-ask-*",
            "dispatch-qa-*",
            "dispatch-spawn-*",
            "dispatch-change-*",
            "confirm_first",
            "/trace [N|all]",
        ] {
            assert!(empty.contains(expected), "{expected}: {empty}");
        }
        assert!(
            empty.starts_with("# Dispatch #8: the operator's question\n\nstatus?\n\nNote: alpha could not be forked yet.\n\n"),
            "{empty}"
        );
        assert!(
            empty.contains("## Agents (live Agent Cards)\n\n(no agents running)")
                && empty.contains("## Open inbox items\n\n(none)")
                && empty
                    .contains("## Recent dispatch chat (oldest first, for follow-ups)\n\n(none)"),
            "{empty}"
        );
        let many: Vec<Thread> = (1..=70)
            .map(|id| {
                let mut thread = Thread::queued(&crate::types::QueueItem {
                    id,
                    text: format!("question {id}"),
                    inbox_item: None,
                    pane: None,
                    focus_envelope: None,
                    cwd: None,
                    mock: false,
                    created_at: 1.0,
                });
                thread.status = ThreadStatus::Closed;
                thread
            })
            .collect();
        let recalled = ask_context(71, "and?", None, &[], &[], &many);
        assert!(!recalled.contains("question 10 →"), "only the last sixty");
        assert!(
            recalled.contains("- #11 operator: question 11 → closed"),
            "{recalled}"
        );
        assert!(
            recalled.contains("- #70 operator: question 70 → closed"),
            "{recalled}"
        );
    }

    #[test]
    fn the_ask_prompt_is_one_short_read_only_line_pointing_at_the_files() {
        let prompt = ask_prompt(
            7,
            Path::new("/data/plugins/dispatch/asks/ask-7.md"),
            Path::new("/data/plugins/dispatch/threads.json"),
        );
        assert!(
            prompt.starts_with("[dispatch #7] Read /data/plugins/dispatch/asks/ask-7.md "),
            "{prompt}"
        );
        assert!(
            prompt.contains("older dispatch history is in /data/plugins/dispatch/threads.json"),
            "{prompt}"
        );
        assert!(
            prompt.contains("do not edit, create or delete any files"),
            "{prompt}"
        );
        assert!(prompt.contains(ANSWER_STYLE), "{prompt}");
        assert!(
            !prompt.contains('\n') && prompt.len() < 1024,
            "safe for tmux: {prompt}"
        );
    }

    #[test]
    fn the_spawn_context_asks_for_a_clean_named_grouped_session_and_a_parsable_reply() {
        let mut thread = Thread::queued(&crate::types::QueueItem {
            id: 9,
            text: "start an agent on codex to add rate limiting".to_owned(),
            inbox_item: None,
            pane: None,
            focus_envelope: Some("<tx-command-prompt session-name='home'/>".to_owned()),
            cwd: None,
            mock: false,
            created_at: 1.0,
        });
        thread.status = ThreadStatus::AwaitingApproval;
        let mut alpha = card("alpha", "idle", None);
        alpha.checkout = Some("/src/backend".into());
        let context = spawn_context(&thread, &[alpha.clone(), alpha], &[], None);
        for expected in [
            "# Dispatch #9: start a new agent session",
            "> start an agent on codex to add rate limiting",
            "clean, descriptive kebab-case name",
            "`--engine`, `--model`, `--effort`",
            "choose the best match yourself",
            "a meaningful, non-empty `--tag` (required",
            "always group it (required): `tx group <name> <group>`",
            "begin exactly with `Spawned <name>`",
            "<tx-command-prompt session-name='home'/>",
            "## Known checkouts\n\n- /src/backend (backend)\n\n",
        ] {
            assert!(context.contains(expected), "{expected}: {context}");
        }
        let chosen = spawn_context(&thread, &[], &[], Some(Path::new("/src/web")));
        assert!(
            chosen.contains("`--cwd /src/web` (the operator chose it)"),
            "{chosen}"
        );
        assert!(
            chosen.contains("## Known checkouts\n\n(none known)"),
            "{chosen}"
        );
        let prompt = spawn_prompt(9, Path::new("/data/plugins/dispatch/asks/ask-9.md"));
        assert!(prompt.starts_with("[dispatch #9] Read /data/plugins/dispatch/asks/ask-9.md "));
        assert!(!prompt.contains('\n') && prompt.len() < 512);
    }

    #[test]
    fn the_spawned_name_is_read_from_the_jobs_reply() {
        assert_eq!(
            spawned_name(
                "Spawned `backend-rate-limiting` on codex/gpt-5, tag backend, in /src/backend."
            ),
            Some("backend-rate-limiting".to_owned())
        );
        assert_eq!(
            spawned_name("Done. Spawned web-docs."),
            Some("web-docs".to_owned())
        );
        assert_eq!(
            spawned_name("I could not start it: no checkout matched."),
            None
        );
    }
}
