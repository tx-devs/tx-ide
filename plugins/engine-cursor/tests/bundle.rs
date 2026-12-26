//! The bundle says what the code does: `plugin.yaml` against what `CursorPlugin` registers and
//! what `CursorAdapter` answers.

use std::path::Path;

use tx_core::plugin::EngineMethod;
use tx_core::{Agent, Delivery, EnvelopeSender, IncomingMessage, Input, LlmEngine};
use tx_engine_cursor::{CursorAdapter, CursorPlugin};

#[test]
fn the_manifest_matches_the_plugin() {
    tx_core::testing::check_bundle(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        vec![Box::new(CursorPlugin)],
    );
}

/// Core stores the engine's data under the manifest's `ext_key` and answers `interrupt` from
/// the manifest, without starting the program: both must be what the adapter says, which is
/// what an agent of the engine compiled into `tx` gets.
#[test]
fn the_manifest_says_what_the_adapter_answers() {
    let manifest = tx_core::testing::check_manifest(Path::new(env!("CARGO_MANIFEST_DIR")));
    let engine = manifest.engine.unwrap();
    let adapter = CursorAdapter::new("/nowhere");
    assert_eq!(engine.ext_key, adapter.ext_key());
    let session = Agent::from_json(
        r#"{"version":2,"id":"a1","name":"worker","engine":"cursor","working_directory":"/w","roles":[],"state":"working","created_at":1.0,"last_modified_at":1.0,"tags":[]}"#,
    )
    .unwrap();
    // The manifest's notes are the adapter's; `tx harness ls` prints them.
    assert_eq!(engine.notes, adapter.notes());
    // The new-agent form offers the manifest's models and efforts.
    assert_eq!(engine.models, adapter.models());
    assert_eq!(engine.efforts, adapter.efforts());
    assert_eq!(
        engine.methods,
        [
            EngineMethod::Archive,
            EngineMethod::Restore,
            EngineMethod::ReceiveMessage,
            EngineMethod::Check
        ]
    );
    let fixed = engine.interrupt.unwrap();
    assert_eq!(
        adapter.interrupt(&session),
        Some((Input::Key(fixed.key), fixed.state))
    );
    // An agent's message waits while the input line holds a draft.
    let answer = |screen| {
        adapter.deliver_message(&IncomingMessage {
            session: &session,
            id: "m1",
            sender: EnvelopeSender::Agent { name: "peer" },
            text: "hi",
            screen,
        })
    };
    assert_eq!(
        answer("\x1b[2m→ \x1b[0;7mA\x1b[0;2mdd a follow-up\x1b[0m"),
        Delivery::Type(Input::line("<from-agent session=\"peer\">hi</from-agent>"))
    );
    assert!(matches!(
        answer("→ half a draft\x1b[7m \x1b[0m"),
        Delivery::Hold { .. }
    ));
}
