//! Records the git commit this tx is built from as `BUILT_FROM_COMMIT`, for `tx --version`. Outside
//! a git checkout (a source tarball) it is `unknown`. The build reruns when HEAD moves: on a
//! checkout, a commit on the checked-out branch, or a ref repacked.

use std::path::PathBuf;
use std::process::Command;

fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git").args(arguments).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

fn main() {
    let commit = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=BUILT_FROM_COMMIT={commit}");
    let mut watched: Vec<PathBuf> = [
        git(&["rev-parse", "--git-path", "HEAD"]),
        git(&["rev-parse", "--git-path", "packed-refs"]),
    ]
    .into_iter()
    .flatten()
    .map(PathBuf::from)
    .collect();
    // The checked-out branch's ref. A packed one has no file until the next commit writes it, so
    // its directory is watched instead.
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"])
        .and_then(|reference| git(&["rev-parse", "--git-path", &reference]))
        .map(PathBuf::from)
    {
        match reference.parent() {
            Some(directory) if !reference.exists() => watched.push(directory.to_owned()),
            _ => watched.push(reference),
        }
    }
    // A path that is not there would make cargo run this script on every build.
    for path in watched.iter().filter(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
