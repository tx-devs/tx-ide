//! Busy-agent forks and merge-back (D1, D9). A write for an agent that is `working` never
//! interrupts it: it goes to `tx fork <parent> --tag dispatch-change`, recording the parent
//! worktree's `HEAD` as `base_sha`. `tx dispatch merge-fork` brings the work back, simplest
//! first:
//!
//! 1. Parent working → `merge-queued` (the worker retries once it is idle); its worktree is never
//!    touched mid-turn.
//! 2. Parent worktree with uncommitted tracked changes, or a fork with uncommitted work, or no
//!    commits → `merge-blocked`, nothing touched.
//! 3. Cherry-pick `base_sha..fork HEAD` onto the parent's branch. On a conflict:
//!    `git cherry-pick --abort`, a note under `conflicts/<id>.md`, `merge-conflict`.
//! 4. A concise summary typed into the parent (goal, commits, files, re-read reminder).
//! 5. The fork is stopped; `merged`.

use std::path::PathBuf;

use crate::forking;
use crate::git;
use crate::store::{CONFLICTS_DIR, Store};
use crate::tx::{AgentInfo, Tx};
use crate::types::{
    DispatchId, ForkKind, ForkThread, MergeState, Thread, ThreadEventKind, ThreadStatus,
};
use crate::{Error, Result};
use tx_core::state::LlmEngineState;

/// The change fork's first message: the operator's words, behind one line of context.
pub fn change_prompt(id: DispatchId, text: &str) -> String {
    format!(
        "[via dispatch #{id}] You are a fork of your session, started because the original is \
         busy. Make this change here and commit it; it will be cherry-picked back onto the \
         original branch.\n\n{text}"
    )
}

/// Forks the busy `parent` for the write `text`.
pub fn start_change(
    tx: &dyn Tx,
    id: DispatchId,
    parent: &AgentInfo,
    text: &str,
    now: f64,
) -> Result<ForkThread> {
    forking::start_fork(
        tx,
        ForkKind::Change,
        id,
        parent,
        &change_prompt(id, text),
        now,
    )
}

/// `42`, `#42`, or the fork agent's name: the dispatch id.
pub fn resolve(store: &Store, id_or_fork: &str) -> Result<DispatchId> {
    if let Ok(id) = id_or_fork.trim_start_matches('#').parse::<DispatchId>() {
        return Ok(id);
    }
    store
        .threads()?
        .values()
        .find(|thread| {
            thread
                .fork
                .as_ref()
                .is_some_and(|fork| fork.fork_agent == id_or_fork)
        })
        .map(|thread| thread.id)
        .ok_or_else(|| Error::failed(format!("no dispatch fork {id_or_fork}")))
}

fn settle(
    store: &Store,
    id: DispatchId,
    now: f64,
    status: ThreadStatus,
    merge: MergeState,
    events: Vec<ThreadEventKind>,
) -> Result<Thread> {
    store.update_thread(id, now, |thread| {
        thread.status = status;
        thread.merge = Some(merge);
        for event in events {
            if matches!(event, ThreadEventKind::MergeQueued { .. })
                && thread
                    .events
                    .last()
                    .is_some_and(|last| matches!(last.kind, ThreadEventKind::MergeQueued { .. }))
            {
                continue;
            }
            thread.push_event(now, event);
        }
    })
}

fn stopped(note: String, now: f64) -> MergeState {
    MergeState {
        commits: Vec::new(),
        files: Vec::new(),
        note: Some(note),
        note_path: None,
        at: now,
    }
}

/// One merge attempt for thread `id`; the thread as it ends up.
pub fn merge_fork(store: &Store, tx: &dyn Tx, id: DispatchId, now: f64) -> Result<Thread> {
    let thread = store.thread(id)?;
    let fork = thread
        .fork
        .clone()
        .ok_or_else(|| Error::failed(format!("#{id} has no fork to merge")))?;
    if fork.kind != ForkKind::Change {
        return Err(Error::failed(format!(
            "#{id} is a Q&A fork: `tx dispatch promote {id}` first"
        )));
    }
    if thread.status == ThreadStatus::Merged {
        return Err(Error::failed(format!("#{id} is already merged")));
    }
    let Some(parent) = tx
        .agent(&fork.parent_agent)?
        .filter(|parent| parent.state != LlmEngineState::Ended)
    else {
        let reason = format!("parent {} is not running", fork.parent_agent);
        return settle(
            store,
            id,
            now,
            ThreadStatus::MergeBlocked,
            stopped(reason.clone(), now),
            vec![ThreadEventKind::MergeBlocked { reason }],
        );
    };
    if matches!(
        parent.state,
        LlmEngineState::Working | LlmEngineState::Starting
    ) {
        return settle(
            store,
            id,
            now,
            ThreadStatus::MergeQueued,
            stopped(
                format!(
                    "{} is {}; merging once it is idle",
                    parent.name,
                    parent.state.as_str()
                ),
                now,
            ),
            vec![ThreadEventKind::MergeQueued {
                fork: fork.fork_agent.clone(),
                parent: fork.parent_agent.clone(),
            }],
        );
    }
    let dirty = git::tracked_changes(&parent.working_directory)?;
    if !dirty.is_empty() {
        let reason = format!(
            "{} has uncommitted changes: {}",
            parent.name,
            dirty.join(", ")
        );
        return settle(
            store,
            id,
            now,
            ThreadStatus::MergeBlocked,
            stopped(reason.clone(), now),
            vec![ThreadEventKind::MergeBlocked { reason }],
        );
    }
    let fork_agent = tx
        .agent(&fork.fork_agent)?
        .ok_or_else(|| Error::failed(format!("#{id}: fork {} is gone", fork.fork_agent)))?;
    let fork_directory = &fork_agent.working_directory;
    let unsaved = git::tracked_changes(fork_directory)?;
    if !unsaved.is_empty() {
        let reason = format!(
            "{} has uncommitted changes ({}); ask it to commit: tx dispatch followup {id} -- commit your work",
            fork.fork_agent,
            unsaved.join(", ")
        );
        return settle(
            store,
            id,
            now,
            ThreadStatus::MergeBlocked,
            stopped(reason.clone(), now),
            vec![ThreadEventKind::MergeBlocked { reason }],
        );
    }
    let fork_head = git::head(fork_directory)?;
    let commits = git::commits_between(fork_directory, &fork.base_sha, &fork_head)?;
    if commits.is_empty() {
        let reason = format!(
            "{} has no commits since {}",
            fork.fork_agent,
            short(&fork.base_sha)
        );
        return settle(
            store,
            id,
            now,
            ThreadStatus::MergeBlocked,
            stopped(reason.clone(), now),
            vec![ThreadEventKind::MergeBlocked { reason }],
        );
    }
    let files = git::files_between(fork_directory, &fork.base_sha, &fork_head)?;
    let mut pick: Vec<&str> = vec!["cherry-pick"];
    pick.extend(commits.iter().map(String::as_str));
    if let Err(error) = git::run(&parent.working_directory, &pick) {
        let aborted = git::run(&parent.working_directory, &["cherry-pick", "--abort"]);
        let note_path = write_conflict_note(
            store,
            &thread,
            &fork,
            &commits,
            &files,
            &error,
            aborted.err(),
        )?;
        let reason = format!(
            "cherry-pick conflicted and was aborted; see {}",
            note_path.display()
        );
        return settle(
            store,
            id,
            now,
            ThreadStatus::MergeConflict,
            MergeState {
                commits,
                files,
                note: Some(reason.clone()),
                note_path: Some(note_path),
                at: now,
            },
            vec![ThreadEventKind::MergeBlocked { reason }],
        );
    }
    let subjects = git::subjects(fork_directory, &commits)?;
    tx.send(
        &parent.name,
        &merge_summary(&thread, &fork, &subjects, &files),
    )?;
    let mut events = vec![ThreadEventKind::Merged {
        fork: fork.fork_agent.clone(),
        parent: fork.parent_agent.clone(),
    }];
    if fork_agent.state != LlmEngineState::Ended {
        tx.stop(&fork.fork_agent)?;
        let worktree_removed = tx.remove_worktree(&fork.fork_agent);
        events.push(ThreadEventKind::Stopped {
            agent: fork.fork_agent.clone(),
            worktree_removed,
        });
    } else {
        let _ = tx.remove_worktree(&fork.fork_agent);
    }
    settle(
        store,
        id,
        now,
        ThreadStatus::Merged,
        MergeState {
            commits,
            files,
            note: None,
            note_path: None,
            at: now,
        },
        events,
    )
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

/// What the parent is told once the fork's commits are on its branch.
pub fn merge_summary(
    thread: &Thread,
    fork: &ForkThread,
    subjects: &[String],
    files: &[String],
) -> String {
    format!(
        "[via dispatch #{}] Merged fork {} into your branch: {} commit(s) — {}. Files: {}. Goal: {}. \
         Re-read these files before editing them.",
        thread.id,
        fork.fork_agent,
        subjects.len(),
        subjects.join("; "),
        files.join(", "),
        thread.text
    )
}

fn write_conflict_note(
    store: &Store,
    thread: &Thread,
    fork: &ForkThread,
    commits: &[String],
    files: &[String],
    error: &Error,
    abort_error: Option<Error>,
) -> Result<PathBuf> {
    let directory = store.path(CONFLICTS_DIR);
    std::fs::create_dir_all(&directory).map_err(|error| Error::io(&directory, error))?;
    let path = directory.join(format!("{}.md", thread.id));
    let mut note = format!(
        "# Merge conflict: dispatch #{id}\n\n\
         Fork `{fork_agent}` could not be cherry-picked onto `{parent}`; the cherry-pick was aborted \
         and `{parent}`'s worktree is as it was.\n\n\
         - goal: {text}\n- base: {base}\n- commits: {commits}\n- files: {files}\n\n\
         git said:\n\n```\n{error}\n```\n\n\
         Resolve by hand, or ask `{parent}` to reconcile: `tx send {parent} -- cherry-pick {commits}`.\n",
        id = thread.id,
        fork_agent = fork.fork_agent,
        parent = fork.parent_agent,
        text = thread.text,
        base = fork.base_sha,
        commits = commits.join(" "),
        files = files.join(", "),
    );
    if let Some(abort_error) = abort_error {
        note.push_str(&format!(
            "\n`git cherry-pick --abort` failed too: {abort_error}\n"
        ));
    }
    std::fs::write(&path, note).map_err(|error| Error::io(&path, error))?;
    Ok(path)
}
