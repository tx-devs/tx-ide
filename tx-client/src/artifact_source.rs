//! The artifact source contract: how the artifacts menu lists and opens the artifacts of an owner
//! it can't resolve locally, without knowing who provides them. The menu runs the two verbs below
//! when some plugin offers them (`core.verb(name)`); without a provider such an owner is unknown.
//!
//! - `_artifact-source-menu (--target T | --session S)`: one line of [`SourceMenu`] JSON for the
//!   agent `T`, or for the agent the tmux session `S` stands for.
//! - `_artifact-source-open --owner T --artifact ID [--existing] [--editor E]`: shows the artifact
//!   (the view it is open in, else one it opens with `E`); `--existing` only finds an open one.
//! - `_artifact-source-open --owner T --session T2`: the session of `T2`, a related agent of
//!   the menu.
//! - `_artifact-source-open --back S`: the session of the owner of the view `S`, which the
//!   provider opened.
//!
//! Open prints one line of [`SourceOpened`] JSON. Either verb exits [`NOT_MINE`] for what is not
//! its provider's, [`NOT_OPEN`] for `--existing` without an open view, and 1 with one line on
//! stderr for any other failure. Showing the session (focus, attach-to, popup) stays with the menu.

use serde::{Deserialize, Serialize};

pub const MENU_VERB: &str = "_artifact-source-menu";
pub const OPEN_VERB: &str = "_artifact-source-open";
/// The version of the JSON both verbs print.
pub const CONTRACT: u32 = 1;
/// Exit code: the target, session or view is not this provider's.
pub const NOT_MINE: i32 = 3;
/// Exit code of `--existing`: the artifact is not open in any view.
pub const NOT_OPEN: i32 = 4;

/// What `_artifact-source-menu` prints.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceMenu {
    pub contract: u32,
    pub owner: SourceOwner,
    pub artifacts: Vec<SourceArtifact>,
    pub parent: Vec<SourceRelated>,
    pub children: Vec<SourceRelated>,
}

/// The agent the menu is for: `target` is what the open verb takes as `--owner`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceOwner {
    pub target: String,
    pub label: String,
}

/// One artifact of the owner. `bound` is what the view showing it is bound to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceArtifact {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub updated_at: f64,
    pub bound: String,
    pub authors: Vec<String>,
}

/// A related agent: `target` is what the open verb takes as `--session`, `session` the tmux
/// session that shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceRelated {
    pub target: String,
    pub label: String,
    pub session: String,
    pub tags: Vec<String>,
}

/// What `_artifact-source-open` prints: the session to show, with its tags and the label of the
/// agent it belongs to, or the URL a browser was given.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceOpened {
    Session {
        session: String,
        tags: Vec<String>,
        owner: String,
    },
    Browser {
        url: String,
    },
}
