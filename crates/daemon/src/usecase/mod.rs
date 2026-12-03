//! daemon 専用の usecase 層。TUI と共有するロジック（セッション作成・設定解決など）は
//! usagi-core の usecase に置き、ここには daemon だけが駆動するロジックを置く
//! （daemon 起動・セッション監視ティック・委譲 queue の消化＝autostart・
//! waiting/done 通知の調停・孤児端末 adopt の判定）。domain は usagi-core を再利用し、
//! 実 IO は注入する。v2 では必要になった時点で実装を追加する。
//!
//! 制御プレーンの verb はすべて実 IO（store 読取・生存判定・signal・常駐待受・プロセス
//! 起動）を要するため、各 usecase モジュール（[`serve`] / [`start`] / [`status`] / [`stop`] /
//! [`restart`]）が担い、[`crate::presentation::run`] が検証済みの
//! [`crate::presentation::DaemonCommand`] を振り分ける。argv の解釈と不正な command の
//! 拒否は合成ルートが担う。
//!
//! `stop` と `restart` は [`replacement`] を通る。live runtime を壊す遷移かどうかの
//! 判定を 1 か所に集約し、`stop` → fresh `start` の bypass を残さないためである。

pub mod agent_ipc;
pub mod agy;
pub mod authority;
pub mod build_report;
pub mod claude;
pub mod codex;
pub mod custody;
pub mod desktop_notifications;
pub mod endpoint;
pub mod generation;
pub mod generic_terminal;
pub mod lock_watch;
pub mod metrics;
pub mod orchestration;
pub mod peer_messages;
pub mod pr_inventory;
pub mod pr_projection;
pub mod replacement;
pub mod resources;
pub mod restart;
pub mod restore_plan;
pub mod rollover_trigger;
pub mod runtime;
pub mod screen_checkpoint;
pub mod serve;
pub mod serve_standby;
pub mod session_cache;
pub mod session_cache_jobs;
pub mod session_runtime;
pub mod session_teardown;
pub mod shutdown;
pub mod start;
pub mod status;
pub mod stop;
pub mod tenant;
pub mod terminal;
pub mod terminal_inspection;
pub mod terminal_ipc;
pub mod terminal_owner;
pub mod terminal_profile;
pub mod terminal_retention_ipc;
pub mod terminal_visibility_ipc;
