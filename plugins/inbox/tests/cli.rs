//! `tx inbox` verbs against a real core in a temporary data directory (no agents, no tmux).

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tx_core::{CoreConfig, TxCore, Verb, VerbIo};

struct World {
    _directory: tempfile::TempDir,
    core: TxCore,
}

fn world() -> World {
    let directory = tempfile::Builder::new()
        .prefix("tx-inbox-")
        .tempdir_in("/tmp")
        .unwrap();
    let core = TxCore::open(CoreConfig::new(tx_core::Directories::under(
        directory.path().join("state"),
    )))
    .unwrap();
    World {
        _directory: directory,
        core,
    }
}

fn verb() -> Arc<dyn Verb> {
    tx_inbox::verbs::verbs()
        .into_iter()
        .find(|verb| verb.name() == "inbox")
        .unwrap()
}

/// `tx inbox <words>`: exit code, stdout, stderr.
fn inbox(world: &World, words: &[&str]) -> (i32, String, String) {
    let argv: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let code = verb()
        .run(
            &world.core,
            &mut VerbIo {
                stdin: &mut io::empty(),
                stdout: &mut stdout,
                stderr: &mut stderr,
            },
            &argv,
        )
        .unwrap();
    (
        code,
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

fn json(world: &World, words: &[&str]) -> Value {
    let (code, stdout, stderr) = inbox(world, words);
    assert_eq!(code, 0, "{stderr}");
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn post_ls_show_and_one_item_per_agent() {
    let world = world();
    let first = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "waiting",
            "--summary",
            "Which DB?",
            "--json",
        ],
    );
    assert_eq!(first["status"], "new");
    assert_eq!(first["priority"], "normal");
    let second = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "done",
            "--summary",
            "Migrated.",
            "--artifact",
            "abc123",
            "--json",
        ],
    );
    assert_eq!(first["id"], second["id"]);
    assert_eq!(second["history"][0]["summary"], "Which DB?");
    json(
        &world,
        &[
            "post",
            "--agent",
            "beta",
            "--kind",
            "blocked",
            "--summary",
            "No creds.",
            "--json",
        ],
    );

    let listing = json(&world, &["ls", "--json"]);
    let agents: Vec<&str> = listing
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["agent"].as_str().unwrap())
        .collect();
    assert_eq!(agents, ["beta", "alpha"], "blocked above done");

    let (code, text, _) = inbox(&world, &["ls"]);
    assert_eq!(code, 0);
    assert!(
        text.contains("\tdone\talpha\tMigrated.\tabc123\n"),
        "{text}"
    );

    let (code, detail, _) = inbox(&world, &["show", "alpha"]);
    assert_eq!(code, 0);
    assert!(detail.contains("artifact: abc123"), "{detail}");
    assert!(detail.contains("history:"), "{detail}");
    let shown = json(
        &world,
        &["show", &second["id"].as_str().unwrap()[..6], "--json"],
    );
    assert_eq!(shown["summary"], "Migrated.");
}

#[test]
fn dispatch_items_do_not_touch_agent_items() {
    let world = world();
    let state = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "waiting",
            "--summary",
            "q",
            "--json",
        ],
    );
    let ack = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "dispatch-ack",
            "--summary",
            "#7 → alpha",
            "--meta",
            r#"{"dispatch_id":7}"#,
            "--json",
        ],
    );
    let answer = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "answer",
            "--summary",
            "#7 answered",
            "--dispatch-id",
            "7",
            "--json",
        ],
    );
    assert_ne!(state["id"], ack["id"]);
    assert_eq!(ack["id"], answer["id"]);
    assert_eq!(answer["key"], "dispatch:7");
    let alpha = json(&world, &["show", state["id"].as_str().unwrap(), "--json"]);
    assert_eq!(alpha["summary"], "q");
    assert_eq!(alpha["kind"], "waiting");
}

#[test]
fn lifecycle_verbs() {
    let world = world();
    json(
        &world,
        &["post", "--agent", "alpha", "--summary", "fyi", "--json"],
    );
    let (code, line, _) = inbox(&world, &["mark-seen", "alpha"]);
    assert_eq!(code, 0);
    assert!(line.contains("\tseen\t"), "{line}");
    let (_, line, _) = inbox(&world, &["snooze", "alpha", "--minutes", "5"]);
    assert!(line.contains("\tsnoozed\t"), "{line}");
    let snoozed = json(&world, &["show", "alpha", "--json"]);
    assert!(snoozed["snooze_until"].as_f64().is_some());
    // not an agent: the reply is only kept
    let (code, out, err) = inbox(&world, &["reply", "alpha", "--", "thanks,", "noted"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "alpha: answered\n");
    assert_eq!(json(&world, &["ls", "--json"]), Value::Array(vec![]));
    let all = json(&world, &["ls", "--all", "--json"]);
    assert_eq!(
        all[0]["history"].as_array().unwrap().last().unwrap()["note"],
        "reply: thanks, noted"
    );

    json(
        &world,
        &["post", "--agent", "beta", "--summary", "second", "--json"],
    );
    let (_, next, _) = inbox(&world, &["next"]);
    assert!(next.contains("\tseen\t") && next.contains("beta"), "{next}");
    let (_, line, _) = inbox(&world, &["dismiss", "beta"]);
    assert!(line.contains("\tdismissed\t"), "{line}");
    assert_eq!(inbox(&world, &["next"]).1, "nothing needs you\n");
    assert_eq!(inbox(&world, &["bar"]).1, "\n");
}

#[test]
fn misuse_is_exit_2() {
    let world = world();
    for words in [
        &["post", "--agent", "a"][..],
        &["post", "--summary", "x", "--kind", "bogus"],
        &["reply", "a", "no-separator"],
        &["snooze", "a", "--minutes", "-1"],
        &["frobnicate"],
        &["ls", "--bogus"],
    ] {
        let (code, _, stderr) = inbox(&world, words);
        assert_eq!(code, 2, "{words:?}");
        assert!(stderr.starts_with("tx inbox: "), "{stderr}");
    }
    // outside an agent's session, post needs --agent
    if std::env::var(tx_core::core::SESSION_ID_ENV).is_err() {
        assert_eq!(inbox(&world, &["post", "--summary", "x"]).0, 2);
    }
    let argv = vec!["show".to_owned(), "nobody".to_owned()];
    let error = verb()
        .run(
            &world.core,
            &mut VerbIo {
                stdin: &mut io::empty(),
                stdout: &mut Vec::new(),
                stderr: &mut Vec::new(),
            },
            &argv,
        )
        .unwrap_err();
    assert_eq!(error.to_string(), r#"no inbox item "nobody""#);
}

/// Keeps what it is given and fails the write after `lines` writes: the reader went away.
struct Reader {
    seen: Arc<Mutex<String>>,
    writes: usize,
    lines: usize,
}

impl Write for Reader {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.seen
            .lock()
            .unwrap()
            .push_str(&String::from_utf8_lossy(buffer));
        self.writes += 1;
        if self.writes >= self.lines {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "gone"));
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn watch_streams_a_snapshot_then_changes() {
    let world = world();
    json(
        &world,
        &["post", "--agent", "alpha", "--summary", "first", "--json"],
    );
    let data = world.core.config().directories.data.clone();
    let poster = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let core = TxCore::open(CoreConfig::new(tx_core::Directories::under(
            data.parent().unwrap().to_path_buf(),
        )))
        .unwrap();
        let argv: Vec<String> = ["post", "--agent", "beta", "--summary", "second"]
            .iter()
            .map(|word| (*word).to_owned())
            .collect();
        verb()
            .run(
                &core,
                &mut VerbIo {
                    stdin: &mut io::empty(),
                    stdout: &mut Vec::new(),
                    stderr: &mut Vec::new(),
                },
                &argv,
            )
            .unwrap();
    });
    let seen = Arc::new(Mutex::new(String::new()));
    let mut reader = Reader {
        seen: seen.clone(),
        writes: 0,
        lines: 2,
    };
    let code = verb()
        .run(
            &world.core,
            &mut VerbIo {
                stdin: &mut io::empty(),
                stdout: &mut reader,
                stderr: &mut Vec::new(),
            },
            &["watch".to_owned(), "--json".to_owned()],
        )
        .unwrap();
    poster.join().unwrap();
    assert_eq!(code, 0);
    let seen = seen.lock().unwrap().clone();
    let lines: Vec<Value> = seen
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0]["event"], "snapshot");
    assert_eq!(lines[0]["items"][0]["agent"], "alpha");
    assert_eq!(lines[1]["event"], "upsert");
    assert_eq!(lines[1]["item"]["agent"], "beta");
}

#[test]
fn ui_refuses_an_unknown_pane() {
    let world = world();
    let (code, _, stderr) = inbox(&world, &["ui", "--pane", "sideways"]);
    assert_eq!(code, 2);
    assert!(
        stderr.contains("--pane is both, list or detail, got 'sideways'"),
        "{stderr}"
    );
    let (code, _, stderr) = inbox(&world, &["ui", "--pane"]);
    assert_eq!(code, 2);
    assert!(
        stderr.contains("tx inbox ui [--pane both|list|detail]"),
        "{stderr}"
    );
}

#[test]
fn post_takes_a_title_and_repeated_artifacts_and_old_items_still_read() {
    let world = world();
    let posted = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "done",
            "--title",
            "Retry policy shipped",
            "--prompt",
            "<from-user session=\"dispatch\">Make retries exponential.</from-user>",
            "--summary",
            "Exponential with jitter.\n\nAll 42 tests pass.",
            "--artifact",
            "5f58ae68",
            "--artifact",
            "0036d582",
            "--artifact",
            "5f58ae68",
            "--json",
        ],
    );
    assert_eq!(posted["title"], "Retry policy shipped");
    assert_eq!(posted["prompt"], "Make retries exponential.");
    assert_eq!(
        posted["artifact"], "5f58ae68",
        "the first, for single-artifact readers"
    );
    assert_eq!(
        posted["artifacts"],
        serde_json::json!(["5f58ae68", "0036d582", "5f58ae68"])
    );
    let (code, shown, _) = inbox(&world, &["show", "alpha"]);
    assert_eq!(code, 0);
    assert!(shown.contains("\nRetry policy shipped\n"), "{shown}");
    assert!(
        shown.contains("\nYou > Make retries exponential.\n"),
        "{shown}"
    );
    assert_eq!(shown.matches("artifact: ").count(), 2, "each once: {shown}");
    assert!(
        shown.contains("All 42 tests pass."),
        "the full message: {shown}"
    );

    // An item stored before titles, prompts and lists existed reads, its title derived.
    let item: tx_inbox::store::Item = serde_json::from_value(serde_json::json!({
        "id": "old", "key": "agent:beta", "agent": "beta", "kind": "done",
        "summary": "## Schema migrated\n\nAll good.", "artifact": "abc12345",
        "status": "new", "source": "post", "created_at": 1.0, "updated_at": 1.0
    }))
    .unwrap();
    assert_eq!(item.display_title(), "Schema migrated");
    assert_eq!(item.prompt, None);
    assert_eq!(item.attachments(), ["abc12345"]);

    // Titles over 80 characters are rejected with a clear validation error.
    let too_long = "a".repeat(81);
    let (code, _, stderr) = inbox(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--title",
            &too_long,
            "--summary",
            "Body.",
        ],
    );
    assert_eq!(code, 2);
    assert!(
        stderr.contains("--title must be at most 80 characters (got 81)"),
        "{stderr}"
    );
}

#[test]
fn post_auto_captures_current_turn_prompt_from_working_agent_transcript() {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use tx_core::{
        Agent, AgentId, AgentStore, EngineError, EngineKind, LaunchPlan, LaunchRequest, LlmEngine,
        LlmEngineChange, LlmEngineHook, LlmEngineState,
    };

    struct ClaudeStub;
    impl LlmEngine for ClaudeStub {
        fn on_hook(&self, _: &Agent, _: &LlmEngineHook) -> LlmEngineChange {
            LlmEngineChange::NONE
        }
        fn kind(&self) -> EngineKind {
            EngineKind::CLAUDE
        }
        fn ext_key(&self) -> &'static str {
            "claude"
        }
        fn configure(&self, _: &Agent, options: &Value) -> Result<Value, EngineError> {
            Ok(options.clone())
        }
        fn start(&self, _: &LaunchRequest<'_>, _: &str) -> Result<LaunchPlan, EngineError> {
            Ok(LaunchPlan::default())
        }
        fn resume(&self, _: &LaunchRequest<'_>) -> Result<LaunchPlan, EngineError> {
            Ok(LaunchPlan::default())
        }
        fn fork(
            &self,
            _: &LaunchRequest<'_>,
            _: &Agent,
            _: &str,
        ) -> Result<LaunchPlan, EngineError> {
            Ok(LaunchPlan::default())
        }
    }

    let mut world = world();
    world.core.register_engine(Box::new(ClaudeStub)).unwrap();

    let transcript = world._directory.path().join("claude.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            r#"{"type":"user","uuid":"u1","isSidechain":false,"message":{"role":"user","content":"<from-user session=\"dispatch\">Ship exponential backoff.</from-user>"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","isSidechain":false,"message":{"id":"m1","role":"assistant","stop_reason":"tool_use","content":[{"type":"text","text":"Running tests now."}]}}"#,
            "\n",
        ),
    )
    .unwrap();

    let mut ext = BTreeMap::new();
    ext.insert(
        "claude".to_owned(),
        serde_json::json!({
            "conversation_id": "conv-1",
            "transcript_path": transcript.to_string_lossy(),
        }),
    );
    let working_agent = Agent {
        id: "agent-alpha".parse::<AgentId>().unwrap(),
        name: "alpha".to_owned(),
        engine: EngineKind::CLAUDE,
        working_directory: PathBuf::from("/tmp"),
        roles: Vec::new(),
        definition: None,
        state: LlmEngineState::Working,
        idle_reason: None,
        created_at: 1.0,
        last_modified_at: 1.0,
        last_activity_at: Some(2.0),
        tags: Vec::new(),
        env: Vec::new(),
        parent_id: None,
        ext,
        other: Default::default(),
    };
    AgentStore::new(world.core.config().directories.data.join("agents"))
        .save(&working_agent)
        .unwrap();

    // Without --prompt, `tx inbox post` auto-captures the operator prompt even while Working.
    let posted = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "done",
            "--title",
            "Backoff shipped",
            "--summary",
            "All 42 tests pass.",
            "--json",
        ],
    );
    assert_eq!(posted["prompt"], "Ship exponential backoff.");
    let (code, shown, _) = inbox(&world, &["show", "alpha"]);
    assert_eq!(code, 0);
    assert!(
        shown.contains("\nYou > Ship exponential backoff.\n"),
        "{shown}"
    );

    // Explicit --prompt takes precedence over transcript capture.
    let explicit = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "done",
            "--prompt",
            "Custom operator ask.",
            "--summary",
            "Updated brief.",
            "--json",
        ],
    );
    assert_eq!(explicit["prompt"], "Custom operator ask.");

    // Missing transcript never fails `post`.
    std::fs::remove_file(&transcript).unwrap();
    let without_transcript = json(
        &world,
        &[
            "post",
            "--agent",
            "alpha",
            "--kind",
            "done",
            "--summary",
            "Still posts without transcript.",
            "--json",
        ],
    );
    assert!(without_transcript["prompt"].is_null());
}
