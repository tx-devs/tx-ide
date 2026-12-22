//! `tx neywa transcribe` and `tx neywa talk`: speech, turned into text by the model server.
//!
//! A Neywa server transcribes with a speech model of its own, beside the text model (`POST
//! /v1/audio/transcriptions`, the OpenAI shape). `transcribe` sends it a file and prints the
//! text. `talk` is push to talk, for a key: the first call records the microphone of the
//! machine tx runs on, and stays for as long as it does; the next one asks it to end, through
//! a file in the run directory, and what was heard goes to what the first was pressed for.
//!
//! - To a pane, the text is typed and not sent: it stands at the prompt to be read, mended and
//!   sent by hand. That is every engine's prompt, not only this one's.
//! - To the tx-assistant (`--assistant`), it is asked (`tx assistant ask`): how tx itself is
//!   steered by voice.
//!
//! The text is typed into the pane while it is said. A speech model that hears a file whole,
//! as Cohere Transcribe does, is asked again and again for what was said so far
//! ([`preview`]): it is quick enough, and what it takes back is taken back in the pane. The
//! recording is kept in memory, and is a file only while it is transcribed; at the end it is
//! transcribed once more, whole, and that is what stands. With a live speech model in the
//! settings (`live_speech_model`, one that transcribes while it is fed: [`crate::live`]) the
//! microphone goes to that instead.
//!
//! While the microphone is open a bar says so ([`crate::bar`]).
//!
//! The recorder is `ffmpeg`, its samples read from a pipe. Nothing listens until the key is
//! pressed, and an agent only ever gets text.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tx_core::{Tmux, TxCore, events};

use crate::bar::{self, Bar};
use crate::live::{self, Said};
use crate::{NeywaAdapter, ServerHealth, Settings, curl, local, server_health};

/// The program that records.
pub const RECORDER_BIN: &str = "ffmpeg";
/// How long the server has to transcribe one recording, or the rest of a live one.
const TRANSCRIBE_LIMIT: Duration = Duration::from_secs(120);
/// In the run directory: the recording under way, what the recorder said, how the recording
/// is asked to end, and for the moment it takes to transcribe one whole, the recording.
const STATE_FILE: &str = "neywa-talk.json";
const LOG_FILE: &str = "neywa-talk.log";
const STOP_FILE: &str = "neywa-talk.stop";
const AUDIO_FILE: &str = "neywa-talk.wav";
/// And what `setup` tries the server with.
const SILENCE_FILE: &str = "neywa-silence.wav";
/// And what was said so far.
const PREVIEW_FILE: &str = "neywa-preview.wav";
/// Between two transcriptions of what was said so far; longer where one takes longer.
const PREVIEW_PAUSE: Duration = Duration::from_millis(400);
/// How often a recording looks for that, and how long the one who asked waits for it: longer
/// than the recording can take, which is [`local::START_LIMIT`], [`TRANSCRIBE_LIMIT`] and then
/// giving the text on.
const STOP_POLL: Duration = Duration::from_millis(50);
const STOP_LIMIT: Duration = Duration::from_secs(180);
/// How a recorder's pace is taken: its first bytes are let by, then those of one window are
/// counted; more than this many times what the sample rate makes is not what was said. And
/// how often it is opened again before `talk` gives up.
const PACE_SKIP: Duration = Duration::from_millis(250);
const PACE_WINDOW: Duration = Duration::from_millis(500);
const PACE_TOLERANCE: f64 = 1.6;
const RECORDER_TRIES: u32 = 4;
/// The sample rate of a recording that is transcribed whole.
const WHOLE_SAMPLE_RATE: u32 = 16_000;
/// A recording nobody ends is dropped after this long: the microphone is not left open.
const RECORDING_LIMIT: Duration = Duration::from_secs(600);
/// A message on tmux's message line stays this long, in milliseconds.
const MESSAGE_MILLISECONDS: &str = "4000";
/// How much of what was heard a message repeats.
const HEARD_CHARACTERS: usize = 80;

/// The speech model a server holds.
fn held_speech_model(health: ServerHealth) -> Option<String> {
    health
        .loaded_models
        .into_iter()
        .find(|(slot, entry)| {
            let kind = entry.model_kind.as_deref().unwrap_or(slot);
            kind == "stt" || kind.ends_with("_stt")
        })
        .map(|(_, entry)| entry.model)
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
        .arg(TRANSCRIBE_LIMIT.as_secs().to_string())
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

impl Settings {
    /// The speech model the settings name. An empty name is none, as it is in a form left blank.
    pub fn named_speech_model(&self) -> Option<&str> {
        self.speech_model
            .as_deref()
            .filter(|name| !name.trim().is_empty())
    }
}

impl NeywaAdapter {
    /// What the server at `base_url` hears in `file`, with the speech model of the settings or
    /// the one it holds.
    pub fn hear(&self, base_url: &str, file: &Path) -> Result<String, String> {
        let settings = &self.settings;
        let model = match settings.named_speech_model() {
            Some(named) => named.to_owned(),
            None => {
                let health = server_health(base_url, &settings.api_key)
                    .map_err(|error| error.to_string())?;
                held_speech_model(health).ok_or_else(|| {
                    format!(
                        "neywa: {base_url} holds no speech model: name one in \
                         plugins.engine-neywa.settings.speech_model"
                    )
                })?
            }
        };
        transcribe(
            base_url,
            &settings.api_key,
            &model,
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

/// A recording under way: the `talk` that listens, and whom for.
#[derive(Debug, Serialize, Deserialize)]
struct Recording {
    pid: u32,
    started_at: f64,
    listener: Listener,
    /// Whether the recorder has shown its pace: what is said from here on is heard.
    listening: bool,
}

fn under_way(run: &Path) -> Option<Recording> {
    let bytes = std::fs::read(run.join(STATE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn note(run: &Path, recording: &Recording) -> Result<(), String> {
    // Written whole and moved into place: another press never sees half of it.
    let file = run.join(STATE_FILE);
    let draft = file.with_extension(format!("{}.tmp", recording.pid));
    let text = serde_json::to_vec(recording).expect("a recording is JSON");
    std::fs::write(&draft, text)
        .and_then(|()| std::fs::rename(&draft, &file))
        .map_err(|error| error.to_string())
}

/// Whether there is a process `pid`.
fn alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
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

/// Asks the `talk` that listens under `run` to end, `ending`'s way, and waits until it has:
/// it says how it went itself. Whether one was listening.
fn end(run: &Path, ending: Ending) -> bool {
    let Some(recording) = under_way(run) else {
        return false;
    };
    let state = run.join(STATE_FILE);
    // One that is gone left its state behind: there is nothing to end.
    if !alive(recording.pid) {
        let _ = std::fs::remove_file(&state);
        return false;
    }
    let request = run.join(STOP_FILE);
    let _ = std::fs::write(&request, ending.word());
    let asked = Instant::now();
    // It removes its state when it is done; the next recording may already have its own there.
    let noted = || under_way(run).is_some_and(|now| now.pid == recording.pid);
    while noted() && alive(recording.pid) && asked.elapsed() < STOP_LIMIT {
        thread::sleep(STOP_POLL);
    }
    let _ = std::fs::remove_file(&request);
    if noted() {
        let _ = std::fs::remove_file(&state);
    }
    true
}

/// `text` as it is typed: a line break in a prompt would send it.
fn unbroken(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

/// Makes of `typed`, which stands in the pane, `text`: from where they part, one is taken back
/// and the other typed.
fn retype(core: &TxCore, pane: &str, typed: &str, text: &str) -> Result<(), String> {
    let same = typed
        .chars()
        .zip(text.chars())
        .take_while(|(before, now)| before == now)
        .count();
    let stale = typed.chars().count() - same;
    if stale > 0 {
        let _ = tmux_output(
            core,
            &["send-keys", "-t", pane, "-N", &stale.to_string(), "BSpace"],
        );
    }
    let new: String = text.chars().skip(same).collect();
    if new.is_empty() {
        return Ok(());
    }
    tmux(core)
        .send_keys_literal(pane, &new)
        .map_err(|error| error.to_string())
}

/// Has what is `kept` of a recording transcribed over and over, and reports it, until the
/// other end of `recording` is dropped. A transcription that fails is passed over: the one at
/// the end says what is wrong.
fn preview(
    adapter: &NeywaAdapter,
    core: &TxCore,
    kept: &Mutex<Vec<u8>>,
    recording: &mpsc::Receiver<()>,
    reports: &mpsc::Sender<Heard>,
) {
    let base_url = adapter.settings.base_url.trim_end_matches('/');
    let audio = core.config().directories.run.join(PREVIEW_FILE);
    let mut pause = PREVIEW_PAUSE;
    let mut ready = false;
    while recording.recv_timeout(pause) == Err(mpsc::RecvTimeoutError::Timeout) {
        ready = ready || local::ready(core, &adapter.settings, base_url);
        let samples = kept.lock().expect("no recorder panics").clone();
        if !ready || samples.is_empty() {
            continue;
        }
        let asked = Instant::now();
        let text = std::fs::write(&audio, wav(&samples, WHOLE_SAMPLE_RATE))
            .map_err(|error| error.to_string())
            .and_then(|()| adapter.hear(base_url, &audio));
        let _ = std::fs::remove_file(&audio);
        if let Ok(text) = text {
            // The model ends the sentence it is given; this one is not over.
            let so_far = unbroken(text.trim_end_matches('.'));
            let _ = reports.send(Heard::SoFar(so_far));
        }
        pause = PREVIEW_PAUSE.max(asked.elapsed());
    }
}

/// Asks `text` of the tx-assistant.
fn ask(core: &TxCore, text: &str) -> Result<(), String> {
    local::tx(core, &["assistant", "ask", text]).map(drop)
}

/// How a press went.
pub struct Outcome {
    pub said: String,
    /// The pane shows it: nobody has to be told, and a message would hold the pane back.
    pub seen: bool,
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

/// One press of a talk key by the tmux client `client`. With nothing under way it listens for
/// `listener`, and stays for as long as it does: what it says is how that went. Else it asks
/// the one that listens to end, whose text goes to the listener it was started for, and has
/// nothing to say itself.
pub fn talk(
    adapter: &NeywaAdapter,
    core: &TxCore,
    listener: &Listener,
    client: &str,
) -> Result<Option<Outcome>, String> {
    let run = &core.config().directories.run;
    if end(run, Ending::Commit) {
        return Ok(None);
    }
    if let Listener::Pane(pane) = listener
        && !takes_text(core, pane)
    {
        return Err(
            "neywa: this screen would take your words for keys: talk in an agent's pane".to_owned(),
        );
    }
    std::fs::create_dir_all(run).map_err(|error| error.to_string())?;
    let request = run.join(STOP_FILE);
    let _ = std::fs::remove_file(&request);
    let mut recording = Recording {
        pid: std::process::id(),
        started_at: events::now(),
        listener: listener.clone(),
        listening: false,
    };
    note(run, &recording)?;
    let announce = || {
        recording.listening = true;
        let _ = note(run, &recording);
    };
    bar::take_down_left(core);
    let bar = Bar::new(core, client, directions(core, listener));
    let outcome =
        thread::scope(|scope| listen(scope, adapter, core, listener, bar, announce, &request));
    let _ = std::fs::remove_file(run.join(STATE_FILE));
    outcome.map(Some)
}

/// Where the text for `listener` goes, and the keys that end the recording.
fn directions(core: &TxCore, listener: &Listener) -> String {
    let key = |action| {
        let key = tx_core::keys::label(core, crate::PLUGIN_ID, action);
        (key != crate::PLUGIN_ID).then_some(key)
    };
    let (goes, ends) = match listener {
        Listener::Pane(_) => ("typed here", key("talk")),
        Listener::Assistant => ("to the tx-assistant", key("talk_assistant")),
    };
    let ends = ends.map(|key| format!(" · {key} ends it"));
    let drops = key("talk_cancel").map(|key| format!(" · {key} drops it"));
    // A `#` starts a tmux format.
    [Some(goes.to_owned()), ends, drops]
        .into_iter()
        .flatten()
        .collect::<String>()
        .replace('#', "##")
}

/// Ends the recording under way and throws it away. What to tell the one who pressed, if this
/// press has anything to say.
pub fn cancel(core: &TxCore) -> Option<Outcome> {
    match end(&core.config().directories.run, Ending::Cancel) {
        true => None,
        false => {
            bar::take_down_left(core);
            Some(Outcome {
                said: "nothing was being recorded".to_owned(),
                seen: false,
            })
        }
    }
}

/// What reaches the `talk` that listens.
enum Heard {
    /// The server said something.
    Said(Said),
    /// What was said so far.
    SoFar(String),
    /// The recorder records at the pace of time: what it records is kept from here on.
    Listening,
    /// It recorded samples this loud.
    Loudness(u16),
    /// The recorder does not: what it gives is not what was said.
    Garbled,
    /// The recorder's audio has ended.
    Silence,
}

/// Where what is recorded goes as it is recorded.
#[derive(Clone)]
enum Sink {
    /// To the server's live session.
    Server(live::Sender),
    /// Kept, to be transcribed whole.
    Memory(Arc<Mutex<Vec<u8>>>),
}

impl Sink {
    /// Takes `samples`, whole ones. False once it takes no more.
    fn take(&self, samples: &[u8]) -> bool {
        match self {
            Self::Server(sender) => sender.send(&live::append(samples)).is_ok(),
            Self::Memory(kept) => {
                kept.lock().expect("no recorder panics").extend(samples);
                true
            }
        }
    }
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

/// Starts the recorder on the audio input `microphone`, one channel of 16-bit samples at
/// `sample_rate`, and the thread that gives what it records to `sink`. What it records first
/// is held back until it has shown its pace ([`Pace`]): then it reports [`Heard::Listening`]
/// and gives on, or [`Heard::Garbled`] and ends. What goes wrong it says into the log under
/// `run`.
fn record(
    run: &Path,
    microphone: &str,
    sample_rate: u32,
    sink: &Sink,
    reports: &mpsc::Sender<Heard>,
) -> Result<Child, String> {
    let log = File::create(run.join(LOG_FILE)).map_err(|error| error.to_string())?;
    // Raw samples on its output, each packet as it is recorded.
    let mut recorder = Command::new(RECORDER_BIN)
        .args(["-nostdin", "-loglevel", "error", "-f", "avfoundation", "-i"])
        .arg(microphone)
        .args(["-ac", "1", "-ar"])
        .arg(sample_rate.to_string())
        .args(["-f", "s16le", "-flush_packets", "1", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log)
        .spawn()
        .map_err(|error| local::recorder_failed(&error))?;
    let mut audio = recorder
        .stdout
        .take()
        .expect("the recorder's output is piped");
    let (sink, reports) = (sink.clone(), reports.clone());
    thread::spawn(move || {
        let mut pace = Some(Pace::default());
        // Samples are of two bytes: an odd one waits for its other half.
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
            let _ = reports.send(Heard::Loudness(bar::loudness(&pending[..whole])));
            // A server that takes no more has said why, or is about to: that is its to tell.
            if !sink.take(&pending[..whole]) {
                return;
            }
            pending.drain(..whole);
        }
        let _ = reports.send(Heard::Silence);
    });
    Ok(recorder)
}

/// `samples`, one channel of 16-bit ones at `sample_rate`, as a WAV file.
fn wav(samples: &[u8], sample_rate: u32) -> Vec<u8> {
    let length = u32::try_from(samples.len()).expect("a recording is far below four gigabytes");
    let mut file = Vec::with_capacity(samples.len() + 44);
    file.extend(b"RIFF");
    file.extend((length + 36).to_le_bytes());
    file.extend(b"WAVEfmt ");
    // A format chunk of 16 bytes: PCM, one channel, the rate, bytes a second, bytes and bits
    // a sample.
    file.extend(16u32.to_le_bytes());
    file.extend(1u16.to_le_bytes());
    file.extend(1u16.to_le_bytes());
    file.extend(sample_rate.to_le_bytes());
    file.extend((sample_rate * 2).to_le_bytes());
    file.extend(2u16.to_le_bytes());
    file.extend(16u16.to_le_bytes());
    file.extend(b"data");
    file.extend(length.to_le_bytes());
    file.extend(samples);
    file
}

/// Listens until a later press ends it (`request`, the file it leaves), and gives what was
/// heard to `listener`. What to tell the one who spoke.
///
/// With a live speech model the microphone goes to the server as it is recorded, and each
/// piece of text that comes back is typed into the listener's pane as it comes. Without one
/// the recording is kept, the pane shows what [`preview`] hears of it, and at the end it is
/// transcribed whole. The tx-assistant is asked once, at the end. `announce` is called once
/// what is said is heard.
fn listen<'scope, 'env>(
    scope: &'scope thread::Scope<'scope, 'env>,
    adapter: &'env NeywaAdapter,
    core: &'env TxCore,
    listener: &Listener,
    mut bar: Bar<'_>,
    mut announce: impl FnMut(),
    request: &Path,
) -> Result<Outcome, String> {
    let run = &core.config().directories.run;
    let settings = &adapter.settings;
    let base_url = settings.base_url.trim_end_matches('/');
    // Started now, a server is up by the time a recording ends.
    local::wake(core, settings, base_url)?;
    let (reports, heard_events) = mpsc::channel();
    let kept = Arc::new(Mutex::new(Vec::new()));
    let (session, sink, sample_rate) = match &settings.live_speech_model {
        Some(model) => {
            local::wait(core, settings, base_url)?;
            let live::Session {
                sender,
                mut receiver,
                sample_rate,
            } = live::open(base_url, &settings.api_key, model)
                .map_err(|detail| format!("neywa: no live transcription by {model}: {detail}"))?;
            let reports = reports.clone();
            thread::spawn(move || {
                loop {
                    let said = receiver.receive().map_or_else(
                        || Said::Failed("the server closed the session".to_owned()),
                        |message| live::said(&message),
                    );
                    let last = matches!(said, Said::Completed | Said::Failed(_));
                    if reports.send(Heard::Said(said)).is_err() || last {
                        break;
                    }
                }
            });
            (Some(sender.clone()), Sink::Server(sender), sample_rate)
        }
        None => (None, Sink::Memory(Arc::clone(&kept)), WHOLE_SAMPLE_RATE),
    };
    let previews = (session.is_none() && matches!(listener, Listener::Pane(_))).then(|| {
        let (recording, recorded) = mpsc::channel();
        let (kept, reports) = (Arc::clone(&kept), reports.clone());
        let asking = scope.spawn(move || preview(adapter, core, &kept, &recorded, &reports));
        (recording, asking)
    });
    let open = || record(run, &settings.microphone, sample_rate, &sink, &reports);
    let mut recorder = open()?;
    let mut garbled = 0;

    let tmux = tmux(core);
    let since = Instant::now();
    let mut text = String::new();
    let mut ending = None;
    let mut ended = since;
    let outcome = loop {
        if ending.is_none() {
            ending = match std::fs::read_to_string(request).as_deref() {
                Ok("commit") => Some(Ending::Commit),
                Ok("cancel") => Some(Ending::Cancel),
                _ => None,
            };
            match ending {
                // The audio ends with the recorder, and the utterance with the audio.
                Some(Ending::Commit) => {
                    ended = Instant::now();
                    let _ = recorder.kill();
                    bar.transcribing();
                }
                Some(Ending::Cancel) => break Ok(false),
                None if since.elapsed() > RECORDING_LIMIT => {
                    break Err(format!(
                        "neywa: recording dropped: nobody ended it in {} minutes",
                        RECORDING_LIMIT.as_secs() / 60
                    ));
                }
                None => {}
            }
        } else if ended.elapsed() > TRANSCRIBE_LIMIT {
            break Err(format!(
                "neywa: live transcription failed: {base_url} did not finish in {} seconds",
                TRANSCRIBE_LIMIT.as_secs()
            ));
        }
        bar.tick();
        match heard_events.recv_timeout(STOP_POLL) {
            Ok(Heard::Loudness(loudness)) => bar.heard(loudness),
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
            Ok(Heard::SoFar(so_far)) => {
                if let Listener::Pane(pane) = listener
                    && let Err(complaint) = retype(core, pane, &text, &so_far)
                {
                    break Err(complaint);
                }
                text = so_far;
            }
            Ok(Heard::Said(Said::Completed)) => break Ok(true),
            Ok(Heard::Said(Said::Failed(detail))) => {
                break Err(format!("neywa: live transcription failed: {detail}"));
            }
            Ok(Heard::Said(Said::Other)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Heard::Listening) => {
                announce();
                bar.recording();
            }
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
                recorder = match open() {
                    Ok(recorder) => recorder,
                    Err(complaint) => break Err(complaint),
                };
            }
            Ok(Heard::Silence) if ending.is_some() => match &session {
                // The server transcribes what is left, and completes.
                Some(sender) => {
                    if let Err(error) = sender.send(&live::commit()) {
                        break Err(format!("neywa: live transcription failed: {error}"));
                    }
                }
                None => break Ok(true),
            },
            Ok(Heard::Silence) => break Err(complaint(run)),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err("neywa: the recording ended without a word".to_owned());
            }
        }
    };
    let _ = recorder.kill();
    let _ = recorder.wait();
    if let Some(sender) = &session {
        if outcome != Ok(true) {
            let _ = sender.send(&live::cancel());
        }
        sender.close();
    }
    // The server is asked one thing at a time, and no file of a preview is left behind.
    if let Some((recording, asking)) = previews {
        drop(recording);
        asking.join().expect("no preview panics");
    }
    if !outcome? {
        // Dropped: what was typed is taken back.
        if let Listener::Pane(pane) = listener {
            retype(core, pane, &text, "")?;
        }
        return Ok(Outcome {
            said: "recording dropped".to_owned(),
            seen: matches!(listener, Listener::Pane(_)),
        });
    }
    let whole = match session {
        Some(_) => text.trim_end().to_owned(),
        None => {
            let samples = std::mem::take(&mut *kept.lock().expect("no recorder panics"));
            match samples.is_empty() {
                true => String::new(),
                false => unbroken(&hear_whole(adapter, core, &wav(&samples, sample_rate))?),
            }
        }
    };
    match listener {
        Listener::Pane(pane) => retype(core, pane, &text, &whole)?,
        Listener::Assistant if whole.is_empty() => {}
        Listener::Assistant => ask(core, &whole)?,
    }
    Ok(Outcome {
        said: heard(&whole),
        seen: matches!(listener, Listener::Pane(_)) && !whole.is_empty(),
    })
}

/// What is heard in `recording`, a WAV file's bytes. The server takes a file: it is one under
/// `run` until it has been transcribed, and stays there when that fails, for another try.
fn hear_whole(adapter: &NeywaAdapter, core: &TxCore, recording: &[u8]) -> Result<String, String> {
    let audio = core.config().directories.run.join(AUDIO_FILE);
    std::fs::write(&audio, recording).map_err(|error| error.to_string())?;
    let text = hear_once_ready(adapter, core, &audio).map_err(|error| {
        let audio = audio.display();
        format!("{error}; it is kept for `tx neywa transcribe {audio}`")
    })?;
    let _ = std::fs::remove_file(&audio);
    Ok(text)
}

fn hear_once_ready(adapter: &NeywaAdapter, core: &TxCore, audio: &Path) -> Result<String, String> {
    let settings = &adapter.settings;
    let base_url = settings.base_url.trim_end_matches('/');
    local::wait(core, settings, base_url)?;
    adapter.hear(base_url, audio)
}

/// Has the server of the settings transcribe a second of silence: whether speech works.
pub fn hear_silence(adapter: &NeywaAdapter, core: &TxCore) -> Result<(), String> {
    let run = &core.config().directories.run;
    std::fs::create_dir_all(run).map_err(|error| error.to_string())?;
    let silence = vec![0; WHOLE_SAMPLE_RATE as usize * 2];
    let audio = run.join(SILENCE_FILE);
    std::fs::write(&audio, wav(&silence, WHOLE_SAMPLE_RATE)).map_err(|error| error.to_string())?;
    let heard = hear_once_ready(adapter, core, &audio);
    let _ = std::fs::remove_file(&audio);
    heard.map(drop)
}

pub fn tmux(core: &TxCore) -> Tmux {
    Tmux::new("tmux", core.socket_path(), core.config().tmux_conf_path())
}

/// Runs one tmux command on the IDE's server: what it printed, if it did.
pub fn tmux_output(core: &TxCore, arguments: &[&str]) -> Option<String> {
    let tmux = tmux(core);
    let arguments: Vec<std::ffi::OsString> = arguments.iter().map(Into::into).collect();
    let ran = Command::new(tmux.binary())
        .args(tmux.argv(&arguments))
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let printed = String::from_utf8_lossy(&ran.stdout).trim().to_owned();
    (ran.status.success() && !printed.is_empty()).then_some(printed)
}

/// The session, as a tmux target, of the client whose `field` is `value`. `display-message -c`
/// does not say: it goes by the session used last.
pub fn client_session(core: &TxCore, field: &str, value: &str) -> Option<String> {
    let format = format!("#{{{field}}}\t#{{client_session}}");
    let clients = tmux_output(core, &["list-clients", "-F", &format])?;
    clients
        .lines()
        .filter_map(|client| client.split_once('\t'))
        .find(|(name, _)| *name == value)
        .map(|(_, session)| format!("={session}:"))
}

/// Whether what is typed into `pane` is text. One of tx's own screens takes each letter for a
/// key, and some of those stop agents. A pane that shows a session is asked about that one's.
fn takes_text(core: &TxCore, pane: &str) -> bool {
    let mut target = pane.to_owned();
    loop {
        let format = "#{pane_tty}\t#{pane_current_command}";
        let shown = tmux_output(core, &["display-message", "-p", "-t", &target, format]);
        let Some((terminal, program)) = shown.as_deref().and_then(|shown| shown.split_once('\t'))
        else {
            return true;
        };
        match client_session(core, "client_tty", terminal) {
            Some(session) => target = session,
            // An agent on another host is behind a program of tx's.
            None => return !program.starts_with("tx-") || program == "tx-remote",
        }
    }
}

/// `text` on the message line of the tmux client `client`.
pub fn tell(core: &TxCore, client: &str, text: &str) {
    let _ = tmux_output(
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
    fn the_speech_model_a_server_holds_is_the_one_of_its_speech_slot() {
        let health: ServerHealth = serde_json::from_str(
            r#"{"loaded_model":"org/qwen4",
                "loaded_models":{"stt":{"model":"org/granite","model_kind":"audio_stt"},
                                 "text_generation":{"model":"org/qwen4","model_kind":"text_generation"}}}"#,
        )
        .unwrap();
        assert_eq!(held_speech_model(health).as_deref(), Some("org/granite"));

        let text_only: ServerHealth =
            serde_json::from_str(r#"{"loaded_model":"org/qwen4"}"#).unwrap();
        assert_eq!(held_speech_model(text_only), None);
    }

    #[test]
    fn the_press_that_ends_a_recording_leaves_the_next_ones_state_alone() {
        let run = tempfile::tempdir().unwrap();
        let recording = |pid| Recording {
            pid,
            started_at: 1.0,
            listener: Listener::Assistant,
            listening: true,
        };
        let mut ending = Command::new("sleep").arg("60").spawn().unwrap();
        note(run.path(), &recording(ending.id())).unwrap();
        let next = std::process::id();
        let ended = thread::scope(|scope| {
            let press = scope.spawn(|| end(run.path(), Ending::Commit));
            while !run.path().join(STOP_FILE).exists() {
                thread::sleep(Duration::from_millis(5));
            }
            // The one asked is done, and another starts before the press has looked again.
            note(run.path(), &recording(next)).unwrap();
            press.join().unwrap()
        });
        ending.kill().unwrap();
        ending.wait().unwrap();
        assert!(ended);
        assert_eq!(under_way(run.path()).unwrap().pid, next);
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
    fn there_is_nothing_to_end_with_no_recording_or_one_whose_talk_is_gone() {
        let run = tempfile::tempdir().unwrap();
        assert!(!end(run.path(), Ending::Commit));
        let gone = Command::new("true").spawn().unwrap();
        let pid = gone.id();
        gone.wait_with_output().unwrap();
        note(
            run.path(),
            &Recording {
                pid,
                started_at: 1.0,
                listener: Listener::Assistant,
                listening: true,
            },
        )
        .unwrap();
        assert!(!end(run.path(), Ending::Cancel));
        assert!(!run.path().join(STATE_FILE).exists());
        assert!(!run.path().join(STOP_FILE).exists());
    }

    #[test]
    fn a_recording_kept_whole_is_a_wav_file() {
        let file = wav(&[1, 0, 2, 0], 16_000);
        assert_eq!(file.len(), 48);
        assert_eq!(&file[..4], b"RIFF");
        assert_eq!(file[4..8], 40u32.to_le_bytes());
        assert_eq!(&file[8..16], b"WAVEfmt ");
        // PCM, one channel, 16 kHz, 32 000 bytes a second, two bytes and 16 bits a sample.
        assert_eq!(
            file[20..36],
            [1, 0, 1, 0, 0x80, 0x3e, 0, 0, 0, 0x7d, 0, 0, 2, 0, 16, 0]
        );
        assert_eq!(&file[36..40], b"data");
        assert_eq!(file[40..], [4, 0, 0, 0, 1, 0, 2, 0]);
    }
}
