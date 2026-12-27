//! Claude Code's messaging socket: how a message from another agent reaches a session without
//! touching its input line. A busy session reads it at its next step, an idle one wakes up, and
//! a draft, a question or a prompt stays as it is.
//!
//! Claude documents the socket (Claude Code 2.1.224 and later) but not its format, which is as
//! 2.1.358 takes it. It answers nothing, and drops messages that come too fast, so the session's
//! transcript is read for the message's id: Claude writes a message there once it is queued.
//!
//! Only a session launched with [`INBOUND_SETTING`] set to `accept` takes messages without
//! asking the operator. The launch says so in [`ACCEPTS_VARIABLE`], and the `SessionStart` hook
//! then records the socket under [`SOCKET_KEY`].

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use tx_core::Delivery;

/// The Claude Code setting that decides what happens to another session's message.
pub const INBOUND_SETTING: &str = "crossSessionInbound";
pub const INBOUND_ACCEPT: &str = "accept";
/// Whether the session was launched to accept messages: `1` or `0`.
pub const ACCEPTS_VARIABLE: &str = "TX_CLAUDE_ACCEPTS_MESSAGES";
/// Claude names its session's socket here, for its hooks and tools.
const SOCKET_VARIABLE: &str = "CLAUDE_CODE_MESSAGING_SOCKET";
/// The engine data key of the running session's socket.
pub const SOCKET_KEY: &str = "messaging_socket";

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// A message shows up in the transcript after about 0.1 s.
const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(5);
const ARRIVAL_POLL: Duration = Duration::from_millis(20);

/// The socket of the session this process is a hook of, when it accepts messages.
pub fn socket_from_env() -> Option<PathBuf> {
    let accepts = std::env::var_os(ACCEPTS_VARIABLE).is_some_and(|value| value == "1");
    accepts
        .then(|| std::env::var_os(SOCKET_VARIABLE).map(PathBuf::from))
        .flatten()
}

/// Sends `text` from the agent `sender` to the session behind `socket`, and waits until
/// `transcript` shows it. `None` when nothing listens there: nothing was sent.
pub fn deliver(
    socket: &Path,
    transcript: &Path,
    id: &str,
    sender: &str,
    text: &str,
) -> Option<Delivery> {
    let mut stream = UnixStream::connect(socket).ok()?;
    let already_written = std::fs::metadata(transcript).map_or(0, |file| file.len());
    let sent = stream
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .and_then(|()| stream.write_all(frame(id, sender, text).as_bytes()));
    if let Err(error) = sent {
        return Some(Delivery::unknown(format!(
            "Claude's messaging socket: {error}"
        )));
    }
    // The connection stays open meanwhile: Claude looks up who is at its other end.
    let deadline = Instant::now() + ARRIVAL_TIMEOUT;
    while Instant::now() < deadline {
        match read_from(transcript, already_written) {
            Ok(written) if written.contains(id) => return Some(Delivery::Delivered),
            Ok(_) => {}
            Err(error) => {
                return Some(Delivery::unknown(format!(
                    "{}: {error}",
                    transcript.display()
                )));
            }
        }
        std::thread::sleep(ARRIVAL_POLL);
    }
    Some(Delivery::unknown(
        "Claude took it, but its transcript does not show it",
    ))
}

/// One line for the socket. The wrapper is what Claude's own sessions send: with it the message
/// is one dim line on the screen.
fn frame(id: &str, sender: &str, text: &str) -> String {
    let from = format!("tx:{sender}");
    let content = format!(
        "<cross-session-message from=\"{from}\" from-name=\"{sender}\" message-id=\"{id}\">\n\
         {text}\n</cross-session-message>"
    );
    let mut line = json!({
        "msgV": 1,
        "msg_id": id,
        "type": "user",
        "priority": "next",
        "from": from,
        "message": {"role": "user", "content": content},
    })
    .to_string();
    line.push('\n');
    line
}

/// What was written to `transcript` after its first `offset` bytes; nothing while Claude has
/// not made the file.
fn read_from(transcript: &Path, offset: u64) -> std::io::Result<String> {
    let mut file = match File::open(transcript) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error),
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut written = Vec::new();
    file.read_to_end(&mut written)?;
    Ok(String::from_utf8_lossy(&written).into_owned())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    use serde_json::Value;

    use super::*;

    /// A session that passes the first line it is sent to `take`, with its transcript.
    fn session(
        directory: &Path,
        take: impl FnOnce(&str, &Path) + Send + 'static,
    ) -> (PathBuf, PathBuf) {
        let (socket, transcript) = (directory.join("c.sock"), directory.join("c.jsonl"));
        std::fs::write(&transcript, "{\"earlier\":\"m1\"}\n").unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let file = transcript.clone();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
            take(&line, &file);
        });
        (socket, transcript)
    }

    #[test]
    fn a_message_is_delivered_once_the_transcript_shows_it() {
        let directory = tempfile::tempdir().unwrap();
        let (socket, transcript) = session(directory.path(), |line, transcript| {
            let frame: Value = serde_json::from_str(line).unwrap();
            assert_eq!(frame["msg_id"], "m1");
            assert_eq!(frame["from"], "tx:worker-1");
            let queued = json!({"operation": "enqueue", "content": frame["message"]["content"]});
            let mut file = File::options().append(true).open(transcript).unwrap();
            writeln!(file, "{queued}").unwrap();
        });
        assert_eq!(
            deliver(&socket, &transcript, "m1", "worker-1", "two\nlines"),
            Some(Delivery::Delivered)
        );
        assert!(
            std::fs::read_to_string(&transcript)
                .unwrap()
                .contains(r"\ntwo\nlines\n</cross-session-message>")
        );
    }

    #[test]
    fn a_message_the_transcript_never_shows_is_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let (socket, transcript) = session(directory.path(), |_, _| {});
        assert!(matches!(
            deliver(&socket, &transcript, "m1", "worker-1", "hi"),
            Some(Delivery::Unknown { .. })
        ));
    }

    #[test]
    fn nothing_is_sent_where_nothing_listens() {
        let directory = tempfile::tempdir().unwrap();
        let (socket, transcript) = (
            directory.path().join("none.sock"),
            directory.path().join("c.jsonl"),
        );
        assert_eq!(deliver(&socket, &transcript, "m1", "worker-1", "hi"), None);
    }
}
