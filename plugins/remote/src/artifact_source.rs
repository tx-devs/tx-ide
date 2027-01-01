//! The remote plugin as the artifact source of remote agents (`tx_client::artifact_source`): the
//! artifacts menu lists a remote agent's artifacts and opens them through these two verbs, and
//! knows nothing of hosts, mirrors or proxies.

use tx_client::artifact_source::{
    CONTRACT, MENU_VERB, NOT_MINE, NOT_OPEN, OPEN_VERB, SourceArtifact, SourceMenu, SourceOpened,
    SourceOwner, SourceRelated,
};
use tx_client::remote::{
    cached_agents, ensure_proxy, parse_remote_artifact_bound, parse_target, proxy_session_name,
    remote_artifact_bound, resolve_target, split_target,
};
use tx_client::tmux::Ui;
use tx_client::views::{
    self, REMOTE_AGENT_OPTION, REMOTE_ARTIFACT_OWNER_OPTION, REMOTE_HOST_OPTION, ViewKind,
};
use tx_core::{Agent, TxCore, Verb, VerbError, VerbIo};

use crate::artifact_view;
use crate::mirror::{
    RemoteAgentArtifacts, ensure_artifact_watcher, fetch_artifact, read_mirrored_agent_artifacts,
    read_mirrored_artifact, sync_agent_artifacts, trigger_artifacts_refresh,
};

pub struct ArtifactSourceMenuVerb;

impl Verb for ArtifactSourceMenuVerb {
    fn name(&self) -> &'static str {
        MENU_VERB
    }

    fn usage(&self) -> &'static str {
        "_artifact-source-menu (--target <host:agent> | --session <session>)   a remote agent's artifacts for the artifacts menu (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let owner = match argv {
            [flag, target] if flag == "--target" => resolve_target(core, target),
            [flag, session] if flag == "--session" => session_owner(core, session),
            _ => {
                let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
                return Ok(2);
            }
        };
        let Some((host, agent)) = owner else {
            return Ok(NOT_MINE);
        };
        let payload = match agent_artifacts(core, &host, &agent) {
            Ok(payload) => payload,
            Err(error) => {
                let _ = writeln!(io.stderr, "{error}");
                return Ok(1);
            }
        };
        print_json(io, &menu(&payload))
    }
}

pub struct ArtifactSourceOpenVerb;

impl Verb for ArtifactSourceOpenVerb {
    fn name(&self) -> &'static str {
        OPEN_VERB
    }

    fn usage(&self) -> &'static str {
        "_artifact-source-open (--owner <host:agent> (--artifact <id> [--existing] [--editor <editor>] | --session <host:agent>) | --back <view>)   show a remote artifact or agent for the artifacts menu (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let Some(request) = Request::parse(argv) else {
            let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
            return Ok(2);
        };
        let ui = Ui::from_core(core);
        let opened = match request {
            Request::Artifact {
                owner,
                artifact,
                existing,
                editor,
            } => {
                let Some((host, agent)) = split_target(&owner) else {
                    return Ok(NOT_MINE);
                };
                open_artifact(core, &ui, host, agent, &artifact, existing, &editor)
            }
            Request::Session { owner, target } => {
                let Some((_, owner_agent)) = split_target(&owner) else {
                    return Ok(NOT_MINE);
                };
                agent_session(core, &ui, &target, owner_agent)
            }
            Request::Back { view } => {
                let Some(owner) = back_owner(&ui, &view)? else {
                    return Ok(NOT_MINE);
                };
                let Some(owner) = owner else {
                    let _ = writeln!(io.stderr, "nothing to go back to");
                    return Ok(1);
                };
                let label = split_target(&owner).map_or(owner.as_str(), |(_, agent)| agent);
                agent_session(core, &ui, &owner, label)
            }
        };
        match opened {
            Ok(Some(opened)) => print_json(io, &opened),
            Ok(None) => Ok(NOT_OPEN),
            Err(error) => {
                let _ = writeln!(io.stderr, "{error}");
                Ok(1)
            }
        }
    }
}

enum Request {
    Artifact {
        owner: String,
        artifact: String,
        existing: bool,
        editor: String,
    },
    Session {
        owner: String,
        target: String,
    },
    Back {
        view: String,
    },
}

impl Request {
    fn parse(argv: &[String]) -> Option<Self> {
        let mut words = argv.iter().map(String::as_str);
        let (mut owner, mut artifact, mut session, mut back) = (None, None, None, None);
        let mut existing = false;
        let mut editor = "nvim".to_owned();
        while let Some(word) = words.next() {
            match word {
                "--owner" => owner = Some(words.next()?.to_owned()),
                "--artifact" => artifact = Some(words.next()?.to_owned()),
                "--session" => session = Some(words.next()?.to_owned()),
                "--back" => back = Some(words.next()?.to_owned()),
                "--editor" => editor = words.next()?.to_owned(),
                "--existing" => existing = true,
                _ => return None,
            }
        }
        match (owner, artifact, session, back) {
            (Some(owner), Some(artifact), None, None) => Some(Self::Artifact {
                owner,
                artifact,
                existing,
                editor,
            }),
            (Some(owner), None, Some(target), None) => Some(Self::Session { owner, target }),
            (None, None, None, Some(view)) => Some(Self::Back { view }),
            _ => None,
        }
    }
}

fn print_json(io: &mut VerbIo<'_>, value: &impl serde::Serialize) -> Result<i32, VerbError> {
    let line = serde_json::to_string(value).map_err(|error| VerbError::Failed(error.to_string()))?;
    writeln!(io.stdout, "{line}").map_err(|error| VerbError::Failed(error.to_string()))?;
    Ok(0)
}

/// The remote agent a tmux session stands for: a remote view (an agent's proxy) by what it is
/// bound to, else a `host:agent` target or a scoped agent id.
fn session_owner(core: &TxCore, session: &str) -> Option<(String, String)> {
    let ui = Ui::from_core(core);
    if let Ok(Some(view)) = views::get(&ui, session)
        && view.kind == ViewKind::Remote
    {
        let target = view.bound.or_else(|| {
            let host = ui.session_option(session, REMOTE_HOST_OPTION)?;
            let agent = ui.session_option(session, REMOTE_AGENT_OPTION)?;
            Some(format!("{host}:{agent}"))
        })?;
        return split_target(&target).map(|(host, agent)| (host.to_owned(), agent.to_owned()));
    }
    resolve_target(core, session)
}

/// The owner a view of this plugin's names: `None` for a view that is not a remote artifact's,
/// `Some(None)` for one that names no owner.
fn back_owner(ui: &Ui, view: &str) -> Result<Option<Option<String>>, VerbError> {
    let Some(view) = views::get(ui, view).map_err(|error| VerbError::Failed(error.to_string()))?
    else {
        return Ok(None);
    };
    if view
        .bound
        .as_deref()
        .is_none_or(|bound| parse_remote_artifact_bound(bound).is_none())
    {
        return Ok(None);
    }
    Ok(Some(ui.session_option(&view.name, REMOTE_ARTIFACT_OWNER_OPTION)))
}

/// The agent's artifacts from the mirror, refreshed in the background; a cold mirror is synced
/// first.
fn agent_artifacts(core: &TxCore, host: &str, agent: &str) -> Result<RemoteAgentArtifacts, String> {
    ensure_artifact_watcher(core, host);
    if let Some(mirrored) = read_mirrored_agent_artifacts(core, host, agent) {
        trigger_artifacts_refresh(core, host, Some(agent));
        return Ok(mirrored);
    }
    sync_agent_artifacts(core, &format!("{host}:{agent}"))
}

fn menu(payload: &RemoteAgentArtifacts) -> SourceMenu {
    let host = &payload.host;
    let related = |agent: &Agent| SourceRelated {
        target: format!("{host}:{}", agent.name),
        label: agent.name.clone(),
        session: proxy_session_name(host, &agent.name),
        tags: agent.tags.clone(),
    };
    let parent = payload
        .agent
        .parent_id
        .as_ref()
        .and_then(|parent| {
            payload
                .live_agents
                .iter()
                .find(|candidate| &candidate.id == parent)
        })
        .map(related)
        .into_iter()
        .collect();
    let children = payload
        .live_agents
        .iter()
        .filter(|candidate| candidate.parent_id.as_ref() == Some(&payload.agent.id))
        .map(related)
        .collect();
    SourceMenu {
        contract: CONTRACT,
        owner: SourceOwner {
            target: format!("{host}:{}", payload.agent.name),
            label: payload.agent.name.clone(),
        },
        artifacts: payload
            .artifacts
            .iter()
            .map(|artifact| SourceArtifact {
                id: artifact.id.clone(),
                kind: artifact.kind.clone(),
                title: artifact.display_name().to_owned(),
                updated_at: artifact.updated_at,
                bound: remote_artifact_bound(host, &artifact.id),
                authors: artifact.authors.clone(),
            })
            .collect(),
        parent,
        children,
    }
}

/// The view showing the artifact, opened unless `existing`; an html artifact goes to the browser.
/// `None`: `existing` and no view shows it.
fn open_artifact(
    core: &TxCore,
    ui: &Ui,
    host: &str,
    agent: &str,
    artifact_id: &str,
    existing: bool,
    editor: &str,
) -> Result<Option<SourceOpened>, String> {
    let bound = remote_artifact_bound(host, artifact_id);
    ensure_artifact_watcher(core, host);
    let open = views::list(ui)
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|view| view.bound.as_deref() == Some(bound.as_str()));
    if let Some(view) = open {
        trigger_artifacts_refresh(core, host, Some(agent));
        return Ok(Some(SourceOpened::Session {
            session: view.name,
            tags: view.tags,
            owner: agent.to_owned(),
        }));
    }
    if existing {
        return Ok(None);
    }
    let fetched = match read_mirrored_artifact(core, host, artifact_id) {
        Some(mirrored) => {
            trigger_artifacts_refresh(core, host, Some(agent));
            mirrored
        }
        None => fetch_artifact(core, host, artifact_id, false)?,
    };
    if fetched.kind == "html" {
        let url = artifact_view::file_url(&fetched.local_path);
        artifact_view::open_in_browser(&url)?;
        return Ok(Some(SourceOpened::Browser { url }));
    }
    let tags = agent_tags(core, host, agent);
    let view = artifact_view::open(core, ui, host, agent, &fetched, &tags, editor)
        .map_err(|error| error.to_string())?;
    Ok(Some(SourceOpened::Session {
        session: view.name,
        tags: view.tags,
        owner: agent.to_owned(),
    }))
}

/// The proxy of the remote agent `target`, opened when there is none.
fn agent_session(
    core: &TxCore,
    ui: &Ui,
    target: &str,
    owner: &str,
) -> Result<Option<SourceOpened>, String> {
    let (host, agent) = parse_target(target)?;
    let session = ensure_proxy(core, ui, target)?;
    Ok(Some(SourceOpened::Session {
        session,
        tags: agent_tags(core, host, agent),
        owner: owner.to_owned(),
    }))
}

fn agent_tags(core: &TxCore, host: &str, agent: &str) -> Vec<String> {
    cached_agents(core)
        .into_iter()
        .find(|entry| entry.host == host && entry.agent.name == agent)
        .map(|entry| entry.agent.tags)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use crate::mirror::RemoteArtifactSummary;

    use super::*;

    fn agent(id: &str, name: &str, parent: Option<&str>) -> Agent {
        let mut record = serde_json::json!({
            "version": 2, "id": id, "name": name, "engine": "claude",
            "working_directory": "/repo", "roles": [], "state": "idle",
            "created_at": 1.0, "last_modified_at": 1.0, "tags": [format!("{name}-tag")]
        });
        if let Some(parent) = parent {
            record["parent_id"] = parent.into();
        }
        Agent::from_json(&record.to_string()).unwrap()
    }

    #[test]
    fn the_menu_names_the_bound_of_each_artifact_and_the_proxy_of_each_related_agent() {
        let worker = agent("w1", "worker", Some("b1"));
        let payload = RemoteAgentArtifacts {
            host: "vps".to_owned(),
            remote_tag: "remote:vps".to_owned(),
            agent: worker.clone(),
            artifacts: vec![RemoteArtifactSummary {
                id: "art-1".to_owned(),
                kind: "diff".to_owned(),
                title: None,
                filename: "changes.diff".to_owned(),
                updated_at: 5.0,
                archived: false,
                authors: vec!["worker".to_owned()],
            }],
            live_agents: vec![
                agent("b1", "boss", None),
                worker,
                agent("h1", "helper", Some("w1")),
                agent("o1", "other", None),
            ],
        };
        let related = |name: &str| SourceRelated {
            target: format!("vps:{name}"),
            label: name.to_owned(),
            session: format!("{name}@vps"),
            tags: vec![format!("{name}-tag")],
        };
        assert_eq!(
            menu(&payload),
            SourceMenu {
                contract: CONTRACT,
                owner: SourceOwner {
                    target: "vps:worker".to_owned(),
                    label: "worker".to_owned(),
                },
                artifacts: vec![SourceArtifact {
                    id: "art-1".to_owned(),
                    kind: "diff".to_owned(),
                    title: "changes.diff".to_owned(),
                    updated_at: 5.0,
                    bound: "remote-artifact:vps:art-1".to_owned(),
                    authors: vec!["worker".to_owned()],
                }],
                parent: vec![related("boss")],
                children: vec![related("helper")],
            }
        );
    }

    #[test]
    fn an_open_request_is_an_artifact_a_session_or_the_way_back() {
        let parse = |words: &[&str]| {
            Request::parse(&words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>())
        };
        assert!(matches!(
            parse(&["--owner", "vps:w", "--artifact", "a1", "--existing", "--editor", "vi"]),
            Some(Request::Artifact { existing: true, ref editor, .. }) if editor == "vi"
        ));
        assert!(matches!(
            parse(&["--owner", "vps:w", "--session", "vps:h"]),
            Some(Request::Session { ref target, .. }) if target == "vps:h"
        ));
        assert!(matches!(parse(&["--back", "plan"]), Some(Request::Back { .. })));
        for wrong in [
            &["--owner", "vps:w"][..],
            &["--owner", "vps:w", "--artifact", "a1", "--session", "vps:h"],
            &["--back"],
            &["--owner", "vps:w", "--artifact", "a1", "--bogus"],
        ] {
            assert!(parse(wrong).is_none(), "{wrong:?}");
        }
    }
}
