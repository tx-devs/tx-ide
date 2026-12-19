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
//!
//! With a live speech model in the settings (`live_speech_model`, one that transcribes while
//! it is fed: [`crate::live`]) the text is typed while it is said instead. The call that
//! starts then stays, between the recorder and the server, until a later call asks it to end
//! through a file in the run directory; nothing is recorded to disk.

use std::fs::File;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tx_core::{Tmux, TxCore, events};

use crate::live::{self, Said};
use crate::{NeywaAdapter, ServerHealth, Settings, curl, server_health};

/// The program that records.
pub const RECORDER_BIN: &str = "ffmpeg";
/// Seconds the server has to transcribe one recording.
const TRANSCRIBE_TIMEOUT_SECONDS: &str = "120";
/// In the run directory: the recording under way, what it writes, and what the recorder said.
const STATE_FILE: &str = "neywa-talk.json";
const AUDIO_FILE: &str = "neywa-talk.wav";
const LOG_FILE: &str = "neywa-talk.log";
/// In the run directory: how the live recording under way is asked to end.
const STOP_FILE: &str = "neywa-talk.stop";
/// How often a live recording looks for that, and how long the one who asked waits for it:
/// the server may have a last piece to transcribe.
const STOP_POLL: Duration = Duration::from_millis(50);
const LIVE_STOP_POLLS: u32 = 600;
/// How a live recorder's pace is taken: its first bytes are let by, then those of one window
/// are counted; more than this many times what the sample rate makes is not what was said.
/// And how often it is opened again before `talk` gives up.
const PACE_SKIP: Duration = Duration::from_millis(250);
const PACE_WINDOW: Duration = Duration::from_millis(500);
const PACE_TOLERANCE: f64 = 1.6;
const RECORDER_TRIES: u32 = 4;
/// The sample rate of a recording that is transcribed whole.
const FILE_SAMPLE_RATE: u32 = 16_000;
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

/// Where what was heard goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Listener {
    /// Typed into this tmux pane, and not sent.
    Pane(String),
    /// Asked of the tx-assistant.
    Assistant,
}

/// A recording under way: the recorder's process, or with `live` the `talk` that listens.
#[derive(Debug, Serialize, Deserialize)]
struct Recording {
    pid: u32,
    started_at: f64,
    listener: Listener,
    live: bool,
}

fn under_way(run: &Path) -> Option<Recording> {
    let bytes = std::fs::read(run.join(STATE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn note(run: &Path, recording: &Recording) -> Result<(), String> {
    std::fs::write(
        run.join(STATE_FILE),
        serde_json::to_vec(recording).expect("a recording is JSON"),
    )
    .map_err(|error| error.to_string())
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

/// The recorder on the audio input `microphone`, one channel at `sample_rate`, saying what
/// goes wrong into the log under `run`; where it writes is the caller's to add.
fn recorder(run: &Path, microphone: &str, sample_rate: u32) -> Result<Command, String> {
    std::fs::create_dir_all(run).map_err(|error| error.to_string())?;
    let log = File::create(run.join(LOG_FILE)).map_err(|error| error.to_string())?;
    let mut command = Command::new(RECORDER_BIN);
    command
        .args(["-nostdin", "-loglevel", "error", "-f", "avfoundation", "-i"])
        .arg(microphone)
        .args(["-ac", "1", "-ar"])
        .arg(sample_rate.to_string())
        .stdin(Stdio::null())
        .stderr(log);
    Ok(command)
}

/// Starts the recorder on the audio input `microphone`, writing a file under `run`. It is
/// left running, in a process group of its own, so that it outlives this call.
fn start(run: &Path, microphone: &str, listener: Listener) -> Result<(), String> {
    let mut recorder = recorder(run, microphone, FILE_SAMPLE_RATE)?
        .arg("-y")
        .arg(run.join(AUDIO_FILE))
        .stdout(Stdio::null())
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
    note(
        run,
        &Recording {
            pid: recorder.id(),
            started_at: events::now(),
            listener,
            live: false,
        },
    )
}

/// How a recording is ended: its text is wanted, or it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Commit,
    Cancel,
}

impl Ending {
    const fn word(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Cancel => "cancel",
        }
    }
}

/// What ending the recording under `run` found.
#[derive(Debug, PartialEq, Eq)]
enum Stopped {
    /// None was under way.
    Nothing,
    /// The recorder had ended by itself.
    Gone,
    /// A file was recorded, for this listener.
    Recorded(Listener),
    /// It was live: the `talk` that listened has ended it as asked, and said so itself.
    Live,
}

/// Ends the recording under `run`. A live one is asked to end `ending`'s way, and waited for.
fn stop(run: &Path, ending: Ending) -> Stopped {
    let Some(recording) = under_way(run) else {
        return Stopped::Nothing;
    };
    let state = run.join(STATE_FILE);
    if recording.live {
        let request = run.join(STOP_FILE);
        let _ = std::fs::write(&request, ending.word());
        let mut polls = 0;
        // It removes its state when it is done.
        while state.exists() && signal("0", recording.pid) && polls < LIVE_STOP_POLLS {
            thread::sleep(STOP_POLL);
            polls += 1;
        }
        let _ = std::fs::remove_file(&request);
        if std::fs::remove_file(&state).is_ok() {
            return Stopped::Gone;
        }
        return Stopped::Live;
    }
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
    Stopped::Recorded(recording.listener)
}

/// `text` as it is typed: a line break in a prompt would send it.
fn unbroken(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

/// Asks `text` of the tx-assistant.
fn ask(core: &TxCore, text: &str) -> Result<(), String> {
    let asked = Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .args(["assistant", "ask"])
        .arg(text)
        .output()
        .map_err(|error| error.to_string())?;
    if !asked.status.success() {
        return Err(String::from_utf8_lossy(&asked.stderr).trim().to_owned());
    }
    Ok(())
}

/// What to tell the one who spoke, once `text` was heard.
fn heard(text: &str) -> String {
    if text.is_empty() {
        return "heard nothing".to_owned();
    }
    let mut repeated: String = text.chars().take(HEARD_CHARACTERS).collect();
    if text.chars().count() > HEARD_CHARACTERS {
        repeated.push('…');
    }
    format!("heard: {repeated}")
}

/// One press of a talk key by the tmux client `client`. With nothing under way it starts
/// listening for `listener`; else it ends what is under way, whose text goes to the listener
/// it was started for. What to tell the one who pressed, if this press has anything to say.
///
/// With a live speech model in the settings the press that starts stays for as long as it
/// listens ([`listen`]), and says how it ended; the press that ends it only asks it to.
pub fn talk(
    adapter: &NeywaAdapter,
    core: &TxCore,
    listener: Listener,
    client: &str,
) -> Result<Option<String>, String> {
    let run = &core.config().directories.run;
    let settings = &adapter.settings;
    let listener = match stop(run, Ending::Commit) {
        Stopped::Nothing => {
            let drops = tx_core::keys::label(core, crate::PLUGIN_ID, "talk_cancel");
            return match &settings.live_speech_model {
                Some(model) => {
                    let started = format!("● listening: the key again ends it, {drops} drops it");
                    let announce = || tell(core, client, &started);
                    listen(adapter, core, model, &listener, &announce).map(Some)
                }
                None => {
                    start(run, &settings.microphone, listener)?;
                    Ok(Some(format!(
                        "● recording: the key again sends it, {drops} drops it"
                    )))
                }
            };
        }
        Stopped::Gone => {
            let _ = std::fs::remove_file(run.join(AUDIO_FILE));
            return Err(complaint(run));
        }
        Stopped::Live => return Ok(None),
        Stopped::Recorded(listener) => listener,
    };
    let audio = run.join(AUDIO_FILE);
    let text = adapter.hear(settings.base_url.trim_end_matches('/'), &audio);
    let _ = std::fs::remove_file(&audio);
    let text = text?;
    if !text.is_empty() {
        match &listener {
            Listener::Pane(pane) => tmux(core)
                .send_keys_literal(pane, &unbroken(&text))
                .map_err(|error| error.to_string())?,
            Listener::Assistant => ask(core, &text)?,
        }
    }
    Ok(Some(heard(&text)))
}

/// What reaches the `talk` that listens.
enum Heard {
    /// The server said something.
    Said(Said),
    /// The recorder records at the pace of time: what it records goes to the server from here.
    Listening,
    /// The recorder does not: what it gives is not what was said.
    Garbled,
    /// The recorder's audio has ended.
    Silence,
}

/// Whether `bytes` of 16-bit samples in [`PACE_WINDOW`] are what a recorder at `sample_rate`
/// makes in that time. ffmpeg now and then takes a microphone's samples for another format
/// than they are in (seen with a USB headset, one opening in five): it then hands on twice
/// the bytes, of noise.
fn in_pace(bytes: usize, sample_rate: u32) -> bool {
    let expected = f64::from(sample_rate) * 2.0 * PACE_WINDOW.as_secs_f64();
    (bytes as f64) < expected * PACE_TOLERANCE
}

/// The pace of a recorder, taken once: after its first bytes, which come in a burst, the
/// bytes of one window are counted.
#[derive(Default)]
struct Pace {
    first: Option<Instant>,
    counted: usize,
}

impl Pace {
    /// `count` more bytes came at `now`. None while it is still counting; then whether the
    /// recorder keeps pace with a `sample_rate` of 16-bit samples.
    fn verdict(&mut self, count: usize, now: Instant, sample_rate: u32) -> Option<bool> {
        let since = now.duration_since(*self.first.get_or_insert(now));
        if since < PACE_SKIP {
            return None;
        }
        if since < PACE_SKIP + PACE_WINDOW {
            self.counted += count;
            return None;
        }
        Some(in_pace(self.counted, sample_rate))
    }
}

/// Starts the recorder of a live session, and the thread that sends what it records to the
/// server. What it records first is held back until it has shown its pace ([`Pace`]): then
/// it reports [`Heard::Listening`] and sends on, or [`Heard::Garbled`] and ends.
fn record_live(
    run: &Path,
    microphone: &str,
    sample_rate: u32,
    sender: &live::Sender,
    reports: &mpsc::Sender<Heard>,
) -> Result<Child, String> {
    // Raw samples on its output, each packet as it is recorded.
    let mut recorder = recorder(run, microphone, sample_rate)?
        .args(["-f", "s16le", "-flush_packets", "1", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("neywa: {RECORDER_BIN}: {error}"))?;
    let mut audio = recorder
        .stdout
        .take()
        .expect("the recorder's output is piped");
    let (sender, reports) = (sender.clone(), reports.clone());
    thread::spawn(move || {
        let mut pace = Some(Pace::default());
        // A message carries whole samples, of two bytes: an odd one waits for its other half.
        let mut pending = Vec::new();
        let mut buffer = [0u8; 4096];
        while let Ok(count @ 1..) = audio.read(&mut buffer) {
            pending.extend(&buffer[..count]);
            if let Some(taken) = &mut pace {
                match taken.verdict(count, Instant::now(), sample_rate) {
                    None => continue,
                    Some(true) => {
                        pace = None;
                        let _ = reports.send(Heard::Listening);
                    }
                    Some(false) => {
                        let _ = reports.send(Heard::Garbled);
                        return;
                    }
                }
            }
            let whole = pending.len() & !1;
            if whole == 0 {
                continue;
            }
            // A server that takes no more has said why, or is about to: that is its to tell.
            if sender.send(&live::append(&pending[..whole])).is_err() {
                return;
            }
            pending.drain(..whole);
        }
        let _ = reports.send(Heard::Silence);
    });
    Ok(recorder)
}

/// Listens live, until a later press ends it: the microphone goes to the speech `model` of the
/// server as it is recorded, and each piece of text that comes back is typed into the
/// listener's pane as it comes (for the tx-assistant it is asked whole, at the end).
/// `announce` is called once the server listens. What to tell the one who spoke.
fn listen(
    adapter: &NeywaAdapter,
    core: &TxCore,
    model: &str,
    listener: &Listener,
    announce: &dyn Fn(),
) -> Result<String, String> {
    let run = &core.config().directories.run;
    std::fs::create_dir_all(run).map_err(|error| error.to_string())?;
    let request = run.join(STOP_FILE);
    let _ = std::fs::remove_file(&request);
    note(
        run,
        &Recording {
            pid: std::process::id(),
            started_at: events::now(),
            listener: listener.clone(),
            live: true,
        },
    )?;
    let outcome = hear_live(adapter, core, model, listener, announce, &request);
    let _ = std::fs::remove_file(run.join(STATE_FILE));
    outcome
}

fn hear_live(
    adapter: &NeywaAdapter,
    core: &TxCore,
    model: &str,
    listener: &Listener,
    announce: &dyn Fn(),
    request: &Path,
) -> Result<String, String> {
    let run = &core.config().directories.run;
    let settings = &adapter.settings;
    let base_url = settings.base_url.trim_end_matches('/');
    let live::Session {
        sender,
        mut receiver,
        sample_rate,
    } = live::open(base_url, &settings.api_key, model)
        .map_err(|detail| format!("neywa: no live transcription by {model}: {detail}"))?;
    let (reports, heard_events) = mpsc::channel();
    let record = || record_live(run, &settings.microphone, sample_rate, &sender, &reports);
    let mut recorder = record()?;
    let mut garbled = 0;
    let text_reports = reports.clone();
    thread::spawn(move || {
        loop {
            let said = receiver.receive().map_or_else(
                || Said::Failed("the server closed the session".to_owned()),
                |message| live::said(&message),
            );
            let last = matches!(said, Said::Completed | Said::Failed(_));
            if text_reports.send(Heard::Said(said)).is_err() || last {
                break;
            }
        }
    });

    let tmux = tmux(core);
    let mut text = String::new();
    let mut ending = None;
    let outcome = loop {
        if ending.is_none() {
            ending = match std::fs::read_to_string(request).as_deref() {
                Ok("commit") => Some(Ending::Commit),
                Ok("cancel") => Some(Ending::Cancel),
                _ => None,
            };
            match ending {
                // The audio ends with the recorder, and the utterance with the audio.
                Some(Ending::Commit) => drop(recorder.kill()),
                Some(Ending::Cancel) => break Ok(false),
                None => {}
            }
        }
        match heard_events.recv_timeout(STOP_POLL) {
            Ok(Heard::Said(Said::Delta(delta))) => {
                let delta = unbroken(&delta);
                let piece = match text.is_empty() {
                    true => delta.trim_start(),
                    false => delta.as_str(),
                };
                if let Listener::Pane(pane) = listener
                    && let Err(error) = tmux.send_keys_literal(pane, piece)
                {
                    break Err(error.to_string());
                }
                text.push_str(piece);
            }
            Ok(Heard::Said(Said::Completed)) => break Ok(true),
            Ok(Heard::Said(Said::Failed(detail))) => {
                break Err(format!("neywa: live transcription failed: {detail}"));
            }
            Ok(Heard::Said(Said::Other)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Heard::Listening) => announce(),
            // It is opened again: what it garbled was held back, and is lost with it.
            Ok(Heard::Garbled) => {
                garbled += 1;
                let _ = recorder.kill();
                let _ = recorder.wait();
                if garbled == RECORDER_TRIES {
                    break Err(format!(
                        "neywa: {RECORDER_BIN} garbled what it recorded from {:?}, {garbled} times of {garbled}",
                        settings.microphone
                    ));
                }
                recorder = match record() {
                    Ok(recorder) => recorder,
                    Err(complaint) => break Err(complaint),
                };
            }
            Ok(Heard::Silence) if ending.is_some() => {
                if let Err(error) = sender.send(&live::commit()) {
                    break Err(format!("neywa: live transcription failed: {error}"));
                }
            }
            Ok(Heard::Silence) => break Err(complaint(run)),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err("neywa: live transcription ended without a word".to_owned());
            }
        }
    };
    let _ = recorder.kill();
    let _ = recorder.wait();
    if outcome != Ok(true) {
        let _ = sender.send(&live::cancel());
    }
    sender.close();
    let text = text.trim_end();
    match outcome? {
        true => {
            if !text.is_empty() && *listener == Listener::Assistant {
                ask(core, text)?;
            }
            Ok(heard(text))
        }
        // Dropped: what was typed is taken back.
        false => {
            let typed = text.chars().count();
            if let Listener::Pane(pane) = listener
                && typed > 0
            {
                tmux_command(
                    core,
                    &["send-keys", "-t", pane, "-N", &typed.to_string(), "BSpace"],
                );
            }
            Ok("recording dropped".to_owned())
        }
    }
}

/// Ends the recording under way and throws it away. What to tell the one who pressed, if this
/// press has anything to say.
pub fn cancel(core: &TxCore) -> Option<String> {
    let run = &core.config().directories.run;
    match stop(run, Ending::Cancel) {
        Stopped::Nothing => Some("nothing was being recorded".to_owned()),
        Stopped::Live => None,
        Stopped::Gone | Stopped::Recorded(_) => {
            let _ = std::fs::remove_file(run.join(AUDIO_FILE));
            Some("recording dropped".to_owned())
        }
    }
}

fn tmux(core: &TxCore) -> Tmux {
    Tmux::new("tmux", core.socket_path(), core.config().tmux_conf_path())
}

/// Runs one tmux command on the IDE's server, for what it does.
fn tmux_command(core: &TxCore, arguments: &[&str]) {
    let tmux = tmux(core);
    let arguments: Vec<std::ffi::OsString> = arguments.iter().map(Into::into).collect();
    let _ = Command::new(tmux.binary())
        .args(tmux.argv(&arguments))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// `text` on the message line of the tmux client `client`.
pub fn tell(core: &TxCore, client: &str, text: &str) {
    tmux_command(
        core,
        &[
            "display-message",
            "-c",
            client,
            "-d",
            MESSAGE_MILLISECONDS,
            text,
        ],
    );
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
    fn a_recorder_that_hands_on_twice_the_bytes_is_out_of_pace() {
        // Half a second at 16 kHz is 16 000 bytes of 16-bit samples.
        assert!(in_pace(16_000, 16_000));
        assert!(
            in_pace(18_500, 16_000),
            "a late read's backlog is not noise"
        );
        assert!(!in_pace(32_000, 16_000));
        assert!(
            in_pace(0, 16_000),
            "a recorder that is slow to start is not garbling"
        );

        let start = Instant::now();
        let at = |milliseconds| start + Duration::from_millis(milliseconds);
        let mut pace = Pace::default();
        // The burst it starts with is not counted, the window after it is.
        assert_eq!(pace.verdict(26_000, at(0), 16_000), None);
        assert_eq!(pace.verdict(4_000, at(100), 16_000), None);
        assert_eq!(pace.verdict(8_000, at(300), 16_000), None);
        assert_eq!(pace.verdict(8_000, at(600), 16_000), None);
        assert_eq!(pace.verdict(2_000, at(760), 16_000), Some(true));
        let mut doubled = Pace::default();
        assert_eq!(doubled.verdict(26_000, at(0), 16_000), None);
        assert_eq!(doubled.verdict(16_000, at(300), 16_000), None);
        assert_eq!(doubled.verdict(16_000, at(600), 16_000), None);
        assert_eq!(doubled.verdict(2_000, at(760), 16_000), Some(false));
    }

    #[test]
    fn stopping_with_nothing_under_way_or_a_recorder_that_is_gone_gives_no_file() {
        let run = tempfile::tempdir().unwrap();
        assert_eq!(stop(run.path(), Ending::Commit), Stopped::Nothing);
        // A recorder that died: its state is cleared, and there is nothing to transcribe.
        for live in [false, true] {
            let gone = Command::new("true").spawn().unwrap();
            let pid = gone.id();
            gone.wait_with_output().unwrap();
            std::fs::write(
                run.path().join(STATE_FILE),
                serde_json::to_vec(&Recording {
                    pid,
                    started_at: 1.0,
                    listener: Listener::Assistant,
                    live,
                })
                .unwrap(),
            )
            .unwrap();
            assert_eq!(stop(run.path(), Ending::Commit), Stopped::Gone);
            assert!(!run.path().join(STATE_FILE).exists());
            assert_eq!(stop(run.path(), Ending::Cancel), Stopped::Nothing);
        }
    }
}
