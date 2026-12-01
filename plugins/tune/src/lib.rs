//! tx-core plugin `tune`: see what shapes an agent. Two read-only subcommands of one verb, each
//! with `--json` for the tx-assistant:
//!
//! - `tx tune probe <definition>` ([`probe`]): starts the engine as tx would for that definition,
//!   against a stand-in endpoint that records the requests and answers with a stub, and prints
//!   what is sent, part by part. No model, no cost.
//! - `tx tune diagnose <agent>` ([`diagnose`]): reads a real agent's session and says how large
//!   its prompts grew, how much came from cache, how long steps took, how much was thinking, and
//!   whether a step ended with nothing done.
//!
//! Neither changes anything: toggles, their catalogue and the screen come later (issue #178).

pub mod diagnose;
pub mod output;
pub mod probe;
pub mod screen;
pub mod toggles;

use std::sync::Arc;

use tx_core::{Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

pub const PLUGIN_ID: &str = "tune";

const USAGE: &str = "usage: tx tune probe <definition> [--engine KIND] [--model MODEL] [--effort EFFORT] [--json]\n       tx tune diagnose <agent> [--json]\n";

#[derive(Clone, Copy, Debug, Default)]
pub struct TunePlugin;

impl Plugin for TunePlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        r.verb(Arc::new(Tune));
        Ok(())
    }
}

pub struct Tune;

impl Verb for Tune {
    fn name(&self) -> &'static str {
        "tune"
    }

    fn usage(&self) -> &'static str {
        "tune probe <definition> | diagnose <agent>   what an agent's engine sends, and how its session went"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        match argv.split_first() {
            Some((subcommand, rest)) if subcommand == "probe" => probe::run(core, io, rest),
            Some((subcommand, rest)) if subcommand == "diagnose" => diagnose::run(core, io, rest),
            Some((subcommand, rest)) if subcommand == "ui" => screen::run(core, io, rest),
            Some((subcommand, rest))
                if ["ls", "set", "apply", "discard"].contains(&subcommand.as_str()) =>
            {
                toggles::run(core, io, subcommand, rest)
            }
            _ => {
                let _ = io.stderr.write_all(USAGE.as_bytes());
                Ok(2)
            }
        }
    }
}
