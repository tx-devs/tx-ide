//! The few `git` commands the dispatcher runs on agent worktrees: project and branch for Agent
//! Cards, `HEAD` for a fork's base, cleanliness and cherry-pick for merge-back.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Error, Result};

/// `git -C <directory> <args>`: stdout, trimmed; `Err` with stderr when git fails.
pub fn run(directory: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|error| Error::failed(format!("git: {error}")))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Err(Error::failed(format!(
        "git -C {} {}: {}",
        directory.display(),
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

pub fn head(directory: &Path) -> Result<String> {
    run(directory, &["rev-parse", "HEAD"])
}

/// The checked-out branch; `None` on a detached `HEAD`.
pub fn branch(directory: &Path) -> Option<String> {
    run(directory, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok()
}

/// The checkout a worktree belongs to: the directory holding the common `.git`.
pub fn checkout_of(directory: &Path) -> Option<PathBuf> {
    let common = run(
        directory,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()?;
    let common = PathBuf::from(common);
    if common.file_name().is_some_and(|name| name == ".git") {
        return common.parent().map(Path::to_path_buf);
    }
    Some(common)
}

/// Uncommitted changes to tracked files, one `git status --porcelain` line each. Untracked files
/// do not count: every agent worktree carries an untracked `.claude/`.
pub fn tracked_changes(directory: &Path) -> Result<Vec<String>> {
    let status = run(
        directory,
        &["status", "--porcelain", "--untracked-files=no"],
    )?;
    Ok(status.lines().map(str::to_owned).collect())
}

/// `base..head`, oldest first.
pub fn commits_between(directory: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let range = format!("{base}..{head}");
    let list = run(directory, &["rev-list", "--reverse", &range])?;
    Ok(list.lines().map(str::to_owned).collect())
}

/// The files `base..head` touches.
pub fn files_between(directory: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let range = format!("{base}..{head}");
    let list = run(directory, &["diff", "--name-only", &range])?;
    Ok(list.lines().map(str::to_owned).collect())
}

/// The one-line subjects of `commits`.
pub fn subjects(directory: &Path, commits: &[String]) -> Result<Vec<String>> {
    commits
        .iter()
        .map(|commit| run(directory, &["log", "-1", "--format=%h %s", commit]))
        .collect()
}
