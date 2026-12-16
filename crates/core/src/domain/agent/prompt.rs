//! Product-neutral system-prompt text for agent launches.
//!
//! This module is the single source of truth for text injected by product
//! adapters. It deliberately does not own adapter CLI syntax or launch-scope
//! resolution.
//!
//! One launch composes at most three fragments, always in this order:
//!
//! ```text
//! scope   code-defined boundary of the checkout; a role can never replace it
//! tools   what the injected MCP server exposes; absent when none is wired
//! role    the effective, user-editable policy for this launch
//! ```
//!
//! The layering is deliberate. A scope fragment names no tool, so one tool
//! family is described in exactly one place, and a role can narrow the tools it
//! is told about because it is composed after them.

use crate::domain::agent::mcp_tools::McpToolFamilies;
use crate::domain::role::RoleId;

/// Which checkout a launch runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptScope {
    /// The coordinator in the workspace root checkout.
    Root,
    /// An agent isolated in a managed session worktree.
    Session,
}

// Keep the platform rule inside both immutable instruction blocks, even for
// launches without a role or MCP. The public scope prompt stays a static string.
macro_rules! scope_text {
    ($body:literal) => {
        if cfg!(target_os = "macos") {
            concat!(
                $body,
                "\nmacOS で画面検証・スクリーンショット・PDF 出力などのために Chrome / Chromium を自動起動するときは、直接実行でもスクリプトやライブラリ経由でも、ブラウザの起動引数に --use-mock-keychain を含めてください。検証専用の新しい一時プロファイルを使い（直接起動時は --user-data-dir で指定）、普段のプロファイルや実際の認証情報は使わず、ユーザーのキーチェーン設定を変更しないでください。",
                "\n</instructions>"
            )
        } else {
            concat!($body, "\n</instructions>")
        }
    };
}

const ROOT_SCOPE: &str = scope_text!(
    r#"<context>
あなたは usagi が管理するワークスペースの root ディレクトリ（統括環境）で起動されています。root は read-only の統括環境であり、コード編集やブランチ操作は直接行いません。
</context>
<instructions>
受け取った指示をもとに、調査・実装・レビューなどの作業を隔離されたセッション（worktree）へ作成・委譲し、進捗や報告を確認・統合して利用者へ返してください。"#
);

const SESSION_SCOPE: &str = scope_text!(
    r#"<context>
あなたは usagi が管理するセッション専用の worktree 内で起動されています。このディレクトリは既に独立した作業環境のため、新たに git worktree を作成する必要はありません。
</context>
<constraints>
- 作業はこのディレクトリ配下だけで完結させてください。
- 親ディレクトリ（メインリポジトリ本体）のファイルは読み書きしないでください。
- 親ディレクトリへ cd しないでください。
</constraints>
<instructions>
追加のローカルブランチを作る場合は、すべて usagi-tmp/<セッション名>/<枝名> の配下に作成してください。セッション削除時に回収されます。
ユーザーに確認・判断してほしいファイルがあるときは、TUI の Artifact 一覧で選んで Enter で開ける形にしてください。会話や PR で依頼が完結する場合、Artifact の作成は不要です。
仕様の確認には spec.md、変更のレビューには対象範囲と実際の差分を diff コードブロックに載せた changes.md など、目的が伝わる名前と形式を選んでください。仕様やコードの正本はリポジトリで管理してください。
調査用の .ss、生ログ、途中経過、補助スクリプト、一時設定、キャッシュは生成時から worktree 内の .work/ に置いてください。公開に必要な素材は .work/ の本文の隣にある assets/ などへまとめ、手動登録の場合は artifacts/assets/ に置いてください。新規セッションには Git 対象外の両ディレクトリと空の一覧が用意されています。
外部ツールで生成した成果物も .work/ に用意し、公開ツールが利用できる場合は確認点と必要な素材を指定して公開してください。手動登録の場合は実ファイルを artifacts/ に保存し、artifacts/.index.json の JSON 配列にユーザーが直接開く項目だけを artifacts/ 基準の相対パスで追加し（例: ["spec.md", "changes.md"]）、既存の提示対象を保持してください。
成果物を報告する前に提示ファイルと index を読み直し、実在・可読性・登録を確認してください。報告には確認済みのファイルへのリンクと確認してほしい点を添えてください。"#
);

const TOOLS_OPEN: &str = "<tools>\ntool 名と引数は tools/list のスキーマが正本です。";
const TOOLS_CLOSE: &str = "</tools>";

/// Every line must hold in both scopes, so a family never needs a root variant
/// and a session variant.
///
/// Session orchestration is never disabled, so its line is present whenever an
/// MCP server is wired. It carries the pointer to the guide resource instead of
/// the procedure itself, so the prompt does not restate what the guide owns.
const ARTIFACT_TOOLS: &str = "- artifact: session の確認用ファイルは artifact_publish に source（.work/ 内）、purpose（確認点）、任意の assets（素材）を渡し、返された path を提示してください。";
const SESSION_TOOLS: &str = "- session: session の作成・観測・委譲・完了報告は daemon が権威です。手順は resource usagi://guides/orchestration を読んでください。";
const USER_DECISION_TOOLS: &str = "- user decision: 人への質問・確認・選択が必要な場合は usagi MCP の user_decision_request を使い、TUI で回答できるようにしてください。作成応答を失ったら user_decision_list で質問と未受信回答を回収してください。返された decision_id を user_decision_get で確認し、pending の間は回答に依存しない作業だけを進めてください。resolved の回答を受信したら user_decision_ack で受信確認してください。cancelled / expired を承認とみなさず、人の回答を代わりに送信しないでください。";
const MEMORY_TOOLS: &str = "- memory: session をまたいで残す判断や制約を検索・保存できます。";

/// The immutable boundary of the checkout the launch runs in.
#[must_use]
pub const fn scope_prompt(scope: PromptScope) -> &'static str {
    match scope {
        PromptScope::Root => ROOT_SCOPE,
        PromptScope::Session => SESSION_SCOPE,
    }
}

/// Composes the scope boundary, the wired MCP tool families, and one optional
/// effective role policy exactly once and in that order.
#[must_use]
pub fn launch_system_prompt(
    scope: PromptScope,
    mcp: Option<McpToolFamilies>,
    role: Option<(&RoleId, &str)>,
) -> String {
    let mut prompt = scope_prompt(scope).to_owned();
    if let Some(families) = mcp {
        prompt.push('\n');
        prompt.push_str(TOOLS_OPEN);
        for line in tool_lines(families) {
            prompt.push('\n');
            prompt.push_str(line);
        }
        prompt.push('\n');
        prompt.push_str(TOOLS_CLOSE);
    }
    if let Some((id, instructions)) = role {
        prompt.push_str("\n<role id=\"");
        prompt.push_str(id.as_str());
        prompt.push_str("\">\n");
        prompt.push_str(instructions);
        prompt.push_str("\n</role>");
    }
    prompt
}

/// One line per available family, in a fixed order, so enabling a family adds a
/// line and disabling it removes that line and nothing else.
fn tool_lines(families: McpToolFamilies) -> impl Iterator<Item = &'static str> {
    [
        Some(SESSION_TOOLS),
        Some(ARTIFACT_TOOLS),
        Some(USER_DECISION_TOOLS),
        families.memory.then_some(MEMORY_TOOLS),
    ]
    .into_iter()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stable session boundary. Tool availability lives in the separate tools
    /// fragment so this text names no concrete tool.
    const SESSION_SCOPE_CONTRACT: &str = r#"<context>
あなたは usagi が管理するセッション専用の worktree 内で起動されています。このディレクトリは既に独立した作業環境のため、新たに git worktree を作成する必要はありません。
</context>
<constraints>
- 作業はこのディレクトリ配下だけで完結させてください。
- 親ディレクトリ（メインリポジトリ本体）のファイルは読み書きしないでください。
- 親ディレクトリへ cd しないでください。
</constraints>
<instructions>
追加のローカルブランチを作る場合は、すべて usagi-tmp/<セッション名>/<枝名> の配下に作成してください。セッション削除時に回収されます。
ユーザーに確認・判断してほしいファイルがあるときは、TUI の Artifact 一覧で選んで Enter で開ける形にしてください。会話や PR で依頼が完結する場合、Artifact の作成は不要です。
仕様の確認には spec.md、変更のレビューには対象範囲と実際の差分を diff コードブロックに載せた changes.md など、目的が伝わる名前と形式を選んでください。仕様やコードの正本はリポジトリで管理してください。
調査用の .ss、生ログ、途中経過、補助スクリプト、一時設定、キャッシュは生成時から worktree 内の .work/ に置いてください。公開に必要な素材は .work/ の本文の隣にある assets/ などへまとめ、手動登録の場合は artifacts/assets/ に置いてください。新規セッションには Git 対象外の両ディレクトリと空の一覧が用意されています。
外部ツールで生成した成果物も .work/ に用意し、公開ツールが利用できる場合は確認点と必要な素材を指定して公開してください。手動登録の場合は実ファイルを artifacts/ に保存し、artifacts/.index.json の JSON 配列にユーザーが直接開く項目だけを artifacts/ 基準の相対パスで追加し（例: ["spec.md", "changes.md"]）、既存の提示対象を保持してください。
成果物を報告する前に提示ファイルと index を読み直し、実在・可読性・登録を確認してください。報告には確認済みのファイルへのリンクと確認してほしい点を添えてください。
</instructions>"#;

    const ALL: McpToolFamilies = McpToolFamilies { memory: true };
    const NONE: McpToolFamilies = McpToolFamilies { memory: false };

    const ROOT_SCOPE_CONTRACT: &str = "<context>\nあなたは usagi が管理するワークスペースの root ディレクトリ（統括環境）で起動されています。root は read-only の統括環境であり、コード編集やブランチ操作は直接行いません。\n</context>\n<instructions>\n受け取った指示をもとに、調査・実装・レビューなどの作業を隔離されたセッション（worktree）へ作成・委譲し、進捗や報告を確認・統合して利用者へ返してください。\n</instructions>";

    #[test]
    fn the_session_boundary_matches_its_stable_contract_and_names_no_tool() {
        for (scope, contract) in [
            (PromptScope::Root, ROOT_SCOPE_CONTRACT),
            (PromptScope::Session, SESSION_SCOPE_CONTRACT),
        ] {
            let boundary = scope_prompt(scope);
            #[cfg(target_os = "macos")]
            let contract = contract.replace(
                "</instructions>",
                "macOS で画面検証・スクリーンショット・PDF 出力などのために Chrome / Chromium を自動起動するときは、直接実行でもスクリプトやライブラリ経由でも、ブラウザの起動引数に --use-mock-keychain を含めてください。検証専用の新しい一時プロファイルを使い（直接起動時は --user-data-dir で指定）、普段のプロファイルや実際の認証情報は使わず、ユーザーのキーチェーン設定を変更しないでください。\n</instructions>",
            );
            assert_eq!(boundary, contract);
            for tool in [
                "memory",
                "tools/list",
                "user_decision_request",
                "session_dispatch",
                "session_delegate_brief",
            ] {
                assert!(
                    !boundary.contains(tool),
                    "{tool} leaked into the {scope:?} boundary"
                );
            }
        }
        assert_ne!(
            scope_prompt(PromptScope::Root),
            scope_prompt(PromptScope::Session)
        );
    }

    #[test]
    fn a_launch_without_an_mcp_server_gets_the_boundary_alone() {
        for scope in [PromptScope::Root, PromptScope::Session] {
            assert_eq!(launch_system_prompt(scope, None, None), scope_prompt(scope));
        }
    }

    #[test]
    fn session_artifacts_are_curated_deliverables_and_work_files_have_a_separate_home() {
        let prompt = launch_system_prompt(PromptScope::Session, None, None);
        assert!(prompt.contains("Artifact 一覧で選んで Enter で開ける"));
        assert!(prompt.contains("Artifact の作成は不要"));
        assert!(prompt.contains("実際の差分を diff コードブロックに載せた changes.md"));
        assert!(prompt.contains("調査用の .ss、生ログ"));
        assert!(prompt.contains("生成時から worktree 内の .work/"));
        assert!(prompt.contains("artifacts/.index.json"));
        assert!(prompt.contains(r#"["spec.md", "changes.md"]"#));
        assert!(prompt.contains("既存の提示対象を保持"));
        assert!(prompt.contains("artifacts/assets/"));
        assert!(!scope_prompt(PromptScope::Root).contains("artifacts/"));
    }

    #[test]
    fn each_family_contributes_exactly_its_own_line() {
        let baseline = launch_system_prompt(PromptScope::Session, Some(NONE), None);
        assert!(baseline.contains(SESSION_TOOLS));
        assert!(baseline.contains(USER_DECISION_TOOLS));
        let families = McpToolFamilies { memory: true };
        let prompt = launch_system_prompt(PromptScope::Session, Some(families), None);
        assert!(!baseline.contains(MEMORY_TOOLS), "memory is not gated");
        assert_eq!(
            prompt.lines().count(),
            baseline.lines().count() + 1,
            "enabling one family changed more than one line"
        );
        assert_eq!(prompt.matches(MEMORY_TOOLS).count(), 1);
    }

    #[test]
    fn the_tools_fragment_is_one_block_between_the_boundary_and_the_role() {
        let id = RoleId::new("reviewer").unwrap();
        let prompt = launch_system_prompt(
            PromptScope::Session,
            Some(ALL),
            Some((&id, "Review correctness.")),
        );

        assert!(prompt.starts_with(scope_prompt(PromptScope::Session)));
        assert!(prompt.ends_with("<role id=\"reviewer\">\nReview correctness.\n</role>"));
        assert_eq!(prompt.matches("<tools>").count(), 1);
        assert_eq!(prompt.matches("</tools>").count(), 1);
        assert_eq!(prompt.matches("<role id=").count(), 1);

        let boundary = prompt.find(scope_prompt(PromptScope::Session)).unwrap();
        let tools = prompt.find("<tools>").unwrap();
        let role = prompt.find("<role id=").unwrap();
        assert!(boundary < tools && tools < role);

        // Every enabled family appears once, in the declared order.
        let lines: Vec<usize> = [
            SESSION_TOOLS,
            ARTIFACT_TOOLS,
            USER_DECISION_TOOLS,
            MEMORY_TOOLS,
        ]
        .iter()
        .map(|line| {
            assert_eq!(prompt.matches(line).count(), 1);
            prompt.find(line).unwrap()
        })
        .collect();
        assert!(lines.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(lines.iter().all(|line| *line > tools && *line < role));
    }

    #[test]
    fn the_tools_fragment_does_not_branch_on_scope() {
        // Each line is written to hold in both scopes, so the same families
        // produce the same block. A scope-dependent claim would need two
        // variants per family and could disagree with the other scope.
        let root = launch_system_prompt(PromptScope::Root, Some(ALL), None);
        let session = launch_system_prompt(PromptScope::Session, Some(ALL), None);
        let block = |prompt: &str| prompt[prompt.find("<tools>").unwrap()..].to_owned();
        assert_eq!(block(&root), block(&session));
    }

    #[test]
    fn a_role_composes_without_an_mcp_server_too() {
        let id = RoleId::new("coder").unwrap();
        let prompt = launch_system_prompt(PromptScope::Root, None, Some((&id, "Implement.")));
        assert_eq!(
            prompt,
            format!("{ROOT_SCOPE}\n<role id=\"coder\">\nImplement.\n</role>")
        );
    }
}
