# セッション間の依存関係と差分レビュー

> [作業手順の目次](README.md) ｜ [開発ワークフロー](workflow.md)

`usagi session-workflow` は、既存の [session CLI](../document/01-overview.md#session-command) を使い、
人が承認した成果に依存する依頼をまとめて送る。別セッションへのレビュー依頼は利用者が明示した場合に限る。
[PR 作成後のレビュー手順](workflow.md#実装依頼の完了条件) は別途実施する。

## 目次

- [計画を作る](#計画を作る)
- [依頼と完了承認](#依頼と完了承認)
- [停止時の確認](#停止時の確認)

## 計画を作る

Unix 環境で信頼できる `git` と `usagi` を PATH に置く。Agent の確認と配送には実行中と同じ `usagi` バイナリを使う。
`HOME` は絶対パスで指定する。未設定なら OS の既定のホームを使い、空文字や相対パスなら処理を中止する。
ワークスペースのルートで `usagi session --json agents` を実行し、各セッションの
`session_name`、`runtime.session_id`、`agent_id` と共通の `workspace_id` を確認する。
依頼先には、起動直後の `live` かつ `reported_phase: ready` の Agent を 1 人ずつ用意する。
同じセッションに `interrupted` の記録がある場合も、他の Agent の稼働状態を確定できないため停止する。
CLI が名前で配送するため、照合から配送までの間にセッションや Agent を入れ替えない。
ID を指定した原子的な配送はできない。

次の例を自分専用の `~/plan.json` に保存し、ID と `base`（共通の起点を示す `git rev-parse main` の出力）を置き換える。
`flow` は ASCII 英数字で始まる 1〜64 文字の ASCII 英数字・`-`・`_` に限り、このユーザーの全ワークスペースで一意にする。
タスクのキーには[セッション名](../document/01-overview.md#session-command)を使う。
名前が `-` から始まる場合は `--complete="-dev=$head"`、`--confirm-delivered=-dev` のように `=` で指定する。

```json
{
  "flow": "api-change-1",
  "workspace_id": "11111111-1111-4111-8111-111111111111",
  "base": "0123456789abcdef0123456789abcdef01234567",
  "tasks": {
    "dev": {
      "session_id": "22222222-2222-4222-8222-222222222222",
      "agent_id": "33333333-3333-4333-8333-333333333333",
      "needs": [], "brief": "API の入力検証を追加し、テストしてコミットする。"
    },
    "docs": {
      "session_id": "44444444-4444-4444-8444-444444444444",
      "agent_id": "55555555-5555-4555-8555-555555555555",
      "needs": ["dev"], "brief": "承認済みの差分に合わせて利用例を更新し、コミットする。"
    },
    "check": {
      "session_id": "66666666-6666-4666-8666-666666666666",
      "agent_id": "77777777-7777-4777-8777-777777777777",
      "needs": ["dev"], "review": "dev"
    }
  }
}
```

`needs` の全件が承認されると依頼対象になる。依存関係が同じ深さならセッション名の昇順で処理する。
`review` には依存先のうち `brief` を持つ 1 件を指定する。
計画は人が内容を確認する。`brief` は Agent への指示で、プロセスの引数にも現れるため秘密を含めない。
CLI は設定からシェルコマンドを実行せず、差分本文も送らない。Agent は従来の権限で指示を実行する。

## 依頼と完了承認

```text
dev への依頼 → 人が成果を確認して承認 → 次の --apply ┬→ docs への依頼
                                                     └→ check へのレビュー依頼
```

リポジトリのルートで順に実行する。既定は計画の循環・依存先と台帳だけを検査する dry-run で、
Git や daemon を呼ばない。`eligible` は依存関係を満たした候補を示す。送信や記録には `--apply` を省略せず指定する。
`--a` などのオプションの短縮形は受け付けない。

```bash
usagi session-workflow ~/plan.json
usagi session-workflow ~/plan.json --apply
```

`dev` の回答、テスト結果、差分を確認する。意図した成果が完成している場合だけ次を実行する。
`--complete` は承認の記録だけを行う。後続依頼には別の `--apply` が必要になる。

```bash
head=$(git rev-parse refs/heads/usagi/dev)
usagi session-workflow ~/plan.json --apply --complete "dev=$head"
usagi session-workflow ~/plan.json --apply
```

承認には同一 Agent の `ended` 報告と人の確認が必要である。通常の作業では
`usagi/<name>` の HEAD が依頼時点から進み、起点との間に変更があることも確認する。
後続の Agent には承認済み SHA を渡す。マージや cherry-pick は行わない。
レビューでは `base` と承認済み SHA の間の差分を、Git の置換オブジェクト、外部 diff、textconv を無効にして確認するよう依頼する。
レビュー結果に問題がなければ同じ SHA を使って `--apply --complete "check=$head"` を指定する。

## 停止時の確認

台帳は `~/.usagi-workflows/<flow>.json` に保存する。旧 Python 版の計画と台帳もそのまま引き継げる。
ユーザー・マシン・計画を固定して再実行する。
送信前に予約を保存し、正しい live 配送応答が得られた場合だけ送信済みにする。
途中で処理が止まっても既に送った依頼は取り消されない。別マシンや台帳消失後の重複は防げない。

| 状態 | 対応 |
|---|---|
| 計画不一致、ID 不一致、複数 Agent、稼働状態不明 | 元の計画と Agent 一覧を照合する。台帳を削除したり `flow` を変えて再実行したりしない |
| 配送結果が不明 | dry-run で対象を確認する。対象の会話に `[workflow api-change-1/dev]` が届いたことを確認した場合だけ、例では `--apply --confirm-delivered dev` を付けて配送だけを記録する。未達・不明なら止めたまま個別に対応する |
| 成果 SHA が変化、レビューで問題を検出 | 承認を止め、変更を確認する。承認済みの成果を差し替える場合は既存の依頼を整理した上で新しい計画を作る |

動作検証には `cargo test -p usagi-cli --lib workflow` を使う。テストは一時 Git リポジトリと専用の疑似 CLI を使う。
