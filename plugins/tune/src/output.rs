//! What both subcommands print with. A report is one serde value: `--json` prints it, and the
//! text is rendered from the same value, so the two cannot disagree. A figure that was not
//! measured is `null` in JSON and left out of the text, never 0.

use serde::Serialize;
use tx_core::{VerbError, VerbIo};

/// `text` on standard output.
pub fn text(io: &mut VerbIo<'_>, text: &str) -> Result<(), VerbError> {
    io.stdout
        .write_all(text.as_bytes())
        .map_err(|error| VerbError::Failed(format!("write: {error}")))
}

/// `report` on standard output: one pretty-printed JSON value and a newline.
pub fn json<T: Serialize>(io: &mut VerbIo<'_>, report: &T) -> Result<(), VerbError> {
    let mut rendered = serde_json::to_string_pretty(report)
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    rendered.push('\n');
    text(io, &rendered)
}

/// `1234567` as `1,234,567`.
pub fn thousands(number: u64) -> String {
    let digits = number.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// `part` of `whole` as a whole percent, `53%`; `0%` of nothing.
pub fn percent(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "0%".to_owned();
    }
    format!("{}%", (part * 100 + whole / 2) / whole)
}

/// Milliseconds as a person reads them: `850ms`, `4.2s`, `42s`, `9m 43s`, `1h 02m`.
pub fn duration(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    match milliseconds {
        0..1000 => format!("{milliseconds}ms"),
        1000..10_000 => format!("{}.{}s", seconds, (milliseconds % 1000) / 100),
        10_000..60_000 => format!("{seconds}s"),
        60_000..3_600_000 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60),
    }
}

/// How a column of a [`Table`] is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// Rows of cells in columns as wide as their widest cell, two spaces apart. A row with fewer
/// cells than there are columns leaves the rest empty; trailing spaces are not written.
#[derive(Clone, Debug)]
pub struct Table {
    columns: Vec<Align>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(columns: impl IntoIterator<Item = Align>) -> Self {
        Self {
            columns: columns.into_iter().collect(),
            rows: Vec::new(),
        }
    }

    pub fn row<I, S>(&mut self, cells: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rows.push(cells.into_iter().map(Into::into).collect());
    }

    pub fn render(&self) -> String {
        let width = |column: usize| {
            self.rows
                .iter()
                .filter_map(|row| row.get(column))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        };
        let widths: Vec<usize> = (0..self.columns.len()).map(width).collect();
        let mut rendered = String::new();
        for row in &self.rows {
            let mut line = String::new();
            for (column, cell) in row.iter().enumerate() {
                if column > 0 {
                    line.push_str("  ");
                }
                let padding = " ".repeat(widths[column] - cell.chars().count());
                match self.columns[column] {
                    Align::Left => {
                        line.push_str(cell);
                        line.push_str(&padding);
                    }
                    Align::Right => {
                        line.push_str(&padding);
                        line.push_str(cell);
                    }
                }
            }
            rendered.push_str(line.trim_end());
            rendered.push('\n');
        }
        rendered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_groups_by_three() {
        for (number, expected) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (39_379, "39,379"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(thousands(number), expected);
        }
    }

    #[test]
    fn percent_rounds_to_a_whole_and_nothing_is_zero() {
        assert_eq!(percent(20_890, 39_349), "53%");
        assert_eq!(percent(1, 3), "33%");
        assert_eq!(percent(2, 3), "67%");
        assert_eq!(percent(5, 0), "0%");
    }

    #[test]
    fn duration_picks_the_unit_a_person_would() {
        for (milliseconds, expected) in [
            (850, "850ms"),
            (4_250, "4.2s"),
            (42_900, "42s"),
            (583_200, "9m 43s"),
            (3_725_000, "1h 02m"),
        ] {
            assert_eq!(duration(milliseconds), expected);
        }
    }

    #[test]
    fn a_table_aligns_its_columns_and_trims_the_line_ends() {
        let mut table = Table::new([Align::Left, Align::Right, Align::Right]);
        table.row(["tools (9)", "20,890", "53%"]);
        table.row(["  Read", "1,965"]);
        assert_eq!(
            table.render(),
            "tools (9)  20,890  53%\n  Read      1,965\n"
        );
    }
}
