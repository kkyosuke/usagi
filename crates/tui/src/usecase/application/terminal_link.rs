//! Pure `http(s)` URL detection and validation over the ANSI-free terminal grid.
//!
//! The daemon streams raw PTY bytes that the shared core
//! [`VtScreen`](usagi_core::usecase::vt_screen::VtScreen) decodes into a
//! character grid; its
//! [`cells`](usagi_core::usecase::vt_screen::VtScreen::cells) and
//! [`cells_with_scrollback`](usagi_core::usecase::vt_screen::VtScreen::cells_with_scrollback)
//! projections hand this module one `String` per row with the ANSI styling and
//! wide-glyph continuation cells already stripped. From that grid this module:
//!
//! - [`url_at`] reads the grid around a clicked cell and, when the cell sits on
//!   an `http(s)` URL, lifts the link out as text (a URL wrapped across rows is
//!   stitched back into one string), so a click anywhere along it opens the
//!   whole link.
//! - [`link_cells`] runs the same detection over the whole grid once, returning
//!   every cell that sits on a URL so the renderer can underline links.
//! - [`validate_url`] is the defense-in-depth gate a browser launcher
//!   runs on a detected string before spawning: it re-checks the scheme
//!   allowlist and rejects any control character, escape, newline, or space, so
//!   an ANSI/terminal-control sequence can never reach a browser argument.
//!
//! This is the pure core of the click-to-open feature. The mouse hit-test and
//! selection-drag coexistence live in presentation; everything here is pure and
//! unit-tested against plain row strings.
//!
//! Because [`cells`](usagi_core::usecase::vt_screen::VtScreen::cells) drops the
//! per-row wrap flag, a logical line is reconstructed from the grid width: a row
//! whose last display column is non-blank is taken to wrap into the next. Agent
//! TUIs (Claude Code, for one) also wrap their own output before it reaches the
//! terminal, breaking a long link at their width and indenting the
//! continuation; a row that reaches the right edge on a URL character followed
//! by a row whose first non-blank character is a URL character is therefore
//! joined with the indentation skipped. A line whose real content happens to
//! reach the right edge is consequently joined with the row below, the one
//! ambiguity of working from the rendered grid rather than the decoder's wrap
//! bit.
//! Bordered tables are projected into separate cell grids first, excluding the
//! borders and one column of padding on either side. Wrapping is then inferred
//! within each cell, without joining neighbouring columns or table sections.

use std::collections::HashSet;
use std::ops::Range;

use unicode_width::UnicodeWidthChar;

use super::terminal_selection::TerminalPoint;

/// The URL schemes detection recognises. Restricted to `http(s)` so an ordinary
/// word (or a bare `host:port`) is never mistaken for a link to open.
const SCHEMES: [&str; 2] = ["https://", "http://"];

/// How many blank columns an app-wrapped row may leave at its right edge and
/// still count as having reached it. Agent TUIs that wrap their own output
/// (rather than relying on terminal auto-wrap) may keep the final column free.
const EDGE_SLACK: usize = 1;

/// The terminal grid expanded to one `char` per display column.
///
/// [`cells`](usagi_core::usecase::vt_screen::VtScreen::cells) already dropped
/// wide-glyph continuation cells, so a wide glyph is one `char` spanning two
/// columns. Re-expanding to a column per cell lets a click column index straight
/// into a row and keeps wrapped rows aligned when they are joined.
struct Columns {
    rows: Vec<Vec<char>>,
    width: usize,
    // Table cell padding is already removed; remaining blanks separate tokens.
    indented_wrap: bool,
}

/// How row `r` connects to row `r + 1` when logical lines are rebuilt.
enum Boundary {
    /// The rows belong to different logical lines.
    Break,
    /// Terminal auto-wrap: the rows are joined column-for-column.
    Wrap,
    /// An app-side wrap: an agent TUI broke a long token at its own width and
    /// indented the continuation. Row `r` is kept up to column `end` and row
    /// `r + 1` resumes at column `indent`, so the token is joined without the
    /// trailing blanks and continuation indent in between.
    Continue { end: usize, indent: usize },
}

impl Columns {
    /// How `row` connects to the next one. Without the decoder's wrap bit this is
    /// inferred from the grid:
    ///
    /// - When `row` reaches the right edge (within [`EDGE_SLACK`]) on a URL
    ///   character and the next row's first non-blank character, after any
    ///   indentation, is also a URL character, the token continues there
    ///   ([`Boundary::Continue`]). This is how agent TUIs such as Claude Code
    ///   hard-wrap a long link under a hanging indent.
    /// - Otherwise a non-blank final column marks terminal auto-wrap
    ///   ([`Boundary::Wrap`]).
    fn boundary(&self, row: usize) -> Boundary {
        let cur = &self.rows[row];
        let next = &self.rows[row + 1];
        let last = cur.iter().rposition(|&ch| ch != ' ');
        let first = next.iter().position(|&ch| ch != ' ');
        if let (Some(last), Some(first)) = (last, first)
            && self.indented_wrap
            && last + 1 + EDGE_SLACK >= self.width
            && is_url_char(cur[last])
            && is_url_char(next[first])
        {
            return Boundary::Continue {
                end: last + 1,
                indent: first,
            };
        }
        if cur.last().is_some_and(|&ch| ch != ' ') {
            Boundary::Wrap
        } else {
            Boundary::Break
        }
    }

    /// Rebuild the logical lines of the grid, each as its chars plus the grid
    /// cell every char came from.
    fn lines(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut line = Line::default();
        let mut begin = 0;
        for row in 0..self.rows.len() {
            let boundary = if row + 1 < self.rows.len() {
                self.boundary(row)
            } else {
                Boundary::Break
            };
            let (end, next_begin, ends_line) = match boundary {
                Boundary::Break => (self.width, 0, true),
                Boundary::Wrap => (self.width, 0, false),
                Boundary::Continue { end, indent } => (end, indent, false),
            };
            line.chars.extend_from_slice(&self.rows[row][begin..end]);
            line.cells
                .extend((begin..end).map(|column| TerminalPoint { row, column }));
            if ends_line {
                lines.push(std::mem::take(&mut line));
            }
            begin = next_begin;
        }
        lines
    }
}

/// One logical line: its chars and, index for index, the grid cell each came
/// from. Cells skipped while joining an app-side wrap have no entry.
#[derive(Default)]
struct Line {
    chars: Vec<char>,
    cells: Vec<TerminalPoint>,
}

/// An uncomposed accent shares the preceding cell in the decoded grid.
fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(1)
}

/// Expand `viewport` rows into a per-display-column grid. The width is the widest
/// row's display width, which for a real `cells()` projection is the terminal
/// column count every row is padded to.
fn expand(viewport: &[String]) -> Columns {
    let width = viewport
        .iter()
        .map(|row| row.chars().map(char_width).sum())
        .max()
        .unwrap_or(0);
    let rows = viewport.iter().map(|row| columns_of(row, width)).collect();
    Columns {
        rows,
        width,
        indented_wrap: true,
    }
}

/// One `char` per display column for a single row, padded or clipped to `width`.
fn columns_of(row: &str, width: usize) -> Vec<char> {
    let mut cols = Vec::with_capacity(width);
    for ch in row.chars() {
        let columns = char_width(ch);
        if columns == 0 {
            // A decorated ASCII letter is no longer an ASCII URL character.
            // Keep this cell out of links without shifting later hit targets.
            if let Some(previous) = cols.last_mut() {
                *previous = ch;
            }
            continue;
        }
        cols.push(ch);
        // A wide glyph's trailing column(s) carry no character of their own; a
        // blank keeps them out of any URL run by representing the wide-glyph
        // continuation cell explicitly.
        cols.extend(std::iter::repeat_n(' ', columns - 1));
    }
    cols.truncate(width);
    cols.resize(width, ' ');
    cols
}

fn is_table_border(row: &[char], index: usize) -> bool {
    match row[index] {
        '│' | '┃' | '║' => true,
        '|' => {
            let left_padded = index == 0 || row[index - 1] == ' ';
            let right_padded = index + 1 == row.len() || row[index + 1] == ' ';
            left_padded && right_padded
        }
        _ => false,
    }
}

/// Content ranges between aligned vertical table borders, with the conventional
/// single space of cell padding removed. Requiring both padding columns keeps
/// a pipe embedded in a URL from being treated as a table boundary.
fn table_ranges(row: &[char]) -> Vec<Range<usize>> {
    let borders: Vec<_> = (0..row.len())
        .filter(|&index| is_table_border(row, index))
        .collect();
    borders
        .windows(2)
        .filter_map(|pair| {
            let (left, right) = (pair[0], pair[1]);
            (right > left + 3 && row[left + 1] == ' ' && row[right - 1] == ' ')
                .then_some(left + 2..right - 1)
        })
        .collect()
}

/// Whether two rendered rows belong to the same bordered table section, so
/// windowed link scanning includes adjacent table rows.
#[must_use]
pub fn table_rows_connect(upper: &str, lower: &str) -> bool {
    let width = upper
        .chars()
        .map(char_width)
        .sum::<usize>()
        .max(lower.chars().map(char_width).sum());
    if width == 0 {
        return false;
    }
    let upper_ranges = table_ranges(&columns_of(upper, width));
    !upper_ranges.is_empty() && upper_ranges == table_ranges(&columns_of(lower, width))
}

/// Independent rectangular grids plus their original viewport origin. Table
/// content is blanked in the ordinary grid so it cannot also yield a truncated
/// URL through the full-terminal-width detector.
fn link_regions(viewport: &[String]) -> Vec<(Columns, TerminalPoint)> {
    let mut grid = expand(viewport);
    let mut regions = Vec::new();
    let mut row = 0;
    while row < grid.rows.len() {
        let ranges = table_ranges(&grid.rows[row]);
        if ranges.is_empty() {
            row += 1;
            continue;
        }
        let mut end = row + 1;
        while end < grid.rows.len() && table_ranges(&grid.rows[end]) == ranges {
            end += 1;
        }
        for range in ranges {
            let rows = grid.rows[row..end]
                .iter_mut()
                .map(|line| {
                    let content = line[range.clone()].to_vec();
                    line[range.clone()].fill(' ');
                    content
                })
                .collect();
            regions.push((
                Columns {
                    rows,
                    width: range.len(),
                    indented_wrap: false,
                },
                TerminalPoint {
                    row,
                    column: range.start,
                },
            ));
        }
        row = end;
    }
    regions.push((grid, TerminalPoint { row: 0, column: 0 }));
    regions
}

/// Detect the `http(s)` URL the cell at `point` sits on, returning it as text, or
/// `None` when the cell is blank or not part of a URL. A URL that wrapped onto
/// the next row(s) is stitched back together, so a click anywhere along it yields
/// the whole link.
#[must_use]
pub fn url_at(viewport: &[String], point: TerminalPoint) -> Option<String> {
    link_regions(viewport)
        .into_iter()
        .find_map(|(grid, origin)| {
            let point = TerminalPoint {
                row: point.row.checked_sub(origin.row)?,
                column: point.column.checked_sub(origin.column)?,
            };
            grid_url_at(&grid, point)
        })
}

fn grid_url_at(grid: &Columns, point: TerminalPoint) -> Option<String> {
    if grid.width == 0 || point.row >= grid.rows.len() || point.column >= grid.width {
        return None;
    }
    grid.lines().into_iter().find_map(|line| {
        let idx = line.cells.iter().position(|&cell| cell == point)?;
        url_in_chars(&line.chars, idx)
    })
}

/// Every grid cell that sits on an `http(s)` URL, so the renderer can underline
/// links to mark them clickable. Each logical line is scanned once.
#[must_use]
pub fn link_cells(viewport: &[String]) -> HashSet<TerminalPoint> {
    let mut cells = HashSet::new();
    for (grid, origin) in link_regions(viewport) {
        cells.extend(
            grid_link_cells(&grid)
                .into_iter()
                .map(|point| TerminalPoint {
                    row: point.row + origin.row,
                    column: point.column + origin.column,
                }),
        );
    }
    cells
}

fn grid_link_cells(grid: &Columns) -> HashSet<TerminalPoint> {
    let mut cells = HashSet::new();
    if grid.width == 0 {
        return cells;
    }
    for line in grid.lines() {
        for span in url_spans(&line.chars) {
            cells.extend(span.map(|index| line.cells[index]));
        }
    }
    cells
}

/// Find the `http(s)` URL covering index `idx` in the flattened line `chars`, or
/// `None` when `idx` is blank or the click lands outside any URL (on the text
/// before a scheme or on trimmed trailing punctuation).
fn url_in_chars(chars: &[char], idx: usize) -> Option<String> {
    if chars[idx].is_whitespace() {
        return None;
    }
    let span = url_spans(chars).into_iter().find(|s| s.contains(&idx))?;
    Some(chars[span].iter().collect())
}

/// Every `http(s)` URL in the flattened line `chars`, as half-open char-index
/// ranges. Within each maximal whitespace-free run, every scheme occurrence
/// starts a candidate link (dropping any leading `(` or stray prefix) and runs
/// to the first non-URL character (a CJK glyph or full-width punctuation butted
/// against it with no space) with trailing prose punctuation then trimmed. A
/// bare scheme with no host is skipped.
fn url_spans(chars: &[char]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        // A URL never contains a space, so the link is somewhere inside this run.
        let run_start = i;
        let mut run_end = run_start;
        while run_end < chars.len() && !chars[run_end].is_whitespace() {
            run_end += 1;
        }
        let mut cursor = run_start;
        while let Some(scheme_off) =
            (cursor..run_end).find(|&j| SCHEMES.iter().any(|s| starts_with_at(chars, j, s)))
        {
            // A URL is ASCII, so it ends at the first character it cannot
            // contain. Japanese text often butts straight against a link with no
            // space (`…/350（補足）`), so without this the run would swallow
            // `（補足）`; stop at that `（` (and any CJK char) here.
            let mut url_end = scheme_off;
            while url_end < run_end && is_url_char(chars[url_end]) {
                url_end += 1;
            }
            let raw: String = chars[scheme_off..url_end].iter().collect();
            let url = trim_trailing(&raw);
            // A bare scheme with no host is not a link.
            if !SCHEMES.contains(&url) {
                spans.push(scheme_off..scheme_off + url.chars().count());
            }
            cursor = url_end;
        }
        i = run_end;
    }
    spans
}

/// Whether `c` can appear in a URL. URLs are ASCII, so this is the printable
/// ASCII range (letters, digits, and punctuation — no space, no controls). The
/// first character outside it — a CJK glyph or full-width punctuation such as
/// `（` / `、` / `。` glued to the link with no separating space — ends the URL.
fn is_url_char(c: char) -> bool {
    c.is_ascii_graphic()
}

/// Whether `chars[at..]` begins with `needle`.
fn starts_with_at(chars: &[char], at: usize, needle: &str) -> bool {
    needle
        .chars()
        .enumerate()
        .all(|(off, want)| chars.get(at + off) == Some(&want))
}

/// Trim the trailing punctuation a URL commonly butts up against in prose —
/// sentence marks and quotes always, and a closing bracket only when it is
/// unbalanced (so a Wikipedia-style `..._(disambiguation)` keeps its pair).
fn trim_trailing(url: &str) -> &str {
    let mut url = url;
    while let Some(last) = url.chars().last() {
        let trimmable = match last {
            ')' => count(url, ')') > count(url, '('),
            ']' => count(url, ']') > count(url, '['),
            '}' => count(url, '}') > count(url, '{'),
            '.' | ',' | ';' | ':' | '!' | '?' | '>' | '"' | '\'' | '`' => true,
            _ => false,
        };
        if !trimmable {
            break;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    url
}

/// How many times `c` appears in `s`.
fn count(s: &str, c: char) -> usize {
    s.chars().filter(|&ch| ch == c).count()
}

/// Why [`validate_url`] refused to open a detected candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlRejection {
    /// The candidate was empty.
    Empty,
    /// The scheme was not `http` or `https` (`javascript:`, `file:`, `data:`,
    /// `mailto:`, or any custom scheme).
    DisallowedScheme,
    /// A control character (`0x00`–`0x1F` / `0x7F`), including `ESC`, a carriage
    /// return, or a newline, was present.
    ControlCharacter,
    /// A whitespace character (a space or other Unicode whitespace) was present.
    Whitespace,
    /// A non-ASCII character was present (a URL to open is ASCII-only).
    NonAscii,
    /// Only the scheme was present, with no host after it.
    MissingHost,
}

/// Validate a detected candidate as an `http(s)` URL safe to hand to a browser,
/// returning the candidate unchanged when it passes.
///
/// Detection already restricts schemes to `http(s)` and characters to printable
/// ASCII, so a candidate from [`url_at`] always passes. This is the
/// defense-in-depth gate a launcher runs immediately before spawning, so an
/// ANSI escape, terminal-control byte, or non-`http(s)` scheme can never reach a
/// browser argument regardless of how the candidate was obtained.
///
/// # Errors
///
/// Returns the [`UrlRejection`] describing the first reason the candidate is not
/// a safe `http(s)` URL: an empty string, a disallowed scheme, an embedded
/// control character, whitespace, a non-ASCII character, or a missing host.
pub fn validate_url(candidate: &str) -> Result<&str, UrlRejection> {
    if candidate.is_empty() {
        return Err(UrlRejection::Empty);
    }
    let Some(scheme) = SCHEMES.iter().find(|s| candidate.starts_with(**s)) else {
        return Err(UrlRejection::DisallowedScheme);
    };
    for ch in candidate.chars() {
        if ch.is_control() {
            return Err(UrlRejection::ControlCharacter);
        }
        if ch.is_whitespace() {
            return Err(UrlRejection::Whitespace);
        }
        if !ch.is_ascii_graphic() {
            return Err(UrlRejection::NonAscii);
        }
    }
    if candidate.len() == scheme.len() {
        return Err(UrlRejection::MissingHost);
    }
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A viewport whose rows are padded to `cols` display columns, matching what
    /// [`VtScreen::cells`](usagi_core::usecase::vt_screen::VtScreen::cells)
    /// hands this module. Wrapping is inferred from a full final column, so
    /// padding a short line keeps it a standalone logical line.
    fn grid(cols: usize, lines: &[&str]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                let width: usize = line.chars().map(char_width).sum();
                let mut row = (*line).to_owned();
                row.push_str(&" ".repeat(cols.saturating_sub(width)));
                row
            })
            .collect()
    }

    fn at(row: usize, column: usize) -> TerminalPoint {
        TerminalPoint { row, column }
    }

    fn pairs(cells: HashSet<TerminalPoint>) -> HashSet<(usize, usize)> {
        cells.into_iter().map(|c| (c.row, c.column)).collect()
    }

    #[test]
    fn url_at_lifts_a_link_clicked_anywhere_along_it() {
        let view = grid(40, &["see https://example.com/x now"]);
        // Clicking the scheme, the host, and the path all return the whole URL.
        for col in 4..=24 {
            assert_eq!(
                url_at(&view, at(0, col)).as_deref(),
                Some("https://example.com/x"),
                "col {col}",
            );
        }
    }

    #[test]
    fn combining_marks_keep_click_columns_and_do_not_form_ascii_links() {
        assert_eq!(columns_of("\u{301}ab", 2), ['a', 'b']);
        let view = grid(32, &["q\u{301}界\u{301} https://example.org"]);
        assert_eq!(url_at(&view, at(0, 3)), None);
        assert_eq!(
            url_at(&view, at(0, 4)).as_deref(),
            Some("https://example.org")
        );
        assert!(link_cells(&view).contains(&at(0, 4)));
        assert_eq!(
            link_cells(&grid(32, &["h\u{301}ttps://example.org"])),
            HashSet::new()
        );
    }

    #[test]
    fn url_at_ignores_a_click_on_surrounding_text_or_blanks() {
        let view = grid(40, &["see https://example.com now"]);
        // The leading word, the space before the URL, and the trailing blank
        // padding are not links.
        assert_eq!(url_at(&view, at(0, 0)), None);
        assert_eq!(url_at(&view, at(0, 3)), None);
        assert_eq!(url_at(&view, at(0, 39)), None);
    }

    #[test]
    fn url_at_rejects_a_non_http_scheme() {
        // A bare `host:port` token is not opened.
        let view = grid(20, &["ftp://host:21/file"]);
        assert_eq!(url_at(&view, at(0, 2)), None);
    }

    #[test]
    fn url_at_stitches_a_url_wrapped_across_rows() {
        // The URL fills row 0 (16 cols, non-blank last column) and continues on
        // row 1, so it reads as one logical line.
        let view = grid(16, &["https://example.", "com/page"]);
        assert_eq!(
            url_at(&view, at(0, 0)).as_deref(),
            Some("https://example.com/page"),
        );
        assert_eq!(
            url_at(&view, at(1, 2)).as_deref(),
            Some("https://example.com/page"),
        );
    }

    #[test]
    fn url_at_stitches_a_url_wrapped_across_three_rows() {
        // Two full rows feed a third: `logical_end` must keep walking past the
        // second wrapped row, not stop at the first.
        let view = grid(8, &["https://", "example.", "com/page"]);
        assert_eq!(
            url_at(&view, at(2, 0)).as_deref(),
            Some("https://example.com/page"),
        );
    }

    #[test]
    fn url_at_stitches_a_url_an_agent_wrapped_under_a_hanging_indent() {
        // Claude Code hard-wraps a long link at its own width and indents the
        // continuation to the text column; the indent must not split the link.
        let view = grid(24, &["● see（https://ex.com/a/", "  runs/42)を確認"]);
        let want = Some("https://ex.com/a/runs/42");
        assert_eq!(url_at(&view, at(0, 8)).as_deref(), want);
        assert_eq!(url_at(&view, at(1, 3)).as_deref(), want);
        // The indentation itself and the trimmed `)` are not part of the link.
        assert_eq!(url_at(&view, at(1, 0)), None);
        assert_eq!(url_at(&view, at(1, 9)), None);
        let cells = pairs(link_cells(&view));
        assert!(cells.contains(&(0, 23)));
        assert!(cells.contains(&(1, 2)));
        assert!(!cells.contains(&(1, 1)));
    }

    #[test]
    fn an_agent_wrap_chains_across_several_indented_rows() {
        // A link long enough to span three rows: the middle row is both a
        // continuation (starting after its indent) and wrapped again at the edge.
        let view = grid(12, &["x https://a.", "  b.io/c/d/e", "  f/g 続き"]);
        let want = Some("https://a.b.io/c/d/ef/g");
        for point in [at(0, 2), at(1, 6), at(2, 3)] {
            assert_eq!(url_at(&view, point).as_deref(), want);
        }
        let cells = pairs(link_cells(&view));
        assert!(cells.contains(&(0, 11)) && cells.contains(&(1, 2)) && cells.contains(&(2, 4)));
        assert!(!cells.contains(&(1, 1)) && !cells.contains(&(2, 1)) && !cells.contains(&(2, 5)));
    }

    #[test]
    fn an_agent_wrap_may_leave_the_last_column_blank() {
        // Row 0 stops one column short of the edge (within the slack) and the
        // continuation is indented.
        let view = grid(16, &["https://example", "  .com/page"]);
        assert_eq!(
            url_at(&view, at(1, 4)).as_deref(),
            Some("https://example.com/page"),
        );
    }

    #[test]
    fn a_url_ending_short_of_the_edge_is_not_joined_with_the_next_row() {
        let view = grid(20, &["https://a.io", "  next"]);
        assert_eq!(url_at(&view, at(0, 2)).as_deref(), Some("https://a.io"));
        assert_eq!(url_at(&view, at(1, 3)), None);
    }

    #[test]
    fn an_edge_row_followed_by_non_url_text_keeps_the_url_whole() {
        // The next row opens with a CJK glyph after its indent, so it does not
        // continue the link; terminal auto-wrap still joins the rows, but the
        // indent separates them.
        let view = grid(12, &["https://a.io", "  続き"]);
        assert_eq!(url_at(&view, at(0, 0)).as_deref(), Some("https://a.io"));
        // A blank next row ends the logical line.
        let view = grid(12, &["https://a.io", ""]);
        assert_eq!(url_at(&view, at(0, 0)).as_deref(), Some("https://a.io"));
    }

    #[test]
    fn table_wrapped_pr_links_open_from_every_underlined_cell() {
        let first = "#1120 (https://github.com/Accel-Hack/kada";
        let second = "i-navi/pull/1120)";
        let url = "https://github.com/Accel-Hack/kadai-navi/pull/1120";
        for border in ['│', '┃', '║', '|'] {
            let view: Vec<_> = [first, second]
                .iter()
                .map(|content| {
                    format!(
                        "  {border} 日 {border} {content:width$} {border} https://other.test  {border}",
                        width = first.len()
                    )
                })
                .collect();
            // The wide glyph in the preceding column occupies two cells.
            let expected: HashSet<_> = (16..9 + first.len())
                .map(|column| at(0, column))
                .chain((9..9 + second.len() - 1).map(|column| at(1, column)))
                .chain((0..2).flat_map(|row| {
                    (12 + first.len()..30 + first.len()).map(move |column| at(row, column))
                }))
                .collect();
            // The other column's complete links are deliberately padded, so
            // they do not wrap into one another.
            let cells = link_cells(&view);
            assert_eq!(cells, expected, "{border}");
            for row in 0..view.len() {
                for column in 0..view[row].chars().map(char_width).sum() {
                    let point = at(row, column);
                    let expected_url = if !cells.contains(&point) {
                        None
                    } else if column < 9 + first.len() {
                        Some(url)
                    } else {
                        Some("https://other.test")
                    };
                    assert_eq!(url_at(&view, point).as_deref(), expected_url, "{point:?}");
                }
            }
        }
    }

    #[test]
    fn table_links_can_wrap_over_three_rows_and_split_the_scheme() {
        let view = grid(
            18,
            &[
                "│ https:/ │ text │",
                "│ /exampl │ more │",
                "│ e.test) │ end  │",
            ],
        );
        for point in [at(0, 2), at(1, 2), at(2, 6)] {
            assert_eq!(
                url_at(&view, point).as_deref(),
                Some("https://example.test")
            );
        }
        assert_eq!(url_at(&view, at(2, 8)), None);
    }

    #[test]
    fn table_links_stop_at_separators_blanks_and_changed_column_boundaries() {
        for next in [
            "├────────────────┤",
            "│                │",
            "│ tail            │",
            "ordinary text",
        ] {
            let view = grid(24, &["│ https://a.test │", next, "│ tail          │"]);
            assert_eq!(url_at(&view, at(0, 2)).as_deref(), Some("https://a.test"));
            assert_eq!(url_at(&view, at(2, 2)), None);
        }
    }

    #[test]
    fn table_projection_preserves_links_outside_tables_and_literal_url_pipes() {
        let view = grid(
            70,
            &["https://before.test │ https://cell.test  │ https://after.test"],
        );
        for url in [
            "https://before.test",
            "https://cell.test",
            "https://after.test",
        ] {
            let column = view[0][..view[0].find(url).unwrap()].chars().count();
            assert_eq!(url_at(&view, at(0, column)).as_deref(), Some(url));
        }
        let view = grid(50, &["https://example.test/a|b|c"]);
        assert_eq!(
            url_at(&view, at(0, 0)).as_deref(),
            Some("https://example.test/a|b|c")
        );
        // An unpadded interior `|` inside one cell (such as `a|b` or a regex)
        // must not change the table's column geometry relative to wrapped rows.
        let view = grid(
            32,
            &[
                "| https://example.test/long | a|b |",
                "| /path                     | c   |",
            ],
        );
        assert_eq!(
            url_at(&view, at(0, 2)).as_deref(),
            Some("https://example.test/long/path")
        );
        assert_eq!(
            url_at(&view, at(1, 2)).as_deref(),
            Some("https://example.test/long/path")
        );
        assert!(table_rows_connect(&view[0], &view[1]));
        assert!(!table_rows_connect("", ""));
        assert!(!table_rows_connect(&view[0], "ordinary text"));
    }

    #[test]
    fn url_at_returns_none_outside_the_grid_or_on_an_empty_viewport() {
        let view = grid(8, &["hi"]);
        assert_eq!(url_at(&view, at(9, 0)), None);
        assert_eq!(url_at(&view, at(0, 8)), None);
        // An empty viewport (zero width) yields no link and does not panic.
        assert_eq!(url_at(&[], at(0, 0)), None);
        assert_eq!(url_at(&[String::new()], at(0, 0)), None);
    }

    #[test]
    fn url_at_skips_a_wide_glyph_and_detects_the_url_after_it() {
        // The full-width "あ" occupies cols 0-1; its trailing column is blank, so
        // a click there finds no link, while the URL after it is detected.
        let view = grid(30, &["あ https://example.com"]);
        assert_eq!(url_at(&view, at(0, 1)), None);
        assert_eq!(
            url_at(&view, at(0, 3)).as_deref(),
            Some("https://example.com"),
        );
    }

    #[test]
    fn url_in_a_parenthesised_run_drops_the_wrapping_parens() {
        // "(https://example.com)" — the leading "(" is skipped to the scheme and
        // the unbalanced trailing ")" is trimmed.
        let view = grid(30, &["(https://example.com)"]);
        assert_eq!(
            url_at(&view, at(0, 5)).as_deref(),
            Some("https://example.com"),
        );
    }

    #[test]
    fn a_bare_scheme_with_no_host_is_not_a_link() {
        let view = grid(12, &["https://"]);
        assert_eq!(url_at(&view, at(0, 0)), None);
    }

    #[test]
    fn clicking_a_prefix_glued_to_a_url_does_not_open_the_prefix() {
        // "see:https://x.io" is one run; the scheme starts mid-run, so a click on
        // the "see:" part lands before the URL and opens nothing.
        let view = grid(20, &["see:https://x.io"]);
        assert_eq!(url_at(&view, at(0, 1)), None);
        assert_eq!(url_at(&view, at(0, 8)).as_deref(), Some("https://x.io"));
    }

    #[test]
    fn full_width_punctuation_glued_to_a_url_is_not_part_of_it() {
        // The link butts straight against a full-width `（…）`; the URL must stop
        // at `（`, not swallow `（補足）`.
        let view = grid(40, &["https://example.com/350（補足）"]);
        assert_eq!(
            url_at(&view, at(0, 5)).as_deref(),
            Some("https://example.com/350"),
        );
        // The full-width `（` (col 23, after the 23-char URL) is not a link.
        assert_eq!(url_at(&view, at(0, 23)), None);
    }

    #[test]
    fn a_cjk_character_glued_to_a_url_ends_it() {
        let view = grid(40, &["https://example.com見て"]);
        assert_eq!(
            url_at(&view, at(0, 5)).as_deref(),
            Some("https://example.com"),
        );
    }

    #[test]
    fn trailing_sentence_punctuation_is_trimmed() {
        assert_eq!(trim_trailing("https://example.com."), "https://example.com");
        assert_eq!(
            trim_trailing("https://example.com),"),
            "https://example.com"
        );
        assert_eq!(
            trim_trailing("https://example.com!?"),
            "https://example.com"
        );
    }

    #[test]
    fn a_balanced_closing_bracket_is_kept_and_an_unbalanced_one_trimmed() {
        // A balanced pair belongs to the path; only an unbalanced bracket is prose.
        assert_eq!(
            trim_trailing("https://en.wikipedia.org/wiki/Foo_(bar)"),
            "https://en.wikipedia.org/wiki/Foo_(bar)",
        );
        assert_eq!(
            trim_trailing("https://example.com/[id]"),
            "https://example.com/[id]",
        );
        assert_eq!(
            trim_trailing("https://example.com/a{b}"),
            "https://example.com/a{b}",
        );
        // Unbalanced closers are prose and are dropped.
        assert_eq!(
            trim_trailing("https://example.com/a)"),
            "https://example.com/a"
        );
        assert_eq!(
            trim_trailing("https://example.com/a]"),
            "https://example.com/a"
        );
        assert_eq!(
            trim_trailing("https://example.com/a}"),
            "https://example.com/a"
        );
    }

    #[test]
    fn link_cells_marks_exactly_the_url_run() {
        let view = grid(40, &["see https://example.com/x now"]);
        // "https://example.com/x" is 21 chars starting at col 4 (after "see "),
        // so cols 4..=24 are link cells; the surrounding words carry none.
        let expected: HashSet<(usize, usize)> = (4..=24).map(|c| (0, c)).collect();
        assert_eq!(pairs(link_cells(&view)), expected);
    }

    #[test]
    fn link_cells_finds_no_link_in_plain_text() {
        let view = grid(20, &["just some words"]);
        assert!(link_cells(&view).is_empty());
    }

    #[test]
    fn link_cells_marks_every_url_across_rows() {
        let view = grid(30, &["https://a.io first", "then https://b.io"]);
        let expected = (0..12)
            .map(|column| (0, column))
            .chain((5..17).map(|column| (1, column)))
            .collect();
        assert_eq!(pairs(link_cells(&view)), expected);
    }

    #[test]
    fn link_cells_spans_a_wrapped_url_across_rows() {
        let view = grid(16, &["https://example.", "com/page"]);
        let cells = pairs(link_cells(&view));
        for col in 0..16 {
            assert!(cells.contains(&(0, col)), "row 0 col {col}");
        }
        for col in 0..8 {
            assert!(cells.contains(&(1, col)), "row 1 col {col}");
        }
        assert!(!cells.contains(&(1, 8)));
    }

    #[test]
    fn link_cells_handles_an_empty_viewport() {
        assert!(link_cells(&[]).is_empty());
        assert!(link_cells(&[String::new()]).is_empty());
    }

    #[test]
    fn validate_url_accepts_http_and_https_with_a_host() {
        assert_eq!(
            validate_url("https://example.com/path?q=1#frag"),
            Ok("https://example.com/path?q=1#frag"),
        );
        assert_eq!(validate_url("http://example.com"), Ok("http://example.com"));
    }

    #[test]
    fn validate_url_rejects_an_empty_candidate() {
        assert_eq!(validate_url(""), Err(UrlRejection::Empty));
    }

    #[test]
    fn validate_url_rejects_disallowed_schemes() {
        for candidate in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<script>",
            "mailto:a@b.com",
            "ftp://host/file",
            "custom-scheme://x",
            "HTTP://example.com", // exact lowercase only, matching the detector
        ] {
            assert_eq!(
                validate_url(candidate),
                Err(UrlRejection::DisallowedScheme),
                "{candidate}",
            );
        }
    }

    #[test]
    fn validate_url_rejects_control_characters_escape_and_newlines() {
        assert_eq!(
            validate_url("https://ex\u{1b}ample.com"),
            Err(UrlRejection::ControlCharacter),
        );
        assert_eq!(
            validate_url("https://ex\nample.com"),
            Err(UrlRejection::ControlCharacter),
        );
        assert_eq!(
            validate_url("https://ex\u{7f}ample.com"),
            Err(UrlRejection::ControlCharacter),
        );
    }

    #[test]
    fn validate_url_rejects_whitespace() {
        assert_eq!(
            validate_url("https://ex ample.com"),
            Err(UrlRejection::Whitespace),
        );
        // A non-control Unicode space (NBSP) is still whitespace.
        assert_eq!(
            validate_url("https://ex\u{a0}ample.com"),
            Err(UrlRejection::Whitespace),
        );
    }

    #[test]
    fn validate_url_rejects_non_ascii_characters() {
        assert_eq!(validate_url("https://例え.jp"), Err(UrlRejection::NonAscii),);
    }

    #[test]
    fn validate_url_rejects_a_bare_scheme_with_no_host() {
        assert_eq!(validate_url("https://"), Err(UrlRejection::MissingHost));
        assert_eq!(validate_url("http://"), Err(UrlRejection::MissingHost));
    }

    #[test]
    fn url_rejection_derives_are_exercised() {
        let variants = [
            UrlRejection::Empty,
            UrlRejection::DisallowedScheme,
            UrlRejection::ControlCharacter,
            UrlRejection::Whitespace,
            UrlRejection::NonAscii,
            UrlRejection::MissingHost,
        ];
        for variant in variants {
            assert_eq!(variant, variant.clone());
            assert_ne!(format!("{variant:?}"), "");
        }
        assert_ne!(UrlRejection::Empty, UrlRejection::MissingHost);
    }

    #[test]
    fn url_at_and_link_cells_find_every_url_in_a_whitespace_free_cjk_run() {
        let view = grid(40, &["参照https://a.ioとhttps://b.ioです"]);
        // "参照" occupies cols 0..4, "https://a.io" cols 4..16, "と" cols 16..18,
        // "https://b.io" cols 18..30.
        assert_eq!(url_at(&view, at(0, 5)).as_deref(), Some("https://a.io"));
        assert_eq!(url_at(&view, at(0, 16)), None);
        assert_eq!(url_at(&view, at(0, 20)).as_deref(), Some("https://b.io"));
        let cells = link_cells(&view);
        assert!(cells.contains(&at(0, 4)));
        assert!(cells.contains(&at(0, 18)));
    }
}
