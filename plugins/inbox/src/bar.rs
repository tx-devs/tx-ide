//! The status-line count: the global tmux option [`BAR_OPTION`], its own, never attention's.
//! `keys/inbox.tmux` puts `#{E:@tx-inbox-bar}` into `status-left` after attention's bar; the
//! styles are the theme's options, so a theme change shows at once. No notification of any kind.

use tx_client::tmux::Ui;

use crate::store::{Inbox, Status};

/// Kept in LOCKSTEP with `keys/inbox.tmux`.
pub const BAR_OPTION: &str = "@tx-inbox-bar";

/// The bar for `inbox`: unread items in the accent, the rest open muted; empty when clear.
pub fn render(inbox: &Inbox) -> String {
    let active: Vec<_> = inbox.items.iter().filter(|item| item.is_active()).collect();
    let unread = active
        .iter()
        .filter(|item| item.status == Status::New)
        .count();
    let rest = active.len() - unread;
    match (unread, rest) {
        (0, 0) => String::new(),
        (0, rest) => format!("#[#{{@tx-muted-style}}] ✉ {rest} #[default]"),
        (unread, 0) => format!("#[#{{@tx-attention-style}}] ✉ {unread} #[default]"),
        (unread, rest) => format!(
            "#[#{{@tx-attention-style}}] ✉ {unread} #[default]#[#{{@tx-muted-style}}]+{rest} #[default]"
        ),
    }
}

/// Writes the bar into [`BAR_OPTION`]; no tmux server, nothing to show it on.
pub fn refresh(ui: &Ui, inbox: &Inbox) {
    ui.quiet(&["set-option", "-g", BAR_OPTION, &render(inbox)]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Kind, Post, Priority, Source};

    fn post(agent: &str) -> Post {
        Post {
            agent: agent.to_owned(),
            agent_id: None,
            kind: Kind::Done,
            summary: String::new(),
            title: None,
            prompt: None,

            artifacts: Vec::new(),
            priority: Priority::Normal,
            meta: None,
            source: Source::Post,
        }
    }

    #[test]
    fn counts_unread_and_seen() {
        let mut inbox = Inbox::default();
        assert_eq!(render(&inbox), "");
        inbox.upsert(post("a"), 1.0);
        assert_eq!(render(&inbox), "#[#{@tx-attention-style}] ✉ 1 #[default]");
        let id = inbox.upsert(post("b"), 1.0);
        let index = inbox.find(&id).unwrap();
        inbox.set_status(index, Status::Seen, 2.0, None);
        assert_eq!(
            render(&inbox),
            "#[#{@tx-attention-style}] ✉ 1 #[default]#[#{@tx-muted-style}]+1 #[default]"
        );
        inbox.set_status(0, Status::Dismissed, 3.0, None);
        assert_eq!(render(&inbox), "#[#{@tx-muted-style}] ✉ 1 #[default]");
        inbox.snooze(index, 100.0, 4.0);
        assert_eq!(render(&inbox), "");
    }
}
