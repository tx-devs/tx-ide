//! The message viewer drawn on a `TestBackend` (a text snapshot) and its keys.

use std::path::Path;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tx_inbox::store::{Inbox, Kind, Post, Priority, Source, Status};
use tx_inbox::ui::{Action, App, render};

const NOW: f64 = 1_000_000.0;

fn post(agent: &str, kind: Kind, summary: &str) -> Post {
    Post {
        agent: agent.to_owned(),
        agent_id: None,
        kind,
        summary: summary.to_owned(),
        artifact: None,
        priority: Priority::Normal,
        meta: None,
        source: Source::Post,
    }
}

fn inbox() -> Inbox {
    let mut inbox = Inbox::default();
    let mut done = post("beta", Kind::Done, "Migrated the schema; all tests pass.");
    done.artifact = Some("5f58ae68".to_owned());
    inbox.upsert(done, NOW - 600.0);
    let first = inbox.upsert(
        post("alpha", Kind::Waiting, "Looking at the retry module."),
        NOW - 300.0,
    );
    let mut urgent = post(
        "alpha",
        Kind::Waiting,
        "Run the migration on prod? Approve or deny.",
    );
    urgent.priority = Priority::Urgent;
    inbox.upsert(urgent, NOW - 60.0);
    let seen = inbox.upsert(post("gamma", Kind::Fyi, "Docs rebuilt."), NOW - 120.0);
    let index = inbox.find(&seen).unwrap();
    inbox.set_status(index, Status::Seen, NOW - 90.0, None);
    assert!(inbox.find(&first).is_ok());
    inbox
}

fn draw(app: &App, columns: u16, rows: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
    terminal.draw(|frame| render(app, frame)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..rows)
        .map(|row| {
            let line: String = (0..columns)
                .map(|column| buffer[(column, row)].symbol().to_owned())
                .collect();
            format!("{}\n", line.trim_end())
        })
        .collect()
}

fn check_snapshot(name: &str, text: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, text).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("{}: {error} (UPDATE_SNAPSHOTS=1 writes it)", path.display())
    });
    assert_eq!(
        text, expected,
        "snapshot {name} (UPDATE_SNAPSHOTS=1 rewrites it)"
    );
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn populated_snapshot() {
    let app = App::new(&inbox(), NOW);
    check_snapshot("ui-populated-100x16.txt", &draw(&app, 100, 16));
}

#[test]
fn empty_snapshot() {
    let app = App::new(&Inbox::default(), NOW);
    check_snapshot("ui-empty-60x6.txt", &draw(&app, 60, 6));
}

#[test]
fn keys_become_actions() {
    let mut app = App::new(&inbox(), NOW);
    assert_eq!(app.selected_item().unwrap().agent, "alpha");
    let alpha = app.selected_item().unwrap().id.clone();
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.action.take(), Some(Action::Seen(alpha.clone())));
    // the newer fyi lists above the older done
    app.handle_key(key(KeyCode::Char('j')));
    assert_eq!(app.selected_item().unwrap().agent, "gamma");
    app.handle_key(key(KeyCode::Char('o')));
    assert_eq!(app.action.take(), None);
    assert_eq!(app.notice.as_deref(), Some("no artifact on this item"));
    app.handle_key(key(KeyCode::Char('j')));
    app.handle_key(key(KeyCode::Char('j')));
    let beta = app.selected_item().unwrap().id.clone();
    assert_eq!(app.selected_item().unwrap().agent, "beta");
    app.handle_key(key(KeyCode::Char('o')));
    assert_eq!(app.action.take(), Some(Action::OpenArtifact(beta.clone())));
    for (code, expected) in [
        ('d', Action::Dismiss(beta.clone())),
        ('s', Action::Snooze(beta.clone())),
        ('g', Action::Goto(beta.clone())),
    ] {
        app.handle_key(key(KeyCode::Char(code)));
        assert_eq!(app.action.take(), Some(expected));
    }
    // r: a reply prompt; q inside it is text, Enter sends
    app.handle_key(key(KeyCode::Char('r')));
    for character in "ok q".chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
    assert!(!app.quit);
    let prompt = draw(&app, 100, 16);
    assert!(prompt.contains("reply to beta: ok q█"), "{prompt}");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        app.action.take(),
        Some(Action::Reply {
            id: beta,
            text: "ok q".to_owned()
        })
    );
    app.handle_key(key(KeyCode::Char('r')));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!((app.input.clone(), app.action.take()), (None, None));
    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.quit);
}

#[test]
fn refresh_keeps_the_selection_on_its_item() {
    let mut inbox = inbox();
    let mut app = App::new(&inbox, NOW);
    app.handle_key(key(KeyCode::Char('j')));
    app.handle_key(key(KeyCode::Char('j')));
    assert_eq!(app.selected_item().unwrap().agent, "beta");
    let mut urgent = post("delta", Kind::Blocked, "No credentials.");
    urgent.priority = Priority::Urgent;
    inbox.upsert(urgent, NOW);
    app.refresh(&inbox, NOW + 1.0);
    assert_eq!(app.items[0].agent, "delta");
    assert_eq!(app.selected_item().unwrap().agent, "beta");
}

#[test]
fn help_overlay_toggles_and_lists_every_binding() {
    let mut app = App::new(&inbox(), NOW);
    assert!(draw(&app, 100, 28).contains("? help"));
    app.handle_key(key(KeyCode::Char('?')));
    assert!(app.show_help);
    // While open, keys are swallowed: no action, no quit.
    app.handle_key(key(KeyCode::Char('d')));
    assert_eq!(app.action.take(), None);
    let screen = draw(&app, 100, 28);
    check_snapshot("ui-help-100x28.txt", &screen);
    for (_, bindings) in tx_inbox::ui::SHORTCUTS {
        for (keys, description) in bindings.iter() {
            assert!(screen.contains(keys), "{keys}: {screen}");
            assert!(screen.contains(description), "{description}: {screen}");
        }
    }
    for close in [KeyCode::Esc, KeyCode::Char('?'), KeyCode::Char('q')] {
        app.show_help = true;
        app.handle_key(key(close));
        assert!(!app.show_help);
    }
    assert!(!app.quit);
    // In the reply prompt `?` is text; F1 opens and closes the overlay.
    app.handle_key(key(KeyCode::Char('r')));
    app.handle_key(key(KeyCode::Char('?')));
    assert_eq!(app.input.as_deref(), Some("?"));
    app.handle_key(key(KeyCode::F(1)));
    assert!(app.show_help);
    app.handle_key(key(KeyCode::F(1)));
    assert!(!app.show_help);
    assert_eq!(app.input.as_deref(), Some("?"));
}
