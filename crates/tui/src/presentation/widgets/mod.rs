//! 画面をまたいで再利用する UI 部品（widget）。
//! `text_input`（キャレット編集付き 1 行入力）/ `icon`（うさぎ AA）/
//! `loading`（スピナー・進捗バー・ローディングうさぎ）/ `modal`（枠付きダイアログ）
//! を置く。特定の画面に固有の描画は [`super::views`] に置き、ここには複数 view から
//! 使い回す部品だけを置く。
//!
//! すべて実 IO を持たない純粋関数・値で、フレーム（ANSI 付き行の `Vec<String>`）を
//! 組み立てるか、その部品（`String`）を返す。色は [`super::theme`] が意味的な役割で
//! 一元管理し、view が widget の返す行に載せる。ここで直接色を選ぶことはしない
//! （widget は無色の構造・幾何・AA・編集ロジックだけを持つ）。この直下の関数は、
//! それらが共通して使うテキスト幅の測定・切り詰め・折り返しと、相対時刻の表記の
//! プリミティブである。

pub mod agent_status;
pub mod button;
pub mod garden;
pub mod icon;
pub mod live_terminal;
pub mod loading;
pub mod mascot;
pub mod modal;
pub mod select;
pub mod session_tab;
pub mod text_input;

pub use text_input::TextInput;

use chrono::{DateTime, Utc};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;
use usagi_core::domain::presentation_text::presentation_character_is_safe;

use super::theme::{Role, Style};

/// エスケープシーケンスの先頭（ESC）。表示桁数を測るとき読み飛ばす。
const ESC: char = '\u{1b}';

/// 切り詰めがスタイルを開いたまま断ち切ったとき末尾に付ける SGR リセット
/// (`ESC [ 0 m`)。開いた色が後続の内容に滲むのを防ぐ。
const RESET: &str = "\u{1b}[0m";

/// Configures a [`shimmer_text_with`] sweep. `speed` advances the two-cell band
/// once per this many frames. `base_style` is used for every non-sweeping
/// character, so the text does not inherit a parent widget's colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shimmer {
    pub style: Style,
    pub base_style: Style,
    pub speed: usize,
}

impl Default for Shimmer {
    fn default() -> Self {
        Self {
            style: Role::Accent.style().bold(),
            base_style: Style::new().dim(),
            speed: 1,
        }
    }
}

/// tab launch / session skeleton で共有する loading sweep。
#[must_use]
pub fn shimmer_text(text: &str, frame: usize) -> String {
    shimmer_text_with(text, frame, Shimmer::default())
}

/// A configurable version of [`shimmer_text`].
///
/// `speed == 0` is treated as one frame per step.
#[must_use]
pub fn shimmer_text_with(text: &str, frame: usize, shimmer: Shimmer) -> String {
    let chars = text.chars().collect::<Vec<_>>();
    let head = (frame / shimmer.speed.max(1)) % (chars.len() + 3);
    let mut out = String::new();
    for (index, character) in chars.into_iter().enumerate() {
        if index == head || index + 1 == head {
            out.push_str(&shimmer.style.paint(&character.to_string()));
        } else {
            out.push_str(&shimmer.base_style.paint(&character.to_string()));
        }
    }
    out
}

/// `value` の byte-offset `cursor` に block cursor を、`selection` の範囲があれば
/// 反転ハイライトで描く。
///
/// `selection` は [`TextInput::selection`] が返す正規化済み `start..end`（バイト範囲）。
/// `None`（選択なし）のときは [`block_caret`] と同一の出力になる。選択があるときは範囲を
/// base style の reverse-video で反転し、キャレット位置（範囲の左端か右端）へ
/// [`INPUT_CURSOR_MARKER`] を置く。別に反転セルを重ねないので、表示桁数は素の value と
/// 一致し、全角（CJK）2 桁計上も崩れない。範囲は char 境界へ飽和して安全に分割する。
///
/// [`TextInput::selection`]: super::TextInput::selection
/// [`INPUT_CURSOR_MARKER`]: crate::presentation::frame::INPUT_CURSOR_MARKER
#[must_use]
pub fn block_caret_with_selection(
    value: &str,
    cursor: usize,
    selection: Option<(usize, usize)>,
    base: &Style,
) -> String {
    let Some((start, end)) = selection else {
        return block_caret(value, cursor, base);
    };
    let start = floor_boundary(value, start.min(value.len()));
    let end = floor_boundary(value, end.min(value.len()));
    if start >= end {
        // An empty range carries no highlight; fall back so a stray caller cannot
        // emit two cursor markers around a zero-width span.
        return block_caret(value, cursor, base);
    }
    let cursor = floor_boundary(value, cursor.min(value.len()));
    let marker = crate::presentation::frame::INPUT_CURSOR_MARKER;
    let mut out = String::new();
    if start > 0 {
        out.push_str(&base.paint(&value[..start]));
    }
    if cursor <= start {
        out.push(marker);
    }
    out.push_str(&base.reverse().paint(&value[start..end]));
    if cursor >= end {
        out.push(marker);
    }
    if end < value.len() {
        out.push_str(&base.paint(&value[end..]));
    }
    out
}

/// `offset` を含む char 境界まで前方向へ丸める（境界上ならそのまま）。
fn floor_boundary(value: &str, mut offset: usize) -> usize {
    while !value.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// `value` の byte-offset `cursor` に block cursor を描く。
///
/// キャレット直後の extended grapheme cluster を base style の reverse-video で
/// 反転し、結合文字や ZWJ sequence の途中へ ANSI SGR を挿入しない。空文字列・行末では
/// 反転空白を 1 セル描く。`cursor` は [`TextInput`] が保証する書記素境界を受け取るが、
/// 外部 caller にも安全なよう value の範囲へ飽和する。
///
/// 戻り値は SGR を含むので、**plain text 専用の [`wrap_to_width`] へ直接渡さない**
/// （ESC だけが落ちて `[7m` が可視文字として残る）。折り返しが要るときは
/// [`wrap_with_trailing_caret`] を使う。
#[must_use]
pub fn block_caret(value: &str, cursor: usize, base: &Style) -> String {
    let mut cursor = cursor.min(value.len());
    while !value.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let (before, after) = value.split_at(cursor);
    let (caret, rest) = match after.graphemes(true).next() {
        Some(grapheme) => after.split_at(grapheme.len()),
        None => (" ", ""),
    };
    format!(
        "{}{}{}{}",
        if before.is_empty() {
            String::new()
        } else {
            base.paint(before)
        },
        crate::presentation::frame::INPUT_CURSOR_MARKER,
        base.reverse().paint(caret),
        if rest.is_empty() {
            String::new()
        } else {
            base.paint(rest)
        },
    )
}

/// Render `value` with a block cursor at byte offset `cursor`, scrolling
/// horizontally when the cursor moves past `width` display columns so the
/// caret remains visible in bounded editors.
#[must_use]
pub fn windowed_block_caret(value: &str, cursor: usize, width: usize, base: &Style) -> String {
    if width == 0 {
        return String::new();
    }
    let cursor = floor_boundary(value, cursor.min(value.len()));
    let caret_col = display_width(&value[..cursor]);
    let caret_grapheme = value[cursor..].graphemes(true).next();
    let caret_len = caret_grapheme.map_or(0, str::len);
    let caret_width = caret_grapheme.map_or(1, display_width).max(1);
    let end_col = caret_col.saturating_add(caret_width);
    let has_trailing = cursor + caret_len < value.len();
    let caret_limit = if has_trailing && width > caret_width {
        width - 1
    } else {
        width
    };
    if end_col <= caret_limit {
        return clip_to_width(&block_caret(value, cursor, base), width);
    }
    let min_start = end_col.saturating_sub(caret_limit);
    let mut start_byte = 0;
    let mut skipped_cols = 0;
    for (byte_index, grapheme) in value.grapheme_indices(true) {
        if skipped_cols >= min_start || byte_index >= cursor {
            start_byte = byte_index;
            break;
        }
        skipped_cols += display_width(grapheme);
        start_byte = byte_index + grapheme.len();
    }
    let slice = &value[start_byte..];
    let relative_cursor = cursor.saturating_sub(start_byte);
    clip_to_width(&block_caret(slice, relative_cursor, base), width)
}

/// `text` の表示桁数（端末に描かれる列数）を返す。全角（CJK など）は 2 桁、
/// ANSI エスケープシーケンス（SGR カラー）は 0 桁として数えるので、色付き行でも
/// 見た目どおりの幅になる。
#[must_use]
pub fn display_width(text: &str) -> usize {
    let mut width = 0usize;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == ESC {
            // エスケープシーケンス（`ESC [ … final`）を末尾の final バイト
            // (`0x40..=0x7e`。ただし `[` 導入子を除く) まで読み飛ばす。
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) && c != '[' {
                    break;
                }
            }
            continue;
        }
        if presentation_character_is_safe(ch) {
            width += UnicodeWidthChar::width(ch).unwrap_or(0);
        }
    }
    width
}

/// `text` を表示桁数 `max` に収まるよう切り詰める。溢れるときは末尾 1 桁を使って
/// `…` を付ける（先頭側が情報量が多いので頭を残す）。ANSI エスケープは 0 桁として
/// そのまま持ち越し、切断が色を開いたままにするときは末尾を [`RESET`] で閉じる。
/// 結合文字や複合絵文字は grapheme cluster 全体を残すか、省略する。
#[must_use]
pub fn clip_to_width(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let (plain, escapes) = text_and_escapes(text);
    let truncated = display_width(&plain) > max;
    // 省略記号 `…` に 1 桁を残す。
    let budget = if truncated { max - 1 } else { max };
    let mut width = 0usize;
    let mut end = 0;
    for grapheme in plain.graphemes(true) {
        let w = display_width(grapheme);
        if width + w > budget {
            break;
        }
        width += w;
        end += grapheme.len();
    }
    let mut out = String::with_capacity(text.len());
    let mut offset = 0;
    let mut carried_escape = false;
    for (position, escape) in escapes {
        if position > end {
            break;
        }
        out.push_str(&plain[offset..position]);
        out.push_str(escape);
        offset = position;
        carried_escape = true;
    }
    out.push_str(&plain[offset..end]);
    if truncated {
        out.push('…');
    }
    if truncated && carried_escape {
        out.push_str(RESET);
    }
    out
}

/// Segment the visible text independently of SGR, then replay styles at their
/// original byte positions. A style change inside a grapheme cannot split it.
fn text_and_escapes(text: &str) -> (String, Vec<(usize, &str)>) {
    let mut plain = String::with_capacity(text.len());
    let mut escapes = Vec::new();
    let mut chars = text.char_indices();
    while let Some((start, ch)) = chars.next() {
        if ch == ESC {
            let mut end = start + ch.len_utf8();
            for (offset, next) in chars.by_ref() {
                end = offset + next.len_utf8();
                if ('\u{40}'..='\u{7e}').contains(&next) && next != '[' {
                    break;
                }
            }
            escapes.push((plain.len(), &text[start..end]));
        } else if presentation_character_is_safe(ch) {
            plain.push(ch);
        }
    }
    (plain, escapes)
}

/// `text` を表示桁数 `width` 以下の行に折り返す。空白を持たない CJK でも折れるよう、
/// grapheme cluster の境目で分割する。単体で `width` を超える 1 文字（幅 1 の行に幅 2 の全角など）は
/// その行に単独で置いて溢れさせ、文字を落とさない。`width == 0` か空文字は 0 行を返す。
///
/// **plain text 専用である**。[`clip_to_width`] / [`display_width`] と違い ANSI エスケープを
/// 0 桁として読み飛ばさず、`presentation_character_is_safe` が制御文字の ESC だけを落とすため、
/// styled な文字列を渡すと後続の `[7m` / `[0m` が可視文字として残る。styled 行が要るときは
/// **plain を折り返してから行ごとに塗る**（caret 付き入力は [`wrap_with_trailing_caret`]）。
#[must_use]
pub fn wrap_to_width(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_w = 0usize;
    let safe: String = text
        .chars()
        .filter(|ch| presentation_character_is_safe(*ch))
        .collect();
    for grapheme in safe.graphemes(true) {
        let w = display_width(grapheme);
        if current_w + w > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_w = 0;
        }
        current.push_str(grapheme);
        current_w += w;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// 末尾に block cursor を持つ 1 行入力を、表示桁数 `width` の行へ折り返して塗る。
///
/// [`wrap_to_width`] は plain text 専用なので、[`block_caret`] の戻り値をそのまま渡すと SGR が
/// 可視文字として画面へ漏れる。ここでは **plain な `value` を折り返してから行ごとに `base` で塗り**、
/// 最終行の末尾にだけ [`block_caret`] の反転セルを置く。
///
/// caret は 1 桁を占めるので、最終行が `width` を使い切っているときは caret だけの行を足して
/// 折り返す（`clip_to_width` に caret を削らせない）。`width == 0` や空の `value` でも caret 行を
/// 1 行返すので、呼び手の行数計算が幅で崩れない。
#[must_use]
pub fn wrap_with_trailing_caret(value: &str, width: usize, base: &Style) -> Vec<String> {
    let mut wrapped = wrap_to_width(value, width);
    let tail = match wrapped.pop() {
        // 最終行に caret の 1 桁が残るなら、その行の末尾へ caret を置く。
        Some(last) if display_width(&last) < width => last,
        // 使い切っているなら最終行はそのまま残し、caret を次の行へ折り返す。
        Some(last) => {
            wrapped.push(last);
            String::new()
        }
        None => String::new(),
    };
    let mut lines = wrapped
        .iter()
        .map(|line| base.paint(line))
        .collect::<Vec<_>>();
    lines.push(block_caret(&tail, tail.len(), base));
    lines
}

/// 幅 `term_width` の端末に、幅 `content_width` の内容を水平中央寄せするときの左パディング。
/// 内容が端末より広いときは 0 に飽和する。
#[must_use]
pub fn centered_padding(term_width: usize, content_width: usize) -> usize {
    term_width.saturating_sub(content_width) / 2
}

/// `text` を表示幅 `width` にそろえる: 広ければ [`clip_to_width`] で切り、狭ければ末尾を空白で
/// 詰める。ANSI エスケープは 0 桁として扱うので、色付き行でも見た目どおりの幅になる。ペインや
/// カラムを固定幅にそろえて桁を合わせるのに使う。
#[must_use]
pub fn pad_to_width(text: &str, width: usize) -> String {
    let clipped = clip_to_width(text, width);
    let pad = width.saturating_sub(display_width(&clipped));
    format!("{clipped}{}", " ".repeat(pad))
}

/// Force an ANSI-styled line into a dim, inactive appearance.
///
/// The renderer composes a line from independently styled spans, each of
/// which closes with an SGR reset. Wrapping the whole line in `dim` therefore
/// is insufficient: a nested reset would make the rest of the line bright
/// again. This rewrites every SGR sequence so dim remains active after each
/// span while preserving its foreground colour and other safe attributes.
/// The returned line always closes its style, so it cannot affect the next
/// pane row or a later modal overlay.
#[must_use]
pub fn dim_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + 16);
    output.push_str("\u{1b}[2m");
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != ESC || chars.next_if_eq(&'[').is_none() {
            output.push(character);
            continue;
        }

        let mut sequence = String::new();
        let mut final_byte = None;
        for next in chars.by_ref() {
            if ('\u{40}'..='\u{7e}').contains(&next) {
                final_byte = Some(next);
                break;
            }
            sequence.push(next);
        }
        let Some(final_byte) = final_byte else {
            output.push(ESC);
            output.push('[');
            output.push_str(&sequence);
            break;
        };
        if final_byte != 'm' {
            output.push(ESC);
            output.push('[');
            output.push_str(&sequence);
            output.push(final_byte);
            continue;
        }

        let raw_params = sequence.split(';').collect::<Vec<_>>();
        let mut params = Vec::with_capacity(raw_params.len() + 1);
        let mut index = 0;
        while index < raw_params.len() {
            let param = raw_params[index];
            let code = if param.is_empty() {
                // An omitted SGR parameter is the reset parameter (`0`).
                Some(0)
            } else {
                param.parse::<u16>().ok()
            };
            match code {
                // Reset, bold/faint, blink, reverse and normal intensity can
                // cancel or visually overpower an inactive pane's treatment.
                // Background colours are included because SGR faint does not
                // affect them on common terminals, leaving focused rows bright.
                Some(0 | 1 | 2 | 5 | 6 | 7 | 22 | 40..=47 | 100..=107) => index += 1,
                Some(48) => index += extended_colour_param_count(&raw_params[index..]),
                // Preserve complete foreground and underline-colour groups.
                // Treating their numeric payload as standalone SGR codes would
                // corrupt RGB values containing 0, 1 or 2.
                Some(38 | 58) => {
                    let count = extended_colour_param_count(&raw_params[index..]);
                    params.extend_from_slice(&raw_params[index..index + count]);
                    index += count;
                }
                _ if param.starts_with("48:") => index += 1,
                _ => {
                    params.push(param);
                    index += 1;
                }
            }
        }
        params.insert(0, "2");
        output.push(ESC);
        output.push('[');
        output.push_str(&params.join(";"));
        output.push('m');
    }
    output.push_str(RESET);
    output
}

/// Number of semicolon-separated parameters occupied by an extended SGR colour.
///
/// `38/48/58;5;n` occupies three parameters and `38/48/58;2;r;g;b` occupies
/// five. Malformed or colon-form colours stay a single opaque parameter.
fn extended_colour_param_count(params: &[&str]) -> usize {
    match params.get(1).and_then(|param| param.parse::<u16>().ok()) {
        Some(5) => params.len().min(3),
        Some(2) => params.len().min(5),
        _ => 1,
    }
}

/// フォールバックの行数。controller の launch gate も同じ行数で正規化する。
const FALLBACK_ROWS: usize = 24;
const _: () =
    assert!(FALLBACK_ROWS == crate::usecase::application::controller::NORMALIZED_TERMINAL_ROWS);

/// 生の端末サイズを正規化する。非対話環境が報告する 0 を 80x24 のフォールバックに置き換える。
#[must_use]
pub fn normalize_size(height: usize, width: usize) -> (usize, usize) {
    let height = if height == 0 { FALLBACK_ROWS } else { height };
    let width = if width == 0 { 80 } else { width };
    (height, width)
}

/// `from` から `now` までの経過時間を短いラベルにする: `just now` / `5min ago` /
/// `3h ago` / `2d ago` / `3w ago`、1 か月を超えたら絶対日付 `YYYY-MM-DD` に落とす。
/// 未来の `from`（時計のずれ）は `just now` とみなす。「最終利用」の言い回しの単一情報源で、
/// welcome 画面の recent カードが使う。`now` は呼び出し側が渡す（この層は実時計を読まない）。
#[must_use]
pub fn relative_time(from: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - from).num_seconds();
    if secs < 60 {
        return "just now".to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}min ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 7 {
        return format!("{days}d ago");
    }
    if days < 30 {
        return format!("{}w ago", days / 7);
    }
    from.format("%Y-%m-%d").to_string()
}

/// Strip ANSI escape sequences and the private-use cursor markers from a
/// rendered line for copying visible text and inspecting frame content.
pub(crate) fn strip_ansi(line: &str) -> String {
    use crate::presentation::frame::{INPUT_CURSOR_MARKER, TERMINAL_CURSOR_MARKER};
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch == ESC {
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) && c != '[' {
                    break;
                }
            }
            continue;
        }
        if !matches!(ch, INPUT_CURSOR_MARKER | TERMINAL_CURSOR_MARKER) {
            out.push(ch);
        }
    }
    out
}

/// Session sidebar 用の簡潔な相対時刻。`now` / `5m ago` / `3h ago` と表す。
#[must_use]
pub fn relative_session_time(from: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - from).num_seconds();
    if secs < 60 {
        return "now".to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 7 {
        return format!("{days}d ago");
    }
    if days < 30 {
        return format!("{}w ago", days / 7);
    }
    from.format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        Shimmer, block_caret, block_caret_with_selection, centered_padding, clip_to_width,
        dim_ansi, display_width, normalize_size, relative_session_time, relative_time,
        shimmer_text, shimmer_text_with, strip_ansi, wrap_to_width, wrap_with_trailing_caret,
    };
    use crate::presentation::theme::{Role, Style};
    use chrono::{DateTime, Duration, Utc};

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn display_width_counts_full_width_as_two_and_skips_ansi() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("あい"), 4); // 全角 2 文字 = 4 桁
        // SGR カラー（赤）は 0 桁。見た目の "hi" は 2 桁。
        assert_eq!(display_width("\u{1b}[31mhi\u{1b}[0m"), 2);
        assert_eq!(display_width("a\nb\t\u{202e}c"), 3);
    }

    #[test]
    fn block_caret_reverses_the_edit_cell_without_shifting_ascii_or_cjk_text() {
        let accent = Role::Accent.style().bold();
        let ascii = block_caret("abcd", 2, &accent);
        assert_eq!(display_width(&ascii), 4);
        assert!(ascii.contains("\u{1b}[1;7;36mc\u{1b}[0m"));

        let cjk = block_caret("あいう", "あ".len(), &accent);
        assert_eq!(display_width(&cjk), 6);
        assert!(cjk.contains("\u{1b}[1;7;36mい\u{1b}[0m"));

        // Public callers cannot split a scalar even if they pass a non-boundary byte offset.
        let clamped = block_caret("あ", 2, &accent);
        assert_eq!(display_width(&clamped), 2);
        assert!(clamped.contains("\u{1b}[1;7;36mあ\u{1b}[0m"));
    }

    #[test]
    fn block_caret_keeps_combining_and_zwj_graphemes_inside_one_style_span() {
        let accent = Role::Accent.style().bold();
        for grapheme in ["e\u{301}", "👩‍👩‍👧‍👦"] {
            let value = format!("{grapheme}x");
            let rendered = block_caret(&value, 0, &accent);
            assert!(
                rendered.contains(&format!("\u{1b}[1;7;36m{grapheme}\u{1b}[0m")),
                "{rendered:?}"
            );
            assert_eq!(strip_ansi(&rendered), value);
        }
    }

    #[test]
    fn block_caret_draws_a_reversed_space_for_empty_and_end_positions() {
        let accent = Role::Accent.style();
        assert_eq!(
            block_caret("", 0, &accent),
            format!(
                "{}\u{1b}[7;36m \u{1b}[0m",
                crate::presentation::frame::INPUT_CURSOR_MARKER
            )
        );
        assert_eq!(
            block_caret("ab", usize::MAX, &accent),
            format!(
                "\u{1b}[36mab\u{1b}[0m{}\u{1b}[7;36m \u{1b}[0m",
                crate::presentation::frame::INPUT_CURSOR_MARKER
            )
        );
    }

    #[test]
    fn block_caret_with_selection_matches_block_caret_without_a_range() {
        let accent = Role::Accent.style().bold();
        assert_eq!(
            block_caret_with_selection("abcd", 2, None, &accent),
            block_caret("abcd", 2, &accent),
        );
        // 空範囲は選択なしと同じ（誤ったマーカー二重出力を防ぐ）。
        assert_eq!(
            block_caret_with_selection("abcd", 2, Some((2, 2)), &accent),
            block_caret("abcd", 2, &accent),
        );
    }

    #[test]
    fn block_caret_with_selection_highlights_the_range_and_keeps_the_width() {
        let accent = Role::Accent.style();
        // "ab" を選択、キャレットは右端(2)。
        let ascii = block_caret_with_selection("abcd", 2, Some((0, 2)), &accent);
        assert_eq!(display_width(&ascii), 4);
        assert!(ascii.contains("\u{1b}[7;36mab\u{1b}[0m"));
        // キャレット右端: マーカーは選択範囲の直後。
        assert!(ascii.contains(&format!(
            "\u{1b}[7;36mab\u{1b}[0m{}",
            crate::presentation::frame::INPUT_CURSOR_MARKER
        )));

        // キャレットが左端(0)のときはマーカーが選択範囲の手前。
        let left = block_caret_with_selection("abcd", 0, Some((0, 2)), &accent);
        assert!(left.contains(&format!(
            "{}\u{1b}[7;36mab",
            crate::presentation::frame::INPUT_CURSOR_MARKER
        )));

        // 範囲が行頭より後ろ(start>0)なら、前置きテキストを base で描いてから反転する。
        let mid = block_caret_with_selection("abcd", 4, Some((2, 4)), &accent);
        assert_eq!(display_width(&mid), 4);
        assert!(mid.contains(&accent.paint("ab")));
        assert!(mid.contains("\u{1b}[7;36mcd\u{1b}[0m"));
    }

    #[test]
    fn block_caret_with_selection_keeps_cjk_width_and_boundaries() {
        let accent = Role::Accent.style();
        // "あい" のうち "あ"(3 バイト) を選択。表示幅は素の "あいう" と同じ 6。
        let cjk = block_caret_with_selection("あいう", "あ".len(), Some((0, "あ".len())), &accent);
        assert_eq!(display_width(&cjk), 6);
        assert!(cjk.contains("\u{1b}[7;36mあ\u{1b}[0m"));

        // 非境界オフセットを渡しても scalar を割らずに飽和する。
        let clamped = block_caret_with_selection("あい", 2, Some((1, 4)), &accent);
        assert_eq!(display_width(&clamped), 4);
    }

    #[test]
    fn clip_to_width_returns_text_unchanged_when_it_fits() {
        assert_eq!(clip_to_width("abc", 3), "abc");
        assert_eq!(clip_to_width("abc", 10), "abc");
        assert_eq!(clip_to_width("a\nb\t\u{202e}c", 10), "abc");
    }

    #[test]
    fn clip_to_width_zero_is_empty() {
        assert_eq!(clip_to_width("abc", 0), "");
    }

    #[test]
    fn clip_to_width_truncates_with_ellipsis() {
        // 5 桁に収める: 頭 4 文字 + `…`。
        assert_eq!(clip_to_width("abcdefg", 5), "abcd…");
    }

    #[test]
    fn clip_to_width_steps_whole_full_width_chars() {
        // 全角は 2 桁。max=3 なら budget=2 で 1 文字だけ入り、`…` が付く。
        assert_eq!(clip_to_width("あいう", 3), "あ…");
    }

    #[test]
    fn clip_to_width_carries_ansi_and_closes_with_reset() {
        // 色付きの長い行を切ると、色を持ち越しつつ末尾を RESET で閉じる。
        let clipped = clip_to_width("\u{1b}[31mabcdef", 4);
        assert!(clipped.starts_with("\u{1b}[31m"));
        assert!(clipped.ends_with("\u{1b}[0m"));
        assert!(clipped.contains('…'));
        // 見た目の桁数は max に収まる（色と reset は 0 桁）。
        assert!(display_width(&clipped) <= 4);
    }

    #[test]
    fn clip_to_width_does_not_keep_part_of_an_emoji() {
        for grapheme in ["👍🏽", "🇯🇵", "👩‍👩‍👧‍👦"] {
            let value = format!("ab{grapheme}Z");
            let styled = Style::new().bold().paint(&value);
            for budget in 2..2 + display_width(grapheme) {
                assert_eq!(clip_to_width(&value, budget + 1), "ab…");
                let clipped = clip_to_width(&styled, budget + 1);
                assert_eq!(strip_ansi(&clipped), "ab…");
                assert!(clipped.ends_with("\u{1b}[0m"));
            }
            assert_eq!(clip_to_width(&value, display_width(&value)), value);
        }
    }

    #[test]
    fn clip_to_width_keeps_graphemes_across_style_boundaries() {
        let value = "\u{1b}[1mab👍\u{1b}[31m🏽YZ";
        assert_eq!(clip_to_width(value, 5), "\u{1b}[1mab…\u{1b}[0m");
        assert_eq!(
            clip_to_width(value, 7),
            "\u{1b}[1mab👍\u{1b}[31m🏽…\u{1b}[0m"
        );
        let combining = "a\u{1b}[31me\u{1b}[0m\u{301}ZZ";
        assert_eq!(strip_ansi(&clip_to_width(combining, 3)), "ae\u{301}…");
        assert_eq!(clip_to_width("\u{1b}[31", 1), "\u{1b}[31");
    }

    #[test]
    fn dim_ansi_preserves_colours_but_removes_bold_and_closes_the_line() {
        let dimmed = dim_ansi("plain \u{1b}[1;36mtab\u{1b}[0m \u{1b}[31merror\u{1b}[0m");

        assert_eq!(display_width(&dimmed), 15);
        assert!(dimmed.starts_with("\u{1b}[2mplain"));
        assert!(dimmed.contains("\u{1b}[2;36mtab"));
        assert!(dimmed.contains("\u{1b}[2;31merror"));
        assert!(!dimmed.contains("[1;36m"));
        assert!(!dimmed.contains("[2;0m"));
        assert!(dimmed.ends_with("\u{1b}[0m"));
    }

    #[test]
    fn dim_ansi_keeps_terminal_focus_resets_backgrounds_and_reverse_inactive() {
        let focused = concat!(
            "plain ",
            "\u{1b}[7;48;5;240mfocused",
            "\u{1b}[22m normal ",
            "\u{1b}[mreset"
        );
        let dimmed = dim_ansi(focused);

        assert_eq!(strip_ansi(&dimmed), "plain focused normal reset");
        assert!(!dimmed.contains("[7"));
        assert!(!dimmed.contains("48;5;240"));
        assert!(!dimmed.contains("[2;22m"));
        assert!(!dimmed.contains("[2;m"));
        assert!(dimmed.matches("\u{1b}[2m").count() >= 3);
    }

    #[test]
    fn dim_ansi_preserves_complete_extended_foreground_colours() {
        let dimmed = dim_ansi("\u{1b}[38;2;0;1;2mrgb\u{1b}[38;5;2mindexed");

        assert!(dimmed.contains("\u{1b}[2;38;2;0;1;2m"));
        assert!(dimmed.contains("\u{1b}[2;38;5;2m"));

        // A truncated extended-colour introducer occupies only its own
        // parameter: preserve foreground vocabulary, but still suppress a
        // background introducer whose payload is absent.
        let truncated = dim_ansi("\u{1b}[38mforeground\u{1b}[48mbackground");
        assert!(truncated.contains("\u{1b}[2;38mforeground"));
        assert!(truncated.contains("\u{1b}[2mbackground"));
    }

    #[test]
    fn dim_ansi_preserves_non_sgr_and_incomplete_ansi_sequences() {
        let non_sgr = dim_ansi("\u{1b}]title\u{7}");
        assert_eq!(non_sgr, "\u{1b}[2m\u{1b}]title\u{7}\u{1b}[0m");

        let csi = dim_ansi("before\u{1b}[2Kafter");
        assert_eq!(csi, "\u{1b}[2mbefore\u{1b}[2Kafter\u{1b}[0m");

        let incomplete = dim_ansi("before\u{1b}[31");
        assert_eq!(incomplete, "\u{1b}[2mbefore\u{1b}[31\u{1b}[0m");
    }

    #[test]
    fn wrap_to_width_zero_yields_no_lines() {
        assert_eq!(wrap_to_width("abc", 0), [] as [String; 0]);
        assert_eq!(wrap_to_width("", 5), [] as [String; 0]);
    }

    #[test]
    fn wrap_to_width_breaks_between_characters() {
        assert_eq!(wrap_to_width("abcde", 2), vec!["ab", "cd", "e"]);
        // 幅 1 の行に全角: 各文字が単独行で溢れる（落とさない）。
        assert_eq!(wrap_to_width("あい", 1), vec!["あ", "い"]);
        assert_eq!(wrap_to_width("a\nb\t\u{202e}c", 2), vec!["ab", "c"]);
    }

    #[test]
    fn wrap_to_width_keeps_graphemes_at_row_edges() {
        for grapheme in ["👍🏽", "🇯🇵", "👩‍👩‍👧‍👦"] {
            let prefix = "a".repeat(68 - display_width(grapheme) + 1);
            assert_eq!(
                wrap_to_width(&format!("{prefix}{grapheme}X"), 68),
                vec![prefix, format!("{grapheme}X")]
            );
            assert_eq!(wrap_to_width(grapheme, 1), vec![grapheme]);
        }
        assert_eq!(wrap_to_width("e\u{301}X", 1), vec!["e\u{301}", "X"]);
    }

    #[test]
    fn wrap_with_trailing_caret_wraps_plain_text_and_keeps_sgr_out_of_the_glyphs() {
        let accent = Role::Accent.style();

        // 空 value でも caret 行を 1 行返す。
        let empty = wrap_with_trailing_caret("", 8, &accent);
        assert_eq!(empty, vec![block_caret("", 0, &accent)]);

        // 描ける桁が無くても行数契約は保つ。
        assert_eq!(wrap_with_trailing_caret("", 0, &accent).len(), 1);
        assert_eq!(wrap_with_trailing_caret("abc", 0, &accent).len(), 1);

        // 幅に収まる value は最終行の末尾へ caret を置く。
        assert_eq!(
            wrap_with_trailing_caret("ab", 8, &accent),
            vec![block_caret("ab", 2, &accent)]
        );

        // 幅ちょうどなら caret の 1 桁が残らないので、caret だけの行へ折り返す。
        let exact = wrap_with_trailing_caret("abcd", 4, &accent);
        assert_eq!(exact.len(), 2);
        assert_eq!(strip_ansi(&exact[0]), "abcd");
        assert_eq!(strip_ansi(&exact[1]), " ");

        // CJK は 2 桁で折り返し、caret は最終行の末尾に付く。
        let cjk = wrap_with_trailing_caret("あいう", 4, &accent);
        assert_eq!(cjk.len(), 2);
        assert_eq!(strip_ansi(&cjk[0]), "あい");
        assert_eq!(strip_ansi(&cjk[1]), "う ");

        // caret を足しても行は幅に収まる（SGR は 0 桁として測られる）。
        for line in exact.iter().chain(&cjk) {
            assert!(display_width(line) <= 4, "{line:?}");
        }

        // どの行でも SGR はエスケープのままで、可視文字にならない。
        for line in [empty, exact, cjk].concat() {
            let visible = strip_ansi(&line);
            assert!(!visible.contains('\u{1b}'), "{visible:?}");
            assert!(!visible.contains('['), "{visible:?}");
        }
    }

    #[test]
    fn centered_padding_centers_and_saturates() {
        assert_eq!(centered_padding(10, 4), 3);
        assert_eq!(centered_padding(4, 10), 0); // 内容が広いと 0
    }

    #[test]
    fn pad_to_width_pads_and_clips() {
        use super::pad_to_width;
        // 狭い: 末尾を空白で詰める。
        assert_eq!(pad_to_width("ab", 5), "ab   ");
        // ちょうど: そのまま。
        assert_eq!(pad_to_width("abc", 3), "abc");
        // 広い: 省略記号付きに切る（表示幅は width 以内）。
        assert!(display_width(&pad_to_width("abcdef", 4)) <= 4);
        // ANSI は 0 桁: 色付き "hi" を 4 桁に詰めると末尾に空白 2。
        let padded = pad_to_width("\u{1b}[31mhi\u{1b}[0m", 4);
        assert_eq!(display_width(&padded), 4);
        assert!(padded.ends_with("  "));
    }

    #[test]
    fn normalize_size_substitutes_fallback_for_zeroes() {
        assert_eq!(normalize_size(0, 0), (24, 80));
        assert_eq!(normalize_size(30, 100), (30, 100));
    }

    #[test]
    fn relative_time_scales_the_label_by_age() {
        let now = at("2026-06-25T12:00:00Z");
        assert_eq!(relative_time(now, now), "just now");
        // 未来（時計のずれ）も just now。
        assert_eq!(relative_time(now + Duration::minutes(5), now), "just now");
        assert_eq!(relative_time(now - Duration::seconds(59), now), "just now");
        assert_eq!(relative_time(now - Duration::minutes(11), now), "11min ago");
        assert_eq!(relative_time(now - Duration::hours(3), now), "3h ago");
        assert_eq!(relative_time(now - Duration::days(2), now), "2d ago");
        assert_eq!(relative_time(now - Duration::days(20), now), "2w ago");
    }

    #[test]
    fn relative_session_time_uses_the_compact_sidebar_vocabulary() {
        let now = at("2026-06-25T12:00:00Z");
        assert_eq!(relative_session_time(now, now), "now");
        assert_eq!(
            relative_session_time(now - Duration::seconds(59), now),
            "now"
        );
        assert_eq!(
            relative_session_time(now - Duration::minutes(11), now),
            "11m ago"
        );
        assert_eq!(
            relative_session_time(now - Duration::hours(3), now),
            "3h ago"
        );
        assert_eq!(
            relative_session_time(now - Duration::days(2), now),
            "2d ago"
        );
        assert_eq!(
            relative_session_time(now - Duration::days(20), now),
            "2w ago"
        );
        assert_eq!(
            relative_session_time(at("2026-05-01T00:00:00Z"), now),
            "2026-05-01"
        );
    }

    #[test]
    fn relative_time_falls_back_to_an_absolute_date_after_a_month() {
        let now = at("2026-06-25T12:00:00Z");
        // 1 か月を超えると絶対日付になる。
        assert_eq!(relative_time(at("2026-05-01T00:00:00Z"), now), "2026-05-01");
    }

    #[test]
    fn shimmer_allows_colour_and_speed_configuration() {
        let options = Shimmer {
            style: Role::Success.style().bold(),
            base_style: Style::new().dim(),
            speed: 2,
        };
        let first = shimmer_text_with("waiting", 0, options);
        let held = shimmer_text_with("waiting", 1, options);
        let advanced = shimmer_text_with("waiting", 2, options);
        assert_eq!(first, held, "speed holds a frame for two ticks");
        assert_ne!(first, advanced);
        assert!(first.contains("\u{1b}["), "configured style is applied");
        assert_ne!(shimmer_text("waiting", 0), first);
    }

    #[test]
    fn windowed_block_caret_scrolls_horizontally_for_ascii_and_wide_graphemes() {
        let style = Style::new();
        assert_eq!(super::windowed_block_caret("hello", 2, 0, &style), "");

        let short = strip_ansi(&super::windowed_block_caret("hello", 2, 10, &style));
        assert!(short.contains("hello"));

        let scrolled = strip_ansi(&super::windowed_block_caret("abcdefghij", 10, 5, &style));
        assert!(display_width(&scrolled) <= 5);
        assert!(scrolled.contains("ghij"));

        // Mid-line editing on a line wider than `width` must keep the reverse-video caret cell
        // visible instead of letting `clip_to_width`'s trailing `…` overwrite it.
        let mid_boundary = super::windowed_block_caret("abcdefghij", 4, 5, &style);
        assert!(mid_boundary.contains("\u{1b}[7me\u{1b}[0m"));
        assert_eq!(strip_ansi(&mid_boundary), "bcde…");

        let mid_scrolled = super::windowed_block_caret("abcdefghij", 5, 5, &style);
        assert!(mid_scrolled.contains("\u{1b}[7mf\u{1b}[0m"));
        assert_eq!(strip_ansi(&mid_scrolled), "cdef…");

        let cjk = "日本語テスト";
        let scrolled_cjk = strip_ansi(&super::windowed_block_caret(cjk, cjk.len(), 6, &style));
        assert!(display_width(&scrolled_cjk) <= 6);
        assert!(scrolled_cjk.contains("スト"));

        let mid_cjk = super::windowed_block_caret(cjk, "日本".len(), 6, &style);
        assert!(mid_cjk.contains("\u{1b}[7m語\u{1b}[0m"));
        assert_eq!(strip_ansi(&mid_cjk), "本語…");

        // When width cannot hold caret + ellipsis, keep rendering without panic.
        let tiny_cjk = strip_ansi(&super::windowed_block_caret("日本語", 0, 2, &style));
        assert!(display_width(&tiny_cjk) <= 2);
    }
}
