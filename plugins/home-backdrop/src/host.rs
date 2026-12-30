//! Home's side: a [`Remote`] is the provider's program, started once per TUI run, seen as a
//! [`Backdrop`]. Home never waits on it for long: a frame gets [`FRAME_WAIT`], and the pipes
//! are worked by two threads of their own, so a provider that stops reading or answering can
//! not block home. A provider that ends, answers wrongly, speaks another [`VERSION`] or misses
//! [`MISSES`] frames in a row is **broken**: its program is killed and the remote paints nothing
//! from then on; [`Remote::broken`] says why.

use std::io::{BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::MouseEvent;
use ratatui::layout::Rect;

use crate::wire::{self, Answer, Paint, Request, Shown, VERSION};
use crate::{Backdrop, Mask};

/// How long a frame waits for the provider: short enough that a slow one never makes a key
/// feel late. A frame that waited this long is drawn without the backdrop.
pub const FRAME_WAIT: Duration = Duration::from_millis(20);
/// Frames missed in a row that make a provider broken.
pub const MISSES: u32 = 3;
/// How long a `b` waits for the next theme: building one can take longer than a frame.
pub const SWITCH_WAIT: Duration = Duration::from_millis(250);

pub struct Remote {
    child: Child,
    requests: Sender<Vec<u8>>,
    answers: Receiver<Result<Answer, String>>,
    /// The theme shown; `None` while off, before the handshake and once broken.
    shown: Option<Shown>,
    sequence: u32,
    misses: u32,
    broken: Option<String>,
}

/// Why a wait for an answer ended without it.
enum Missed {
    Late,
    Broken(String),
}

impl Remote {
    /// Starts `command` with piped input and output (its errors go nowhere) and says hello. The
    /// handshake's answer is waited for in [`Remote::handshake`], so home can do its own
    /// waiting in between.
    pub fn start(mut command: Command) -> Result<Self, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start {:?}: {error}", command.get_program()))?;
        let mut input = child.stdin.take().expect("the child's piped input");
        let mut output = BufReader::new(child.stdout.take().expect("the child's piped output"));
        let (requests, outgoing) = channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for request in outgoing {
                if wire::send(&mut input, &request).is_err() {
                    return;
                }
            }
            let _ = input.flush();
        });
        let (incoming, answers) = channel();
        std::thread::spawn(move || {
            loop {
                let answer = match wire::receive(&mut output) {
                    Ok(Some(bytes)) => Answer::decode(&bytes),
                    Ok(None) => Err("it ended".to_owned()),
                    Err(error) => Err(format!("cannot read it: {error}")),
                };
                let failed = answer.is_err();
                if incoming.send(answer).is_err() || failed {
                    return;
                }
            }
        });
        let remote = Self {
            child,
            requests,
            answers,
            shown: None,
            sequence: 0,
            misses: 0,
            broken: None,
        };
        remote.request(&Request::Hello { version: VERSION });
        Ok(remote)
    }

    /// Takes the provider's hello and its first theme, by `deadline`; else it is broken.
    pub fn handshake(&mut self, deadline: Instant) {
        let late = "it did not answer in time";
        let hello = self.wait(deadline, |answer| match answer {
            Answer::Hello { version } => Some(version),
            _ => None,
        });
        match hello {
            Ok(VERSION) => {}
            Ok(version) => {
                return self.break_off(format!("it speaks version {version}, home {VERSION}"));
            }
            Err(missed) => return self.give_up(missed, late),
        }
        match self.wait(deadline, theme) {
            Ok(shown) => self.shown = shown,
            Err(missed) => self.give_up(missed, late),
        }
    }

    /// The theme shown, `None` when off or broken.
    pub fn shown(&self) -> Option<&Shown> {
        self.shown.as_ref()
    }

    /// Why the provider was given up on, if it was.
    pub fn broken(&self) -> Option<&str> {
        self.broken.as_deref()
    }

    /// Asks for the next theme (off after the last); the provider remembers the choice.
    pub fn next(&mut self) {
        if self.broken.is_some() {
            return;
        }
        self.request(&Request::Next);
        match self.wait(Instant::now() + SWITCH_WAIT, theme) {
            Ok(shown) => self.shown = shown,
            Err(missed) => self.give_up(missed, &format!("no theme in {SWITCH_WAIT:?}")),
        }
    }

    fn request(&self, request: &Request) {
        // A writer that is gone went with a provider that ended: the reader reports that.
        let _ = self.requests.send(request.encode());
    }

    /// What `pick` takes from the first answer it takes anything from, by `deadline`; the
    /// answers before it are stale and dropped.
    fn wait<T>(&self, deadline: Instant, pick: impl Fn(Answer) -> Option<T>) -> Result<T, Missed> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.answers.recv_timeout(left) {
                Ok(Ok(answer)) => {
                    if let Some(picked) = pick(answer) {
                        return Ok(picked);
                    }
                }
                Ok(Err(reason)) => return Err(Missed::Broken(reason)),
                Err(RecvTimeoutError::Timeout) => return Err(Missed::Late),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Missed::Broken("it ended".to_owned()));
                }
            }
        }
    }

    /// Breaks off over `missed`, `late` saying why when it came too late.
    fn give_up(&mut self, missed: Missed, late: &str) {
        match missed {
            Missed::Late => self.break_off(late.to_owned()),
            Missed::Broken(reason) => self.break_off(reason),
        }
    }

    fn break_off(&mut self, reason: String) {
        self.broken = Some(reason);
        self.shown = None;
        self.stop();
    }

    /// Kills the program and reaps it.
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A theme answer's theme.
fn theme(answer: Answer) -> Option<Option<Shown>> {
    match answer {
        Answer::Theme(shown) => Some(shown),
        _ => None,
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Backdrop for Remote {
    fn frames_per_second(&self) -> u64 {
        self.shown
            .as_ref()
            .map_or(1, |shown| shown.frames_per_second)
    }

    fn logo_size(&self) -> (u16, u16) {
        self.shown.as_ref().map_or((0, 0), |shown| shown.logo_size)
    }

    /// Asks for the frame and waits [`FRAME_WAIT`] for it; without it `buffer` is left as it is.
    fn paint(
        &mut self,
        elapsed: Duration,
        area: Rect,
        logo: Option<Rect>,
        text: &Mask,
        buffer: &mut Buffer,
    ) {
        if self.shown.is_none() {
            return;
        }
        self.sequence = self.sequence.wrapping_add(1);
        let sequence = self.sequence;
        self.request(&Request::Paint(Paint {
            sequence,
            elapsed,
            logo,
            text: text.clone(),
        }));
        let frame = self.wait(Instant::now() + FRAME_WAIT, |answer| match answer {
            Answer::Frame {
                sequence: arrived,
                cells,
            } if arrived == sequence => Some(cells),
            _ => None,
        });
        match frame {
            Ok(cells) if cells.len() == area.area() as usize => {
                self.misses = 0;
                for (position, cell) in area.positions().zip(cells) {
                    buffer[position] = cell;
                }
            }
            Ok(cells) => self.break_off(format!(
                "a frame of {} cells for {} by {}",
                cells.len(),
                area.width,
                area.height
            )),
            Err(Missed::Late) => {
                self.misses += 1;
                if self.misses >= MISSES {
                    self.break_off(format!("{MISSES} frames late by {FRAME_WAIT:?}"));
                }
            }
            Err(Missed::Broken(reason)) => self.break_off(reason),
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        if self.shown.is_some() {
            self.request(&Request::Mouse(event));
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    /// `printf` escapes of one message: its length, then `body`.
    fn message(body: &[u8]) -> String {
        let length = u32::try_from(body.len()).unwrap().to_le_bytes();
        length
            .iter()
            .chain(body)
            .map(|byte| format!("\\{byte:03o}"))
            .collect()
    }

    fn hello(version: u32) -> String {
        message(&Answer::Hello { version }.encode())
    }

    fn theme() -> String {
        message(
            &Answer::Theme(Some(Shown {
                name: "fake".to_owned(),
                frames_per_second: 15,
                logo_size: (2, 1),
            }))
            .encode(),
        )
    }

    /// A one-cell frame: an `a` on red.
    fn frame(sequence: u32, cells: usize) -> String {
        let mut cell = ratatui::buffer::Cell::EMPTY;
        cell.set_char('a');
        cell.bg = Color::Rgb(255, 0, 0);
        message(
            &Answer::Frame {
                sequence,
                cells: vec![cell; cells],
            }
            .encode(),
        )
    }

    /// A provider that is the shell `script`.
    fn provider(script: &str) -> Remote {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        Remote::start(command).unwrap()
    }

    fn handshaken(script: &str) -> Remote {
        let mut remote = provider(script);
        remote.handshake(Instant::now() + Duration::from_secs(5));
        remote
    }

    fn paint(remote: &mut Remote, area: Rect) -> Buffer {
        let mut buffer = Buffer::empty(area);
        remote.paint(Duration::ZERO, area, None, &Mask::empty(area), &mut buffer);
        buffer
    }

    const ONE_CELL: Rect = Rect::new(0, 0, 1, 1);

    #[test]
    fn a_provider_that_answers_paints_through_the_pipe() {
        let script = format!(
            "printf '{}{}{}{}'; cat >/dev/null",
            hello(VERSION),
            theme(),
            frame(1, 1),
            frame(2, 1)
        );
        let mut remote = handshaken(&script);
        assert_eq!(remote.broken(), None);
        let shown = remote.shown().expect("a theme is shown");
        assert_eq!(
            (
                shown.name.as_str(),
                remote.frames_per_second(),
                remote.logo_size()
            ),
            ("fake", 15, (2, 1))
        );
        for _ in 0..2 {
            let buffer = paint(&mut remote, ONE_CELL);
            assert_eq!(
                (buffer[(0, 0)].symbol(), buffer[(0, 0)].bg),
                ("a", Color::Rgb(255, 0, 0))
            );
        }
        assert_eq!(remote.broken(), None);
    }

    #[test]
    fn a_stale_frame_is_dropped_and_a_wrong_size_breaks() {
        let script = format!(
            "printf '{}{}{}{}'; cat >/dev/null",
            hello(VERSION),
            theme(),
            frame(0, 1),
            frame(1, 1)
        );
        let mut remote = handshaken(&script);
        paint(&mut remote, Rect::new(0, 0, 2, 1));
        assert_eq!(remote.broken(), Some("a frame of 1 cells for 2 by 1"));
        assert!(remote.shown().is_none());
    }

    #[test]
    fn another_version_breaks_the_handshake() {
        let mut remote = handshaken(&format!(
            "printf '{}{}'; cat >/dev/null",
            hello(VERSION + 1),
            theme()
        ));
        assert_eq!(
            remote.broken(),
            Some(format!("it speaks version {}, home {VERSION}", VERSION + 1).as_str())
        );
        assert!(remote.shown().is_none());
        assert_eq!(
            paint(&mut remote, ONE_CELL),
            Buffer::empty(ONE_CELL),
            "a broken remote paints nothing"
        );
    }

    #[test]
    fn a_silent_provider_breaks_the_handshake_by_its_deadline() {
        let mut remote = provider("cat >/dev/null");
        let started = Instant::now();
        remote.handshake(started + Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(remote.broken(), Some("it did not answer in time"));
    }

    #[test]
    fn a_provider_that_ends_or_babbles_is_broken() {
        assert_eq!(handshaken("exit 0").broken(), Some("it ended"));
        assert_eq!(
            handshaken(&format!("printf '{}'", message(&[42]))).broken(),
            Some("answer tag 42")
        );
        let missing = Remote::start(Command::new("/nonexistent/provider"));
        assert!(missing.err().unwrap().starts_with("cannot start"));
    }

    #[test]
    fn late_frames_cost_a_short_wait_each_and_break_after_a_few() {
        let mut remote = handshaken(&format!(
            "printf '{}{}'; cat >/dev/null",
            hello(VERSION),
            theme()
        ));
        for missed in 1..=MISSES {
            let started = Instant::now();
            assert_eq!(paint(&mut remote, ONE_CELL), Buffer::empty(ONE_CELL));
            // A wait of about FRAME_WAIT, the last one plus killing the program: short, never
            // blocking, with room for a loaded machine.
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "{:?}",
                started.elapsed()
            );
            assert_eq!(remote.broken().is_some(), missed == MISSES);
        }
        assert_eq!(
            remote.broken(),
            Some(format!("{MISSES} frames late by {FRAME_WAIT:?}").as_str())
        );
    }

    #[test]
    fn a_provider_that_stops_reading_never_blocks_home() {
        // It answers the handshake, then neither reads nor answers: the writes pile up in the
        // writer thread, not in home.
        let mut remote = handshaken(&format!("printf '{}{}'; sleep 30", hello(VERSION), theme()));
        let started = Instant::now();
        let event = MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
        };
        for _ in 0..20_000 {
            remote.mouse(event);
        }
        paint(&mut remote, Rect::new(0, 0, 200, 60));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }
}
