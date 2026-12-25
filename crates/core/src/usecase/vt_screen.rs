//! A minimal, pure VT screen grid shared by the TUI and daemon faces.
//!
//! The daemon owns the PTY and streams **raw** output bytes; this type turns
//! that byte stream into a fixed `rows × cols` character grid.  It is a
//! deliberately small VT interpreter: it covers what a login shell prompt and
//! everyday commands such as `ls` emit — printable text, `CR` / `LF` / `BS` /
//! `HT`, line wrap and scroll, cursor moves, line/display/character erase,
//! character deletion and SGR styling — and silently ignores window-title
//! (OSC) sequences. It also produces the
//! terminal replies required by cursor-position queries while remaining pure
//! and holding no IO, so it is exercised entirely by unit tests.
//!
//! Alternate screen buffers used by full-screen terminal applications are
//! supported. Scrollback is retained locally with a bounded history for the
//! pane viewport.
//!
//! This is the single VT parser authority for v2: the TUI wraps it to render
//! (selection / links / cursor marker are presentation vocabulary and stay in
//! `usagi-tui`), and the daemon feeds and checkpoints it as terminal grid
//! authority. The type exposes a read-only cell API (`grid` / ordered
//! `scrollback` iteration and indexing / `cursor` / `cursor_style` and [`Cell`]
//! accessors) that those faces build on without reaching into parser state.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;

use unicode_normalization::char::{compose, is_combining_mark};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod checkpoint;

pub use checkpoint::{
    ActiveBuffer, BufferCheckpoint, CELLS_PER_TERMINAL_MAX, CHECKPOINT_BYTES_MAX, COLS_MAX,
    CellRun, CheckpointError, CombiningMarks, DecoderCheckpoint, DecoderPhase, Geometry,
    MouseProtocolEncoding, MouseProtocolMode, PARAMS_MAX, ROWS_MAX, RowCheckpoint, SCHEMA_VERSION,
    SCROLLBACK_MAX, STYLE_BYTES_MAX, STYLES_MAX, SYNCHRONIZED_OUTPUT_MAX, ScreenCheckpoint,
    UTF8_NEEDED_MAX, UTF8_PENDING_MAX,
};

/// A retained-row coordinate change produced by one VT scroll operation.
///
/// The range is expressed in the active buffer's retained coordinates before
/// the operation. Consumers such as the TUI selection layer use it to keep a
/// visual annotation attached to the same row while a full-screen Agent moves
/// that row through a DECSTBM scroll region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainedRowMotion {
    /// A checkpoint or other screen replacement invalidated local retained
    /// coordinates for this buffer.
    Reset { buffer: ActiveBuffer },
    /// Rows at `top..top + count` leave the region; the survivors through
    /// `bottom` move toward smaller retained indices.
    Up {
        buffer: ActiveBuffer,
        top: usize,
        bottom: usize,
        count: usize,
    },
    /// Rows at `bottom + 1 - count..=bottom` leave the region; the survivors
    /// from `top` move toward larger retained indices.
    Down {
        buffer: ActiveBuffer,
        top: usize,
        bottom: usize,
        count: usize,
    },
}

impl RetainedRowMotion {
    /// Buffer whose retained coordinate space the motion belongs to.
    #[must_use]
    pub const fn buffer(self) -> ActiveBuffer {
        match self {
            Self::Reset { buffer } | Self::Up { buffer, .. } | Self::Down { buffer, .. } => buffer,
        }
    }
}

/// Exact control emitted by Codex/crossterm to finish DEC synchronized output.
/// Bytes between the matching `DECSET 2026` and this sequence are committed as
/// one parser update, so callers cannot observe a half-drawn frame.
const SYNCHRONIZED_OUTPUT_END: &[u8] = b"\x1b[?2026l";

/// Escape-sequence parser position. Only these six states are reachable; any
/// byte that does not belong to the active state returns the parser to
/// [`Phase::Ground`] without emitting output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Printable text and C0 control bytes are interpreted directly.
    Ground,
    /// The previous byte was `ESC`; the next byte selects the sequence kind.
    Escape,
    /// Collecting a `CSI` (`ESC [`) parameter/intermediate run until its final.
    Csi,
    /// Discarding an oversized `CSI` run until its final byte.
    CsiOverflow,
    /// Swallowing an `OSC` (`ESC ]`) string until `BEL` or `ESC`.
    Osc,
    /// Swallowing the single byte that follows a charset-select (`ESC (`/`)`).
    Charset,
}

// A thin shared pointer leaves room for two inline marks without increasing
// the per-cell footprint. Only a change of SGR needs a new style allocation.
type Style = Option<Arc<String>>;

/// One terminal cell and the SGR state that was active when it was written.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Cell {
    ch: char,
    marks: CombiningMarks,
    style: Style,
    continuation: bool,
    wrapped: bool,
    wrap_padding: bool,
}

impl Cell {
    /// The base character of this cell. Continuation cells of a wide glyph carry
    /// `'\0'`; callers filter them via [`Self::continuation`].
    #[must_use]
    pub const fn ch(&self) -> char {
        self.ch
    }

    /// All scalars printed in this cell, including any uncomposed marks.
    /// Callers skip continuation cells as for [`Self::ch`].
    pub fn chars(&self) -> impl Iterator<Item = char> {
        std::iter::once(self.ch).chain(self.marks.into_iter().flatten())
    }

    // Live input and untrusted checkpoint runs share the same admission rules.
    // Never let a mark change the grid width, even via a variation selector.
    fn add_mark(&mut self, mark: char) {
        if self.continuation || self.ch == ' ' || !is_zero_width_mark(mark) {
            return;
        }
        if self.marks[0].is_none()
            && let Some(ch) = compose_same_width(self.ch, mark)
        {
            self.ch = ch;
        } else if let Some(index) = self.marks.iter().position(Option::is_none) {
            let glyph: String = self.chars().chain(std::iter::once(mark)).collect();
            if Some(glyph.width()) == self.ch.width() {
                self.marks[index] = Some(mark);
            }
        }
    }

    /// The complete SGR state active when this cell was written, as an ANSI
    /// escape string (empty for the default style).
    #[must_use]
    pub fn style(&self) -> &str {
        self.style.as_deref().map_or("", String::as_str)
    }

    /// Whether this cell carries visible styling even when its character is a
    /// space (background colour, reverse video, underline, or strikethrough).
    #[must_use]
    pub fn has_visible_blank_style(&self) -> bool {
        let style = self.style();
        !style.is_empty() && SgrState::from_style(style).paints_blank()
    }

    /// Whether this cell is the trailing half of a wide (double-width) glyph.
    #[must_use]
    pub const fn continuation(&self) -> bool {
        self.continuation
    }

    /// Whether this cell marks a physical row boundary produced by terminal
    /// auto-wrap rather than an explicit line feed.
    #[must_use]
    pub const fn wrapped(&self) -> bool {
        self.wrapped
    }

    fn blank() -> Self {
        Self {
            ch: ' ',
            marks: CombiningMarks::default(),
            style: None,
            continuation: false,
            wrapped: false,
            // Keep generated blanks distinct from printed spaces even before
            // the next glyph decides whether this row will wrap.
            wrap_padding: true,
        }
    }
}

pub(super) fn is_zero_width_mark(ch: char) -> bool {
    is_combining_mark(ch) && ch.width() == Some(0)
}

pub(super) fn compose_same_width(base: char, mark: char) -> Option<char> {
    compose(base, mark).filter(|composed| composed.width() == base.width())
}

fn intern_style(style: String) -> Style {
    (!style.is_empty()).then(|| Arc::new(style))
}

/// The primary screen state saved while a full-screen application owns the
/// alternate buffer. Parser state itself remains shared: `DECSET` / `DECRST`
/// are consumed as one continuous byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScreenBuffer {
    grid: Vec<Vec<Cell>>,
    scrollback: VecDeque<Vec<Cell>>,
    scrollback_origin: u64,
    cursor_row: usize,
    cursor_col: usize,
    style: Style,
    saved_cursor: Option<(usize, usize)>,
    scroll_top: usize,
    scroll_bottom: usize,
}

/// Retention available to a screen for one output or resize operation.
/// The owner admits the current visible grid(s) before applying the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenCellBudget {
    /// Combined allowance for all grids and scrollback.
    pub cells: usize,
    /// The part of the allowance that scrollback may occupy.
    pub history: usize,
}

impl ScreenCellBudget {
    const UNBOUNDED: Self = Self {
        cells: usize::MAX,
        history: usize::MAX,
    };

    fn history_rows(self, grid_rows: usize, cols: usize) -> usize {
        (self.cells / cols)
            .saturating_sub(grid_rows)
            .min(self.history / cols)
    }
}

/// Budget effects of one PTY chunk, including transitions inside a synchronized frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenBudgetEvents {
    /// Rows evicted by the cell budget, excluding ordinary history ring rollover.
    pub trimmed_rows: usize,
    /// Alternate-screen requests ignored because the second grid did not fit.
    pub alternate_refusals: usize,
}

/// A fixed-size character grid updated from a raw terminal byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VtScreen {
    rows: usize,
    cols: usize,
    grid: Vec<Vec<Cell>>,
    /// Rows pushed off the visible grid. Keeping this at the terminal decoder
    /// layer preserves the exact terminal semantics for both agent and shell
    /// panes while the view chooses which rows to project.
    scrollback: VecDeque<Vec<Cell>>,
    /// Monotonic logical index of the oldest retained scrollback row. It
    /// advances whenever bounded retention discards rows from the front, so a
    /// viewport can distinguish append+evict from an in-place repaint even
    /// when the retained row count stays constant.
    scrollback_origin: u64,
    cursor_row: usize,
    cursor_col: usize,
    phase: Phase,
    /// Collected `CSI` parameter/intermediate bytes (without the leading `ESC [`).
    params: String,
    /// Partially received UTF-8 bytes awaiting their continuation bytes.
    utf8_pending: Vec<u8>,
    /// The total length of the multibyte sequence currently being assembled.
    utf8_needed: usize,
    /// The complete SGR state to apply to subsequently printed cells.
    style: Style,
    /// Cursor position saved by DECSC (`ESC 7`) or SCP (`CSI s`).
    saved_cursor: Option<(usize, usize)>,
    /// Inclusive DECSTBM scroll region. Codex reserves its composer outside
    /// this region and scrolls only the transcript above it.
    scroll_top: usize,
    scroll_bottom: usize,
    /// DECCKM: cursor keys use SS3 instead of CSI while enabled.
    application_cursor: bool,
    /// DECSET 2004: pasted text must be surrounded by bracketed-paste markers.
    bracketed_paste: bool,
    /// Concrete DEC mouse tracking mode; only its matching reset disables it.
    mouse_protocol_mode: checkpoint::MouseProtocolMode,
    /// Coordinate encoding selected by DECSET 1005/1006.
    mouse_encoding: checkpoint::MouseProtocolEncoding,
    /// Bytes hidden by DEC synchronized output until `DECRST 2026` commits the
    /// complete frame. `Some(empty)` distinguishes an active transaction from
    /// the normal inactive state.
    synchronized_output: Option<Vec<u8>>,
    /// True only while a completed or over-limit synchronized update is replayed
    /// through the parser. It prevents a nested 2026 marker in that captured
    /// byte sequence from opening another transaction.
    replaying_synchronized_output: bool,
    /// The primary screen while a full-screen program (for example Codex)
    /// renders into the active alternate buffer.
    primary_screen: Option<Box<ScreenBuffer>>,
    /// Transient owner policy for the current chunk, never checkpoint state.
    output_budget: ScreenCellBudget,
    budget_events: ScreenBudgetEvents,
    /// Row-coordinate changes collected during the current `advance` call.
    /// Every public advance path drains this before returning, so parser state
    /// and checkpoints never retain an unbounded event log.
    retained_row_motions: Vec<RetainedRowMotion>,
}

/// Semantic SGR attributes used to replace the unbounded raw escape append
/// log. The rendered/checkpoint form is rebuilt as one canonical sequence.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct SgrState {
    attributes: u8,
    foreground: Option<SgrColor>,
    background: Option<SgrColor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SgrColor {
    Standard(u16),
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl SgrState {
    const BOLD: u8 = 1 << 0;
    const DIM: u8 = 1 << 1;
    const ITALIC: u8 = 1 << 2;
    const UNDERLINE: u8 = 1 << 3;
    const REVERSE: u8 = 1 << 4;
    const STRIKETHROUGH: u8 = 1 << 5;

    const fn paints_blank(&self) -> bool {
        self.background.is_some()
            || self.attributes & (Self::UNDERLINE | Self::REVERSE | Self::STRIKETHROUGH) != 0
    }

    fn from_style(mut style: &str) -> Self {
        let mut state = Self::default();
        while let Some(params_and_rest) = style.strip_prefix("\u{1b}[") {
            let Some(final_index) = params_and_rest.find('m') else {
                return Self::default();
            };
            state.apply(&params_and_rest[..final_index]);
            style = &params_and_rest[final_index + 1..];
        }
        if style.is_empty() {
            state
        } else {
            Self::default()
        }
    }

    fn apply(&mut self, params: &str) {
        if params.is_empty() {
            *self = Self::default();
            return;
        }
        let mut parts = params.split(';');
        while let Some(part) = parts.next() {
            if part.contains(':') {
                self.apply_colon_param(part);
                continue;
            }
            let code = if part.is_empty() {
                Some(0)
            } else {
                part.parse::<u16>().ok()
            };
            match code {
                Some(0) => *self = Self::default(),
                Some(1) => self.attributes |= Self::BOLD,
                Some(2) => self.attributes |= Self::DIM,
                Some(3) => self.attributes |= Self::ITALIC,
                Some(4) => self.attributes |= Self::UNDERLINE,
                Some(7) => self.attributes |= Self::REVERSE,
                Some(9) => self.attributes |= Self::STRIKETHROUGH,
                Some(22) => {
                    self.attributes &= !(Self::BOLD | Self::DIM);
                }
                Some(23) => self.attributes &= !Self::ITALIC,
                Some(24) => self.attributes &= !Self::UNDERLINE,
                Some(27) => self.attributes &= !Self::REVERSE,
                Some(29) => self.attributes &= !Self::STRIKETHROUGH,
                Some(code @ (30..=37 | 90..=97)) => {
                    self.foreground = Some(SgrColor::Standard(code));
                }
                Some(39) => self.foreground = None,
                Some(code @ (40..=47 | 100..=107)) => {
                    self.background = Some(SgrColor::Standard(code));
                }
                Some(49) => self.background = None,
                Some(code @ (38 | 48 | 58)) => {
                    let Some(color) = parse_extended_color(&mut parts) else {
                        // A malformed semicolon-form extended colour has
                        // unknown arity; stop parsing this sequence so its
                        // payload cannot bleed into standalone SGR codes.
                        break;
                    };
                    match code {
                        38 => self.foreground = Some(color),
                        48 => self.background = Some(color),
                        // Underline colour (SGR 58) is consumed so its numeric
                        // payload (such as `0` or `2`) does not reset or dim
                        // the active style.
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_colon_param(&mut self, part: &str) {
        let mut subparams = part.split(':');
        match subparams.next() {
            Some("4") => match (subparams.next(), subparams.next()) {
                (Some("0"), None) => self.attributes &= !Self::UNDERLINE,
                (Some("1" | "2" | "3" | "4" | "5"), None) => self.attributes |= Self::UNDERLINE,
                _ => {}
            },
            Some("38") => {
                if let Some(color) = parse_colon_extended_color(subparams) {
                    self.foreground = Some(color);
                }
            }
            Some("48") => {
                if let Some(color) = parse_colon_extended_color(subparams) {
                    self.background = Some(color);
                }
            }
            _ => {}
        }
    }

    fn canonical(&self) -> String {
        let mut params = String::new();
        for (attribute, code) in [
            (Self::BOLD, 1),
            (Self::DIM, 2),
            (Self::ITALIC, 3),
            (Self::UNDERLINE, 4),
            (Self::REVERSE, 7),
            (Self::STRIKETHROUGH, 9),
        ] {
            if self.attributes & attribute != 0 {
                push_sgr_param(&mut params, code);
            }
        }
        if let Some(color) = &self.foreground {
            push_color(&mut params, 38, color);
        }
        if let Some(color) = &self.background {
            push_color(&mut params, 48, color);
        }
        if params.is_empty() {
            String::new()
        } else {
            format!("\u{1b}[{params}m")
        }
    }
}

fn parse_extended_color(parts: &mut std::str::Split<'_, char>) -> Option<SgrColor> {
    let mut lookahead = parts.clone();
    match lookahead.next()? {
        "5" => {
            let index = lookahead.next()?.parse::<u8>().ok()?;
            *parts = lookahead;
            Some(SgrColor::Indexed(index))
        }
        "2" => {
            let first = lookahead.next()?;
            let (red, green, blue) = if first.is_empty() {
                (lookahead.next()?, lookahead.next()?, lookahead.next()?)
            } else {
                (first, lookahead.next()?, lookahead.next()?)
            };
            let color = SgrColor::Rgb(red.parse().ok()?, green.parse().ok()?, blue.parse().ok()?);
            *parts = lookahead;
            Some(color)
        }
        _ => None,
    }
}

fn parse_colon_extended_color(mut subparams: std::str::Split<'_, char>) -> Option<SgrColor> {
    match subparams.next()? {
        "5" => {
            let index = subparams.next()?.parse::<u8>().ok()?;
            subparams
                .next()
                .is_none()
                .then_some(SgrColor::Indexed(index))
        }
        "2" => {
            let first = subparams.next()?;
            let second = subparams.next()?;
            let third = subparams.next()?;
            let (red, green, blue) = if let Some(fourth) = subparams.next() {
                if !first.is_empty() && first.parse::<u16>().is_err() {
                    return None;
                }
                (second, third, fourth)
            } else {
                (first, second, third)
            };
            Some(SgrColor::Rgb(
                red.parse().ok()?,
                green.parse().ok()?,
                blue.parse().ok()?,
            ))
        }
        _ => None,
    }
}

fn push_sgr_param(params: &mut String, value: impl std::fmt::Display) {
    if !params.is_empty() {
        params.push(';');
    }
    write!(params, "{value}").expect("writing to a String cannot fail");
}

fn push_color(params: &mut String, selector: u8, color: &SgrColor) {
    match color {
        SgrColor::Standard(code) => push_sgr_param(params, code),
        SgrColor::Indexed(index) => {
            push_sgr_param(params, selector);
            push_sgr_param(params, 5);
            push_sgr_param(params, index);
        }
        SgrColor::Rgb(red, green, blue) => {
            push_sgr_param(params, selector);
            push_sgr_param(params, 2);
            push_sgr_param(params, red);
            push_sgr_param(params, green);
            push_sgr_param(params, blue);
        }
    }
}

impl VtScreen {
    /// Creates a blank screen.  `rows` and `cols` are clamped to at least one so
    /// the grid always has a valid cursor cell.
    #[must_use]
    pub fn new(rows: usize, cols: usize) -> Self {
        let rows = rows.clamp(1, ROWS_MAX as usize);
        let cols = cols.clamp(1, COLS_MAX as usize);
        Self {
            rows,
            cols,
            grid: vec![vec![Cell::blank(); cols]; rows],
            scrollback: VecDeque::new(),
            scrollback_origin: 0,
            cursor_row: 0,
            cursor_col: 0,
            phase: Phase::Ground,
            params: String::new(),
            utf8_pending: Vec::new(),
            utf8_needed: 0,
            style: None,
            saved_cursor: None,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            application_cursor: false,
            bracketed_paste: false,
            mouse_protocol_mode: checkpoint::MouseProtocolMode::None,
            mouse_encoding: checkpoint::MouseProtocolEncoding::Default,
            synchronized_output: None,
            replaying_synchronized_output: false,
            primary_screen: None,
            output_budget: ScreenCellBudget::UNBOUNDED,
            budget_events: ScreenBudgetEvents::default(),
            retained_row_motions: Vec::new(),
        }
    }

    /// Applies a chunk of raw PTY output.  Chunks may split a multibyte
    /// character; the trailing bytes are buffered until the next call.
    pub fn advance(&mut self, bytes: &[u8]) {
        drop(self.advance_with_replies_and_row_motions(bytes));
    }

    /// Applies raw PTY output and returns terminal-protocol bytes that the PTY
    /// owner must write back to the child. Queries may span chunks because they
    /// share this screen's incremental decoder state.
    #[must_use]
    pub fn advance_with_replies(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.advance_with_replies_and_row_motions(bytes).0
    }

    /// Applies output under the owner's current allowance. Enforcing this at
    /// scroll and buffer transitions also bounds a single large chunk. If a
    /// switch is refused, a client decoding raw bytes needs a new checkpoint.
    #[must_use]
    pub fn advance_with_budget(
        &mut self,
        bytes: &[u8],
        budget: ScreenCellBudget,
    ) -> (Vec<u8>, ScreenBudgetEvents) {
        self.output_budget = budget;
        self.budget_events.trimmed_rows =
            self.trim_for_geometry(budget, self.rows, self.cols, self.buffer_count());
        let replies = self.advance_with_replies(bytes);
        self.output_budget = ScreenCellBudget::UNBOUNDED;
        (replies, std::mem::take(&mut self.budget_events))
    }

    /// Applies output and returns both terminal-protocol replies and the exact
    /// retained-row moves performed by VT scroll commands.
    ///
    /// The daemon uses [`Self::advance_with_budget`] because it owns no local
    /// selection. The TUI consumes this richer result to move an existing
    /// highlight with the Agent's alternate-screen transcript.
    #[must_use]
    pub fn advance_with_replies_and_row_motions(
        &mut self,
        bytes: &[u8],
    ) -> (Vec<u8>, Vec<RetainedRowMotion>) {
        self.retained_row_motions.clear();
        let mut replies = Vec::new();
        for &byte in bytes {
            self.feed(byte, &mut replies);
        }
        (replies, std::mem::take(&mut self.retained_row_motions))
    }

    /// Clears the primary screen and its retained history for an explicit
    /// user-facing terminal reset, placing the cursor at the first cell.
    /// Full-screen alternate buffers are left to the application that owns
    /// them.
    pub fn clear_primary_for_user(&mut self) -> bool {
        if self.primary_screen.is_some() {
            return false;
        }
        let dropped = self.scrollback.len();
        self.scrollback.clear();
        self.scrollback_origin = self
            .scrollback_origin
            .saturating_add(u64::try_from(dropped).unwrap_or(u64::MAX));
        for row in &mut self.grid {
            row.fill(Cell::blank());
        }
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.phase = Phase::Ground;
        self.params.clear();
        self.utf8_pending.clear();
        self.utf8_needed = 0;
        self.synchronized_output = None;
        self.replaying_synchronized_output = false;
        self.saved_cursor = None;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        true
    }

    /// Changes the visible width without replaying historical control bytes.
    ///
    /// Historical PTY output can contain cursor moves addressed to a prior
    /// width (notably shell right prompts). Replaying those bytes at a smaller
    /// width duplicates rows. Resize the decoded cells instead: cells outside
    /// the new viewport are clipped and existing history keeps its row count.
    pub fn resize(&mut self, rows: usize, cols: usize) {
        self.resize_with_budget(rows, cols, ScreenCellBudget::UNBOUNDED);
    }

    /// Resizes a preflighted grid, discarding excess history at its old
    /// width before expanding any cells. Returns the number of rows dropped.
    pub fn resize_with_budget(
        &mut self,
        rows: usize,
        cols: usize,
        budget: ScreenCellBudget,
    ) -> usize {
        let rows = rows.clamp(1, ROWS_MAX as usize);
        let cols = cols.clamp(1, COLS_MAX as usize);
        let dropped = self.trim_for_geometry(budget, rows, cols, self.buffer_count());
        if (self.rows, self.cols) == (rows, cols) {
            return dropped;
        }

        // Both grids can change aspect ratio at once. Remove surplus rows
        // before widening, and narrow all surviving rows before adding height.
        let old_rows = self.rows;
        self.grid.truncate(rows);
        if let Some(primary) = &mut self.primary_screen {
            primary.grid.truncate(rows);
        }
        for row in self.grid.iter_mut().chain(&mut self.scrollback) {
            resize_row(row, cols);
        }
        if let Some(primary) = &mut self.primary_screen {
            resize_buffer(primary, rows, cols, old_rows);
        }
        self.grid.resize_with(rows, || vec![Cell::blank(); cols]);
        self.rows = rows;
        self.cols = cols;
        self.cursor_row = self.cursor_row.min(rows - 1);
        self.cursor_col = self.cursor_col.min(cols - 1);
        self.saved_cursor = self
            .saved_cursor
            .map(|(row, col)| (row.min(rows - 1), col.min(cols - 1)));
        self.scroll_top = self.scroll_top.min(rows - 1);
        self.scroll_bottom = if self.scroll_bottom + 1 == old_rows {
            rows - 1
        } else {
            self.scroll_bottom.min(rows - 1)
        };
        if self.scroll_top >= self.scroll_bottom {
            self.scroll_top = 0;
            self.scroll_bottom = rows - 1;
        }
        dropped
    }

    /// The visible grid: `rows` rows, each `cols` cells wide.
    ///
    /// Read-only projection for the rendering face. Continuation cells of wide
    /// glyphs are included so column indices stay stable; callers filter them
    /// via [`Cell::continuation`].
    #[must_use]
    pub fn grid(&self) -> &[Vec<Cell>] {
        &self.grid
    }

    /// Iterates rows pushed off the top of the visible grid, oldest first.
    ///
    /// The iterator follows logical history order without requiring the ring
    /// buffer to be made contiguous.
    pub fn scrollback(&self) -> impl DoubleEndedIterator<Item = &[Cell]> + ExactSizeIterator {
        self.scrollback.iter().map(Vec::as_slice)
    }

    /// Number of rows retained in scrollback.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// Monotonic logical index of the oldest retained row in the active buffer.
    #[must_use]
    pub const fn scrollback_origin(&self) -> u64 {
        self.scrollback_origin
    }

    /// Which screen buffer currently owns the visible grid and scrollback.
    #[must_use]
    pub fn active_buffer(&self) -> ActiveBuffer {
        if self.primary_screen.is_some() {
            ActiveBuffer::Alternate
        } else {
            ActiveBuffer::Primary
        }
    }

    /// Whether a full-screen program requested application cursor-key input.
    #[must_use]
    pub const fn application_cursor(&self) -> bool {
        self.application_cursor
    }

    /// Whether a program requested bracketed-paste input.
    #[must_use]
    pub const fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// Whether a program requested DEC mouse reports.
    #[must_use]
    pub const fn mouse_protocol(&self) -> bool {
        !matches!(
            self.mouse_protocol_mode,
            checkpoint::MouseProtocolMode::None
        )
    }

    /// Mouse coordinate encoding requested by the active program.
    #[must_use]
    pub const fn mouse_encoding(&self) -> checkpoint::MouseProtocolEncoding {
        self.mouse_encoding
    }

    /// Returns a retained scrollback row by its oldest-first logical index.
    #[must_use]
    pub fn scrollback_row(&self, row: usize) -> Option<&[Cell]> {
        self.scrollback.get(row).map(Vec::as_slice)
    }

    /// The number of cells this screen retains: both buffers' visible grid and
    /// scrollback, including the primary buffer saved while a full-screen
    /// application owns the alternate one.
    ///
    /// A holder that must bound memory (the daemon owns one screen per
    /// terminal) measures retention with this and reclaims it with
    /// [`trim_to_cells`](Self::trim_to_cells), instead of reaching into the
    /// cell representation itself.
    #[must_use]
    pub fn retained_cells(&self) -> usize {
        let live = self.rows.saturating_add(self.scrollback.len());
        let saved = self.primary_screen.as_ref().map_or(0, |primary| {
            primary.grid.len().saturating_add(primary.scrollback.len())
        });
        live.saturating_add(saved).saturating_mul(self.cols)
    }

    /// The part of [`retained_cells`](Self::retained_cells) that is scrollback
    /// history rather than a visible grid, across both buffers.
    ///
    /// This is exactly what [`trim_to_cells`](Self::trim_to_cells) can give
    /// back, so a holder can bound history separately from the grids it must
    /// keep drawable.
    #[must_use]
    pub fn history_cells(&self) -> usize {
        self.scrollback
            .len()
            .saturating_add(self.saved_history_rows())
            .saturating_mul(self.cols)
    }

    fn saved_history_rows(&self) -> usize {
        self.primary_screen
            .as_ref()
            .map_or(0, |primary| primary.scrollback.len())
    }

    /// Drops the oldest scrollback rows until the screen retains at most
    /// `max_cells` cells, and returns how many rows were dropped.
    ///
    /// Only history is reclaimed, oldest first. The two buffers divide history
    /// evenly, with any unused share going to the other buffer.
    /// The visible grids, cursor, styles, scroll
    /// region and decoder state are untouched, so the screen stays a faithful
    /// authority for everything still retained. A `max_cells` below the visible
    /// grids drops all history and stops there: the grids are the floor.
    pub fn trim_to_cells(&mut self, max_cells: usize) -> usize {
        self.trim_for_geometry(
            ScreenCellBudget {
                cells: max_cells,
                history: usize::MAX,
            },
            self.rows,
            self.cols,
            self.buffer_count(),
        )
    }

    fn buffer_count(&self) -> usize {
        1 + usize::from(self.primary_screen.is_some())
    }

    fn trim_for_geometry(
        &mut self,
        budget: ScreenCellBudget,
        rows: usize,
        cols: usize,
        buffers: usize,
    ) -> usize {
        let history_rows = budget.history_rows(rows * buffers, cols);
        let saved = self.saved_history_rows();
        if self.scrollback.len() + saved <= history_rows {
            return 0;
        }
        // Give either buffer the other's unused share. On alternate entry
        // all history still belongs to the primary, which is about to be saved.
        let keep_live = (history_rows / buffers)
            .max(history_rows.saturating_sub(saved))
            .min(self.scrollback.len());
        let mut dropped = trim_rows(&mut self.scrollback, keep_live);
        self.scrollback_origin = self
            .scrollback_origin
            .saturating_add(u64::try_from(dropped).unwrap_or(u64::MAX));
        if let Some(primary) = &mut self.primary_screen {
            let primary_dropped = trim_rows(&mut primary.scrollback, history_rows - keep_live);
            primary.scrollback_origin = primary
                .scrollback_origin
                .saturating_add(u64::try_from(primary_dropped).unwrap_or(u64::MAX));
            dropped += primary_dropped;
        }
        dropped
    }

    /// The style active at the cursor, used by the renderer when drawing an
    /// empty cursor cell that carries no cell style of its own.
    #[must_use]
    pub fn cursor_style(&self) -> &str {
        self.style.as_deref().map_or("", String::as_str)
    }

    /// Returns the complete visible grid without trimming trailing spaces.
    ///
    /// Copying must preserve a selected space at the end of a line, so the
    /// selection layer works from this unstyled, wrap-flag-stripped grid.
    #[must_use]
    pub fn cells(&self) -> Vec<String> {
        self.grid.iter().map(|row| row_text(row)).collect()
    }

    /// Returns retained scrollback followed by the complete visible grid, with
    /// trailing fully-blank rows dropped. Unstyled, for selection/copy.
    #[must_use]
    pub fn cells_with_scrollback(&self) -> Vec<String> {
        let mut rows: Vec<String> = self
            .scrollback
            .iter()
            .chain(&self.grid)
            .map(|row| row_text(row))
            .collect();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }

    /// Returns one auto-wrap marker per retained physical row, aligned with
    /// [`Self::cells_with_scrollback`]. A true entry means copying into the
    /// following row must not insert a newline.
    #[must_use]
    pub fn soft_wraps_with_scrollback(&self) -> Vec<bool> {
        self.rows_with_wrap_ends()
            .map(|(_, end)| end.is_some())
            .collect()
    }

    /// Retained rows with the exclusive column at which to join the next
    /// row, or None for a hard break. Only a suffix of marked blanks is
    /// padding: a later cursor edit can make earlier blanks interior spaces.
    pub fn rows_with_wrap_ends(&self) -> impl Iterator<Item = (&[Cell], Option<usize>)> {
        self.scrollback.iter().chain(&self.grid).map(|row| {
            let end = row
                .iter()
                .any(Cell::wrapped)
                .then(|| row.len() - row.iter().rev().take_while(|c| c.wrap_padding).count());
            (row.as_slice(), end)
        })
    }

    /// The zero-based cursor position. A column equal to the screen width
    /// denotes a pending wrap at the last visible cell.
    #[must_use]
    pub const fn cursor(&self) -> (usize, usize) {
        (self.cursor_row, self.cursor_col)
    }

    fn feed(&mut self, byte: u8, replies: &mut Vec<u8>) {
        if self.synchronized_output.is_some() && !self.replaying_synchronized_output {
            let (complete, over_limit) = {
                let pending = self.synchronized_output.get_or_insert_default();
                pending.push(byte);
                (
                    pending.ends_with(SYNCHRONIZED_OUTPUT_END),
                    pending.len() > SYNCHRONIZED_OUTPUT_MAX,
                )
            };
            if complete || over_limit {
                self.commit_synchronized_output(replies);
            }
            return;
        }
        self.feed_parsed(byte, replies);
    }

    fn feed_parsed(&mut self, byte: u8, replies: &mut Vec<u8>) {
        match self.phase {
            Phase::Ground => self.ground(byte),
            Phase::Escape => self.escape(byte),
            Phase::Csi => self.csi(byte, replies),
            Phase::CsiOverflow => self.csi_overflow(byte),
            Phase::Osc => self.osc(byte),
            Phase::Charset => self.charset(byte),
        }
    }

    /// Applies one hidden frame without yielding an intermediate parser state.
    /// An update missing its closing marker takes this same path after the byte
    /// bound is reached, preferring a visible partial frame over unbounded
    /// retention.
    fn commit_synchronized_output(&mut self, replies: &mut Vec<u8>) {
        let pending = self.synchronized_output.take().unwrap_or_default();
        self.replaying_synchronized_output = true;
        for byte in pending {
            self.feed_parsed(byte, replies);
        }
        self.replaying_synchronized_output = false;
    }

    fn ground(&mut self, byte: u8) {
        if !self.utf8_pending.is_empty() {
            if byte & 0xC0 == 0x80 {
                self.utf8_pending.push(byte);
                if self.utf8_pending.len() >= self.utf8_needed {
                    self.flush_utf8();
                }
                return;
            }
            // An unexpected byte aborts the incomplete sequence; the byte is then
            // interpreted fresh below rather than being lost.
            self.utf8_pending.clear();
            self.utf8_needed = 0;
        }
        match byte {
            0x1b => self.phase = Phase::Escape,
            b'\r' => self.cursor_col = 0,
            b'\n' => self.line_feed(),
            0x08 => self.cursor_back(1),
            b'\t' => self.tab(),
            0x20..=0x7e => self.print(byte as char),
            // BEL, DEL and other C0 controls have no grid effect here.
            0x00..=0x1f | 0x7f => {}
            _ => {
                let needed = utf8_len(byte);
                if needed > 1 {
                    self.utf8_needed = needed;
                    self.utf8_pending.push(byte);
                }
                // A stray continuation/invalid lead byte is dropped.
            }
        }
    }

    fn flush_utf8(&mut self) {
        if let Ok(text) = std::str::from_utf8(&self.utf8_pending)
            && let Some(ch) = text.chars().next()
        {
            self.print(ch);
        }
        self.utf8_pending.clear();
        self.utf8_needed = 0;
    }

    fn escape(&mut self, byte: u8) {
        match byte {
            b'[' => {
                self.params.clear();
                self.phase = Phase::Csi;
            }
            // OSC (`]`) plus ECMA-48 control strings DCS (`P`), SOS (`X`),
            // PM (`^`), and APC (`_`) are swallowed until ST (`ESC \`) or BEL.
            b']' | b'P' | b'X' | b'^' | b'_' => self.phase = Phase::Osc,
            // ESC intermediate sequences (`ESC ( B`, `ESC # 8`, `ESC % G`, ...)
            // consume any `0x20..=0x2f` intermediates plus their final byte.
            0x20..=0x2f => self.phase = Phase::Charset,
            b'7' => {
                self.save_cursor();
                self.phase = Phase::Ground;
            }
            b'8' => {
                self.restore_cursor();
                self.phase = Phase::Ground;
            }
            b'M' => {
                self.reverse_index();
                self.phase = Phase::Ground;
            }
            // Single-byte escapes (e.g. `ESC =`, `ESC c`, `ESC \`) return to ground.
            _ => self.phase = Phase::Ground,
        }
    }

    fn charset(&mut self, byte: u8) {
        match byte {
            0x1b => self.phase = Phase::Escape,
            0x20..=0x2f => {}
            _ => self.phase = Phase::Ground,
        }
    }

    fn csi(&mut self, byte: u8, replies: &mut Vec<u8>) {
        match byte {
            0x1b => {
                self.params.clear();
                self.phase = Phase::Escape;
            }
            0x20..=0x3f if self.params.len() < PARAMS_MAX => self.params.push(byte as char),
            0x20..=0x3f => {
                self.params.clear();
                self.phase = Phase::CsiOverflow;
            }
            0x40..=0x7e => {
                self.dispatch_csi(byte as char, replies);
                self.phase = Phase::Ground;
            }
            _ => self.phase = Phase::Ground,
        }
    }

    fn csi_overflow(&mut self, byte: u8) {
        if byte == 0x1b {
            self.phase = Phase::Escape;
        } else if matches!(byte, 0x40..=0x7e) {
            self.phase = Phase::Ground;
        }
    }

    fn osc(&mut self, byte: u8) {
        // Terminated by BEL, CAN/SUB abort, or `ESC` (a lone ESC or the start of
        // the `ESC \` string terminator). Routing ESC back through the escape
        // parser lets the trailing `\` be swallowed instead of printed.
        if matches!(byte, 0x07 | 0x18 | 0x1a) {
            self.phase = Phase::Ground;
        } else if byte == 0x1b {
            self.phase = Phase::Escape;
        }
    }

    fn dispatch_csi(&mut self, final_byte: char, replies: &mut Vec<u8>) {
        match final_byte {
            'h' => self.set_private_modes(),
            'l' => self.reset_private_modes(),
            // Private (`<`..=`?`) and intermediate (` `..=`/`) CSI sequences
            // share final bytes with standard ANSI cursor/SGR/erase/scroll
            // operations (e.g. `CSI > 4 ; 2 m`, `CSI ? 4 m`, `CSI > c`,
            // `CSI 6 SP q`, `CSI ? u`, `CSI < ... M/m`). Ignore them rather
            // than misinterpreting their parameters as grid/style mutations.
            _ if self
                .params
                .bytes()
                .any(|byte| matches!(byte, 0x20..=0x2f | b'<'..=b'?')) => {}
            'A' => {
                self.cancel_pending_wrap();
                self.cursor_row = self.cursor_row.saturating_sub(self.nonzero_param(0, 1));
            }
            'B' => {
                self.cancel_pending_wrap();
                self.cursor_row = self
                    .cursor_row
                    .saturating_add(self.nonzero_param(0, 1))
                    .min(self.rows - 1);
            }
            'C' => {
                self.cursor_col = self
                    .cursor_col
                    .saturating_add(self.nonzero_param(0, 1))
                    .min(self.cols - 1);
            }
            'D' => self.cursor_back(self.nonzero_param(0, 1)),
            'G' => {
                self.cursor_col = self
                    .nonzero_param(0, 1)
                    .saturating_sub(1)
                    .min(self.cols - 1);
            }
            'd' => {
                self.cancel_pending_wrap();
                self.cursor_row = self
                    .nonzero_param(0, 1)
                    .saturating_sub(1)
                    .min(self.rows - 1);
            }
            'H' | 'f' => {
                self.cursor_row = self
                    .nonzero_param(0, 1)
                    .saturating_sub(1)
                    .min(self.rows - 1);
                self.cursor_col = self
                    .nonzero_param(1, 1)
                    .saturating_sub(1)
                    .min(self.cols - 1);
            }
            'K' => self.erase_line(),
            'J' => self.erase_display(),
            // Readline-backed CLIs (including psql) commonly repaint a
            // backspace as `BS` followed by DCH. Moving the cursor without
            // applying DCH leaves the deleted character in the semantic grid
            // even though the child already removed it from its input buffer.
            'P' => self.delete_characters(),
            'X' => self.erase_characters(),
            'r' => self.set_scroll_region(),
            'S' => self.scroll_up(self.nonzero_param(0, 1)),
            'T' => self.scroll_down(self.nonzero_param(0, 1)),
            'm' => self.sgr(),
            // ANSI SCP (`CSI s`) and RCP (`CSI u`) take no parameters; with
            // parameters they are DECSLRM / private extensions.
            's' if self.params.is_empty() => self.save_cursor(),
            'u' if self.params.is_empty() => self.restore_cursor(),
            // DSR cursor position report. Coordinates on the wire are
            // one-based and cannot expose this parser's pending-wrap column.
            'n' if self.params == "6" => replies.extend_from_slice(
                format!(
                    "\u{1b}[{};{}R",
                    self.cursor_row.min(self.rows - 1) + 1,
                    self.cursor_col.min(self.cols - 1) + 1
                )
                .as_bytes(),
            ),
            // Unhandled finals leave the grid unchanged.
            _ => {}
        }
    }

    fn erase_cell(&self) -> Cell {
        let mut cell = Cell::blank();
        if let Some(style) = self.style.as_deref()
            && let Some(background) = SgrState::from_style(style).background
        {
            let bg_only = SgrState {
                background: Some(background),
                ..SgrState::default()
            };
            cell.style = intern_style(bg_only.canonical());
        }
        cell
    }

    fn erase_line(&mut self) {
        let row = self.cursor_row;
        let col = self.cursor_col.min(self.cols - 1);
        let (start, end) = match self.param(0, 0) {
            0 => (col, self.cols),
            1 => (0, col + 1),
            2 => (0, self.cols),
            _ => return,
        };
        let fill = self.erase_cell();
        clear_glyph_range(&mut self.grid[row], start, end.min(self.cols), &fill);
    }

    fn erase_display(&mut self) {
        let col = self.cursor_col.min(self.cols - 1);
        match self.param(0, 0) {
            0 => {
                let fill = self.erase_cell();
                clear_glyph_range(&mut self.grid[self.cursor_row], col, self.cols, &fill);
                for row in (self.cursor_row + 1)..self.rows {
                    self.grid[row].fill(fill.clone());
                }
            }
            1 => {
                let fill = self.erase_cell();
                for row in 0..self.cursor_row {
                    self.grid[row].fill(fill.clone());
                }
                clear_glyph_range(&mut self.grid[self.cursor_row], 0, col + 1, &fill);
            }
            2 => {
                let fill = self.erase_cell();
                for row in 0..self.rows {
                    self.grid[row].fill(fill.clone());
                }
            }
            3 if self.primary_screen.is_none() && !self.scrollback.is_empty() => {
                let cleared = self.scrollback.len();
                self.scrollback.clear();
                self.scrollback_origin = self
                    .scrollback_origin
                    .saturating_add(u64::try_from(cleared).unwrap_or(u64::MAX));
                self.retained_row_motions.push(RetainedRowMotion::Up {
                    buffer: ActiveBuffer::Primary,
                    top: 0,
                    bottom: cleared.saturating_add(self.rows).saturating_sub(1),
                    count: cleared,
                });
            }
            _ => {}
        }
    }

    /// Applies DCH: delete cells at the cursor, shift the remainder of the row
    /// left, and fill the vacated right edge with blank cells.
    fn delete_characters(&mut self) {
        let start = self.cursor_col.min(self.cols - 1);
        let count = self.nonzero_param(0, 1).min(self.cols - start);
        let end = start + count;
        let fill = self.erase_cell();
        let blank = Cell::blank();
        let row = &mut self.grid[self.cursor_row];

        // A column-addressed edit may intersect either half of a wide glyph.
        // Clear both boundary glyphs before shifting so the result cannot
        // retain an orphan leader or continuation cell.
        if row[start].continuation {
            clear_glyph_at(row, start, &blank);
        }
        if end < row.len() && row[end].continuation {
            clear_glyph_at(row, end, &blank);
        }
        // A surviving wrap belongs to the margin, not to the cell DCH
        // shifts left. Checkpoint restore discards interior wrap markers.
        let wrapped = end < self.cols && std::mem::take(&mut row[self.cols - 1].wrapped);
        row.drain(start..end);
        row.extend(std::iter::repeat_n(fill, count));
        row[self.cols - 1].wrapped = wrapped;
    }

    /// Applies ECH: replace cells at the cursor with blanks without moving the
    /// cursor or the remainder of the row.
    fn erase_characters(&mut self) {
        let start = self.cursor_col.min(self.cols - 1);
        let count = self.nonzero_param(0, 1).min(self.cols - start);
        let fill = self.erase_cell();
        clear_glyph_range(&mut self.grid[self.cursor_row], start, start + count, &fill);
    }

    fn print(&mut self, ch: char) {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if !crate::domain::presentation_text::presentation_character_is_safe(ch) {
            return;
        }
        // The cursor may be one past the right margin. Attach to the preceding
        // glyph before processing a pending wrap, skipping its trailing cell.
        if width == 0 {
            if let Some(cell) = self.grid[self.cursor_row][..self.cursor_col]
                .iter_mut()
                .rev()
                .find(|cell| !cell.continuation)
            {
                cell.add_mark(ch);
            }
            return;
        }
        // A pane can legitimately shrink to one column. A glyph wider than
        // the complete grid cannot be represented by a leading cell plus its
        // continuation cells, so keep the grid/cursor invariant with a
        // single-cell replacement glyph. In particular, Codex's update notice
        // starts with the double-width `✨`; indexing its second cell used to
        // panic as soon as that notice appeared in a one-column Agent pane.
        let (ch, width) = if width > self.cols {
            ('\u{fffd}', 1)
        } else {
            (ch, width)
        };
        if self.cursor_col >= self.cols || self.cursor_col + width > self.cols {
            let row = &mut self.grid[self.cursor_row];
            let edge = self.cols - 1;
            if !row[edge].wrapped && row[edge].wrap_padding {
                // Only the final blank is skipped by a wide glyph. Keep
                // gaps to its left created by tabs or cursor positioning.
                for gap in row[..edge].iter_mut().rev().take_while(|c| c.wrap_padding) {
                    gap.wrap_padding = false;
                }
            }
            row[edge].wrapped = true;
            self.cursor_col = 0;
            self.line_feed();
        }
        let blank = Cell::blank();
        clear_glyph_range(
            &mut self.grid[self.cursor_row],
            self.cursor_col,
            self.cursor_col + width,
            &blank,
        );
        self.grid[self.cursor_row][self.cursor_col] = Cell {
            ch,
            marks: CombiningMarks::default(),
            style: self.style.clone(),
            continuation: false,
            wrapped: false,
            wrap_padding: false,
        };
        for column in 1..width {
            self.grid[self.cursor_row][self.cursor_col + column] = Cell {
                ch: '\0',
                marks: CombiningMarks::default(),
                style: self.style.clone(),
                continuation: true,
                wrapped: false,
                wrap_padding: false,
            };
        }
        self.cursor_col += width;
    }

    /// Explicit movement starts at the visible cursor, even after printing
    /// into the last column. Non-moving sequences such as SGR and DSR keep
    /// the pending wrap for the next printable character.
    fn cancel_pending_wrap(&mut self) {
        self.cursor_col = self.cursor_col.min(self.cols - 1);
    }

    fn cursor_back(&mut self, count: usize) {
        self.cancel_pending_wrap();
        self.cursor_col = self.cursor_col.saturating_sub(count);
    }

    fn line_feed(&mut self) {
        self.cancel_pending_wrap();
        if self.cursor_row == self.scroll_bottom {
            self.scroll_region_up(1);
        } else if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        }
    }

    fn set_scroll_region(&mut self) {
        let top = self
            .nonzero_param(0, 1)
            .saturating_sub(1)
            .min(self.rows - 1);
        let bottom = self
            .nonzero_param(1, self.rows)
            .saturating_sub(1)
            .min(self.rows - 1);
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows - 1;
        }
        self.cursor_row = 0;
        self.cursor_col = 0;
    }

    /// Only rows leaving a top-anchored primary region become history.
    /// Drop a displaced row before allocating its replacement, including
    /// when the visible grid consumes the entire allowance.
    fn retain_scrolled_row(&mut self, row: Vec<Cell>) -> bool {
        if self.primary_screen.is_some() || self.scroll_top > 0 {
            return false;
        }
        let limit = self
            .output_budget
            .history_rows(self.rows, self.cols)
            .min(SCROLLBACK_MAX);
        let evicted = append_scrollback(&mut self.scrollback, row, limit) || limit == 0;
        if evicted && limit < SCROLLBACK_MAX {
            self.budget_events.trimmed_rows += 1;
        }
        evicted
    }

    fn scroll_region_up(&mut self, count: usize) {
        for _ in 0..count.min(self.scroll_bottom - self.scroll_top + 1) {
            let buffer = self.active_buffer();
            let retained_offset = self.scrollback.len();
            let retained_top = retained_offset.saturating_add(self.scroll_top);
            let retained_bottom = retained_offset.saturating_add(self.scroll_bottom);
            let row = self.grid.remove(self.scroll_top);
            if self.retain_scrolled_row(row) {
                self.scrollback_origin = self.scrollback_origin.saturating_add(1);
                // The history ring was already full. Its oldest retained row
                // disappeared and every surviving retained coordinate moved up
                // by one, even though the grid row leaving at the bottom of the
                // combined history remains represented in scrollback.
                self.retained_row_motions.push(RetainedRowMotion::Up {
                    buffer,
                    top: 0,
                    bottom: retained_offset.saturating_add(self.rows).saturating_sub(1),
                    count: 1,
                });
            } else if self.primary_screen.is_some() || self.scroll_top > 0 {
                // Alternate-screen and lower DECSTBM regions do not retain the
                // row that leaves their top. The surviving rows move within the
                // current frame and visual annotations must move with them.
                self.retained_row_motions.push(RetainedRowMotion::Up {
                    buffer,
                    top: retained_top,
                    bottom: retained_bottom,
                    count: 1,
                });
            }
            self.grid
                .insert(self.scroll_bottom, vec![Cell::blank(); self.cols]);
        }
    }

    /// Applies CSI SU inside the active DECSTBM scroll region. On the primary
    /// screen, rows leaving a top-anchored region are shell history; on the
    /// alternate screen they are transient app frames.
    fn scroll_up(&mut self, count: usize) {
        self.scroll_region_up(count);
    }

    /// Applies CSI SD inside the active DECSTBM scroll region. Reverse
    /// scrolling never invents local history.
    fn scroll_down(&mut self, count: usize) {
        for _ in 0..count.min(self.scroll_bottom - self.scroll_top + 1) {
            let retained_offset = self.scrollback.len();
            self.retained_row_motions.push(RetainedRowMotion::Down {
                buffer: self.active_buffer(),
                top: retained_offset.saturating_add(self.scroll_top),
                bottom: retained_offset.saturating_add(self.scroll_bottom),
                count: 1,
            });
            self.grid.remove(self.scroll_bottom);
            self.grid
                .insert(self.scroll_top, vec![Cell::blank(); self.cols]);
        }
    }

    /// Applies Reverse Index (`ESC M`): move up one row, or insert a blank row
    /// at the top margin when the cursor is already there. Codex uses this with
    /// DECSTBM to insert transcript history without moving its composer/status
    /// rows outside the active region.
    fn reverse_index(&mut self) {
        self.cancel_pending_wrap();
        if self.cursor_row == self.scroll_top {
            self.scroll_down(1);
        } else {
            self.cursor_row = self.cursor_row.saturating_sub(1);
        }
    }

    fn tab(&mut self) {
        let next = ((self.cursor_col / 8) + 1) * 8;
        self.cursor_col = next.min(self.cols - 1);
    }

    fn sgr(&mut self) {
        let mut state = SgrState::from_style(self.cursor_style());
        state.apply(&self.params);
        let canonical = state.canonical();
        debug_assert!(canonical.len() <= STYLE_BYTES_MAX);
        self.style = intern_style(canonical);
    }

    fn save_cursor(&mut self) {
        self.saved_cursor = Some((self.cursor_row, self.cursor_col));
    }

    fn restore_cursor(&mut self) {
        if let Some((row, col)) = self.saved_cursor {
            self.cursor_row = row;
            self.cursor_col = col;
        }
    }

    /// Applies the DEC private modes that change the visible buffer.  Codex's
    /// ratatui renderer uses 1049; accepting the older 47/1047 variants keeps
    /// the pane compatible with other full-screen agents as well.
    fn set_private_modes(&mut self) {
        for mode in self.private_modes() {
            match mode {
                1 => self.application_cursor = true,
                9 => self.mouse_protocol_mode = checkpoint::MouseProtocolMode::Press,
                1000 => self.mouse_protocol_mode = checkpoint::MouseProtocolMode::PressRelease,
                1002 => self.mouse_protocol_mode = checkpoint::MouseProtocolMode::ButtonMotion,
                1003 => self.mouse_protocol_mode = checkpoint::MouseProtocolMode::AnyMotion,
                1005 => self.mouse_encoding = checkpoint::MouseProtocolEncoding::Utf8,
                1006 => self.mouse_encoding = checkpoint::MouseProtocolEncoding::Sgr,
                2004 => self.bracketed_paste = true,
                2026 if !self.replaying_synchronized_output => {
                    self.synchronized_output = Some(Vec::new());
                }
                47 | 1047 | 1049 => self.enter_alternate_screen(),
                _ => {}
            }
        }
    }

    fn reset_private_modes(&mut self) {
        for mode in self.private_modes() {
            match mode {
                1 => self.application_cursor = false,
                9 if self.mouse_protocol_mode == checkpoint::MouseProtocolMode::Press => {
                    self.mouse_protocol_mode = checkpoint::MouseProtocolMode::None;
                }
                1000 if self.mouse_protocol_mode == checkpoint::MouseProtocolMode::PressRelease => {
                    self.mouse_protocol_mode = checkpoint::MouseProtocolMode::None;
                }
                1002 if self.mouse_protocol_mode == checkpoint::MouseProtocolMode::ButtonMotion => {
                    self.mouse_protocol_mode = checkpoint::MouseProtocolMode::None;
                }
                1003 if self.mouse_protocol_mode == checkpoint::MouseProtocolMode::AnyMotion => {
                    self.mouse_protocol_mode = checkpoint::MouseProtocolMode::None;
                }
                1005 if self.mouse_encoding == checkpoint::MouseProtocolEncoding::Utf8 => {
                    self.mouse_encoding = checkpoint::MouseProtocolEncoding::Default;
                }
                1006 if self.mouse_encoding == checkpoint::MouseProtocolEncoding::Sgr => {
                    self.mouse_encoding = checkpoint::MouseProtocolEncoding::Default;
                }
                2004 => self.bracketed_paste = false,
                47 | 1047 | 1049 => self.leave_alternate_screen(),
                // A matching 2026 reset is buffered and commits before it is
                // parsed. An unmatched reset, like every unknown mode, has no
                // state to change.
                _ => {}
            }
        }
    }

    fn private_modes(&self) -> Vec<usize> {
        self.params
            .strip_prefix('?')
            .map_or_else(Vec::new, |values| {
                values
                    .split(';')
                    .filter_map(|value| value.parse::<usize>().ok())
                    .collect()
            })
    }

    fn enter_alternate_screen(&mut self) {
        if self.primary_screen.is_some() {
            return;
        }
        if 2 * self.rows * self.cols > self.output_budget.cells {
            self.budget_events.alternate_refusals += 1;
            return;
        }
        self.budget_events.trimmed_rows +=
            self.trim_for_geometry(self.output_budget, self.rows, self.cols, 2);
        self.primary_screen = Some(Box::new(ScreenBuffer {
            grid: std::mem::take(&mut self.grid),
            scrollback: std::mem::take(&mut self.scrollback),
            scrollback_origin: std::mem::take(&mut self.scrollback_origin),
            cursor_row: self.cursor_row,
            cursor_col: self.cursor_col,
            style: std::mem::take(&mut self.style),
            saved_cursor: self.saved_cursor.take(),
            scroll_top: self.scroll_top,
            scroll_bottom: self.scroll_bottom,
        }));
        self.grid = vec![vec![Cell::blank(); self.cols]; self.rows];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
    }

    fn leave_alternate_screen(&mut self) {
        let Some(primary) = self.primary_screen.take() else {
            return;
        };
        self.grid = primary.grid;
        self.scrollback = primary.scrollback;
        self.scrollback_origin = primary.scrollback_origin;
        self.cursor_row = primary.cursor_row;
        self.cursor_col = primary.cursor_col;
        self.style = primary.style;
        self.saved_cursor = primary.saved_cursor;
        self.scroll_top = primary.scroll_top;
        self.scroll_bottom = primary.scroll_bottom;
    }

    /// Reads the `idx`-th `;`-separated numeric CSI parameter, or `default` when
    /// it is absent or not a number (e.g. a private `?` marker).
    fn param(&self, idx: usize, default: usize) -> usize {
        self.params
            .split(';')
            .nth(idx)
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(default)
    }

    /// Reads a 1-based/count CSI parameter where ECMA-48 treats an explicit `0`
    /// as the default value.
    fn nonzero_param(&self, idx: usize, default: usize) -> usize {
        match self.param(idx, default) {
            0 => default,
            value => value,
        }
    }
}

impl Phase {
    /// The serializable checkpoint representation of this parser position.
    const fn to_checkpoint(self) -> DecoderPhase {
        match self {
            Self::Ground => DecoderPhase::Ground,
            Self::Escape => DecoderPhase::Escape,
            Self::Csi => DecoderPhase::Csi,
            Self::CsiOverflow => DecoderPhase::CsiOverflow,
            Self::Osc => DecoderPhase::Osc,
            Self::Charset => DecoderPhase::Charset,
        }
    }

    /// Restores a parser position from its checkpoint representation.
    const fn from_checkpoint(phase: DecoderPhase) -> Self {
        match phase {
            DecoderPhase::Ground => Self::Ground,
            DecoderPhase::Escape => Self::Escape,
            DecoderPhase::Csi => Self::Csi,
            DecoderPhase::CsiOverflow => Self::CsiOverflow,
            DecoderPhase::Osc => Self::Osc,
            DecoderPhase::Charset => Self::Charset,
        }
    }
}

/// Assigns a stable index to each distinct SGR style string encountered while
/// building a checkpoint, so repeated styles are carried once and cells
/// reference the interned table by index.
#[derive(Default)]
struct StyleInterner {
    ids: HashMap<String, u32>,
    table: Vec<String>,
}

impl StyleInterner {
    #[allow(clippy::cast_possible_truncation)] // 値域は画面・バッファの上限で先に押さえてあり、この変換で失われる桁は無い。
    fn intern(&mut self, style: &str) -> u32 {
        if let Some(&id) = self.ids.get(style) {
            return id;
        }
        // Distinct styles are bounded by the cell count (well within `u32`).
        let id = self.table.len() as u32;
        self.table.push(style.to_owned());
        self.ids.insert(style.to_owned(), id);
        id
    }
}

/// Run-length encodes a row of cells into [`CellRun`]s, interning styles.
fn encode_row(row: &[Cell], styles: &mut StyleInterner) -> RowCheckpoint {
    let mut runs: Vec<CellRun> = Vec::new();
    for cell in row {
        let style_id = styles.intern(cell.style());
        match runs.last_mut() {
            Some(last)
                if last.style_id == style_id
                    && last.ch == cell.ch
                    && last.marks == cell.marks
                    && last.continuation == cell.continuation
                    && last.wrapped == cell.wrapped
                    && last.wrap_padding == cell.wrap_padding =>
            {
                last.repeat += 1;
            }
            _ => runs.push(CellRun {
                style_id,
                ch: cell.ch,
                marks: cell.marks,
                continuation: cell.continuation,
                wrapped: cell.wrapped,
                wrap_padding: cell.wrap_padding,
                repeat: 1,
            }),
        }
    }
    RowCheckpoint { runs }
}

/// Validates one row's style indices and run-length expansion without allocating
/// any cells.
// `cols` is already validated `<= COLS_MAX`, so it fits `u32` in the error.
#[allow(clippy::cast_possible_truncation)] // 値域は画面・バッファの上限で先に押さえてあり、この変換で失われる桁は無い。
fn validate_row(
    row: &RowCheckpoint,
    cols: usize,
    style_count: usize,
) -> Result<(), CheckpointError> {
    let mut total: u32 = 0;
    for run in &row.runs {
        if run.style_id as usize >= style_count {
            return Err(CheckpointError::StyleIdOutOfRange {
                id: run.style_id,
                styles: style_count,
            });
        }
        total = total
            .checked_add(run.repeat)
            .ok_or(CheckpointError::RowRepeatOverflow)?;
    }
    if total as usize != cols {
        return Err(CheckpointError::RowLength {
            expected: cols as u32,
            actual: total,
        });
    }
    Ok(())
}

/// Expands an already-validated [`RowCheckpoint`] into sanitized cells. Passing
/// `styles: None` leaves every cell unstyled so plain-text search avoids
/// allocating or cloning SGR strings.
fn expand_validated_row(row: &RowCheckpoint, cols: usize, styles: Option<&[Style]>) -> Vec<Cell> {
    let mut cells = Vec::with_capacity(cols);
    for run in &row.runs {
        let ch = if run.continuation {
            '\0'
        } else if crate::domain::presentation_text::presentation_character_is_safe(run.ch)
            && UnicodeWidthChar::width(run.ch).is_some_and(|width| width > 0)
        {
            run.ch
        } else {
            ' '
        };
        let style = styles.and_then(|table| table[run.style_id as usize].clone());
        let mut cell = Cell {
            ch,
            marks: CombiningMarks::default(),
            style,
            continuation: run.continuation,
            wrapped: run.wrapped,
            wrap_padding: run.wrap_padding && run.ch == ' ' && !run.continuation,
        };
        for mark in run.marks.into_iter().flatten() {
            cell.add_mark(mark);
        }
        for _ in 0..run.repeat {
            cells.push(cell.clone());
        }
    }
    sanitize_decoded_row(&mut cells);
    cells
}

/// Decodes one validated row without styles for plain-text search.
pub(crate) fn decode_validated_row_unstyled(row: &RowCheckpoint, cols: usize) -> Vec<Cell> {
    expand_validated_row(row, cols, None)
}

/// Decodes a run-length row into exactly `cols` cells, validating the run
/// repeats (arithmetic → budget) before allocating and sanitizing hostile
/// character/continuation combinations so grid invariants always hold.
fn decode_row(
    row: &RowCheckpoint,
    cols: usize,
    styles: &[Style],
) -> Result<Vec<Cell>, CheckpointError> {
    validate_row(row, cols, styles.len())?;
    Ok(expand_validated_row(row, cols, Some(styles)))
}

fn sanitize_decoded_row(cells: &mut [Cell]) {
    let cols = cells.len();
    for cell in &mut cells[..cols.saturating_sub(1)] {
        cell.wrapped = false;
    }
    let mut col = 0;
    while col < cols {
        if cells[col].continuation {
            cells[col].ch = ' ';
            cells[col].continuation = false;
            col += 1;
            continue;
        }
        let width = UnicodeWidthChar::width(cells[col].ch).unwrap_or(1);
        if width == 2 {
            if col + 1 < cols && cells[col + 1].continuation {
                col += 2;
            } else {
                cells[col].ch = '\u{fffd}';
                cells[col].marks = CombiningMarks::default();
                col += 1;
            }
        } else {
            col += 1;
        }
    }
}

impl ScreenCheckpoint {
    /// Validates every structural invariant of the checkpoint (schema version,
    /// geometry, table bounds, buffer row counts, cursor/region bounds, style
    /// indices, and per-row run lengths) without allocating a full [`VtScreen`].
    ///
    /// # Errors
    ///
    /// Returns the first [`CheckpointError`] violated by the checkpoint.
    pub fn validate(&self) -> Result<(), CheckpointError> {
        let geometry = self.validated_geometry()?;
        let (rows, cols) = (geometry.rows, geometry.cols);
        let style_count = self.styles.len();
        validate_buffer(&self.primary, rows, cols, style_count)?;
        if let Some(alt) = &self.alternate {
            validate_buffer(alt, rows, cols, style_count)?;
        }
        Ok(())
    }
}

impl VtScreen {
    /// Captures the complete screen state as a versioned semantic checkpoint.
    ///
    /// The `primary` buffer is always present; when a full-screen application
    /// owns the alternate buffer, the saved primary is captured as `primary`
    /// and the live alternate as `alternate`. Styles are interned into a shared
    /// table that cells reference by index.
    // Geometry and cursor/region coordinates are terminal dimensions bounded far
    // within `u32`; a screen larger than `u32` is not representable and would be
    // rejected on decode.
    // 値域は画面・バッファの上限で先に押さえてあり、この変換で失われる桁は無い。
    #[allow(clippy::cast_possible_truncation)]
    #[must_use]
    pub fn checkpoint(&self) -> ScreenCheckpoint {
        let mut styles = StyleInterner::default();
        let (active, primary, alternate) = if let Some(saved) = &self.primary_screen {
            // A full-screen app owns the alternate buffer: the live parser
            // fields are the alternate; `primary_screen` holds the background.
            let alternate = self.live_buffer_checkpoint(&mut styles);
            let primary = buffer_checkpoint_from(saved, &mut styles);
            (ActiveBuffer::Alternate, primary, Some(alternate))
        } else {
            // The primary buffer is live.
            let primary = self.live_buffer_checkpoint(&mut styles);
            (ActiveBuffer::Primary, primary, None)
        };
        ScreenCheckpoint {
            schema_version: SCHEMA_VERSION,
            geometry: Geometry {
                rows: self.rows as u32,
                cols: self.cols as u32,
            },
            active,
            primary,
            alternate,
            decoder: DecoderCheckpoint {
                phase: self.phase.to_checkpoint(),
                params: self.params.clone(),
                utf8_pending: self.utf8_pending.clone(),
                utf8_needed: self.utf8_needed as u8,
                synchronized_output: self.synchronized_output.clone(),
            },
            application_cursor: self.application_cursor,
            bracketed_paste: self.bracketed_paste,
            mouse_protocol_mode: self.mouse_protocol_mode,
            mouse_encoding: self.mouse_encoding,
            styles: styles.table,
        }
    }

    /// Encodes the live parser buffer (grid / scrollback / cursor / region /
    /// pending style) into a [`BufferCheckpoint`].
    // Cursor/region coordinates are bounded terminal dimensions (see `checkpoint`).
    #[allow(clippy::cast_possible_truncation)] // 値域は画面・バッファの上限で先に押さえてあり、この変換で失われる桁は無い。
    fn live_buffer_checkpoint(&self, styles: &mut StyleInterner) -> BufferCheckpoint {
        BufferCheckpoint {
            grid: self
                .grid
                .iter()
                .map(|row| encode_row(row, styles))
                .collect(),
            scrollback: self
                .scrollback
                .iter()
                .map(|row| encode_row(row, styles))
                .collect(),
            scrollback_origin: self.scrollback_origin,
            cursor: (self.cursor_row as u32, self.cursor_col as u32),
            saved_cursor: self.saved_cursor.map(|(row, col)| (row as u32, col as u32)),
            scroll_region: (self.scroll_top as u32, self.scroll_bottom as u32),
            style_id: styles.intern(self.cursor_style()),
        }
    }

    /// Reconstructs a screen from a checkpoint, or fails closed with a typed
    /// [`CheckpointError`].
    ///
    /// Decoding follows **arithmetic check → budget check → allocate**: geometry
    /// and table lengths are validated first, then every row's run repeats and
    /// style indices, so an out-of-range, overflowing or hostile checkpoint is
    /// rejected before any grid is allocated. It never panics, never allocates
    /// unbounded and never yields a corrupt parser.
    ///
    /// # Errors
    ///
    /// Returns a [`CheckpointError`] describing the first bound the checkpoint
    /// violates (unknown schema, out-of-range geometry, overflow, oversized
    /// tables, style index out of range, malformed rows, cursor/region out of
    /// range, or `active`/`alternate` disagreement).
    pub fn from_checkpoint(cp: &ScreenCheckpoint) -> Result<Self, CheckpointError> {
        let geometry = cp.validated_geometry()?;
        let (rows, cols) = (geometry.rows, geometry.cols);
        let styles: Vec<Style> = cp
            .styles
            .iter()
            .map(|style| intern_style(SgrState::from_style(style).canonical()))
            .collect();

        let primary = decode_buffer(&cp.primary, rows, cols, &styles)?;
        let alternate = match &cp.alternate {
            Some(alt) => Some(decode_buffer(alt, rows, cols, &styles)?),
            None => None,
        };

        let mut screen = Self::new(rows, cols);
        screen.phase = Phase::from_checkpoint(cp.decoder.phase);
        if cp
            .decoder
            .params
            .bytes()
            .all(|byte| matches!(byte, 0x20..=0x3f))
        {
            screen.params.clone_from(&cp.decoder.params);
        }
        let needed = cp.decoder.utf8_needed as usize;
        if let Some((&lead, rest)) = cp.decoder.utf8_pending.split_first()
            && matches!(needed, 2..=4)
            && cp.decoder.utf8_pending.len() < needed
            && utf8_len(lead) == needed
            && rest.iter().all(|byte| byte & 0xC0 == 0x80)
        {
            screen.utf8_pending.clone_from(&cp.decoder.utf8_pending);
            screen.utf8_needed = needed;
        }
        screen
            .synchronized_output
            .clone_from(&cp.decoder.synchronized_output);
        screen.application_cursor = cp.application_cursor;
        screen.bracketed_paste = cp.bracketed_paste;
        screen.mouse_protocol_mode = cp.mouse_protocol_mode;
        screen.mouse_encoding = cp.mouse_encoding;

        match alternate {
            // The alternate buffer is live; the primary is the saved background.
            Some(alt) => {
                screen.install_live_buffer(alt);
                screen.primary_screen = Some(Box::new(ScreenBuffer {
                    grid: primary.grid,
                    scrollback: primary.scrollback,
                    scrollback_origin: primary.scrollback_origin,
                    cursor_row: primary.cursor_row,
                    cursor_col: primary.cursor_col,
                    style: primary.style,
                    saved_cursor: primary.saved_cursor,
                    scroll_top: primary.scroll_top,
                    scroll_bottom: primary.scroll_bottom,
                }));
            }
            // The primary buffer is live.
            None => screen.install_live_buffer(primary),
        }
        Ok(screen)
    }

    /// Moves a decoded buffer into the live parser fields.
    fn install_live_buffer(&mut self, buffer: DecodedBuffer) {
        self.grid = buffer.grid;
        self.scrollback = buffer.scrollback;
        self.scrollback_origin = buffer.scrollback_origin;
        self.cursor_row = buffer.cursor_row;
        self.cursor_col = buffer.cursor_col;
        self.style = buffer.style;
        self.saved_cursor = buffer.saved_cursor;
        self.scroll_top = buffer.scroll_top;
        self.scroll_bottom = buffer.scroll_bottom;
    }
}

/// A [`BufferCheckpoint`] decoded and validated into owned parser fields.
struct DecodedBuffer {
    grid: Vec<Vec<Cell>>,
    scrollback: VecDeque<Vec<Cell>>,
    scrollback_origin: u64,
    cursor_row: usize,
    cursor_col: usize,
    style: Style,
    saved_cursor: Option<(usize, usize)>,
    scroll_top: usize,
    scroll_bottom: usize,
}

/// Builds a [`BufferCheckpoint`] from a saved (background primary) screen.
// Cursor/region coordinates are bounded terminal dimensions (see `checkpoint`).
#[allow(clippy::cast_possible_truncation)] // 値域は画面・バッファの上限で先に押さえてあり、この変換で失われる桁は無い。
fn buffer_checkpoint_from(buffer: &ScreenBuffer, styles: &mut StyleInterner) -> BufferCheckpoint {
    BufferCheckpoint {
        grid: buffer
            .grid
            .iter()
            .map(|row| encode_row(row, styles))
            .collect(),
        scrollback: buffer
            .scrollback
            .iter()
            .map(|row| encode_row(row, styles))
            .collect(),
        scrollback_origin: buffer.scrollback_origin,
        cursor: (buffer.cursor_row as u32, buffer.cursor_col as u32),
        saved_cursor: buffer
            .saved_cursor
            .map(|(row, col)| (row as u32, col as u32)),
        scroll_region: (buffer.scroll_top as u32, buffer.scroll_bottom as u32),
        style_id: styles.intern(buffer.style.as_deref().map_or("", String::as_str)),
    }
}

/// Bounds-checks one buffer header (row counts, style index, cursors, scroll
/// region) without allocating any cells.
// `rows`/`cols` are already validated `<= ROWS_MAX`/`COLS_MAX`, so the width
// echoed back in error variants fits `u32`.
#[allow(clippy::cast_possible_truncation)] // 値域は画面・バッファの上限で先に押さえてあり、この変換で失われる桁は無い。
fn validate_buffer_header(
    buffer: &BufferCheckpoint,
    rows: usize,
    cols: usize,
    style_count: usize,
) -> Result<(), CheckpointError> {
    if buffer.grid.len() != rows {
        return Err(CheckpointError::GridRowCount {
            expected: rows as u32,
            actual: buffer.grid.len(),
        });
    }
    if buffer.scrollback.len() > SCROLLBACK_MAX {
        return Err(CheckpointError::ScrollbackTooLong(buffer.scrollback.len()));
    }
    if buffer.style_id as usize >= style_count {
        return Err(CheckpointError::StyleIdOutOfRange {
            id: buffer.style_id,
            styles: style_count,
        });
    }
    // Cursor may rest one column past the last cell (the wrap-pending position),
    // so columns are bounded inclusively by `cols`.
    check_cursor(buffer.cursor, rows, cols)?;
    if let Some(saved) = buffer.saved_cursor {
        check_cursor(saved, rows, cols)?;
    }
    let (top, bottom) = buffer.scroll_region;
    if bottom as usize >= rows || top > bottom {
        return Err(CheckpointError::ScrollRegionInvalid { top, bottom });
    }
    Ok(())
}

/// Validates a buffer header and every grid/scrollback row without allocating.
fn validate_buffer(
    buffer: &BufferCheckpoint,
    rows: usize,
    cols: usize,
    style_count: usize,
) -> Result<(), CheckpointError> {
    validate_buffer_header(buffer, rows, cols, style_count)?;
    for row in buffer.grid.iter().chain(buffer.scrollback.iter()) {
        validate_row(row, cols, style_count)?;
    }
    Ok(())
}

/// Decodes and bounds-checks one buffer against the validated `rows`/`cols`.
fn decode_buffer(
    buffer: &BufferCheckpoint,
    rows: usize,
    cols: usize,
    styles: &[Style],
) -> Result<DecodedBuffer, CheckpointError> {
    validate_buffer_header(buffer, rows, cols, styles.len())?;
    let (top, bottom) = buffer.scroll_region;

    let grid = buffer
        .grid
        .iter()
        .map(|row| decode_row(row, cols, styles))
        .collect::<Result<Vec<_>, _>>()?;
    let scrollback = buffer
        .scrollback
        .iter()
        .map(|row| decode_row(row, cols, styles))
        .collect::<Result<VecDeque<_>, _>>()?;

    Ok(DecodedBuffer {
        grid,
        scrollback,
        scrollback_origin: buffer.scrollback_origin,
        cursor_row: buffer.cursor.0 as usize,
        cursor_col: buffer.cursor.1 as usize,
        style: styles[buffer.style_id as usize].clone(),
        saved_cursor: buffer
            .saved_cursor
            .map(|(row, col)| (row as usize, col as usize)),
        scroll_top: top as usize,
        scroll_bottom: bottom as usize,
    })
}

/// Validates a `(row, col)` cursor: the row must be inside the grid and the
/// column at most one past the last cell.
fn check_cursor((row, col): (u32, u32), rows: usize, cols: usize) -> Result<(), CheckpointError> {
    if row as usize >= rows || col as usize > cols {
        return Err(CheckpointError::CursorOutOfRange { row, col });
    }
    Ok(())
}

/// Non-continuation characters of a row as a `String` (wide-glyph continuation
/// cells dropped, trailing spaces kept).
#[must_use]
pub fn row_text(row: &[Cell]) -> String {
    row.iter()
        .filter(|cell| !cell.continuation)
        .flat_map(Cell::chars)
        .collect()
}

/// Drops the oldest rows so at most `keep_rows` remain, returning the count.
fn trim_rows(rows: &mut VecDeque<Vec<Cell>>, keep_rows: usize) -> usize {
    let dropped = rows.len().saturating_sub(keep_rows);
    rows.drain(..dropped);
    if dropped > 0 && rows.is_empty() {
        rows.shrink_to_fit();
    }
    dropped
}

/// Appends one history row and evicts at most one oldest row in O(1).
fn append_scrollback(rows: &mut VecDeque<Vec<Cell>>, row: Vec<Cell>, max_rows: usize) -> bool {
    if max_rows == 0 {
        return false;
    }
    let evicted = if rows.len() >= max_rows {
        rows.pop_front();
        true
    } else {
        false
    };
    rows.push_back(row);
    evicted
}

fn resize_row(row: &mut Vec<Cell>, cols: usize) {
    let wrapped = row.iter().any(Cell::wrapped);
    // Row capacity backs the cell budget. Avoid amortized doubling on a
    // one-column growth and give clipped cells back on shrink.
    row.truncate(cols);
    row.reserve_exact(cols - row.len());
    row.resize(cols, Cell::blank());
    row.shrink_to_fit();
    for cell in row.iter_mut() {
        cell.wrapped = false;
    }
    if wrapped && let Some(cell) = row.last_mut() {
        cell.wrapped = true;
    }
    let mut column = 0;
    while column < row.len() {
        if row[column].continuation {
            row[column] = Cell::blank();
            column += 1;
            continue;
        }
        let width = UnicodeWidthChar::width(row[column].ch).unwrap_or(0).max(1);
        if width > 1 {
            let complete = (1..width).all(|offset| {
                row.get(column + offset)
                    .is_some_and(|cell| cell.continuation)
            });
            if complete {
                column += width;
                continue;
            }
            row[column].ch = '\u{fffd}';
            row[column].marks = CombiningMarks::default();
        }
        column += 1;
    }
}

/// Clears every complete glyph intersecting `[start, end)`. A cursor can land
/// on either half of a wide glyph, and VT erase/overwrite operations must not
/// leave an orphan leader or continuation behind.
fn clear_glyph_range(row: &mut [Cell], start: usize, end: usize, fill: &Cell) {
    for column in start.min(row.len())..end.min(row.len()) {
        clear_glyph_at(row, column, fill);
    }
}

fn clear_glyph_at(row: &mut [Cell], column: usize, fill: &Cell) {
    debug_assert!(
        column < row.len(),
        "glyph clear range is clamped to the row"
    );
    let mut leader = column;
    while leader > 0 && row[leader].continuation {
        leader -= 1;
    }
    row[leader] = fill.clone();
    let mut continuation = leader + 1;
    while continuation < row.len() && row[continuation].continuation {
        row[continuation] = fill.clone();
        continuation += 1;
    }
}

fn resize_buffer(buffer: &mut ScreenBuffer, rows: usize, cols: usize, old_rows: usize) {
    for row in buffer.grid.iter_mut().chain(&mut buffer.scrollback) {
        resize_row(row, cols);
    }
    buffer.grid.resize_with(rows, || vec![Cell::blank(); cols]);
    buffer.cursor_row = buffer.cursor_row.min(rows - 1);
    buffer.cursor_col = buffer.cursor_col.min(cols - 1);
    buffer.saved_cursor = buffer
        .saved_cursor
        .map(|(row, col)| (row.min(rows - 1), col.min(cols - 1)));
    buffer.scroll_top = buffer.scroll_top.min(rows - 1);
    buffer.scroll_bottom = if buffer.scroll_bottom + 1 == old_rows {
        rows - 1
    } else {
        buffer.scroll_bottom.min(rows - 1)
    };
    if buffer.scroll_top >= buffer.scroll_bottom {
        buffer.scroll_top = 0;
        buffer.scroll_bottom = rows - 1;
    }
}

/// The byte length of a UTF-8 sequence from its lead byte, or `1` when the byte
/// cannot begin a multibyte sequence.
fn utf8_len(lead: u8) -> usize {
    match lead {
        0xf0..=0xf7 => 4,
        0xe0..=0xef => 3,
        0xc0..=0xdf => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=core expires=2027-01-31 tests=module_unit_contract
    use super::*;

    /// Trimmed text of each visible grid row — the unstyled projection the TUI
    /// renderer produces for a plain (no-SGR) screen. Asserting parser state
    /// through this keeps these tests independent of the rendering face.
    fn rows(screen: &VtScreen) -> Vec<String> {
        screen
            .grid()
            .iter()
            .map(|row| row_text(row).trim_end().to_owned())
            .collect()
    }

    /// Trimmed scrollback rows followed by trimmed visible rows, with trailing
    /// fully-blank rows dropped — the plain projection over the retained grid.
    fn rows_with_scrollback(screen: &VtScreen) -> Vec<String> {
        let mut out: Vec<String> = screen
            .scrollback()
            .chain(screen.grid().iter().map(Vec::as_slice))
            .map(|row| row_text(row).trim_end().to_owned())
            .collect();
        while out.last().is_some_and(String::is_empty) {
            out.pop();
        }
        out
    }

    fn screen_after(rows_n: usize, cols: usize, bytes: &[u8]) -> Vec<String> {
        let mut screen = VtScreen::new(rows_n, cols);
        screen.advance(bytes);
        rows(&screen)
    }

    #[test]
    fn plain_text_writes_at_the_cursor_and_trims_trailing_blanks() {
        assert_eq!(screen_after(2, 10, b"hello"), vec!["hello", ""]);
    }

    #[test]
    fn geometry_is_clamped_to_a_valid_cell() {
        let screen = VtScreen::new(0, 0);
        assert_eq!(rows(&screen), vec![String::new()]);
        assert_eq!(screen.cursor(), (0, 0));

        let rows_clamped = VtScreen::new(ROWS_MAX as usize + 1, 1).checkpoint();
        assert_eq!(rows_clamped.geometry.rows, ROWS_MAX);
        let cols_clamped = VtScreen::new(1, COLS_MAX as usize + 1).checkpoint();
        assert_eq!(cols_clamped.geometry.cols, COLS_MAX);
    }

    #[test]
    fn resize_clips_scrollback_without_creating_additional_rows() {
        let mut screen = VtScreen::new(2, 10);
        screen.advance(b"first-row\r\nsecond-row\r\nthird-row");
        assert_eq!(
            rows_with_scrollback(&screen),
            vec!["first-row", "second-row", "third-row"]
        );

        screen.resize(2, 5);
        assert_eq!(
            rows_with_scrollback(&screen),
            vec!["first", "secon", "third"]
        );
    }

    #[test]
    fn budgeted_resize_keeps_exact_row_capacity_in_both_buffers() {
        let mut checkpoint =
            built(2, 8, &[b"a\r\nb\r\nc\r\nd\r\ne\r\nf\x1b7\x1b[?1049halt"]).checkpoint();
        // The wire format permits history on both buffers.
        checkpoint
            .alternate
            .as_mut()
            .unwrap()
            .scrollback
            .clone_from(&checkpoint.primary.scrollback);
        let mut screen = VtScreen::from_checkpoint(&checkpoint).unwrap();
        let budget = ScreenCellBudget {
            cells: 8 * 9,
            history: 4 * 9,
        };
        for (height, width, dropped) in [(2, 9, 4), (4, 3, 0), (2, 8, 0), (2, 9, 0)] {
            assert_eq!(screen.resize_with_budget(height, width, budget), dropped);
            let primary = screen.primary_screen.as_ref().unwrap();
            let mut allocated_cells = 0;
            for row in screen
                .grid
                .iter()
                .chain(&screen.scrollback)
                .chain(&primary.grid)
                .chain(&primary.scrollback)
            {
                assert_eq!((row.len(), row.capacity()), (width, width));
                allocated_cells += row.capacity();
            }
            assert_eq!(allocated_cells, screen.retained_cells());
            assert!(allocated_cells <= budget.cells);
            assert_eq!(
                (screen.scrollback_origin, primary.scrollback_origin),
                (2, 2)
            );
        }
        assert_eq!(rows_with_scrollback(&screen), ["c", "d", "alt"]);
        screen.advance(b"\x1b[?1049l\x1b8");
        assert_eq!(rows_with_scrollback(&screen), ["c", "d", "e", "f"]);
        assert_eq!(screen.cursor(), (1, 1));
    }

    #[test]
    fn alternate_entry_and_resize_preserve_every_saved_row_that_fits() {
        let mut screen = built(2, 4, &[b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh"]);
        let budget = ScreenCellBudget {
            cells: 32,
            history: 24,
        };
        // Six lines of history fill the primary allowance. Two visible
        // alternate rows displace just two, leaving all four slots usable.
        let (_, events) = screen.advance_with_budget(b"\x1b[?1049h", budget);
        assert_eq!(events.trimmed_rows, 2);
        assert_eq!(screen.retained_cells(), 32);
        assert_eq!(screen.saved_history_rows(), 4);
        assert_eq!(screen.resize_with_budget(2, 5, budget), 2);
        assert_eq!(screen.retained_cells(), 30);
        screen.advance(b"\x1b[?1049l");
        assert_eq!(screen.scrollback_origin(), 4);
        assert_eq!(rows_with_scrollback(&screen), ["e", "f", "g", "h"]);
    }

    #[test]
    fn output_budget_tracks_evictions_even_within_one_chunk() {
        let mut screen = VtScreen::new(2, 4);
        let budget = ScreenCellBudget {
            cells: 16,
            history: 7,
        };
        let (_, events) = screen.advance_with_budget(b"a\r\nb\r\nc\r\nd\r\ne", budget);
        assert_eq!(events.trimmed_rows, 2);
        assert_eq!(rows_with_scrollback(&screen), ["c", "d", "e"]);
        // A transient switch must make room even if the chunk ends on primary.
        let (_, events) = screen.advance_with_budget(b"\x1b[?47halt\x1b[?47l", budget);
        assert_eq!(events.trimmed_rows, 1);
        assert_eq!(events.alternate_refusals, 0);
        assert_eq!(rows_with_scrollback(&screen), ["d", "e"]);
        assert_eq!(screen.scrollback_origin(), 3);

        let (_, events) = screen.advance_with_budget(
            b"\r\nf\x1b[?1047h",
            ScreenCellBudget {
                cells: 8,
                history: 0,
            },
        );
        assert_eq!(events.trimmed_rows, 1);
        assert_eq!(events.alternate_refusals, 1);
        assert_eq!(screen.scrollback_origin(), 4);
        assert_eq!(rows_with_scrollback(&screen), ["e", "f"]);
        // The operation's policy and counters do not leak into the next feed.
        screen.advance(b"\x1b[?1047h");
        assert_eq!(screen.active_buffer(), ActiveBuffer::Alternate);
        assert_eq!(
            screen.advance_with_budget(b"", budget).1,
            ScreenBudgetEvents::default()
        );
    }

    #[test]
    fn resize_covers_same_size_alternate_buffer_growth_and_helpers() {
        let mut screen = VtScreen::new(3, 4);
        screen.advance(b"one\r\ntwo\r\nthree\r\nfour");
        screen.resize(3, 4);

        screen.advance(b"\x1b[?1049h\x1b7\x1b[2;3ralt");
        screen.resize(1, 2);
        screen.resize(4, 6);
        screen.advance(b"\x1b[?1049l");
        assert_eq!(rows(&screen).len(), 4);

        let mut row = vec![
            Cell::blank(),
            Cell {
                continuation: true,
                ..Cell::blank()
            },
        ];
        resize_row(&mut row, 2);
        assert!(!row[1].continuation);
        let mut buffer = ScreenBuffer {
            grid: vec![vec![Cell::blank(); 2]; 3],
            scrollback: VecDeque::from([Vec::new()]),
            scrollback_origin: 0,
            cursor_row: 2,
            cursor_col: 1,
            style: None,
            saved_cursor: Some((2, 1)),
            scroll_top: 0,
            scroll_bottom: 1,
        };
        resize_buffer(&mut buffer, 2, 1, 3);
        assert_eq!(buffer.saved_cursor, Some((1, 0)));
        let mut partial_region = VtScreen::new(3, 3);
        partial_region.advance(b"\x1b[1;2r");
        partial_region.resize(4, 3);
        assert_eq!(rows(&partial_region).len(), 4);
        let mut empty = VtScreen::new(2, 2);
        empty.grid = vec![Vec::new(), Vec::new()];
        assert_eq!(empty.cells_with_scrollback(), [] as [String; 0]);
    }

    #[test]
    fn cells_keep_trailing_spaces_for_copying() {
        let mut screen = VtScreen::new(1, 5);
        screen.advance(b"a b");
        assert_eq!(rows(&screen), vec!["a b"]);
        assert_eq!(screen.cells(), vec!["a b  "]);
    }

    #[test]
    fn crlf_returns_to_column_zero_on_the_next_row() {
        assert_eq!(screen_after(3, 10, b"ab\r\ncd"), vec!["ab", "cd", ""]);
    }

    #[test]
    fn bare_line_feed_keeps_the_column() {
        // PTY output normally arrives as CRLF; a lone LF only drops a row.
        assert_eq!(screen_after(3, 6, b"ab\ncd"), vec!["ab", "  cd", ""]);
    }

    #[test]
    fn carriage_return_rewrites_the_current_line() {
        assert_eq!(screen_after(1, 10, b"abc\rX"), vec!["Xbc"]);
    }

    #[test]
    fn backspace_and_tab_reposition_the_cursor() {
        assert_eq!(screen_after(1, 20, b"abc\x08X"), vec!["abX"]);
        assert_eq!(screen_after(1, 20, b"a\tb"), vec!["a       b"]);
    }

    #[test]
    fn tab_is_clamped_to_the_last_column() {
        assert_eq!(screen_after(1, 4, b"a\tZ"), vec!["a  Z"]);
    }

    #[test]
    fn printing_past_the_width_wraps_to_the_next_row() {
        let mut screen = VtScreen::new(2, 3);
        screen.advance(b"abcd");
        assert_eq!(rows(&screen), vec!["abc", "d"]);
        assert_eq!(screen.soft_wraps_with_scrollback(), vec![true, false]);
    }

    #[test]
    fn wrap_padding_survives_rle_and_resize_without_changing_the_grid() {
        let mut screen = built(2, 4, &["ab 界".as_bytes()]);
        let first_end = |screen: &VtScreen| screen.rows_with_wrap_ends().next().unwrap().1;
        for width in [4, 8, 6, 9] {
            screen.resize(2, width);
            assert_eq!(screen.cursor(), (1, 2));
            assert_eq!(screen.cells()[0], format!("{:<width$}", "ab"));
            assert_eq!(first_end(&screen), Some(3));
            assert_roundtrip(&screen);
        }

        let mut legacy = serde_json::to_value(screen.checkpoint()).unwrap();
        let runs = legacy["primary"]["grid"][0]["runs"].as_array_mut().unwrap();
        assert!(runs[2].get("wrap_padding").is_none());
        assert!(runs[2].get("wrapped").is_none());
        assert_eq!(runs[3]["wrap_padding"], true);
        assert_eq!(runs[3]["repeat"], 5);
        assert_eq!(runs[4]["wrapped"], true);
        runs[3]["wrapped"] = false.into();
        let mixed: CellRun = serde_json::from_value(runs[3].clone()).unwrap();
        assert!(mixed.wrap_padding && !mixed.wrapped);

        // Earlier checkpoints wrote an explicit false on every other run.
        for run in runs {
            let fields = run.as_object_mut().unwrap();
            fields.remove("wrap_padding");
            fields.entry("wrapped").or_insert(false.into());
        }
        let legacy = VtScreen::from_checkpoint(&serde_json::from_value(legacy).unwrap()).unwrap();
        assert_eq!(first_end(&legacy), Some(9));
        assert_eq!(legacy.cells(), screen.cells());

        let mut checkpoint = screen.checkpoint();
        let last = checkpoint.primary.grid[0].runs.last_mut().unwrap();
        last.ch = 'X';
        let restored = VtScreen::from_checkpoint(&checkpoint).unwrap();
        assert_eq!(first_end(&restored), Some(9));
    }

    #[test]
    fn a_wide_wrap_keeps_printed_spaces_after_cursor_motion_or_resize() {
        for (width, prefix, height, expected) in [
            (4, "abc ", 3, 4),
            (4, "abc", 3, 3),
            (4, "abc \x1b[4G", 2, 4),
            (4, "a\x1b[4G", 2, 3),
            (6, "abc ", 2, 4),
            (6, "abc", 2, 3),
        ] {
            let mut screen = built(2, width, &[prefix.as_bytes()]);
            screen.resize(height, 4);
            assert_eq!(screen.cursor(), (0, 3));
            assert_roundtrip(&screen);
            let mut restored = VtScreen::from_checkpoint(&screen.checkpoint()).unwrap();
            restored.advance("界".as_bytes());
            assert_eq!(restored.cursor(), (1, 2));
            assert_eq!(
                restored.rows_with_wrap_ends().next().unwrap().1,
                Some(expected),
                "{width} columns, {prefix:?}"
            );
            assert_roundtrip(&restored);
        }
    }

    #[test]
    fn deleting_before_wrap_padding_keeps_the_boundary_at_the_right_edge() {
        let mut screen = built(2, 4, &["ab 界".as_bytes()]);
        screen.resize(2, 7);
        screen.advance(b"\x1b[1;2H\x1b[P");
        assert_eq!(screen.cells()[0], "a      ");
        assert!(screen.grid()[0][6].wrapped());
        assert_eq!(screen.rows_with_wrap_ends().next().unwrap().1, Some(2));
        assert_roundtrip(&screen);
    }

    #[test]
    fn explicit_newline_after_a_full_row_is_not_an_auto_wrap() {
        let mut screen = VtScreen::new(2, 3);
        screen.advance(b"abc\r\nd");
        assert_eq!(rows(&screen), vec!["abc", "d"]);
        assert_eq!(screen.soft_wraps_with_scrollback(), vec![false, false]);
    }

    #[test]
    fn explicit_motion_after_a_full_row_starts_at_the_last_visible_cell() {
        let mut screen = VtScreen::new(3, 4);
        screen.advance(b"\x1b[2;1Habcd");
        let checkpoint = screen.checkpoint();
        for (motion, expected) in [
            ("\n", ["", "abcd", "   X"]),
            ("\x1b[B", ["", "abcd", "   X"]),
            ("\x1b[A", ["   X", "abcd", ""]),
            ("\x1b[1d", ["   X", "abcd", ""]),
            ("\x1bM", ["   X", "abcd", ""]),
            ("\x08", ["", "abXd", ""]),
            ("\x1b[D", ["", "abXd", ""]),
            ("\x1b[2D", ["", "aXcd", ""]),
        ] {
            let mut restored = VtScreen::from_checkpoint(&checkpoint).unwrap();
            restored.advance(motion.as_bytes());
            restored.advance(b"X");
            assert_eq!(rows(&restored), expected, "{motion:?}");
            assert_eq!(restored.soft_wraps_with_scrollback(), [false; 3]);
        }
    }

    #[test]
    fn full_width_glyphs_keep_their_marks_and_only_printing_causes_a_soft_wrap() {
        let mut full = VtScreen::new(1, 4);
        full.advance("abカ".as_bytes());
        full.advance("\u{3099}".as_bytes());
        assert_eq!(full.advance_with_replies(b"\x1b[6n"), b"\x1b[1;4R");

        let mut newline = full.clone();
        newline.advance(b"\nX");
        assert_eq!(newline.cells_with_scrollback(), ["abガ", "   X"]);
        assert_eq!(newline.soft_wraps_with_scrollback(), [false, false]);

        let mut overwrite = full.clone();
        overwrite.advance(b"\x08X");
        assert_eq!(overwrite.cells(), ["abX "]);
        assert!(!overwrite.grid()[0][3].continuation());

        full.advance(b"\x1b[31mX");
        assert_eq!(full.cells_with_scrollback(), ["abガ", "X   "]);
        assert_eq!(full.soft_wraps_with_scrollback(), [true, false]);
        assert_eq!(full.grid()[0][0].style(), "\x1b[31m");
    }

    #[test]
    fn wide_characters_occupy_terminal_columns_and_advance_the_cursor() {
        let mut screen = VtScreen::new(2, 4);
        screen.advance("AあB".as_bytes());
        assert_eq!(rows(&screen), vec!["AあB", ""]);
        assert_eq!(screen.cells(), vec!["AあB", "    "]);
        assert_eq!(screen.cursor(), (0, 4));
        // The wide glyph occupies two columns: a leading cell plus a
        // continuation cell that the cell projection drops.
        let grid = screen.grid();
        assert_eq!(grid[0][1].ch(), 'あ');
        assert!(!grid[0][1].continuation());
        assert!(grid[0][2].continuation());
    }

    #[test]
    fn combining_marks_survive_every_pty_and_checkpoint_split_including_pending_wrap() {
        let bytes = "\x1b[31mカ\u{3099}し\u{3099}は\u{309a}e\u{301}q\u{301}カ\u{3099}".as_bytes();
        let mut live = VtScreen::new(2, 10);
        for split in 0..=bytes.len() {
            let mut restored = VtScreen::from_checkpoint(&live.checkpoint()).unwrap();
            restored.advance(&bytes[split..]);
            assert_eq!(rows(&restored), ["ガじぱéq\u{301}ガ", ""], "split {split}");
            assert_eq!(restored.cursor(), (0, 10));
            assert_eq!(restored.grid()[0][8].ch(), 'ガ');
            assert_eq!(restored.grid()[0][8].style(), "\x1b[31m");
            assert!(restored.grid()[0][9].continuation());
            assert!(!restored.grid()[0][9].wrapped());
            if split < bytes.len() {
                live.advance(&bytes[split..=split]);
            }
        }
        live.advance(b"X");
        assert_eq!(rows(&live), ["ガじぱéq\u{301}ガ", "X"]);
        assert!(live.grid()[0][9].wrapped());
        assert_roundtrip(&live);
    }

    #[test]
    fn fixed_size_marks_follow_glyphs_through_rle_scrollback_edits_and_clipping() {
        assert!(std::mem::size_of::<Cell>() <= 24);
        let mut screen = VtScreen::new(1, 5);
        screen.advance("q\u{301}q\u{301}q\u{300}界\u{301}".as_bytes());
        screen.advance("\u{308}".repeat(10_000).as_bytes());
        assert_eq!(screen.cells(), ["q\u{301}q\u{301}q\u{300}界\u{301}\u{308}"]);
        let checkpoint = screen.checkpoint();
        assert_eq!(checkpoint.primary.grid[0].runs[0].repeat, 2);
        assert_eq!(checkpoint.primary.grid[0].runs[1].repeat, 1);
        assert_roundtrip(&screen);
        screen.advance(b"\r\n");
        assert_eq!(
            screen.cells_with_scrollback()[0],
            "q\u{301}q\u{301}q\u{300}界\u{301}\u{308}"
        );
        assert_roundtrip(&screen);
        screen.resize(1, 4);
        assert_eq!(
            screen.cells_with_scrollback()[0],
            "q\u{301}q\u{301}q\u{300}�"
        );
        screen.advance("q\u{301}界\u{301}\rX\x1b[3G\x1b[X".as_bytes());
        assert_eq!(screen.cells(), ["X   "]);
        assert_roundtrip(&screen);
    }

    #[test]
    fn marks_need_a_base_and_must_preserve_width_and_presentation_safety() {
        let mut screen = VtScreen::new(2, 6);
        screen
            .advance("\u{301}e\u{200d}\u{e0001}\u{202e}❤\u{fe0f} \u{301}x\r\n\u{3099}".as_bytes());
        assert_eq!(rows(&screen), ["e❤ x", ""]);
        assert_eq!(screen.cursor(), (1, 0));
        assert_roundtrip(&screen);

        let mut cp = built(1, 4, &["e界q".as_bytes()]).checkpoint();
        let runs = &mut cp.primary.grid[0].runs;
        runs[0].marks = [Some('\u{1b}'), Some('\u{202e}')];
        runs[1].marks = [Some('X'), Some('\u{e0001}')];
        runs[2].marks = [Some('\u{301}'), None];
        runs[3].marks = [Some('\u{200d}'), Some('\u{301}')];
        let restored = VtScreen::from_checkpoint(&cp).unwrap();
        assert_eq!(restored.cells(), ["e界q\u{301}"]);
        assert_eq!(restored.grid()[0][2].marks, [None, None]);
        assert_roundtrip(&restored);
    }

    #[test]
    fn marks_are_optional_for_checkpoint_peers_and_have_a_fixed_wire_bound() {
        #[derive(serde::Deserialize)]
        struct LegacyRun {
            ch: char,
            repeat: u32,
        }
        let cp = built(1, 2, &["q\u{301}é".as_bytes()]).checkpoint();
        let mut json = serde_json::to_value(&cp).unwrap();
        let runs = &mut json["primary"]["grid"][0]["runs"];
        assert_eq!(runs[0]["marks"], serde_json::json!(["\u{301}", null]));
        assert!(runs[1].get("marks").is_none());
        let legacy: LegacyRun = serde_json::from_value(runs[0].clone()).unwrap();
        assert_eq!((legacy.ch, legacy.repeat), ('q', 1));
        runs[0]["marks"] = serde_json::json!(["x", "y", "z"]);
        assert!(serde_json::from_value::<ScreenCheckpoint>(json).is_err());
    }

    #[test]
    fn codex_update_notice_does_not_overflow_a_one_column_screen() {
        let mut screen = VtScreen::new(1, 1);

        screen.advance("✨ Update available!".as_bytes());

        let retained = rows_with_scrollback(&screen);
        assert_eq!(retained.first().map(String::as_str), Some("�"));
        assert_eq!(retained.last().map(String::as_str), Some("!"));
        assert_eq!(screen.cursor(), (0, 1));
    }

    #[test]
    fn overwriting_either_half_of_a_wide_glyph_clears_the_complete_glyph() {
        let mut leading = VtScreen::new(1, 4);
        leading.advance("あ\rX".as_bytes());
        assert_eq!(rows(&leading), vec!["X"]);
        assert!(leading.grid()[0].iter().all(|cell| !cell.continuation()));

        let mut continuation = VtScreen::new(1, 4);
        continuation.advance("あ\x1b[2GX".as_bytes());
        assert_eq!(rows(&continuation), vec![" X"]);
        assert!(
            continuation.grid()[0]
                .iter()
                .all(|cell| !cell.continuation())
        );
    }

    #[test]
    fn erasing_from_inside_a_wide_glyph_clears_the_complete_glyph() {
        let mut right = VtScreen::new(1, 4);
        right.advance("あ\x1b[2G\x1b[K".as_bytes());
        assert_eq!(rows(&right), vec![""]);

        let mut left = VtScreen::new(1, 4);
        left.advance("あ\r\x1b[1K".as_bytes());
        assert_eq!(rows(&left), vec![""]);
    }

    #[test]
    fn resize_preserves_complete_wide_glyphs_and_replaces_clipped_ones() {
        let mut complete = VtScreen::new(1, 3);
        complete.advance("あ".as_bytes());
        complete.resize(1, 2);
        assert_eq!(rows(&complete), vec!["あ"]);
        assert!(complete.grid()[0][1].continuation());

        let mut clipped = VtScreen::new(1, 3);
        clipped.advance("Aあ".as_bytes());
        clipped.resize(1, 2);
        assert_eq!(rows(&clipped), vec!["A�"]);
        assert!(clipped.grid()[0].iter().all(|cell| !cell.continuation()));
    }

    #[test]
    fn writing_past_the_last_row_scrolls_up() {
        assert_eq!(screen_after(2, 3, b"one\r\ntwo\r\nend"), vec!["two", "end"]);
    }

    #[test]
    fn line_feed_on_the_last_row_scrolls_without_a_move() {
        let mut screen = VtScreen::new(2, 3);
        screen.advance(b"a\r\nb\r\nc");
        assert_eq!(rows(&screen), vec!["b", "c"]);
    }

    #[test]
    fn scrollback_retains_rows_pushed_off_the_visible_grid() {
        let mut screen = VtScreen::new(2, 8);
        screen.advance(b"one\r\ntwo\r\nthree");
        assert_eq!(rows(&screen), vec!["two", "three"]);
        assert_eq!(rows_with_scrollback(&screen), vec!["one", "two", "three"]);
        assert_eq!(
            screen.cells_with_scrollback(),
            vec!["one     ", "two     ", "three   "]
        );
    }

    #[test]
    fn csi_scroll_commands_keep_the_latest_full_screen_agent_frame_visible() {
        let mut screen = VtScreen::new(3, 12);
        screen.advance(b"\x1b[?1049hone\r\ntwo\r\nthree");
        screen.advance(b"\x1b[1S\x1b[3;1Hreply");
        assert_eq!(rows_with_scrollback(&screen), vec!["two", "three", "reply"]);

        screen.advance(b"\x1b[1T");
        assert_eq!(rows_with_scrollback(&screen), vec!["", "two", "three"]);
    }

    #[test]
    fn codex_scroll_region_keeps_the_composer_and_latest_reply_on_screen() {
        let mut screen = VtScreen::new(4, 16);
        screen.advance(b"\x1b[?1049hheader\x1b[2;3r\x1b[2;1Hone\r\ntwo\r\nreply");

        assert_eq!(rows(&screen), vec!["header", "two", "reply", ""]);
        assert_eq!(
            rows_with_scrollback(&screen),
            vec!["header", "two", "reply"]
        );
    }

    #[test]
    fn csi_scroll_commands_respect_the_codex_scroll_region() {
        let mut screen = VtScreen::new(4, 16);
        screen.advance(b"\x1b[?1049hheader\x1b[4;1Hcomposer\x1b[2;3r\x1b[2;1Hone\r\ntwo");

        let (_, motions) = screen.advance_with_replies_and_row_motions(b"\x1b[1S");
        assert_eq!(
            motions,
            vec![RetainedRowMotion::Up {
                buffer: ActiveBuffer::Alternate,
                top: 1,
                bottom: 2,
                count: 1,
            }]
        );
        assert_eq!(rows(&screen), vec!["header", "two", "", "composer"]);

        let (_, motions) = screen.advance_with_replies_and_row_motions(b"\x1b[1T");
        assert_eq!(
            motions,
            vec![RetainedRowMotion::Down {
                buffer: ActiveBuffer::Alternate,
                top: 1,
                bottom: 2,
                count: 1,
            }]
        );
        assert_eq!(rows(&screen), vec!["header", "", "two", "composer"]);
    }

    #[test]
    fn reverse_index_inserts_only_at_the_scroll_region_top() {
        let mut screen = VtScreen::new(5, 12);
        screen.advance(b"\x1b[1;1HA\x1b[2;1HB\x1b[3;1HC\x1b[4;1HD\x1b[5;1HE\x1b[2;4r\x1b[2;1H");

        screen.advance(b"\x1bM");
        assert_eq!(rows(&screen), vec!["A", "", "B", "C", "E"]);
        assert_eq!(screen.cursor(), (1, 0));

        let unchanged = rows(&screen);
        screen.advance(b"\x1b[4;1H\x1bM");
        assert_eq!(rows(&screen), unchanged);
        assert_eq!(screen.cursor(), (2, 0));
    }

    #[test]
    fn codex_synchronized_history_insert_never_exposes_a_mixed_frame() {
        let mut screen = VtScreen::new(5, 32);
        screen.advance(
            "\x1b[1;1Hold reply\x1b[2;1HWorked for 6m\x1b[3;1H>\x1b[4;1H付与します\x1b[5;1Hgpt-5.6-sol medium"
                .as_bytes(),
        );
        let committed = rows(&screen);

        // Codex wraps a ratatui draw in DECSET/DECRST 2026. Its history
        // insertion reserves the lower rows and uses RI at the top margin.
        screen.advance(b"\x1b[?2026h\x1b[1;2r\x1b[1;1H\x1bMnew reply");
        assert_eq!(rows(&screen), committed);
        screen.advance(b"\x1b[r\x1b[4;1H\x1b[2K");
        assert_eq!(rows(&screen), committed);
        screen.advance("修正します".as_bytes());
        assert_eq!(rows(&screen), committed);

        // The terminator may itself be split at an arbitrary PTY chunk edge.
        screen.advance(b"\x1b[?2026");
        assert_eq!(rows(&screen), committed);
        screen.advance(b"l");
        assert_eq!(
            rows(&screen),
            vec![
                "new reply",
                "old reply",
                ">",
                "修正します",
                "gpt-5.6-sol medium"
            ]
        );
    }

    #[test]
    fn invalid_scroll_region_resets_to_the_full_screen() {
        let mut screen = VtScreen::new(3, 8);
        screen.advance(b"\x1b[2;3r\x1b[3;2r");

        assert_eq!((screen.scroll_top, screen.scroll_bottom), (0, 2));
    }

    #[test]
    fn scrollback_omits_unused_visible_rows_and_is_bounded() {
        let mut screen = VtScreen::new(2, 8);
        screen.advance(b"one\r\ntwo\r\n");
        assert_eq!(rows_with_scrollback(&screen), vec!["one", "two"]);

        for _ in 0..10_001 {
            screen.advance(b"x\r\n");
        }
        assert_eq!(screen.scrollback_len(), SCROLLBACK_MAX);

        let restored = VtScreen::from_checkpoint(&screen.checkpoint()).expect("valid checkpoint");
        assert_eq!(restored, screen);
    }

    #[test]
    fn steady_scrollback_append_evicts_one_row_independent_of_history_length() {
        const APPENDS: usize = 20_000;
        let row = |ch| {
            vec![Cell {
                ch,
                marks: CombiningMarks::default(),
                style: None,
                continuation: false,
                wrapped: false,
                wrap_padding: false,
            }]
        };

        let mut disabled = VecDeque::new();
        assert!(!append_scrollback(&mut disabled, Vec::new(), 0));
        assert!(disabled.is_empty());
        let mut retained_while_disabled = VecDeque::from([row('a')]);
        assert!(!append_scrollback(
            &mut retained_while_disabled,
            row('b'),
            0
        ));
        assert_eq!(retained_while_disabled, VecDeque::from([row('a')]));

        for retained_rows in [100, 1_000, SCROLLBACK_MAX] {
            let mut history = (0..retained_rows)
                .map(|_| Vec::new())
                .collect::<VecDeque<_>>();
            let capacity = history.capacity();
            let eviction_visits = (0..APPENDS)
                .filter(|_| append_scrollback(&mut history, Vec::new(), retained_rows))
                .count();

            assert_eq!(history.len(), retained_rows);
            assert_eq!(history.capacity(), capacity);
            assert_eq!(eviction_visits, APPENDS);
        }

        let mut history = VecDeque::from([row('a'), row('b'), row('c')]);
        assert!(append_scrollback(&mut history, row('d'), 3));
        assert_eq!(
            history
                .iter()
                .map(|cells| cells[0].ch())
                .collect::<String>(),
            "bcd"
        );
    }

    #[test]
    fn bounded_scrollback_append_advances_the_logical_origin() {
        let mut screen = VtScreen::new(2, 1);
        screen.scrollback = VecDeque::from(vec![vec![Cell::blank(); 1]; SCROLLBACK_MAX]);
        screen.scrollback_origin = 7;

        screen.scroll_region_up(1);

        assert_eq!(screen.scrollback_len(), SCROLLBACK_MAX);
        assert_eq!(screen.scrollback_origin(), 8);
    }

    #[test]
    fn bell_del_and_other_controls_are_ignored() {
        assert_eq!(screen_after(1, 10, b"a\x07\x7f\x01b"), vec!["ab"]);
    }

    #[test]
    fn sgr_state_is_captured_per_cell() {
        let mut screen = VtScreen::new(1, 10);
        screen.advance(b"\x1b[31mred\x1b[0mok");
        let grid = screen.grid();
        // The colored run carries the SGR string; the reset clears it.
        assert_eq!(grid[0][0].style(), "\u{1b}[31m");
        assert_eq!(grid[0][2].style(), "\u{1b}[31m");
        assert_eq!(grid[0][3].style(), "");
        // A compound attribute list is preserved verbatim on the cell.
        let mut compound = VtScreen::new(1, 10);
        compound.advance(b"\x1b[1;38;5;208mhi");
        assert_eq!(compound.grid()[0][0].style(), "\u{1b}[1;38;5;208m");
    }

    #[test]
    fn cursor_tracks_the_input_position_and_style() {
        let mut screen = VtScreen::new(1, 8);
        screen.advance(b"\x1b[32mgo");
        assert_eq!(screen.cursor(), (0, 2));
        assert_eq!(screen.cursor_style(), "\u{1b}[32m");
        screen.advance(b"\r");
        assert_eq!(screen.cursor(), (0, 0));
    }

    #[test]
    fn cursor_position_query_replies_from_the_authoritative_screen_across_chunks() {
        let mut screen = VtScreen::new(4, 20);
        screen.advance(b"warning\r\n> ");

        assert_eq!(screen.advance_with_replies(b"\x1b[6"), [] as [u8; 0]);
        assert_eq!(screen.advance_with_replies(b"n"), b"\x1b[2;3R");
        assert_eq!(rows(&screen), vec!["warning", ">", "", ""]);
        assert_eq!(
            screen.advance_with_replies(b"\x1b[?6n\x1b[5n"),
            [] as [u8; 0]
        );

        let mut synchronized = VtScreen::new(4, 20);
        assert_eq!(
            synchronized.advance_with_replies(b"\x1b[?2026h\x1b[3;4H\x1b[6n"),
            [] as [u8; 0]
        );
        assert_eq!(
            synchronized.advance_with_replies(b"\x1b[?2026l"),
            b"\x1b[3;4R"
        );
    }

    #[test]
    fn cursor_position_sequence_places_text_absolutely() {
        // CUP is 1-based; `ESC[2;3H` targets row 2 column 3 (zero-based 1,2).
        let mut screen = VtScreen::new(3, 6);
        screen.advance(b"\x1b[2;3HX");
        assert_eq!(rows(&screen), vec!["", "  X", ""]);
        assert_eq!(screen.cursor(), (1, 3));
    }

    #[test]
    fn cursor_position_defaults_to_home() {
        let mut screen = VtScreen::new(2, 4);
        screen.advance(b"ab\x1b[HZ");
        assert_eq!(rows(&screen), vec!["Zb", ""]);
    }

    #[test]
    fn relative_cursor_moves_are_clamped() {
        let mut screen = VtScreen::new(3, 6);
        // Down 5 (clamped to last row), forward 2, up 1, back 1.
        screen.advance(b"\x1b[5B\x1b[2C\x1b[1A\x1b[1D");
        assert_eq!(screen.cursor(), (1, 1));
        // Large moves saturate at the home cell rather than underflowing.
        screen.advance(b"\x1b[100D\x1b[100A");
        assert_eq!(screen.cursor(), (0, 0));
    }

    #[test]
    fn column_and_row_absolute_moves() {
        let mut screen = VtScreen::new(3, 8);
        screen.advance(b"\x1b[4GX"); // CHA: column 4 (zero-based 3)
        assert_eq!(screen.cursor(), (0, 4));
        screen.advance(b"\x1b[3dY"); // VPA: row 3 (zero-based 2)
        assert_eq!(screen.cursor(), (2, 5));
    }

    #[test]
    fn saved_cursor_restores_the_input_position_after_a_right_prompt() {
        let mut screen = VtScreen::new(1, 30);
        screen.advance(b"\x1b[4G\x1b[u");
        assert_eq!(
            screen.cursor(),
            (0, 3),
            "restore before save keeps the cursor"
        );
        screen.advance(b"\rleft\x1b[s\x1b[25G\x1b[36mright\x1b[0m\x1b[u input");
        assert_eq!(screen.cursor(), (0, 10));
        // The right-prompt columns keep their color on the cells that hold them.
        assert_eq!(screen.cells(), vec!["left input              right "]);
        assert_eq!(screen.grid()[0][24].style(), "\u{1b}[36m");

        screen.advance(b"\x1b7\x1b[1G$ \x1b8!");
        assert_eq!(screen.cells()[0], "$ ft input!             right ");
    }

    #[test]
    fn erase_line_variants_clear_the_expected_span() {
        assert_eq!(screen_after(1, 8, b"abcdef\r\x1b[K"), vec![""]);
        assert_eq!(screen_after(1, 8, b"abcdef\x1b[2K"), vec![""]);
        // EL 1 clears from start through the cursor inclusive.
        assert_eq!(
            screen_after(1, 8, b"abcdef\r\x1b[2C\x1b[1K"),
            vec!["   def"]
        );
        // EL 0 clears from the cursor to the end of the line.
        assert_eq!(screen_after(1, 8, b"abcdef\r\x1b[3C\x1b[0K"), vec!["abc"]);
    }

    #[test]
    fn erase_display_variants_clear_the_expected_region() {
        // ED 2 clears everything.
        assert_eq!(screen_after(2, 4, b"ab\r\ncd\x1b[2J"), vec!["", ""]);
        // ED 0 (default) clears from the cursor to the end of screen.
        let mut screen = VtScreen::new(3, 4);
        screen.advance(b"aa\r\nbb\r\ncc\x1b[2;2H\x1b[J");
        assert_eq!(rows(&screen), vec!["aa", "b", ""]);
        // ED 1 clears from the start of screen through the cursor inclusive.
        let mut screen = VtScreen::new(3, 4);
        screen.advance(b"aa\r\nbb\r\ncc\x1b[2;1H\x1b[1J");
        assert_eq!(rows(&screen), vec!["", " b", "cc"]);
    }

    #[test]
    fn readline_delete_character_repaints_the_semantic_row() {
        // readline uses this compact sequence for a backspace when the
        // terminal advertises DCH: BS moves over the final character and CSI P
        // removes it. psql's input buffer was correct, but ignoring CSI P left
        // the old character visible in the TUI checkpoint.
        // With 12 columns the final 'e' fills the last cell. CUB then
        // starts one column earlier than it does with space after 'e'.
        for (cols, expected, column) in [(12, "demo=> ade", 8), (13, "demo=> abe", 9)] {
            let mut screen = VtScreen::new(1, cols);
            screen.advance(b"demo=> abc\x08\x1b[P");
            assert_eq!(rows(&screen), vec!["demo=> ab"]);
            assert_eq!(screen.cursor(), (0, 9));

            screen.advance(b"cde\x1b[3D\x1b[2P");
            assert_eq!(rows(&screen), vec![expected]);
            assert_eq!(screen.cursor(), (0, column));
        }
    }

    #[test]
    fn erase_characters_blanks_without_shifting_and_character_edits_keep_wide_glyphs_valid() {
        let mut screen = VtScreen::new(1, 8);
        screen.advance(b"abcdef\x1b[4D\x1b[2X");
        assert_eq!(screen.cells(), vec!["ab  ef  "]);
        assert_eq!(screen.cursor(), (0, 2));

        let mut wide = VtScreen::new(1, 8);
        wide.advance("A界BC\x1b[4D\x1b[P".as_bytes());
        assert_eq!(rows(&wide), vec!["A BC"]);
        assert!(wide.grid()[0].iter().all(|cell| !cell.continuation()));

        let mut continuation = VtScreen::new(1, 8);
        continuation.advance("A界BC\x1b[3D\x1b[P".as_bytes());
        assert_eq!(rows(&continuation), vec!["A BC"]);
        assert!(
            continuation.grid()[0]
                .iter()
                .all(|cell| !cell.continuation())
        );
    }

    #[test]
    fn explicit_user_clear_drops_primary_history_and_homes_the_cursor() {
        let mut screen = VtScreen::new(2, 8);
        screen.advance(b"one\r\ntwo\r\nthree");
        assert_eq!(screen.scrollback_len(), 1);
        assert!(screen.clear_primary_for_user());
        assert_eq!(screen.scrollback_len(), 0);
        assert_eq!(screen.scrollback_origin(), 1);
        assert_eq!(screen.cursor(), (0, 0));
        assert_eq!(rows(&screen), vec!["", ""]);

        screen.advance(b"\x1b[31");
        assert!(screen.clear_primary_for_user());
        screen.advance(b"X");
        assert_eq!(rows(&screen)[0], "X");

        screen.advance(b"\x1b[?2026hqueued");
        assert!(screen.synchronized_output.is_some());
        assert!(screen.clear_primary_for_user());
        assert!(screen.synchronized_output.is_none());
        assert_eq!(rows(&screen), vec!["", ""]);

        screen.advance(b"prompt\x1b[?1049hfull");
        assert!(!screen.clear_primary_for_user());
        assert_eq!(rows(&screen)[0], "full");
    }

    #[test]
    fn osc_title_sequences_are_swallowed() {
        assert_eq!(screen_after(1, 12, b"\x1b]0;my title\x07$ "), vec!["$"]);
        // OSC terminated by ESC (start of ST) instead of BEL.
        assert_eq!(screen_after(1, 12, b"\x1b]0;t\x1b\\$"), vec!["$"]);
    }

    #[test]
    fn charset_select_swallows_its_argument() {
        assert_eq!(screen_after(1, 6, b"\x1b(BAB"), vec!["AB"]);
    }

    #[test]
    fn unknown_escape_is_ignored() {
        assert_eq!(screen_after(1, 6, b"\x1b=AB"), vec!["AB"]);
    }

    #[test]
    fn private_mode_and_incomplete_csi_are_ignored() {
        // `ESC[?25l` (hide cursor) and a stray CSI abort leave text intact.
        assert_eq!(screen_after(1, 6, b"\x1b[?25lAB"), vec!["AB"]);
        assert_eq!(screen_after(1, 6, b"\x1b[1\x00AB"), vec!["AB"]);
    }

    #[test]
    fn synchronized_output_round_trips_mid_frame_and_is_bounded() {
        let mut screen = VtScreen::new(2, 16);
        screen.advance(b"committed\x1b[?2026h\x1b[Hpending");
        assert_eq!(rows(&screen), vec!["committed", ""]);
        assert_eq!(
            screen.checkpoint().decoder.synchronized_output.as_deref(),
            Some(b"\x1b[Hpending".as_slice())
        );

        let mut restored =
            VtScreen::from_checkpoint(&screen.checkpoint()).expect("mid-frame checkpoint");
        screen.advance(b"\x1b[?2026l");
        restored.advance(b"\x1b[?2026l");
        assert_eq!(restored, screen);
        assert_eq!(rows(&restored), vec!["pendinged", ""]);

        // A missing terminator cannot retain an unbounded PTY stream. The byte
        // that crosses the limit flushes the captured update as ordinary output.
        let mut over_limit = VtScreen::new(1, 1);
        over_limit.synchronized_output = Some(vec![0; SYNCHRONIZED_OUTPUT_MAX]);
        over_limit.advance(&[0]);
        assert!(over_limit.synchronized_output.is_none());
    }

    #[test]
    fn dec_input_modes_follow_program_requests_and_checkpoint() {
        let mut screen = VtScreen::new(2, 8);
        screen.advance(b"\x1b[?1h\x1b[?1000h\x1b[?1006h\x1b[?2004h");
        assert!(screen.application_cursor());
        assert!(screen.bracketed_paste());
        assert!(screen.mouse_protocol());
        assert_eq!(screen.mouse_encoding(), MouseProtocolEncoding::Sgr);

        let restored = VtScreen::from_checkpoint(&screen.checkpoint()).expect("input modes");
        assert!(restored.application_cursor());
        assert!(restored.bracketed_paste());
        assert!(restored.mouse_protocol());
        assert_eq!(restored.mouse_encoding(), MouseProtocolEncoding::Sgr);

        screen.advance(b"\x1b[?1l\x1b[?1000l\x1b[?1006l\x1b[?2004l");
        assert!(!screen.application_cursor());
        assert!(!screen.bracketed_paste());
        assert!(!screen.mouse_protocol());
        assert_eq!(screen.mouse_encoding(), MouseProtocolEncoding::Default);

        for (number, mode) in [
            (9, MouseProtocolMode::Press),
            (1000, MouseProtocolMode::PressRelease),
            (1002, MouseProtocolMode::ButtonMotion),
            (1003, MouseProtocolMode::AnyMotion),
        ] {
            screen.advance(format!("\x1b[?{number}h").as_bytes());
            assert_eq!(screen.mouse_protocol_mode, mode);

            let other = if number == 9 { 1000 } else { 9 };
            screen.advance(format!("\x1b[?{other}l").as_bytes());
            assert_eq!(screen.mouse_protocol_mode, mode);

            screen.advance(format!("\x1b[?{number}l").as_bytes());
            assert_eq!(screen.mouse_protocol_mode, MouseProtocolMode::None);
        }

        screen.advance(b"\x1b[?1006h\x1b[?1005l");
        assert_eq!(screen.mouse_encoding(), MouseProtocolEncoding::Sgr);
        screen.advance(b"\x1b[?1006l\x1b[?1005h\x1b[?1006l");
        assert_eq!(screen.mouse_encoding(), MouseProtocolEncoding::Utf8);
        screen.advance(b"\x1b[?1005l");
        assert_eq!(screen.mouse_encoding(), MouseProtocolEncoding::Default);

        screen.advance(b"\x1b[?9999h");
        assert!(!screen.mouse_protocol());
    }

    #[test]
    fn alternate_screen_keeps_full_screen_agent_output_visible_and_restores_the_shell() {
        let mut screen = VtScreen::new(2, 12);
        screen.advance(b"$ shell");

        // An unmatched restore and unknown CSI are harmless before an agent
        // takes over the pane.
        screen.advance(b"\x1b[?1049l\x1b[?9999z");
        assert_eq!(rows(&screen), vec!["$ shell", ""]);

        // Codex uses DECSET 1049 before its ratatui frame. Its output must be
        // rendered from the alternate buffer while it is active, rather than
        // leaving the pane on the underlying shell frame.
        screen.advance(b"\x1b[?1049h\x1b[2J\x1b[Hcodex reply");
        assert_eq!(rows(&screen), vec!["codex reply", ""]);

        // A repeated DECSET must not replace the saved primary screen.
        screen.advance(b"\x1b[?1049h");
        assert_eq!(rows(&screen), vec!["codex reply", ""]);

        // A normal exit restores the prior shell viewport exactly.
        screen.advance(b"\x1b[?1049l");
        assert_eq!(rows(&screen), vec!["$ shell", ""]);
    }

    #[test]
    fn alternate_screen_scroll_does_not_mix_old_frames_into_agent_output() {
        let mut screen = VtScreen::new(2, 12);
        screen.advance(b"shell\r\n");
        screen.advance(b"\x1b[?1049hfirst\r\nsecond\r\nthird");

        assert_eq!(rows(&screen), vec!["second", "third"]);
        assert_eq!(rows_with_scrollback(&screen), vec!["second", "third"]);

        // A full-screen redraw replaces the grid, not a synthetic history of
        // the preceding frame.
        screen.advance(b"\x1b[2J\x1b[Hreply");
        assert_eq!(rows_with_scrollback(&screen), vec!["reply"]);
    }

    #[test]
    fn multibyte_utf8_is_assembled_across_chunk_boundaries() {
        let mut screen = VtScreen::new(1, 6);
        let star = "☆".as_bytes();
        screen.advance(&star[..1]);
        screen.advance(&star[1..]);
        assert_eq!(rows(&screen), vec!["☆"]);
    }

    #[test]
    fn invalid_utf8_lead_and_stray_continuation_are_dropped() {
        // A lead byte interrupted by ASCII drops the partial sequence.
        assert_eq!(screen_after(1, 6, b"\xe3A"), vec!["A"]);
        // A stray continuation byte in Ground is ignored.
        assert_eq!(screen_after(1, 6, b"\x80B"), vec!["B"]);
        // An invalid (overlong-range) lead byte is ignored.
        assert_eq!(screen_after(1, 6, b"\xffC"), vec!["C"]);
    }

    #[test]
    fn invalid_utf8_payload_is_discarded_when_complete() {
        // An overlong 3-byte sequence assembles fully but decodes as invalid.
        assert_eq!(screen_after(1, 6, b"\xe0\x80\x80Z"), vec!["Z"]);
    }

    #[test]
    fn empty_csi_parameters_fall_back_to_defaults() {
        // `ESC[;3H`: the missing first parameter defaults to row 1.
        let mut screen = VtScreen::new(3, 6);
        screen.advance(b"\x1b[;3HX");
        assert_eq!(rows(&screen), vec!["  X", "", ""]);
    }

    #[test]
    fn oversized_csi_is_bounded_discarded_and_recovers_after_final() {
        let mut screen = VtScreen::new(1, 8);
        screen.advance(b"\x1b[31mA\x1b[");
        screen.advance(&vec![b'1'; 1024 * 1024]);

        let checkpoint = screen.checkpoint();
        assert_eq!(checkpoint.decoder.phase, DecoderPhase::CsiOverflow);
        assert_eq!(checkpoint.decoder.params, "");
        let mut restored = VtScreen::from_checkpoint(&checkpoint).expect("overflow restores");

        // The oversized final is swallowed instead of dispatching the retained
        // prefix as a cursor/style command. Normal text and CSI then resume.
        restored.advance(b"HB\x1b[0mC");
        assert_eq!(rows(&restored), vec!["ABC"]);
        assert_eq!(restored.grid()[0][0].style(), "\u{1b}[31m");
        assert_eq!(restored.grid()[0][1].style(), "\u{1b}[31m");
        assert_eq!(restored.grid()[0][2].style(), "");
    }

    #[test]
    fn sgr_chains_canonicalize_to_bounded_semantic_state() {
        let mut screen = VtScreen::new(1, 4);
        let mut chain = Vec::with_capacity(400_000);
        for _ in 0..100_000 {
            chain.extend_from_slice(b"\x1b[1m");
        }
        screen.advance(&chain);
        screen.advance(b"x");

        assert_eq!(screen.cursor_style(), "\u{1b}[1m");
        assert_eq!(screen.grid()[0][0].style(), "\u{1b}[1m");
        assert!(screen.cursor_style().len() <= STYLE_BYTES_MAX);
        assert_roundtrip(&screen);
    }

    #[test]
    fn checkpoint_accepts_more_than_the_old_style_table_limit() {
        let mut screen = VtScreen::new(3, 2048);
        for color in 0..4097_u32 {
            let red = color >> 16;
            let green = (color >> 8) & 0xff;
            let blue = color & 0xff;
            screen.advance(format!("\u{1b}[38;2;{red};{green};{blue}mx").as_bytes());
        }
        assert!(screen.checkpoint().styles.len() > 4096);
        assert_roundtrip(&screen);
    }

    #[test]
    fn sgr_canonical_state_preserves_attributes_and_color_forms() {
        let mut screen = VtScreen::new(1, 4);
        screen.advance(b"\x1b[1;2;4;7;38;2;1;2;3;48;5;208mA");
        assert_eq!(
            screen.grid()[0][0].style(),
            "\u{1b}[1;2;4;7;38;2;1;2;3;48;5;208m"
        );

        screen.advance(b"\x1b[22;24;27;39;49mB\x1b[94;107mC");
        assert_eq!(screen.grid()[0][1].style(), "");
        assert_eq!(screen.grid()[0][2].style(), "\u{1b}[94;107m");

        // Schema-v1 checkpoints may carry the old append-log representation;
        // the next update folds it into the same canonical semantic state.
        screen.style = intern_style("\u{1b}[31m\u{1b}[1m".to_owned());
        screen.advance(b"\x1b[4mD");
        assert_eq!(screen.grid()[0][3].style(), "\u{1b}[1;4;31m");

        // Zero-allocation `ScreenCheckpoint::validate` accepts valid primary and
        // alternate checkpoints and rejects invalid rows/buffers.
        let primary_cp = screen.checkpoint();
        assert_eq!(primary_cp.validate(), Ok(()));
        screen.advance(b"\x1b[?1049halt");
        let alt_cp = screen.checkpoint();
        assert_eq!(alt_cp.validate(), Ok(()));
        let mut bad_cp = alt_cp;
        bad_cp.alternate.as_mut().unwrap().grid.clear();
        assert!(bad_cp.validate().is_err());
    }

    #[test]
    fn sgr_parser_fails_closed_for_malformed_legacy_and_parameters() {
        assert_eq!(SgrState::from_style("\u{1b}[31"), SgrState::default());
        assert_eq!(SgrState::from_style("not-sgr"), SgrState::default());

        let mut state = SgrState::default();
        state.apply("");
        state.apply("1;;31");
        assert_eq!(state.canonical(), "\u{1b}[31m");

        state.apply("38;5;7;48;2;1;2;3");
        assert_eq!(state.canonical(), "\u{1b}[38;5;7;48;2;1;2;3m");
        state.apply("38;9;999");
        assert_eq!(state.canonical(), "\u{1b}[38;5;7;48;2;1;2;3m");
        // Malformed extended colours stop parsing so trailing payload cannot
        // reset or set attributes such as bold/dim/strikethrough.
        state.apply("38;2;999;0;1;9");
        assert_eq!(state.canonical(), "\u{1b}[38;5;7;48;2;1;2;3m");
        // Unknown standalone SGR codes (such as SGR 59 default underline colour
        // or out-of-range codes) are ignored without altering active state.
        state.apply("59;999");
        assert_eq!(state.canonical(), "\u{1b}[38;5;7;48;2;1;2;3m");
        // Malformed colon parameters fail closed without affecting other state.
        state.apply("4:9;4:1:extra;38:5:7:extra;38:2:bad:1:2:3;38:9:1;48:9:1;99:1");
        assert_eq!(state.canonical(), "\u{1b}[38;5;7;48;2;1;2;3m");
    }

    #[test]
    fn sgr_supports_italic_strikethrough_colon_forms_and_consumes_underline_color() {
        let mut screen = VtScreen::new(1, 10);
        // Italic (3), strikethrough (9), ITU T.416 colon RGB with empty colorspace,
        // and colon indexed background.
        screen.advance(b"\x1b[3;9;38:2::0:180:216;48:5:236mA");
        assert_eq!(
            screen.grid()[0][0].style(),
            "\u{1b}[3;9;38;2;0;180;216;48;5;236m"
        );
        // Reset italic (23) and strikethrough (29); apply colon shorthand RGB,
        // curly underline (4:3), and colon RGB with numeric colorspace (48:2:0:...).
        screen.advance(b"\x1b[23;29;4:3;38:2:10:20:30;48:2:0:40:50:60mB");
        assert_eq!(
            screen.grid()[0][1].style(),
            "\u{1b}[4;38;2;10;20;30;48;2;40;50;60m"
        );
        // Colon underline off (4:0), colon indexed fg (38:5:42), semicolon RGB
        // with empty colorspace (48;2;;1;2;3), and SGR 58 underline colour whose
        // `0` and `2` payload must not reset or dim the style.
        screen.advance(b"\x1b[4:0;38:5:42;48;2;;1;2;3;58;2;0;128;255;58;5;0;58:2::255:0:0mC");
        assert_eq!(screen.grid()[0][2].style(), "\u{1b}[38;5;42;48;2;1;2;3m");
        // Verify max canonical SGR fits within STYLE_BYTES_MAX and round-trips.
        screen.advance(b"\x1b[1;2;3;4;7;9;38;2;255;255;255;48;2;255;255;255mD");
        assert!(screen.grid()[0][3].style().len() <= STYLE_BYTES_MAX);
        assert_roundtrip(&screen);
    }

    #[test]
    fn visible_blank_style_and_bce_erases_keep_only_background_paint() {
        let mut screen = VtScreen::new(2, 6);
        screen.advance(b"\x1b[1;3;31m \x1b[0m\x1b[48;2;10;20;30m \x1b[0m\x1b[4m \x1b[0m\x1b[7m \x1b[0m\x1b[9m \x1b[0m ");
        assert!(!screen.grid()[0][0].has_visible_blank_style());
        assert!(screen.grid()[0][1].has_visible_blank_style());
        assert!(screen.grid()[0][2].has_visible_blank_style());
        assert!(screen.grid()[0][3].has_visible_blank_style());
        assert!(screen.grid()[0][4].has_visible_blank_style());
        assert!(!screen.grid()[0][5].has_visible_blank_style());

        // Foreground-only style does not paint erased cells.
        let mut fg_erase = VtScreen::new(1, 4);
        fg_erase.advance(b"abcd\r\x1b[31m\x1b[K");
        assert_eq!(fg_erase.grid()[0][0].style(), "");

        // Background colour applies to EL, ED, ECH, and DCH without bleeding
        // foreground or text attributes into erased cells.
        let mut bce = VtScreen::new(2, 5);
        bce.advance(b"hello\r\nworld\x1b[1;3H\x1b[1;31;48;5;236m\x1b[K");
        assert_eq!(bce.grid()[0][1].style(), "");
        assert_eq!(bce.grid()[0][2].style(), "\u{1b}[48;5;236m");
        assert_eq!(bce.grid()[0][4].style(), "\u{1b}[48;5;236m");

        bce.advance(b"\x1b[2;2H\x1b[2X");
        assert_eq!(bce.grid()[1][0].style(), "");
        assert_eq!(bce.grid()[1][1].style(), "\u{1b}[48;5;236m");
        assert_eq!(bce.grid()[1][2].style(), "\u{1b}[48;5;236m");
        assert_eq!(bce.grid()[1][3].style(), "");

        bce.advance(b"\x1b[1;1H\x1b[1P");
        assert_eq!(bce.grid()[0][4].style(), "\u{1b}[48;5;236m");

        bce.advance(b"\x1b[1;4H\x1b[0J");
        assert_eq!(bce.grid()[0][3].style(), "\u{1b}[48;5;236m");
        assert!(
            bce.grid()[1]
                .iter()
                .all(|cell| cell.ch() == ' ' && cell.style() == "\u{1b}[48;5;236m")
        );

        bce.advance(b"\x1b[48;5;240m\x1b[2;2H\x1b[1J");
        assert!(
            bce.grid()[0]
                .iter()
                .all(|cell| cell.ch() == ' ' && cell.style() == "\u{1b}[48;5;240m")
        );
        assert_eq!(bce.grid()[1][0].style(), "\u{1b}[48;5;240m");
        assert_eq!(bce.grid()[1][1].style(), "\u{1b}[48;5;240m");
        assert_eq!(bce.grid()[1][2].style(), "\u{1b}[48;5;236m");

        bce.advance(b"\x1b[48;5;236m\x1b[2J");
        assert!(
            bce.grid()
                .iter()
                .flatten()
                .all(|cell| cell.ch() == ' ' && cell.style() == "\u{1b}[48;5;236m")
        );
    }

    // ----- ScreenCheckpoint round-trip and bounded/hostile decode -----

    /// Builds a screen and feeds each chunk in order.
    fn built(rows: usize, cols: usize, chunks: &[&[u8]]) -> VtScreen {
        let mut screen = VtScreen::new(rows, cols);
        for chunk in chunks {
            screen.advance(chunk);
        }
        screen
    }

    /// Asserts a checkpoint reconstructs its source exactly, both directly and
    /// across the serialized-bytes boundary, exercising the shared serde shape.
    fn assert_roundtrip(screen: &VtScreen) {
        let cp = screen.checkpoint();
        let restored = VtScreen::from_checkpoint(&cp).expect("valid checkpoint reconstructs");
        assert_eq!(&restored, screen);

        let bytes = serde_json::to_vec(&cp).expect("checkpoint serializes");
        let decoded: ScreenCheckpoint = serde_json::from_slice(&bytes).expect("bytes decode");
        assert_eq!(decoded, cp);
        let restored =
            VtScreen::from_checkpoint(&decoded).expect("decoded checkpoint reconstructs");
        assert_eq!(&restored, screen);
    }

    /// A spread of parser states: geometry edges, wrap/scrollback, interned
    /// styles, wide/combining glyphs, cursor/saved-cursor, scroll region,
    /// active/left alternate buffer, and every mid-sequence decoder phase.
    fn sample_screens() -> Vec<VtScreen> {
        let star = "☆".as_bytes();
        vec![
            VtScreen::new(1, 1),
            built(4, 12, &[b"hello world\r\nsecond line here"]),
            built(2, 6, &[b"one\r\ntwo\r\nthree\r\nfour"]),
            built(2, 20, &[b"\x1b[1;38;5;208mstyled\x1b[0m plain \x1b[31mred"]),
            built(2, 8, &["A\u{65e5}\u{672c}B".as_bytes()]),
            built(1, 12, &[b"a\xcc\x81 combined"]),
            built(3, 10, &[b"x\x1b[2;4HY\x1b[s\x1b[3;1Hz\x1b[u!"]),
            built(5, 12, &[b"head\x1b[2;4rbody\r\nmore\r\ntail"]),
            built(2, 8, &[b"shell\r\nsecond\r\nthird\x1b[?1049halt\r\nmore"]),
            built(3, 12, &[b"base\r\nline\x1b[?1049halt\x1b[?1049l"]),
            built(2, 8, &[b"mid-escape\x1b"]),
            built(2, 8, &[b"mid-csi\x1b[1;2"]),
            built(2, 8, &[b"mid-csi-overflow\x1b[11111111111111111111111111111111111111111111111111111111111111111"]),
            built(2, 8, &[b"mid-osc\x1b]0;partial title"]),
            built(2, 8, &[b"mid-charset\x1b("]),
            built(2, 16, &[b"base\x1b[?2026h\x1b[Hpending"]),
            built(1, 8, &[&star[..1]]),
        ]
    }

    #[test]
    fn checkpoint_round_trips_every_sample_state() {
        for screen in sample_screens() {
            assert_roundtrip(&screen);
        }
        // A hand-built minimal checkpoint also reconstructs.
        VtScreen::from_checkpoint(&valid_checkpoint()).expect("minimal checkpoint reconstructs");
    }

    #[test]
    fn checkpoint_round_trip_preserves_scrollback_origin_and_legacy_defaults_to_zero() {
        let mut screen = built(2, 8, &[b"one\r\ntwo\r\nthree\r\nfour"]);
        assert_eq!(screen.trim_to_cells(3 * 8), 1);
        assert_eq!(screen.scrollback_origin(), 1);

        let checkpoint = screen.checkpoint();
        assert_eq!(
            checkpoint.primary.scrollback_origin,
            screen.scrollback_origin()
        );
        let restored = VtScreen::from_checkpoint(&checkpoint).expect("origin checkpoint");
        assert_eq!(restored.scrollback_origin(), screen.scrollback_origin());

        let mut legacy = serde_json::to_value(&checkpoint).expect("checkpoint JSON");
        legacy["primary"]
            .as_object_mut()
            .expect("primary object")
            .remove("scrollback_origin");
        let legacy_object = legacy.as_object_mut().expect("checkpoint object");
        legacy_object.remove("application_cursor");
        legacy_object.remove("bracketed_paste");
        legacy_object.remove("mouse_protocol_mode");
        legacy_object.remove("mouse_encoding");
        legacy["decoder"]
            .as_object_mut()
            .expect("decoder object")
            .remove("synchronized_output");
        let legacy: ScreenCheckpoint =
            serde_json::from_value(legacy).expect("legacy checkpoint decodes");
        assert_eq!(legacy.primary.scrollback_origin, 0);
        assert!(!legacy.application_cursor);
        assert!(!legacy.bracketed_paste);
        assert_eq!(legacy.mouse_protocol_mode, MouseProtocolMode::None);
        assert_eq!(legacy.mouse_encoding, MouseProtocolEncoding::Default);
        assert!(legacy.decoder.synchronized_output.is_none());
    }

    /// One block exercising UTF-8, CJK width, combining marks, CSI moves/erase,
    /// OSC, charset select, alternate enter/leave, tabs/wrap and malformed bytes.
    fn rich_block() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x1b[1;31mred\x1b[0m plain ");
        out.extend_from_slice("\u{65e5}\u{672c}\u{8a9e}CJK".as_bytes());
        out.extend_from_slice(b"a\xcc\x81e\xcc\x80");
        out.extend_from_slice(b"\x1b[3;4Hmoved\x1b[K");
        out.extend_from_slice(b"\x1b]0;window title\x07done");
        out.extend_from_slice(b"\x1b(0lqk\x1b(B");
        out.extend_from_slice(b"\x1b[?1049h\x1b[2J\x1b[Halt\r\nbuf\x1b[?1049l");
        out.extend_from_slice(b"tab\there\r\nnext line\r\n");
        out.extend_from_slice(b"\xe3\x81\x82");
        out.extend_from_slice(b"\xff\x80bad\r\n");
        out
    }

    #[test]
    fn checkpoint_and_suffix_reconstruct_reference_at_every_split_position() {
        let (rows, cols) = (6, 20);
        let mut stream = Vec::new();
        while stream.len() < 4096 {
            stream.extend_from_slice(&rich_block());
        }
        let mut reference = VtScreen::new(rows, cols);
        reference.advance(&stream);

        // `live` tracks `stream[..i]`; checkpoint there, reconstruct, feed the
        // suffix, and require the result to match the untrimmed reference.
        let mut live = VtScreen::new(rows, cols);
        for i in 0..=stream.len() {
            let cp = live.checkpoint();
            let mut rebuilt = VtScreen::from_checkpoint(&cp).expect("reconstruct");
            rebuilt.advance(&stream[i..]);
            assert_eq!(rebuilt, reference, "split at {i}");
            if i < stream.len() {
                live.advance(&stream[i..=i]);
            }
        }
    }

    #[test]
    fn checkpoint_reconstructs_output_larger_than_the_raw_journal_window() {
        let (rows, cols) = (6, 20);
        let mut stream = Vec::new();
        while stream.len() <= 64 * 1024 {
            stream.extend_from_slice(&rich_block());
        }
        assert!(stream.len() > 64 * 1024);

        let mut reference = VtScreen::new(rows, cols);
        reference.advance(&stream);
        // Output far exceeds any 64 KiB raw tail, so real history accumulated —
        // a raw-tail snapshot could not reconstruct it.
        assert!(reference.scrollback_len() > 0);

        let check = |i: usize| {
            let mut restored = VtScreen::new(rows, cols);
            restored.advance(&stream[..i]);
            let cp = restored.checkpoint();
            let mut rebuilt = VtScreen::from_checkpoint(&cp).expect("reconstruct");
            rebuilt.advance(&stream[i..]);
            assert_eq!(rebuilt, reference, "split at {i}");
        };
        // Coarse stride across the whole >64 KiB stream ...
        let mut i = 0;
        while i <= stream.len() {
            check(i);
            i += 257;
        }
        // ... plus every split position inside the final rich block, where the
        // mid-sequence boundaries at full scale matter most.
        for i in (stream.len() - rich_block().len())..=stream.len() {
            check(i);
        }
    }

    /// A minimal valid checkpoint: a blank 1×1 primary screen. Tests mutate one
    /// field to drive a single rejection.
    fn valid_checkpoint() -> ScreenCheckpoint {
        ScreenCheckpoint {
            schema_version: SCHEMA_VERSION,
            geometry: Geometry { rows: 1, cols: 1 },
            active: ActiveBuffer::Primary,
            primary: BufferCheckpoint {
                grid: vec![RowCheckpoint {
                    runs: vec![CellRun {
                        style_id: 0,
                        ch: ' ',
                        marks: CombiningMarks::default(),
                        continuation: false,
                        wrapped: false,
                        wrap_padding: false,
                        repeat: 1,
                    }],
                }],
                scrollback: Vec::new(),
                scrollback_origin: 0,
                cursor: (0, 0),
                saved_cursor: None,
                scroll_region: (0, 0),
                style_id: 0,
            },
            alternate: None,
            styles: vec![String::new()],
            decoder: DecoderCheckpoint {
                phase: DecoderPhase::Ground,
                params: String::new(),
                utf8_pending: Vec::new(),
                utf8_needed: 0,
                synchronized_output: None,
            },
            application_cursor: false,
            bracketed_paste: false,
            mouse_protocol_mode: checkpoint::MouseProtocolMode::None,
            mouse_encoding: checkpoint::MouseProtocolEncoding::Default,
        }
    }

    fn reject(cp: &ScreenCheckpoint) -> CheckpointError {
        VtScreen::from_checkpoint(cp).expect_err("hostile checkpoint must fail closed")
    }

    #[test]
    fn hostile_geometry_and_top_level_bounds_fail_closed() {
        let mut cp = valid_checkpoint();
        cp.schema_version = 99;
        assert_eq!(
            reject(&cp),
            CheckpointError::UnknownSchemaVersion {
                found: 99,
                expected: SCHEMA_VERSION
            }
        );

        // Arithmetic check first: `rows × cols` overflows before any budget.
        let mut cp = valid_checkpoint();
        cp.geometry = Geometry {
            rows: 100_000,
            cols: 100_000,
        };
        assert_eq!(reject(&cp), CheckpointError::CellCountOverflow);

        // Product fits but exceeds the per-terminal cell budget.
        let mut cp = valid_checkpoint();
        cp.geometry = Geometry {
            rows: 2048,
            cols: 2048,
        };
        assert_eq!(reject(&cp), CheckpointError::TooManyCells(4_194_304));

        let mut cp = valid_checkpoint();
        cp.geometry = Geometry { rows: 0, cols: 1 };
        assert_eq!(reject(&cp), CheckpointError::RowsOutOfRange(0));
        let mut cp = valid_checkpoint();
        cp.geometry = Geometry {
            rows: ROWS_MAX + 1,
            cols: 1,
        };
        assert_eq!(reject(&cp), CheckpointError::RowsOutOfRange(ROWS_MAX + 1));

        let mut cp = valid_checkpoint();
        cp.geometry = Geometry { rows: 1, cols: 0 };
        assert_eq!(reject(&cp), CheckpointError::ColsOutOfRange(0));
        let mut cp = valid_checkpoint();
        cp.geometry = Geometry {
            rows: 1,
            cols: COLS_MAX + 1,
        };
        assert_eq!(reject(&cp), CheckpointError::ColsOutOfRange(COLS_MAX + 1));

        assert_eq!(
            checkpoint::validate_style_count(2, 1),
            Err(CheckpointError::TooManyStyles(2))
        );

        let mut cp = valid_checkpoint();
        cp.styles = vec!["x".repeat(STYLE_BYTES_MAX + 1)];
        assert_eq!(
            reject(&cp),
            CheckpointError::StyleTooLong(STYLE_BYTES_MAX + 1)
        );

        let mut cp = valid_checkpoint();
        cp.decoder.params = "1".repeat(PARAMS_MAX + 1);
        assert_eq!(reject(&cp), CheckpointError::ParamsTooLong(PARAMS_MAX + 1));

        let mut cp = valid_checkpoint();
        cp.decoder.utf8_pending = vec![0x80; UTF8_PENDING_MAX + 1];
        assert_eq!(
            reject(&cp),
            CheckpointError::Utf8PendingTooLong(UTF8_PENDING_MAX + 1)
        );

        let mut cp = valid_checkpoint();
        cp.decoder.utf8_needed = UTF8_NEEDED_MAX + 1;
        assert_eq!(
            reject(&cp),
            CheckpointError::Utf8NeededOutOfRange(UTF8_NEEDED_MAX + 1)
        );

        let mut cp = valid_checkpoint();
        cp.decoder.synchronized_output = Some(vec![0; SYNCHRONIZED_OUTPUT_MAX + 1]);
        assert_eq!(
            reject(&cp),
            CheckpointError::SynchronizedOutputTooLong(SYNCHRONIZED_OUTPUT_MAX + 1)
        );

        // Alternate advertised as active but not carried.
        let mut cp = valid_checkpoint();
        cp.active = ActiveBuffer::Alternate;
        assert_eq!(reject(&cp), CheckpointError::ActiveBufferMismatch);
        // Alternate carried but not active.
        let mut cp = valid_checkpoint();
        cp.alternate = Some(cp.primary.clone());
        assert_eq!(reject(&cp), CheckpointError::ActiveBufferMismatch);

        // Non-SGR styles, out-of-phase or non-parameter CSI params, and
        // inconsistent UTF-8 pending state are sanitized on decode.
        let mut cp = valid_checkpoint();
        cp.styles = vec!["\u{1b}]52;c;dGVzdA==\u{07}".to_owned()];
        cp.decoder.phase = DecoderPhase::Csi;
        cp.decoder.params = "1;2\u{1b}".to_owned();
        cp.decoder.utf8_pending = vec![0xe3, 0x81, 0x82];
        cp.decoder.utf8_needed = 3;
        let restored = VtScreen::from_checkpoint(&cp).expect("sanitized checkpoint");
        assert_eq!(restored.cursor_style(), "");
        assert_eq!(restored.params, "");
        assert_eq!(restored.utf8_pending, [] as [u8; 0]);
        assert_eq!(restored.utf8_needed, 0);
    }

    #[test]
    fn hostile_buffer_contents_fail_closed_before_allocation() {
        let mut cp = valid_checkpoint();
        cp.geometry = Geometry { rows: 2, cols: 1 };
        assert_eq!(
            reject(&cp),
            CheckpointError::GridRowCount {
                expected: 2,
                actual: 1
            }
        );

        let mut cp = valid_checkpoint();
        cp.primary.scrollback = vec![RowCheckpoint { runs: Vec::new() }; SCROLLBACK_MAX + 1];
        assert_eq!(
            reject(&cp),
            CheckpointError::ScrollbackTooLong(SCROLLBACK_MAX + 1)
        );

        // The buffer's own pending style references past the table.
        let mut cp = valid_checkpoint();
        cp.primary.style_id = 5;
        assert_eq!(
            reject(&cp),
            CheckpointError::StyleIdOutOfRange { id: 5, styles: 1 }
        );

        // A cell run references past the table.
        let mut cp = valid_checkpoint();
        cp.primary.grid = vec![RowCheckpoint {
            runs: vec![CellRun {
                style_id: 9,
                ch: ' ',
                marks: CombiningMarks::default(),
                continuation: false,
                wrapped: false,
                wrap_padding: false,
                repeat: 1,
            }],
        }];
        assert_eq!(
            reject(&cp),
            CheckpointError::StyleIdOutOfRange { id: 9, styles: 1 }
        );

        // Compression bomb: repeats overflow while being summed, before any cell
        // is allocated.
        let mut cp = valid_checkpoint();
        cp.primary.grid = vec![RowCheckpoint {
            runs: vec![
                CellRun {
                    style_id: 0,
                    ch: ' ',
                    marks: CombiningMarks::default(),
                    continuation: false,
                    wrapped: false,
                    wrap_padding: false,
                    repeat: u32::MAX,
                },
                CellRun {
                    style_id: 0,
                    ch: ' ',
                    marks: CombiningMarks::default(),
                    continuation: false,
                    wrapped: false,
                    wrap_padding: false,
                    repeat: u32::MAX,
                },
            ],
        }];
        assert_eq!(reject(&cp), CheckpointError::RowRepeatOverflow);

        // Runs do not expand to `cols`.
        let mut cp = valid_checkpoint();
        cp.geometry = Geometry { rows: 1, cols: 3 };
        assert_eq!(
            reject(&cp),
            CheckpointError::RowLength {
                expected: 3,
                actual: 1
            }
        );
    }

    #[test]
    fn a_malformed_scrollback_row_rejects_the_checkpoint() {
        let mut cp = valid_checkpoint();
        cp.primary
            .scrollback
            .push(RowCheckpoint { runs: Vec::new() });

        assert_eq!(
            reject(&cp),
            CheckpointError::RowLength {
                expected: 1,
                actual: 0,
            }
        );
    }

    #[test]
    fn hostile_cursor_and_scroll_region_fail_closed() {
        // Cursor row past the grid.
        let mut cp = valid_checkpoint();
        cp.primary.cursor = (1, 0);
        assert_eq!(
            reject(&cp),
            CheckpointError::CursorOutOfRange { row: 1, col: 0 }
        );
        // Cursor column past the one-cell-past-last limit.
        let mut cp = valid_checkpoint();
        cp.primary.cursor = (0, 2);
        assert_eq!(
            reject(&cp),
            CheckpointError::CursorOutOfRange { row: 0, col: 2 }
        );
        // Saved cursor out of range.
        let mut cp = valid_checkpoint();
        cp.primary.saved_cursor = Some((0, 9));
        assert_eq!(
            reject(&cp),
            CheckpointError::CursorOutOfRange { row: 0, col: 9 }
        );

        // Scroll region reaching past the last row.
        let mut cp = valid_checkpoint();
        cp.primary.scroll_region = (0, 5);
        assert_eq!(
            reject(&cp),
            CheckpointError::ScrollRegionInvalid { top: 0, bottom: 5 }
        );
        // Inverted scroll region.
        let mut cp = valid_checkpoint();
        cp.geometry = Geometry { rows: 3, cols: 1 };
        cp.primary.grid = vec![
            RowCheckpoint {
                runs: vec![CellRun {
                    style_id: 0,
                    ch: ' ',
                    marks: CombiningMarks::default(),
                    continuation: false,
                    wrapped: false,
                    wrap_padding: false,
                    repeat: 1
                }],
            };
            3
        ];
        cp.primary.scroll_region = (2, 1);
        assert_eq!(
            reject(&cp),
            CheckpointError::ScrollRegionInvalid { top: 2, bottom: 1 }
        );
    }

    #[test]
    fn every_checkpoint_error_renders_a_message() {
        let errors = [
            CheckpointError::UnknownSchemaVersion {
                found: 2,
                expected: 1,
            },
            CheckpointError::RowsOutOfRange(0),
            CheckpointError::ColsOutOfRange(0),
            CheckpointError::CellCountOverflow,
            CheckpointError::TooManyCells(9),
            CheckpointError::ScrollbackTooLong(9),
            CheckpointError::TooManyStyles(9),
            CheckpointError::StyleTooLong(9),
            CheckpointError::StyleIdOutOfRange { id: 9, styles: 1 },
            CheckpointError::RowRepeatOverflow,
            CheckpointError::RowLength {
                expected: 3,
                actual: 1,
            },
            CheckpointError::GridRowCount {
                expected: 2,
                actual: 1,
            },
            CheckpointError::CursorOutOfRange { row: 1, col: 1 },
            CheckpointError::ScrollRegionInvalid { top: 2, bottom: 1 },
            CheckpointError::ParamsTooLong(9),
            CheckpointError::Utf8PendingTooLong(9),
            CheckpointError::Utf8NeededOutOfRange(9),
            CheckpointError::SynchronizedOutputTooLong(9),
            CheckpointError::ActiveBufferMismatch,
        ];
        for err in errors {
            assert_ne!(err.to_string(), "");
            assert_ne!(format!("{err:?}"), "");
            let _: &dyn std::error::Error = &err;
        }
    }

    #[test]
    fn retention_is_measurable_and_history_trims_to_a_cell_budget() {
        // 3 rows × 8 cols with three rows of history: 6 rows retained.
        let mut screen = built(3, 8, &[b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix"]);
        assert_eq!(screen.scrollback().len(), 3);
        assert_eq!(screen.retained_cells(), 6 * 8);
        assert_eq!(screen.history_cells(), 3 * 8);

        // A budget above the retention keeps every row.
        assert_eq!(screen.trim_to_cells(6 * 8), 0);
        assert_eq!(screen.scrollback().len(), 3);

        // A budget for five rows drops the oldest history row.
        assert_eq!(screen.trim_to_cells(5 * 8), 1);
        assert_eq!(screen.scrollback_origin(), 1);
        assert_eq!(screen.retained_cells(), 5 * 8);
        assert_eq!(
            rows_with_scrollback(&screen),
            vec!["two", "three", "four", "five", "six"]
        );

        // The visible grid is the floor: a budget below it drops all history and
        // stops there.
        assert_eq!(screen.trim_to_cells(0), 2);
        assert_eq!(screen.scrollback_origin(), 3);
        assert_eq!(screen.scrollback_len(), 0);
        assert_eq!(screen.scrollback_len(), 0);
        assert_eq!(screen.retained_cells(), 3 * 8);
        assert_eq!(screen.history_cells(), 0);
        assert_eq!(screen.trim_to_cells(0), 0);
    }

    #[test]
    fn retention_accounts_and_trims_the_saved_primary_buffer() {
        // Alternate active: the saved primary keeps its own grid and history, and
        // both buffers are measured and trimmed.
        let mut screen = built(
            2,
            6,
            &[b"one\r\ntwo\r\nthree\r\nfour\x1b[?1049halt\r\nmore\r\nrows\r\nhere"],
        );
        // Both grids (2 rows each) plus both buffers' history are accounted for.
        assert!(
            screen.retained_cells() > 4 * 6,
            "the saved primary buffer is accounted for too"
        );
        assert_eq!(screen.history_cells(), screen.retained_cells() - 4 * 6);

        // The saved primary uses the one available row of history.
        let dropped = screen.trim_to_cells(5 * 6);
        assert!(dropped > 0);
        assert_eq!(screen.retained_cells(), 5 * 6);

        // Below the two grids, all history in both buffers is gone.
        screen.trim_to_cells(0);
        assert_eq!(screen.scrollback_len(), 0);
        assert_eq!(screen.retained_cells(), 4 * 6);
    }

    #[test]
    fn checkpoint_types_support_debug_clone_and_equality() {
        // An alternate-active checkpoint exercises the `Some(alternate)` and
        // `Some(saved_cursor)` arms of the derived Debug / Clone / PartialEq.
        let alt = built(2, 4, &[b"hi\x1b[s\x1b[?1049halt"]).checkpoint();
        assert_ne!(format!("{alt:?}"), "");
        assert_eq!(alt.clone(), alt);
        // A primary-only checkpoint exercises the `None` arms.
        let primary_only = built(1, 2, &[b"x"]).checkpoint();
        assert_ne!(format!("{primary_only:?}"), "");
        // VtScreen Debug (referenced by the round-trip assertions).
        assert_ne!(format!("{:?}", VtScreen::new(1, 1)), "");
        assert_ne!(format!("{:?}", ActiveBuffer::Alternate), "");
        assert_ne!(format!("{:?}", DecoderPhase::Csi), "");
        assert_ne!(format!("{:?}", Geometry { rows: 1, cols: 1 }), "");
    }

    #[test]
    fn csi_and_csi_overflow_handle_embedded_escape_transition() {
        let mut screen = VtScreen::new(1, 4);
        screen.advance(b"\x1b[31\x1b[32mA");
        let mut overflow = b"\x1b[".to_vec();
        overflow.extend(std::iter::repeat_n(b'1', 65));
        overflow.extend_from_slice(b"\x1b[32mB");
        screen.advance(&overflow);
        assert_eq!(rows(&screen), vec!["AB"]);
    }

    #[test]
    fn csi_cursor_saturates_usize_max_and_normalizes_zero_parameters() {
        let mut screen = VtScreen::new(4, 6);
        screen.advance(b"abcdef\r\n123456\x1b[2;3H");
        screen.advance(b"\x1b[18446744073709551615B\x1b[18446744073709551615C");
        assert_eq!(screen.cursor(), (3, 5));

        screen.advance(b"\x1b[0A\x1b[0D");
        assert_eq!(screen.cursor(), (2, 4));
        screen.advance(b"\x1b[0B\x1b[0C");
        assert_eq!(screen.cursor(), (3, 5));
        screen.advance(b"\x1b[0;0H");
        assert_eq!(screen.cursor(), (0, 0));
        screen.advance(b"\x1b[2;4H\x1b[0G\x1b[0d");
        assert_eq!(screen.cursor(), (0, 0));

        let mut scroll = VtScreen::new(3, 4);
        scroll.advance(b"one\r\ntwo\r\nthr\x1b[0S");
        assert_eq!(rows(&scroll), vec!["two", "thr", ""]);
        scroll.advance(b"\x1b[0T");
        assert_eq!(rows(&scroll), vec!["", "two", "thr"]);
    }

    #[test]
    fn pending_wrap_erase_and_ed3_scrollback_clear_preserve_grid_invariants() {
        // Pending wrap (`cursor_col == cols`): EL 0 and ED 0 clear the final cell.
        assert_eq!(screen_after(1, 4, b"abcd\x1b[K"), vec!["abc"]);
        assert_eq!(screen_after(2, 4, b"abcd\x1b[J"), vec!["abc", ""]);
        // Unsupported EL/ED modes leave the visible grid untouched.
        assert_eq!(screen_after(1, 4, b"abcd\x1b[9K\x1b[9J"), vec!["abcd"]);

        // ED 3 clears saved scrollback without wiping the visible screen.
        let mut screen = VtScreen::new(2, 4);
        screen.advance(b"h1\r\nh2\r\nvis1\r\nvis2");
        assert_eq!(screen.scrollback_len(), 2);
        let (_, motions) = screen.advance_with_replies_and_row_motions(b"\x1b[3J");
        assert_eq!(screen.scrollback_len(), 0);
        assert_eq!(screen.scrollback_origin(), 2);
        assert_eq!(rows(&screen), vec!["vis1", "vis2"]);
        assert_eq!(
            motions,
            vec![RetainedRowMotion::Up {
                buffer: ActiveBuffer::Primary,
                top: 0,
                bottom: 3,
                count: 2,
            }]
        );
        // Repeating ED 3 when scrollback is empty or on alternate screen is a no-op.
        let (_, motions) =
            screen.advance_with_replies_and_row_motions(b"\x1b[3J\x1b[?1049h\x1b[3J");
        assert_eq!(motions, Vec::new());
    }

    #[test]
    fn decstbm_line_feed_outside_bottom_margin_does_not_scroll_upper_region() {
        let mut screen = VtScreen::new(4, 4);
        screen.advance(b"r1\r\nr2\r\nr3\r\nr4");
        // Scroll region rows 1..=2 (`0..=1` zero-based), then move cursor to row 3 (`2` zero-based).
        screen.advance(b"\x1b[1;2r\x1b[3;1H\nZ");
        assert_eq!(rows(&screen), vec!["r1", "r2", "r3", "Z4"]);
        // At the very bottom row (`rows - 1`), LF clamps without scrolling rows 1..=2.
        screen.advance(b"\n\rY");
        assert_eq!(rows(&screen), vec!["r1", "r2", "r3", "Y4"]);
    }

    #[test]
    fn control_strings_esc_intermediates_and_unsafe_chars_are_filtered_before_composition() {
        let mut screen = VtScreen::new(1, 8);
        screen.advance(
            b"\x1bP1$r0m\x1b\\\x1b_Gi=1;payload\x1b\\\x1b^pm\x07\x1bXsos\x18\x1bXsub\x1a\x1b#8\x1b$B\x1b$(B\x1b(\x1b[32mA\xc2\x9b\xe2\x80\xaee\xcc\x81B",
        );
        assert_eq!(rows(&screen), vec!["AéB"]);
        assert_eq!(screen.cursor(), (0, 3));
    }

    #[test]
    fn checkpoint_sanitizes_unsafe_chars_and_malformed_wide_continuations() {
        let mut cp = built(1, 6, &[b"abcdef"]).checkpoint();
        cp.primary.grid = vec![RowCheckpoint {
            runs: vec![
                // Orphan continuation at col 0.
                CellRun {
                    style_id: 0,
                    ch: 'X',
                    marks: CombiningMarks::default(),
                    continuation: true,
                    wrapped: true,
                    wrap_padding: false,
                    repeat: 1,
                },
                // Valid wide glyph pair at cols 1..=2 with bogus non-last `wrapped`.
                CellRun {
                    style_id: 0,
                    ch: 'あ',
                    marks: CombiningMarks::default(),
                    continuation: false,
                    wrapped: true,
                    wrap_padding: false,
                    repeat: 1,
                },
                CellRun {
                    style_id: 0,
                    ch: 'Y',
                    marks: CombiningMarks::default(),
                    continuation: true,
                    wrapped: true,
                    wrap_padding: false,
                    repeat: 1,
                },
                // Unsafe C1 control at col 3.
                CellRun {
                    style_id: 0,
                    ch: '\u{9b}',
                    marks: CombiningMarks::default(),
                    continuation: false,
                    wrapped: false,
                    wrap_padding: false,
                    repeat: 1,
                },
                // Zero-width char at col 4.
                CellRun {
                    style_id: 0,
                    ch: '\u{301}',
                    marks: CombiningMarks::default(),
                    continuation: false,
                    wrapped: false,
                    wrap_padding: false,
                    repeat: 1,
                },
                // Unpaired wide glyph at final col 5.
                CellRun {
                    style_id: 0,
                    ch: '漢',
                    marks: [Some('\u{301}'), None],
                    continuation: false,
                    wrapped: true,
                    wrap_padding: false,
                    repeat: 1,
                },
            ],
        }];
        let restored = VtScreen::from_checkpoint(&cp).expect("sanitized row");
        assert_eq!(rows(&restored), vec![" あ  \u{fffd}"]);
        assert!(!restored.grid()[0][0].wrapped());
        assert!(!restored.grid()[0][2].wrapped());
        assert_eq!(restored.grid()[0][2].ch(), '\0');
        assert!(restored.grid()[0][5].wrapped());
    }

    #[test]
    fn checkpoint_preserves_four_byte_utf8_at_max_bounds_and_drops_malformed_pending() {
        // Exact UTF8_PENDING_MAX (3) and UTF8_NEEDED_MAX (4): partial 4-byte
        // emoji `😀` (F0 9F 98 80) split after 3 bytes must restore and emit `😀`.
        let mut screen = VtScreen::new(1, 6);
        screen.advance(&[0xF0, 0x9F, 0x98]);
        let cp = screen.checkpoint();
        assert_eq!(cp.decoder.utf8_pending, vec![0xF0, 0x9F, 0x98]);
        assert_eq!(cp.decoder.utf8_needed, 4);

        let mut restored = VtScreen::from_checkpoint(&cp).expect("exact max UTF-8 bounds accepted");
        restored.advance(&[0x80]);
        assert_eq!(rows(&restored), vec!["😀"]);

        // Lead byte whose length disagrees with `utf8_needed` must be dropped.
        let mut mismatched_lead = cp.clone();
        mismatched_lead.decoder.utf8_pending = vec![0xC2];
        mismatched_lead.decoder.utf8_needed = 3;
        let mut restored = VtScreen::from_checkpoint(&mismatched_lead).unwrap();
        restored.advance(b"A");
        assert_eq!(rows(&restored), vec!["A"]);

        // Non-continuation byte in `utf8_pending[1..]` must also be dropped.
        let mut bad_continuation = cp;
        bad_continuation.decoder.utf8_pending = vec![0xE2, 0x20];
        bad_continuation.decoder.utf8_needed = 3;
        let mut restored = VtScreen::from_checkpoint(&bad_continuation).unwrap();
        restored.advance(b"B");
        assert_eq!(rows(&restored), vec!["B"]);
    }
}
