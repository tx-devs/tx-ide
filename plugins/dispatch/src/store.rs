//! The dispatcher's files under `<data>/plugins/dispatch/` (shapes in [`crate::types`]). Every
//! read-modify-write holds `store.lock`, briefly: the CLI verbs and the worker share the files.
//! JSON files are replaced atomically (written aside, then renamed); JSONL files are appended.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::types::{Cursor, DispatchId, LedgerEntry, QueueItem, Sticky, Thread, Threads};
use crate::{Error, Result};

pub const QUEUE_FILE: &str = "queue.jsonl";
pub const CURSOR_FILE: &str = "cursor.json";
pub const THREADS_FILE: &str = "threads.json";
pub const LEDGER_FILE: &str = "decisions.jsonl";
pub const STICKY_FILE: &str = "sticky.json";
pub const STORE_LOCK: &str = "store.lock";
/// Held by the running worker for its whole life.
pub const WORKER_LOCK: &str = "worker.lock";
pub const WORKER_LOG: &str = "worker.log";
pub const CONFLICTS_DIR: &str = "conflicts";
/// Where a global question's context file goes (`ask-<id>.md`).
pub const ASKS_DIR: &str = "asks";

#[derive(Clone, Debug)]
pub struct Store {
    directory: PathBuf,
}

/// The store lock, released on drop.
pub struct Locked(#[allow(dead_code)] File);

impl Store {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }

    /// Writes a global question's context to `asks/ask-<id>.md`; its path.
    pub fn write_ask_context(&self, id: DispatchId, context: &str) -> Result<PathBuf> {
        let directory = self.path(ASKS_DIR);
        std::fs::create_dir_all(&directory).map_err(|error| Error::io(&directory, error))?;
        let path = directory.join(format!("ask-{id}.md"));
        std::fs::write(&path, context).map_err(|error| Error::io(&path, error))?;
        Ok(path)
    }

    fn ensure_directory(&self) -> Result<()> {
        std::fs::create_dir_all(&self.directory).map_err(|error| Error::io(&self.directory, error))
    }

    /// Takes `store.lock`, waiting for whoever holds it.
    pub fn lock(&self) -> Result<Locked> {
        self.ensure_directory()?;
        let path = self.path(STORE_LOCK);
        let file = open_lock_file(&path)?;
        file.lock().map_err(|error| Error::io(&path, error))?;
        Ok(Locked(file))
    }

    /// `worker.lock` when no worker holds it; `None` while one runs.
    pub fn try_worker_lock(&self) -> Result<Option<File>> {
        self.ensure_directory()?;
        let path = self.path(WORKER_LOCK);
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(Error::io(&path, error)),
        }
    }

    /// Appends a line as `#<next id>` and creates its thread, `queued`. The id is one past the
    /// highest thread id, so ids never repeat.
    pub fn enqueue(&self, mut item: QueueItem) -> Result<QueueItem> {
        let _lock = self.lock()?;
        let mut threads = self.threads()?;
        item.id = threads.keys().next_back().copied().unwrap_or(0) + 1;
        append_line(&self.path(QUEUE_FILE), &item)?;
        threads.insert(item.id, Thread::queued(&item));
        self.write_threads(&threads)?;
        Ok(item)
    }

    /// Queue items with an id above `after`, in order.
    pub fn queue_after(&self, after: DispatchId) -> Result<Vec<QueueItem>> {
        let items: Vec<QueueItem> = read_lines(&self.path(QUEUE_FILE))?;
        Ok(items.into_iter().filter(|item| item.id > after).collect())
    }

    pub fn cursor(&self) -> Result<Cursor> {
        Ok(read_json(&self.path(CURSOR_FILE))?.unwrap_or_default())
    }

    /// Callers hold the lock.
    pub fn set_cursor(&self, cursor: Cursor) -> Result<()> {
        write_json(&self.path(CURSOR_FILE), &cursor)
    }

    pub fn threads(&self) -> Result<Threads> {
        Ok(read_json(&self.path(THREADS_FILE))?.unwrap_or_default())
    }

    pub fn thread(&self, id: DispatchId) -> Result<Thread> {
        self.threads()?
            .remove(&id)
            .ok_or_else(|| Error::failed(format!("no dispatch #{id}")))
    }

    /// Callers hold the lock.
    pub fn write_threads(&self, threads: &Threads) -> Result<()> {
        write_json(&self.path(THREADS_FILE), threads)
    }

    /// Runs `change` on thread `id` under the lock, stamps `updated_at`, and returns the result.
    pub fn update_thread(
        &self,
        id: DispatchId,
        now: f64,
        change: impl FnOnce(&mut Thread),
    ) -> Result<Thread> {
        let _lock = self.lock()?;
        let mut threads = self.threads()?;
        let thread = threads
            .get_mut(&id)
            .ok_or_else(|| Error::failed(format!("no dispatch #{id}")))?;
        change(thread);
        thread.updated_at = now;
        let thread = thread.clone();
        self.write_threads(&threads)?;
        Ok(thread)
    }

    pub fn append_ledger(&self, entry: &LedgerEntry) -> Result<()> {
        self.ensure_directory()?;
        append_line(&self.path(LEDGER_FILE), entry)
    }

    pub fn ledger(&self) -> Result<Vec<LedgerEntry>> {
        read_lines(&self.path(LEDGER_FILE))
    }

    pub fn sticky(&self) -> Result<Option<Sticky>> {
        read_json(&self.path(STICKY_FILE))
    }

    pub fn set_sticky(&self, sticky: &Sticky) -> Result<()> {
        self.ensure_directory()?;
        write_json(&self.path(STICKY_FILE), sticky)
    }
}

fn open_lock_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|error| Error::io(path, error))
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| Error::json(path, error)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io(path, error)),
    }
}

/// Written beside, then renamed over: a reader sees the old file or the new one.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let aside = path.with_extension("json.new");
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| Error::json(path, error))?;
    bytes.push(b'\n');
    std::fs::write(&aside, bytes).map_err(|error| Error::io(&aside, error))?;
    std::fs::rename(&aside, path).map_err(|error| Error::io(path, error))
}

pub fn append_line<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut line = serde_json::to_vec(value).map_err(|error| Error::json(path, error))?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| Error::io(path, error))?;
    file.write_all(&line)
        .map_err(|error| Error::io(path, error))
}

/// Every line of a JSONL file; none when it does not exist.
pub fn read_lines<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(path, error)),
    };
    let mut values = Vec::new();
    for (number, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|error| Error::io(path, error))?;
        if line.trim().is_empty() {
            continue;
        }
        let value = serde_json::from_str(&line).map_err(|error| {
            Error::failed(format!("{}:{}: {error}", path.display(), number + 1))
        })?;
        values.push(value);
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ThreadStatus;

    fn item(text: &str) -> QueueItem {
        QueueItem {
            id: 0,
            text: text.to_owned(),
            inbox_item: None,
            pane: None,
            focus_envelope: None,
            cwd: None,
            mock: false,
            created_at: 1.0,
        }
    }

    #[test]
    fn enqueue_numbers_from_one_and_creates_a_queued_thread() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join("dispatch"));
        assert_eq!(store.enqueue(item("a")).unwrap().id, 1);
        assert_eq!(store.enqueue(item("b")).unwrap().id, 2);
        let threads = store.threads().unwrap();
        assert_eq!(threads[&2].text, "b");
        assert_eq!(threads[&2].status, ThreadStatus::Queued);
        assert_eq!(store.queue_after(1).unwrap().len(), 1);
        assert_eq!(store.cursor().unwrap().decided, 0);
    }

    #[test]
    fn the_worker_lock_is_exclusive() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path());
        let held = store.try_worker_lock().unwrap();
        assert!(held.is_some());
        assert!(store.try_worker_lock().unwrap().is_none());
        drop(held);
        assert!(store.try_worker_lock().unwrap().is_some());
    }
}
