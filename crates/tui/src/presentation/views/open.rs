//! Open 画面（登録済み workspace を開く）。
//!
//! welcome の Open から開く画面。usagi に登録済みの workspace を一覧で並べ、選んで開く。
//! 各 row は workspace 名に続けて session 数と最終更新の相対時刻を
//! 2 行で出し、リストの下に選択中の絶対パスを添える。
//! 状態（[`Open`]）は端末 IO を持たない純粋な値で、[`render`] が 1 フレーム分の行
//! （ANSI 付き `Vec<String>`）に変換する。マスコット・タイトル・フッタの配置は共通の
//! [`mascot_screen`] レイアウトに任せ、この view はボディ（一覧＋選択パス）だけを組む。
//!
//! 表示する workspace は永続化ストア（[`usagi_core::infrastructure::store::workspace`]）が
//! 持つが、その読み出しは実 IO なので合成ルートが行い、この層は受け取った一覧を描くだけである。
//! `now` は相対時刻に使うので呼び出し側が渡す（この層は実時計を読まない）。

use std::collections::HashSet;

use chrono::{DateTime, Utc};

use usagi_core::domain::recent::Recent;
use usagi_core::domain::workspace::{Workspace, WorkspaceOverview};

use crate::presentation::layouts::mascot_screen;
use crate::presentation::theme::{Role, Style};
use crate::presentation::widgets::{self, TextInput, modal::ConfirmationModal};

/// 画面上部に置くタイトル。
const TITLE: &str = "Open / add projects";
/// 最下行に固定するキー操作ヒント。
const FOOTER: &str =
    "↑↓ select / Tab view / Space mark / Enter open / Ctrl-X unregister / Esc back";
fn history_lines(width: usize, open: &Open, budget: usize) -> Vec<String> {
    let left_pad = " ".repeat(widgets::centered_padding(width, BLOCK_WIDTH));
    let indent = |line: &str| {
        format!(
            "{left_pad}{}",
            widgets::clip_to_width(line, BLOCK_WIDTH.min(width))
        )
    };
    let mut lines = Vec::new();
    let history = open.filtered_history();
    if history.is_empty() {
        lines.push(indent("No recent projects match."));
    }
    let (start, capacity) = viewport(history.len(), open.selected_index, budget);
    if let Some(above) = overflow_line("↑", start) {
        lines.push(indent(&above));
    }
    for (index, recent) in history.iter().enumerate().skip(start).take(capacity) {
        let name = format!(
            "{} {}",
            if index == open.selected_index {
                ">"
            } else {
                " "
            },
            history_name(recent)
        );
        let style = if index == open.selected_index {
            Role::Accent.style().bold()
        } else {
            Style::new()
        };
        lines.push(indent(&style.paint(&name)));
        lines.push(indent(
            &Style::new()
                .dim()
                .paint(&format!("    {} projects", history_paths(recent).len())),
        ));
    }
    if let Some(below) = overflow_line("↓", history.len().saturating_sub(start + capacity)) {
        lines.push(indent(&below));
    }
    lines
}

/// 一覧ブロック全体の表示幅。各行をこの幅の列に収めて桁を揃え、端末に中央寄せする。
const BLOCK_WIDTH: usize = 56;
/// workspace 名に割り当てる固定表示幅（溢れは省略記号で切る）。
const NAME_WIDTH: usize = 42;
/// 一覧ブロックの見出し（`Workspaces`・モード行・空行・Filter 行・空行）が占める行数。
const LIST_HEADER_LINES: usize = 5;
/// 一覧の下に置く「空行＋選択中の絶対パス」が占める行数。
const SELECTED_PATH_LINES: usize = 2;
/// 1 件の workspace が占める行数（名前行＋状態行）。
const ROWS_PER_WORKSPACE: usize = 2;

/// The same choices are available before opening the first project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenView {
    Projects,
    Recent,
    Directory,
}

/// Open 画面の状態。登録済み workspace の一覧と選択位置を持つ。端末 IO は持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    workspaces: Vec<WorkspaceOverview>,
    history: Vec<Recent>,
    missing_paths: HashSet<std::path::PathBuf>,
    view: OpenView,
    directory: TextInput,
    selected_index: usize,
    filter: TextInput,
    unite: bool,
    unite_paths: HashSet<std::path::PathBuf>,
    cleanup_confirming: bool,
    cleanup_confirmation: ConfirmationModal,
    unregistering_path: Option<std::path::PathBuf>,
    unregister_confirmation: ConfirmationModal,
    notice: Option<String>,
}

impl Open {
    /// workspace 一覧から、session などの集計値なしのメニューを組む。
    ///
    /// 本番の合成は集計済み overview を持つ [`Open::with_overviews`] を通るので、この入口は
    /// 集計値に関心が無いテストと、生の registry 値しか持たない呼び出し側のための便宜である。
    #[must_use]
    pub fn new(workspaces: Vec<Workspace>) -> Self {
        Self::with_overviews(
            workspaces
                .into_iter()
                .map(|workspace| WorkspaceOverview::new(workspace, 0, 0))
                .collect(),
        )
    }

    /// 集計済み overview から名前順のメニューを組む。
    #[must_use]
    pub fn with_overviews(mut workspaces: Vec<WorkspaceOverview>) -> Self {
        workspaces.sort_by(|left, right| {
            let recency = right.workspace.updated_at.cmp(&left.workspace.updated_at);
            if recency != std::cmp::Ordering::Equal {
                return recency;
            }
            let folded = left
                .workspace
                .name
                .to_lowercase()
                .cmp(&right.workspace.name.to_lowercase());
            if folded == std::cmp::Ordering::Equal {
                left.workspace.name.cmp(&right.workspace.name)
            } else {
                folded
            }
        });
        Self {
            workspaces,
            history: Vec::new(),
            missing_paths: HashSet::new(),
            view: OpenView::Projects,
            directory: TextInput::new(),
            selected_index: 0,
            filter: TextInput::new(),
            unite: false,
            unite_paths: HashSet::new(),
            cleanup_confirming: false,
            cleanup_confirmation: ConfirmationModal::new(),
            unregistering_path: None,
            unregister_confirmation: ConfirmationModal::new(),
            notice: None,
        }
    }

    pub(crate) fn with_missing_paths(mut self, paths: HashSet<std::path::PathBuf>) -> Self {
        self.missing_paths = paths;
        self
    }

    pub(crate) fn selected_missing(&self) -> Option<&std::path::Path> {
        if self.view != OpenView::Projects {
            return None;
        }
        self.selected()
            .map(|w| w.path.as_path())
            .filter(|p| self.missing_paths.contains(*p))
    }

    #[must_use]
    pub fn with_history(mut self, history: Vec<Recent>) -> Self {
        self.history = history;
        self
    }

    #[must_use]
    pub const fn view(&self) -> OpenView {
        self.view
    }

    pub fn cycle_view(&mut self) {
        self.view = match self.view {
            OpenView::Projects => OpenView::Recent,
            OpenView::Recent => OpenView::Directory,
            OpenView::Directory => OpenView::Projects,
        };
        self.selected_index = 0;
        self.notice = None;
    }

    fn input(&self) -> &TextInput {
        if self.view == OpenView::Directory {
            &self.directory
        } else {
            &self.filter
        }
    }
    fn input_mut(&mut self) -> &mut TextInput {
        if self.view == OpenView::Directory {
            &mut self.directory
        } else {
            &mut self.filter
        }
    }

    fn filtered_history(&self) -> Vec<&Recent> {
        let filter = self.filter.value().to_lowercase();
        self.history
            .iter()
            .filter(|recent| {
                !history_paths(recent).is_empty()
                    && history_name(recent).to_lowercase().contains(&filter)
            })
            .collect()
    }

    fn visible_len(&self) -> usize {
        match self.view {
            OpenView::Projects => self.filtered().len(),
            OpenView::Recent => self.filtered_history().len(),
            OpenView::Directory => 0,
        }
    }

    #[must_use]
    pub fn chosen_paths(&self) -> Vec<std::path::PathBuf> {
        match self.view {
            OpenView::Directory => {
                let path = self.directory.value().trim();
                if path.is_empty() {
                    Vec::new()
                } else {
                    vec![path.into()]
                }
            }
            OpenView::Recent => self
                .filtered_history()
                .get(self.selected_index)
                .map_or_else(Vec::new, |recent| history_paths(recent)),
            OpenView::Projects => {
                let marked = self.unite_paths();
                if marked.is_empty() {
                    self.selected().map_or_default(|w| vec![w.path.clone()])
                } else {
                    marked
                }
            }
        }
    }

    /// 一覧の workspace。
    #[must_use]
    pub fn workspaces(&self) -> Vec<Workspace> {
        self.workspaces
            .iter()
            .map(|overview| overview.workspace.clone())
            .collect()
    }

    /// 選択中の項目の添字。
    #[must_use]
    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// 一覧が空か。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.workspaces.is_empty()
    }

    /// 選択中の workspace。空のときは `None`。
    #[must_use]
    pub fn selected(&self) -> Option<&Workspace> {
        self.filtered()
            .get(self.selected_index)
            .map(|overview| &overview.workspace)
    }

    /// 常時表示する、大文字・小文字を区別しない workspace 名フィルタ。
    #[must_use]
    pub fn filter(&self) -> &str {
        self.filter.value()
    }

    /// Whether selection builds a Unite set rather than choosing one workspace.
    #[must_use]
    pub const fn is_unite(&self) -> bool {
        self.unite
    }

    /// Whether cleanup has been explicitly requested and awaits y/n confirmation.
    #[must_use]
    pub const fn cleanup_confirming(&self) -> bool {
        self.cleanup_confirming
    }

    /// Path whose registry entry awaits explicit removal confirmation.
    #[must_use]
    pub fn unregistering_path(&self) -> Option<&std::path::Path> {
        self.unregistering_path.as_deref()
    }

    /// Whether the destructive action is selected in the unregister modal.
    #[must_use]
    #[cfg(test)]
    pub const fn unregister_confirm_selected(&self) -> bool {
        self.unregister_confirmation.is_confirm_selected()
    }

    /// Shared confirmation-modal state for the pending unregister action.
    #[must_use]
    pub const fn unregister_confirmation(&self) -> ConfirmationModal {
        self.unregister_confirmation
    }

    /// 一覧の下に出す一時通知（開けなかった理由など）。
    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// 通知を差し替える。開こうとした workspace が daemon の serve 対象でないときに、
    /// この画面を保ったまま理由と復帰手順を出すために使う。
    pub fn set_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }

    /// Append one character to the filter and return selection to its first hit.
    pub fn push_filter(&mut self, ch: char) {
        self.input_mut().insert(ch);
        self.selected_index = 0;
    }

    /// Delete one filter character and return selection to its first hit.
    pub fn pop_filter(&mut self) {
        self.input_mut().backspace();
        self.selected_index = 0;
    }

    /// Move the always-active filter cursor one character left.
    pub fn filter_left(&mut self) {
        self.input_mut().move_left();
    }

    /// Move the always-active filter cursor one character right.
    pub fn filter_right(&mut self) {
        self.input_mut().move_right();
    }

    /// Move the filter caret to the start of the line (Home / Ctrl-A).
    pub fn filter_home(&mut self) {
        self.input_mut().move_home();
    }

    /// Move the filter caret to the end of the line (End / Ctrl-E).
    pub fn filter_end(&mut self) {
        self.input_mut().move_end();
    }

    /// Forward-delete at the filter caret (Delete), returning to the first hit.
    pub fn filter_delete_forward(&mut self) {
        self.input_mut().delete_forward();
        self.selected_index = 0;
    }

    /// Extend the filter selection one character left (Shift+Left).
    pub fn filter_select_left(&mut self) {
        self.input_mut().select_left();
    }

    /// Extend the filter selection one character right (Shift+Right).
    pub fn filter_select_right(&mut self) {
        self.input_mut().select_right();
    }

    /// Extend the filter selection to the start of the line (Shift+Home).
    pub fn filter_select_home(&mut self) {
        self.input_mut().select_home();
    }

    /// Extend the filter selection to the end of the line (Shift+End).
    pub fn filter_select_end(&mut self) {
        self.input_mut().select_end();
    }

    /// Add or remove the selected workspace from the Unite set.
    pub fn toggle_unite_member(&mut self) {
        if self.view != OpenView::Projects || self.selected_missing().is_some() {
            return;
        }
        self.unite = true;
        let Some(path) = self.selected().map(|workspace| workspace.path.clone()) else {
            return;
        };
        if !self.unite_paths.remove(&path) {
            self.unite_paths.insert(path);
        }
    }

    /// Return selected Unite paths in registry order.
    #[must_use]
    pub fn unite_paths(&self) -> Vec<std::path::PathBuf> {
        self.workspaces
            .iter()
            .filter(|overview| self.unite_paths.contains(&overview.workspace.path))
            .map(|overview| overview.workspace.path.clone())
            .collect()
    }

    /// Shared confirmation-modal state for the pending cleanup action.
    #[must_use]
    pub const fn cleanup_confirmation(&self) -> ConfirmationModal {
        self.cleanup_confirmation
    }

    /// Ask for an explicit cleanup confirmation (focused safely on `[ no ]`).
    pub fn request_cleanup(&mut self) {
        self.cleanup_confirming = self.view == OpenView::Projects;
        self.cleanup_confirmation.select_cancel();
    }

    /// Move the cleanup modal focus between its confirm and cancel buttons.
    pub fn toggle_cleanup_choice(&mut self) {
        self.cleanup_confirmation.toggle();
    }

    /// Resolve Enter on the cleanup modal: returns `true` only when `[ yes ]` is focused.
    pub fn confirm_cleanup(&mut self) -> bool {
        if !self.cleanup_confirmation.is_confirm_selected() {
            self.cancel_cleanup();
            return false;
        }
        true
    }

    /// Dismiss a cleanup confirmation without mutating the registry.
    pub fn cancel_cleanup(&mut self) {
        self.cleanup_confirming = false;
        self.cleanup_confirmation.select_cancel();
    }

    /// Ask for explicit confirmation before removing the selected registry entry.
    ///
    /// This records only the entry path. The caller owns the actual registry
    /// mutation, so this view can never delete the workspace directory or data.
    pub fn request_unregister(&mut self) {
        if self.view != OpenView::Projects {
            return;
        }
        self.unregistering_path = self.selected().map(|workspace| workspace.path.clone());
        self.unregister_confirmation.select_cancel();
    }

    /// Dismiss a selected-entry unregister confirmation without mutation.
    pub fn cancel_unregister(&mut self) {
        self.unregistering_path = None;
        self.unregister_confirmation.select_cancel();
    }

    /// Move the unregister modal focus between its confirm and cancel buttons.
    pub fn toggle_unregister_choice(&mut self) {
        self.unregister_confirmation.toggle();
    }

    /// Unconditionally accept a pending unregister confirmation (explicit `y`/`Y`).
    pub fn accept_unregister(&mut self) -> Option<std::path::PathBuf> {
        self.unregister_confirmation.select_cancel();
        self.unregistering_path.take()
    }

    /// Consume the path selected for confirmed registry removal (`Enter`).
    pub fn confirm_unregister(&mut self) -> Option<std::path::PathBuf> {
        if !self.unregister_confirmation.is_confirm_selected() {
            self.cancel_unregister();
            return None;
        }
        self.accept_unregister()
    }

    /// Finish a confirmed cleanup, removing the returned registry paths locally.
    pub fn remove_paths(&mut self, paths: &[std::path::PathBuf]) {
        self.workspaces
            .retain(|overview| !paths.iter().any(|path| path == &overview.workspace.path));
        self.unite_paths.retain(|path| !paths.contains(path));
        self.missing_paths.retain(|path| !paths.contains(path));
        crate::presentation::prune_recent_paths(&mut self.history, paths);
        self.cleanup_confirming = false;
        self.cleanup_confirmation.select_cancel();
        self.unregistering_path = None;
        self.unregister_confirmation.select_cancel();
        self.selected_index = 0;
    }

    fn filtered(&self) -> Vec<&WorkspaceOverview> {
        let filter = self.filter.value().to_lowercase();
        self.workspaces
            .iter()
            .filter(|overview| overview.workspace.name.to_lowercase().contains(&filter))
            .collect()
    }

    /// `workspace` と同じ path の項目に touch 後の値を反映する。
    ///
    /// Open list は名前順なので、最終利用時刻の更新で行を並べ替えない。
    pub(crate) fn record_opened(&mut self, workspace: &Workspace) {
        let selected_path = self.selected().map(|selected| selected.path.clone());
        let Some(current) = self
            .workspaces
            .iter_mut()
            .find(|current| current.workspace.path == workspace.path)
        else {
            self.workspaces
                .insert(0, WorkspaceOverview::new(workspace.clone(), 0, 0));
            return;
        };
        current.workspace = workspace.clone();
        self.selected_index = selected_path
            .and_then(|selected_path| {
                self.filtered()
                    .iter()
                    .position(|current| current.workspace.path == selected_path)
            })
            .unwrap_or_default();
    }

    /// 選択を 1 つ下へ（末尾から先頭へ回り込む）。空一覧では何もしない。移動で通知は消える。
    pub fn select_next(&mut self) {
        self.notice = None;
        let len = self.visible_len();
        if len == 0 {
            return;
        }
        self.selected_index = (self.selected_index + 1) % len;
    }

    /// 選択を 1 つ上へ（先頭から末尾へ回り込む）。空一覧では何もしない。移動で通知は消える。
    pub fn select_prev(&mut self) {
        self.notice = None;
        let len = self.visible_len();
        if len == 0 {
            return;
        }
        self.selected_index = self.selected_index.checked_sub(1).unwrap_or(len - 1);
    }
}

fn history_paths(recent: &Recent) -> Vec<std::path::PathBuf> {
    crate::presentation::recent_paths(recent)
}

fn history_name(recent: &Recent) -> String {
    match recent {
        Recent::Workspace(overview) => overview.workspace.name.clone(),
        Recent::Unite(unite) => unite
            .members()
            .iter()
            .map(|m| m.workspace.name.as_str())
            .collect::<Vec<_>>()
            .join(" · "),
    }
}

/// ANSI 付き断片を表示幅 `width` に詰める（広ければ切り、狭ければ空白で右を埋める）。
fn fit(text: &str, width: usize) -> String {
    let clipped = widgets::clip_to_width(text, width);
    let visible = widgets::display_width(&clipped);
    format!("{clipped}{}", " ".repeat(width.saturating_sub(visible)))
}

/// 一覧の名前行。選択行はカーソルと名前を強調する。
fn workspace_name_row(workspace: &Workspace, is_selected: bool) -> String {
    let cursor = if is_selected {
        Role::Danger.style().bold().paint(">")
    } else {
        " ".to_string()
    };
    let name = fit(&workspace.name, NAME_WIDTH);
    let name = if is_selected {
        Role::Accent.style().bold().paint(&name)
    } else {
        name
    };
    format!("{cursor} {name}")
}

/// 一覧の名前行の下に置く、workspace の状態をひと目で読める補助行。
fn workspace_stats_row(overview: &WorkspaceOverview, now: DateTime<Utc>) -> String {
    let sessions = overview.session_count;
    let session_label = if sessions == 1 { "session" } else { "sessions" };
    let updated = widgets::relative_time(overview.workspace.updated_at, now);
    Style::new().dim().paint(&format!(
        "    ⎇ {sessions} {session_label}  ·  ◷ updated {updated}"
    ))
}

/// 共通 [`TextInput`] の編集位置を明示した、常時フォーカスされる Filter 行。
fn filter_line(open: &Open) -> String {
    let input = open.input();
    // 共通 widget が input 全体を accent で描き、編集位置だけを block cursor にする。
    let accent = Role::Accent.style().bold();
    let value = format!(
        "{}{}",
        widgets::block_caret_with_selection(
            input.value(),
            input.cursor(),
            input.selection(),
            &accent
        ),
        if input.is_empty() {
            let placeholder = if open.view == OpenView::Directory {
                "/path/to/directory"
            } else {
                "type to filter"
            };
            Role::Accent.style().dim().paint(placeholder)
        } else {
            String::new()
        },
    );
    format!(
        "{} {value}",
        accent.paint(if open.view == OpenView::Directory {
            "Path:"
        } else {
            "Filter:"
        })
    )
}

/// 一覧に収める件数と、その先頭位置（`(start, capacity)`）を `budget` 行から決める。
///
/// 端末に収まらない行は [`crate::presentation::frame::Frame::from_lines`] が黙って捨てるので、
/// **溢れる件数は「表示されない」ではなく「scroll して届く」**ようにする。選択が下端に来るよう
/// 窓を動かすだけの純粋な計算で、view は scroll 位置を状態に持たない。
///
/// 溢れているときは、隠れている側を伝える行（[`overflow_line`]）の分だけ予算を先に差し引く。
/// 窓が一覧の端に接していれば隠れるのは片側だけなので 1 行、両端から離れていれば 2 行を引く。
/// どちら側が隠れるかは窓の位置が決まって初めてわかるので、1 行で組んでから両側が隠れていた
/// ときだけ 2 行で組み直す。
fn viewport(total: usize, selected: usize, budget: usize) -> (usize, usize) {
    let rows = budget.saturating_sub(LIST_HEADER_LINES + SELECTED_PATH_LINES);
    if total * ROWS_PER_WORKSPACE <= rows {
        return (0, total);
    }
    let window = |reserved: usize| {
        // 予算が尽きても選択行だけは必ず出す（行が 1 本も無い一覧を見せない）。
        let capacity = (rows.saturating_sub(reserved) / ROWS_PER_WORKSPACE).max(1);
        let start = selected
            .saturating_sub(capacity - 1)
            .min(total.saturating_sub(capacity));
        (start, capacity)
    };
    let (start, capacity) = window(1);
    if start > 0 && start + capacity < total {
        return window(2);
    }
    (start, capacity)
}

/// 窓の外にある件数を、隠れている側（`arrow`）に添えて伝える行。隠れていなければ行を足さない。
fn overflow_line(arrow: &str, hidden: usize) -> Option<String> {
    (hidden > 0).then(|| {
        Style::new()
            .dim()
            .paint(&format!("    {arrow} {hidden} more"))
    })
}

/// 一覧ブロック（見出し＋各 workspace 行＋選択中パス）を組み、端末幅 `width` に中央寄せする。
/// `budget` はボディに使える行数で、溢れる workspace は [`viewport`] が scroll させる。
fn body_lines(width: usize, open: &Open, now: DateTime<Utc>, budget: usize) -> Vec<String> {
    let left_pad = " ".repeat(widgets::centered_padding(width, BLOCK_WIDTH));
    let indent = |line: &str| {
        format!(
            "{left_pad}{}",
            widgets::clip_to_width(line, BLOCK_WIDTH.min(width))
        )
    };

    let modes = match open.view {
        OpenView::Projects => "[Projects]  Recent  Directory",
        OpenView::Recent => "Projects  [Recent]  Directory",
        OpenView::Directory => "Projects  Recent  [Directory]",
    };
    let mut tabs = Role::Success.style().bold().paint(modes);
    if !open.missing_paths.is_empty() {
        tabs.push_str(
            &Role::Warning
                .style()
                .paint(&format!("   ⚠ {} missing", open.missing_paths.len())),
        );
    }
    let mut lines = vec![
        indent(&tabs),
        indent(
            &Style::new()
                .dim()
                .paint("Tab switches view · Space selects multiple projects"),
        ),
        String::new(),
        indent(&filter_line(open)),
        String::new(),
    ];
    if open.view == OpenView::Directory {
        lines.push(indent("Enter an existing directory to register and open."));
        return lines;
    }
    if open.view == OpenView::Recent {
        lines.extend(history_lines(width, open, budget));
        return lines;
    }
    if open.is_empty() {
        lines.push(indent(
            &Style::new()
                .dim()
                .paint("No projects yet — Tab to Directory to add one."),
        ));
        return lines;
    }
    let filtered = open.filtered();
    if filtered.is_empty() {
        lines.push(indent(
            &Style::new().dim().paint("No workspaces match the filter."),
        ));
        return lines;
    }
    let (start, capacity) = viewport(filtered.len(), open.selected_index(), budget);
    // 隠れている件数は隠れている側に置く（窓の上に残る件数を一覧の下で伝えない）。
    if let Some(above) = overflow_line("↑", start) {
        lines.push(indent(&above));
    }
    for (i, overview) in filtered.iter().enumerate().skip(start).take(capacity) {
        let marker = if open.is_unite() && open.unite_paths.contains(&overview.workspace.path) {
            Role::Success.style().bold().paint("✓ ")
        } else {
            String::new()
        };
        lines.push(indent(&format!(
            "{marker}{}",
            workspace_name_row(&overview.workspace, i == open.selected_index())
        )));
        if open.missing_paths.contains(&overview.workspace.path) {
            let label = if i == open.selected_index() {
                "    ⚠ Folder missing · Enter to remove"
            } else {
                "    ⚠ Folder missing"
            };
            lines.push(indent(&Role::Warning.style().paint(label)));
        } else {
            lines.push(indent(&workspace_stats_row(overview, now)));
        }
    }
    if let Some(below) = overflow_line("↓", filtered.len() - (start + capacity)) {
        lines.push(indent(&below));
    }

    // 一覧の下に選択中 workspace の絶対パスを添える（どこを開くのか一目でわかるように）。
    // Filtering and navigation keep the selection inside this nonempty list.
    let workspace = &filtered[open.selected_index()].workspace;
    lines.push(String::new());
    let path = format!("↳ {}", workspace.path.display());
    lines.push(indent(&Style::new().dim().paint(&path)));
    // The cleanup confirmation is composited as a shared confirmation overlay by
    // `render_open`, so this list body stays free of a bespoke y/n prompt.
    lines
}

/// 一覧の下に置く一時通知。開けなかった理由と復帰手順は 1 行に収まらないので、一覧と同じ
/// ブロック幅で折り返す。通知が無いときは行を足さない（一覧の見た目を変えない）。
fn notice_lines(width: usize, notice: Option<&str>) -> Vec<String> {
    let Some(notice) = notice else {
        return Vec::new();
    };
    let left_pad = " ".repeat(widgets::centered_padding(width, BLOCK_WIDTH));
    let mut lines = vec![String::new()];
    lines.extend(
        widgets::wrap_to_width(notice, BLOCK_WIDTH)
            .iter()
            .map(|line| format!("{left_pad}{}", Role::Warning.style().paint(line))),
    );
    lines
}

/// 生の端末サイズ `raw_height`×`raw_width` に対する Open 画面 1 フレーム分の行。
/// マスコット・タイトル・フッタの配置は共通の [`mascot_screen`] レイアウトに任せ、この関数は
/// ボディ（workspace 一覧＋通知）だけを組む。`now` は相対時刻に使うので呼び出し側が渡す。
#[must_use]
pub fn render(raw_height: usize, raw_width: usize, open: &Open, now: DateTime<Utc>) -> Vec<String> {
    let footer = if open.selected_missing().is_some() {
        "Enter remove registration and history / ↑↓ select / Esc back"
    } else {
        FOOTER
    };
    mascot_screen::render(raw_height, raw_width, TITLE, footer, |width| {
        let available = mascot_screen::body_budget(raw_height, raw_width);
        let notice = notice_lines(width, open.notice());
        // 通知はボディの一部なので、一覧に残る行数から先に差し引く。
        let mut body = body_lines(width, open, now, available.saturating_sub(notice.len()));
        body.extend(notice);
        // ボディが予算を超えうる経路が 2 つある。[`viewport`] は選択行を出すために 1 件分だけ
        // 超えることがあり、通知は（daemon の error 文字列をそのまま載せるため）長さに上限が
        // ない。フッタを画面外へ押し出さないよう、**組み上げた最後に**予算へ収める。
        body.truncate(available);
        body
    })
}

#[cfg(test)]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract
    use super::{Open, Recent, history_lines, overflow_line, render, viewport};
    use crate::presentation::widgets::display_width;
    use chrono::{DateTime, Duration, Utc};
    use std::path::Path;
    use usagi_core::domain::workspace::{Workspace, WorkspaceOverview};

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-06-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn workspace(name: &str, minutes_ago: i64) -> Workspace {
        let mut workspace = Workspace::new(name, format!("/tmp/{name}"));
        workspace.updated_at = now() - Duration::minutes(minutes_ago);
        workspace
    }

    fn strip(line: &str) -> String {
        let mut out = String::new();
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) && c != '[' {
                        break;
                    }
                }
                continue;
            }
            if !matches!(ch, '\u{e0001}' | '\u{e0002}') {
                out.push(ch);
            }
        }
        out
    }

    fn rendered(open: &Open) -> String {
        render(24, 80, open, now())
            .iter()
            .map(|l| strip(l))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn new_open_starts_at_the_first_item() {
        let open = Open::new(vec![workspace("alpha", 5), workspace("beta", 10)]);
        assert_eq!(open.selected_index(), 0);
        assert_eq!(open.workspaces().len(), 2);
        assert!(!open.is_empty());
        assert_eq!(open.selected().unwrap().name, "alpha");
        // derive された Clone / Debug も計測対象なのでここで触れる。
        assert!(format!("{open:?}").contains("Open"));
    }

    #[test]
    fn empty_open_has_no_selection() {
        let open = Open::new(Vec::new());
        assert!(open.is_empty());
        assert_eq!(open.selected(), None);
    }

    #[test]
    fn recent_picker_renders_groups_scrolls_and_never_unregisters_a_hidden_project() {
        let members = vec![
            WorkspaceOverview::new(workspace("alpha", 1), 0, 0),
            WorkspaceOverview::new(workspace("beta", 2), 0, 0),
        ];
        let mut history = vec![Recent::Unite(
            usagi_core::domain::recent::UniteOverview::new(members),
        )];
        history.extend((0..12).map(|i| {
            Recent::Workspace(WorkspaceOverview::new(
                workspace(&format!("item-{i}"), i),
                0,
                0,
            ))
        }));
        let mut open = Open::new(vec![workspace("hidden", 1)]).with_history(history);
        open.cycle_view();
        assert!(rendered(&open).contains("alpha · beta"));
        assert_eq!(
            open.chosen_paths(),
            vec![std::path::PathBuf::from("/tmp/alpha"), "/tmp/beta".into()]
        );
        assert!(history_lines(80, &open, 6).join("\n").contains('↓'));
        open.select_prev();
        assert!(history_lines(80, &open, 6).join("\n").contains('↑'));
        open.toggle_unite_member();
        open.request_unregister();
        assert_eq!(open.unite_paths(), [] as [std::path::PathBuf; 0]);
        assert!(open.unregistering_path().is_none());
        let group_time = open.history[0].updated_at();
        open.remove_paths(&["/tmp/alpha".into()]);
        assert_eq!(
            open.chosen_paths(),
            vec![std::path::PathBuf::from("/tmp/beta")]
        );
        assert_eq!(open.history[0].updated_at(), group_time);
        open.remove_paths(&["/tmp/beta".into()]);
        assert_eq!(open.history.len(), 12);
        open.cycle_view();
        assert_eq!(open.chosen_paths(), [] as [std::path::PathBuf; 0]);
        open.select_next();
        open.select_prev();
    }

    #[test]
    fn select_next_advances_and_wraps() {
        let mut open = Open::new(vec![workspace("a", 1), workspace("b", 2)]);
        open.select_next();
        assert_eq!(open.selected_index(), 1);
        open.select_next(); // wrap to 0
        assert_eq!(open.selected_index(), 0);
    }

    #[test]
    fn select_prev_wraps_to_the_last_item() {
        let mut open = Open::new(vec![workspace("a", 1), workspace("b", 2)]);
        open.select_prev();
        assert_eq!(open.selected_index(), 1);
        open.select_prev();
        assert_eq!(open.selected_index(), 0);
    }

    #[test]
    fn a_notice_is_rendered_below_the_list_and_cleared_by_moving() {
        let mut open = Open::new(vec![workspace("alpha", 5), workspace("beta", 10)]);
        assert_eq!(open.notice(), None);
        let plain = |open: &Open| {
            render(40, 90, open, now())
                .iter()
                .map(|line| crate::presentation::widgets::strip_ansi(line))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let without_notice = plain(&open);

        // The refusal is long, so it is wrapped instead of clipped: both the
        // reason and the recovery step have to reach the reader.
        open.set_notice(Some(
            "cannot open /tmp/beta: this daemon does not serve the selected workspace; \
             this daemon serves the workspace /tmp/alpha. \
             Stop it with `usagi daemon stop`, then start usagi in /tmp/beta."
                .to_owned(),
        ));
        let rendered = plain(&open);
        let squeezed = rendered.split_whitespace().collect::<String>();
        assert!(
            squeezed.contains("thisdaemonservestheworkspace/tmp/alpha."),
            "{rendered}"
        );
        assert!(squeezed.contains("usagidaemonstop"), "{rendered}");
        assert_eq!(
            rendered.lines().count(),
            without_notice.lines().count(),
            "the frame keeps the terminal's height"
        );

        // Moving the selection dismisses it: the notice belongs to the attempt.
        open.select_next();
        assert_eq!(open.notice(), None);
        open.set_notice(Some("refused".to_owned()));
        open.select_prev();
        assert_eq!(open.notice(), None);
    }

    #[test]
    fn selection_movement_is_a_no_op_when_empty() {
        let mut open = Open::new(Vec::new());
        open.select_next();
        open.select_prev();
        assert_eq!(open.selected_index(), 0);
    }

    #[test]
    fn record_opened_keeps_alphabetical_order_and_the_selected_path() {
        let mut open = Open::new(vec![workspace("alpha", 1), workspace("beta", 10)]);
        let touched = workspace("beta", 0);

        open.record_opened(&touched);

        assert_eq!(open.workspaces()[1], touched);
        assert_eq!(open.selected_index(), 0);
        assert_eq!(open.selected().unwrap().path, Path::new("/tmp/alpha"));
    }

    #[test]
    fn render_lists_workspaces_with_their_relative_time_and_selected_path() {
        let open = Open::new(vec![workspace("alpha", 11), workspace("beta", 180)]);
        let joined = rendered(&open);
        assert!(joined.contains("Open / add projects"));
        assert!(joined.contains("Projects"));
        assert!(joined.contains("alpha"));
        assert!(joined.contains("beta"));
        assert!(joined.contains("11min ago"));
        assert!(joined.contains("⎇ 0 sessions"));
        assert!(joined.contains("updated 11min ago"));
        // 選択中（先頭 alpha）の絶対パスが下に出る。
        assert!(joined.contains("↳ /tmp/alpha"));
        // フッタのヒント。
        assert!(joined.contains("Esc back"));
    }

    #[test]
    fn render_marks_only_the_selected_row() {
        let mut open = Open::new(vec![workspace("a", 1), workspace("b", 2)]);
        open.select_next();
        let frame = render(24, 80, &open, now());
        // カーソル ">" はちょうど 1 行に出る。
        assert_eq!(frame.iter().filter(|l| strip(l).contains('>')).count(), 1);
        // 選択が動くと下のパスも追随する。
        let joined: String = frame
            .iter()
            .map(|l| strip(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("↳ /tmp/b"));
    }

    #[test]
    fn render_shows_a_placeholder_when_there_are_no_workspaces() {
        let joined = rendered(&Open::new(Vec::new()));
        assert!(joined.contains("No projects yet"));
        assert!(joined.contains("Filter:"));
        assert!(joined.contains("type to filter"));
    }

    #[test]
    fn render_clips_a_long_name_and_rows_fit_the_width() {
        let open = Open::new(vec![workspace(&"x".repeat(60), 1)]);
        let frame = render(24, 80, &open, now());
        // どの行も端末幅を超えない（長い名前は省略記号で切られる）。
        assert!(frame.iter().all(|l| display_width(l) <= 80));
    }

    #[test]
    fn filter_matches_names_case_insensitively_and_keeps_selection_in_hits() {
        let mut open = Open::new(vec![workspace("alpha", 1), workspace("Beta", 2)]);
        open.push_filter('b');
        open.push_filter('E');

        assert_eq!(open.filter(), "bE");
        assert_eq!(open.selected().unwrap().name, "Beta");
        assert!(rendered(&open).contains("Filter: bE"));
        assert!(!rendered(&open).contains("↳ /tmp/alpha"));
    }

    #[test]
    fn filter_stays_visible_when_it_has_no_matches() {
        let mut open = Open::new(vec![workspace("alpha", 1)]);
        open.push_filter('z');

        let joined = rendered(&open);
        assert!(joined.contains("Filter: z"));
        assert!(joined.contains("No workspaces match the filter."));
    }

    #[test]
    fn filter_renders_the_shared_input_cursor_at_its_edit_position() {
        let mut open = Open::new(vec![workspace("alpha", 1)]);
        open.push_filter('a');
        open.push_filter('b');
        open.filter_left();
        open.push_filter('x');

        assert_eq!(open.filter(), "axb");
        let frame = render(24, 80, &open, now()).join("\n");
        assert!(rendered(&open).contains("Filter: axb"));
        assert!(frame.contains("\u{1b}[1;36max\u{1b}[0m"));
        // The shared block cursor reverses the character at the edit position
        // without shifting the remaining input.
        assert!(frame.contains("\u{1b}[1;7;36mb\u{1b}[0m"));
    }

    #[test]
    fn unite_members_follow_registry_order_and_cleanup_removes_them() {
        let mut empty = Open::new(Vec::new());
        empty.toggle_unite_member();
        assert_eq!(empty.unite_paths(), [] as [std::path::PathBuf; 0]);

        let mut open = Open::new(vec![workspace("alpha", 1), workspace("beta", 2)]);
        open.toggle_unite_member();
        open.select_next();
        open.toggle_unite_member();
        assert_eq!(
            open.unite_paths(),
            vec![
                Path::new("/tmp/alpha").to_path_buf(),
                Path::new("/tmp/beta").to_path_buf()
            ]
        );

        open.request_cleanup();
        open.remove_paths(&[Path::new("/tmp/alpha").to_path_buf()]);
        assert!(!open.cleanup_confirming());
        assert_eq!(open.workspaces().len(), 1);
        assert_eq!(
            open.unite_paths(),
            vec![Path::new("/tmp/beta").to_path_buf()]
        );
    }

    #[test]
    fn unregister_confirmation_keeps_files_out_of_the_view_state_and_removes_only_confirmed_path() {
        let mut open = Open::new(vec![workspace("alpha", 1), workspace("beta", 2)]);
        open.select_next();

        open.request_unregister();
        assert_eq!(open.unregistering_path(), Some(Path::new("/tmp/beta")));
        assert!(!open.unregister_confirm_selected());
        assert_eq!(open.confirm_unregister(), None);
        assert_eq!(open.unregistering_path(), None);

        assert_eq!(open.workspaces().len(), 2);

        open.request_unregister();
        open.toggle_unregister_choice();
        assert!(open.unregister_confirm_selected());
        let path = open.confirm_unregister().unwrap();
        assert_eq!(path, Path::new("/tmp/beta"));
        open.remove_paths(&[path]);
        assert_eq!(open.workspaces().len(), 1);
        assert_eq!(open.selected().unwrap().path, Path::new("/tmp/alpha"));
    }

    #[test]
    fn footer_advertises_unregister_and_multi_project_selection() {
        let footer = rendered(&Open::new(vec![workspace("alpha", 1)]));

        assert!(footer.contains("Ctrl-X unregister"));
        assert!(footer.contains("Tab view"));
        assert!(footer.contains("Space mark"));
        assert!(!footer.contains("C cleanup"));
    }

    #[test]
    fn overview_rows_sort_case_insensitively_and_show_live_figures() {
        let mut zeta = workspace("zeta", 5);
        zeta.updated_at = now() - Duration::hours(2);
        let alpha = workspace("Alpha", 5);
        let open = Open::with_overviews(vec![
            WorkspaceOverview::new(zeta, 3, 1),
            WorkspaceOverview::new(alpha, 1, 0),
        ]);

        assert_eq!(open.workspaces()[0].name, "Alpha");
        let joined = rendered(&open);
        assert!(joined.contains("⎇ 3 sessions  ·  ◷ updated 2h ago"));
        assert!(joined.contains("Projects"));
        assert!(!joined.contains("A–Z"));
    }

    #[test]
    fn a_list_taller_than_the_terminal_scrolls_instead_of_dropping_rows() {
        // 端末に収まらない行は Frame が黙って捨てるので、溢れた分は窓を動かして届かせる。
        let open = Open::with_overviews(
            (0..12)
                .map(|i| WorkspaceOverview::new(workspace(&format!("ws{i:02}"), 1), 0, 0))
                .collect(),
        );
        let frame = render(24, 80, &open, now());
        assert_eq!(frame.len(), 24);
        let joined = frame
            .iter()
            .map(|l| strip(l))
            .collect::<Vec<_>>()
            .join("\n");
        // 先頭（選択行）は出て、窓の外は残り件数として数えられる。
        assert!(joined.contains("ws00"));
        assert!(!joined.contains("ws11"));
        let overflow = frame
            .iter()
            .map(|l| strip(l))
            .find(|line| line.contains("more"))
            .expect("溢れた件数の行が出る");
        assert_eq!(overflow.trim(), "↓ 8 more");
        // フッタは最下行に残る（溢れで押し出されない）。
        assert!(strip(frame.last().unwrap()).contains("Esc back"));
    }

    #[test]
    fn a_terminal_too_low_for_the_window_still_keeps_the_footer() {
        // 選択行を出すために予算を超えても、フッタを押し出さない（末尾のパス行が落ちる）。
        for height in 12..=20 {
            let open = Open::with_overviews(
                (0..3)
                    .map(|i| WorkspaceOverview::new(workspace(&format!("ws{i}"), 1), 0, 0))
                    .collect(),
            );
            let frame = render(height, 80, &open, now());
            assert_eq!(frame.len(), height, "height {height}");
            assert!(
                strip(frame.last().unwrap()).contains("Esc back"),
                "height {height}"
            );
            // 見出しと 1 件分が入る高さなら、選択行はまだ画面に出る。
            if height >= 14 {
                let joined = frame
                    .iter()
                    .map(|l| strip(l))
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(joined.contains("ws0"), "height {height}");
            }
        }
    }

    #[test]
    fn a_notice_longer_than_the_body_budget_still_keeps_the_footer() {
        // 通知は daemon の error 文字列をそのまま載せるので長さに上限が無い。予算を食い潰しても
        // フッタは最下行に残る。
        let mut open = Open::with_overviews(
            (0..3)
                .map(|i| WorkspaceOverview::new(workspace(&format!("ws{i}"), 1), 0, 0))
                .collect(),
        );
        open.set_notice(Some("daemon refused the workspace ".repeat(40)));
        for height in 12..=30 {
            let frame = render(height, 80, &open, now());
            assert_eq!(frame.len(), height, "height {height}");
            assert!(
                strip(frame.last().unwrap()).contains("Esc back"),
                "height {height}"
            );
        }
    }

    #[test]
    fn scrolling_past_the_window_keeps_the_selected_row_visible() {
        let mut open = Open::with_overviews(
            (0..12)
                .map(|i| WorkspaceOverview::new(workspace(&format!("ws{i:02}"), 1), 0, 0))
                .collect(),
        );
        for _ in 0..11 {
            open.select_next();
        }
        let frame = render(24, 80, &open, now());
        let joined = frame
            .iter()
            .map(|l| strip(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("ws11"));
        assert!(!joined.contains("ws00"));
        let overflow = frame
            .iter()
            .map(|l| strip(l))
            .find(|line| line.contains("more"))
            .expect("溢れた件数の行が出る");
        assert_eq!(overflow.trim(), "↑ 8 more");
    }

    #[test]
    fn viewport_shows_everything_that_fits_and_windows_what_does_not() {
        // 収まるときは窓を作らない。
        assert_eq!(viewport(4, 0, 17), (0, 4));
        // 収まらないときは残り件数行の 1 行を予算から引く。
        assert_eq!(viewport(12, 0, 17), (0, 4));
        // 選択が窓の下端に来るまで先頭は動かない。
        assert_eq!(viewport(12, 3, 17), (0, 4));
        assert_eq!(viewport(12, 4, 17), (1, 4));
        // 先頭は末尾より先へは進まない。
        assert_eq!(viewport(12, 11, 17), (8, 4));
        // 予算が尽きても 1 件は必ず出す。
        assert_eq!(viewport(12, 0, 0), (0, 1));
        // 上下どちらも隠れる窓は、件数行 2 本分を予算から引き直す（rows = 11 → capacity 5 → 4）。
        assert_eq!(viewport(12, 6, 18), (3, 4));
    }

    #[test]
    fn overflow_line_appears_only_while_rows_are_hidden() {
        assert!(overflow_line("↑", 0).is_none());
        assert_eq!(
            overflow_line("↓", 3).map(|line| strip(&line)),
            Some("    ↓ 3 more".to_owned())
        );
    }

    #[test]
    fn filter_editor_routes_every_caret_selection_and_delete_operation() {
        let mut open = Open::new(vec![workspace("alpha", 1)]);
        for ch in "alpha".chars() {
            open.push_filter(ch);
        }
        open.filter_home();
        open.filter_right();
        open.filter_select_right();
        open.filter_select_end();
        open.push_filter('x');
        open.filter_end();
        open.filter_select_left();
        open.filter_select_home();
        open.push_filter('a');
        open.filter_left();
        open.filter_delete_forward();
        open.pop_filter();
        assert_eq!(open.selected_index(), 0);
    }
}
