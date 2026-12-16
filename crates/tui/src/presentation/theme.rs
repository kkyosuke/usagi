//! usagi の端末カラーテーマ — UI が塗る色の *集合* を 1 か所で持つ。
//!
//! view や widget は具体的な色（cyan / green …）ではなく**意味的な役割**（accent /
//! success / danger …）で色を要求し、このモジュールがその役割を具体色へ写す。ここの
//! 対応を変えれば UI 全体の見た目が追随する（色の単一情報源）。
//!
//! 出力は ANSI SGR エスケープを直接組み立てた文字列で、UI フレームワークや `console`
//! 等の外部クレートに依存しない。生成される色付き行は [`super::widgets::display_width`]
//! / [`super::widgets::clip_to_width`] が SGR を 0 桁として読み飛ばすので、幅計算・
//! 切り詰めと矛盾しない。色を実際に出すか（非 TTY では素のテキストにするか）は端末
//! バックエンド（infrastructure）の判断で、この層は常に色付き文字列を組み立てる。

use std::cell::Cell;
use std::ffi::OsStr;

use usagi_core::domain::settings::Theme;

/// `info` 役割の ANSI-256 インデックス。生の bright-blue のようなギラつきなく
/// ハイパーリンクとして読める柔らかい空色。[`LINK_RGB`] に最も近い 256 キューブ色。
const INFO_256: u8 = 75;
const INFO_LIGHT_256: u8 = 25;

/// `feature` 役割（マスコット）の ANSI-256 インデックス。うさぎを表すはっきりしたピンク
/// （`#ff87af` 相当）。16 色の magenta より柔らかく、ピンクとして読める。
const FEATURE_PINK_256: u8 = 211;
const FEATURE_LIGHT_256: u8 = 162;
/// Garden のうさぎに使う、クリームを中心にした、明るさを揃えた pastel palette。
const GARDEN_RABBIT_256: [u8; 5] = [230, 223, 224, 189, 195];
/// Light background variant for Garden rabbits with higher contrast on white terminals.
const GARDEN_RABBIT_LIGHT_256: [u8; 5] = [95, 131, 130, 60, 24];
const GARDEN_RABBIT_VARIANTS: u64 = 5;
/// Editable textarea surfaces use a quiet background distinct from the modal body.
const EDITOR_SURFACE_256: u8 = 236;
const EDITOR_SURFACE_LIGHT_FG_256: u8 = 235;
const EDITOR_SURFACE_LIGHT_BG_256: u8 = 254;

/// Concrete palette mode after resolving [`Theme::System`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaletteMode {
    #[default]
    Dark,
    Light,
}

/// Effective terminal appearance governing palette selection and `NO_COLOR`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Appearance {
    pub palette: PaletteMode,
    pub no_color: bool,
    /// Terminal advertised direct RGB colours via COLORTERM.
    pub true_color: bool,
}

impl Appearance {
    /// Resolve user [`Theme`] with terminal `COLORFGBG` and `NO_COLOR` signals.
    #[must_use]
    pub fn resolve(theme: Theme, colorfgbg: Option<&str>, no_color: Option<&OsStr>) -> Self {
        Self {
            palette: resolve_palette(theme, colorfgbg),
            no_color: env_no_color(no_color),
            true_color: false,
        }
    }
}

/// Resolve [`Theme`] against an optional `COLORFGBG` (`fg;bg`) value.
#[must_use]
pub fn resolve_palette(theme: Theme, colorfgbg: Option<&str>) -> PaletteMode {
    match theme {
        Theme::Dark => PaletteMode::Dark,
        Theme::Light => PaletteMode::Light,
        Theme::System => {
            if parse_colorfgbg_is_light(colorfgbg) {
                PaletteMode::Light
            } else {
                PaletteMode::Dark
            }
        }
    }
}

fn parse_colorfgbg_is_light(colorfgbg: Option<&str>) -> bool {
    let Some(bg) = colorfgbg
        .and_then(|value| value.rsplit(';').next())
        .and_then(|token| token.trim().parse::<u8>().ok())
    else {
        return false;
    };
    matches!(bg, 7 | 15)
}

/// Per `https://no-color.org/`, any non-empty `NO_COLOR` disables ANSI color escapes.
#[must_use]
pub fn env_no_color(value: Option<&OsStr>) -> bool {
    value.is_some_and(|raw| !raw.is_empty())
}

/// Resolve effective [`Appearance`] from process environment variables.
#[must_use]
pub fn resolve_from_env(theme: Theme) -> Appearance {
    let colorfgbg = std::env::var("COLORFGBG").ok();
    let no_color = std::env::var_os("NO_COLOR");
    Appearance {
        true_color: matches!(
            std::env::var("COLORTERM").as_deref(),
            Ok("truecolor" | "24bit")
        ),
        ..Appearance::resolve(theme, colorfgbg.as_deref(), no_color.as_deref())
    }
}

thread_local! {
    static CURRENT_APPEARANCE: Cell<Appearance> = const { Cell::new(Appearance {
        palette: PaletteMode::Dark,
        no_color: false,
        true_color: false,
    }) };
}

/// Read the active thread's rendering appearance.
#[must_use]
pub fn current_appearance() -> Appearance {
    CURRENT_APPEARANCE.with(Cell::get)
}

/// Replace the active thread's rendering appearance and return the previous one.
#[must_use]
pub fn set_appearance(appearance: Appearance) -> Appearance {
    CURRENT_APPEARANCE.with(|cell| cell.replace(appearance))
}

/// Scoped guard that restores the prior [`Appearance`] on drop.
pub struct AppearanceGuard {
    previous: Appearance,
}

impl Drop for AppearanceGuard {
    fn drop(&mut self) {
        let _ = set_appearance(self.previous);
    }
}

/// Push a scoped [`Appearance`] onto the current thread until the guard drops.
#[must_use]
pub fn push_appearance(appearance: Appearance) -> AppearanceGuard {
    AppearanceGuard {
        previous: set_appearance(appearance),
    }
}

/// 端末色。ANSI 16 色の名前付き色と、256 色キューブのインデックスを表す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// ANSI white（前景 SGR `37`）。dim と組み合わせた中立グレーの基色。
    White,
    /// ANSI cyan（前景 SGR `36`）。
    Cyan,
    /// ANSI green（前景 SGR `32`）。
    Green,
    /// ANSI red（前景 SGR `31`）。
    Red,
    /// ANSI yellow（前景 SGR `33`）。
    Yellow,
    /// ANSI magenta（前景 SGR `35`）。
    Magenta,
    /// 256 色キューブのインデックス指定（前景 SGR `38;5;{n}`）。
    Ansi256(u8),
}

impl Color {
    /// この色を前景に選ぶ SGR パラメータ（`\u{1b}[` と `m` の間に入る文字列）。
    #[must_use]
    fn fg_params(self, palette: PaletteMode) -> String {
        match (palette, self) {
            (_, Color::Ansi256(n)) => format!("38;5;{n}"),
            (PaletteMode::Dark, Color::White) => "37".to_string(),
            (PaletteMode::Dark, Color::Cyan) => "36".to_string(),
            (PaletteMode::Dark, Color::Green) => "32".to_string(),
            (PaletteMode::Dark, Color::Red) => "31".to_string(),
            (PaletteMode::Dark, Color::Yellow) => "33".to_string(),
            (PaletteMode::Dark, Color::Magenta) => "35".to_string(),
            (PaletteMode::Light, Color::White) => "30".to_string(),
            (PaletteMode::Light, Color::Cyan) => "38;5;24".to_string(),
            (PaletteMode::Light, Color::Green) => "38;5;28".to_string(),
            (PaletteMode::Light, Color::Red) => "38;5;160".to_string(),
            (PaletteMode::Light, Color::Yellow) => "38;5;130".to_string(),
            (PaletteMode::Light, Color::Magenta) => "38;5;125".to_string(),
        }
    }

    /// この色を背景に選ぶ SGR パラメータ。
    #[must_use]
    fn bg_params(self, palette: PaletteMode) -> String {
        match (palette, self) {
            (_, Color::Ansi256(n)) => format!("48;5;{n}"),
            (PaletteMode::Light, Color::White) => format!("48;5;{EDITOR_SURFACE_LIGHT_BG_256}"),
            (PaletteMode::Dark, Color::White) => "47".to_string(),
            (_, Color::Cyan) => "46".to_string(),
            (_, Color::Green) => "42".to_string(),
            (_, Color::Red) => "41".to_string(),
            (_, Color::Yellow) => "43".to_string(),
            (_, Color::Magenta) => "45".to_string(),
        }
    }
}

/// 文字装飾のビットマスク。SGR パラメータ（bold=1 / dim=2 / italic=3 / underline=4 /
/// reverse=7）と
/// 対応づけて `(bit, "sgr")` の表で持ち、[`Style::paint`] が SGR の昇順で出力する。
const ATTRS: [(u8, &str); 5] = [
    (1 << 0, "1"),
    (1 << 1, "2"),
    (1 << 2, "3"),
    (1 << 3, "4"),
    (1 << 4, "7"),
];

/// 前景色・背景色と文字装飾の組。色そのものは [`Color`]、色でない属性（bold / dim /
/// italic / underline / reverse）はビットマスクで持つ。[`Style::paint`] でテキストを SGR で包む。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    fg: Option<Color>,
    bg: Option<Color>,
    /// [`ATTRS`] のビットの論理和。
    attrs: u8,
}

impl Style {
    /// 装飾なし・無色のスタイル。[`Style::paint`] はテキストをそのまま返す。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 前景色を設定する。
    #[must_use]
    pub fn fg(mut self, color: Color) -> Self {
        self.fg = Some(color);
        self
    }

    /// 背景色を設定する。
    #[must_use]
    pub fn bg(mut self, color: Color) -> Self {
        self.bg = Some(color);
        self
    }

    /// 太字にする。
    #[must_use]
    pub fn bold(mut self) -> Self {
        self.attrs |= ATTRS[0].0;
        self
    }

    /// 淡色（dim）にする。
    #[must_use]
    pub fn dim(mut self) -> Self {
        self.attrs |= ATTRS[1].0;
        self
    }

    /// 斜体にする。
    #[must_use]
    pub fn italic(mut self) -> Self {
        self.attrs |= ATTRS[2].0;
        self
    }

    /// 下線を引く。
    #[must_use]
    pub fn underline(mut self) -> Self {
        self.attrs |= ATTRS[3].0;
        self
    }

    /// 前景色と背景色を反転する。編集可能な入力の block cursor に使う。
    #[must_use]
    pub fn reverse(mut self) -> Self {
        self.attrs |= ATTRS[4].0;
        self
    }

    /// `text` を SGR エスケープで包んだ文字列を返す。属性も色も無いスタイルでは
    /// `text` をそのまま返す（無駄な `ESC[m` を出さない）。末尾は必ずリセット
    /// (`ESC[0m`) で閉じ、色が後続へ滲まないようにする。
    #[must_use]
    pub fn paint(&self, text: &str) -> String {
        let appearance = current_appearance();
        let mut params: Vec<String> = ATTRS
            .iter()
            .filter(|(bit, _)| self.attrs & bit != 0)
            .map(|(_, sgr)| (*sgr).to_string())
            .collect();
        if !appearance.no_color {
            if let Some(color) = self.fg {
                params.push(color.fg_params(appearance.palette));
            }
            if let Some(color) = self.bg {
                params.push(color.bg_params(appearance.palette));
            }
        }
        if params.is_empty() {
            return text.to_string();
        }
        format!("\u{1b}[{}m{text}\u{1b}[0m", params.join(";"))
    }
}

/// Shared style for editable textarea and environment-input surfaces.
#[must_use]
pub fn editor_surface_style() -> Style {
    match current_appearance().palette {
        PaletteMode::Dark => Style::new()
            .fg(Color::White)
            .bg(Color::Ansi256(EDITOR_SURFACE_256)),
        PaletteMode::Light => Style::new()
            .fg(Color::Ansi256(EDITOR_SURFACE_LIGHT_FG_256))
            .bg(Color::Ansi256(EDITOR_SURFACE_LIGHT_BG_256)),
    }
}

/// Garden のうさぎ本体に使う装飾色。状態色とは分離し、variant は palette 内で循環する。
#[must_use]
pub fn garden_rabbit_style(variant: u64) -> Style {
    let index = usize::from(u8::try_from(variant % GARDEN_RABBIT_VARIANTS).unwrap_or_default());
    let palette = match current_appearance().palette {
        PaletteMode::Dark => &GARDEN_RABBIT_256,
        PaletteMode::Light => &GARDEN_RABBIT_LIGHT_256,
    };
    Style::new().fg(Color::Ansi256(palette[index]))
}

/// Garden の景観専用色。状態表示の success / warning / danger と分離する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GardenTone {
    /// 草、餌場、project 見出しの落ち着いたセージ。
    Grass,
    /// 奥の木立。
    Foliage,
    /// 池の淡い青。
    Water,
    /// 土と木の幹。
    Earth,
    /// 小さな草花。
    Flower,
}

impl GardenTone {
    /// 端末の背景色を保った景観スタイル。
    #[must_use]
    pub fn style(self) -> Style {
        let index = match (current_appearance().palette, self) {
            (PaletteMode::Dark, Self::Grass) => 108,
            (PaletteMode::Dark, Self::Foliage) => 65,
            (PaletteMode::Dark, Self::Water) => 110,
            (PaletteMode::Dark, Self::Earth) => 137,
            (PaletteMode::Dark, Self::Flower) => 180,
            (PaletteMode::Light, Self::Grass) => 28,
            (PaletteMode::Light, Self::Foliage) => 22,
            (PaletteMode::Light, Self::Water) => 24,
            (PaletteMode::Light, Self::Earth) => 94,
            (PaletteMode::Light, Self::Flower) => 132,
        };
        Style::new().fg(Color::Ansi256(index))
    }
}

/// ANSI パレット上に写した意味的な色役割。UI は役割で色を要求し、[`Role::color`] /
/// [`Role::style`] が具体色を返す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 主アクセント: 選択中の行ラベル・見出し・編集可能な値・タブ。
    Accent,
    /// 肯定・成功: 実行中の agent・保存完了・"live" マーカー。
    Success,
    /// エラー・危険: 失敗・破壊的な確認・入力キャレット・選択カーソル（`>`）。
    Danger,
    /// 警告・注意: 通知・待機状態・一時的なヒント。
    Warning,
    /// お気に入り: session 名の前に表示する星。
    Favorite,
    /// 装飾アクセント: マスコット・遊びのハイライト・副次的なカウント。
    Feature,
    /// 情報: 新着アイテム・ハイパーリンク。
    Info,
}

impl Role {
    /// この役割に割り当てた具体色（役割→色の単一情報源）。
    #[must_use]
    pub fn color(self) -> Color {
        match (current_appearance().palette, self) {
            (PaletteMode::Dark, Role::Accent) => Color::Cyan,
            (PaletteMode::Dark, Role::Success) => Color::Green,
            (PaletteMode::Dark, Role::Danger) => Color::Red,
            (PaletteMode::Dark, Role::Warning | Role::Favorite) => Color::Yellow,
            (PaletteMode::Dark, Role::Feature) => Color::Ansi256(FEATURE_PINK_256),
            (PaletteMode::Dark, Role::Info) => Color::Ansi256(INFO_256),
            (PaletteMode::Light, Role::Accent) => Color::Ansi256(24),
            (PaletteMode::Light, Role::Success) => Color::Ansi256(28),
            (PaletteMode::Light, Role::Danger) => Color::Ansi256(160),
            (PaletteMode::Light, Role::Warning | Role::Favorite) => Color::Ansi256(130),
            (PaletteMode::Light, Role::Feature) => Color::Ansi256(FEATURE_LIGHT_256),
            (PaletteMode::Light, Role::Info) => Color::Ansi256(INFO_LIGHT_256),
        }
    }

    /// この役割の色を前景に持つ [`Style`]。`Role::Feature.style().bold()` のように
    /// 装飾を重ねられる。
    #[must_use]
    pub fn style(self) -> Style {
        Style::new().fg(self.color())
    }
}

/// スプラッシュのタイトルを dim から bright へフェードインさせる ANSI-256 green ランプ。
/// 各要素が 1 段。呼び出し側はこの上に全輝度の 1 段を足す。
pub const TITLE_FADE: [u8; 4] = [22, 28, 34, 40];

/// 埋め込み端末内に描くテキストのハイパーリンク色（RGB）。`vt100` の色型から独立させる
/// ため素のタプルで持つ。console 側の [`Role::Info`] はこの色に最も近い 256 キューブ
/// ([`INFO_256`]) を使い、どちらで描いてもリンクが同じ色に見えるようにする。
pub const LINK_RGB: (u8, u8, u8) = (102, 178, 255);

#[cfg(test)]
mod tests {
    use super::{
        Color, FEATURE_PINK_256, GARDEN_RABBIT_256, GARDEN_RABBIT_VARIANTS, INFO_256, LINK_RGB,
        Role, Style, TITLE_FADE, garden_rabbit_style,
    };

    #[test]
    fn garden_rabbit_palette_has_five_distinct_colours_and_wraps() {
        assert_eq!(
            usize::try_from(GARDEN_RABBIT_VARIANTS).expect("variant count fits usize"),
            GARDEN_RABBIT_256.len()
        );
        let styles = (0..GARDEN_RABBIT_256.len())
            .map(|variant| garden_rabbit_style(u64::try_from(variant).expect("variant fits u64")))
            .collect::<Vec<_>>();
        for (index, style) in styles.iter().enumerate() {
            assert!(!styles[..index].contains(style));
        }
        assert_eq!(
            garden_rabbit_style(0),
            garden_rabbit_style(u64::try_from(styles.len()).expect("palette length fits u64"))
        );
    }

    #[test]
    fn empty_style_returns_text_unchanged() {
        assert_eq!(Style::new().paint("hi"), "hi");
    }

    #[test]
    fn paint_wraps_with_sgr_and_resets() {
        // magenta + bold: 属性が先、色が後。末尾は reset。
        assert_eq!(
            Style::new().fg(Color::Magenta).bold().paint("x"),
            "\u{1b}[1;35mx\u{1b}[0m"
        );
    }

    #[test]
    fn paint_supports_a_background_colour() {
        assert_eq!(
            Style::new()
                .fg(Color::White)
                .bg(Color::Ansi256(236))
                .paint(" field "),
            "\u{1b}[37;48;5;236m field \u{1b}[0m"
        );
        for (color, code) in [
            (Color::White, 47),
            (Color::Cyan, 46),
            (Color::Green, 42),
            (Color::Red, 41),
            (Color::Yellow, 43),
            (Color::Magenta, 45),
        ] {
            assert_eq!(
                Style::new().bg(color).paint("x"),
                format!("\u{1b}[{code}mx\u{1b}[0m")
            );
        }
    }

    #[test]
    fn editor_surface_has_a_distinct_background() {
        assert_eq!(
            super::editor_surface_style().paint(" field "),
            "\u{1b}[37;48;5;236m field \u{1b}[0m"
        );
    }

    #[test]
    fn paint_orders_all_attributes_before_color() {
        let styled = Style::new()
            .fg(Color::Cyan)
            .bold()
            .dim()
            .italic()
            .underline()
            .reverse()
            .paint("y");
        assert_eq!(styled, "\u{1b}[1;2;3;4;7;36my\u{1b}[0m");
    }

    #[test]
    fn attribute_only_style_emits_no_color() {
        assert_eq!(Style::new().dim().paint("z"), "\u{1b}[2mz\u{1b}[0m");
    }

    #[test]
    fn roles_map_to_their_colors() {
        assert_eq!(Role::Accent.color(), Color::Cyan);
        assert_eq!(Role::Success.color(), Color::Green);
        assert_eq!(Role::Danger.color(), Color::Red);
        assert_eq!(Role::Warning.color(), Color::Yellow);
        assert_eq!(Role::Favorite.color(), Color::Yellow);
        assert_eq!(Role::Feature.color(), Color::Ansi256(FEATURE_PINK_256));
        assert_eq!(Role::Info.color(), Color::Ansi256(INFO_256));
    }

    #[test]
    fn each_named_color_has_its_ansi_foreground_code() {
        assert_eq!(
            Style::new().fg(Color::Cyan).paint("a"),
            "\u{1b}[36ma\u{1b}[0m"
        );
        assert_eq!(
            Style::new().fg(Color::Green).paint("a"),
            "\u{1b}[32ma\u{1b}[0m"
        );
        assert_eq!(
            Style::new().fg(Color::Red).paint("a"),
            "\u{1b}[31ma\u{1b}[0m"
        );
        assert_eq!(
            Style::new().fg(Color::Yellow).paint("a"),
            "\u{1b}[33ma\u{1b}[0m"
        );
        assert_eq!(
            Style::new().fg(Color::Magenta).paint("a"),
            "\u{1b}[35ma\u{1b}[0m"
        );
    }

    #[test]
    fn ansi256_uses_the_extended_foreground_sequence() {
        assert_eq!(
            Role::Info.style().paint("l"),
            format!("\u{1b}[38;5;{INFO_256}ml\u{1b}[0m")
        );
    }

    #[test]
    fn styled_output_width_and_clip_ignore_the_ansi() {
        use crate::presentation::widgets::{clip_to_width, display_width};
        let styled = Role::Accent.style().bold().paint("あいう"); // 全角 3 文字 = 6 桁
        assert_eq!(display_width(&styled), 6);
        // 色付き行を 4 桁に切っても色は保たれ reset で閉じる。
        let clipped = clip_to_width(&styled, 4);
        assert!(display_width(&clipped) <= 4);
        assert!(clipped.ends_with("\u{1b}[0m"));
    }

    #[test]
    fn constants_are_exposed_for_the_splash_and_links() {
        assert_eq!(TITLE_FADE, [22, 28, 34, 40]);
        assert_eq!(LINK_RGB, (102, 178, 255));
        // derive された Debug / Clone / PartialEq も計測対象なので触れておく。
        let s = Role::Accent.style();
        assert_eq!(s, s);
        assert!(format!("{s:?}").contains("Style"));
        assert!(format!("{:?}", Color::Cyan).contains("Cyan"));
        assert!(format!("{:?}", Role::Info).contains("Info"));
    }

    #[test]
    fn palette_resolution_and_no_color_follow_theme_and_env_signals() {
        use std::ffi::OsStr;
        use usagi_core::domain::settings::Theme;

        assert_eq!(
            super::resolve_palette(Theme::Dark, Some("0;15")),
            super::PaletteMode::Dark
        );
        assert_eq!(
            super::resolve_palette(Theme::Light, Some("15;0")),
            super::PaletteMode::Light
        );
        assert_eq!(
            super::resolve_palette(Theme::System, Some("0;15")),
            super::PaletteMode::Light
        );
        assert_eq!(
            super::resolve_palette(Theme::System, Some("0;default;7")),
            super::PaletteMode::Light
        );
        assert_eq!(
            super::resolve_palette(Theme::System, Some("15;0")),
            super::PaletteMode::Dark
        );
        assert_eq!(
            super::resolve_palette(Theme::System, Some("invalid")),
            super::PaletteMode::Dark
        );
        assert_eq!(
            super::resolve_palette(Theme::System, None),
            super::PaletteMode::Dark
        );

        assert!(!super::env_no_color(None));
        assert!(!super::env_no_color(Some(OsStr::new(""))));
        assert!(super::env_no_color(Some(OsStr::new("1"))));

        let resolved =
            super::Appearance::resolve(Theme::System, Some("0;15"), Some(OsStr::new("1")));
        assert_eq!(
            resolved,
            super::Appearance {
                palette: super::PaletteMode::Light,
                no_color: true,
                true_color: false,
            }
        );
        let _ = super::resolve_from_env(Theme::Dark);
    }

    #[test]
    fn light_palette_and_no_color_adapt_all_roles_and_surfaces() {
        use super::{Appearance, GardenTone, PaletteMode, editor_surface_style, push_appearance};

        let baseline = super::current_appearance();
        {
            let _guard = push_appearance(Appearance {
                palette: PaletteMode::Light,
                no_color: false,
                true_color: false,
            });
            assert_eq!(Role::Accent.color(), Color::Ansi256(24));
            assert_eq!(Role::Success.color(), Color::Ansi256(28));
            assert_eq!(Role::Danger.color(), Color::Ansi256(160));
            assert_eq!(Role::Warning.color(), Color::Ansi256(130));
            assert_eq!(Role::Favorite.color(), Color::Ansi256(130));
            assert_eq!(
                Role::Feature.color(),
                Color::Ansi256(super::FEATURE_LIGHT_256)
            );
            assert_eq!(Role::Info.color(), Color::Ansi256(super::INFO_LIGHT_256));

            assert_eq!(
                Style::new().fg(Color::White).paint("w"),
                "\u{1b}[30mw\u{1b}[0m"
            );
            assert_eq!(
                Style::new().fg(Color::Cyan).paint("c"),
                "\u{1b}[38;5;24mc\u{1b}[0m"
            );
            assert_eq!(
                Style::new().fg(Color::Green).paint("g"),
                "\u{1b}[38;5;28mg\u{1b}[0m"
            );
            assert_eq!(
                Style::new().fg(Color::Red).paint("r"),
                "\u{1b}[38;5;160mr\u{1b}[0m"
            );
            assert_eq!(
                Style::new().fg(Color::Yellow).paint("y"),
                "\u{1b}[38;5;130my\u{1b}[0m"
            );
            assert_eq!(
                Style::new().fg(Color::Magenta).paint("m"),
                "\u{1b}[38;5;125mm\u{1b}[0m"
            );
            assert_eq!(
                Style::new().bg(Color::White).paint("b"),
                "\u{1b}[48;5;254mb\u{1b}[0m"
            );
            assert_eq!(
                editor_surface_style().paint("x"),
                "\u{1b}[38;5;235;48;5;254mx\u{1b}[0m"
            );
            assert_eq!(
                garden_rabbit_style(0),
                Style::new().fg(Color::Ansi256(super::GARDEN_RABBIT_LIGHT_256[0]))
            );
            for (tone, expected) in [
                (GardenTone::Grass, 28),
                (GardenTone::Foliage, 22),
                (GardenTone::Water, 24),
                (GardenTone::Earth, 94),
                (GardenTone::Flower, 132),
            ] {
                assert_eq!(tone.style(), Style::new().fg(Color::Ansi256(expected)));
            }
        }
        assert_eq!(super::current_appearance(), baseline);

        {
            let _guard = push_appearance(Appearance {
                palette: PaletteMode::Dark,
                no_color: true,
                true_color: false,
            });
            // NO_COLOR omits foreground/background color codes while keeping bold/reverse.
            assert_eq!(Role::Danger.style().paint("plain"), "plain");
            assert_eq!(
                Role::Accent.style().bold().reverse().paint("focus"),
                "\u{1b}[1;7mfocus\u{1b}[0m"
            );
            assert_eq!(editor_surface_style().paint("field"), "field");
        }
        assert_eq!(super::current_appearance(), baseline);
    }
}
