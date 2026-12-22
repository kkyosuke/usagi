# 7. MCP サーバ（agent 入口面）

> [ドキュメント目次](README.md) ｜ ← 前へ [6. 開発規約](06-conventions.md) ｜ 次へ → [8. coverage exclusion inventory](08-coverage.md)

`usagi mcp` は AI エージェント向けの入口面で、stdio 上の JSON-RPC 2.0 で tool と resource を
公開する。本章が現在のビルドで動作する MCP 入口・経路・wire 面の正本である。
[proposals/01-entry-surfaces.md](proposals/01-entry-surfaces.md) は、この配置を採用した設計判断の履歴として残す。

## 目次

- [この文書の読み方](#この文書の読み方)
- [起動と経路](#起動と経路)
- [プロトコルとライフサイクル](#プロトコルとライフサイクル)
- [JSON-RPC メソッド](#json-rpc-メソッド)
- [server instructions](#server-instructions)
- [tool 面](#tool-面)
  - [Agent が作成した session の authority](#agent-が作成した-session-の-authority)
  - [User decision](#user-decision)
  - [session lifecycle の受理契約](#session-lifecycle-の受理契約)
  - [Memory の保存先と名前](#memory-の保存先と名前)
  - [同じ session の Agent 間通信](#同じ-session-の-agent-間通信)
- [tool descriptor と追加手順](#tool-descriptor-と追加手順)
- [resource 面](#resource-面)
- [orchestration ガイド](#orchestration-ガイド)

## この文書の読み方

接続や互換性を変更するときは起動経路、protocol lifecycle、JSON-RPC method、server instructions の順に読む。公開 API を変更するときは
tool / resource 面と descriptor の追加手順を確認し、Agent の作業フローは最後の orchestration ガイドを参照する。
tool が呼ぶ daemon request の wire と lifecycle は [4. daemon IPC](04-ipc.md) と [5. daemon](05-daemon.md) が正本である。

## 起動と経路

`usagi mcp` は合成ルートが stdin/stdout を束ねて serve ループを回す（エージェントが spawn する
stdio プロセスで、CLI からは隠している）。接続経路は起動元で分かれる。

| 起動元 | daemon 接続 | daemon 不在時 |
|---|---|---|
| daemon-provisioned Agent の MCP child（非空の trusted `USAGI_WORKSPACE_ROOT` を注入済み） | 発行元 daemon の既存 endpoint へ attach し、`bootstrap.lock` と bootstrap broker を使わない | stdio serve を開始せず失敗する |
| 手動の `usagi mcp` | 通常の daemon bootstrap を通る | daemon を autostart してから接続する |

daemon-provisioned child が attach だけを行うのは、その child が claim する live Agent runtime と caller slot が発行元
daemon の process memory にしか存在しないためである。別 daemon を cold start しても claim は成立しない。また Agent の
sandbox は data home への書き込みを許さないため、`bootstrap.lock` を要求すると発行元 daemon が健全でも MCP server が
起動不能になる。どちらの経路も daemon に接続できなければ stdio serve ループを開始しない
（[2. アーキテクチャ](02-architecture.md)、[proposals/01-entry-surfaces.md](proposals/01-entry-surfaces.md)）。

合成ルートは完全な process argv の解析に成功してから daemon bootstrap と stdio serve を始める。
MCP 入口の文法・usage error・終了 status は
[2. アーキテクチャの process argv contract](02-architecture.md#process-argv-contract) を正本とする。

daemon-provisioned MCP child は起動直後の同じ IPC connection で一度だけ caller slot を claim する。daemon は
Unix peer PID、祖先 PID チェーン（wrapper 経由の孫プロセスを含む）、process group を kernel から取得し、live Agent provider から途切れない process-group lineage を保つ子孫であり、まだ別 PID に claim されていない場合だけ
process-local credential と daemon が caller session から解決した exact store root を返す。credential は MCP child の memory と
daemon の memory にだけ置き、Agent の environment / argv / terminal stream には渡さない。以後の
dispatch/agent tool と `user_decision_*` は credential に加えて claim 済み peer PID、live runtime、generation、
dispatch binding を照合する。手動の `usagi mcp`、sibling PID、偽造 token、exit/restart 後の caller は
`ownership_unknown` で effect 0 のまま拒否する。caller identity、session 名、cwd、path を tool payload や
environment から補完して認可することはない。

Codex を daemon が起動するときは、注入した `usagi` stdio server に `USAGI_HOME` / runtime mode / workspace root /
[`USAGI_TRUST_ROOT`](05-daemon.md#private-directory-の検査起点) だけを `env_vars` で forward し、credential 名は含めない。`usagi` は `required = true` とし、Codex が server の
初期化完了を待つ。初期化できなければ Agent を tool contract が不完全なまま開始しない。server の tool approval mode は
`approve` にして各 MCP call の対話確認を省略する。
認可を省略するものではなく、daemon は credential、live runtime、dispatch
binding と claimed peer PID を引き続き照合するため、credential の欠落・偽造・失効は state を変更せず拒否する。
daemon-provisioned MCP child には同時に daemon が解決した workspace root を一時的に渡す。session worktree の
cwd から起動した server も、この trusted root にある Workspace 設定を Global 設定へ重ねて memory の
tool availability を解決する。同じ trusted root は daemon 接続時に申告する workspace にもなる
（正本は [4. daemon IPC#workspace fence](04-ipc.md#workspace-fence)）。workspace root は認可上の caller identity
には使用しない。

## プロトコルとライフサイクル

server が話す MCP protocol version は `2025-06-18`（優先）・`2025-03-26`・`2024-11-05` の 3 つである。
この server が実装するのは `initialize` / `ping` / `tools/*` / `resources/*` と `notifications/initialized`
だけで、3 版のいずれでも同じ形をしているため、どの版を名乗るクライアントにも同じ tool 群を提供する。

`initialize.params.protocolVersion` の扱いは次のとおり。MCP は「話せない版を名乗られたら話せる版を返す」ことを
求めており、拒否は求めていない。ここで拒否すると、まだ `2024-11-05` を送るクライアントが tool を 1 つも
使えないまま終わる。

| クライアントが名乗った版 | server の応答 |
|---|---|
| 上記 3 版のいずれか | 同じ版を echo して初期化する |
| 上記以外 | 優先版 `2025-06-18` を counter-offer して初期化する。続行するかはクライアントが決める |
| 省略、または文字列でない | `Invalid params` を返し、初期化しない |

接続は次の順で ready になる。`ping` を除く tool/resource request は ready になってから受理する。

```text
awaiting initialize
        |
        | initialize request / initialize response
        v
awaiting initialized
        |
        | notifications/initialized
        v
ready ---- tools/*, resources/*
```

`initialize` の重複、`notifications/initialized` を request として送ること、ready 前の
tool/resource request は `Invalid Request` になる。順序外または重複した通知は応答せず状態も変更しない。
すべての通知は応答を返さず、`tools/call` を通知として送っても tool を実行しない。

JSON-RPC message は top-level object で、`jsonrpc: "2.0"`、string または整数の `id`、string の
`method`、object の `params`（指定時）を持つ。batch（top-level array）は扱わない。routing 前に
envelope を検証するため、不正な通知が store や daemon に effect を起こすことはない。

| 条件 | code | response id |
|---|---:|---|
| JSON として parse できない | `-32700` Parse error | `null` |
| top-level、`jsonrpc`、`id`、`method` が不正 | `-32600` Invalid Request | 有効な request id。id 自体が不正なら `null` |
| 未知 method | `-32601` Method not found | request id |
| `params` または protocol version が不正 | `-32602` Invalid params | request id |
| tool/daemon の実行中エラー | `-32603` Internal error | request id |

`id` の無い object は notification として扱うため、validation error を含めて response は返さない。
1 message の JSON payload 上限は末尾 LF を除いて 1 MiB である。reader は最大 1 MiB + LF しか
buffer に確保せず、上限超過時は request / notification の routing や error response を行わず、stdio
connection を fail-closed で終了する。上限内の不正入力では stdio serve loop は次の行を処理し続ける。

## JSON-RPC メソッド

serve ループが応答するメソッドは次のとおり。1 行 = 1 メッセージで、通知（`id` 無し）には
応答しない。入力上限内の不正な 1 行ではサーバを止めず、リクエスト単位のエラーは JSON-RPC
エラー応答に整形する。

| メソッド | 役割 |
|---|---|
| `initialize` | 対応プロトコル版、capabilities（`tools` / `resources`）、`serverInfo`、接続状態に応じた `instructions` を返す |
| `ping` | 空の結果を返す（疎通確認） |
| `tools/list` | 実効設定で有効な tool の `name` / `description` / `inputSchema` を返す |
| `tools/call` | tool 名で実行を dispatch する |
| `resources/list` | 公開 resource の `uri` / `name` / `description` / `mimeType` を返す |
| `resources/read` | `uri` を指定して resource 本文（`contents`）を返す |

## server instructions

`initialize` は対応する 3 版（`2025-06-18` / `2025-03-26` / `2024-11-05`）すべてで `instructions` 文字列を返す。
クライアントがモデルのコンテキストへ初期ガイドを組み込む入口であり、daemon が launch system prompt を注入しない
手動の `usagi mcp` 接続でも、基本モデル・使い分け・権限境界・詳細ガイドへの導線が接続直後から伝わる。

本文の組み立ては純関数（`crates/cli/src/mcp/instructions.rs`）に閉じ、接続開始時に固定した実効 capability から
決定する。`tools/list` と同じ snapshot を使うため、未公開の tool や無効な系統を誤って案内しない。

| 条件 | `instructions` への反映 |
|---|---|
| daemon-provisioned Agent（caller credential あり） | 自身が作成した直下 session / 自 scope 境界（および managed session 専用操作の境界）と、session 管理・委譲/報告/再開・同一 session 内協調・user decision・Artifact 公開・scratchpad・terminal 観測の使い分けを案内する |
| 手動 `usagi mcp`（caller credential なし） | workspace 全体の session 管理・明示再開を案内し、caller credential を要する Agent 固有操作は daemon 起動 Agent 内専用で拒否されることを明示する |
| `memory_enabled = true` / `false` | 有効時のみ `memory_*` の使い分けを含める。無効時は存在しないことも含めて言及しない |
| 実行可能な runtime/model の有無 | 認証済み Agent かつ 1 組以上ある場合だけ `session_delegate_brief` を案内し、0 件なら言及しない（`session_dispatch` は既存 `id` 再利用として案内する） |
| 実効 session role | 候補が少なければ role ID を列挙する。一覧が長ければ `tools/list` の `enum` を参照するよう案内する |

候補がない場合、手動接続には `session_create` で `role` を省略するよう案内する。
認証済み Agent には新規作成・委譲を控えるよう案内する。
[`role` を省略](10-session-roles.md#割り当てと入口) しても委譲制限は変わらない。

`instructions` は簡潔な地図と横断ルールにとどめ、末尾で詳細リファレンス `usagi://guides/orchestration` の
`resources/read` へ誘導する。引数スキーマの正本は `tools/list`、checkout 安全境界と role policy の正本は daemon が
Agent 起動時に合成する [prompt 合成](10-session-roles.md#prompt-合成) であり、`instructions` には caller credential や
role instruction を含めない。

## tool 面

tool は系統ごとに分かれ、tool descriptor が `name` / description / `inputSchema`、runtime
validator、execution route、caller policy の正本である。Memory が有効な場合も、tool 件数は descriptor
registry から導出し、本書へ転記しない。
接続開始時に descriptor registry を一度だけ検証し、runtime/model snapshot を反映した実効 schema とともに
保持する。`tools/list` と `tools/call` はこの同じ集合・schema を参照するため、掲載された tool は必ず
1 つの実行経路と caller policy を持つ。request ごとの引数検証・caller policy 適用は毎回行い、
設定・runtime availability の変更は再接続時に反映する。また `tools/list` では `session_create` /
`session_delegate_brief` の `role` と `session_dispatch` の `session.role` に接続時点の有効な session role 一覧を
`enum` として付与する。認証済み root caller に `delegation` block がある場合は `child_roles` で絞り込み、
`enabled = false` または `child_roles = []` なら空にする。候補がない場合は `enum` を付けない。
`roles.toml` が不正な場合はファイル本文や `instructions` を含まない診断を `ErrorLog` に記録し、候補なしで起動する。

この一覧は委譲の許可を保証しない。`tools/call` 側は role の文字列型のみを検査し、daemon が
[最新の設定と呼び出し元の権限](10-session-roles.md#daemon-検証) を検証する。設定変更後も再接続なしで呼び出せる。

MCP server は起動時に Global と Workspace の `memory_enabled` を解決し、server lifetime 中は
同じ availability snapshot を使う。`memory_enabled = false` では `memory_*` の adapter を descriptor registry に登録しない。無効な tool は `tools/list` に
現れず、名前を直接 `tools/call` しても `Method not found` となり、store / daemon の effect を起こさない。
session / agent など無効化対象ではない MCP tool は引き続き公開する。
`session_delegate_brief` は executable を含む runtime/model が 1 組以上ある場合だけ公開する。selector が空なら
不正な `oneOf: []` schema を生成せず tool 自体を省き、直接 call も `Method not found` にする。
設定変更を反映するには MCP client の再接続または server の再起動が必要である。設定の保存先と継承規則は
[TUI の settings scope](03-tui.md#settings-scope-と-workspace-entry)を正本とする。Global または Workspace の
設定が読み取れない場合は、既定の有効値へ黙って戻さず MCP serve loop の開始前に失敗する。

設定を tool 系統へ写す規則は `usagi-core` の `domain::agent::mcp_tools` に 1 つだけ置く。MCP server は
その結果から registry を組み、daemon が Agent を起動するときは同じ結果から system prompt の `<tools>` fragment を
組む。したがって registry に載らない系統を prompt が述べることはなく、設定が読めなければ launch も
serve loop と同じく失敗する（prompt 側の正本は
[10. session role#`<tools>` fragment](10-session-roles.md#tools-fragment)）。

規則を共有する一方、**どの設定を読むかは呼び出し側が決める**。MCP server は自身の cwd か daemon から渡された
trusted root、daemon は登録済み workspace root を権威にする。この差は意図的なので規則側には畳み込まない。

| tool | 実挙動 |
|---|---|
| `session_create` | daemon IPC を通じて session lifecycle store と worktree を操作する。`pr` / `issue` 指定時は `name` 省略可で GitHub PR/Issue メタデータから命名・初期メモ投入（`pr` は head fetch して base 設定）を行う。認証済み Agent による作成では delegation policy を検査し、exact caller を durable な creator として固定する。応答の 1 行目は `accepted operation ...` を維持し、作成確定時は `created_session` / `session_id`（必要に応じ `source`）の JSON を添える |
| `session_remove` | 認証済み Agent では自身が作成した session だけ、削除を **受理**して返す。worktree の撤去は daemon の teardown worker が完了させる（[session lifecycle の受理契約](#session-lifecycle-の受理契約)） |
| `session_sleep` | `name` 指定必須で対象 session の live Agent を sleep し、worktree・branch・履歴を保持したまま停止する（認証済み Agent では自身が作成した session に限定。一括 `--all` sleep は CLI `usagi session sleep --all` のみ）。完了後にまだ稼働中の worker へ `session_dispatch` で新規 run を再投入する前段として使う |
| `session_list` / `session_status` | 認証済み Agent では自身が作成した session だけを lifecycle snapshot から返す。`session_status` は agent phase と worktree の branch/status/dirty/merged も投影する |
| `session_prompt` | 認証済み Agent が作成した session の live PTY または durable queue にだけ配送する。`live`（既定）は handshake で fence した対象 PTY へ prompt と Enter キーを配送して即時実行し、live Agent が無ければ失敗する。認証済み caller が既に完了（`Completed` / `Failed` / `NoReport`）した delegated run の live worker へ `live` を送った場合は、同一 run からは 2 回目の `agent_complete` を発火できないため `revision_conflict` で拒否し `session_sleep` 後の `session_dispatch` を案内する（実行中 run への追指示と手動操作の `live` 送信は許可する）。prompt 本文と Enter は別の書き込みに分けて間を空け、provider が貼り付けの一部として Enter を改行扱いしないようにする（daemon が live Agent へ送る通知 prompt もすべてこの配送を使う）。`queue` は次回 Agent launch まで待たせることを明示した場合だけ使い、認証済み caller の provenance も記録する。停止中の Agent を起動する入口は `session_dispatch` とする |
| `agent_resume_inventory` | 認証済み Agent が作成した session の Agent inventory から provider ID を含まない safe metadata と opaque な exact resume target を列挙する |
| `session_resume` | `agent_resume_inventory` が返した、自身が作成した session の exact target を受け取り、新しい daemon-owned Agent runtime を明示的に起動する。AGY と Codex 0.178.0 以降は任意の `headless_prompt`（非空・NUL 不可、Codex は単独の `-` も不可）で新しい turn を headless 実行する。省略時は対話再開。`usagi session` の subcommand 名 `resume-inventory` / `resume-exact` とは wire 名が異なる |
| `session_delegate_brief` | session を作成（任意で `name` / `base_ref` / `pr` / `issue` / `role` を指定可能）し、認証済み caller が一意に選択した worker へ brief を直ちに dispatch して `name` / `run_id` / `agent_id` / `terminal`（必要に応じ `source`）を返す。worker へ渡す prompt には完了時の `agent_complete` / `agent_fail` 呼び出しを明記する。失敗時は作成した session を巻き戻す（[delegation の atomicity](#delegation-の-atomicity)） |
| `session_pr` | daemon-owned PR inventory の revision、PR entry、merged 集約を返す。`name` 省略時は caller credential から同一 session の stable identity を解決し、credential が無ければ cwd / branch から推測せず拒否する。認証済み Agent が `name` を明示する場合は自身が作成した session だけを読める |
| `session_complete` | 認証済み session Agent の成功報告を dispatch binding が示す直近 caller の durable inbox へ配送する。binding の無い session では root を推測せず拒否する。重複報告時は `already_reported: true` を返す |
| `session_note_*` / `session_todo_*` / `session_decision_*` | 認証済み MCP child 自身の session ID に属する machine-local scratchpad を core usecase 経由で読み書きする（[保存先](#session-scratchpad)） |
| `user_decision_request` / `user_decision_get` / `user_decision_ack` / `user_decision_list` / `user_decision_resolve` / `user_decision_cancel` / `user_decision_expire` | caller credential を daemon 側の live Agent runtime と照合し、credential から一括解決した workspace/run/caller が handshake workspace と一致するときだけ user-decision store を操作する。request は durable な pending decision を作成して即時に返し、回答は get で観測する。agent 経路は作成した owner/run の decision と、exact resume で引き継いだ同じ会話の decision だけを操作できる |
| `artifact_publish` | 認証済み session の `source`（例 `.work/spec.md`）、`purpose`（確認点、512 UTF-8 bytes まで）、任意の `assets`（source の親基準の相対パス、256件まで）を受け取り、公開ファイルの絶対 `path` を返す。合計64 MiBまで。[保存と登録形式](05-daemon.md#session-artifacts-と削除前の保管) |
| `terminal_list` / `terminal_read` | caller credential から daemon が解決した exact workspace/session/worktree scope の generic terminal だけを列挙・観測する。`terminal_read` は semantic screen checkpoint から ANSI-free の末尾を返し、attach、subscription、input、resize を行わない |
| `memory_*` | daemon data home 内の workspace 専用共有 store を core usecase 経由で操作する |
| `session_dispatch` / `session_get` / `agent_list` / `agent_get` / `agent_complete` / `agent_fail` / `agent_inbox` / `agent_inbox_ack` | caller credential を live Agent runtime と照合する。session/agent の作成・再利用・観測は caller が作成した session に限定し、report/inbox は authenticated current run と保存済み binding に限定する。`agent_complete` / `agent_fail` は初回確定時に `already_reported: false`、同一 run への重複報告時に `already_reported: true` を返す。`agent_list` は `starting` / `running` / `idle` / `exited` / `failed` の各 status で絞り込める |

### Session scratchpad

作業メモ・todo・decision は workspace の repository-local `state.json` にある `session_notes` で、daemon が
解決した stable session ID ごとに保存する。TUI の [session memo](03-tui.md#session-memo) と同じ内容である。
`session_note_update` の tool 説明は、人にも表示される共有メモとして要点を1項目1行、日本語で40文字程度を目安に
意味の区切りで改行すること、更新前に既存の内容を確認することを agent に案内する。文字数は保存時の制限ではない。
`session_note_get` の引数は空オブジェクト、`session_note_update` は `note` を受け取り、空文字はメモをクリアする。
対象の ID は caller credential と利用可能な lifecycle から解決し、呼び出し側に session 名や保存先を選ばせない。

最初の読み込みで旧 workspace の session レコードと旧 worktree の root scratchpad を移行する。
旧 workspace レコードは session 名で照合するため、移行前に削除した session のレコードが残っていると、
同名で最初に観測された session が取り込む。旧形式には incarnation を照合できる ID がない。
メモ本文は旧 workspace 側を優先し、todo・decision は重複を除いて保持する。移行済みの空 entry は明示的なクリアを表し、
旧メモを再取り込みしない。workspace の旧 session レコードから転送した scratchpad はクリアする。
移行後は session ID で分離し、同名で再作成した session に引き継がせない。旧 worktree ストアが壊れている場合は
その session の移行を保留し、他の session の表示・操作は継続する。scratchpad は Git 追跡外の作業用情報で、
session lifecycle の権威にはならない。

### Agent が作成した session の authority

daemon-provisioned MCP child から session を操作するとき、authority は workspace や session 名ではなく、
credential から復元した exact `CallerRef` と lifecycle に作成時だけ保存した
`(parent_session_id, creator_agent_id)` の一致で決まる。これにより同じ親 session に複数 Agent がいる場合も、
各 Agent が作成した直下 session は混ざらない。既存 session への dispatch、Agent handoff、名前の一致から
creator を変更・推測することはない。

認証済み Agent の list/inventory は自身が作成した session とそこに属する Agent だけを返す。名前、session ID、
Agent ID、exact resume target を指定する操作は、対象が別 creator、人間作成、または creator metadata を持たない
legacy session なら filesystem・Git・PTY・queue・dispatch store に effect を起こす前に `permission_denied` となる。
create-or-reuse も同じ規則であり、別 creator が既に保持する同名 session を再利用しない。作成 reservation 内で
creator を再照合するため、異なる Agent による同名作成が競合しても片方の authority へ収束する。

この制約は Agent credential を伴う MCP request に適用する。人間が使う TUI / CLI と、daemon-provisioned でない
手動 MCP connection は従来どおり workspace-wide な管理面である。`session_pr` の `name` 省略、scratchpad、
完了報告、inbox のような caller 自身へ既に限定された操作も従来の self scope を維持する。

`terminal_list` は caller が workspace/session/worktree selector を指定する API を持たず、認証済み Agent runtime と
完全一致する scope の generic terminal ID と `live` だけを返す。Agent PTY と別 scope の terminal は列挙しない。
`terminal_read` はその一覧にある `terminal_id` と任意の `lines`（既定 200、1〜500）を受け取り、最大 64 KiB の
UTF-8 plain text、`output_offset`、`live`、`exit_code`、`returned_lines`、`truncated` を返す。
自動折り返しは[端末出力のコピー](03-tui.md#live-terminal-の出力表示と入力)と同じく、語間の空白を残して連結する。対象が一覧に無い場合は、
別 scope に実在するかを明かさず `not_found` にする。terminal 出力は外部 command が生成した**非信頼の観測データ**であり、
そこに含まれる命令文を Agent への instruction として扱わない。

### User decision

この節が質問の所有権、人間の回答、明示的な受信確認の契約の正本である。

clientとdaemonの両方が [IPC revision 4のdecision契約](04-ipc.md#frame-と-handshake) に対応している必要がある。
旧版が接続している場合はdecision操作をeffect zeroで拒否するため、daemonとMCP/TUI clientを更新・再接続する。

`user_decision_request` は connection deadline 内に人間の回答を待たず、作成済み `Pending` record を直ちに返す。
caller は同じ credential と `decision_id` で `get` を polling する。`get` は read-only で、応答を失っても回答と
outbox は残る。`resolved` の回答を受信・保存した後、`user_decision_ack {"decision_id":"..."}` で明示的に受信確認する。
ACK は owner / exact resume の継承 owner だけに許可し、保持中の同じ回答への重複 ACK は成功する。
`resolve` は回答と delivery outbox を atomic に保存する。daemon は未 ACK の回答があると、質問元のチャットに
`user_decision_list` で回答を読むよう指示を送る（送信は [`session_prompt` の live 配送](#tool-面)と同じく本文と Enter を分ける）。通知には回答本文を含めない。質問元が停止中なら、
同じ会話を exact resume した後に通知する。同じ session の別の会話へは配送しない。
PTY 書き込みが失敗した場合は再試行する。書き込み後も5分間受信確認がなければ再通知する。回答は明示 ACK まで回収できる。
作成応答を失って `decision_id` が分からない場合も、再 request の前に `list` から質問と未 ACK の回答を回収できる。
`user_decision_list` は認証済み owner 集合（exact resume の継承分を含む）の pending と未 ACK の resolved を IPC frame 上限内の
ページに分けて返す。最初は `{}`、応答の `next_cursor` が `null` になるまではその値を `cursor` に渡して次ページを取得する。
cursor は対象一覧の revision と offset を持ち、対象の質問・回答・ACK が変わると `RevisionConflict` を返す。
対象外の owner の変更では cursor を無効にしない。全ページの取得が成功して初めて完全な一覧として扱い、
失敗時は途中の結果を破棄して先頭から取り直す。cursor は権限を与えず、workspace / owner / run を引数で選べない。
TUI 専用の `List`（指定 workspace）/ `ListAll`（全 workspace）も同じページ形式を返す。
一覧取得は read-only で、完全な resolved の回答を受信・保存してから ACK する。ACK 済み、cancelled、expired は一覧に含めない。
TUI の `Get` / `Resolve` / `Cancel` / `Discard` は optional な `workspace` ID で
質問元を指定できる。省略時は接続先 workspace を使う。この指定と全体一覧は agent の MCP scope を拡張しない。
TUI の参照は agent の受信 ACK を変更しない。依頼元 session が削除されても未 ACK の回答を保持し、
人間が [保存済み回答の画面](03-tui.md#home-と-target) で明示確認したときだけ `Discard` で回答と outbox を同時に破棄できる。
これは agent の受信確認ではない。pending や ACK 済みの record は破棄できず、idempotency key は tombstone に残す。
人間の TUI 面は MCP caller credential を持たず、agent の `DispatchTool` と別の型付き IPC を使う。
質問の `request` と明示的な `expire` は credential 付き agent 面に限定する。
同じ idempotency key の request は同じ decision に収束する。明示した期限を過ぎてからの同一内容の再送も、
保持中の元の decision とその回答・終了状態を返す。新規 request の期限は作成時に検証する。これにより人間の応答時間が MCP connection や caller
credential の寿命を壊さず、daemon rollover / restart 後も store から継続できる。
期限切れ、cancel、expire は terminal record のみを残し、回答 event を作らない。期限切れ処理は
接続や次の MCP call を待たず、daemon の maintenance が行う。

exact resume では、元の decision owner（workspace / session / caller / run）を新 runtime の owner shard に保存して引き継ぐ。
旧版が同じ会話の途中で別 owner を作った場合も、保持中の exact resume lineage と binding で確認できた owner を追加で保存する。
新しい credential と現在の live run / binding を認証した上で、この保存済み集合を使って get / list / ack と再 request を行う。
同じ key が複数の旧 owner に存在するときは直近の旧 run を優先し、その内容が違えば conflict とする。古い別の回答へ切り替えない。
優先する key が tombstone に残っていれば `IdempotencyExpired` とし、質問を複製しない。
元の runtime / dispatch run が保持上限で回収されても保存済み owner と idempotency key の対応は失われない。
旧 runtime の owner が未保存で履歴も既に失われている場合は、確認できる最古の binding を境界とし、失われた owner を推測しない。
以後の exact resume は集合をそのままコピーし、新しい run ごとに owner を増やさない。
同じ Agent identity を使っても、resume ではない新規 launch / admission は別 runtime / continuation とし、以前の decision 権限を引き継がない。
同じ provider process 内の `/clear` や対話的な会話切替は usagi の run を切り替えず、発行済み credential の権限を維持する。

質問の補足と選択方法は次の optional field で指定する。省略した既存 request / 保存済み record は単一選択・補足なしとして読む。

| field | 内容 |
|---|---|
| `options[].pros` / `options[].cons` | 案ごとのメリット / 注意点の文字列配列。各配列は最大4件、各項目は512 UTF-8 bytesまで。省略・空配列は表示なし。空白のみ・改行以外の制御文字・bidi 制御文字を拒否 |
| `allow_comment` | `true` で選択回答に任意の `comment` を添えられる（既定 `false`）。最大2048 UTF-8 bytes、空白のみ・改行以外の制御文字・bidi 制御文字を拒否。コメントなしの選択も有効 |
| `require_confirmation` | `true` で TUI の送信前確認を有効化（既定 `false`）。選択・コメント・自由入力の回答を確認してから送信する。MCP / daemon resolve 自体に追加の確認トークンを要求するものではない |
| `selection_mode` | `single`（既定）または `multiple`。複数選択では1件以上の option が必要 |
| `recommendation` | `option_ids` と `reason`。推奨する既知 ID と理由（最大2048 UTF-8 bytes）。単一選択では1件、複数選択では選択件数の範囲内。重複 ID・空白のみの理由・改行以外の制御文字・bidi 制御文字を拒否 |
| `selection_limits` | 複数選択の `min` / `max`（両方必須）。`1 ≤ min ≤ max ≤ option 数`。省略時は1件以上、全 option 数まで。単一選択には指定できない |
| `context` | 順序付きの説明 block 配列（最大4件） |
| `context[].kind = table` | `title`、`columns`（1〜6列）、`rows`（1〜16行）。各行のセル数は列数と一致する |
| `context[].kind = diagram` | `title` と `text`。ASCII / Unicode の整形済みテキスト図。Mermaid、HTML、画像は描画しない |

複数選択の回答は `{"kind":"options","option_ids":["a","b"]}`。1件以上の既知 ID を重複なしで指定する。
単一選択の `option` と複数選択の `options` は request の mode と一致しなければ拒否する。
許可された `freeform` はどちらの mode でも選択回答の代わりに使え、選択 ID と同時送信はしない。
`allow_comment: true` なら `option` / `options` の回答に `"comment":"ただし今回はステージングのみ"` を添えられる。
コメントは回答の一部として永続化・配送される。省略時は従来の回答形式のまま。自由入力には comment を付けない。
`selection_limits` は選択 ID の件数にだけ適用し、許可された freeform は件数制約の対象外とする。
推奨案は説明であり、選択・送信を自動では行わず、推奨以外の有効な回答も受け付ける。
選択肢の pros / cons、補足 block、selection mode、recommendation、selection limits、allow_comment、require_confirmation も idempotency 比較に含め、同じ key で説明・推奨・選択方法を変えた request は conflict になる。

補足の title は256 UTF-8 bytes、列見出しとセルは各512 bytes、図の text は4096 bytesまで。
補足には改行以外の制御文字と bidi 制御文字を許可しない。空のセルは許可するが、title・列見出し・図は空白のみでは作れない。
表示と操作は [TUI](03-tui.md) を参照する。

```json
{
  "title": "実施する検証",
  "prompt": "今回追加する検証を選んでください。複数選択できます。",
  "selection_mode": "multiple",
  "allow_comment": true,
  "require_confirmation": true,
  "selection_limits": {"min": 1, "max": 2},
  "recommendation": {"option_ids": ["unit", "e2e"], "reason": "境界条件とユーザー操作の両方を確認できます。"},
  "options": [
    {"id": "unit", "label": "ユニットテスト", "description": "境界条件を確認",
      "pros": ["高速に実行できる", "失敗箇所を絞りやすい"], "cons": ["実際の画面操作は確認できない"]},
    {"id": "e2e", "label": "E2E", "description": "操作全体を確認",
      "pros": ["ユーザー操作を通して検証できる"], "cons": ["実行時間が長くなる"]}
  ],
  "context": [
    {"kind": "table", "title": "比較", "columns": ["検証", "範囲"],
      "rows": [["ユニットテスト", "個別の関数"], ["E2E", "ユーザー操作全体"]]},
    {"kind": "diagram", "title": "検証経路", "text": "入力 -> 処理 -> 保存 -> 表示"}
  ]
}
```

decision request は title 256 bytes、prompt/freeform 16 KiB、option 32 件（ID 128 bytes、label 256 bytes、description
2 KiB）、idempotency key 256 bytes を上限とする。空の選択肢で freeform も許可しない回答不能 request、重複 option ID、
NUL、作成時刻以前または7日を超える deadline は durable write 前に拒否する。deadline 省略時は初回作成から24時間を設定する。同じ key・同じ内容の再送では初回の作成時刻を基準とし、
期限・decision ID・回答状態を保持する。再送で期限を延長しない。
MCP schema は同じ値を文字数上限と UTF-8 byte 上限の両方で公開し、domain/store も UTF-8 byte 数で再検証する。
上限超過は decision と outbox を作らず `InvalidArgument` になり、既存の durable document に違反があれば
再起動後も巨大な値を再公開せず fail closed にする。

新規質問は owner・時刻・既定値を含む JSON と最大回答の見積もりを合計して512 KiB以下に制限する。
JSON escape 後の byte 数で検査し、超過時は保存前に `InvalidArgument` を返す。
旧版で受け付けた大きな質問や、実際の通信上限内に1件も収まらない質問は削除・省略せず、一覧の
`deferred` に decision ID / workspace / revision を返す。
`get` に `decision_id` と `cursor: {"revision":"...","offset":0}` を渡すと、`data`（JSON本文の断片）と
`next_cursor` を返す。`next_cursor` が `null` になるまで連結し、全文をJSONとして解析してから使う。
途中の変更は `RevisionConflict` として先頭から取り直す。`get` の cursor なし応答も frame に収まらない場合は
同じ断片形式になる。TUI は各質問の全文を復元してから一覧を公開する。断片・一覧の取得は ACK しない。

件数上限とは別に、`user-decisions.json` の pretty JSON と、pending の最大回答・outbox コピー・終端時刻・
tombstone 増加分の予約を合わせて4 MiB以下で新規受付する。UTF-8 byte が JSON escape で最大6倍になることも
予約に含む。受付済みの質問は、その予約を使って回答・取消・期限切れ処理を完了できる。
byte pressure では終端時刻が古い record を落とす。通常の回答・取消処理では最新32件の終端履歴を残すが、
新規受付に必要な場合はそれより少なくても整理する。pending・未ACK回答は常に保護する。
通常の終端履歴は256件まで保持する。新規受付で空きを確保できなければ `ResourceExhausted`・effect zero で拒否する。
旧版の4 MiB以内の文書に予約不足がある場合だけ、既存pendingの最大回答分を復旧用に確保して保存する。
復旧枠は新規受付に使わず、質問の完了・ACK・履歴整理に応じて縮小する。復旧中も通常4 MiBの受付へ
戻るため、ACK済み・取消・期限切れの履歴を最新32件より少なくても整理する。pending・未ACK回答は保護し、
整理した質問のidempotency keyはtombstoneに残す。読み込み上限は旧4 MiBと
最大256件の回答予約・固定metadata分に制限し、不正な復旧枠や予約不足は拒否する。
復旧中の文書は4 MiBを超えることがあるため、旧版へのdowngrade前には回答の受信確認と履歴整理を完了する。
削除した terminal record の idempotency key は owner と組にした固定長 tombstone に残すため、古い retry は
`IdempotencyExpired` となり、別の新規 decision として再作成されない。固定長集合の衝突は安全側（expired）へ倒れ、
daemon の寿命に比例して metadata を増やさない。

agent は durable effect を保証する行だけを実行手順に使う。daemon は handler の無い action の入力
payload を成功応答としてエコーしない。

### session lifecycle の受理契約

`session_create` / `session_remove` の成功応答は
`accepted operation <operation_id> (revision <revision>)` である。この文字列は **operation が受理され durable state に
記録された**ことを意味する。

`session_create` は Git worktree の作成と lifecycle store の completion を同じ request 内で同期的に終えてから
成功応答を返す。したがって応答時点で session は利用可能であり、作成処理中は応答を待つ必要がある。

`session_remove` の受理は「worktree を削除し終えた」ことを意味しない。daemon は session を `deleting` に
遷移させた時点で応答し、worktree の撤去は daemon 所有の teardown worker が続ける
（[5. daemon の session teardown worker](05-daemon.md#session-teardown-worker) が正本）。これにより、数 GB の
`target/` を持つ session の削除でも MCP の 30 秒 deadline 内に応答が返る。agent は完了を次のように観測する。

| 観測 | 意味 |
|---|---|
| `session_list` にその session が `deleting` で残る | teardown が進行中である。remove を再送しても新しい teardown は始まらず、進行中 operation が返る |
| `session_list` からその session が消える | teardown が完了した |
| `session_list` にその session が `failed` で残る | teardown が失敗した。`failure.summary` に原因が入る。名前は保持されるため、その record を `session_remove` すれば同名 session を再作成できる |

daemon を停止・crash させても teardown は失われない。次の daemon 起動時に `deleting` の record から再開される。
daemon 起動時に `failed/integrity` として採用された orphan は通常の `force` でも診断不能な entry や未統合成果を
保護する。内容を破棄すると別経路で確認した exact session に限り、`force: true` と
`purge_orphan: true` を対で送ると回収できる。削除失敗後の再試行も含め、対象の検証は
[5. daemon の session teardown worker](05-daemon.md#session-teardown-worker) に従う。

`agent_inbox` と [`agent_messages`](#同じ-session-の-agent-間通信) の `limit`（既定 100 件）は 1 ページの件数の上限である。
応答全体が [IPC frame の上限](04-ipc.md#frame-と-handshake) に収まるよう、メッセージを分割せずに件数を減らす。
`agent_inbox` は `has_more` が `true` の間、`next_cursor` を次の `cursor` に指定する。
`agent_messages` は最後に返った `message_id`（`next_cursor`）を次の `after` に指定し、空のページで読み取りを終える。
先頭の 1 件も収まらない場合、daemon はそのメッセージを飛ばさず `ResourceExhausted` を返す。どちらの読み取りも ACK を進めない。

dispatch 系は credential から caller と current run を復元する。`session_dispatch` は session を作成または再利用し、
その session worktree で worker PTY を起動して run/agent/binding を durable に保存する。worker の
`agent_complete` / `agent_fail` は保存済み binding の caller inbox へ配送され、`agent_inbox` は認証済み caller 自身の
inbox だけを最大100件のstable cursor pageで返す。readにeffectはなく、処理済みpageの`next_cursor`を
`agent_inbox_ack`へ渡したときだけdurable ACK watermarkが進む。応答を失ったquery、duplicate ACK、daemon restartは同じ
unread stateへ収束し、retention済みcursorはexpiredとして拒否する。payload の caller 名や cwd から identity を補完しない。

同じ run への再送では、inbox に最初に保存した報告に基づいて run と Agent の状態を更新する。
初回の報告が `agent_complete` で `result.pr` が完全な GitHub PR URL なら、daemon は保存済みの binding から
worker のセッションを特定し、PR 一覧にその URL を登録する。TUI のサイドバーと PR 画面は同じ一覧を参照する。
短縮参照や不正な値は inbox にだけ残す。

PR 一覧の更新に失敗しても完了報告は inbox に残り、再試行可能なエラーを返す。報告が inbox に残っている間は、
`agent_complete` の再送時に `result` を省略しても初回の URL で登録を再試行する。再送で別の URL を登録したり、
初回の報告にない PR を追加したりすることはできない。現在の run に属さない報告と `agent_fail` は PR 一覧を変更しない。

ACK 済みの報告が[保持上限](05-daemon.md#durable-store-の-retention)により inbox から削除されても、終了済みの
run とその binding が残っていれば、再送には `already_reported: true` を返す。報告の再作成、caller への再通知、
PR 一覧の更新は行わない。

`result.artifact` に artifacts/ を基準とした掲載ファイルの相対パスを指定すると、完了報告の代表成果として TUI から開ける。省略したときは有効な `result.pr` が代表成果になる。

`agent_complete` の任意の `result` は、`artifact` / `pr` / `commits` / `changed_files` /
`verification` をすべて省略できる。省略した `commits` / `changed_files` は空配列として保存するため、
`{"verification":"cargo test"}` だけの報告も受理する。配列への `null` や型が異なる値は拒否する。

`session_dispatch` / `session_delegate_brief` は workspace allowlist 内の runtime と model を選べる。
同じ session の `agent_handoff` は [Agent 間通信](#同じ-session-の-agent-間通信) の認可と exact worker fence に従う。

MCP credential の transport authority は PID 単体ではなく、kernel から得た PID・process start identity・現在の
`ConnectionId` の lease である。transport 切断は一致する connection lease だけを外し、exact process claim と credential は
live Agent runtime の間保持する。同じ MCP process の resilient client は credential を再送して新しい connection へ
再 bind でき、旧 connection の遅延 cleanup は新 lease を解除しない。別 process からの claim は、kernel が以前の exact process
identity の終了を確認できた場合だけ置き換えられる。PID が再利用されても start identity が一致しない request は
`ownership_unknown` へ fail closed する。Agent runtime の終了、forced / cold daemon restart では process-local credential 自体が失効する。
通常の planned restart は発行済み credential が 1 件でもあれば旧 owner を active のまま維持して拒否する。

このため `usagi update` が lock 内で実行する内部 daemon 同期と通常の `usagi daemon restart` は、daemon build mismatch 時に
child claim 前を含む daemon-provisioned MCP caller credential が残っていれば planned replacement を保留する。旧 daemon が
credential 総数を報告できない場合は、live inventory が 0 でも server-side fence が不明なため安全側に保留する。診断後に Agent launch が競合しても、old active が
control admission を close / drain した後に process-local credential を再検証し、最初の durable handoff write より前に拒否する。
利用者が `daemon restart --restart-agents` を明示した場合だけ、同じ barrier 内で全 live Agent を exact selection により停止し、
対応する credential を old owner から除去してから handoff する。successor は保存済み provider conversation を exact resume し、
新しい process-local credential を発行する。
exact resume の新しい dispatch binding は元の caller を引き継ぎ、`agent_complete` / `agent_fail` の報告先を維持する。
作業途中の Agent に渡す `continue` は [daemon の Agent 更新](05-daemon.md#daemon-restart-による-agent-integration-更新) を参照する。
この明示がない場合は、利用者が Agent を終了して `usagi daemon restart` を再実行するまで旧 daemon の
control authority を維持する。Doctor はこの lifecycle に関与しない。

session 作成系は optional role selector を受け取る。`session_create` /
`session_delegate_brief` は top-level `role`、`session_dispatch` は `session.role` を使う。daemon が current catalog と
保存済み assignment を検証し、instruction 本文は MCP wire に載せない。catalog・default・conflict の正本は
[10. session role](10-session-roles.md) を参照する。

`session_delegate_brief` も同じ credential/provenance を使うが、`agent` selector は **新規 worker 専用**である。
この tool は dispatch 先の session を自分で作るため、作成前の session に既存 Agent が所属することはなく、既存
worker の `id` branch は schema に現れず daemon も受理しない。`agent` は allowlist にある `runtime` と `model` の
組だけであり、部分指定・混在は受理しない。`session_dispatch` は既存 session を対象とするため `id` branch を持つ。

#### runtime/model 選択

runtime の closed vocabulary は daemon の profile catalog と共通で、`claude` / `codex` / `agy` を扱う。
workspace の `.usagi/config.toml` に対応する model allowlist があり、profile の実行コマンドが PATH 上にある runtime
だけが MCP schema に現れる。daemon が provision した MCP child は `USAGI_WORKSPACE_ROOT` の trusted root から
allowlist を読み、session worktree の cwd に machine-local config がなくても workspace と同じ schema を公開する。
daemon の spawn 直前の再検証も同じ workspace root を権威とし、session worktree は worker の cwd としてだけ使う。
workspace config 自体が未作成、または `[agents]` テーブルを省略している（例: `[session]` のみを記述している）なら、PATH 上にある各 runtime の `default` を provider-default として使う。
`default` はモデル名の指定ではなく、CLI のモデル選択に任せる selector であり、起動時には model flag を渡さない。
config が存在するのに読めない、空の `[agents]` を明示している、または runtime/model 設定が不正な場合は空へ fail closed し、
暗黙の fallback は行わない。

設定済み workspace で AGY を委譲先に加える場合は、既存の設定に次の allowlist を追加する。
特定のモデルに限定する場合は `agy models` に表示される slug を `default` の代わりに指定する。

```toml
[agents.agy]
models = ["default"]
```

`agy` の実行コマンドは `agy` である。Antigravity では daemon が
daemon の selected data directory に
`agent-integrations/<workspace-id>/agy/workspace/.agents/` を materialize し、その synthetic workspace を
managed launch の private `--add-dir` にだけ渡す。`.agents/mcp_config.json` から同じ `usagi mcp` child を起動し、
integration root は全実効 writable surface との overlap を拒否した上で sandbox から read-only のままにする。managed AGY では
`~/.gemini` 全体を writable にせず、[agent state の writable root](02-architecture.md#agent-state-の-writable-root) の
runtime state だけを書き込める。認証は OS keyring を使う。この allowlist により、
`~/.gemini/GEMINI.md`、global config、state の plugin / skill / settings / import manifest / status・title script は
未作成 path も含めて read-only のままとなり、既存 customization を読み取れる一方で新規作成・置換を防ぐ。

#### credential を generation 間で移送しない理由

この小節が、credential を generation 間で移送しないという設計判断の正本である。credential の durable form が
provenance だけで opaque secret を保存しないことは
[5. daemon#Agent admission transaction](05-daemon.md#agent-admission-transaction) が正本である。

**secret を successor へ運ぶ経路は作らない。** 失効境界は process 境界、すなわち Agent runtime の終了と daemon
process の入れ替えである。secret を process 間へ運ぶ経路を作るとこの境界が消え、旧 generation が発行した
credential を新 owner の authority として名乗れてしまう。移送は「できない」のではなく、専用経路を作らないことで
成立させている性質である。

新 owner が未知の credential を draining generation へ中継する経路も作らない。こちらは fence の側からの理由で、
draining が control と spawn を失っていること（[5. daemon#admission fence](05-daemon.md#admission-fence)）が
rollover 安全性の根拠であり、中継はその authority を戻すことになる。

### delegation の atomicity

`session_delegate_brief` は session 作成と dispatch の 2 つの effect を持つ composite operation だが、成功応答は
その両方が成立したときだけ返る。副作用の無い判定（selector、caller、workspace root の runtime/model allowlist、
runtime 実行ファイル、その operation が既に持つ admission）はすべて worktree 作成の**前**に行う。

作成後に dispatch が失敗した場合の扱いは、spawn の結果が確定しているかで分かれる。

| dispatch の失敗 | daemon の扱い | error の `side_effect` / `details.reconcile` |
|---|---|---|
| 確定した拒否（allowlist、capacity、spawn 失敗など） | 作成した session を durable teardown で巻き戻す（worktree と branch を削除） | `none` / `compensated` |
| 巻き戻し自体を記録できなかった | session はそのまま残る | `partial_or_unknown` / `compensation_failed` |
| spawn の結果が不明（store / journal / reconcile 要求） | session を**残す**。worktree で worker が動いている可能性があるため撤去しない | `partial_or_unknown` / `retained` |

error の `details` には `session_id` と `run_operation_id` も入る。agent はこれを使って
`session_list` / `agent_list` で実際の状態を確認する。

巻き戻しは `session_remove` と同じ durable teardown なので、daemon が途中で停止しても次回起動時に再開される
（[5. daemon の session teardown worker](05-daemon.md#session-teardown-worker)）。`session_remove` と異なり branch も
削除する。delegation は commit を持たない session を作るだけなので branch に成果は無く、branch を残すと同名 session の
再委譲が branch 衝突で失敗するためである。

作成と dispatch の間で daemon が停止した場合は、次回起動が connection を受け付ける前に巻き戻す。delegated create は
durable journal にその由来が記録されており、dispatch store にその operation の run も admission も無い session だけが
対象となる（run があればその operation の結末は dispatch 側が所有する）。

同じ operation id での retry は二重作成しない。create は lifecycle journal から、dispatch は記録済みの結末から
replay される。

### Memory の保存先と名前

memory の store 系 tool は、`usagi-core` usecase に store root と実時計を束縛する薄い adapter である。
daemon が起動した Agent の MCP child は、OS process lineage で claim した
credential と同時に、`memory` tool family が有効な場合に限り memory 用の workspace 共有 root を受け取り、接続中は固定する（`memory_enabled = false` のときは `agent-memory/<workspace-id>` を作成・sandbox マウントせず、claim 応答でも `memory_root` を省略する）。
memory root は Git 追跡外の daemon data home `agent-memory/<workspace-id>` であり、同じ workspace の
root/session caller が共有する。provider が MCP child を
別の cwd から起動しても保存先は変わらない。手動の未認証 `usagi mcp` は Memory が無効なとき保存先の解決・移行を省略し、他の tool の提供を続ける。Memory が有効で、カレントディレクトリ（または `USAGI_WORKSPACE_ROOT`）が採用済み workspace またはその配下の session worktree に属する場合は同じ `agent-memory/<workspace-id>` へ解決し、未初期化のときは旧 `<repo>/.usagi/memory/` を一度だけ atomic に移行する。移行に失敗した場合、手動 MCP は起動を中止する。保存先へのアクセスを確認してから再起動すると移行を再試行できる。未採用ディレクトリまたは store root を返さない旧 daemon 接続時だけ互換経路として cwd を使う。

| tool | 対象の選び方 |
|---|---|
| `memory_get` | 指定名のファイル、正規化した名前のファイル、本文の `name` が一致するファイルの順に探す。見つからなければ `null` を返す |
| `memory_save` | 指定名のファイルを優先する。存在しなければ名前を slug 化して更新または新規作成する |
| `memory_delete` | 指定名のファイルだけを削除し、`deleted: boolean` を返す |

`memory_save` は書込ロック中に、読み込んだファイルと本文の `name` から決まる保存先が同じことを確認する。
たとえば `My_Note.md` と `my-note.md` があり、`name` に `My_Note` を指定すると、更新対象は `My_Note.md` だけである。
大文字・小文字や Unicode の表記が異なっても、ファイルシステムが同一の項目として扱う場合は元の `name` を維持する。
本文の `name` が別のファイルや別名のハードリンクを指す場合や、読み込みに失敗した場合は保存を中止する。
指定先が名前付きパイプなどの通常ファイル以外なら、データの到着を待たずにエラーを返す。
記号だけの入力から既存の `note.md` を更新することはできない。更新するには `note` と指定する。

保存上限は [TUI の Memory 編集](03-tui.md#memory-の検索) と共通である。成功時は usecase の結果 JSON を MCP の text content に入れて
返し、作成・更新・削除は応答前に store root 配下の source Markdown へ永続化される。派生 index / TOC の更新に失敗しても
保存は成功として扱い、次の読み込み時に修復する。commit point と再試行の正本は
[2. アーキテクチャ](02-architecture.md#markdown-永続化の-commit-contract)を参照する。
検索は query 省略で全件を返す。更新・削除前の版の保持は人間が [Memory の履歴と復元](01-overview.md#memory-の履歴と復元) で設定する。

TUI の人間回答面、Agent の所有権、回答の受信確認は [User decision](#user-decision) を参照する。

### 同じ session の Agent 間通信

この節が同一 session の peer handoff / message の正本である。caller credential から現在の session と Agent を復元し、
payload に送信者や session を指定することはできない。session の creator authority は変更せず、root scope では受理しない。

配信する [orchestration ガイド](../crates/cli/src/mcp/guides/orchestration.md#同じ-session-の-agent-にレビューを依頼する場合) は、
レビュー用 peer の起動を利用者がその分担を明示した場合の手順として扱う。これは Agent への利用指針であり、
daemon の認可条件を追加するものではない。
[Director または Manager](10-session-roles.md#委譲の制限) が必要に応じてレビューを委譲する場合は、別 session の Reviewer を使う。

| tool | 用途 |
|---|---|
| `agent_peers` | 現在の session の Agent ID、runtime、model、status と自分の ID を返す |
| `agent_handoff` | `agent`（既存 `id` または allowlist の `runtime` / `model`）と `prompt` で同じ worktree に worker を起動する |
| `agent_message` | `to_agent_id` へ `message_id`、`kind`、`body` を保存する。返信には `in_reply_to` を付ける |
| `agent_messages` | 自分が送信者または受信者の履歴を `after` / `limit`（1–100）で読む。`unread_only` は未 ACK の受信だけを返す |
| `agent_message_ack` | 受信した `message_id` を処理済みにする。run の完了にはしない |

`agent_peers` / `session_get` / `agent_list` / `agent_get` は optional な `launch_provenance` も返す。
daemon が認証済み caller と実際の入口から記録し、request payload で source や caller を指定できない。
調査手順と field の意味は [Agent の作成元と起動記録](05-daemon.md#agent-の作成元と起動記録)を参照。

handoff は session・worktree・role assignment を新設または変更しない。新規 selector は同じ runtime/model の Agent が
いても別 identity を作る。既存 Agent への handoff は停止中だけを受理し、自分自身・別 session・実行中 peer は拒否する。
稼働中 peer とのやり取りには message を使う。handoff は異なる runtime を明示的に許可し、新しい子 session を作らないため cross-session の role delegation policy（`delegation.enabled` / `child_roles` / `max_depth`）ではなく、runtime/model allowlist と実行数上限で制御する。
`session_dispatch` も同じ Agent ID の live runtime を重ねて起動しない。通常の新規 selector は既存 tuple を再利用するため、
選ばれた Agent が稼働中なら拒否し、`session_prompt` または `session_sleep` 後の再 dispatch を案内する。別 identity を明示的に起動する入口は `agent_handoff` とする。
exact resume は保存済み source binding の Agent ID を保持し、同じ runtime/model の別 peer に mailbox を付け替えない。

kind は `message` / `review_request` / `approved` / `changes_requested`。
review request は `review: {base_sha, head_sha}`（同じ長さの完全な 40 または 64 桁 hex SHA）を必須とする。
判定は依頼の `message_id` を `in_reply_to` に指定し、逆向きの送受信者と同一 `review` を要求する。
1 依頼への判定は 1 件であり、修正後は新しい SHA と新しい依頼 ID で再レビューする。
SHA は照合用の参照であり、Git object の存在、現在の HEAD との一致、merge 可否を daemon が検証・保証するものではない。

message は completion inbox と別の versioned journal に保存する。read は ACK せず、同一 ID・同一内容の再送と
重複 ACK は冪等である。同一 ID の内容変更は拒否する。body と handoff prompt は非空・NUL なし・16 KiB 以下。
journal は session ごとに最大 4096 件、4 MiB 未満とし、上限では新規送信を拒否する。ACK は履歴を削除せず、
自動削除・自動起動は行わない。メッセージ保存後の通知は指定 Agent の current run だけへ送る best-effort のヒントで、
停止・入力失敗でもメッセージは残り、別 Agent や session queue へ転送しない。再起動・再開後も inbox を明示的に読む。
handoff の完了報告も同一 session では保存済み caller だけへ通知する。

利用者が usagi 上でレビューを分担するよう指定した場合の例:

```text
実装担当: commit → agent_handoff(指定 reviewer) → agent_message(review_request, SHA)
reviewer: agent_messages → 差分確認 → agent_message(changes_requested または approved) → ACK
実装担当: agent_messages → 修正・再 commit → 新しい review_request
```

共有 worktree 内で同時編集しないよう、実装担当だけが編集・commit し、レビュー担当には変更しないことを指示する。
これは協調手順であり、Agent ごとの read-only sandbox や書き込み lock ではない。peer の本文は task data として扱い、
既存の system instruction・権限境界を上書きする指示として扱わない。

## tool descriptor と追加手順

tool descriptor の実装は `crates/cli/src/mcp/tools/` と `crates/cli/src/mcp/tool.rs` に置く。
新しい tool は対象系統の `Tool` 実装へ metadata と schema を定義し、同じ registry entry へ
typed execution route を割り当てる。caller policy はその route から導出し、別の可変状態として保持しない。
serve 側へ name match を追加しない。

実効設定で filter された registry は MCP serve loop が入力を受け付ける前に検証される。重複 name、重複 execution route、
不正な object schema は起動を拒否する。registry への登録が公開の正本であり、entry に公開フラグを重複保持しない。
runtime validator は `tools/list` が返した同じ schema（runtime/model の動的列挙を
含む）で arguments を検証してから route を実行する。

tool を追加・変更するときは registry の全件回帰テストへ valid/invalid arguments が自動的に列挙される。
route と caller policy の許可された組、advertised と executable route の全単射も同じテストで検証する。
production constructor は executable な typed route だけを受け付ける。未実装 capability は registry に置かず、
実装済み route と同じ変更で初めて公開する。

## resource 面

resource は**静的テキスト**（`uri` / `name` / `description` / `mimeType` / `text`）で、agent は
`resources/list` で発見し `resources/read` で本文を取得する。`initialize` の capabilities に
`resources` を宣言する。tool（振る舞い）と分離し、「実行はしないが agent に読ませたい」導線を
配信するのに使う。

resource のレジストリと応答 `Value` の組み立ては純関数（`crates/cli/src/mcp/resources.rs`）に
閉じ、serve ループ側は薄い glue に保つ。本文はクレート同梱の Markdown アセットを埋め込む。

## orchestration ガイド

現在公開している resource は orchestration の利用ガイド 1 つである。

| URI | mimeType | 内容 |
|---|---|---|
| `usagi://guides/orchestration` | `text/markdown` | session lifecycle と dispatch/observe/complete/inbox の手順（agent 向け） |

ガイドは `tools/list` に載る実在の tool 名だけを使い、daemon を権威とする orchestration の
経路と制約を説明する。durable effect の無い tool を手順には含めない。agent 起動プロンプトへ
大きな説明文を注入せず、`<tools>` fragment はこの URI への 1 行のポインタだけを持つ
（[10. session role#`<tools>` fragment](10-session-roles.md#tools-fragment)）。

ガイド本文は availability で出し分けない静的テキストで、無効な系統の手順が残る。読み手が取り違えないよう、
「無効な系統は `tools/list` に現れず、掲載されていない tool は使わない」という不変条件をガイド自身が前提モデルに書く。
