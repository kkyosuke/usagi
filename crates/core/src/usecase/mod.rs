//! usecase 層。domain を組み合わせてアプリケーションの操作を表す。
//! TUI 面・daemon 面の両方から呼ばれるロジックだけを置き、
//! v2 では必要になった時点で実装を追加する。
//!
//! - [`memory`] — memory の CRUD（save（slug・upsert）/ get / list / delete）。
//! - [`env`] — global / workspace の環境変数 binding を子プロセス環境へ解決する
//!   （literal はそのまま、`op://` は注入された [`env::SecretResolver`] 経由）。
//! - [`note`] — session / root の scratchpad 操作（note / todo / decision）を
//!   `state.json` 上で行う（`session_note_* / session_todo_* / session_decision_*`
//!   と TUI が呼ぶ中身）。
//! - [`workspace`] — global registry 上の workspace open（path 解決・登録・touch）と、
//!   welcome 画面向け recent overview の構築。
//! - [`workspace_guard`] — エージェントのツール呼び出しを cwd（session / root モード）に応じて
//!   許可判定するロジック。session モードの symlink 解決は read-only filesystem 照会を行う。
//!   Claude の `PreToolUse` フックが呼ぶ `guard-workspace` の中身。
//! - [`vt_screen`] — raw PTY バイト列を `rows × cols` の文字グリッドへ解釈する純粋な
//!   VT parser（`VtScreen`）。TUI と daemon が共有する単一 parser authority で、
//!   描画（selection / link / cursor marker）は presentation 側に残す。
//! - [`agent_phase`] — daemon と TUI が共有する Agent phase の集約分類・順位。
//! - [`capacity_claim`] — 説明されない capacity claim を解放してよい唯一の条件。daemon の
//!   hydrate と `usagi clean` が同じ判定を共有する。
//! - [`session_state`] — session lifecycle と Agent phase 集約を running / waiting /
//!   failed の表示クラスへ畳む純粋な分類と、その件数集計。

pub mod agent;
pub mod agent_phase;
pub mod capacity_claim;
pub mod claude_sandbox;
pub mod clean;
pub mod env;
pub mod memory;
pub mod note;
pub mod ports;
pub mod pr_inventory;
pub mod session_state;
pub mod settings;
pub mod terminal_observation;
pub mod terminal_search;
pub mod usage;
pub mod vt_screen;
pub mod workspace;
pub mod workspace_guard;
