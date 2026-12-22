//! 枠付きダイアログ（modal）の部品。
//!
//! 角丸の枠に本文を収める [`boxed`] と、既存フレームの中央に合成する [`render_over`] を持つ。
//! 幅は表示桁数（全角 2 桁）で測り、本文が枠より広ければ [`super::clip_to_width`] で切り、
//! 短ければ空白で詰めて右端を揃える。色付け（枠色）はテーマ導入時に載せるため無色で描く。

use super::{centered_padding, clip_to_width, display_width, normalize_size};
use crate::presentation::theme::{Color, Role, Style};
use unicode_width::UnicodeWidthChar;

/// 背景の ANSI スタイルを modal へ滲ませないための SGR reset。
const RESET: &str = "\u{1b}[0m";

/// `lines` を角丸の枠に収め、`title` を上辺に埋め込んだ行を返す。本文の上下左右に 1 桁分の
/// 余白を付けて `inner_width` に揃える。返す行はまだ配置されていない（[`render_over`] が中央寄せする）。
#[must_use]
pub fn boxed(title: &str, inner_width: usize, lines: &[String]) -> Vec<String> {
    boxed_with_padding(title, inner_width, lines, true)
}

/// `lines` を上下の内側余白なしの枠に収める。Welcome の Recent カードのように、modal
/// ではない小さな panel を固定行数へ収める用途で使う。
#[must_use]
pub fn compact_boxed(title: &str, inner_width: usize, lines: &[String]) -> Vec<String> {
    boxed_with_padding(title, inner_width, lines, false)
}

fn boxed_with_padding(
    title: &str,
    inner_width: usize,
    lines: &[String],
    vertical_padding: bool,
) -> Vec<String> {
    // 両角の間の桁数: 内容領域 + 左右 1 桁ずつの余白。
    let span = inner_width + 2;
    let label = if title.is_empty() {
        String::new()
    } else {
        // タイトル（`─ ` / ` ` の飾り込み）を span に切り、長いタイトルが上辺を押し出さないようにする。
        clip_to_width(&format!("─ {title} "), span)
    };
    let label_width = display_width(&label);
    let top = format!("┌{label}{}┐", "─".repeat(span.saturating_sub(label_width)));
    let bottom = format!("└{}┘", "─".repeat(span));

    let blank = format!("│ {} │", " ".repeat(inner_width));
    let mut out = Vec::with_capacity(lines.len() + if vertical_padding { 4 } else { 2 });
    out.push(top);
    if vertical_padding {
        out.push(blank.clone());
    }
    for line in lines {
        // 先に切って枠より広い行が右辺を押し出せないようにし、短い行は詰めて
        // 各行をちょうど `inner_width` にする。
        let line = clip_to_width(line, inner_width);
        let pad = inner_width.saturating_sub(display_width(&line));
        out.push(format!("│ {line}{} │", " ".repeat(pad)));
    }
    if vertical_padding {
        out.push(blank);
    }
    out.push(bottom);
    out
}

/// 端末幅 `width` で modal の枠が得る内側（内容）幅: `desired` を、枠（左右の枠線 2 桁 +
/// 余白 2 桁 = 4 桁）が画面を溢れないよう詰める。呼び出し側はこの幅で本文を組むと、枠の中に
/// 行が揃う。
#[must_use]
pub fn modal_inner_width(width: usize, desired: usize) -> usize {
    desired.min(width.saturating_sub(4))
}

/// Reserve `body_height` rows for a modal body.
///
/// Modal views use this after composing their state-dependent rows so a result,
/// error, or shorter list cannot move the border while the modal is open.
/// Extra rows are clipped at the body boundary; terminal-height clipping remains
/// the responsibility of [`render_over`].
#[must_use]
pub fn fixed_body(mut body: Vec<String>, body_height: usize) -> Vec<String> {
    body.truncate(body_height);
    body.resize(body_height, String::new());
    body
}

/// The display width of [`BODY_INDENT`]. Views that reserve horizontal space
/// around the indent — for example wrapping a message so its right margin
/// mirrors this left indent — express that reservation in terms of this width
/// instead of repeating the literal `2`.
pub const BODY_INDENT_WIDTH: usize = 2;

/// The two-column left margin shared by modal body rows. Content, captions,
/// footers, and scroll indicators all indent by this so a modal reads as one
/// column no matter which view composed it. Its width is [`BODY_INDENT_WIDTH`].
const BODY_INDENT: &str = "  ";

/// A dim, body-indented line. Captions, empty-state notices, and footers share
/// this one style; they differ only in role and call site, so each keeps its
/// own name below while the styling lives here once.
fn dim_body_line(text: &str) -> String {
    Style::new().dim().paint(&format!("{BODY_INDENT}{text}"))
}

/// Indent `text` by the shared body margin and clip it to `inner_width`.
///
/// This folds the `clip_to_width(format!("  {line}"), inner)` idiom the list and
/// editor modals repeated. Callers pre-style their spans; the returned line is
/// only indented and clipped, never recoloured.
#[must_use]
pub fn content_line(text: &str, inner_width: usize) -> String {
    clip_to_width(&format!("{BODY_INDENT}{text}"), inner_width)
}

/// A dim section caption, such as a list's heading row.
#[must_use]
pub fn caption(text: &str) -> String {
    dim_body_line(text)
}

/// An accent, bold heading for an editor or detail modal.
#[must_use]
pub fn heading(text: &str) -> String {
    Role::Accent
        .style()
        .bold()
        .paint(&format!("{BODY_INDENT}{text}"))
}

/// A dim empty-state notice, such as `(none)` or `no pull requests`.
#[must_use]
pub fn empty_notice(text: &str) -> String {
    dim_body_line(text)
}

/// A dim footer/help row listing the modal's key hints.
#[must_use]
pub fn footer(hints: &str) -> String {
    dim_body_line(hints)
}

/// A danger, body-indented message row for a refused command or a failed
/// validation, clipped to the modal's content width so a long safe message
/// cannot break the frame.
#[must_use]
pub fn error_line(message: &str, inner_width: usize) -> String {
    clip_to_width(
        &Role::Danger
            .style()
            .paint(&format!("{BODY_INDENT}{message}")),
        inner_width,
    )
}

/// The danger, bold `›` cursor drawn before a selected list row, or a blank
/// cell when the row is not selected. Shared with [`super::select`] so the form
/// widgets and every modal draw one cursor glyph.
#[must_use]
pub fn selection_marker(selected: bool) -> String {
    if selected {
        Role::Danger.style().bold().paint("›")
    } else {
        " ".to_string()
    }
}

/// A dim scroll indicator: `↑ N more` above the viewport or `↓ N more` below it.
fn scroll_indicator(arrow: char, hidden: usize) -> String {
    dim_body_line(&format!("{arrow} {hidden} more"))
}

/// `↑ N more` — the number of rows scrolled off the top of the viewport.
#[must_use]
pub fn scroll_above(hidden: usize) -> String {
    scroll_indicator('↑', hidden)
}

/// `↓ N more` — the number of rows below the viewport.
#[must_use]
pub fn scroll_below(hidden: usize) -> String {
    scroll_indicator('↓', hidden)
}

// ── shape composition ──────────────────────────────────────────────────────
//
// The helpers below sit one layer above the body-composition kit: they encode
// the *shape* a modal takes (a selection list, a scrolling text viewer, a
// command palette) so each view keeps only its own state, keys, and content.
// A shape owns the parts that repeat across every modal of that shape — the
// scroll viewport, the cursor row, the palette prompt — while the view decides
// what each row says.

/// The half-open window `[start, end)` of a `len`-row **selection list** that
/// keeps row `selected` visible within `capacity` rows.
///
/// The window follows the cursor: as the selection moves past the bottom edge
/// the window scrolls so the selected row sits on that edge, and it never scrolls
/// past the final row. This folds the PR list's `visible_bounds`; every
/// selection list (PR / closeup / decision) computes its viewport the same way.
#[must_use]
pub fn list_window(len: usize, selected: usize, capacity: usize) -> (usize, usize) {
    let visible = len.min(capacity);
    let start = selected
        .saturating_sub(visible.saturating_sub(1))
        .min(len.saturating_sub(visible));
    (start, start + visible)
}

/// The half-open window `[start, end)` showing up to `capacity` rows of a
/// `len`-row **text viewer** from scroll `offset`.
///
/// Unlike [`list_window`] the anchor is the offset itself, not a selection, so
/// the reader scrolls freely; the start is clamped so a non-empty document
/// always keeps at least its last row on screen. Folds the text overlay's
/// offset math.
#[must_use]
pub fn viewport_window(len: usize, offset: usize, capacity: usize) -> (usize, usize) {
    let start = offset.min(len.saturating_sub(1));
    let end = start.saturating_add(capacity).min(len);
    (start, end)
}

/// Emit the `[start, end)` slice of `rows` bracketed by `↑ N more` / `↓ N more`
/// indicators.
///
/// This is the one scroll-viewport renderer shared by the list and text-viewer
/// shapes: rows hidden above or below the window each collapse to a single
/// indicator line, so the PR list and the text overlay no longer open-code the
/// same emission. Callers pair it with [`list_window`] or [`viewport_window`].
#[must_use]
pub fn scroll_window(rows: &[String], start: usize, end: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(end.saturating_sub(start) + 2);
    if start > 0 {
        out.push(scroll_above(start));
    }
    out.extend(rows.get(start..end).unwrap_or_default().iter().cloned());
    if end < rows.len() {
        out.push(scroll_below(rows.len() - end));
    }
    out
}

/// The **palette** input line: a danger `❯` prompt followed by the block-caret
/// rendering of `value` with the caret at byte `cursor` and the `selection`
/// range (if any) reversed.
///
/// Shared by the overview and closeup palettes so every command input draws the
/// same prompt glyph, accent caret, and selection highlight.
#[must_use]
pub fn prompt_line(value: &str, cursor: usize, selection: Option<(usize, usize)>) -> String {
    let prompt = Role::Danger.style().bold().paint("❯");
    let body = super::block_caret_with_selection(value, cursor, selection, &Role::Accent.style());
    format!("{prompt} {body}")
}

/// A neutral filter input line with no selection marker.
///
/// The two-cell indent keeps its text aligned with [`prompt_line`] while making
/// the danger `❯` unambiguous: only command prompts use that marker, whereas a
/// filter merely narrows the selectable rows below it.
#[must_use]
pub fn filter_line(value: &str, cursor: usize, selection: Option<(usize, usize)>) -> String {
    let body = super::block_caret_with_selection(value, cursor, selection, &Role::Accent.style());
    format!("  {body}")
}

/// Emit at most `capacity` rows of a selection list, keeping row `selected`
/// visible and spending whatever rows are left over on the `↑ N more` /
/// `↓ N more` indicators.
///
/// [`list_window`] pairs with [`scroll_window`] only when the caller can afford
/// the indicator rows on top of its window. A viewport that is itself the
/// budget — a drawer or pane whose content rows are all the space there is —
/// must fit window *and* indicators inside `capacity`, so this helper shrinks
/// the window until the whole emission fits. Candidate rows outrank indicators:
/// when even a one-row window plus its indicators would overflow, the entire
/// capacity goes to list rows and no indicator is drawn, because a viewport
/// that hides the cursor is worse than one that hides the row count.
///
/// A zero capacity draws nothing at all; the caller owns whatever it says in
/// place of the list.
#[must_use]
pub fn bounded_list_rows(rows: &[String], selected: usize, capacity: usize) -> Vec<String> {
    bounded_list_rows_with(rows.len(), selected, capacity, |index| rows[index].clone())
}

/// Compute `(start, end, show_above, show_below)` for a bounded list viewport.
#[must_use]
pub fn bounded_list_window(
    len: usize,
    selected: usize,
    capacity: usize,
) -> (usize, usize, bool, bool) {
    if capacity == 0 || len == 0 {
        return (0, 0, false, false);
    }
    let mut window = capacity;
    loop {
        let (start, end) = list_window(len, selected, window);
        let show_above = start > 0;
        let show_below = end < len;
        let indicators = usize::from(show_above) + usize::from(show_below);
        if end - start + indicators <= capacity {
            return (start, end, show_above, show_below);
        }
        if window == 1 {
            break;
        }
        window -= 1;
    }
    let (start, end) = list_window(len, selected, capacity);
    (start, end, false, false)
}

/// Format only the candidate rows that fit the list viewport.
#[must_use]
pub fn bounded_list_rows_with(
    len: usize,
    selected: usize,
    capacity: usize,
    mut render: impl FnMut(usize) -> String,
) -> Vec<String> {
    let (start, end, show_above, show_below) = bounded_list_window(len, selected, capacity);
    if start == end {
        return Vec::new();
    }
    let mut rows =
        Vec::with_capacity((end - start) + usize::from(show_above) + usize::from(show_below));
    if show_above {
        rows.push(scroll_above(start));
    }
    rows.extend((start..end).map(&mut render));
    if show_below {
        rows.push(scroll_below(len - end));
    }
    rows
}

/// A dim inline subcommand row under a palette action: a plain `›` / space
/// marker indented under its parent command. Folds the picker row the overview
/// and closeup palettes both drew; its quiet marker stays distinct from the
/// list cursor [`selection_marker`].
#[must_use]
pub fn subcommand_row(label: &str, selected: bool) -> String {
    let marker = if selected { "›" } else { " " };
    Style::new().dim().paint(&format!("      {marker} {label}"))
}

/// Reserve `body_height` rows for `lines` and composite the modal over `base`.
///
/// On a short terminal the reserve is clamped to `height - 6`: border and
/// internal vertical padding consume four rows, leaving one background row
/// above and below the box. Normal terminals keep the full reserve.
#[must_use]
pub fn render_body_over(
    raw_height: usize,
    raw_width: usize,
    base: &[String],
    title: &str,
    inner_width: usize,
    body_height: usize,
    lines: Vec<String>,
) -> Vec<String> {
    let reserved = reserved_body_height(raw_height, raw_width, body_height);
    render_over(
        raw_height,
        raw_width,
        base,
        title,
        inner_width,
        &fixed_body(lines, reserved),
    )
}

/// Body rows available to a centred overlay while preserving one background
/// row above and below its border and internal vertical padding.
///
/// Modal views whose list composition depends on the terminal height use this
/// same calculation as [`render_body_over`] and [`body_contains`], so the rows
/// they prioritize cannot be clipped after layout.
#[must_use]
pub fn reserved_body_height(raw_height: usize, raw_width: usize, desired: usize) -> usize {
    let (height, _) = normalize_size(raw_height, raw_width);
    desired.min(height.saturating_sub(6))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModalGeometry {
    inner_width: usize,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

/// Content cells inside the padded box drawn by [`render_over`].
pub(crate) fn body_viewport(
    raw_height: usize,
    raw_width: usize,
    inner_width: usize,
    body_height: usize,
) -> Option<super::live_terminal::ViewportGeometry> {
    let (height, width) = normalize_size(raw_height, raw_width);
    let geometry = ModalGeometry::new(height, width, inner_width, body_height)?;
    Some(super::live_terminal::ViewportGeometry {
        left: geometry.left + 2,
        top: geometry.top + 2,
        cols: geometry.inner_width,
        rows: body_height.min(height.saturating_sub(geometry.top + 2)),
    })
}

impl ModalGeometry {
    fn new(
        height: usize,
        width: usize,
        desired_inner_width: usize,
        body_height: usize,
    ) -> Option<Self> {
        if width < 4 {
            return None;
        }
        let inner_width = modal_inner_width(width, desired_inner_width);
        let box_width = inner_width + 4;
        let box_height = body_height + 4;
        Some(Self {
            inner_width,
            left: centered_padding(width, box_width),
            top: height.saturating_sub(box_height) / 2,
            width: box_width,
            height: box_height,
        })
    }

    fn contains(self, column: u16, row: u16) -> bool {
        let column = usize::from(column);
        let row = usize::from(row);
        column >= self.left
            && column < self.left.saturating_add(self.width)
            && row >= self.top
            && row < self.top.saturating_add(self.height)
    }
}

/// Whether a terminal cell lies inside the box drawn by [`render_body_over`].
///
/// Views use this for modal pointer ownership instead of reproducing the
/// centring, narrow-terminal clamping, or fixed-body height calculation in an
/// input adapter. A box too narrow to render contains no cells.
#[must_use]
pub fn body_contains(
    raw_height: usize,
    raw_width: usize,
    inner_width: usize,
    body_height: usize,
    column: u16,
    row: u16,
) -> bool {
    let (height, width) = normalize_size(raw_height, raw_width);
    let reserved = reserved_body_height(raw_height, raw_width, body_height);
    ModalGeometry::new(height, width, inner_width, reserved)
        .is_some_and(|geometry| geometry.contains(column, row))
}

/// Shared state for a two-choice confirmation modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmationModal {
    confirm_selected: bool,
}

impl ConfirmationModal {
    /// Create a modal focused on the safe cancel (`[ no ]`) choice by default.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            confirm_selected: false,
        }
    }

    /// Build a modal whose focus mirrors an externally owned selection. Callers
    /// that keep the Yes/No choice in their own (for example usecase-layer)
    /// state project it into this presentation widget without duplicating the
    /// selection API.
    #[must_use]
    pub const fn from_confirm_selected(confirm_selected: bool) -> Self {
        Self { confirm_selected }
    }

    /// Whether Yes is selected.
    #[must_use]
    pub const fn is_confirm_selected(self) -> bool {
        self.confirm_selected
    }

    /// Select No (safe default).
    pub fn select_cancel(&mut self) {
        self.confirm_selected = false;
    }

    /// Move focus between Yes and No.
    pub fn toggle(&mut self) {
        self.confirm_selected = !self.confirm_selected;
    }
}

impl Default for ConfirmationModal {
    fn default() -> Self {
        Self::new()
    }
}

/// The footer key hints shared by interactive Yes/No confirmations. Callers who
/// want single-key hints instead pass their own string via [`ConfirmationView`].
const CONFIRMATION_HINTS: &str = "Enter: select  y: yes  Esc/n: no  ←→/Tab: choose";

/// Shared `[ yes ]  [ no  ]` button line for inline destructive confirmations.
#[must_use]
pub fn confirm_yes_no_buttons(confirm: bool) -> String {
    let yes = if confirm {
        Role::Danger.style().bold().reverse().paint("[ yes ]")
    } else {
        Style::new().dim().paint("[ yes ]")
    };
    let no = if confirm {
        Style::new().dim().paint("[ no  ]")
    } else {
        Role::Warning.style().bold().reverse().paint("[ no  ]")
    };
    format!("{yes}   {no}")
}

/// Shared `Save / Discard / Keep editing` confirmation lines for editors with
/// unsaved changes, matching `scratchpad_modal`'s established contract.
#[must_use]
pub fn draft_close_prompt_lines(
    choice: crate::usecase::application::controller::NoteCloseChoice,
    inner_width: usize,
) -> Vec<String> {
    use crate::usecase::application::controller::NoteCloseChoice;

    let buttons = [
        (NoteCloseChoice::Save, "Save"),
        (NoteCloseChoice::Discard, "Discard"),
        (NoteCloseChoice::KeepEditing, "Keep editing"),
    ]
    .into_iter()
    .map(|(item, label)| {
        if choice == item {
            Role::Accent.style().bold().paint(&format!("[{label}]"))
        } else {
            label.to_owned()
        }
    })
    .collect::<Vec<_>>()
    .join("   ");
    vec![
        heading("Save changes before closing?"),
        String::new(),
        content_line(&buttons, inner_width),
        String::new(),
        footer("←→/Tab: select   Enter: confirm   s: save   d: discard   Esc: keep"),
    ]
}

/// Display content and emphasis for a shared confirmation modal.
///
/// Build one with [`ConfirmationView::confirmation`], which fills the standard
/// Yes/No defaults (danger confirm, warning cancel, `[ yes ] [ no ]` buttons,
/// the [`CONFIRMATION_HINTS`] footer). Override any public field to reshape the
/// prompt, or call [`ConfirmationView::compact`] for a button-less single-key
/// variant. Every confirmation surface flows through this one component so the
/// frame, buttons, and footer stay identical across Quit, unregister, and
/// cleanup.
pub struct ConfirmationView<'a> {
    pub title: &'a str,
    pub inner_width: usize,
    pub heading: String,
    pub message: &'a str,
    /// Role (colour) of the affirmative button when it is focused.
    pub confirm_role: Role,
    /// Role (colour) of the negative button when it is focused.
    pub cancel_role: Role,
    /// Label inside the affirmative button (default `yes`).
    pub confirm_label: &'a str,
    /// Label inside the negative button (default `no`).
    pub cancel_label: &'a str,
    /// Footer key-hint string, indented and dimmed by the shared [`footer`].
    pub hints: &'a str,
    /// Whether to draw the interactive `[ yes ] [ no ]` button row. A compact
    /// prompt (no focus toggle) sets this false and relies on `hints` alone.
    pub buttons: bool,
}

impl<'a> ConfirmationView<'a> {
    /// A standard Yes/No confirmation: danger confirm, warning cancel,
    /// `[ yes ] [ no ]` buttons, and the shared Enter/y … Esc/n … ←→/Tab hints.
    /// Reshape it by overriding public fields (e.g. `confirm_role`, labels).
    #[must_use]
    pub fn confirmation(
        title: &'a str,
        inner_width: usize,
        heading: String,
        message: &'a str,
    ) -> Self {
        Self {
            title,
            inner_width,
            heading,
            message,
            confirm_role: Role::Danger,
            cancel_role: Role::Warning,
            confirm_label: "yes",
            cancel_label: "no",
            hints: CONFIRMATION_HINTS,
            buttons: true,
        }
    }

    /// Turn this into a compact prompt: `hints` as single-key guidance and no
    /// interactive `[ yes ] [ no ]` row. For confirmations whose input has no
    /// Yes/No focus toggle (for example the open-screen y/n cleanup).
    #[must_use]
    pub fn compact(mut self, hints: &'a str) -> Self {
        self.buttons = false;
        self.hints = hints;
        self
    }
}

/// A row of fixed-width choice buttons. Labels are padded to a common width so
/// focus never changes the bracket geometry; the focused button uses its own
/// role colour in bold and the rest are dimmed.
///
/// This is the single geometry and focus rule for every button row: the Yes/No
/// [`confirmation_buttons`] and the three-way exit prompt both go through it, so
/// a two-choice and a three-choice modal cannot drift apart visually.
#[must_use]
pub fn choice_buttons(selected: usize, choices: &[(&str, Role)]) -> String {
    let label_width = choices
        .iter()
        .map(|(label, _)| display_width(label))
        .max()
        .unwrap_or(0);
    let mut row = String::new();
    for (index, (label, role)) in choices.iter().enumerate() {
        row.push_str("  ");
        row.push_str(&super::button::choice_button(
            label,
            label_width,
            index == selected,
            *role,
        ));
    }
    row
}

/// Two fixed-width Yes/No buttons shared by confirmation modals.
#[must_use]
pub fn confirmation_buttons(
    confirm_selected: bool,
    confirm_role: Role,
    cancel_role: Role,
    confirm_label: &str,
    cancel_label: &str,
) -> String {
    choice_buttons(
        usize::from(!confirm_selected),
        &[(confirm_label, confirm_role), (cancel_label, cancel_role)],
    )
}

/// Display content for a prompt that offers more than two answers.
///
/// The two-choice [`ConfirmationView`] stays the vocabulary for Yes/No; this one
/// exists for prompts whose answers are not opposites — the workspace exit prompt
/// has to keep "return to Welcome" and "quit" visibly distinct (#556).
pub struct ChoiceView<'a> {
    pub title: &'a str,
    pub inner_width: usize,
    pub heading: String,
    pub message: &'a str,
    /// Button labels with the role each uses when focused, in display order.
    pub choices: &'a [(&'a str, Role)],
    /// Footer key-hint lines, each indented and dimmed by the shared [`footer`].
    /// More than one line keeps a three-answer prompt's hints inside the frame.
    pub hints: &'a [&'a str],
}

/// Render a multi-choice prompt over an existing frame through the shared
/// component, focusing the button at `selected`.
#[must_use]
pub fn render_choice_over(
    raw_height: usize,
    raw_width: usize,
    base: &[String],
    selected: usize,
    view: ChoiceView<'_>,
) -> Vec<String> {
    let mut body = vec![
        view.heading,
        Style::new().fg(Color::White).paint(view.message),
        String::new(),
        choice_buttons(selected, view.choices),
    ];
    body.extend(view.hints.iter().map(|hints| footer(hints)));
    render_over(
        raw_height,
        raw_width,
        base,
        view.title,
        view.inner_width,
        &body,
    )
}

/// Render a confirmation over an existing frame through the shared component.
///
/// The button row is drawn only when `view.buttons` is set; a compact prompt
/// keeps the heading, message, and footer hints alone. `state` selects the
/// focused button and is unused by a compact prompt.
#[must_use]
pub fn render_confirmation_over(
    raw_height: usize,
    raw_width: usize,
    base: &[String],
    state: ConfirmationModal,
    view: ConfirmationView<'_>,
) -> Vec<String> {
    let mut body = vec![view.heading];
    body.extend(
        view.message
            .split('\n')
            .map(|line| Style::new().fg(Color::White).paint(line)),
    );
    body.push(String::new());
    if view.buttons {
        body.push(confirmation_buttons(
            state.is_confirm_selected(),
            view.confirm_role,
            view.cancel_role,
            view.confirm_label,
            view.cancel_label,
        ));
    }
    body.push(footer(view.hints));
    render_over(
        raw_height,
        raw_width,
        base,
        view.title,
        view.inner_width,
        &body,
    )
}

/// ANSI escape の終端かどうか。CSI 導入子 `[` は final byte ではない。
fn is_escape_final(ch: char) -> bool {
    ('\u{40}'..='\u{7e}').contains(&ch) && ch != '['
}

/// `text` から表示列 `start..start + width` を取り出し、ちょうど `width` 桁に
/// そろえる。ANSI escape は 0 桁として保存する。境界が全角文字の 2 桁の中間に
/// 入った場合は、片側だけを描けないため重なる列を空白にする。
pub(crate) fn columns(text: &str, start: usize, width: usize) -> String {
    if width == 0 {
        return String::new();
    }

    let end = start.saturating_add(width);
    let mut out = String::new();
    let mut escapes_before = String::new();
    let mut column = 0usize;
    let mut selected = false;
    let mut last_glyph_emitted = false;
    let mut pending_marker = None;
    let mut carries_style = false;
    let mut chars = text.chars();

    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            let mut sequence = String::from(ch);
            for next in chars.by_ref() {
                sequence.push(next);
                if is_escape_final(next) {
                    break;
                }
            }
            if selected && column < end {
                out.push_str(&sequence);
                carries_style = true;
            } else if !selected && column <= start {
                // suffix は行の途中から始まる。そこまでの SGR を再生すれば、
                // modal の手前で reset しても suffix の元の色を復元できる。
                escapes_before.push_str(&sequence);
            }
            continue;
        }
        if matches!(
            ch,
            crate::presentation::frame::INPUT_CURSOR_MARKER
                | crate::presentation::frame::TERMINAL_CURSOR_MARKER
        ) {
            if column >= start && column < end {
                pending_marker = Some(ch);
            }
            continue;
        }
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if char_width == 0 {
            if last_glyph_emitted && column <= end {
                out.push(ch);
            }
            continue;
        }

        let char_end = column.saturating_add(char_width);
        if char_end <= start {
            last_glyph_emitted = false;
            column = char_end;
            continue;
        }
        if column >= end {
            break;
        }
        if !selected {
            out.push_str(&escapes_before);
            carries_style = !escapes_before.is_empty();
            selected = true;
        }

        if column < start || char_end > end {
            // 2 桁文字を半分だけ残すことはできない。その文字のうち
            // 要求範囲と重なるセル数だけ空白にし、後続の列位置を保つ。
            let overlap_start = column.max(start);
            let overlap_end = char_end.min(end);
            out.push_str(&" ".repeat(overlap_end.saturating_sub(overlap_start)));
            pending_marker = None;
            last_glyph_emitted = false;
        } else {
            if let Some(marker) = pending_marker.take() {
                out.push(marker);
            }
            out.push(ch);
            last_glyph_emitted = true;
        }
        column = char_end;
    }

    let padding = width.saturating_sub(display_width(&out));
    out.push_str(&" ".repeat(padding));
    if carries_style {
        out.push_str(RESET);
    }
    out
}

/// `base` の背景を残したまま、`body` を枠付き modal として中央に合成する。
///
/// 返すフレームは常に正規化後の端末高と同じ行数で、各行は端末幅ちょうどに
/// そろえる。ANSI escape は 0 桁、全角文字は 2 桁として扱う。背景が短い行や
/// 行数不足の場合は空白で埋める。幅 4 桁未満では枠自体が収まらないため、
/// modal は描かず正規化した背景だけを返す。
#[must_use]
pub fn render_over(
    raw_height: usize,
    raw_width: usize,
    base: &[String],
    title: &str,
    inner_width: usize,
    body: &[String],
) -> Vec<String> {
    let (height, width) = normalize_size(raw_height, raw_width);
    let mut frame: Vec<String> = (0..height)
        .map(|row| columns(base.get(row).map_or("", String::as_str), 0, width))
        .collect();

    // 左右の枠線と余白だけで 4 桁必要。それ未満では背景を守る。
    let Some(geometry) = ModalGeometry::new(height, width, inner_width, body.len()) else {
        return frame;
    };

    let box_lines = boxed(title, geometry.inner_width, body);

    for (offset, box_line) in box_lines.iter().enumerate() {
        let row = geometry.top + offset;
        if row >= height {
            break;
        }
        let background = &frame[row];
        let prefix = columns(background, 0, geometry.left);
        let suffix_start = geometry.left + geometry.width;
        let suffix = columns(background, suffix_start, width.saturating_sub(suffix_start));
        // A modal line may contain coloured title, copy, or button text. Close
        // every style before restoring the background suffix so no SGR state
        // leaks into the rest of the row or subsequent redraws.
        frame[row] = format!("{prefix}{box_line}{RESET}{suffix}");
    }

    frame
}

#[cfg(test)]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract
    #[test]
    fn large_lists_only_format_the_rows_in_the_viewport() {
        for selected in [0, 10_000, 19_999] {
            let mut formatted = Vec::new();
            let lines = super::bounded_list_rows_with(20_000, selected, 10, |index| {
                formatted.push(index);
                format!("row {index}")
            });
            assert!(lines.len() <= 10);
            assert!(formatted.len() <= 10);
            assert!(formatted.contains(&selected));
            assert!(lines.iter().any(|line| line == &format!("row {selected}")));
        }
    }

    use super::{
        ConfirmationModal, ConfirmationView, body_contains, bounded_list_rows, boxed, caption,
        columns, compact_boxed, confirmation_buttons, content_line, empty_notice, filter_line,
        fixed_body, footer, heading, list_window, modal_inner_width, prompt_line, render_body_over,
        render_confirmation_over, render_over, reserved_body_height, scroll_above, scroll_below,
        scroll_window, selection_marker, subcommand_row, viewport_window,
    };
    use crate::presentation::theme::{Role, Style};
    use crate::presentation::widgets::{clip_to_width, strip_ansi};

    #[test]
    fn confirmation_buttons_mark_the_selected_choice() {
        let ok_selected = confirmation_buttons(true, Role::Success, Role::Warning, "yes", "no");
        let cancel_selected = confirmation_buttons(false, Role::Danger, Role::Warning, "yes", "no");
        assert_eq!(display_width(&ok_selected), display_width(&cancel_selected));
        assert_eq!(display_width(&ok_selected), 18);
        assert!(ok_selected.contains("[ yes ]"));
        assert!(cancel_selected.contains("[ no  ]"));
        assert!(ok_selected.contains("\u{1b}[1;32m"));
        assert!(cancel_selected.contains("\u{1b}[1;33m"));
        assert!(ok_selected.contains("\u{1b}[2;37m"));
        assert!(cancel_selected.contains("\u{1b}[2;37m"));
    }

    #[test]
    fn confirmation_buttons_pad_custom_labels_to_a_common_width() {
        // Labels are caller-supplied; the shorter one is padded so both buttons
        // keep the same bracket geometry no matter which word is longer.
        let buttons = confirmation_buttons(true, Role::Danger, Role::Success, "remove", "keep");
        assert!(buttons.contains("[ remove ]"));
        assert!(buttons.contains("[ keep   ]"));
        // The affirmative carries the danger SGR; the idle negative stays white.
        assert!(buttons.contains("\u{1b}[1;31m[ remove ]"));
        assert!(buttons.contains("\u{1b}[2;37m[ keep   ]"));
    }

    #[test]
    fn choice_buttons_align_unicode_labels_by_display_cells() {
        let choices = [("保存", Role::Success), ("keep", Role::Warning)];
        for selected in 0..choices.len() {
            assert_eq!(
                strip_ansi(&super::choice_buttons(selected, &choices)),
                "  [ 保存 ]  [ keep ]"
            );
        }
        assert_eq!(super::choice_buttons(0, &[]), "");
    }

    #[test]
    fn confirmation_modal_defaults_to_no_and_can_toggle_to_yes() {
        let mut modal = ConfirmationModal::new();
        assert!(!modal.is_confirm_selected());
        modal.toggle();
        assert!(modal.is_confirm_selected());
        modal.select_cancel();
        assert!(!modal.is_confirm_selected());

        assert!(!ConfirmationModal::default().is_confirm_selected());

        // A caller that owns the selection elsewhere can project it in directly.
        assert!(ConfirmationModal::from_confirm_selected(true).is_confirm_selected());
        assert!(!ConfirmationModal::from_confirm_selected(false).is_confirm_selected());
    }

    #[test]
    fn confirmation_renderer_uses_yes_no_copy_and_shortcuts() {
        let frame = render_confirmation_over(
            12,
            60,
            &vec![String::new(); 12],
            ConfirmationModal::new(),
            ConfirmationView::confirmation("Confirm", 52, "Proceed?".to_owned(), "This is a test."),
        )
        .join("\n");
        assert!(frame.contains("[ yes ]"));
        assert!(frame.contains("[ no  ]"));
        // The footer flows through the shared `footer` helper (#372), so its
        // dim, body-indented rendering appears verbatim in the frame.
        assert!(frame.contains(&footer(super::CONFIRMATION_HINTS)));
        assert!(frame.contains("Enter: select"));
        assert!(frame.contains("y: yes"));
        assert!(frame.contains("Esc/n: no"));
        assert!(frame.contains("←→/Tab: choose"));
    }

    #[test]
    fn shared_yes_no_buttons_and_draft_close_prompt_cover_all_states() {
        use crate::usecase::application::controller::NoteCloseChoice;

        let yes_focused = super::confirm_yes_no_buttons(true);
        let no_focused = super::confirm_yes_no_buttons(false);
        assert_ne!(yes_focused, no_focused);
        assert!(strip_ansi(&yes_focused).contains("[ yes ]"));
        assert!(strip_ansi(&no_focused).contains("[ no  ]"));

        for (choice, active) in [
            (NoteCloseChoice::Save, "[Save]"),
            (NoteCloseChoice::Discard, "[Discard]"),
            (NoteCloseChoice::KeepEditing, "[Keep editing]"),
        ] {
            let rendered = strip_ansi(&super::draft_close_prompt_lines(choice, 60).join("\n"));
            assert!(rendered.contains("Save changes before closing?"));
            assert!(rendered.contains(active));
        }
    }

    #[test]
    fn compact_confirmation_drops_the_buttons_and_uses_single_key_hints() {
        // A compact prompt (no Yes/No focus toggle) keeps the heading, message,
        // and single-key footer hints, but never draws the button row.
        let frame = render_confirmation_over(
            12,
            60,
            &vec![String::new(); 12],
            ConfirmationModal::new(),
            ConfirmationView::confirmation(
                "Clean up registry",
                52,
                "Remove missing registry entries?".to_owned(),
                "Registry entries whose folder is gone are removed.",
            )
            .compact("y: remove   n/Esc: cancel"),
        )
        .join("\n");
        assert!(frame.contains("Remove missing registry entries?"));
        assert!(frame.contains("y: remove   n/Esc: cancel"));
        assert!(!frame.contains("[ yes ]"));
        assert!(!frame.contains("[ no  ]"));
        assert!(!frame.contains("←→/Tab: choose"));
    }
    use crate::presentation::widgets::display_width;

    #[test]
    fn boxed_without_title_has_plain_top_border() {
        let out = boxed("", 4, &["ab".to_string()]);
        assert_eq!(out[0], "┌──────┐"); // span = inner+2 = 6
        assert_eq!(out[4], "└──────┘");
        // 本文行の上下左右に 1 桁分の余白を置く。
        assert_eq!(out[1], "│      │");
        assert_eq!(out[2], "│ ab   │");
        assert_eq!(out[3], "│      │");
    }

    #[test]
    fn boxed_embeds_the_title_in_the_top_border() {
        let out = boxed("題", 8, &[]);
        assert!(out[0].starts_with("┌─ 題 "));
        assert!(out[0].ends_with('┐'));
        // 上辺全体の表示幅は span + 両角 = (8+2) + 2 = 12。
        assert_eq!(display_width(&out[0]), 12);
    }

    #[test]
    fn compact_boxed_omits_vertical_padding() {
        let out = compact_boxed("Recent", 8, &["body".to_string()]);
        assert_eq!(out.len(), 3);
        assert!(out[0].starts_with("┌─ Recent "));
        assert_eq!(out[1], "│ body     │");
        assert_eq!(out[2], "└──────────┘");
    }

    #[test]
    fn boxed_clips_a_line_wider_than_the_box() {
        let out = boxed("", 4, &["abcdefgh".to_string()]);
        // 内容部は inner_width=4 に切られ `…` が付く。
        assert!(out[2].contains('…'));
        assert_eq!(display_width(&out[2]), 8); // │ + 空白 + 4 + 空白 + │
    }

    #[test]
    fn modal_inner_width_clamps_to_the_screen() {
        assert_eq!(modal_inner_width(80, 40), 40); // 収まる
        assert_eq!(modal_inner_width(10, 40), 6); // 10 - 4
        assert_eq!(modal_inner_width(2, 40), 0); // 飽和
    }

    #[test]
    fn reserved_body_height_preserves_vertical_background_margins() {
        assert_eq!(reserved_body_height(24, 80, 15), 15);
        assert_eq!(reserved_body_height(10, 80, 15), 4);
        assert_eq!(reserved_body_height(5, 80, 15), 0);
        assert_eq!(reserved_body_height(0, 0, 15), 15);
    }

    #[test]
    fn body_hit_test_matches_the_rendered_box_and_narrow_fallback() {
        // 80 columns centre a 72-column body plus four border/padding cells at x=2.
        // A 24-row frame centres the 11-row body plus four box rows at y=4.
        assert!(body_contains(24, 80, 72, 11, 2, 4));
        assert!(body_contains(24, 80, 72, 11, 77, 18));
        assert!(!body_contains(24, 80, 72, 11, 1, 4));
        assert!(!body_contains(24, 80, 72, 11, 2, 3));
        assert!(!body_contains(24, 3, 72, 11, 0, 0));
    }

    #[test]
    fn fixed_body_reserves_rows_and_clips_overflow() {
        assert_eq!(fixed_body(vec!["one".into()], 3), vec!["one", "", ""]);
        assert_eq!(fixed_body(vec!["one".into(), "two".into()], 1), vec!["one"]);
    }

    #[test]
    fn body_composition_helpers_pin_the_pre_refactor_idioms() {
        // Each helper reproduces byte-for-byte the inline expression the views
        // previously repeated, so migrating a view cannot move a glyph.
        assert_eq!(content_line("row", 20), clip_to_width("  row", 20));
        assert_eq!(
            caption("Pull requests"),
            Style::new().dim().paint("  Pull requests")
        );
        assert_eq!(empty_notice("(none)"), Style::new().dim().paint("  (none)"));
        assert_eq!(
            footer("↑↓ select   Esc: close"),
            Style::new().dim().paint("  ↑↓ select   Esc: close")
        );
        assert_eq!(
            heading("Decision"),
            Role::Accent.style().bold().paint("  Decision")
        );
        assert_eq!(scroll_above(3), Style::new().dim().paint("  ↑ 3 more"));
        assert_eq!(scroll_below(1), Style::new().dim().paint("  ↓ 1 more"));
    }

    #[test]
    fn list_window_follows_the_selection_and_clamps_to_the_list() {
        // Fewer rows than the capacity: the whole list is the window.
        assert_eq!(list_window(3, 2, 6), (0, 3));
        // Selection inside the first page keeps the window at the top.
        assert_eq!(list_window(10, 0, 6), (0, 6));
        assert_eq!(list_window(10, 5, 6), (0, 6));
        // Past the bottom edge the window scrolls to keep the selection visible.
        assert_eq!(list_window(10, 6, 6), (1, 7));
        assert_eq!(list_window(10, 9, 6), (4, 10));
        // An empty list yields an empty window rather than panicking.
        assert_eq!(list_window(0, 0, 6), (0, 0));
    }

    #[test]
    fn bounded_list_rows_keeps_the_selection_on_screen_within_the_capacity() {
        let rows: Vec<String> = (0..5).map(|n| format!("row {n}")).collect();
        let plain = |capacity, selected| {
            bounded_list_rows(&rows, selected, capacity)
                .iter()
                .map(|row| strip_ansi(row))
                .collect::<Vec<_>>()
        };

        // A capacity that fits the list draws it whole, with no indicators.
        assert_eq!(plain(5, 4), ["row 0", "row 1", "row 2", "row 3", "row 4"]);
        // Otherwise indicators are paid for out of the same capacity.
        assert_eq!(plain(4, 0), ["row 0", "row 1", "row 2", "  ↓ 2 more"]);
        assert_eq!(plain(4, 4), ["  ↑ 2 more", "row 2", "row 3", "row 4"]);
        assert_eq!(plain(3, 2), ["  ↑ 2 more", "row 2", "  ↓ 2 more"]);
        assert_eq!(plain(2, 0), ["row 0", "  ↓ 4 more"]);
        // When both indicators would leave no candidate row, the rows win.
        assert_eq!(plain(2, 2), ["row 1", "row 2"]);
        assert_eq!(plain(1, 2), ["row 2"]);
        // Every selection stays on screen at every capacity.
        for capacity in 1..=6 {
            for selected in 0..rows.len() {
                let drawn = plain(capacity, selected);
                assert!(drawn.len() <= capacity, "{capacity}/{selected}");
                assert!(
                    drawn.iter().any(|row| row == &format!("row {selected}")),
                    "{capacity}/{selected}"
                );
            }
        }
        // A zero capacity and an empty list both draw nothing.
        assert_eq!(bounded_list_rows(&rows, 3, 0), [] as [String; 0]);
        assert_eq!(bounded_list_rows(&[], 0, 4), [] as [String; 0]);
    }

    #[test]
    fn viewport_window_anchors_on_the_scroll_offset() {
        // Offset zero shows the first `capacity` rows.
        assert_eq!(viewport_window(20, 0, 5), (0, 5));
        // A mid-document offset is the window start.
        assert_eq!(viewport_window(20, 12, 5), (12, 17));
        // The start clamps so the last row always stays on screen.
        assert_eq!(viewport_window(20, 100, 5), (19, 20));
        // A short document shows only what it has.
        assert_eq!(viewport_window(3, 0, 5), (0, 3));
        // An empty document yields an empty window.
        assert_eq!(viewport_window(0, 0, 5), (0, 0));
    }

    #[test]
    fn scroll_window_brackets_the_slice_with_more_indicators() {
        let rows: Vec<String> = (0..6).map(|n| format!("row {n}")).collect();
        // A window flush with both ends emits no indicators.
        assert_eq!(scroll_window(&rows, 0, 6), rows);
        // Hidden rows above and below each collapse to one indicator line.
        let windowed = scroll_window(&rows, 2, 4);
        assert_eq!(windowed.first(), Some(&scroll_above(2)));
        assert_eq!(windowed.last(), Some(&scroll_below(2)));
        assert!(windowed.contains(&"row 2".to_string()));
        assert!(windowed.contains(&"row 3".to_string()));
        assert!(!windowed.contains(&"row 1".to_string()));
        // An out-of-range window degrades to just its indicators.
        assert_eq!(scroll_window(&rows, 8, 8), vec![scroll_above(8)]);
    }

    #[test]
    fn prompt_line_draws_a_danger_prompt_and_accent_caret() {
        let line = prompt_line("cmd", 3, None);
        assert!(line.starts_with(&Role::Danger.style().bold().paint("❯")));
        assert!(line.contains("cmd"));
        // The caret past the value is the shared block caret's inverse space.
        assert!(line.contains("\u{1b}[7"));
    }

    #[test]
    fn prompt_line_reverses_a_selection_range() {
        // "cm" selected: the shared renderer reverses the whole range in one span.
        let line = prompt_line("cmd", 2, Some((0, 2)));
        assert!(line.contains("\u{1b}[7;36mcm\u{1b}[0m"));
        assert_eq!(display_width(&line), display_width("❯ cmd"));
    }

    #[test]
    fn filter_line_aligns_with_a_prompt_without_drawing_its_danger_marker() {
        let line = filter_line("cmd", 3, None);
        assert!(line.starts_with("  "));
        assert!(!line.contains('❯'));
        assert!(line.contains("cmd"));
        assert!(line.contains("\u{1b}[7"));
    }

    #[test]
    fn subcommand_row_marks_the_selected_picker_row() {
        assert_eq!(
            subcommand_row("open", true),
            Style::new().dim().paint("      › open")
        );
        assert_eq!(
            subcommand_row("new", false),
            Style::new().dim().paint("        new")
        );
    }

    #[test]
    fn body_indent_width_matches_the_indent_string() {
        // Views reserve horizontal space in terms of BODY_INDENT_WIDTH; keep it
        // equal to the actual indent so the reservation cannot drift.
        assert_eq!(super::BODY_INDENT_WIDTH, display_width(super::BODY_INDENT));
    }

    #[test]
    fn content_line_clips_a_wide_row_to_the_inner_width() {
        let clipped = content_line("0123456789", 6);
        assert!(display_width(&clipped) <= 6);
        assert!(clipped.starts_with("  "));
        assert!(clipped.contains('…'));
    }

    #[test]
    fn selection_marker_is_a_danger_cursor_when_selected_and_blank_otherwise() {
        assert_eq!(
            selection_marker(true),
            Role::Danger.style().bold().paint("›")
        );
        assert_eq!(selection_marker(false), " ");
        // The form widgets reuse this exact cursor for their focused row.
        assert!(
            crate::presentation::widgets::select::render("Theme", "dark", true, false)
                .starts_with(&selection_marker(true))
        );
    }

    #[test]
    fn render_body_over_reserves_space_for_background_and_padding() {
        let lines = vec!["one".to_string(), "two".to_string()];
        // Over a background: the reserve leaves room for border + internal
        // padding and one base row above and below the box.
        let base = vec!["background".to_string(); 8];
        let over = render_body_over(8, 80, &base, "T", 20, 6, lines.clone());
        let reserved = 6usize.min(8usize.saturating_sub(6));
        assert_eq!(
            over,
            render_over(8, 80, &base, "T", 20, &fixed_body(lines, reserved))
        );
        assert_eq!(over.len(), 8);
        assert!(over[0].starts_with("background"));
    }

    #[test]
    fn render_over_centers_the_box_over_an_empty_background() {
        let lines = render_over(10, 40, &[], "T", 10, &["hi".to_string()]);
        assert_eq!(lines.len(), 10);
        // 枠は本文の上下に 1 行ずつ内側余白を持ち、画面中央へ配置される。
        let non_blank = lines.iter().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(non_blank, 5);
        assert!(lines.iter().any(|l| l.contains("hi")));
        assert!(lines.iter().any(|l| l.contains('T')));
    }

    #[test]
    fn render_over_falls_back_and_truncates_to_height() {
        // 高さ 0 → 24 にフォールバック。
        assert_eq!(render_over(0, 0, &[], "", 10, &[]).len(), 24);
        // 枠より低い端末では高さに切り詰める（溢れさせない）。
        let body: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        let lines = render_over(3, 40, &[], "", 10, &body);
        assert_eq!(lines.len(), 3);

        // 枠の最小 4 桁が収まらない端末でも、行を幅外へ出さない。
        for width in 1..4 {
            let lines = render_over(2, width, &[], "T", 10, &["body".to_string()]);
            assert_eq!(lines.len(), 2);
            assert!(lines.iter().all(|line| display_width(line) <= width));
        }
    }

    #[test]
    fn render_over_preserves_the_background_outside_the_centered_box() {
        let base: Vec<String> = (0..9)
            .map(|row| format!("row-{row}-{}", ".".repeat(33)))
            .collect();
        let lines = render_over(9, 40, &base, "T", 8, &["body".to_string()]);

        assert_eq!(lines.len(), 9);
        assert!(lines.iter().all(|line| display_width(line) == 40));
        // 5 行の box は row 2..=6 に置かれ、その外は背景のまま。
        assert!(lines[0].starts_with("row-0-"));
        assert!(lines[8].starts_with("row-8-"));
        // box の左右にも背景が残る。
        assert!(lines[2].starts_with("row-2-"));
        assert!(lines[2].contains("┌─ T "));
        assert!(lines[2].trim_end().ends_with("...."));
        assert!(lines[4].contains("body"));
    }

    #[test]
    fn render_over_keeps_ansi_and_full_width_cells_aligned() {
        // 色付き全角文字の中間に box 境界が入る（left=5）ケース。
        let background = format!("\u{1b}[31m{}\u{1b}[0m", "界".repeat(10));
        let base = vec![background; 5];
        let lines = render_over(5, 20, &base, "題", 6, &["中身".to_string()]);

        assert_eq!(lines.len(), 5);
        assert!(lines.iter().all(|line| display_width(line) == 20));
        let top = &lines[0];
        assert!(top.contains("\u{1b}[31m"));
        // prefix の色は modal 枠前で閉じ、suffix で再現される。
        assert!(top.contains("\u{1b}[0m┌"));
        assert!(top.matches("\u{1b}[31m").count() >= 2);
        assert!(top.contains("─ 題 "));
    }

    #[test]
    fn render_over_handles_tiny_terminals_without_overflow() {
        for width in 1..=4 {
            let base = vec!["abcdef".to_string(); 2];
            let lines = render_over(2, width, &base, "title", 20, &["body".to_string()]);
            assert_eq!(lines.len(), 2);
            assert!(lines.iter().all(|line| display_width(line) == width));
            if width < 4 {
                assert!(!lines.iter().any(|line| line.contains('┌')));
            } else {
                assert!(lines.iter().any(|line| line.contains('┌')));
            }
        }
    }

    #[test]
    fn render_over_normalizes_missing_rows_and_zero_size() {
        let lines = render_over(0, 0, &["background".to_string()], "T", 10, &[]);
        assert_eq!(lines.len(), 24);
        assert!(lines.iter().all(|line| display_width(line) == 80));
        assert!(lines[0].starts_with("background"));
    }

    #[test]
    fn column_slice_keeps_zero_width_combining_characters() {
        use crate::presentation::frame::{INPUT_CURSOR_MARKER, TERMINAL_CURSOR_MARKER};
        let sliced = columns("a\u{301}b", 0, 2);
        assert_eq!(display_width(&sliced), 2);
        assert!(sliced.contains('\u{301}'));

        let clipped_wide = columns("か\u{3099}b", 1, 2);
        assert_eq!(clipped_wide, " b");

        // Cell-leading cursor markers belong to the cell that follows them, not
        // the preceding cell, and preserve leading SGR state on the suffix.
        let with_markers = format!(
            "\u{1b}[32m{INPUT_CURSOR_MARKER}a{TERMINAL_CURSOR_MARKER}b{INPUT_CURSOR_MARKER}c\u{1b}[0m"
        );
        let prefix = columns(&with_markers, 0, 1);
        assert!(prefix.contains(INPUT_CURSOR_MARKER));
        assert!(!prefix.contains(TERMINAL_CURSOR_MARKER));
        let middle = columns(&with_markers, 1, 1);
        assert!(!middle.contains(INPUT_CURSOR_MARKER));
        assert!(middle.contains(TERMINAL_CURSOR_MARKER));
        assert!(middle.starts_with("\u{1b}[32m"));

        // A cursor marker on a wide character clipped at `end` is dropped along
        // with the half-cell, while an unclipped wide character preserves it.
        assert_eq!(columns(&format!("{TERMINAL_CURSOR_MARKER}か"), 0, 1), " ");
        assert_eq!(
            columns(&format!("{TERMINAL_CURSOR_MARKER}か"), 0, 2),
            format!("{TERMINAL_CURSOR_MARKER}か")
        );
    }
}
