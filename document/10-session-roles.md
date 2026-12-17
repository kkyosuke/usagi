# 10. session role

> [ドキュメント目次](README.md) ｜ ← 前へ [9. 環境変数設定](09-env.md) ｜ 次へ → [11. キーバインド](11-keybindings.md)

session role の設定、割り当て、daemon 検証、Agent prompt 合成の仕様正本である。role は作業方針を表す prompt policy であり、
filesystem sandbox、MCP authorization、session lifecycle の権限ではない。

## 目次

- [この文書の読み方](#この文書の読み方)
- [モデル](#モデル)
- [catalog](#catalog)
  - [`roles.toml` の設定例](#rolestoml-の設定例)
  - [ロールごとの思考量](#ロールごとの思考量)
  - [委譲の制限](#委譲の制限)
- [割り当てと入口](#割り当てと入口)
- [daemon 検証](#daemon-検証)
- [prompt 合成](#prompt-合成)
  - [`<tools>` fragment](#tools-fragment)
- [safe projection と非永続データ](#safe-projection-と非永続データ)
- [互換性](#互換性)

## この文書の読み方

- 初めてロールを作るときは [設定例](#rolestoml-の設定例) と [割り当てと入口](#割り当てと入口) を参照する。
- 既存ロールの動作を変えるときは [思考量](#ロールごとの思考量) と [委譲の制限](#委譲の制限) を確認する。
- 再開後に期待した指示が届かないときは [daemon 検証](#daemon-検証) と [prompt 合成](#prompt-合成) を順に確認する。

## モデル

| 概念 | 型・保存先 | 変更契約 |
|---|---|---|
| scope | `RoleScope`（`root` / `session`） | launch identity から決まり、role では変更しない |
| assignment | `ManagedSession.role_id: RoleId?` | managed session incarnation の作成時に固定する |
| template | global / workspace settings の `team_template` | Config 保存後の新規 launch / explicit resume から反映する |
| definition | global / workspace `roles.toml` | live Agent は変えず、次回 launch / explicit resume から反映する |

`RoleId` は 1–64 byte の小文字 ASCII kebab-case である。session 名から role を推測せず、session の途中で `role_id` を変更しない。
role を変える場合は別 session を作成する。
Team と role catalog は workspace 単位である。

## catalog

Config の `Team` は次の組み込み catalog を選ぶ。global の値は workspace 登録時の初期値になり、Workspace Config の値が
その workspace で優先される。Team 行で `Enter` を押すと4種類を構造図付きカードで比較でき、狭い端末では同じ候補を
縦リストで表示する。`none` はカードとは別の `Use no template` actionで選択する。

| 表示 | `team_template` | root default | session default | 許可する委譲経路 | `max_depth` |
|---|---|---|---|---|---:|
| none | `none` | 未指定 | 未指定 | 組み込み role なし | — |
| hierarchical | `hierarchical` | Director | Manager | Director → Manager / Worker / Reviewer、Manager → Worker / Reviewer | 2 |
| flat | `flat` | Director | Worker | Director → Worker / Reviewer | 1 |
| pipeline | `pipeline` | Director | Planner | Director → Planner → Implementer → Tester | 3 |
| reviewed | `reviewed` | Director | Manager | Director → Manager / Worker / Reviewer、Manager → Worker / Reviewer | 2 |

`none` は既定値であり、組み込み catalog を注入しない。テンプレートがなくても Director は目的に応じて分担を決め、依頼文で担当範囲を伝えられる。
未知の `team_template` token、および読み取れないworkspace設定も
委譲権限を暗黙に増やさないよう `none` へ縮退する。
各テンプレートの委譲上限 `max_concurrency` は 4 である。`hierarchical`、`flat`、`reviewed` はコードレビュー専用 role の `reviewer`（`scopes = ["session"]`、`delegation.enabled = false`）を標準で含み、実装とは独立した session でレビューを委譲できる。パイプライン型は role と委譲経路によって工程順を制約し、
各 Agent が role instruction に従って次工程へ dispatch する。

catalog は次の順で合成する。後の layer にある同一 role ID は、前の定義を field 単位で混ぜず定義全体を置換する。
default は各 layer で指定された scope だけを上書きする。

| layer | path | precedence |
|---|---|---|
| built-in | settings の `team_template` | base |
| global | `<data-dir>/roles.toml` | built-in を上書き |
| workspace | `<registered-workspace-root>/.usagi/roles.toml` | global を上書き |

`roles.toml` は `version = 1` を持つ。選択したテンプレートを土台に差分定義を重ねられるため、テンプレート選択と
catalog 編集は両立する。`none` を選び両ファイルも無い場合は role を適用しない。

### `roles.toml` の設定例

組み込み Team をそのまま使う場合は `roles.toml` を作る必要はない。独自 role、既定 role、委譲制限を追加または
上書きする場合は、Overview で `roles workspace`（既定）または `roles global` を開いて次の形式を編集する。

```toml
version = 1

[defaults]
root = "director"
session = "manager"

[roles.director]
summary = "全体方針と結果統合"
scopes = ["root"]
instructions = "要求を分解し、Managerへ委譲して結果を統合する。"

[roles.director.delegation]
enabled = true
child_roles = ["manager", "worker", "reviewer"]
max_depth = 2
max_concurrency = 4

[roles.manager]
summary = "タスクの分解と統合"
scopes = ["session"]
instructions = "担当範囲をWorkerへ委譲し、結果を検証してcallerへ報告する。"

[roles.manager.delegation]
enabled = true
child_roles = ["worker", "reviewer"]
max_depth = 2
max_concurrency = 4

[roles.worker]
summary = "実行と検証"
scopes = ["session"]
instructions = "依頼された作業を実行し、結果と検証内容をcallerへ報告する。"

[roles.worker.delegation]
enabled = false

[roles.worker.effort]
claude = "high"
codex = { default = "medium", "gpt-5.5" = "xhigh" }
agy = "low"
```

`defaults.root` / `defaults.session` は省略できる。各 role の `summary`、`scopes`、`instructions` は必須で、
`scopes` は `root` / `session` の一方以上を指定する。`delegation` block は任意だが、省略は既存catalogとの互換のため
従来の許可動作を維持する。新しい委譲policyでは leaf roleにも `enabled = false` を明記し、許可境界を曖昧にしない。
block 内で省略した場合は `enabled = false`、`child_roles = []`、`max_depth = 8`、`max_concurrency = 4` になる。

1ファイルは最大1 MiB、role IDは1–64 byteの小文字ASCII kebab-case、roleごとの`instructions`は最大16 KiBである。
未知field、空の`scopes`、未知scope、NUL、対応scopeを持たないdefaultは保存時または次のlaunch admissionで拒否する。
workspace layerで同じrole IDを定義するとglobalまたはbuilt-inの定義全体を置換するため、必要なfieldをすべて書く。
組み込みの `hierarchical` / `flat` / `reviewed` チームが有効で `[roles.director]` を明示上書きしていない場合は、global / workspace の `roles.toml` で追加した `session` scope を持つ独自 role を組み込み `director.delegation.child_roles` へ自動的に含める。`pipeline` チームの厳格な段階制限と、明示的に上書きされた `[roles.director]` の `child_roles` はそのまま維持する。

### ロールごとの思考量

`effort` は任意。上の例では Claude は `high`、Antigravity は `low`、
Codex はモデルの指定がないときに `medium`、`gpt-5.5` を選んだときに `xhigh` を渡す。
モデル別の表は起動時の model selector と完全一致で照合する。表にないモデルや未指定の CLI は
上書きせず、CLI の既定値や再開する会話の保存値に従う。実行中のタブには影響しない。
明示再開時は元のモデル指定と最新のロール定義を使用する。
Codex の非対話再開では思考量だけを上書きすると CLI の既定モデルに戻ることがある。
元のモデル指定がある場合は思考量と併せて渡し、指定がなかった場合は両方とも保存された会話から継承する。

| 設定対象 | 指定できる値 |
|---|---|
| すべての CLI の共通値、`default`、下記以外のモデル | `low`、`medium`、`high` |
| Claude の `claude-opus-4-6`、`claude-sonnet-4-6` | 共通値と `max` |
| Claude の Opus 4.7、4.8、5、5.5、Sonnet 5、5.5、Haiku 5.5、Fable 5、5.2 の完全なモデル名（例 `claude-opus-4-7`） | 共通値と `xhigh`、`max` |
| Codex の `gpt-5.4`、`gpt-5.5` | 共通値と `xhigh` |

未対応の値や未知の CLI 名はカタログ検証で拒否する。実際に使える思考量は CLI、モデル、組織設定に依存する。
特に AGY はサーバーが公開する選択肢がモデルによって異なる。共通値も含めた最終的な適用は各 CLI が判断する。
Claude と AGY には `--effort`、Codex には `-c model_reasoning_effort` で渡す。
利用者のグローバル設定やプロンプトを変更せず、指定値を再開用の保存データに複製しない。

### 委譲の制限

組み込みの `hierarchical` では、利用者が Director に目的を伝えると、独立した目的ごとに Manager を立てるよう role の prompt で指示する。
各 Manager は Worker に担当範囲を割り振り、独立した作業を並行して進め、検証結果をまとめる。
小さな単発作業は Director が Worker に直接任せられる。別 Agent へのレビュー依頼は利用者が明示した場合に限る。
具体的な手順は [MCP ガイド](../crates/cli/src/mcp/guides/orchestration.md#階層的に委譲する) を参照する。

Reviewed（`reviewed`）は別 session でのレビューの要否も AI に任せるテンプレートである。
利用者が明示した指示を優先し、難易度、リスク、作業の独立性から Manager の要否、Worker の人数、Reviewer を置くかを判断する。
Director は Worker や Reviewer に直接委譲できる。レビューを依頼した場合は、最新の基点と変更結果に対する判定を確認する。
委譲先は daemon が検査し、編成とレビューの判断は Agent が担う。
手順とチーム構成例は [専任レビュー付きの委譲](../crates/cli/src/mcp/guides/orchestration.md#専任レビュー付きの委譲) を参照する。

session の親は作成時の authenticated caller session として lifecycle state に固定し、既存 session
への dispatch では変更しない。dispatch binding は実行ごとの immediate caller を保持するため、完了報告は
Worker → Manager → Director と一段ずつ返る。`delegation` block を定義した role は daemon admission（`session_create`・`session_dispatch`・`session_delegate_brief`）で
`enabled`、`child_roles`、`max_depth`、`max_concurrency`（`session_create` は concurrency 予約を除く policy 検査）を検証し、prompt の自己申告には依存しない。既存 session への再 dispatch で `role` を省略した場合は、session に保存済みの role を `child_roles` に対して照合する。一方、同一 session 内の peer 協調である `agent_handoff` は新しい子 session を作らないため、cross-session の delegation policy ではなく同一 session の allowlist / 実行数上限で制御する。block を
持たない role は従来の許可動作を維持する。depth admission も managed session では lifecycle state を直接読み、
作成完了直後の daemon crash で dispatch sidecar への複製が遅れても深さを過小評価しない。sidecar は lifecycle に
存在しない legacy scope の fallback に限る。

`hierarchical` / `reviewed` では、利用者がTUI/CLIから手動作成する新規sessionを調整役として扱うため、`defaults.session` は
`manager` とする。Director/Managerが実行者を委譲するときは `role = "worker"` や `role = "reviewer"` を明示し、既定値に依存しない。
sidebar は各session名の横に `◆ Manager` / `● Worker` と階層インデントを常時表示し、Garden は `role-icon Role · parent › session` の nameplate と session 内の Agent を表すうさぎを表示する。Director drawerは `♛ Director` をrootとする親子ツリーを表示する。

委譲は authenticated caller を dispatch binding に保存するため、worker の `session_complete` / `agent_complete` / `agent_fail` と未報告終了（`NoReport`）は直近の親 inbox だけへ届く。対話 worker が報告を忘れてターンを終えた（`AgentPhase::Ended`）場合は、アクティブな子 run や未読の子報告を持たない限り 1 回目に報告リマインダーを送り、2 回目の未報告 `Ended` で `NoReport` を確定して親を起こす。
子の inbox commit 後は、まず exact `AgentId` の live runtime へ phase-gated で通知を送る（caller が `Running` / `Waiting` の間や、exact resume 直後の Claude / Codex が `SessionStart` の `Ready` に到達する前は PTY へ衝突送信せず、`Ready` / `Ended` 到達時に即時配送する）。root Director（`session_id: None`）の停止中は共有の root next-launch queue へ書き込まず他の Director へのクロストークを防ぎ、該当 Director が exact resume で復帰した後に未読 child report のリマインダーを exact `AgentId` へ配送する。cross-session の Manager では停止時に next-launch queue へ永続化する。また、アクティブな子 run を待機中の Director / Manager は idle sleep と容量 eviction の対象から保護し、容量逼迫時は root Director より先に idle な session worker を sleep する。
`max_concurrency` は同じ親 session の実行中の子を予約枠として数える。
root Agent からの委譲は workspace の root scope を1つの親として数え、Agent の runtime/model を変更しても
同じ親の利用数と絶対深度を引き継ぐ。上限判定と一時枠の取得は dispatch store の同じ lock 内で行い、session
作成や worker spawn の前に予約する。成功時は durable queue/run が枠を引き継ぎ、失敗時は guard が解放するため、並行 request
が check と publish の間をすり抜けない。session の親は終了 run の retention 対象ではない immutable lineage に保存し、古い
binding が削除された後も深度・sidebar・Garden の親子関係を維持する。

reader は future version、不正な role ID、空の `scopes`、未知 scope、16 KiB を超える instruction、NUL、対応 scope を許可しない
default を拒否する。workspace catalog の権威は target session branch ではなく daemon に登録された workspace root である。

## 割り当てと入口

CLI は optional `--role` を受け取る。

```text
usagi session create implementation --role worker
```

この例の `worker` は `hierarchical` / `flat` / `reviewed` Team に含まれる。Team が `none` の場合は、先に
`roles workspace` または `roles global` で同じ ID の session-scope role を定義する。

MCP の `session_create` / `session_delegate_brief` は top-level `role`、`session_dispatch` は
`session.role` を受け取る。wire に送るのは role ID だけで、instruction は送らない。`tools/list` と
`initialize.instructions` は接続時点で有効な session-scope role ID 一覧（未設定時は省略案内）を動的に提示する。

| 対象 | selector 省略 | selector 指定 |
|---|---|---|
| 新規 managed session | effective `defaults.session` | session scope を許可する role |
| 既存 managed session | 保存済み assignment を維持 | 同一 role は冪等、不一致は conflict |
| legacy session | role 無しを維持 | 不一致として拒否 |

## daemon 検証

daemon は create / dispatch / delegate の reservation 直前に catalog を再読し、role ID、scope、default を fail-closed で検証する。
MCP server 起動時の schema snapshot や client の cwd を policy authority にしない。malformed catalog でも list / get / status / remove は
継続できるが、新しい reservation と launch は拒否する。

launch / explicit resume では保存済み `role_id` に対して current catalog を再読する。definition の編集は実行中 Agent を変更せず、次の
process launch だけに反映される。

## prompt 合成

Claude Code 2.1.257 以降と確認できた場合、明示再開・自動再開には `--system-prompt-snapshot off` を渡す。
初回の記録を再利用せず、再開したプロセスの最初のリクエストから現在の合成結果を使う。新規起動・旧版・版不明時には
オプションを付けない。版不明時は CLI が会話圧縮まで以前の指示を使う場合がある。

本節が Agent launch の system prompt 合成の正本である。prompt は次の 3 fragment を、この順で一度だけ合成する。

```text
code-defined scope safety prompt
<tools>injected MCP server が登録する tool 系統</tools>
<role id="...">effective instructions</role>
```

| fragment | 決めるもの | 省略される条件 |
|---|---|---|
| scope safety prompt | root / session worktree の境界 | 省略しない |
| `<tools>` | 配線済み MCP server が公開する tool 系統 | MCP を配線しない launch |
| `<role>` | effective role instruction | role 未割り当て |

順序は層の可変性で決まる。scope safety prompt は role で置換できない。`<tools>` は launch 時点の環境の事実で、
role より前に置くため role instruction で絞り込める。scope safety prompt は tool 名を 1 つも書かないので、
tool 系統の可用性は `<tools>` だけが述べる。

macOS では root と session の両方の scope safety prompt に、画面検証・スクリーンショット・PDF 出力などで
Chrome / Chromium を自動起動するときの指示を含める。Agent は直接起動、スクリプト、ライブラリのいずれでも
ブラウザの起動引数に `--use-mock-keychain` を含め、検証専用の新しい一時プロファイルを使う。
直接起動時は `--user-data-dir` でそのディレクトリを指定する。普段のプロファイルや実際の認証情報は使わず、
ユーザーのキーチェーン設定は変更しない。これは起動・再開時の Agent への指示であり、
usagi が任意の子プロセスの引数や既存のスクリプトを書き換えることはない。

Claude adapter は合成済み文字列を単一 `--append-system-prompt` 値、Codex
adapter は単一 `developer_instructions=<TOML string>` 値として ephemeral provision に渡す。initial user prompt へ連結しない。

### `<tools>` fragment

`<tools>` は 1 系統 1 行で、有効な系統だけを列挙する。無効な系統は「無い」とも書かず行そのものを落とす。
引数の詳細は列挙せず、`tools/list` のスキーマを正本とし、手順は resource
`usagi://guides/orchestration` を参照させる（正本は [7. MCP サーバ#tool 面](07-mcp.md#tool-面)）。
人への質問・確認・選択には `user_decision_request` を使って TUI で回答できるよう促し、返された
`decision_id` を `user_decision_get` で確認させ、resolved の回答を受信後に `user_decision_ack` で受信確認させる。pending 中は回答に依存しない作業だけを進め、
cancelled / expired を承認とみなさず、人の回答を代理送信しないよう指示する。

各行は launch scope に依存せず真である文にする。行が述べるのは「どこで何が受理されるか」で、
「この agent が何をしてよいか」ではない。scope 別の variant を作らない。

| 行 | 条件 |
|---|---|
| `- session:` | MCP を配線する launch では常に載る（session 系統は無効化できない） |
| `- user decision:` | MCP を配線する launch では常に載る |
| `- memory:` | effective `memory_enabled` |

`memory_enabled` の effective 値は、Global 設定に **daemon に登録された workspace root** の
`.usagi/settings.json` を重ねて解決する。設定を tool 系統へ写す規則は `usagi-core` の `domain::agent::mcp_tools` に
1 つだけあり、`usagi mcp` が registry を組むときも同じ関数を通る。prompt が述べる系統と `tools/list` が登録する
系統が同じ設定から出ることは、この共有によって構造的に保証する。session worktree は `.usagi/settings.json` を
持たない（git 追跡外）ため、worktree を権威にすると workspace の上書きが消える。

設定が読めない場合は既定値へ倒さず launch を拒否し、error log に記録する。`usagi mcp` が serve loop の開始前に
失敗するのと同じ規則である。既定へ倒すと、自身の MCP server が登録できない tool 系統を prompt が述べた Agent が起動する。

## safe projection と非永続データ

`session_list` / `session_status` / `session_get` は `role_id` と current definition の `role_summary` を safe metadata として返す。list / status / overview の各 session は、これに加えて lifecycle state に作成時だけ保存した `parent_session_id` と、そこから導出する `parent_session_name` / `organization_depth` / `organization_path` を返す。path は root の `Director` から当該 session までで、既存 session への dispatch や同一 session 内の Agent handoff は階層を変更しない。
catalog が読めない場合も lifecycle metadata を返し、summary は `null` になる。

list / status / overview の optional な `creator_continuation` は表示専用の Conversation identity である。
daemon は認証済みの作成要求から会話を確定し、session の予約時に保存する。同じ Agent が別の会話を開始しても、
既存 session の再利用、daemon 再起動、runtime 履歴の削除でも作成時の対応を維持する。
旧版が受け付けた作成要求の再送は、会話情報を除く作成条件が一致すれば元の結果を返し、既存の所属を補記しない。
この情報を持たない旧 session はフィールドを省略する。AgentId は別の会話でも再利用され、retained runtime は
履歴削除で一部だけ残り得るため、候補が1件でも作成会話の証拠にはしない。

optional な `director_continuation` は組織図の root Conversation を表す。直下の session は作成会話、
子 session は親の所属を予約時に保存する。旧データでは、保存された作成会話と現存する親子関係から導出する。
親を削除するときは、まだこの値を持たない直下の子へ所属を保存してから、同じ lifecycle 更新内で親を取り除く。
このため子孫が生存していれば、親の削除と daemon 再起動後も元の Director に表示する。
既に親と所属情報を失った旧 session、循環した親子関係は推測で補わない。
認証用の `creator_agent_id` は公開せず、これらの Conversation identity を session 操作の認可には使用しない。

TUI は `role_id` / `role_summary`、lifecycle state 由来の `parent_session_id`、`creator_continuation` / `director_continuation`、dispatch state 由来の `agent_status` を stable session identity keyed の controller projection として保持し、
legacy `SessionRecord` や `state.json` へコピーしない。sidebar は role ID だけを badge 表示し、role metadata を
attach / remove などの lifecycle capability 判定には使わない。

Create Session の inline form は effective catalog の session scope 候補を read-only に表示し、
`defaults.session` を初期選択する。↑↓ / Tab で候補を切り替え、submit は role ID だけを daemon へ送る。
catalog が不正な場合は picker を空に縮退させ、既存 session の lifecycle 操作を継続する。

Overview の `roles [workspace|global]` は対象 layer の versioned `roles.toml` を source のまま編集する。
保存時は effective two-layer catalog として検証し、error は draft を保持したまま inline 表示する。成功時は
source を再 serialize せず、コメント・順序・空白を維持して durable temp file + atomic rename で置換する。
editor の14行の表示窓は ↑ / ↓ で 1 行、PageUp / PageDown で 1 ページ移動する。読み込み時と末尾への
追記時は source の末尾へ自動追従する。

次の場所へ role instruction を保存しない。

- daemon wire response
- dispatch agent / run / binding store
- durable launch request / snapshot
- lifecycle log と error log

instruction は catalog から launch ごとに読み、adapter の ephemeral spawn arguments にだけ存在する。

## 互換性

`ManagedSession.role_id` は serde default 付き optional field である。旧 `sessions.json` は role 無しとして読み、current default を自動採用しない。
role 無し session は従来の generic session scope prompt を使う。role は sandbox/guard を変更せず、reviewer を選んでも filesystem 権限は変わらない。
