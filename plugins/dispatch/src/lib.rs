//! tx-core plugin `dispatch`: the conversational front door's backend. `tx dispatch "<line>"`
//! queues a line and returns `#id` at once; one serial decision loop (the background
//! `tx dispatch worker`) routes each line and hands it on:
//!
//! - [`route`]: pure decisions. Agent Cards, the deterministic pre-router, the classifier (direct
//!   TypeSafe AI Jev, or the heuristic fallback without a key), the calibrated policy table and
//!   offline `eval`.
//! - [`ask`]: reads. Tier 0 answers from what tx knows; Tier 1 `tx fork --tag dispatch-qa`
//!   threads with follow-ups, staleness, promotion and cleanup.
//! - [`fork_merge`]: writes to a busy agent go to a `dispatch-change` fork, merged back by
//!   cherry-pick plus a summary once the parent is idle.
//! - [`worker`]: the queue, the cursor, the decision loop and execution. It is the only module
//!   that uses the other three (`worker` → `{route, ask, fork_merge}`).
//! - [`tui`]: the front-door TUI (PR-3); it reads only the [`types`] contract.
//!
//! Every side effect on agents and the inbox goes through [`tx::Tx`], so the flows run in tests
//! against a fake.

pub mod ask;
pub mod error;
pub mod focus;
pub mod fork_merge;
pub mod forking;
pub mod git;
pub mod lifecycle;
pub mod route;
pub mod settings;
pub mod store;
pub mod tui;
pub mod tx;
pub mod types;
pub mod verbs;
pub mod worker;

pub use error::{Error, Result};
pub use settings::Settings;

use tx_core::{Plugin, PluginError, Registry};

pub const PLUGIN_ID: &str = "dispatch";

#[derive(Clone, Copy, Debug, Default)]
pub struct DispatchPlugin;

impl Plugin for DispatchPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, registry: &mut Registry) -> std::result::Result<(), PluginError> {
        let settings = Settings::from_value(registry.settings())?;
        for verb in verbs::verbs(&settings) {
            registry.verb(verb);
        }
        Ok(())
    }
}
