//! Seam 4: an engine may frame incoming messages its own way (`receive_message`). Agents whose
//! engine frames nothing, or whose engine is not registered in this core, get the default
//! envelope, submitted. It may also deliver a message itself, or have core hold it
//! (`deliver_message`).

mod common;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Harness, agent, cwd_of, report_ready, typed, wait_for};
use tx_core::{
    AgentId, CoreError, CreateOptions, Delivery, EngineError, EngineKind, EnvelopeSender,
    IncomingMessage, Input, LaunchOptions, LaunchPlan, LaunchRequest, LlmEngine, SendOptions,
    Sender, TxCore, WaitingOn,
};

/// Frames a message its own way, and answers for the first ones what its script says.
#[derive(Clone, Default)]
struct Shout {
    script: Arc<Mutex<VecDeque<Delivery>>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// What the engine was told about a message.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    id: String,
    session: String,
    text: String,
    screen: String,
}

impl Shout {
    fn answering(script: impl IntoIterator<Item = Delivery>) -> Self {
        Self {
            script: Arc::new(Mutex::new(script.into_iter().collect())),
            ..Self::default()
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

impl LlmEngine for Shout {
    /// Any hook says that a shell command runs.
    fn on_hook(&self, _: &tx_core::Agent, _: &tx_core::LlmEngineHook) -> tx_core::LlmEngineChange {
        tx_core::LlmEngineChange::waiting(Some(WaitingOn {
            operator: false,
            shells: 1,
            subagents: 0,
        }))
    }

    /// Codex: the harness's stub holds Claude.
    fn kind(&self) -> EngineKind {
        EngineKind::CODEX
    }

    fn ext_key(&self) -> &'static str {
        "shout"
    }

    fn configure(
        &self,
        _: &tx_core::Agent,
        options: &serde_json::Value,
    ) -> Result<serde_json::Value, EngineError> {
        Ok(options.clone())
    }

    fn start(&self, _: &LaunchRequest<'_>, _: &str) -> Result<LaunchPlan, EngineError> {
        Ok(LaunchPlan::new("sh").args([
            "-c",
            "env > env.txt.tmp && mv env.txt.tmp env.txt; cat > input.txt",
        ]))
    }

    fn resume(&self, request: &LaunchRequest<'_>) -> Result<LaunchPlan, EngineError> {
        self.start(request, "")
    }

    fn fork(
        &self,
        request: &LaunchRequest<'_>,
        _: &tx_core::Agent,
        _: &str,
    ) -> Result<LaunchPlan, EngineError> {
        self.start(request, "")
    }

    fn receive_message(&self, sender: &EnvelopeSender<'_>, text: &str) -> Input {
        let from = match sender {
            EnvelopeSender::User { via } => via.unwrap_or("USER"),
            EnvelopeSender::Agent { name } => name,
        };
        Input::line(format!("[{from}] {}", text.to_uppercase()))
    }

    fn deliver_message(&self, message: &IncomingMessage<'_>) -> Delivery {
        self.seen.lock().unwrap().push(Seen {
            id: message.id.to_owned(),
            session: message.session.name.clone(),
            text: message.text.to_owned(),
            screen: message.screen.to_owned(),
        });
        let scripted = self.script.lock().unwrap().pop_front();
        scripted
            .unwrap_or_else(|| Delivery::Type(self.receive_message(&message.sender, message.text)))
    }
}

/// A running agent of `engine`, and the directory it runs in.
fn shouter(h: &Harness, core: &mut TxCore, engine: &Shout) -> (AgentId, PathBuf) {
    core.register_engine(Box::new(engine.clone())).unwrap();
    let id = core
        .create_agent(CreateOptions::new(
            "shouter",
            h.repository("s"),
            LaunchOptions::agent(EngineKind::CODEX).initial_prompt("go"),
        ))
        .unwrap();
    let cwd = cwd_of(core, &id);
    assert!(wait_for(Duration::from_secs(5), || cwd
        .join("env.txt")
        .exists()));
    (id, cwd)
}

fn from_peer() -> SendOptions {
    SendOptions::from(Sender::RemoteAgent {
        name: "peer".into(),
    })
}

fn messages_logged(h: &Harness) -> usize {
    h.log_lines()
        .iter()
        .filter(|line| line["type"] == "message-sent")
        .count()
}

#[test]
fn the_recipients_engine_frames_the_message() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    core.register_engine(Box::new(Shout::default())).unwrap();
    let shouter = core
        .create_agent(CreateOptions::new(
            "shouter",
            h.repository("s"),
            LaunchOptions::agent(EngineKind::CODEX).initial_prompt("start"),
        ))
        .unwrap();
    let cwd = cwd_of(&core, &shouter);
    let plain = core
        .create_agent(agent("plain", &h.repository("p")))
        .unwrap();
    let plain_dir = cwd_of(&core, &plain);
    let stub = core
        .create_agent(agent("stubbed", &h.repository("a")))
        .unwrap();
    let stub_dir = cwd_of(&core, &stub);
    for dir in [&cwd, &plain_dir, &stub_dir] {
        assert!(wait_for(Duration::from_secs(5), || dir
            .join("env.txt")
            .exists()));
    }
    // `Shout` wires no hooks: only the stub's agents report.
    for id in [&plain, &stub] {
        report_ready(&core, id);
    }
    core.send_message(&shouter, "hello", SendOptions::default())
        .unwrap();
    core.send_message(
        &shouter,
        "from plain",
        SendOptions::from_agent(plain.clone()),
    )
    .unwrap();
    core.send_message(&plain, "hi", SendOptions::from_agent(shouter.clone()))
        .unwrap();
    core.send_message(
        &shouter,
        "from notes",
        SendOptions::from(Sender::User {
            via: Some("notes".into()),
        }),
    )
    .unwrap();
    core.send_message(&stub, "hi", SendOptions::default())
        .unwrap();
    assert!(wait_for(Duration::from_secs(5), || typed(&cwd)
        .lines()
        .count()
        == 3));
    assert_eq!(
        typed(&cwd),
        "[USER] HELLO\n[plain] FROM PLAIN\n[notes] FROM NOTES\n"
    );
    assert!(wait_for(Duration::from_secs(5), || !typed(&plain_dir).is_empty()));
    assert_eq!(
        typed(&plain_dir),
        "<from-agent session=\"shouter\">hi</from-agent>\n"
    );
    assert!(wait_for(Duration::from_secs(5), || !typed(&stub_dir).is_empty()));
    assert_eq!(
        typed(&stub_dir),
        "<from-user>hi</from-user>\n",
        "the stub keeps the default"
    );

    // A core without the engine registered falls back to the default envelope.
    let other = h.open();
    other
        .send_message(&shouter, "fallback", SendOptions::default())
        .unwrap();
    assert!(wait_for(Duration::from_secs(5), || typed(&cwd)
        .lines()
        .count()
        == 4));
    assert!(
        typed(&cwd).ends_with("<from-user>fallback</from-user>\n"),
        "{}",
        typed(&cwd)
    );
}

#[test]
fn an_engine_that_wires_no_hooks_gets_its_message_at_once() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    let (id, cwd) = shouter(&h, &mut core, &Shout::default());

    core.send_message(&id, "hello", SendOptions::default())
        .unwrap();
    assert!(wait_for(Duration::from_secs(5), || typed(&cwd) == "[USER] HELLO\n"));
}

#[test]
fn an_engine_that_delivers_a_message_itself_leaves_nothing_to_type() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    let engine = Shout::answering([Delivery::Delivered]);
    let (id, cwd) = shouter(&h, &mut core, &engine);

    let receipt = core.send_message(&id, "itself", from_peer()).unwrap();
    assert_eq!(receipt.recipient, id);
    assert_eq!(messages_logged(&h), 1);
    core.send_message(&id, "typed", from_peer()).unwrap();
    assert!(wait_for(Duration::from_secs(5), || typed(&cwd) == "[peer] TYPED\n"));
}

#[test]
fn a_held_message_is_offered_again_until_the_engine_takes_it() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    let engine = Shout::answering([Delivery::hold("a draft"), Delivery::hold("a draft")]);
    let (id, cwd) = shouter(&h, &mut core, &engine);
    h.tmux_ok(&["send-keys", "-t", "=shouter:", "-l", "on screen"]);
    assert!(wait_for(Duration::from_secs(5), || h
        .pane_text("=shouter:")
        .contains("on screen")));
    h.tmux_ok(&["send-keys", "-t", "=shouter:", "Enter"]);

    core.send_message(&id, "hello", from_peer()).unwrap();
    assert!(wait_for(Duration::from_secs(5), || typed(&cwd)
        == "on screen\n[peer] HELLO\n"));
    let seen = engine.seen();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|message| message.id == seen[0].id));
    assert_eq!(seen[0].session, "shouter");
    assert_eq!(seen[0].text, "hello");
    assert!(seen[0].screen.contains("on screen"), "{seen:?}");

    core.send_message(&id, "again", from_peer()).unwrap();
    assert_ne!(engine.seen()[3].id, seen[0].id);
}

#[test]
fn messages_held_for_one_agent_arrive_in_the_order_they_were_sent() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    let engine = Shout::answering(vec![Delivery::hold("a draft"); 6]);
    let (id, cwd) = shouter(&h, &mut core, &engine);

    std::thread::scope(|scope| {
        for text in ["one", "two", "three"] {
            let (h, id, engine) = (&h, &id, &engine);
            scope.spawn(move || {
                let mut core = h.open();
                core.register_engine(Box::new(engine.clone())).unwrap();
                core.send_message(id, text, from_peer()).unwrap();
            });
            std::thread::sleep(Duration::from_millis(150));
        }
    });
    assert!(wait_for(Duration::from_secs(5), || typed(&cwd)
        == "[peer] ONE\n[peer] TWO\n[peer] THREE\n"));
}

#[test]
fn a_message_held_past_the_time_limit_is_reported_not_delivered() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    let engine = Shout::answering(vec![Delivery::hold("a draft"); 100]);
    let (id, cwd) = shouter(&h, &mut core, &engine);

    for wait in [Duration::ZERO, Duration::from_millis(300)] {
        let error = core
            .send_message(&id, "never", from_peer().hold_wait(wait))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("the message to session {id} was not delivered: a draft")
        );
    }
    assert_eq!(typed(&cwd), "");
    assert_eq!(messages_logged(&h), 0);
}

#[test]
fn the_sender_is_told_what_the_engine_says_and_nothing_is_tried_twice() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    let engine = Shout::answering([
        Delivery::unknown("no sign of it"),
        Delivery::NotDelivered {
            reason: "its inbox is full".into(),
        },
    ]);
    let (id, cwd) = shouter(&h, &mut core, &engine);

    assert!(matches!(
        core.send_message(&id, "one", from_peer()).unwrap_err(),
        CoreError::DeliveryUnknown { reason, .. } if reason == "no sign of it"
    ));
    assert!(matches!(
        core.send_message(&id, "two", from_peer()).unwrap_err(),
        CoreError::NotDelivered { reason, .. } if reason == "its inbox is full"
    ));
    assert_eq!(engine.seen().len(), 2);
    assert_eq!(typed(&cwd), "");
    assert_eq!(messages_logged(&h), 0);
}

#[test]
fn only_a_message_to_type_waits_for_the_recipients_shell_command() {
    require_tmux!();
    let h = Harness::new();
    let mut core = h.open_with_engine();
    let engine = Shout::answering([Delivery::Delivered]);
    let (id, cwd) = shouter(&h, &mut core, &engine);
    report_ready(&core, &id);
    assert!(core.get_agent(&id).unwrap().has_running_shell());

    let limit = Duration::from_secs(1);
    let took = |text| {
        let sent_at = Instant::now();
        core.send_message(&id, text, from_peer().shell_wait(Some(limit)))
            .unwrap();
        sent_at.elapsed()
    };
    assert!(took("itself") < limit);
    assert!(took("typed") >= limit);
    assert!(wait_for(Duration::from_secs(5), || typed(&cwd) == "[peer] TYPED\n"));
}
