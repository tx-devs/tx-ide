//! The item the list pane has selected, shared with detail panes: `<data>/plugins/inbox/focus.json`
//! (`{item_id, updated_at}`; `item_id` is null when the list shows nothing). `tx inbox ui --pane
//! list` writes it on startup and on every selection change; `tx inbox ui --pane detail` polls it,
//! so the two panes stay in step while the operator sizes each one freely. Written to a temporary file and renamed over, so a reader
//! never sees half a write.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const FOCUS_FILE: &str = "focus.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Focus {
    pub item_id: Option<String>,
    pub updated_at: f64,
}

pub fn path(directory: &Path) -> PathBuf {
    directory.join(FOCUS_FILE)
}

pub fn write(directory: &Path, focus: &Focus) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let text = serde_json::to_vec(focus).map_err(io::Error::other)?;
    // One temporary per writer: two list panes never rename each other's half-written file.
    let temporary = directory.join(format!("{FOCUS_FILE}.{}.tmp", std::process::id()));
    fs::write(&temporary, text)?;
    fs::rename(&temporary, path(directory))
}

/// The focus last written; none before the first write.
pub fn read(directory: &Path) -> io::Result<Option<Focus>> {
    match fs::read(path(directory)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::other(format!("{}: {error}", path(directory).display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read_round_trips_and_leaves_no_temporary() {
        let directory = std::env::temp_dir().join(format!("tx-inbox-focus-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        assert_eq!(read(&directory).unwrap(), None);
        let first = Focus {
            item_id: Some("abc".to_owned()),
            updated_at: 1.0,
        };
        write(&directory, &first).unwrap();
        assert_eq!(read(&directory).unwrap(), Some(first));
        let second = Focus {
            item_id: None,
            updated_at: 2.0,
        };
        write(&directory, &second).unwrap();
        assert_eq!(read(&directory).unwrap(), Some(second));
        let names: Vec<String> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![FOCUS_FILE.to_owned()]);
        fs::remove_dir_all(&directory).unwrap();
    }
}
