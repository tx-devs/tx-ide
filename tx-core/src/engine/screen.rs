//! Reading a pane's screen, for an engine whose CLI can only be typed to.

/// Whether the input line, the last line of `screen` that starts with `prompt`, holds text the
/// operator typed. A placeholder does not count: CLIs show it faint or grey, with the cursor on
/// its first character. A menu whose selected entry is marked with `prompt` counts as a draft,
/// since typing into it is no better.
pub fn has_draft(screen: &str, prompt: char) -> bool {
    let mut style = Style::default();
    let mut draft = false;
    for line in screen.lines() {
        let mut visible = Vec::new();
        let mut characters = line.chars();
        while let Some(character) = characters.next() {
            if character == '\x1b' {
                let sequence: String = characters
                    .by_ref()
                    .skip(1)
                    .take_while(|next| !next.is_ascii_alphabetic())
                    .collect();
                style.apply(&sequence);
            } else if !character.is_whitespace() {
                visible.push((character, style.is_typed()));
            }
        }
        if let Some(((first, _), rest)) = visible.split_first()
            && *first == prompt
        {
            draft = rest.iter().any(|(_, typed)| *typed);
        }
    }
    draft
}

/// The part of the text style that tells a placeholder and the cursor from typed text. tmux
/// carries it over from one line to the next.
#[derive(Default)]
struct Style {
    faint: bool,
    grey: bool,
    reversed: bool,
}

impl Style {
    fn is_typed(&self) -> bool {
        !(self.faint || self.grey || self.reversed)
    }

    /// Applies the parameters of one SGR sequence, the only kind `capture-pane -e` writes.
    fn apply(&mut self, sequence: &str) {
        let mut codes = sequence.split([';', ':']);
        while let Some(code) = codes.next() {
            match code {
                "" | "0" => *self = Self::default(),
                "2" => self.faint = true,
                "22" => self.faint = false,
                "7" => self.reversed = true,
                "27" => self.reversed = false,
                "90" => self.grey = true,
                // A colour from the palette (5;N) or by its parts (2;R;G;B), whose numbers are
                // not codes.
                "38" | "48" | "58" => {
                    if code == "38" {
                        self.grey = false;
                    }
                    let parts = if codes.next() == Some("5") { 1 } else { 3 };
                    codes.by_ref().take(parts).for_each(drop);
                }
                "30" | "31" | "32" | "33" | "34" | "35" | "36" | "37" | "39" | "91" | "92"
                | "93" | "94" | "95" | "96" | "97" => self.grey = false,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_input_line_holds_no_draft() {
        assert!(!has_draft(
            "❯ an earlier message\nits answer\n❯\u{a0}\n  footer",
            '❯'
        ));
        assert!(!has_draft("no input line at all", '❯'));
    }

    #[test]
    fn typed_text_is_a_draft_wherever_the_cursor_is() {
        assert!(has_draft("\x1b[39m❯\u{a0}half a draft", '❯'));
        assert!(has_draft(
            " \x1b[48;2;18;18;18m → new words\x1b[7m \x1b[0m",
            '→'
        ));
        assert!(has_draft("> \x1b[7mh\x1b[27malf a draft", '>'));
    }

    #[test]
    fn a_placeholder_is_not_a_draft() {
        let grey = "\x1b[1m\x1b[34m> an earlier message\x1b[0m\n\
                    \x1b[94m>\x1b[39m \x1b[90mAuto mode: edits auto-approved\x1b[39m";
        assert!(!has_draft(grey, '>'));
        let faint = " \x1b[48;2;18;18;18m \x1b[2m→ \x1b[0;7m\x1b[48;2;18;18;18mA\
                     \x1b[0;2m\x1b[48;2;18;18;18mdd a follow-up\x1b[0m";
        assert!(!has_draft(faint, '→'));
        let bold_prompt = "\x1b[1m\x1b[39m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m";
        assert!(!has_draft(bold_prompt, '›'));
    }

    #[test]
    fn a_style_reaches_into_the_next_line_until_it_is_changed() {
        assert!(!has_draft("\x1b[90mrule\n> hint", '>'));
        assert!(has_draft("\x1b[90mrule\n\x1b[39m> draft", '>'));
        assert!(has_draft("\x1b[38;5;90m> draft", '>'));
    }

    #[test]
    fn a_menu_marked_with_the_prompt_counts_as_a_draft() {
        assert!(has_draft("  Which colour?\n  ❯ 1. Red\n    2. Blue", '❯'));
    }
}
