//! The toggles: named switches over what shapes an agent, for one agent or one agent definition.
//!
//! A toggle is off at a scope exactly when its mechanism is present there (a definition's
//! `disallowedTools` or `env`, an agent's own `--no-tool` or `--env`), so its value and where
//! the value comes from are read from those two places and nothing else is kept. A change is
//! first only recorded as pending ([`set`]); [`apply`] writes it, and nothing here restarts an
//! agent: a change takes effect at the agent's next launch.

use serde::Serialize;
use tx_core::{Agent, TxCore, VerbError, VerbIo};

use crate::probe::report::Size;

/// How a toggle is switched off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// These tools are disallowed.
    Tools(&'static [&'static str]),
    /// This variable has this value.
    Environment(&'static str, &'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toggle {
    pub name: &'static str,
    /// What the operator has while it is on.
    pub gives: &'static str,
    /// What goes wrong while it is off.
    pub when_off: &'static str,
    pub mechanism: Mechanism,
}

/// Every toggle. One enters only when `tx tune probe` shows what it changes.
pub const CATALOGUE: [Toggle; 4] = [
    Toggle {
        name: "subagents",
        gives: "the agent can start subagents of its own",
        when_off: "it cannot delegate; a definition that tells it to will be ignored",
        mechanism: Mechanism::Tools(&["Agent"]),
    },
    Toggle {
        name: "ask-user",
        gives: "structured questions to the operator",
        when_off: "it asks in plain chat instead",
        mechanism: Mechanism::Tools(&["AskUserQuestion"]),
    },
    Toggle {
        name: "web",
        gives: "web search and fetch",
        when_off: "it cannot look anything up on the web",
        mechanism: Mechanism::Tools(&["WebFetch", "WebSearch"]),
    },
    Toggle {
        name: "git-context",
        gives: "the git status snapshot and commit instructions at the start",
        when_off: "it has to run git itself to see the state, and gets no commit conventions",
        mechanism: Mechanism::Environment("CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS", "1"),
    },
];

/// What is being tuned: one agent, or an agent definition, which every agent of it shares.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Agent(Box<Agent>),
    Definition(String),
}

/// Where a toggle's value comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Agent,
    Definition,
    /// Nothing switched it off.
    Default,
}

/// A change asked for and not yet applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Pending {
    pub on: bool,
    /// The agent that asked, by name; `operator` when no agent did.
    pub by: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToggleState {
    pub name: &'static str,
    pub on: bool,
    pub source: Source,
    pub pending: Option<Pending>,
    /// What having it on costs in every step, measured by [`measure`]; `None`: not measured.
    pub cost: Option<Size>,
    pub gives: &'static str,
    pub when_off: &'static str,
}

/// One target's toggles, beside the knobs tx already has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listing {
    /// The agent's name, or the definition's.
    pub target: String,
    /// `agent` or `definition`.
    pub scope: &'static str,
    pub definition: String,
    pub engine: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub tools: Vec<String>,
    /// What every step carries as things are, measured by [`measure`]; `None`: not measured.
    pub fixed: Option<Size>,
    pub toggles: Vec<ToggleState>,
}

fn not_built() -> VerbError {
    VerbError::Failed("tune: not built yet".to_owned())
}

/// The agent `name` as a target.
pub fn agent(_core: &TxCore, _name: &str) -> Result<Target, VerbError> {
    Err(not_built())
}

/// The target's toggles as they are, with what is pending.
pub fn list(_core: &TxCore, _target: &Target) -> Result<Listing, VerbError> {
    Err(not_built())
}

/// Fills in `listing.fixed` and each toggle's `cost` by probing: once as things are and once per
/// toggle switched the other way. Takes a few seconds per probe.
pub fn measure(_core: &TxCore, _target: &Target, _listing: &mut Listing) -> Result<(), VerbError> {
    Err(not_built())
}

/// Records the change of `toggle` to `on` as pending; a change to the value it already has
/// drops what was pending for it.
pub fn set(_core: &TxCore, _target: &Target, _toggle: &str, _on: bool) -> Result<(), VerbError> {
    Err(not_built())
}

/// Writes the pending changes and forgets them; what it changed, a line each. Never restarts
/// an agent. Called by an agent, it refuses a definition's changes.
pub fn apply(_core: &TxCore, _target: &Target) -> Result<Vec<String>, VerbError> {
    Err(not_built())
}

/// Forgets the pending changes.
pub fn discard(_core: &TxCore, _target: &Target) -> Result<(), VerbError> {
    Err(not_built())
}

/// The listing as text.
pub fn render(_listing: &Listing) -> String {
    String::new()
}

/// `tx tune ls | set | apply | discard`.
pub fn run(
    _core: &TxCore,
    _io: &mut VerbIo<'_>,
    _subcommand: &str,
    _argv: &[String],
) -> Result<i32, VerbError> {
    Err(not_built())
}
