//! The focus envelope of the pane a line was typed in: the `<tx-command-prompt …/>` tag the
//! TX-ASSISTANT role reads to resolve "this session", "here" and "this directory". The same
//! format as `plugins/assistant`'s (whose module is private), captured at enqueue so a job
//! started later still sees where the operator was.

use std::path::PathBuf;

use tx_client::tmux::Ui;

const AGENT_ID_OPTION: &str = "@tx-id";
const FOCUS_FORMAT: &str = "#{session_name}|#{window_index}|#{pane_index}|#{pane_current_path}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Focus {
    pub envelope: String,
    pub pane_path: PathBuf,
}

/// The focus of `pane_id`; `None` when the pane is gone or its directory holds a `|`.
pub fn focus(ui: &Ui, pane_id: &str) -> Option<Focus> {
    let line = ui.display_message(FOCUS_FORMAT, Some(pane_id))?;
    let fields: Vec<&str> = line.split('|').collect();
    let [session_name, window_index, pane_index, pane_path] = fields.as_slice() else {
        return None;
    };
    if session_name.is_empty() {
        return None;
    }
    let mut attributes: Vec<(&str, String)> = vec![
        ("session-name", (*session_name).to_owned()),
        ("window-index", (*window_index).to_owned()),
        ("pane-index", (*pane_index).to_owned()),
        ("pane-id", pane_id.to_owned()),
        ("pane-path", (*pane_path).to_owned()),
    ];
    if let Some(inner) = ui.inner_for_pane(pane_id) {
        attributes.push(("inner-session-name", inner));
    }
    if ui.is_view(session_name) {
        attributes.push(("session-kind", "view".to_owned()));
    } else if ui.session_option(session_name, AGENT_ID_OPTION).is_some() {
        attributes.push(("session-kind", "process".to_owned()));
    }
    Some(Focus {
        envelope: format_envelope(&attributes),
        pane_path: PathBuf::from(pane_path),
    })
}

pub fn format_envelope(attributes: &[(&str, String)]) -> String {
    let mut out = String::from("<tx-command-prompt");
    for (key, value) in attributes {
        let value = value
            .replace('&', "&amp;")
            .replace('\'', "&apos;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        out.push_str(&format!(" {key}='{value}'"));
    }
    out.push_str("/>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_envelope_matches_the_assistants_format() {
        assert_eq!(
            format_envelope(&[
                ("session-name", "home".to_owned()),
                ("pane-path", "/it's <b>&x".to_owned())
            ]),
            "<tx-command-prompt session-name='home' pane-path='/it&apos;s &lt;b&gt;&amp;x'/>"
        );
    }
}
