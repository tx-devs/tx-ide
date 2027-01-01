//! The `remote` plugin's part of `tx update` (#463). A watcher (`tx _remote-artifact-watch`) runs
//! the binary it was started from, so an upgrade stops every watcher, and the next refresh starts
//! the new build. A retired plugin stops them, and nothing starts them again: the watch verb has
//! gone with the plugin. Open proxies keep running their binary and reconnect on their own.

use std::io;

use tx_client::remote::cache_directory;
use tx_core::updates::Outcome;
use tx_core::{TxCore, Updater, VerbError, VerbIo};

use crate::mirror::{is_artifact_watcher_running, stop_artifact_watcher};

pub struct RemoteUpdater;

impl Updater for RemoteUpdater {
    fn update(&self, core: &TxCore, io: &mut VerbIo<'_>) -> Result<Outcome, VerbError> {
        stop_watchers(core, io, "the next refresh starts the new one")
    }

    fn retire(&self, core: &TxCore, io: &mut VerbIo<'_>) -> Result<Outcome, VerbError> {
        stop_watchers(core, io, "for good")
    }
}

/// Stops each running watcher and says so, one line per host with `then` after it (`tx update`
/// puts the plugin's name in front). A host is found
/// by its cache directory, not by `config.yaml`, so that a host removed from it loses its watcher
/// too.
fn stop_watchers(core: &TxCore, io: &mut VerbIo<'_>, then: &str) -> Result<Outcome, VerbError> {
    let directory = cache_directory(core);
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::default()),
        Err(error) => return Err(failed(&directory.display().to_string(), error)),
    };
    let mut hosts: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|host| is_artifact_watcher_running(core, host))
        .collect();
    hosts.sort();
    for host in hosts {
        stop_artifact_watcher(core, &host);
        writeln!(io.stdout, "{host}: watcher stopped, {then}")
            .map_err(|error| failed("stdout", error))?;
    }
    Ok(Outcome::default())
}

fn failed(what: &str, error: io::Error) -> VerbError {
    VerbError::Failed(format!("{what}: {error}"))
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::ExitStatusExt;

    use tx_client::remote::host_directory;

    use crate::mirror::{watch_lock_path, watch_pid_path};

    use super::*;

    /// A watcher of `host` as the updater sees one: a process whose pid is in `.watch.pid` while
    /// `.watch.lock` is held. The lock is held by the returned file, the process is a `sleep`.
    fn watcher(core: &TxCore, host: &str) -> (std::fs::File, std::process::Child) {
        std::fs::create_dir_all(host_directory(core, host)).unwrap();
        let lock = std::fs::File::create(watch_lock_path(core, host)).unwrap();
        // SAFETY: `flock` on a file this test owns.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        let process = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        std::fs::write(watch_pid_path(core, host), process.id().to_string()).unwrap();
        (lock, process)
    }

    fn run(core: &TxCore, retire: bool) -> String {
        let (mut stdin, mut stdout, mut stderr) = (io::empty(), Vec::new(), Vec::new());
        let mut io = VerbIo {
            stdin: &mut stdin,
            stdout: &mut stdout,
            stderr: &mut stderr,
        };
        let outcome = if retire {
            RemoteUpdater.retire(core, &mut io)
        } else {
            RemoteUpdater.update(core, &mut io)
        };
        assert_eq!(outcome.unwrap(), Outcome::default());
        String::from_utf8(stdout).unwrap()
    }

    #[test]
    fn update_and_retire_stop_every_running_watcher_and_no_other_process() {
        let temporary = tempfile::tempdir().unwrap();
        let core = TxCore::open(tx_core::CoreConfig::new(tx_core::Directories::under(
            temporary.path(),
        )))
        .unwrap();
        assert_eq!(run(&core, false), "");

        // `gone` is no longer in config.yaml; `idle` has a cache but no watcher, and a pid file
        // left behind that names a process the updater must not touch.
        let (studio_lock, mut studio) = watcher(&core, "studio");
        let (gone_lock, mut gone) = watcher(&core, "gone");
        std::fs::create_dir_all(host_directory(&core, "idle")).unwrap();
        let mut bystander = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        std::fs::write(watch_pid_path(&core, "idle"), bystander.id().to_string()).unwrap();

        assert_eq!(
            run(&core, false),
            "gone: watcher stopped, the next refresh starts the new one\n\
             studio: watcher stopped, the next refresh starts the new one\n"
        );
        for process in [&mut studio, &mut gone] {
            assert_eq!(process.wait().unwrap().signal(), Some(libc::SIGTERM));
        }
        assert!(bystander.try_wait().unwrap().is_none());
        bystander.kill().unwrap();
        bystander.wait().unwrap();
        // A watcher's lock goes with its process.
        drop((studio_lock, gone_lock));

        let (_studio_lock, mut studio) = watcher(&core, "studio");
        assert_eq!(run(&core, true), "studio: watcher stopped, for good\n");
        assert_eq!(studio.wait().unwrap().signal(), Some(libc::SIGTERM));
    }
}
