//! prefix+a for another machine's agent (contrib/remote): the same popup and views as for an
//! agent of this machine, over a local mirror of that machine's artifact store
//! ([`tx_client::remote`]). A view of such an agent carries `@tx-remote-agent`; an artifact view
//! opened from it carries `@tx-remote-host`. Opening an artifact brings it into the mirror first
//! and keeps it in step with that machine while the view is open.

use std::collections::HashMap;

use tx_client::remote;
use tx_client::tmux::Ui;
use tx_core::{Agent, LlmEngineState, TxCore};

use crate::actor;
use crate::artifact::{Artifact, USER_ACTOR};
use crate::service::ArtifactService;

/// Another machine's agent, with what prefix+a needs of its machine.
pub struct Origin {
    pub host: String,
    pub record: Agent,
    /// The host's running agents.
    pub live: Vec<Agent>,
    /// The host's artifacts, as mirrored here.
    pub artifacts: ArtifactService,
    /// The host's session names, by id (the popup's chips).
    pub names: HashMap<String, String>,
}

impl Origin {
    /// The agent the view `session` stands for, when it is a view of another machine's agent
    /// that machine still runs.
    pub fn of_view(core: &TxCore, ui: &Ui, session: &str) -> Option<Self> {
        let shown = ui.session_option(session, remote::AGENT_OPTION)?;
        let (host, name) = shown
            .split_once(' ')
            .expect("the remote agent option is `<host> <agent>`");
        Self::running(core, host, |agent| agent.name == name)
    }

    /// The agent that controls the mirrored artifact a view of it shows (`@tx-remote-host`): its
    /// most recent running toucher other than the operator, else its creator when that runs.
    pub fn controlling(core: &TxCore, ui: &Ui, view: &str, artifact_id: &str) -> Option<Self> {
        let host = ui.session_option(view, remote::HOST_OPTION)?;
        let mirror = ArtifactService::new(remote::mirror(core, &host), &actor());
        let artifact = mirror.require(artifact_id).ok()?;
        let history = artifact.history();
        let candidates = history
            .iter()
            .rev()
            .map(|touch| touch.session_id.as_str())
            .filter(|session| *session != USER_ACTOR)
            .chain(std::iter::once(history[0].session_id.as_str()));
        for session in candidates {
            if let Some(origin) = Self::running(core, &host, |agent| agent.id.as_str() == session) {
                return Some(origin);
            }
        }
        None
    }

    fn running(core: &TxCore, host: &str, wanted: impl Fn(&Agent) -> bool) -> Option<Self> {
        let live: Vec<Agent> = remote::agents(core)
            .into_iter()
            .filter(|(known, agent)| known == host && agent.state != LlmEngineState::Ended)
            .map(|(_, agent)| agent)
            .collect();
        let record = live.iter().find(|agent| wanted(agent))?.clone();
        Some(Self {
            host: host.to_owned(),
            record,
            live,
            artifacts: ArtifactService::new(remote::mirror(core, host), &actor()),
            names: remote::names(core, host),
        })
    }

    /// The view that shows `agent` of this host here.
    pub fn view_of(&self, agent: &Agent) -> String {
        remote::view(&self.host, &agent.name)
    }

    /// The touched artifacts the popup lists.
    pub fn touched(&self) -> Vec<Artifact> {
        self.artifacts
            .artifacts_for_session(self.record.id.as_str())
    }
}
