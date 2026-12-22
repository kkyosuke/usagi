//! Home sidebar の usagi mascot と speech bubble。
//!
//! message の選択・寿命・入力はここで所有しない。呼び出し側が表示してよい行だけを
//! [`MascotSpeech`] として渡し、この widget は幅安全な装飾 block にするだけである。

use crate::presentation::theme::Role;

use super::{display_width, pad_to_width, wrap_to_width};

const INDENT: usize = 1;
const SPEECH_CHROME: usize = 4;
const BOTTOM_GAP_ROWS: usize = 1;
const RABBIT: [&str; 3] = [" (\\(\\", " (o.o)?", "o(_(\")(\")"];

/// Sidebar に渡せる、表示安全な speech の行列。
///
/// 空行だけの message は無言と同じである。ANSI は受け取る時点で除去するため、bubble
/// の warning style が後続の frame に漏れない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MascotSpeech(Vec<String>);

impl MascotSpeech {
    /// 生の候補行から表示用 message を作る。内容がなければ `None` を返す。
    #[must_use]
    pub fn new(lines: impl IntoIterator<Item = String>) -> Option<Self> {
        let lines = lines
            .into_iter()
            .map(|line| strip_ansi(&line))
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        (!lines.is_empty()).then_some(Self(lines))
    }

    fn lines(&self) -> &[String] {
        &self.0
    }
}

/// mascot 本体と、その直下に必ず残す空行を含む sidebar block。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MascotBlock {
    rows: Vec<String>,
}

impl MascotBlock {
    /// 描画する mascot / bubble の行。下部予約行は含まない。
    #[must_use]
    pub fn rows(&self) -> &[String] {
        &self.rows
    }

    /// mascot の後に必要な、空行を含む行数。
    #[must_use]
    pub fn reserved_rows(&self) -> usize {
        self.rows.len() + BOTTOM_GAP_ROWS
    }
}

/// Builds a sidebar mascot with up to three ambient-status lines beside the
/// rabbit. The sidecar is observational and never changes the
/// mascot's navigation footprint. Returns `None` when the rabbit cannot fit.
#[must_use]
pub fn sidebar_block_with_sidecar(
    width: usize,
    tick: u64,
    speech: Option<&MascotSpeech>,
    sidecar: &[String],
) -> Option<MascotBlock> {
    let rabbit_width = RABBIT
        .iter()
        .map(|row| display_width(row))
        .max()
        .unwrap_or(0);
    let available = width.saturating_sub(INDENT);
    if available < rabbit_width {
        return None;
    }

    // `available` already fits the mascot, whose width exceeds the bubble chrome.
    // A non-empty `MascotSpeech` therefore always has at least one content cell.
    let inner_width = available - SPEECH_CHROME;
    let mut plain_rows = speech.map_or_default(|speech| bubble_rows(speech, inner_width));
    let bubble_rows = plain_rows.len();
    let rabbit_start = plain_rows.len();
    plain_rows.extend(rabbit_rows(tick));
    let sidecar = sidecar.iter().take(3).collect::<Vec<_>>();
    // Tighten the shared gap before clipping a longer process metric. Every
    // label still starts in the same column and the mascot keeps its footprint.
    let widest = sidecar
        .iter()
        .map(|row| display_width(row))
        .max()
        .unwrap_or(0);
    let gap = available.saturating_sub(rabbit_width + widest).clamp(1, 4);
    let sidecar_start = 3usize.saturating_sub(sidecar.len());
    for (index, status) in sidecar.into_iter().enumerate() {
        let row = &mut plain_rows[rabbit_start + sidecar_start + index];
        // The rabbit's rows are narrower at the top, so pad each one to the
        // mascot's own width before appending its status. Two sidecar lines then
        // start in the same column instead of stepping right row by row, and a
        // single line — which lands on the widest, bottom row — is unaffected.
        *row = pad_to_width(row, rabbit_width);
        row.push_str(&" ".repeat(gap));
        row.push_str(status);
    }
    let block_width = plain_rows
        .iter()
        .map(|row| display_width(row))
        .max()
        .unwrap_or(0);

    let rows = plain_rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let padded = format!("{}{}", " ".repeat(INDENT), pad_to_width(&row, block_width));
            let style = if index < bubble_rows {
                Role::Warning.style().bold()
            } else {
                Role::Feature.style().bold()
            };
            pad_to_width(&style.paint(&padded), width)
        })
        .collect();
    Some(MascotBlock { rows })
}

/// Representative animation tick for the deliberately slowed rabbit.
///
/// The rabbit cycles over six ticks but only has three distinct appearances:
/// the blink at phase 4, the ear flop at phase 5, and the resting face for
/// every other phase. Each source-clock phase is held across eight runtime
/// ticks; the four visually identical resting phases still collapse together.
/// This keeps the decorative animation near 4 fps and lets the shell skip
/// otherwise identical whole-Home redraws (#554).
#[must_use]
pub const fn canonical_tick(tick: u64) -> u64 {
    // The runtime clock advances every 16 ms. Holding each six-phase clock step
    // for eight ticks keeps the decorative mascot near 4 fps instead of forcing
    // a whole-Home redraw at roughly 30 fps while the user is idle.
    match (tick / 8) % 6 {
        phase @ (4 | 5) => phase,
        _ => 0,
    }
}

fn rabbit_rows(tick: u64) -> [String; 3] {
    let phase = tick % 6;
    let ears = if phase == 5 { " (\\(/" } else { " (\\(\\" };
    let face = if phase == 4 { " (-.-)?" } else { " (o.o)?" };
    [ears.to_owned(), face.to_owned(), RABBIT[2].to_owned()]
}

fn bubble_rows(speech: &MascotSpeech, inner: usize) -> Vec<String> {
    let content = speech
        .lines()
        .iter()
        .flat_map(|line| wrap_to_width(line, inner))
        .collect::<Vec<_>>();
    let content_width = content
        .iter()
        .fold(0, |widest, row| widest.max(display_width(row)));
    let span = content_width + 2;
    let mut rows = Vec::with_capacity(content.len() + 2);
    rows.push(format!("╭{}╮", "─".repeat(span)));
    rows.extend(content.into_iter().map(|line| {
        let padding = " ".repeat(content_width.saturating_sub(display_width(&line)));
        format!("│ {line}{padding} │")
    }));
    let mut bottom = String::from("╰");
    for column in 0..span {
        bottom.push(if column == 2 { '┬' } else { '─' });
    }
    bottom.push('╯');
    rows.push(bottom);
    rows
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            for next in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&next) && next != '[' {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{MascotSpeech, canonical_tick, sidebar_block_with_sidecar};
    use crate::presentation::widgets::display_width;

    fn plain(rows: &[String]) -> String {
        rows.join("\n")
    }

    /// #554. The decorative rabbit intentionally holds a pose across eight
    /// runtime ticks, so an idle Home does not repaint at the 16ms clock rate.
    #[test]
    fn collapsed_animation_ticks_hold_each_source_phase_for_eight_runtime_ticks() {
        assert!((0..32).all(|tick| canonical_tick(tick) == 0));
        assert!((32..40).all(|tick| canonical_tick(tick) == 4));
        assert!((40..48).all(|tick| canonical_tick(tick) == 5));
        assert_eq!(canonical_tick(48), 0);
    }

    /// The three appearances stay distinct: collapsing must not flatten the
    /// blink and the ear flop into the resting face.
    #[test]
    fn the_rabbit_still_blinks_and_flops_an_ear_once_per_cycle() {
        let frames = (0..48u64)
            .map(canonical_tick)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(frames, std::collections::BTreeSet::from([0, 4, 5]));
    }

    #[test]
    fn silent_block_has_the_three_row_mascot_and_a_bottom_reservation() {
        let block = sidebar_block_with_sidecar(20, 0, None, &[]).expect("mascot fits");
        assert_eq!(block.rows().len(), 3);
        assert_eq!(block.reserved_rows(), 4);
        assert!(plain(block.rows()).contains("(o.o)?"));
    }

    #[test]
    fn speech_uses_a_tailed_bubble_above_the_mascot() {
        let speech = MascotSpeech::new(["ready".to_owned()]).expect("speech");
        let block = sidebar_block_with_sidecar(20, 0, Some(&speech), &[]).expect("mascot fits");
        let text = plain(block.rows());
        assert!(text.contains("╭───────╮"));
        assert!(text.contains("│ ready │"));
        assert!(text.contains("╰──┬────╯"));
        assert!(text.contains("(o.o)?"));
        assert_eq!(block.reserved_rows(), block.rows().len() + 1);
    }

    #[test]
    fn speech_wraps_cjk_and_removes_input_ansi_before_painting() {
        let speech = MascotSpeech::new(["\u{1b}[31mあいうえお".to_owned()]).expect("speech");
        let block = sidebar_block_with_sidecar(11, 0, Some(&speech), &[]).expect("mascot fits");
        assert!(plain(block.rows()).contains("あい"));
        assert!(block.rows().iter().all(|row| display_width(row) == 11));
        assert!(block.rows().iter().all(|row| row.ends_with("\u{1b}[0m")));
    }

    #[test]
    fn empty_speech_and_too_narrow_mascot_are_safely_omitted() {
        assert!(MascotSpeech::new([String::new()]).is_none());
        assert!(sidebar_block_with_sidecar(7, 0, None, &[]).is_none());
    }

    #[test]
    fn mascot_animation_keeps_its_footprint_while_twitching_and_blinking() {
        let twitch = sidebar_block_with_sidecar(20, 5, None, &[]).expect("mascot fits");
        let blink = sidebar_block_with_sidecar(20, 4, None, &[]).expect("mascot fits");
        assert!(plain(twitch.rows()).contains("(\\(/"));
        assert!(plain(blink.rows()).contains("(-.-)?"));
        assert_eq!(twitch.reserved_rows(), blink.reserved_rows());
    }

    #[test]
    fn sidecar_is_aligned_with_the_usagi_feet() {
        let sidecar = ["CPU 7% peak RSS 3.3GiB".to_owned()];
        let block = sidebar_block_with_sidecar(40, 0, None, &sidecar).expect("mascot fits");
        assert!(block.rows()[2].contains("CPU 7% peak RSS 3.3GiB"));
        assert!(!block.rows()[0].contains("CPU 7%"));
    }

    /// The rabbit narrows toward its ears, so a second status line must not start
    /// two columns to the left of the first. Padding each row to the mascot's own
    /// width aligns them without moving the single-line placement.
    #[test]
    fn stacked_sidecar_lines_start_in_the_same_column_and_keep_the_footprint() {
        let one = sidebar_block_with_sidecar(40, 0, None, &["feet".to_owned()]).expect("fits");
        let two = sidebar_block_with_sidecar(40, 0, None, &["face".to_owned(), "feet".to_owned()])
            .expect("fits");

        // The sidecar rides the rabbit's own rows, so the reserved footprint is
        // unchanged and the bottom row is byte-for-byte what one line drew.
        assert_eq!(one.reserved_rows(), two.reserved_rows());
        assert_eq!(one.rows()[2], two.rows()[2]);
        // Both rows carry the same style prefix, so equal byte offsets are equal
        // columns.
        assert_eq!(two.rows()[1].find("face"), two.rows()[2].find("feet"));
    }
}
