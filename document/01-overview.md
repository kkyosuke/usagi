# 1. プロジェクト概要

> [ドキュメント目次](README.md) ｜ 次へ → [2. アーキテクチャ](02-architecture.md)

## 目次

- [usagi とは](#usagi-とは)
- [設計方針](#設計方針)
- [現在の実装状態](#現在の実装状態)
- [入口面](#入口面)
  - [CLI](#cli)
  - [利用量レポート](#利用量レポート)
  - [孤立資源の削除](#孤立資源の削除)
  - [Memory の履歴と復元](#memory-の履歴と復元)
  - [daemon command](#daemon-command)
  - [session command](#session-command)
- [実行モデル](#実行モデル)
- [仕様の読み分け](#仕様の読み分け)

## usagi とは

`usagi` はセッション・worktree オーケストレータである。リポジトリごとに隔離された
worktree（セッション）を作り、複数の AI エージェント・シェルを並行して走らせ、
作業の委譲から PR の作成・マージまでのループを回す。

## 設計方針

PTY 所有を daemon に移し、TUI は daemon が所有する端末に attach するクライアントとして構成する。
コードの構成は [2. アーキテクチャ](02-architecture.md) を正本とする。

## 現在の実装状態

usagi は 1 つの daemon process で複数 workspace を tenant として扱い、workspace root と各 session の
Agent / generic terminal PTY を所有する。TUI、CLI、MCP は daemon の client であり、session 一覧、実行中
runtime、PR、terminal stream を daemon の snapshot と event から表示する。TUI を閉じても daemon-owned
process は継続し、再接続時は durable identity によって同じ resource へ attach する。

Workspace は複数の project tab として同時に開ける。各 workspace は root scope と managed session を持ち、
session は `.usagi/sessions/<name>/` の隔離 worktree である。Claude、Google Antigravity CLI（`agy`）、OpenAI Codex と通常の
shell を同じ pane model で起動できる。画面、キー操作、設定 UI の正本は [3. TUI](03-tui.md) とする。

## 入口面

### CLI

以下が人間向け CLI command tree の正本である。オプションの排他・必須条件を含む parser の最終的な
実行契約は `usagi --help` と各 subcommand の `--help` が返す。表にない positional argument は受理しない。

| コマンド | 動作 |
|---|---|
| `usagi` / `usagi hop` | Welcome TUI を開く。`hop` は互換用の非表示 alias |
| `usagi open [path]` | workspace を登録して TUI で開く。省略時はカレントディレクトリ |
| `usagi config` | Global Config TUI を開く |
| `usagi memory-history <command>` | workspace の [Memory の履歴と復元](#memory-の履歴と復元) を管理する |
| `usagi doctor [--fix]` | 必要ツール、settings、既存 daemon を診断し、daemon / Agent lifecycle 以外の修復可能項目だけを修復する |
| `usagi daemon restart [--restart-agents] [--force]` | daemon を入れ替える。`--restart-agents` は実行中の Agent も中断して同じ会話から作業を続行する。再開条件は [daemon の Agent 更新](05-daemon.md#daemon-restart-による-agent-integration-更新) を参照する |
| `usagi clean [--dry-run\|--apply [--force]]` | 孤立 workspace data、worktree、branch、process、capacity claim を照合する。既定は dry-run |
| `usagi clean --forget <PATH> [--dry-run\|--apply]` | [指定したプロジェクトの管理データ](#プロジェクトを指定して管理データを削除する)だけを確認する。`--apply` で削除 |
| `usagi update [-v \| --select-version] [--restart-agents]` | 最新 release、または `-v` / `--select-version` で選択した release へ更新する（[利用手順](12-installation.md#更新)） |
| `usagi completion <shell>` | shell 補完スクリプトを標準出力へ生成する（[設定例](12-installation.md#shell-補完)） |
| `usagi usage --input <project/session/agent=path>...` | [利用量レポート](#利用量レポート) を JSON で出力する |
| `usagi version` / `usagi --version` | 配布 version を表示する |
| `usagi daemon [command]` | daemon process lifecycle を操作する |
| `usagi session [--json] <command>` | daemon-owned session lifecycle / resume / prompt を操作する（`--json` で raw JSON 出力） |
| `usagi session-workflow <plan> [--apply [--complete <SESSION=SHA>\|--confirm-delivered <SESSION>]]` | [セッション間の依存関係](../.agents/session-workflow.md) を確認する。`--apply` で依頼の送信や承認の記録を行う |
| `usagi ci-followup <plan> [--apply]` | [指定した PR の CI 失敗](../.agents/ci-followup.md) を確認する。`--apply` で同じ Agent に修正を依頼する |
| `usagi session-checkpoint <command>` | [Git 作業のチェックポイント](../.agents/session-checkpoint.md) を保存・一覧表示する。保存時は `--include` で未追跡ファイルを指定できる。復元時はパッチを検査してから新しいセッションを作成する |

`usagi mcp` と Agent integration 用 hook command は配布バイナリに含まれるが、人間向け help には表示しない。
MCP の起動、公開 tool、認証、daemon への反映経路は [7. MCP サーバ](07-mcp.md) が正本である。

### 利用量レポート

`--input` ごとにプロジェクト・セッション・Agent のラベルと、1 会話分の時系列順の JSONL ファイルを指定する。
ラベルは利用者が付ける。daemon やホームディレクトリからの自動収集は行わない。
次の例はリポジトリ内の [Codex](../crates/cli/tests/fixtures/usage/codex.jsonl) と
[Claude](../crates/cli/tests/fixtures/usage/claude.jsonl) のサンプルを架空の単価で集計する。

```bash
usagi usage \
  --input app/build/worker=crates/cli/tests/fixtures/usage/codex.jsonl \
  --input app/build/reviewer=crates/cli/tests/fixtures/usage/claude.jsonl \
  --group-by session --period all --budget-cents 1 \
  --rates '{"codex/model-a":[100,10,0,500],"claude/model-b":[200,20,250,1000]}'
```

| 指定 | 意味 |
|---|---|
| `--group-by` | 既定の `detail` はラベル 3 項目と provider/model 別。`project`、`session`（プロジェクト内）、`agent`（同名を合算）、`model`（provider/model）でも集計できる |
| `--period` | `all`（既定）、`day`、`week`（月曜始まりの ISO 週）、`month`。境界は UTC |
| `--rates` | provider/model ごとに通常入力・キャッシュ読取・キャッシュ作成・出力の順で 100 万トークン当たりの整数セント（USD）を指定する |
| `--budget-cents` | 各期間・グループの推定料金が指定セント以上なら、実行時の JSON に `budget_reached: true` を返す |

例の `app/build` の実測値は通常入力 4,100、キャッシュ読取 2,500、キャッシュ作成 200、出力 1,250 トークン。
`estimated_usd` は `"0.01150000"` となり、1 セントの予算に到達する。推定料金は実際の請求額とは異なる場合がある。
単価が一部でも欠けると推定料金と予算判定は `null`、予算未指定時は判定が `null` になる。

Codex は `session_meta` と `turn_context` を含む記録を使い、`event_msg` の `token_count` を読むたびに
累計の増分をその時点のモデルと日時に計上する。入力からキャッシュ読取を分離し、推論分は出力に含める。
Claude は `assistant` の `message.usage` を使い、同一 `message.id` は最後の記録を採用する。
同一会話の二重指定、実測値を取得できないファイル、16 MiB 以上の行はエラーになる。
集計結果と会話 ID はファイル全体の検証後に反映する。日時の不備やトークン数のオーバーフローで
失敗した場合も、記録を修正して同じ会話 ID で再試行できる。
集計範囲は指定した記録に限られる。会話途中からの抜粋や履歴が重複する分岐は避ける。

### プロジェクトを指定して管理データを削除する

`usagi session list` など CLI だけで利用したプロジェクトには、TUI の Projects に登録がなくても daemon にセッション情報が残ることがある。
同じパスに別のプロジェクトを置いて以前の記録が原因で開けないときは、対象のルートで `usagi clean --forget .` を実行する。
別の場所からは `usagi clean --forget <PATH>` で対象のルートを指定する。相対パスの基準はカレントディレクトリである。
記録したルートとの一致を確認できないパスや、シンボリックリンク、`..` を含む指定は受け付けない。

既定と `--dry-run` は確認のみで、対象パス、TUI 登録の有無、セッション数、workspace 設定を削除できるかを表示する。
対象を確認したら、同じパスを指定して `usagi clean --forget <PATH> --apply` を実行する。
daemon が使用中の場合は、ほかのプロジェクトへの影響を確認し、`usagi daemon stop` で停止してから再試行する。

削除範囲は指定した 1 件の全セッション、Memory、履歴などの usagi 管理データと、登録があればその登録である。
元のプロジェクトと確認できた場合だけ、対象モードの workspace 設定やメモも削除する。置き換え先のファイル、
ソースコード、Git ブランチ、worktree は残す。`--forget` では通常の孤立資源の整理を行わず、`--force` は併用できない。

### 孤立資源の削除

CLI の `usagi clean` はカレントディレクトリに限らず、data home の登録・lifecycle と Git の状態を照合する。
`--apply` は安全な候補を削除し、dirty worktree や未マージ branch などの保護対象は `--force` の併用時だけ削除する。
Git resource の workspace fence を取得できる場合は CLI が直接削除し、稼働中 daemon が保持している場合は
その daemon へ選択済みの resource だけを依頼する。daemon の停止やロックの無視は行わない。
接続先が対象を限定する cleanup に対応していなければ、読み取り確認の段階で拒否して daemon の更新・再起動を案内する。
どの generation にも説明されない capacity claim も候補にする。解放条件は
[5. daemon](05-daemon.md#説明されない-claim-の回収) が正本である。

workspace root が Git repository でない mirror 構成では、配下の nested repository ごとに worktree 登録と
`usagi/<name>` branch を照合し、候補の行に repository の path を表示する。対象 repository の決め方は
[orphan Git resource の棚卸し](05-daemon.md#orphan-git-resource-の棚卸し)が正本である。

削除対象外の worktree で checkout されている branch は候補に含めない。これには別の場所にある session の
submodule worktree も含まれる。対象 worktree と branch はこの順に処理し、worktree が残っていれば Git が branch
削除を拒否する。daemon は削除直前にも lifecycle を再照合し、登録中 session を保護する。
TUI の cleanup と自動回収は [3. TUI](03-tui.md) を参照する。

### Memory の履歴と復元

履歴は workspace ごとに**既定で無効**である。削除した内容や秘密情報も平文で残るため、保存してよい
workspace だけで明示的に有効にする。対象の workspace またはその配下の session で実行する。
未登録なら先に `usagi open` で登録する。
親子の workspace が登録されている場合、履歴操作と手動の `usagi mcp` は現在地に最も近い登録を使う。
その登録の `root.json` や `sessions.json` が欠落・破損している場合や、両者が別の workspace を指す場合は
処理を中止し、親の Memory にはアクセスしない。

| コマンド | 動作 |
|---|---|
| `usagi memory-history enable` | 以降の更新・削除の直前の版を workspace 全体で最新 20 件まで保存する |
| `usagi memory-history list` | 新しい順に版 ID、退避日時、名前を表示する。本文は表示しない |
| `usagi memory-history restore <id>` | 削除済みの Memory を元の名前で復元する |
| `usagi memory-history restore <id> --as recovered-note` | 元の名前が使用中なら、未使用の小文字の slug を指定して別名で復元する |
| `usagi memory-history disable --purge` | 履歴の保存を停止して保存済みの全版を削除する。現在の Memory は維持する |

履歴の対象は [TUI](03-tui.md#memory-の検索) と [MCP](07-mcp.md) からの共有ストアへの更新・削除である。
手作業でのファイル変更や初回作成は記録しない。保存先は daemon data home の
`agent-memory/<workspace-id>/.usagi/memory/.history.json` で、所有者だけが読み書きできる。
退避に失敗した場合、更新・削除は実行しない。退避後に更新・削除が失敗した場合も直前の版が残ることがある。

復元はストアの書込ロック下で既存の宛先を拒否し、作成日時と関連名を維持して更新日時を復元時刻にする。
元のファイル名と本文の `name` が異なる場合は `--as` が必要になる。復元には通常の Memory 保存上限が適用される。

### daemon command

| コマンド | 動作 |
|---|---|
| `usagi daemon` / `usagi daemon start` | detached daemon を冪等に起動する。稼働済みならその daemon を維持する |
| `usagi daemon status` | active daemon と保持中 tenant の状態を表示する |
| `usagi daemon retire <path> [--force]` | 指定 workspace tenant を解放する。live runtime は `--force` なしでは解放しない |
| `usagi daemon stop [--force]` | daemon を停止する。live runtime は `--force` なしでは停止しない |
| `usagi daemon restart [--restart-agents] [--force]` | daemon を入れ替える。generic live PTY は seamless rollover で維持する。live Agent は通常拒否し、`--restart-agents` で中断・exact resume・作業続行する |
| `usagi daemon replace [--force]` | 現在 daemon の artifact replacement を明示的に要求する |
| `usagi daemon install-service` | macOS LaunchAgent / Linux systemd user service を登録する |
| `usagi daemon uninstall-service` | 登録済み user service を削除する |

`restart` / `replace` の handoff、force、failure contract は
[5. daemon#planned replacement](05-daemon.md#planned-replacement)を正本とする。

### session command

`usagi session` 配下の全 subcommand は `--json` を受け付け、daemon 応答を raw JSON で出力できる。

ここがセッション名の規則の正本である。セッション名は ASCII 英数字・`-`・`_` の 1〜64 文字で、
先頭にも `-` と `_` を使える。CLI で `-` から始まる名前を位置引数にするときは、
オプションの後に `--` を置いてから名前を渡す（例 `usagi session create -- -dev`）。

| コマンド | 動作 |
|---|---|
| `usagi session list [--json]` | 現在の workspace の managed session 一覧を表示する（既定は人間向け表形式、`--json` で snapshot JSON） |
| `usagi session overview [--json]` | 全 managed session の lifecycle、Agent の状態、変更パス数と、複数の session が変更したパスを表示する（[集計方法と上限](04-ipc.md#managed-session-request)） |
| `usagi session create [name] [--role <id>] [--base <ref>] [--pr <ref> \| --issue <ref>] [--json]` | managed session を作り、作成された session 名（および PR/Issue 元情報）を表示する。`--pr` / `--issue` 指定時は `name` 省略可（PR/Issue から命名・初期メモ投入、`--pr` は `origin` から PR head を取得して base にする） |
| `usagi session remove <name> [--force [--purge-orphan]]` | managed session の削除を daemon に要求する。診断済み integrity orphan の破棄には両 flag が必要 |
| `usagi session sleep <name> \| --all` | 再開可能で idle な Agent の process / PTY を止め、session と会話履歴を保持する。`--all` は keep-alive 保護中を除く全 available session の対象 Agent をまとめて sleep する |
| `usagi session keep-alive <name> [--off]` | 対象 session の keep-alive 保護を設定・解除する。保護中の session は自動 sleep / 自動 close と `session sleep --all` の対象外になる |
| `usagi session agents` | 現在の workspace の Agent runtime を session 名・状態・作成元・起動履歴とともに JSON で列挙する |
| `usagi session cache [--apply \| --status]` | 成果物の計測・回収を背景処理に渡す。`--status` で進捗・容量・回収候補・完了結果を確認する |
| `usagi session resume-inventory [workspace-id]` | root / session の再開候補を列挙する（`workspace-id` 省略時は現在の workspace を自動解決する） |
| `usagi session resume-exact <target-json>` | inventory が返した secret-free target を完全一致で再開する。AGY と Codex 0.178.0 以降は `--headless-prompt <prompt>` で新しい turn を非対話実行する |
| `usagi session prompt <name> <prompt> [--mode live\|queue]` | live Agent へ prompt を配送する（既定 `live` は live Agent が無ければ失敗し、`--mode queue` は準備完了時の配送キューへ積む） |

`session` と手動起動した `mcp` は daemon が停止中なら自動起動する。未採用 repository は、その
repository root から実行した場合だけ tenant として adopt する。cwd、workspace fence、session identity の契約は
[4. daemon IPC#workspace fence](04-ipc.md#workspace-fence) と [5. daemon](05-daemon.md) を正本とする。

## 実行モデル

```text
human ── TUI / CLI ──┐
                     ├── daemon ── workspace/session state, Agent, PTY, PR
agent ── stdio MCP ──┘
```

- daemon は managed lifecycle と live runtime の単一書き手である。
- client は daemon が発行した workspace / session / worktree / terminal / operation identity を使い、名前や
  path だけから effect 対象を推測しない。
- daemon-provisioned memory は Git 追跡外の workspace store を使う（手動 MCP は cwd root の互換経路）。
  Markdown source が権威で、derived index は再構築可能である。
- settings は Global と Workspace の2層、role catalog は Global / Workspace / repository の合成で解決する。
- 非対話環境では TUI entry の1フレームを出力して終了し、Doctor は診断結果と終了 status を返す。

## 仕様の読み分け

| 知りたいこと | 正本 |
|---|---|
| クレート、依存方向、永続化、CLI dispatch の実装境界 | [2. アーキテクチャ](02-architecture.md) |
| 画面遷移、キー、pane、project tab、settings UI | [3. TUI](03-tui.md) |
| wire、identity、fence、request / event、transport | [4. daemon IPC](04-ipc.md) |
| session / terminal / Agent lifecycle、daemon generation | [5. daemon](05-daemon.md) |
| 開発・品質・ドキュメント規約 | [6. 開発規約](06-conventions.md) |
| MCP method、tool、resource、認証 | [7. MCP サーバ](07-mcp.md) |
| coverage exclusion の管理 | [8. coverage exclusion inventory](08-coverage.md) |
| 子プロセスへ渡す環境変数 | [9. 環境変数設定](09-env.md) |
| session role と prompt 合成 | [10. session role](10-session-roles.md) |

設計提案、採用理由、却下案は [proposals](proposals/README.md) を参照する。
proposal は現在仕様の正本ではない。
