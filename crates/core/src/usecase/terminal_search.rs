//! Bounded search of semantic terminal cells, shared by the daemon and TUI.

use super::vt_screen::{
    ActiveBuffer, Cell, Geometry, ScreenCheckpoint, compose_same_width, is_zero_width_mark,
    row_text,
};
use crate::domain::id::{SessionId, TerminalRef, WorkspaceId};
use serde::{Deserialize, Serialize};

pub const QUERY_MAX: usize = 256;
pub const TERMINALS_MAX: usize = 64;
pub const MATCHES_MAX: usize = 100;
pub const ROWS_MAX: usize = 20_000;
pub const BYTES_MAX: usize = 2 * 1024 * 1024;
const CONTEXT_MAX: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchTerminalKind {
    Agent,
    Terminal,
}

/// An exact snapshot location. Changes after observation never retarget a hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputMatch {
    pub row: usize,
    pub column: usize,
    pub end_column: usize,
    pub before: String,
    pub text: String,
    pub after: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSearchResult {
    pub terminal: TerminalRef,
    pub kind: SearchTerminalKind,
    pub output_offset: u64,
    pub geometry: Geometry,
    pub buffer: ActiveBuffer,
    pub origin: u64,
    pub retained_rows: usize,
    pub scanned_rows: usize,
    pub exited: bool,
    pub limited: bool,
    pub unavailable: bool,
    pub matches: Vec<OutputMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceOutputSearch {
    pub workspace: WorkspaceId,
    /// Echoed scope lets a scoped client detect older daemons that ignore it.
    #[serde(default)]
    pub session: Option<SessionId>,
    pub query: String,
    pub terminals: Vec<TerminalSearchResult>,
    pub omitted_terminals: usize,
}

/// One workspace request has a shared work and response budget.
#[derive(Debug, Default)]
pub struct SearchBudget {
    rows: usize,
    bytes: usize,
    matches: usize,
}

impl SearchBudget {
    #[must_use]
    pub const fn exhausted(&self) -> bool {
        self.rows >= ROWS_MAX || self.bytes >= BYTES_MAX || self.matches >= MATCHES_MAX
    }
}

#[must_use]
pub fn valid_query(query: &str) -> bool {
    !query.is_empty() && query.chars().count() <= QUERY_MAX && !query.chars().any(char::is_control)
}

/// Apply the same pairwise composition as the VT, so a decomposed query also
/// matches the displayed form. Leave other scalars and the wire query intact.
#[must_use]
pub fn composed_query(query: &str) -> String {
    let mut text = String::with_capacity(query.len());
    for ch in query.chars() {
        if is_zero_width_mark(ch)
            && let Some(base) = text.chars().next_back()
            && let Some(composed) = compose_same_width(base, ch)
        {
            text.pop();
            text.push(composed);
        } else {
            text.push(ch);
        }
    }
    text
}

impl TerminalSearchResult {
    #[must_use]
    pub fn unavailable(terminal: TerminalRef, kind: SearchTerminalKind) -> Self {
        Self {
            terminal,
            kind,
            output_offset: 0,
            geometry: Geometry { rows: 0, cols: 0 },
            buffer: ActiveBuffer::Primary,
            origin: 0,
            retained_rows: 0,
            scanned_rows: 0,
            exited: false,
            limited: false,
            unavailable: true,
            matches: Vec::new(),
        }
    }

    /// Search the rendered cells. Escape sequences and hidden OSC payloads are
    /// absent, while columns remain terminal-cell coordinates (including CJK).
    pub fn search(
        &mut self,
        checkpoint: &ScreenCheckpoint,
        query: &str,
        budget: &mut SearchBudget,
    ) {
        if checkpoint.validate().is_err() || !valid_query(query) {
            return;
        }
        let query = composed_query(query);
        let cols = checkpoint.geometry.cols as usize;
        let active_buffer = checkpoint.alternate.as_ref().unwrap_or(&checkpoint.primary);
        self.unavailable = false;
        self.geometry = checkpoint.geometry;
        self.buffer = checkpoint.active;
        self.origin = active_buffer.scrollback_origin;
        self.retained_rows = active_buffer.scrollback.len() + active_buffer.grid.len();
        self.limited = self.origin > 0;
        // Validate once without materializing a full `VtScreen`; decode only
        // each scanned row (unstyled) up to the shared budget.
        for row in 0..self.retained_rows {
            let cells = decoded_row_cells(active_buffer, row, cols);
            let bytes = cells.iter().map(cell_bytes).sum::<usize>();
            if budget.exhausted() || budget.bytes.saturating_add(bytes) > BYTES_MAX {
                self.limited = true;
                break;
            }
            budget.rows += 1;
            budget.bytes += bytes;
            self.scanned_rows += 1;
            let text = cells_text(&cells);
            // A partial hit ending inside a marked cell may overlap the next
            // whole-cell hit. Only skip past matches that we actually accept.
            // Starts and ends each advance monotonically, but independently.
            let mut start_column = cell_columns(&cells);
            let mut end_column = cell_columns(&cells);
            let mut next = 0;
            while let Some(offset) = text[next..].find(&query) {
                let byte = next + offset;
                let (Some(column), Some(end)) =
                    (start_column(byte), end_column(byte + query.len()))
                else {
                    next = text.ceil_char_boundary(byte + 1);
                    continue;
                };
                if budget.matches >= MATCHES_MAX {
                    self.limited = true;
                    break;
                }
                next = byte + query.len();
                self.matches.push(OutputMatch {
                    row,
                    column,
                    end_column: end.saturating_sub(1),
                    before: row.checked_sub(1).map_or_else(String::new, |prev| {
                        context(&cells_text(&decoded_row_cells(active_buffer, prev, cols)))
                    }),
                    text: match_context(&text, byte, query.len()),
                    after: if row + 1 < self.retained_rows {
                        context(&cells_text(&decoded_row_cells(
                            active_buffer,
                            row + 1,
                            cols,
                        )))
                    } else {
                        String::new()
                    },
                });
                budget.matches += 1;
            }
        }
    }
}

fn cell_bytes(cell: &Cell) -> usize {
    cell.chars().map(char::len_utf8).sum()
}

// The grid owns column widths. A byte offset inside a cell (e.g. between the
// base and an accent) cannot be selected independently by the TUI. Match
// endpoints arrive in order, so each cursor scans a cell at most once.
fn cell_columns(cells: &[Cell]) -> impl FnMut(usize) -> Option<usize> {
    let (mut byte, mut column) = (0, 0);
    move |target| {
        while column < cells.len() && (byte < target || cells[column].continuation()) {
            if !cells[column].continuation() {
                byte += cell_bytes(&cells[column]);
            }
            column += 1;
        }
        (byte == target).then_some(column)
    }
}

fn decoded_row_cells(
    buffer: &super::vt_screen::BufferCheckpoint,
    row: usize,
    cols: usize,
) -> Vec<Cell> {
    let checkpoint_row = buffer
        .scrollback
        .get(row)
        .unwrap_or_else(|| &buffer.grid[row - buffer.scrollback.len()]);
    super::vt_screen::decode_validated_row_unstyled(checkpoint_row, cols)
}

fn cells_text(cells: &[Cell]) -> String {
    row_text(cells).trim_end_matches(' ').to_owned()
}

fn match_context(text: &str, byte: usize, len: usize) -> String {
    let before = text[..byte].chars().rev().take(80).collect::<Vec<_>>();
    let after = &text[byte + len..];
    format!(
        "{}{}{}{}{}",
        if text[..byte].chars().count() > 80 {
            "…"
        } else {
            ""
        },
        before.into_iter().rev().collect::<String>(),
        &text[byte..byte + len],
        after.chars().take(80).collect::<String>(),
        if after.chars().count() > 80 {
            "…"
        } else {
            ""
        }
    )
}

fn context(text: &str) -> String {
    text.chars().take(CONTEXT_MAX).collect()
}

#[cfg(test)]
mod tests;
