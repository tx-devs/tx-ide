//! The settings panel a tool opens with `C`, a drawer over the bottom of its screen: every
//! declared [`Setting`] under its section, the saved value beside it and the cursor row's
//! description below. Changes made here are lasting:
//! the panel hands each override back as [`Action::Set`] and each return to a default as
//! [`Action::Reset`], so `config.yaml` keeps only overrides.
//!
//! Keys: j/k move; space flips a toggle or steps a choice, h/l step a choice back or forward;
//! on a several-choices row space opens its checklist (space checks, Enter or Esc go back);
//! d restores the default; e edits the file by hand; Enter, Esc, `C` or q close.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect;
use ratatui_core::style::{Modifier, Style};
use serde_json::Value;

use crate::settings::{Kind, Setting, Values, display, value_of};
use crate::theme::{Role, active};

const HINT: &str = "j/k move  space change  h/l step  d default  e edit file  Enter/Esc close";
const LIST_HINT: &str = "j/k move  space check  Esc back";
const LABEL_WIDTH: usize = 22;

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Stay,
    Close,
    /// Save `key: value` and apply it.
    Set(&'static str, Value),
    /// Remove `key` from `config.yaml` and restore its default.
    Reset(&'static str),
    /// Suspend and open the config file in the operator's editor.
    Edit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Panel {
    /// Row index into the declared settings.
    pub cursor: usize,
    /// The open checklist of a several-choices row: the cursor among its options.
    pub list: Option<usize>,
}

fn options(setting: &Setting) -> &[String] {
    match &setting.kind {
        Kind::Toggle => &[],
        Kind::Choice(options) | Kind::Several(options) => options,
    }
}

fn set_or_reset(setting: &Setting, next: Value) -> Action {
    if next == setting.default {
        Action::Reset(setting.key)
    } else {
        Action::Set(setting.key, next)
    }
}

/// The checklist's rows: the declared options, then any value saved outside them.
fn checklist(setting: &Setting, value: &Value) -> Vec<String> {
    let mut rows = options(setting).to_vec();
    for item in value.as_array().into_iter().flatten() {
        let item = item
            .as_str()
            .expect("several choices are strings")
            .to_owned();
        if !rows.contains(&item) {
            rows.push(item);
        }
    }
    rows
}

impl Panel {
    pub fn handle_key(&mut self, key: KeyEvent, settings: &[Setting], values: &Values) -> Action {
        let setting = &settings[self.cursor];
        let value = value_of(settings, values, setting.key);
        if let Some(position) = self.list {
            let rows = checklist(setting, value);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => self.list = None,
                KeyCode::Char('j') | KeyCode::Down => {
                    self.list = Some((position + 1).min(rows.len().saturating_sub(1)));
                }
                KeyCode::Char('k') | KeyCode::Up => self.list = Some(position.saturating_sub(1)),
                KeyCode::Char(' ') if !rows.is_empty() => {
                    let item = Value::String(rows[position].clone());
                    let mut chosen = value.as_array().cloned().unwrap_or_default();
                    match chosen.iter().position(|existing| *existing == item) {
                        Some(index) => {
                            chosen.remove(index);
                        }
                        None => chosen.push(item),
                    }
                    return set_or_reset(setting, Value::Array(chosen));
                }
                _ => {}
            }
            return Action::Stay;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | 'C') => Action::Close,
            KeyCode::Char('j') | KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(settings.len() - 1);
                Action::Stay
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                Action::Stay
            }
            KeyCode::Char('e') => Action::Edit,
            KeyCode::Char('d') if values.contains_key(setting.key) => Action::Reset(setting.key),
            KeyCode::Char(' ') | KeyCode::Char('l') | KeyCode::Right => {
                self.change(setting, value, 1)
            }
            KeyCode::Char('h') | KeyCode::Left => self.change(setting, value, -1),
            _ => Action::Stay,
        }
    }

    fn change(&mut self, setting: &Setting, value: &Value, step: i64) -> Action {
        match &setting.kind {
            Kind::Toggle => {
                set_or_reset(setting, Value::Bool(!value.as_bool().expect("a bool")))
            }
            Kind::Choice(options) => {
                let count = options.len() as i64;
                let next = match options
                    .iter()
                    .position(|option| Some(option.as_str()) == value.as_str())
                {
                    Some(current) => (current as i64 + step).rem_euclid(count),
                    // a value written by hand: the first option either way
                    None => 0,
                } as usize;
                set_or_reset(setting, Value::String(options[next].clone()))
            }
            Kind::Several(_) if step > 0 => {
                self.list = Some(0);
                Action::Stay
            }
            Kind::Several(_) => Action::Stay,
        }
    }

    /// The panel's text rows: section headings, settings and an open checklist's options,
    /// each with its style and whether the cursor is on it.
    fn lines(
        &self,
        settings: &[Setting],
        values: &Values,
        notes: &BTreeMap<&str, String>,
    ) -> Vec<(String, Style, bool)> {
        let theme = active();
        let text = theme.style(Role::Text);
        let heading = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
        let mut lines = Vec::new();
        let mut section = "";
        for (index, setting) in settings.iter().enumerate() {
            if setting.section != section {
                section = setting.section;
                lines.push((section.to_uppercase(), heading, false));
            }
            let value = value_of(settings, values, setting.key);
            let mut row = format!(
                "  {:<width$} {}",
                setting.label,
                display(value),
                width = LABEL_WIDTH
            );
            if let Some(note) = notes.get(setting.key) {
                row.push_str(&format!("   this run: {note}"));
            }
            let style = if *value != setting.default {
                text.add_modifier(Modifier::BOLD)
            } else {
                text
            };
            lines.push((row, style, index == self.cursor && self.list.is_none()));
            if index == self.cursor
                && let Some(position) = self.list
            {
                let chosen = value.as_array().cloned().unwrap_or_default();
                for (option_index, option) in checklist(setting, value).iter().enumerate() {
                    let mark = if chosen.contains(&Value::String(option.clone())) {
                        "[x]"
                    } else {
                        "[ ]"
                    };
                    lines.push((
                        format!("      {mark} {option}"),
                        text,
                        option_index == position,
                    ));
                }
            }
        }
        lines
    }

    /// Rows the panel needs to show everything: the title rule, its rows, a blank, the
    /// description and the key hint.
    pub fn height(
        &self,
        settings: &[Setting],
        values: &Values,
        notes: &BTreeMap<&str, String>,
    ) -> u16 {
        self.lines(settings, values, notes).len() as u16 + 4
    }

    /// Draw the panel over all of `area` (a tool gives it the bottom of its screen): a rule
    /// carrying the title, the rows, then the cursor row's description and the key hint.
    /// `notes` marks a setting whose value for this run differs from the saved one (a key or
    /// a flag changed it).
    pub fn render(
        &self,
        buffer: &mut Buffer,
        area: Rect,
        title: &str,
        settings: &[Setting],
        values: &Values,
        notes: &BTreeMap<&str, String>,
    ) {
        if area.height < 4 {
            return;
        }
        let theme = active();
        let muted = theme.style(Role::Muted);
        let heading = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
        let surface = theme.style(Role::Surface);
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    cell.reset();
                    cell.set_style(surface);
                }
            }
        }
        for x in area.x..area.x + area.width {
            buffer.set_string(x, area.y, "─", theme.style(Role::Rule));
        }
        buffer.set_stringn(
            area.x + 1,
            area.y,
            format!(" {title} "),
            usize::from(area.width.saturating_sub(2)),
            heading,
        );

        let lines = self.lines(settings, values, notes);
        let inner_width = usize::from(area.width.saturating_sub(2));
        let room = usize::from(area.height - 4);
        // keep the cursor row (or the open checklist's row) in view
        let focus = lines
            .iter()
            .position(|(_, _, focused)| *focused)
            .unwrap_or(0);
        let scroll = focus.saturating_sub(room.saturating_sub(1));
        // the cursor row: a `›` in its indent and bold text, no fill
        let marker = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
        for (offset, (line, style, focused)) in lines.iter().skip(scroll).take(room).enumerate() {
            let y = area.y + 1 + offset as u16;
            if *focused {
                buffer.set_stringn(
                    area.x + 1,
                    y,
                    line,
                    inner_width,
                    style.add_modifier(Modifier::BOLD),
                );
                let indent = line.len() - line.trim_start().len();
                buffer.set_string(area.x + 1 + indent as u16 - 2, y, "›", marker);
            } else {
                buffer.set_stringn(area.x + 1, y, line, inner_width, *style);
            }
        }
        let bottom = area.y + area.height - 1;
        let description = settings[self.cursor].description;
        let hint = if self.list.is_some() { LIST_HINT } else { HINT };
        buffer.set_stringn(area.x + 1, bottom - 1, description, inner_width, muted);
        buffer.set_stringn(area.x + 1, bottom, hint, inner_width, muted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_settings() -> Vec<Setting> {
        vec![
            Setting {
                key: "arrows",
                section: "view",
                label: "Arrows",
                description: "Show arrows.",
                kind: Kind::Toggle,
                default: Value::Bool(true),
            },
            Setting {
                key: "window",
                section: "view",
                label: "Window",
                description: "Observation window.",
                kind: Kind::Choice(vec!["30m".to_owned(), "1h".to_owned()]),
                default: Value::from("30m"),
            },
        ]
    }

    #[test]
    fn default_key_and_returning_to_default_emit_reset() {
        let settings = sample_settings();
        let mut panel = Panel::default();
        let mut saved = Values::new();

        // `d` does nothing when the key is not saved.
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char('d')), &settings, &saved),
            Action::Stay
        );

        // Changing away from default sets; changing back resets.
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char(' ')), &settings, &saved),
            Action::Set("arrows", Value::Bool(false))
        );
        saved.insert("arrows".to_owned(), Value::Bool(false));
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char(' ')), &settings, &saved),
            Action::Reset("arrows")
        );
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char('d')), &settings, &saved),
            Action::Reset("arrows")
        );

        // Even a redundant saved value equal to default is removable with `d`.
        saved.insert("window".to_owned(), Value::from("30m"));
        panel.cursor = 1;
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char('d')), &settings, &saved),
            Action::Reset("window")
        );
    }
}
