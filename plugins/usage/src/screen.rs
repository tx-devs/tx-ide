//! The screen: one section per engine, one bar per limit window. It draws the cached readings at
//! once and asks every stale engine on its own thread, so a slow one (agy takes seconds) holds up
//! nothing; each section fills in as its engine answers. `r` asks again, `q` quits.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use tx_client::theme::{Role, active};

use crate::fetch;
use crate::model::{Cache, Engine, Meter, Outcome, Reading, stale};

const FRAME: Duration = Duration::from_millis(250);
const LABEL_WIDTH: usize = 22;
/// The bar of the window's elapsed time.
const TIME_BAR_WIDTH: usize = 10;
/// The time part: two spaces, the time bar, a space, `not started` (the longest text after it).
const TIME_WIDTH: usize = 2 + TIME_BAR_WIDTH + 1 + 11;
const KEYS: &str = "r refresh  q quit";

pub struct App {
    pub readings: BTreeMap<Engine, Reading>,
    pub asking: BTreeSet<Engine>,
    pub now: f64,
    cache: Cache,
    data_directory: PathBuf,
    sender: Sender<(Engine, Reading)>,
    receiver: Receiver<(Engine, Reading)>,
}

impl App {
    pub fn new(data_directory: PathBuf) -> Self {
        let cache = Cache::new(&data_directory);
        let (sender, receiver) = mpsc::channel();
        Self {
            readings: cache.load(),
            asking: BTreeSet::new(),
            now: tx_core::events::now(),
            cache,
            data_directory,
            sender,
            receiver,
        }
    }

    /// Starts a fetch for every stale engine not already being asked.
    pub fn ask(&mut self, forced: bool) {
        for engine in Engine::ALL {
            if self.asking.contains(&engine)
                || !stale(engine, self.readings.get(&engine), self.now, forced)
            {
                continue;
            }
            self.asking.insert(engine);
            let sender = self.sender.clone();
            let data_directory = self.data_directory.clone();
            std::thread::spawn(move || {
                let now = tx_core::events::now();
                let outcome = fetch::fetch(engine, now, &data_directory);
                let _ = sender.send((
                    engine,
                    Reading {
                        fetched_at: now,
                        outcome,
                    },
                ));
            });
        }
    }

    /// Takes in what the fetches answered, waiting up to `timeout` for the first.
    pub fn receive(&mut self, timeout: Duration) -> io::Result<()> {
        let Ok(first) = self.receiver.recv_timeout(timeout) else {
            return Ok(());
        };
        for (engine, reading) in std::iter::once(first).chain(self.receiver.try_iter()) {
            self.cache.store(engine, &reading)?;
            self.asking.remove(&engine);
            self.readings.insert(engine, reading);
        }
        Ok(())
    }
}

pub fn run(mut app: App) -> io::Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = (|| {
        loop {
            app.now = tx_core::events::now();
            app.ask(false);
            terminal.draw(|frame| render(&app, frame))?;
            if event::poll(FRAME)?
                && let Event::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
            {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('r') => app.ask(true),
                    _ => {}
                }
            }
            app.receive(Duration::ZERO)?;
        }
    })();
    ratatui::restore();
    result
}

fn style(role: Role) -> Style {
    active().style(role)
}

/// `2h 13m`, `5d 3h`, `45m`.
pub fn span(seconds: f64) -> String {
    let minutes = (seconds / 60.0).max(0.0) as i64;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, hours) => format!("{hours}h {minutes}m"),
        (days, hours) => format!("{days}d {hours}h"),
    }
}

/// `filled` of `width` cells in `role`, the rest as track.
fn bar(fraction: f64, width: usize, role: Role) -> [Span<'static>; 2] {
    let filled = (fraction.clamp(0.0, 1.0) * width as f64).round() as usize;
    [
        Span::styled("█".repeat(filled), style(role)),
        Span::styled("░".repeat(width - filled), style(Role::Rule)),
    ]
}

/// The label, the usage bar and its percent, then a small bar of how much of the window has
/// passed and the time left: usage ahead of the time bar is a pace that runs out early.
fn meter_line(meter: &Meter, now: f64, width: usize) -> Line<'static> {
    let usage_width = width
        .saturating_sub(2 + LABEL_WIDTH + 6 + TIME_WIDTH)
        .clamp(10, 40);
    let used = meter.used.clamp(0.0, 1.0);
    let role = match used {
        used if used >= 0.9 => Role::Failed,
        used if used >= 0.7 => Role::Signal,
        _ => Role::Accent,
    };
    let (elapsed, left) = match (meter.resets_at, meter.window) {
        (Some(at), Some(window)) => (1.0 - (at - now) / window, span(at - now)),
        (Some(at), None) => (0.0, span(at - now)),
        (None, _) => (0.0, "not started".to_owned()),
    };
    let mut spans = vec![Span::styled(
        format!("  {:<LABEL_WIDTH$}", meter.label),
        style(Role::Text),
    )];
    spans.extend(bar(used, usage_width, role));
    spans.push(Span::styled(format!(" {:>4.0}%  ", used * 100.0), style(role)));
    spans.extend(bar(elapsed, TIME_BAR_WIDTH, Role::Muted));
    spans.push(Span::styled(format!(" {left}"), style(Role::Muted)));
    Line::from(spans)
}

pub fn lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!(" {} ", tx_client::theme::MARK),
                style(Role::Accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled("usage", style(Role::Text).add_modifier(Modifier::BOLD)),
            Span::styled(format!("   {KEYS}"), style(Role::Muted)),
        ]),
        Line::default(),
    ];
    for engine in Engine::ALL {
        let reading = app.readings.get(&engine);
        let status = match (app.asking.contains(&engine), reading) {
            (true, _) => "asking…".to_owned(),
            (false, Some(reading)) if app.now - reading.fetched_at < 60.0 => {
                "updated just now".to_owned()
            }
            (false, Some(reading)) => format!("updated {} ago", span(app.now - reading.fetched_at)),
            (false, None) => String::new(),
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {:<LABEL_WIDTH$}", engine.name()),
                style(Role::Text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(status, style(Role::Muted)),
        ]));
        match reading.map(|reading| &reading.outcome) {
            None => {}
            Some(Outcome::Meters(meters)) if meters.is_empty() => {
                lines.push(Line::styled("  no limits reported", style(Role::Muted)));
            }
            Some(Outcome::Meters(meters)) => {
                lines.extend(meters.iter().map(|meter| meter_line(meter, app.now, width)));
            }
            Some(Outcome::NotUsed(reason)) => {
                lines.push(Line::styled(format!("  {reason}"), style(Role::Muted)));
            }
            Some(Outcome::Failed(reason)) => {
                lines.push(Line::styled(format!("  {reason}"), style(Role::Failed)));
            }
        }
        lines.push(Line::default());
    }
    lines
}

fn render(app: &App, frame: &mut Frame) {
    let area: Rect = frame.area();
    frame.render_widget(Paragraph::new(lines(app, area.width as usize)), area);
}
