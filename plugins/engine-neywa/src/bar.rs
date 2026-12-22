//! What `talk` shows while the microphone is open: a bar in place of the status line, on the
//! terminal the key was pressed in.
//!
//! It says what is going on (the microphone opens, records, is transcribed), for how long, how
//! loud it is heard, where the text goes and which keys end it. A tmux message could not: tmux
//! holds back a terminal's panes for as long as it shows one, and with them the text that is
//! typed while it is said.
//!
//! The bar is the session's own `status-format[0]`, over the server's. A session without a
//! status line (an agent's, attached to directly) gets one for as long as the bar is up; what
//! it had is kept in [`BEFORE_OPTION`], so that a bar whose `talk` was killed can be taken
//! down by the next.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use tx_core::TxCore;

use crate::speech::{client_session, tmux_output};

/// On a session with a bar: its own `status` option before it, or [`INHERITED`].
const BEFORE_OPTION: &str = "@tx-voice-before";
const INHERITED: &str = "inherited";
const DRAW_PAUSE: Duration = Duration::from_millis(200);
/// How many of the last loudnesses the meter shows, a column each.
const METER_COLUMNS: usize = 12;
const METER: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// The loudness of the meter's lowest and highest column, in decibels below the loudest sample
/// there is: a quiet room, and speech.
const METER_RANGE: (f64, f64) = (-50.0, -8.0);
/// A microphone that hears no more than this for so long is muted or withheld: a quiet room
/// is louder.
const SILENT: u16 = 33;
const SILENT_FOR: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Opening,
    Recording(Instant),
    Transcribing,
}

/// The loudest of `samples`, 16-bit ones.
pub fn loudness(samples: &[u8]) -> u16 {
    samples
        .chunks_exact(2)
        .map(|sample| i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs())
        .max()
        .unwrap_or(0)
}

fn column(loudness: u16) -> char {
    let decibels = 20.0 * (f64::from(loudness.max(1)) / 32_768.0).log10();
    let (lowest, highest) = METER_RANGE;
    let share = ((decibels - lowest) / (highest - lowest)).clamp(0.0, 1.0);
    METER[(share * (METER.len() - 1) as f64).round() as usize]
}

/// The bar of one recording. It is taken down when this is dropped.
pub struct Bar<'a> {
    core: &'a TxCore,
    client: &'a str,
    /// Where the text goes, and the keys that end the recording.
    note: String,
    stage: Stage,
    session: Option<String>,
    drawn: Instant,
    /// The loudest since it was drawn, and what was drawn before.
    loudest: u16,
    meter: VecDeque<char>,
    /// When something was last heard at all.
    sound: Instant,
}

impl<'a> Bar<'a> {
    pub fn new(core: &'a TxCore, client: &'a str, note: String) -> Self {
        let now = Instant::now();
        let mut bar = Self {
            core,
            client,
            note,
            stage: Stage::Opening,
            session: None,
            drawn: now,
            loudest: 0,
            meter: VecDeque::from([METER[0]; METER_COLUMNS]),
            sound: now,
        };
        bar.draw();
        bar
    }

    /// What is said from now on is heard.
    pub fn recording(&mut self) {
        self.sound = Instant::now();
        self.stage = Stage::Recording(self.sound);
        self.draw();
    }

    pub fn transcribing(&mut self) {
        self.stage = Stage::Transcribing;
        self.draw();
    }

    /// The microphone gave samples as loud as `loudness`.
    pub fn heard(&mut self, loudness: u16) {
        self.loudest = self.loudest.max(loudness);
        if loudness > SILENT {
            self.sound = Instant::now();
        }
    }

    /// Brings the clock and the meter up to date, when it is time to.
    pub fn tick(&mut self) {
        if matches!(self.stage, Stage::Recording(_)) && self.drawn.elapsed() >= DRAW_PAUSE {
            self.meter.pop_front();
            self.meter.push_back(column(self.loudest));
            self.loudest = 0;
            self.draw();
        }
    }

    fn text(&self) -> String {
        let note = &self.note;
        match self.stage {
            Stage::Opening => {
                "#[#{@tx-signal-style}] ◌ opening the microphone #[default]".to_owned()
            }
            Stage::Transcribing => "#[#{@tx-signal-style}] … transcribing #[default]".to_owned(),
            Stage::Recording(since) => {
                let seconds = since.elapsed().as_secs();
                let clock = format!("{}:{:02}", seconds / 60, seconds % 60);
                let heard = match self.sound.elapsed() > SILENT_FOR {
                    true => "#[fg=red,bold]no sound: microphone muted, or not allowed?".to_owned(),
                    false => format!("#[fg=red]{}", self.meter.iter().collect::<String>()),
                };
                format!(
                    "#[fg=red,bold,reverse] ● REC {clock} #[default] {heard}#[default]  \
                     #[#{{@tx-muted-style}}]{note}#[default]"
                )
            }
        }
    }

    /// Draws it on the session the client shows now: it follows to another view.
    fn draw(&mut self) {
        self.drawn = Instant::now();
        let shown = client_session(self.core, "client_name", self.client);
        if shown != self.session {
            self.take_down();
            if let Some(session) = &shown {
                put_up(self.core, session);
            }
            self.session = shown;
        }
        if let Some(session) = &self.session {
            let text = self.text();
            let _ = tmux_output(
                self.core,
                &["set-option", "-t", session, "status-format[0]", &text],
            );
        }
    }

    fn take_down(&self) {
        if let Some(session) = &self.session {
            take_down(self.core, session);
        }
    }
}

impl Drop for Bar<'_> {
    fn drop(&mut self) {
        self.take_down();
    }
}

fn put_up(core: &TxCore, session: &str) {
    let own = tmux_output(core, &["show-options", "-qv", "-t", session, "status"]);
    let before = own.as_deref().unwrap_or(INHERITED);
    let _ = tmux_output(core, &["set-option", "-t", session, BEFORE_OPTION, before]);
    let shown = tmux_output(core, &["show-options", "-Aqv", "-t", session, "status"]);
    if shown.as_deref() == Some("off") {
        let _ = tmux_output(core, &["set-option", "-t", session, "status", "on"]);
    }
}

fn take_down(core: &TxCore, session: &str) {
    let before = tmux_output(core, &["show-options", "-qv", "-t", session, BEFORE_OPTION]);
    let _ = match before.as_deref() {
        None => return,
        Some(INHERITED) => tmux_output(core, &["set-option", "-u", "-t", session, "status"]),
        Some(own) => tmux_output(core, &["set-option", "-t", session, "status", own]),
    };
    for option in ["status-format", BEFORE_OPTION] {
        let _ = tmux_output(core, &["set-option", "-u", "-t", session, option]);
    }
}

/// Takes down the bar a `talk` that was killed left up.
pub fn take_down_left(core: &TxCore) {
    let with_a_bar = format!("#{{?{BEFORE_OPTION},=#{{session_name}}:,}}");
    let sessions = tmux_output(core, &["list-sessions", "-F", &with_a_bar]);
    for session in sessions.iter().flat_map(|sessions| sessions.lines()) {
        if !session.is_empty() {
            take_down(core, session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_meter_is_low_in_a_quiet_room_and_high_for_speech() {
        assert_eq!(loudness(&[0x00, 0x80, 0x10, 0x00]), 32_768);
        assert_eq!(loudness(&[]), 0);
        assert_eq!(column(0), '▁');
        // Fifty decibels down, and eight.
        assert_eq!(column(104), '▁');
        assert_eq!(column(13_046), '█');
    }
}
