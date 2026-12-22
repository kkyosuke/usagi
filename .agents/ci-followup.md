# CI 失敗時に同じ Agent へ修正を依頼する

> [作業手順の目次](README.md) ｜ [開発ワークフロー](workflow.md)

`usagi ci-followup` は GitHub Actions の失敗を 1 回検査する。
許可したジョブが失敗していれば、`--apply` 指定時だけ、停止済みの同じ会話にローカル修正とテストを 1 ターン依頼する。
常駐・自動 push・マージは行わない。

## 目次

- [準備](#準備)
- [確認と依頼](#確認と依頼)
- [重複防止と失敗時の扱い](#重複防止と失敗時の扱い)

## 準備

信頼できる単一 Git リポジトリの workspace root で実行する。Unix、Git 2.31 以降、
認証済みの `gh` と `usagi` を使う。GitHub.com の PR と Actions の読み取り権限が必要である。
`HOME` は絶対パスで指定する。未設定なら OS の既定のホームを使い、空文字や相対パスなら処理を中止する。
実行ファイルと計画は信頼できるものを使い、PR 内の変更や外部から受け取った値を無確認で実行しない。

```bash
usagi session --json agents
usagi session --json resume-inventory
gh workflow list --repo owner/project
gh run view RUN_ID --repo owner/project --json jobs
```

次の例を自分専用の `~/ci-plan.json` に保存し、対象の値に置き換える。ジョブ名は GitHub が表示する完全な名前を使う。

```json
{
  "repo": "owner/project",
  "pr": 42,
  "workflow_id": 7,
  "jobs": ["Rust lint", "Rust full test"],
  "max_attempts": 2,
  "session": "dev",
  "workspace_id": "11111111-1111-4111-8111-111111111111",
  "session_id": "22222222-2222-4222-8222-222222222222",
  "agent_id": "33333333-3333-4333-8333-333333333333",
  "continuation": "44444444-4444-4444-8444-444444444444"
}
```

| 設定 | 確認する値 |
|---|---|
| `repo` / `pr` | `origin` と同じ GitHub リポジトリと開いている同一リポジトリ内の PR 番号。fork は対象外 |
| `workflow_id` / `jobs` | 許可する 1 つの workflow の数値 ID と失敗時に依頼するジョブ名の一覧 |
| `max_attempts` | PR ごとの上限（1〜3） |
| `session` | `agents` の `session_name` に表示される[セッション名](../document/01-overview.md#session-command) |
| `workspace_id` / `session_id` | `agents` の workspace と対象行の `runtime.session_id` |
| `agent_id` / `continuation` | 同じ行の Agent と会話の ID。`resume-inventory` の `resumable` に同じ会話の利用可能な target が 1 件必要 |

再開先には [非対話再開](../document/04-ipc.md#provider-conversation-resume-request) に対応する Codex 0.178.0 以降または AGY を使う。
対象セッションの全行が `sleeping`、`exited`、`reclaimed` のいずれかであることを確認する。
`interrupted` はプロセスの所有者を特定できない場合も含むため、同じセッションの別の Agent であっても依頼を止める。
待機中の再開可能な Agent は `usagi session sleep dev` で明示的に停止できる。既存の Agent は自動停止しない。

## 確認と依頼

```bash
usagi ci-followup ~/ci-plan.json
usagi ci-followup ~/ci-plan.json --apply
```

既定の dry-run も GitHub API と [session CLI](../document/01-overview.md#session-command) を参照する。
CLI が daemon を起動する場合がある。依頼の送信と台帳への記録は行わない。
セッション照会と再開には、起動した `usagi` と同じ実行ファイルを使う。
計画は 1 MiB までの JSON とし、重複キーは許可しない。各子プロセスの実行時間は 30 秒、
標準出力と標準エラーの上限はそれぞれ 16 MiB であり、超過すると処理を停止する。

1. `.usagi/sessions/<session>` が同じリポジトリの clean な作業ツリーで、
   `usagi/<session>` と PR head のブランチ名・コミットが一致することを確認する。
   `git status` に変更が表示されなくても、追跡ファイルに `assume-unchanged` または
   `skip-worktree` が設定されている場合や、競合が未解決の場合は操作を中止する。
2. この head と PR に対応する指定 workflow の最新 `pull_request` run が完了して失敗したとき、
   最新 attempt の許可済みジョブから失敗した 1 件を選ぶ。run や job の一覧が 100 件を超え、全件を取得できない場合は停止する。
3. `eligible` に続くコミット、run ID、job ID を確認する。`--apply` は CI・PR・作業ツリーを再照合し、
   予約直前に Agent の停止状態と再開先が引き続き条件を満たすことを確認する。
   daemon が発行した同じ target をそのまま `resume-exact --headless-prompt` に渡す。
4. `accepted` は依頼の受理を表す。修正内容・テスト結果を確認してから、[追加修正の手順](workflow.md#追加修正既存-pr-に変更を重ねるとき) に従う。

プロンプトは固定文と検証済みのコミット・数値 ID だけで構成する。PR 本文やジョブ名、ログ、認証情報は転記しない。
Agent は従来の権限で実行され、調査時にログを読むことがある。実行中のブランチ操作や別の自動化による同時編集を避ける。
GitHub とローカルの確認から再開までを一度にロックすることはできない。

## 重複防止と失敗時の扱い

`~/.usagi-ci-followup/` にリポジトリと PR 番号ごとの私有ディレクトリを作り、ロック中に head SHA 名の空ファイルを
送信前に 1 件作る。旧 Python 版の台帳もそのまま引き継ぐ。同じ OS ユーザーの同じホームディレクトリ内で、同一 head は CI を再実行しても 1 回までである。
失敗や通信断で受付結果が不明な場合もこの 1 回を消費する。台帳を消して再試行せず、Agent の履歴と作業ツリーを確認する。

`no eligible failure` は対象の失敗が見つからないことを示す。`already reserved or attempt limit reached` は
同じ head の予約済み、または PR の上限到達を示す。どちらの場合も新たな依頼は行わない。
