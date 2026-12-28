//! The focus envelope: where the operator was when they pressed prefix+/, as the
//! `<tx-command-prompt …/>` tag the TX-ASSISTANT role reads to resolve "this session", "this
//! window", "here" and "attach it here". The old tx's `focus-envelope`, cut to what those use:
//! the firing pane's session, window and pane position, its directory, the session nested in it,
//! and whether the firing session is a view or a process.

use tx_client::tmux::Ui;
use tx_core::TxCore;

/// What core sets on an agent's session.
const AGENT_ID_OPTION: &str = "@tx-id";
const FOCUS_FORMAT: &str = "#{session_name}|#{window_index}|#{pane_index}|#{pane_current_path}";

/// The firing pane or selected session: its session's name and the envelope describing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Focus {
    pub session_name: String,
    pub envelope: String,
}

/// The focus of `pane_id`; `None` when the pane is gone (tmux still expands a missing target, to
/// empty fields), or its expansion does not split into the four fields (a `|` in the directory).
pub fn focus(ui: &Ui, pane_id: &str) -> Option<Focus> {
    let line = ui.display_message(FOCUS_FORMAT, Some(pane_id))?;
    let mut attributes = parse_focus_line(&line, pane_id)?;
    let session_name = attributes[0].1.clone();
    if let Some(inner) = ui.inner_for_pane(pane_id) {
        attributes.push(("inner-session-name".to_owned(), inner));
    }
    if let Some(kind) = session_kind(ui, &session_name, false) {
        attributes.push(("session-kind".to_owned(), kind.to_owned()));
    }
    Some(Focus {
        session_name,
        envelope: format_envelope(&attributes),
    })
}

/// Focus envelope for an explicitly selected session (e.g. `@` in the timeline or picker).
/// Always carries `session-name`, plus `pane-path` for local sessions when known and
/// `session-kind` (`view` or `process`).
pub fn for_session(core: &TxCore, ui: &Ui, session_name: &str) -> Focus {
    let is_remote = tx_client::remote::split_target(session_name).is_some();
    let agent = if is_remote {
        None
    } else {
        core.resolve(session_name)
            .ok()
            .and_then(|id| core.get_agent(&id).ok())
    };
    let pane_path = if is_remote {
        None
    } else if let Some(agent) = &agent {
        let path = agent.working_directory.display().to_string();
        (!path.is_empty()).then_some(path)
    } else if ui.has_session(session_name) {
        ui.display_message("#{pane_current_path}", Some(&format!("={session_name}:")))
            .filter(|path| !path.is_empty())
    } else {
        None
    };
    let kind = session_kind(ui, session_name, is_remote || agent.is_some());
    Focus {
        session_name: session_name.to_owned(),
        envelope: format_session_envelope(session_name, pane_path.as_deref(), kind),
    }
}

fn session_kind(ui: &Ui, session_name: &str, known_process: bool) -> Option<&'static str> {
    if ui.is_view(session_name) {
        Some("view")
    } else if known_process
        || ui.is_managed_session(session_name)
        || ui.session_option(session_name, AGENT_ID_OPTION).is_some()
    {
        Some("process")
    } else {
        None
    }
}

fn format_session_envelope(
    session_name: &str,
    pane_path: Option<&str>,
    session_kind: Option<&str>,
) -> String {
    let mut attributes = vec![("session-name".to_owned(), session_name.to_owned())];
    if let Some(path) = pane_path {
        attributes.push(("pane-path".to_owned(), path.to_owned()));
    }
    if let Some(kind) = session_kind {
        attributes.push(("session-kind".to_owned(), kind.to_owned()));
    }
    format_envelope(&attributes)
}

fn parse_focus_line(line: &str, pane_id: &str) -> Option<Vec<(String, String)>> {
    let fields: Vec<&str> = line.split('|').collect();
    let [session_name, window_index, pane_index, pane_path] = fields.as_slice() else {
        return None;
    };
    if session_name.is_empty() {
        return None;
    }
    Some(
        [
            ("session-name", *session_name),
            ("window-index", *window_index),
            ("pane-index", *pane_index),
            ("pane-id", pane_id),
            ("pane-path", *pane_path),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect(),
    )
}

/// Ordered attributes as a self-closing `<tx-command-prompt …/>` tag, values single-quoted.
fn format_envelope(attributes: &[(String, String)]) -> String {
    let mut out = String::from("<tx-command-prompt");
    for (key, value) in attributes {
        out.push_str(&format!(" {key}='{}'", xml_escape(value)));
    }
    out.push_str("/>");
    out
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('\'', "&apos;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_focus_line_is_four_fields_with_the_pane_id_inserted() {
        let attributes = parse_focus_line("home|1|3|/tmp/x", "%5").unwrap();
        assert_eq!(
            format_envelope(&attributes),
            "<tx-command-prompt session-name='home' window-index='1' pane-index='3' \
             pane-id='%5' pane-path='/tmp/x'/>"
        );
        assert!(parse_focus_line("home|1|3|/tmp/a|b", "%5").is_none());
        assert!(parse_focus_line("|||", "%999").is_none(), "a gone pane");
    }

    #[test]
    fn values_are_escaped_for_single_quotes() {
        let attributes = vec![("pane-path".to_owned(), "/it's <b>&x".to_owned())];
        assert_eq!(
            format_envelope(&attributes),
            "<tx-command-prompt pane-path='/it&apos;s &lt;b&gt;&amp;x'/>"
        );
    }

    #[test]
    fn session_envelope_carries_selected_session_path_and_kind() {
        assert_eq!(
            format_session_envelope("tailscale-topology-fix", Some("/repo/wt"), Some("process")),
            "<tx-command-prompt session-name='tailscale-topology-fix' pane-path='/repo/wt' session-kind='process'/>"
        );
        assert_eq!(
            format_session_envelope("vps-wiktor:worker", None, Some("process")),
            "<tx-command-prompt session-name='vps-wiktor:worker' session-kind='process'/>"
        );
        assert_eq!(
            format_session_envelope("work", None, Some("view")),
            "<tx-command-prompt session-name='work' session-kind='view'/>"
        );
    }
}
