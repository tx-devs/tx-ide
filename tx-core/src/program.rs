//! Whether a program would start: found the way `execvp` finds it, against this process's
//! `PATH`. That is the `PATH` a session gets too: tmux gives a new pane its client's `PATH`
//! (over the server's and over a `new-session -e PATH=…`), and the client is this process.

use std::path::Path;

/// Whether `program` names an executable file: one with a `/` is that path (relative to
/// `directory`); a bare name is looked up in each directory of `PATH`.
pub fn resolves(program: &str, directory: &Path) -> bool {
    if program.contains('/') {
        return is_executable(&directory.join(program));
    }
    on_path(program)
}

/// Whether `program` is an executable file in a directory of `PATH`.
pub fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| is_executable(&directory.join(program)))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_on_the_path_when_an_executable_file_of_that_name_is() {
        assert!(on_path("sh"));
        assert!(!on_path("no-such-program-anywhere"));
    }

    #[test]
    fn a_program_with_a_slash_is_that_file() {
        assert!(resolves("/bin/sh", Path::new("/")));
        assert!(resolves("bin/sh", Path::new("/")));
        assert!(!resolves("bin/sh", Path::new("/nowhere")));
        assert!(!resolves("/no/such/program", Path::new("/")));
    }
}
