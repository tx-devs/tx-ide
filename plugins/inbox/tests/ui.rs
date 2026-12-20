//! The message viewer drawn on a `TestBackend` (a text snapshot) and its keys.

use std::path::Path;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tx_client::show::Show;
use tx_inbox::focus::{self, Focus};
use tx_inbox::store::{Inbox, Kind, Post, Priority, Source, Status};
use tx_inbox::ui::{Action, App, Filter, Pane, render};

const NOW: f64 = 1_000_000.0;

fn post(agent: &str, kind: Kind, summary: &str) -> Post {
    Post {
        agent: agent.to_owned(),
        agent_id: None,
        kind,
        summary: summary.to_owned(),
        title: None,
        prompt: None,

        artifacts: Vec::new(),
        priority: Priority::Normal,
        meta: None,
        source: Source::Post,
    }
}

fn inbox() -> Inbox {
    let mut inbox = Inbox::default();
    let mut done = post("beta", Kind::Done, "Migrated the schema; all tests pass.");
    done.artifacts = vec!["5f58ae68".to_owned()];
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
    let app = App::new(&inbox(), NOW, Pane::Both);
    check_snapshot("ui-populated-100x16.txt", &draw(&app, 100, 16));
}

#[test]
fn empty_snapshot() {
    let app = App::new(&Inbox::default(), NOW, Pane::Both);
    check_snapshot("ui-empty-60x6.txt", &draw(&app, 60, 6));
}

#[test]
fn keys_become_actions() {
    let mut app = App::new(&inbox(), NOW, Pane::Both);
    app.handle_key(key(KeyCode::Char('F')));
    assert_eq!(app.filter, Filter::AllOpen);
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
    assert_eq!(
        app.action.take(),
        Some(Action::OpenArtifact("5f58ae68".to_owned())),
        "its own artifact, by artifact id"
    );
    for (code, expected) in [
        ('d', Action::Dismiss(beta.clone())),
        ('s', Action::Snooze(beta.clone())),
        (
            'f',
            Action::ShowAgent {
                id: beta.clone(),
                show: Show::Focus,
            },
        ),
        (
            'g',
            Action::ShowAgent {
                id: beta.clone(),
                show: Show::Focus,
            },
        ),
        (
            'a',
            Action::ShowAgent {
                id: beta.clone(),
                show: Show::AttachTo,
            },
        ),
        (
            'p',
            Action::ShowAgent {
                id: beta.clone(),
                show: Show::Popup,
            },
        ),
        ('A', Action::Artifacts(beta.clone())),
    ] {
        app.handle_key(key(KeyCode::Char(code)));
        assert_eq!(app.action.take(), Some(expected), "key {code}");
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
    let mut app = App::new(&inbox, NOW, Pane::Both);
    app.handle_key(key(KeyCode::Char('F')));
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
    let mut app = App::new(&inbox(), NOW, Pane::Both);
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

#[test]
fn the_list_shows_what_needs_you_and_finished_work_until_shift_f_shows_all_open() {
    let mut app = App::new(&inbox(), NOW, Pane::Both);
    assert_eq!(app.filter, Filter::NeedsYou);
    let agents =
        |app: &App| -> Vec<String> { app.items.iter().map(|item| item.agent.clone()).collect() };
    assert_eq!(
        agents(&app),
        ["alpha", "beta"],
        "waiting and done; the fyi waits behind F"
    );
    let screen = draw(&app, 100, 16);
    assert!(
        screen.contains("needs you · 2 of 3 open · 2 new  (F: all open)"),
        "{screen}"
    );
    app.handle_key(key(KeyCode::Char('F')));
    assert_eq!(agents(&app), ["alpha", "gamma", "beta"]);
    check_snapshot("ui-all-open-100x16.txt", &draw(&app, 100, 16));
    // The selection stays on its item across the toggle.
    app.handle_key(key(KeyCode::Char('j')));
    app.handle_key(key(KeyCode::Char('j')));
    app.handle_key(key(KeyCode::Char('F')));
    assert_eq!(app.selected_item().unwrap().agent, "beta");

    let mut quiet = Inbox::default();
    quiet.upsert(post("gamma", Kind::Fyi, "Docs rebuilt."), NOW);
    quiet.upsert(post("delta", Kind::Answer, "#3: 30s."), NOW);
    let app = App::new(&quiet, NOW, Pane::Both);
    assert!(app.items.is_empty(), "fyi and answers wait behind F");
    let screen = draw(&app, 80, 8);
    assert!(
        screen.contains("Nothing needs you. F shows all open items."),
        "{screen}"
    );
}

#[test]
fn list_and_detail_panes_draw_one_box_each_at_full_width() {
    let inbox = inbox();
    let list = App::new(&inbox, NOW, Pane::List);
    let screen = draw(&list, 100, 16);
    check_snapshot("ui-list-pane-100x16.txt", &screen);
    assert!(!screen.contains(" Detail "), "{screen}");

    let mut detail = App::new(&inbox, NOW, Pane::Detail);
    let screen = draw(&detail, 100, 16);
    assert!(
        screen.contains("No item selected in the list pane."),
        "{screen}"
    );
    let alpha = list.selected_item().unwrap().id.clone();
    detail.follow(Some(&alpha));
    let screen = draw(&detail, 100, 16);
    check_snapshot("ui-detail-pane-100x16.txt", &screen);
    assert!(!screen.contains(" Items "), "{screen}");
    assert!(screen.contains("j/k scroll  PgUp/PgDn page"), "{screen}");
    // j/k scroll the detail instead of moving; list-only actions and the filter do nothing here.
    for code in ['j', 'j', 'k', 'd', 'r', 'F'] {
        detail.handle_key(key(KeyCode::Char(code)));
    }
    detail.handle_key(key(KeyCode::PageDown));
    assert_eq!(detail.detail_scroll, 11);
    assert_eq!((detail.action.take(), detail.input.clone()), (None, None));
    // Navigation keys f/a/p/A/o work in detail mode on the followed item.
    for (code, expected) in [
        (
            'f',
            Action::ShowAgent {
                id: alpha.clone(),
                show: Show::Focus,
            },
        ),
        (
            'a',
            Action::ShowAgent {
                id: alpha.clone(),
                show: Show::AttachTo,
            },
        ),
        (
            'p',
            Action::ShowAgent {
                id: alpha.clone(),
                show: Show::Popup,
            },
        ),
        ('A', Action::Artifacts(alpha.clone())),
    ] {
        detail.handle_key(key(KeyCode::Char(code)));
        assert_eq!(detail.action.take(), Some(expected), "detail key {code}");
    }
    detail.handle_key(key(KeyCode::Char('o')));
    assert_eq!(detail.action.take(), None);
    assert_eq!(detail.notice.as_deref(), Some("no artifact on this item"));
    detail.handle_key(key(KeyCode::PageUp));
    detail.handle_key(key(KeyCode::PageUp));
    assert_eq!(detail.detail_scroll, 0);
    detail.follow(None);
    assert!(detail.items.is_empty());
}

#[test]
fn navigation_keys_work_in_list_pane() {
    let inbox = inbox();
    let mut list = App::new(&inbox, NOW, Pane::List);
    list.handle_key(key(KeyCode::Char('j')));
    let beta = list.selected_item().unwrap().id.clone();
    assert_eq!(list.selected_item().unwrap().agent, "beta");
    for (code, expected) in [
        (
            'f',
            Action::ShowAgent {
                id: beta.clone(),
                show: Show::Focus,
            },
        ),
        (
            'a',
            Action::ShowAgent {
                id: beta.clone(),
                show: Show::AttachTo,
            },
        ),
        (
            'p',
            Action::ShowAgent {
                id: beta.clone(),
                show: Show::Popup,
            },
        ),
        ('A', Action::Artifacts(beta.clone())),
        ('o', Action::OpenArtifact("5f58ae68".to_owned())),
    ] {
        list.handle_key(key(KeyCode::Char(code)));
        assert_eq!(list.action.take(), Some(expected), "list key {code}");
    }
}

#[test]
fn the_detail_pane_follows_the_list_panes_focus_file() {
    let directory = std::env::temp_dir().join(format!("tx-inbox-follow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let inbox = inbox();
    let mut list = App::new(&inbox, NOW, Pane::List);
    list.handle_key(key(KeyCode::Char('F')));
    let mut detail = App::new(&inbox, NOW, Pane::Detail);
    for _ in 0..3 {
        let selected = list.selected_item().map(|item| item.id.clone());
        focus::write(
            &directory,
            &Focus {
                item_id: selected.clone(),
                updated_at: NOW,
            },
        )
        .unwrap();
        let focused = focus::read(&directory).unwrap().unwrap().item_id;
        detail.follow(focused.as_deref());
        assert_eq!(detail.selected_item().map(|item| item.id.clone()), selected);
        detail.detail_scroll = 3;
        list.handle_key(key(KeyCode::Char('j')));
    }
    // A new item keeps the scroll; a new focus scrolls back to the top.
    let current = detail.followed.clone();
    detail.follow(current.as_deref());
    assert_eq!(detail.detail_scroll, 3);
    detail.follow(None);
    assert_eq!(detail.detail_scroll, 0);
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn brackets_resize_the_split_in_steps_within_bounds() {
    let mut app = App::new(&inbox(), NOW, Pane::Both);
    assert_eq!(app.split_percent, 55);
    app.handle_key(key(KeyCode::Char(']')));
    assert_eq!(app.split_percent, 60);
    for _ in 0..10 {
        app.handle_key(key(KeyCode::Char(']')));
    }
    assert_eq!(app.split_percent, 80);
    for _ in 0..20 {
        app.handle_key(key(KeyCode::Char('[')));
    }
    assert_eq!(app.split_percent, 20);
    let screen = draw(&app, 100, 16);
    let border = screen.lines().nth(1).unwrap();
    assert_eq!(
        border.chars().position(|character| character == '┐'),
        Some(19),
        "{screen}"
    );
    // Only the split view has a split.
    let mut list = App::new(&inbox(), NOW, Pane::List);
    list.handle_key(key(KeyCode::Char(']')));
    assert_eq!(list.split_percent, 55);
}

#[test]
fn the_calm_palette_no_solid_blocks_accent_selection_sky_agents_rose_urgent() {
    use ratatui::style::Color;
    use tx_client::palette::calm;
    let mut app = App::new(&inbox(), NOW, Pane::Both);
    app.handle_key(key(KeyCode::Char('F')));
    let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
    terminal.draw(|frame| render(&app, frame)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    for cell in buffer.content() {
        assert_eq!(cell.bg, Color::Reset, "no solid blocks: {cell:?}");
    }
    let text = draw(&app, 100, 16);
    let find = |needle: &str| -> (u16, u16) {
        let (row, line) = text
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle}: {text}"));
        let column = line[..line.find(needle).unwrap()].chars().count();
        (column as u16, row as u16)
    };
    assert!(
        !text.contains('●') && !text.contains('○'),
        "no status dots: {text}"
    );
    let (x, y) = find("▸");
    assert_eq!(buffer[(x, y)].fg, calm::ACCENT, "the selection");
    let (x, y) = find("alpha  1m");
    assert_eq!(buffer[(x, y)].fg, calm::SKY, "sender first in sky blue");
    assert_eq!(buffer[(x + 7, y)].fg, calm::MUTED, "the age");
    let (x, y) = find("waiting urgent");
    assert_eq!(buffer[(x, y)].fg, calm::AMBER, "needs a reply");
    assert_eq!(buffer[(x + 8, y)].fg, calm::ROSE, "urgent");
    let (x, y) = find("beta  10m  [1 artifact]");
    assert_eq!(buffer[(x, y)].fg, calm::SKY, "beta sender");
    assert_eq!(
        buffer[(x + 11, y)].fg,
        calm::ACCENT,
        "artifact badge in terracotta accent"
    );
    assert!(
        !text.contains("beta  10m  done"),
        "done label removed from list rows: {text}"
    );
    let (x, y) = find("┌ Items");
    assert_eq!(buffer[(x, y)].fg, calm::RULE, "muted rules");
}

#[test]
fn the_list_shows_title_and_attachment_count_and_the_detail_the_whole_message() {
    use tx_inbox::artifacts::ArtifactRef;
    let mut inbox = Inbox::default();
    let mut long = post(
        "rate-limiter",
        Kind::Done,
        "Implemented token-bucket rate limiting for the public API with per-key quotas.\n\nAll 42 \
         tests pass; the plan is in artifact 0036d582 and the diff is ready for review.",
    );
    long.prompt = Some(
        "Add per-key token-bucket rate limiting for the public API and run the full test suite."
            .to_owned(),
    );
    long.artifacts = vec!["5f58ae68".to_owned()];
    let id = inbox.upsert(long, NOW - 5.0);
    let mut app = App::new(&inbox, NOW, Pane::List);
    app.agent_tags.insert(
        "rate-limiter".to_owned(),
        vec!["backend".to_owned(), "api".to_owned()],
    );
    // The store knows the mentioned plan, not the attached diff: both count, once each.
    app.artifacts.insert(
        id.clone(),
        vec![ArtifactRef {
            id: "0036d582-f45b-456f-99da-f8ac859e7d17".to_owned(),
            title: Some("PR 3 plan".to_owned()),
        }],
    );
    let screen = draw(&app, 60, 16);
    check_snapshot("ui-card-60x16.txt", &screen);
    assert!(
        screen.contains("▸ rate-limiter [backend, api]  just now  [2 artifacts]"),
        "{screen}"
    );
    assert!(
        !screen.contains("  done"),
        "done badge is not shown in the list: {screen}"
    );
    assert!(
        !screen.contains("You >"),
        "prompt is not shown in the list: {screen}"
    );
    assert!(
        screen.contains("Implemented token-bucket rate limiting"),
        "the title: {screen}"
    );
    assert!(
        !screen.contains("All 42 tests pass"),
        "the body is the detail's: {screen}"
    );
    assert!(
        !screen.contains("PR 3 plan"),
        "attachment details are the detail's: {screen}"
    );
    // `o` opens the first attachment: the store-known one first.
    app.handle_key(key(KeyCode::Char('o')));
    assert_eq!(
        app.action.take(),
        Some(Action::OpenArtifact(
            "0036d582-f45b-456f-99da-f8ac859e7d17".to_owned()
        ))
    );
    app.pane = Pane::Detail;
    app.follow(Some(&id));
    let detail = draw(&app, 80, 24);
    check_snapshot("ui-detail-structured-80x24.txt", &detail);
    let rows: Vec<&str> = detail.lines().collect();
    let at = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle}: {detail}"))
    };
    assert!(
        at("│Implemented token-bucket rate limiting for the public API")
            < at("rate-limiter [backend, api] · done")
    );
    assert!(at("rate-limiter [backend, api] · done") < at("Artifacts (2):"));
    assert!(at("Artifacts (2):") < at("  • 0036d582  PR 3 plan  [o to open]"));
    assert!(at("  • 0036d582  PR 3 plan  [o to open]") < at("  • 5f58ae68  [o to open]"));
    assert!(
        at("  • 5f58ae68  [o to open]")
            < at("You > Add per-key token-bucket rate limiting for the public API")
    );
    assert!(
        at("You > Add per-key token-bucket rate limiting for the public API")
            < at("All 42 tests pass"),
        "prompt appears right above the full reply"
    );
}

#[test]
fn list_shows_kind_badges_only_for_actionable_kinds() {
    let mut inbox = Inbox::default();
    inbox.upsert(post("a-wait", Kind::Waiting, "Wait."), NOW - 10.0);
    inbox.upsert(post("b-block", Kind::Blocked, "Block."), NOW - 20.0);
    inbox.upsert(post("c-decide", Kind::Decision, "Decide."), NOW - 30.0);
    inbox.upsert(post("d-ask", Kind::DispatchQuestion, "Ask."), NOW - 40.0);
    inbox.upsert(post("e-done", Kind::Done, "Done."), NOW - 50.0);
    inbox.upsert(post("f-fyi", Kind::Fyi, "Fyi."), NOW - 60.0);
    let mut app = App::new(&inbox, NOW, Pane::List);
    app.handle_key(key(KeyCode::Char('F')));
    let screen = draw(&app, 80, 24);
    assert!(screen.contains("a-wait  just now  waiting"), "{screen}");
    assert!(screen.contains("b-block  just now  blocked"), "{screen}");
    assert!(screen.contains("c-decide  just now  decision"), "{screen}");
    assert!(screen.contains("d-ask  just now  question"), "{screen}");
    assert!(screen.contains("e-done  just now "), "{screen}");
    assert!(screen.contains("f-fyi  1m "), "{screen}");
    assert!(!screen.contains("  done"), "{screen}");
    assert!(!screen.contains("  fyi"), "{screen}");
}

#[test]
fn titles_wrap_in_full_without_ellipsis_in_list_and_detail() {
    let mut inbox = Inbox::default();
    let mut item = post("worker", Kind::Done, "Full details in the body.");
    item.title = Some(
        "Implemented per-key token-bucket rate limiting across all public endpoints".to_owned(),
    );
    let id = inbox.upsert(item, NOW - 5.0);

    // Narrow list pane: title wraps across 3+ lines without clipping or '…'.
    let mut app = App::new(&inbox, NOW, Pane::List);
    let list_screen = draw(&app, 32, 12);
    assert!(!list_screen.contains('…'), "{list_screen}");
    for word in [
        "Implemented",
        "token-bucket",
        "limiting",
        "public",
        "endpoints",
    ] {
        assert!(list_screen.contains(word), "{word}: {list_screen}");
    }

    // Narrow detail pane: title wraps cleanly in full without '…'.
    app.pane = Pane::Detail;
    app.follow(Some(&id));
    let detail_screen = draw(&app, 32, 12);
    assert!(!detail_screen.contains('…'), "{detail_screen}");
    for word in [
        "Implemented",
        "token-bucket",
        "limiting",
        "public",
        "endpoints",
    ] {
        assert!(detail_screen.contains(word), "{word}: {detail_screen}");
    }
}
