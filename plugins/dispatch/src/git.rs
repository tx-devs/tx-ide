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

/// Removes `directory` if and only if it is an existing linked git worktree (never a main
/// checkout or a non-git directory). Best effort: returns `false` on any failure or when already
/// gone.
pub fn remove_linked_worktree(directory: &Path) -> bool {
    if !directory.exists() {
        return false;
    }
    let Ok(git_directory) = run(
        directory,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    ) else {
        return false;
    };
    let Ok(common_directory) = run(
        directory,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) else {
        return false;
    };
    if Path::new(&git_directory) == Path::new(&common_directory) {
        return false;
    }
    let Some(parent_repo) = checkout_of(directory) else {
        return false;
    };
    if let (Ok(canonical_worktree), Ok(canonical_parent)) = (
        std::fs::canonicalize(directory),
        std::fs::canonicalize(&parent_repo),
    ) && canonical_worktree == canonical_parent
    {
        return false;
    }
    let Some(worktree_argument) = directory.to_str() else {
        return false;
    };
    run(
        &parent_repo,
        &["worktree", "remove", "--force", worktree_argument],
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(directory: &Path, args: &[&str]) {
        run(directory, args).unwrap();
    }

    #[test]
    fn remove_linked_worktree_removes_only_linked_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let main_repo = root.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        git(&main_repo, &["init", "-q"]);
        git(&main_repo, &["config", "user.email", "test@example.com"]);
        git(&main_repo, &["config", "user.name", "Test"]);
        std::fs::write(main_repo.join("README.md"), "hello\n").unwrap();
        git(&main_repo, &["add", "README.md"]);
        git(&main_repo, &["commit", "-q", "-m", "init"]);

        // Non-git directory is left untouched.
        let plain_directory = root.path().join("plain");
        std::fs::create_dir_all(&plain_directory).unwrap();
        assert!(!remove_linked_worktree(&plain_directory));
        assert!(plain_directory.exists());

        // Main checkout is NEVER removed.
        assert!(!remove_linked_worktree(&main_repo));
        assert!(main_repo.exists());

        // Linked worktree (even with untracked files like .claude/) IS removed.
        let linked = root.path().join("wt-helper");
        git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::create_dir_all(linked.join(".claude")).unwrap();
        std::fs::write(linked.join(".claude/marker"), "tmp").unwrap();
        assert!(linked.exists());

        assert!(remove_linked_worktree(&linked));
        assert!(!linked.exists());
        assert!(main_repo.exists());

        // Calling again on the already-removed path is a safe no-op returning false.
        assert!(!remove_linked_worktree(&linked));
    }
}
