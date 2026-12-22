//! Types what is heard into a pane, and changes it as it is heard better.
//!
//! The pane is its user's too, who may type, move the cursor or send the prompt meanwhile. So
//! before anything is changed the screen is read: only when the cursor stands right behind
//! what was typed here is any of it taken back, or more typed. Otherwise the pane is left
//! alone, until it is so again.

use std::thread;
use std::time::{Duration, Instant};

use tx_core::TxCore;

use crate::ide;

/// How long a program may take to show what was typed, before the pane counts as changed.
const SETTLE_LIMIT: Duration = Duration::from_secs(1);
const SETTLE_POLL: Duration = Duration::from_millis(50);
/// How much of a text that no longer fits its prompt has to stand before the cursor.
const TAIL_CHARACTERS: usize = 200;

/// What stands before the cursor of a pane.
#[derive(Debug, PartialEq, Eq)]
enum Stand {
    /// What was typed.
    Behind,
    /// It cannot be told: the program hides the cursor.
    Hidden,
    /// Something else, or the pane is being scrolled.
    Elsewhere,
}

pub struct Typist<'a> {
    core: &'a TxCore,
    pane: &'a str,
    typed: String,
}

impl<'a> Typist<'a> {
    pub fn new(core: &'a TxCore, pane: &'a str) -> Self {
        Self {
            core,
            pane,
            typed: String::new(),
        }
    }

    /// Has the pane show `text`, if it can be now.
    pub fn follow(&mut self, text: &str) -> Result<(), String> {
        if self.stand()? == Stand::Behind {
            self.retype(text)?;
        }
        Ok(())
    }

    /// Has the pane show `text`, the last there is. False if the pane was changed: it is left
    /// as it is.
    pub fn finish(&mut self, text: &str) -> Result<bool, String> {
        let since = Instant::now();
        while self.typed != text {
            match self.stand()? {
                Stand::Behind => self.retype(text)?,
                Stand::Hidden if self.typed.is_empty() => self.retype(text)?,
                _ if since.elapsed() > SETTLE_LIMIT => return Ok(false),
                _ => thread::sleep(SETTLE_POLL),
            }
        }
        Ok(true)
    }

    fn stand(&self) -> Result<Stand, String> {
        let format = "#{pane_in_mode} #{cursor_flag} #{cursor_x} #{cursor_y}";
        let ask = ["display-message", "-p", "-t", self.pane, format, ";"];
        let read = ["capture-pane", "-p", "-t", self.pane];
        let answer = ide::run(self.core, &[&ask[..], &read[..]].concat())?;
        let (cursor, screen) = answer.split_once('\n').unwrap_or((&answer, ""));
        let mut cursor = cursor.split(' ').map(|number| number.parse().unwrap_or(0));
        let mut next = || cursor.next().unwrap_or(0);
        let (scrolled, shown, column, row) = (next(), next(), next(), next());
        Ok(match (scrolled, shown) {
            (0, 0) => Stand::Hidden,
            (0, _) if stands_behind(screen, column, row, &self.typed) => {
                // Nothing typed yet: it is the program that says whether it would be text.
                match self.typed.is_empty() && !ide::takes_text(self.core, self.pane) {
                    true => Stand::Elsewhere,
                    false => Stand::Behind,
                }
            }
            _ => Stand::Elsewhere,
        })
    }

    /// Makes of what was typed `text`: from where they part, one is taken back and the other
    /// typed.
    fn retype(&mut self, text: &str) -> Result<(), String> {
        let same = self
            .typed
            .chars()
            .zip(text.chars())
            .take_while(|(before, now)| before == now)
            .count();
        let stale = self.typed.chars().count() - same;
        if stale > 0 {
            let count = stale.to_string();
            let back = ["send-keys", "-t", self.pane, "-N", &count, "BSpace"];
            ide::run(self.core, &back)?;
        }
        let new: String = text.chars().skip(same).collect();
        if !new.is_empty() {
            ide::tmux(self.core)
                .send_keys_literal(self.pane, &new)
                .map_err(|error| error.to_string())?;
        }
        text.clone_into(&mut self.typed);
        Ok(())
    }
}

/// `text` without what a prompt adds where it breaks a line: blanks, and the lines of its box.
fn bare(text: &str) -> Vec<char> {
    text.chars()
        .filter(|letter| !letter.is_whitespace() && !('\u{2500}'..='\u{257f}').contains(letter))
        .collect()
}

/// Whether `typed` stands right before the cursor at `column` and `row` of `screen`.
fn stands_behind(screen: &str, column: usize, row: usize, typed: &str) -> bool {
    let above = screen.lines().take(row).collect::<String>();
    let line = screen.lines().nth(row).unwrap_or_default();
    let before = bare(&(above + &line.chars().take(column).collect::<String>()));
    let typed = bare(typed);
    before.ends_with(&typed)
        || (typed.len() > TAIL_CHARACTERS
            && before.ends_with(&typed[typed.len() - TAIL_CHARACTERS..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_typed_stands_behind_the_cursor_until_someone_else_touches_it() {
        let screen = "│ ❯ mine Spawn a   │\n│   developer      │\n  status";
        assert!(stands_behind(screen, 13, 1, "Spawn a developer"));
        assert!(!stands_behind(screen, 12, 1, "Spawn a developer"), "moved");
        assert!(
            !stands_behind(screen, 13, 1, "Spawn the developer"),
            "edited"
        );
        assert!(!stands_behind("❯ ", 2, 0, "Spawn a developer"), "sent");
        assert!(stands_behind("❯ mine", 6, 0, ""), "nothing typed yet");
    }

    #[test]
    fn a_text_longer_than_its_prompt_is_known_by_its_end() {
        let typed = "word ".repeat(100);
        let shown = "word ".repeat(60);
        assert!(stands_behind(&shown, 300, 0, &typed));
        assert!(!stands_behind(&shown, 299, 0, &format!("{typed}end")));
    }

    #[test]
    fn a_letter_made_of_two_is_not_taken_back() {
        // Its two characters are one cell, and one press of the key that takes back.
        assert!(!stands_behind("ko\u{301}t", 3, 0, "ko\u{301}t"));
    }
}
