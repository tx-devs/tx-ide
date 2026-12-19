//! `tx neywa transcribe` and `tx neywa talk`: speech, turned into text by the model server.
//!
//! A Neywa server transcribes with a speech model of its own, beside the text model (`POST
//! /v1/audio/transcriptions`, the OpenAI shape). `transcribe` sends it a file and prints the
//! text. `talk` is push to talk, for a key: the first call starts recording the microphone of
//! the machine tx runs on, the next one stops, has the recording transcribed, and gives the
//! text to what the key was pressed for.
//!
//! - To a pane, the text is typed and not sent: it stands at the prompt to be read, mended and
//!   sent by hand. That is every engine's prompt, not only this one's.
//! - To the tx-assistant (`--assistant`), it is asked (`tx assistant ask`): how tx itself is
//!   steered by voice.
//!
//! The recorder is `ffmpeg`, left running between the two calls; what it writes stays in the
//! run directory until it has been transcribed, and is deleted then. Nothing listens until the
//! key is pressed, and an agent only ever gets text.

use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tx_core::{Tmux, TxCore, events};

use crate::{NeywaAdapter, ServerHealth, Settings, curl, server_health};

/// The program that records.
pub const RECORDER_BIN: &str = "ffmpeg";
/// Seconds the server has to transcribe one recording.
const TRANSCRIBE_TIMEOUT_SECONDS: &str = "120";
/// In the run directory: the recording under way, what it writes, and what the recorder said.
const STATE_FILE: &str = "neywa-talk.json";
const AUDIO_FILE: &str = "neywa-talk.wav";
const LOG_FILE: &str = "neywa-talk.log";
/// How long a recorder that cannot record takes to say so.
const RECORDER_SETTLE: Duration = Duration::from_millis(400);
/// How long a recorder gets to finish its file once told to stop.
const RECORDER_STOP_POLLS: u32 = 100;
const RECORDER_STOP_POLL: Duration = Duration::from_millis(50);
/// A message on tmux's message line stays this long, in milliseconds.
const MESSAGE_MILLISECONDS: &str = "4000";
/// How much of what was heard a message repeats.
const HEARD_CHARACTERS: usize = 80;

/// The speech model to ask: the one the settings name, else the one the server holds.
pub fn speech_model<'a>(settings: &'a Settings, health: &'a ServerHealth) -> Option<&'a str> {
    settings.speech_model.as_deref().or_else(|| {
        health
            .loaded_models
            .iter()
            .find(|(slot, entry)| {
                let kind = entry.model_kind.as_deref().unwrap_or(slot);
                kind == "stt" || kind.ends_with("_stt")
            })
            .map(|(_, entry)| entry.model.as_str())
    })
}

/// The text the server at `base_url` hears in the audio `file` (`POST
/// /v1/audio/transcriptions`), with the speech `model`.
pub fn transcribe(
    base_url: &str,
    api_key: &str,
    model: &str,
    language: Option<&str>,
    file: &Path,
) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Heard {
        text: String,
    }

    let url = format!("{}/v1/audio/transcriptions", base_url.trim_end_matches('/'));
    // curl reads a quoted file name whole, with `\` before a quote or a backslash in it.
    let name = file
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let mut command = Command::new(crate::CURL_BIN);
    command
        .args(["--silent", "--show-error", "--fail-with-body", "--max-time"])
        .arg(TRANSCRIBE_TIMEOUT_SECONDS)
        .args(["--header", "@-", "--form"])
        .arg(format!("file=@\"{name}\""))
        .arg("--form-string")
        .arg(format!("model={model}"));
    if let Some(language) = language {
        command
            .arg("--form-string")
            .arg(format!("language={language}"));
    }
    command.arg(&url);
    let bytes = curl(command, api_key)?;
    let heard: Heard = serde_json::from_slice(&bytes).map_err(|error| format!("{url}: {error}"))?;
    Ok(heard.text.trim().to_owned())
}

impl NeywaAdapter {
    /// What the server at `base_url` hears in `file`, with the speech model of the settings or
    /// the one it holds.
    pub fn hear(&self, base_url: &str, file: &Path) -> Result<String, String> {
        let settings = &self.settings;
        let health = match &settings.speech_model {
            Some(_) => ServerHealth::default(),
            None => {
                server_health(base_url, &settings.api_key).map_err(|error| error.to_string())?
            }
        };
        let model = speech_model(settings, &health).ok_or_else(|| {
            format!(
                "neywa: {base_url} holds no speech model: name one in \
                 plugins.engine-neywa.settings.speech_model"
            )
        })?;
        transcribe(
            base_url,
            &settings.api_key,
            model,
            settings.speech_language.as_deref(),
            file,
        )
        .map_err(|detail| format!("neywa: transcription failed at {base_url}: {detail}"))
    }
}

/// A recording under way.
#[derive(Debug, Serialize, Deserialize)]
struct Recording {
    pid: u32,
    started_at: f64,
}

/// `kill -<signal> <pid>`: whether there was such a process to signal.
fn signal(signal: &str, pid: u32) -> bool {
    Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// What the recorder last said under `run`: why it could not record.
fn complaint(run: &Path) -> String {
    let said = std::fs::read_to_string(run.join(LOG_FILE)).unwrap_or_default();
    let reason = said.lines().rfind(|line| !line.trim().is_empty());
    format!(
        "neywa: {RECORDER_BIN} could not record: {}",
        reason.unwrap_or("it ended without a word")
    )
}

/// Starts the recorder on the audio input `microphone`, writing under `run`. It is left
/// running, in a process group of its own, so that it outlives this call.
fn start(run: &Path, microphone: &str) -> Result<(), String> {
    std::fs::create_dir_all(run).map_err(|error| error.to_string())?;
    let log = File::create(run.join(LOG_FILE)).map_err(|error| error.to_string())?;
    let mut recorder = Command::new(RECORDER_BIN)
        .args(["-nostdin", "-loglevel", "error", "-f", "avfoundation", "-i"])
        .arg(microphone)
        .args(["-ac", "1", "-ar", "16000", "-y"])
        .arg(run.join(AUDIO_FILE))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|error| format!("neywa: {RECORDER_BIN}: {error}"))?;
    // One that cannot open the microphone mostly says so and ends at once; one that takes
    // longer to give up is found gone by the press that would end it.
    thread::sleep(RECORDER_SETTLE);
    if recorder
        .try_wait()
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Err(complaint(run));
    }
    let recording = Recording {
        pid: recorder.id(),
        started_at: events::now(),
    };
    std::fs::write(
        run.join(STATE_FILE),
        serde_json::to_vec(&recording).expect("a recording is JSON"),
    )
    .map_err(|error| error.to_string())
}

/// What ending the recording under `run` found.
#[derive(Debug, PartialEq, Eq)]
enum Stopped {
    /// None was under way.
    Nothing,
    /// The recorder had ended by itself.
    Gone,
    /// The file it wrote.
    Recorded(PathBuf),
}

/// Ends the recording under `run`.
fn stop(run: &Path) -> Stopped {
    let state = run.join(STATE_FILE);
    let Some(recording) = std::fs::read(&state)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Recording>(&bytes).ok())
    else {
        return Stopped::Nothing;
    };
    let _ = std::fs::remove_file(&state);
    // An interrupt is how the recorder is told to finish its file.
    if !signal("INT", recording.pid) {
        return Stopped::Gone;
    }
    for _ in 0..RECORDER_STOP_POLLS {
        if !signal("0", recording.pid) {
            break;
        }
        thread::sleep(RECORDER_STOP_POLL);
    }
    signal("KILL", recording.pid);
    Stopped::Recorded(run.join(AUDIO_FILE))
}

/// Where what was heard goes.
pub enum Listener<'a> {
    /// Typed into this tmux pane, and not sent.
    Pane(&'a str),
    /// Asked of the tx-assistant.
    Assistant,
}

/// One press of a talk key: starts a recording, or ends the one under way and gives what was
/// heard to `listener`. What to tell the one who pressed.
pub fn talk(
    adapter: &NeywaAdapter,
    core: &TxCore,
    listener: &Listener<'_>,
) -> Result<String, String> {
    let run = &core.config().directories.run;
    let audio = match stop(run) {
        Stopped::Nothing => {
            start(run, &adapter.settings.microphone)?;
            return Ok(format!(
                "● recording: the key again sends it, {} drops it",
                tx_core::keys::label(core, crate::PLUGIN_ID, "talk_cancel")
            ));
        }
        Stopped::Gone => {
            let _ = std::fs::remove_file(run.join(AUDIO_FILE));
            return Err(complaint(run));
        }
        Stopped::Recorded(audio) => audio,
    };
    let heard = adapter.hear(adapter.settings.base_url.trim_end_matches('/'), &audio);
    let _ = std::fs::remove_file(&audio);
    let heard = heard?;
    if heard.is_empty() {
        return Ok("heard nothing".to_owned());
    }
    match listener {
        Listener::Pane(pane) => tmux(core)
            .send_keys_literal(pane, &heard)
            .map_err(|error| error.to_string())?,
        Listener::Assistant => {
            let asked = Command::new(tx_core::sdk::tx_bin())
                .args(core.config().cli_arguments())
                .args(["assistant", "ask"])
                .arg(&heard)
                .output()
                .map_err(|error| error.to_string())?;
            if !asked.status.success() {
                return Err(String::from_utf8_lossy(&asked.stderr).trim().to_owned());
            }
        }
    }
    let mut repeated: String = heard.chars().take(HEARD_CHARACTERS).collect();
    if heard.chars().count() > HEARD_CHARACTERS {
        repeated.push('…');
    }
    Ok(format!("heard: {repeated}"))
}

/// Ends the recording under way and throws it away. What to tell the one who pressed.
pub fn cancel(core: &TxCore) -> String {
    let run = &core.config().directories.run;
    match stop(run) {
        Stopped::Nothing => "nothing was being recorded".to_owned(),
        Stopped::Gone | Stopped::Recorded(_) => {
            let _ = std::fs::remove_file(run.join(AUDIO_FILE));
            "recording dropped".to_owned()
        }
    }
}

fn tmux(core: &TxCore) -> Tmux {
    Tmux::new("tmux", core.socket_path(), core.config().tmux_conf_path())
}

/// `text` on the message line of the tmux client `client`.
pub fn tell(core: &TxCore, client: &str, text: &str) {
    let tmux = tmux(core);
    let arguments = [
        "display-message",
        "-c",
        client,
        "-d",
        MESSAGE_MILLISECONDS,
        text,
    ]
    .map(std::ffi::OsString::from);
    let _ = Command::new(tmux.binary())
        .args(tmux.argv(&arguments))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speech_model_is_the_one_named_else_the_one_in_memory() {
        let health: ServerHealth = serde_json::from_str(
            r#"{"loaded_model":"org/qwen4",
                "loaded_models":{"stt":{"model":"org/granite","model_kind":"audio_stt"},
                                 "text_generation":{"model":"org/qwen4","model_kind":"text_generation"}}}"#,
        )
        .unwrap();
        let mut settings = Settings::default();
        assert_eq!(speech_model(&settings, &health), Some("org/granite"));
        settings.speech_model = Some("org/whisper".to_owned());
        assert_eq!(speech_model(&settings, &health), Some("org/whisper"));

        let text_only: ServerHealth =
            serde_json::from_str(r#"{"loaded_model":"org/qwen4"}"#).unwrap();
        assert_eq!(speech_model(&Settings::default(), &text_only), None);
    }

    #[test]
    fn stopping_with_nothing_under_way_or_a_recorder_that_is_gone_gives_no_file() {
        let run = tempfile::tempdir().unwrap();
        assert_eq!(stop(run.path()), Stopped::Nothing);
        // A recorder that died: its state is cleared, and there is nothing to transcribe.
        let gone = Command::new("true").spawn().unwrap();
        let pid = gone.id();
        gone.wait_with_output().unwrap();
        std::fs::write(
            run.path().join(STATE_FILE),
            serde_json::to_vec(&Recording {
                pid,
                started_at: 1.0,
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(stop(run.path()), Stopped::Gone);
        assert!(!run.path().join(STATE_FILE).exists());
        assert_eq!(stop(run.path()), Stopped::Nothing);
    }
}
