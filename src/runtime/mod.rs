//! 合成ルートの実行時 adapter 群。
//!
//! ここには OS・端末・プロセスなどの実 IO だけを置く。各 adapter はライブラリ
//! クレートが定義する port を実装し、画面・CLI・daemon の面どうしは依存させない。

pub(crate) mod agent_tab_intent;
pub(crate) mod artifact_opener;
pub(crate) mod artifact_viewer;
pub(crate) mod bootstrap;
pub(crate) mod clean;
pub(crate) mod cli;
pub(crate) mod clipboard;
pub(crate) mod daemon;
pub(crate) mod diff_pump;
pub(crate) mod diff_viewer;
pub(crate) mod file_preview;
pub(crate) mod inventory_pump;
mod knowledge_search;
pub(crate) mod launchd;
pub(crate) mod platform_child_reaper;
pub(crate) mod preview_authority;
pub(crate) mod preview_pump;
pub(crate) mod refresh_pump;
mod snippets;
pub(crate) mod systemd;
pub(crate) mod terminal_pump;
pub(crate) mod tui;
mod unified_search;
pub(crate) mod user_env;
mod viewer_worker;
mod workspace_forget;

/// A child that changes working directory must still use the caller's base.
/// It applies the inherited runtime mode to that base itself.
fn anchor_relative_data_home(
    command: &mut std::process::Command,
    home: Option<&std::ffi::OsStr>,
) -> std::io::Result<()> {
    use usagi_core::infrastructure::paths::DATA_DIR_ENV;

    if let Some(home) = home
        && !home.is_empty()
        && std::path::Path::new(home).is_relative()
    {
        command.env(DATA_DIR_ENV, std::path::absolute(home)?);
    }
    Ok(())
}
