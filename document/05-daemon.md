# 5. daemon

> [ドキュメント目次](README.md) ｜ ← 前へ [4. daemon IPC](04-ipc.md) ｜ 次へ → [6. 開発規約](06-conventions.md)

managed session と terminal を所有する daemon の現在の契約である。IPC wire と transport は
[4. daemon IPC](04-ipc.md) を正本とする。

## 目次

- [この文書の読み方](#この文書の読み方)
- [authority と lifecycle](#authority-と-lifecycle)
- [session tree と ignore rules](#session-tree-と-ignore-rules)
  - [session 作成後の setup command](#session-作成後の-setup-command)
- [daemon process lifecycle](#daemon-process-lifecycle)
- [planned replacement](#planned-replacement)
- [service supervision](#service-supervision)
- [daemon data directory](#daemon-data-directory)
- [PR 検出の投影](#pr-検出の投影)
- [PR refresh scheduler](#pr-refresh-scheduler)
- [desktop notifications](#desktop-notifications)
- [failure logging](#failure-logging)
- [durable operation](#durable-operation)
- [background worker の待ち方](#background-worker-の待ち方)
- [session 成果物の自動回収](#session-成果物の自動回収)
- [session teardown worker](#session-teardown-worker)
- [terminal ownership](#terminal-ownership)
- [terminal launch environment](#terminal-launch-environment)
- [agent ownership](#agent-ownership)
  - [Agent の作成元と起動記録](#agent-の作成元と起動記録)
- [final retention と aggregate GC](#final-retention-と-aggregate-gc)
- [metrics observer](#metrics-observer)
- [cross-process generation authority](#cross-process-generation-authority)
- [owner-generation runtime shard と global resource allocator](#owner-generation-runtime-shard-と-global-resource-allocator)
- [generation と orphan safety](#generation-と-orphan-safety)

## この文書の読み方

前半は session と daemon process の lifecycle・永続化、中盤は background worker、terminal、Agent の所有権、
後半は metrics と cross-process generation の handoff・回収契約を扱う。IPC の wire、request payload、client retry を調べる
場合は [4. daemon IPC](04-ipc.md) を先に参照し、本書では daemon が保持する state と effect の境界を確認する。

request body は dispatch 境界で一度だけ typed request に decode し、後続 handler はその値を受け取る。
daemon 内の session 観測は typed lifecycle projection、revision だけの観測は scalar を使い、wire 応答の境界で
serialize する。内部観測のために JSON snapshot を作成して読み戻さない。setup plan の公開 projection は共通の
redaction を適用し、内部観測にも secret を含む argv / environment を複製しない。

## authority と lifecycle

managed session の lifecycle vocabulary は daemon のために定義されている。CLI、MCP、TUI は command を
提出し、repository-local な `state.json` を managed state として解釈・更新しない。
lifecycle state は `creating`、
`initializing`、`available`、`deleting`、`failed` の closed vocabulary であり、Agent phase と branch
status は別軸として保持する。

durable reducer と store は accepted event ごとに `state_revision` を増やし、create/remove を operation と
session incarnation で fence する。IPC の create/remove は daemon が reservation を永続化してから worktree
effect を実行し、同じ daemon generation・operation・session attempt・revision の completion だけを反映する。
失敗した effect は safe failure として残り、client が local worktree 操作へ fallback しない。
worktree 作成や setup 中に client が再接続して同じ operation ID を再送した場合、daemon は先行要求の完了を待ち、
記録済みの結果を返す。待機中も別の operation ID の作成と session 一覧の取得は進行できる。

create の重い Git worktree 構築（`git worktree add`）は**共有 session lock を解放した状態で実行する**。lock を握るのは fast な durable transition（reservation・completion の永続化）だけであり、その間に session 一覧・terminal poll・user-decision 一覧など他 connection の read が同じ lock 待ちで固まらない。remove はさらに一歩進めて、`Deleting` への遷移だけで受理を返し、worktree 撤去（`git worktree remove` と session tree の除去）を daemon 所有の worker へ渡す（[session teardown worker](#session-teardown-worker)）。したがって長い worktree 操作の最中も daemon は応答し続け、TUI の描画・入力ループが session 作成・削除で凍結しない。

各 managed session は `SessionId` と `WorktreeId` を同時に永続化する。agent / delegation が必要とする path は、available の workspace / session / worktree identity がすべて一致する場合だけ daemon が返す。creating、deleting、failed、stale identity、表示名・path-only の指定は scope に解決しない。

認証済み Agent が session を作成した場合、lifecycle record は作成時の `parent_session_id` と
`creator_agent_id` も固定する。Agent 向け session 操作の認可はこの 2 field と credential から復元した exact caller の
一致を使い、dispatch history や session 名から補完しない。field を持たない human/legacy record を Agent 所有とは
みなさない。公開 projection と人間向け管理面を広げず durable authority だけに使う（tool ごとの契約は
[7. MCP サーバ#Agent が作成した session の authority](07-mcp.md#agent-が作成した-session-の-authority)）。

workspace root（`⌂ root`）も一つの scope として同じ仕組みで解決する。root scope は `session_id` を持たず（`None`）、workspace ごとに一度だけ生成して永続化した **root `WorktreeId`** で識別する。daemon は snapshot でこの root worktree id を公開し、launch 時に要求された workspace / root worktree identity が自分のものと一致する場合だけ、cwd を **trusted repository root** に解決する。root scope の cwd は常に daemon が持つ trusted root であり、client 供給の path は使わない。session scope の fence（`session_id` 必須の completion）はこの追加で回帰しない。詳細な設計根拠は [proposals/10-workspace-root-scope.md](proposals/10-workspace-root-scope.md)。

client に返す session 一覧は、使用可能な `available` に加えて、名前を占有し続ける `failed`（作成に失敗した reservation と中断後に reconcile された record）と、teardown が進行中の `deleting` も lifecycle と失敗理由付きで投影する。`deleting` を出すのは、remove が受理を返してから worker が撤去を終えるまでの間（巨大な `target/` では分オーダー）が client から見える状態だからである（[session teardown worker](#session-teardown-worker)）。reservation 状態（`creating` / `initializing`）は 1 request で完結し、client 側に固有の pending 表現があるため一覧に出さない。各行の可否（attach / remove など）は wire に載る lifecycle から client 側で導出する（`SessionLifecycle::capabilities` が正本）。`failed` 行は使用不可（attach を提示しない）だが削除可能で、削除すると worktree 未作成でも名前が解放されて同名 create が再び通る。`deleting` 行は使用不可かつ削除不可で、同じ session の teardown が二重に走らない。一覧への投影は attach 対象を広げない: scope 解決は引き続き `available` だけを対象とする（前述）。

## session tree と ignore rules

session 一覧・status と attention の Agent 情報は、request ごとに workspace の phase・resume 可否・status を
まとめて取得する。runtime record は借用し、各 session 行のために durable snapshot の複製や dispatch 履歴の
再読込を繰り返さない。phase と resume の判定はそれぞれの既存 policy を共有する。

Agent inventory の failed run と agent binding は、request ごとに dispatch registry を一度読み込んだ projection
から取得する。terminal 検索は同じ workspace・continuation 条件と順序で runtime identity を取り出し、dispatch
registry や resume metadata を投影しない。

`session_status` は lifecycle とその revision の snapshot を短い session lock で取得し、各 worktree の Git
観測を lock の外で行う。観測中の session 作成・削除は次の snapshot に反映される。daemon の Git subprocess は
status / revision / merge-base 等の観測を 2 秒、worktree 作成等の effect を 30 秒、stdout / stderr を各 8 MiB に
制限する。worktree 撤去の `git worktree remove` は時間制限を持たず、daemon 所有の
[session teardown worker](#session-teardown-worker) が完了または daemon の終了要求まで待つ。長い撤去は一覧の `deleting` 行から確認でき、
経過時間だけを理由に失敗へ遷移しない。deadline または capture 上限超過は storage failure として返す。
完了した nonzero exit の stderr は従来の Git 診断用に保持し、process 終了後の pipe 回収には時間上限を設ける。

`session_status`、孤立した session の削除前の診断、[orphan Git resource の棚卸し](#orphan-git-resource-の棚卸し)は、
Git の `status.showUntrackedFiles` 設定にかかわらず、無視対象を除く未追跡ファイルも worktree の `dirty` 判定に含める。

`session create <name>` は lifecycle の reservation と Git effect の前に `.usagi/sessions/<name>` の
存在を検査する。snapshot に未登録の stale directory や dangling symlink も占有済みとして拒否する。
`session create <name>` は workspace root が Git repository なら session root をその repository の
worktree にする。create payload の `base_ref` は `refs/heads/` または `refs/remotes/` で始まる
fully-qualified branch ref だけを受け付け、その ref が指す検証済み commit から `usagi/<name>` を作る。
省略時は `HEAD` を使う。create payload に optional な `pr` または `issue`（正の番号・`#番号`・`https://github.com/<owner>/<repo>/(pull|issues)/<番号>`、同時指定および `pr` と `base_ref` の併用は拒否）を渡した場合は、daemon が `GIT_*`、`GH_REPO`、`GH_HOST`、`GH_ENTERPRISE_TOKEN`、`GITHUB_ENTERPRISE_TOKEN` を confine した bounded な `gh pr view` / `gh issue view`（10 秒 timeout・256 KiB 上限）でメタデータを取得する。`pr` に URL でリポジトリが明示された場合は `origin` remote と一致しない別リポジトリの PR を `gh` 呼び出し前に拒否し、応答番号の不一致も拒否する。番号のみの `pr` 指定も `origin` が GitHub リポジトリであれば `https://github.com/<origin-repo>/pull/<番号>` へ固定して `upstream` との取り違えを防ぐ。`name` 省略時は `pr-<番号>-<slug>` / `issue-<番号>-<slug>`（64 文字上限）を自動導出し、`pr` のときは認可検証の後に単一 Git repository workspace でのみ confined `git fetch --no-tags origin +refs/pull/<番号>/head:refs/remotes/origin/pr/<番号>`（30 秒 timeout・64 KiB 上限）で取得した ref を `base_ref` に渡す（multi-repo / 非 Git workspace は作成前に拒否する）。同一 `operation_id` の再送は create lock 配下で journal 済み結果を先頭 replay するため、再送時に `gh` / `git fetch` を二重実行しない。作成完了後、セッションにまだメモ entry が存在しない場合に限りタイトル・URL・作成者・ブランチ・本文抜粋を初期メモとして原子的に保存する。root が Git repository でない場合は、`.usagi/` と `.git` を除いて workspace を再帰的に
mirror する。走査中に見つけた各 Git repository は session tree 内の同じ相対 path に `usagi/<name>` branch
の worktree として作成し、plain file と directory は copy する。既存 linked worktree（`.git` が file）は
source に含めない。remove は mirror 内の worktree を子から順に Git で除去してから copied entries を除去する。
これらの Git command は継承した `GIT_*` を除いた confined subprocess で起動するため、daemon の環境に
`GIT_DIR` 等が入っていても対象 repository は `-C` で指したものだけになる
（[2. アーキテクチャ#Git subprocess の環境 confine](02-architecture.md#git-subprocess-の環境-confine)）。

Git workspace を daemon が最初に開くと、`.usagi/.gitignore` に usagi 管理の ignore rules を書く。`memory/`
は共有・追跡対象のままにし、session tree、derived index、lock、その他の local metadata は
ignore する。この `/*` の既定 ignore が、[workspace fence](#単一-daemon-の-2-段-fence) の
`<workspace>/.usagi/daemon/daemon.lock` も git 追跡外に保つ。旧版が repository root の `.gitignore` に書いた
usagi 専用行（廃止済みの `.usagi/issues/` 行を含む）は削除するが、他の行は保持する。

workspace 直下の `.usagi` 配下で daemon が使う node は次のとおり。runtime mode 別の子 directory
（`dev/` / `local/`）は project runtime state のためのものであり、workspace fence はそれらの兄弟として置く。

| path | 種別 | 用途 |
|---|---|---|
| `sessions/<name>` | directory | session worktree（または mirror した session tree） |
| `artifacts/<name>/<snapshot-id>` | directory | session 削除前に保管した生成物 |
| `daemon/daemon.lock` | lock file | workspace 単位の単一 daemon fence。owner の pid を 1 行持つ。この `daemon/` だけが daemon-private（`0700`） |

### session artifacts と削除前の保管

生成物の保存・保管はこの節を正本とする。session tree の構築後、setup command より前に `.work/` と `artifacts/` を用意する。両方を Git から除外し、新規 session の `artifacts/.index.json` は空配列で初期化する。既存の index は保持する。
新規の `artifacts/.gitignore` には `*` を書き、生成物を Git の未追跡差分から除外する。既存の ignore file は上書きしない。
この準備に失敗した場合は、作成した Git worktree・branch と session tree を補償処理で取り消す。mirror 内の repository も対象とする。
`artifacts/` はユーザーに提示する成果物の保存先であり、この節が保存対象と一覧への掲載規則の正本である。
Agent はユーザーに確認・判断してほしいファイルがあるときに Artifact を作成する。会話や PR で依頼が完結する場合は作成不要とする。

| 保存先 | 対象 |
|---|---|
| `artifacts/` | 確認用の仕様書、レビューする範囲と実際の差分を載せた Markdown、調査結果、表示用 HTML・画像、検証結果の要約 |
| `artifacts/assets/` | HTML などの表示に必要な画像・font・補助データ。単独で提示しない素材は一覧へ登録しない |
| worktree 内の `.work/` など Git 対象外の作業領域 | 調査用の `.ss`、生ログ、途中経過、補助スクリプト、一時設定、キャッシュを生成時から置く |

Agent は `.work/` の提示ファイル、確認点、必要な素材を `artifact_publish` に渡す。成功応答の `path` は公開ファイルの絶対パスである。
index は JSON 配列で、手動登録の相対パス文字列と、公開ツールが追加する `{"path":"…","purpose":"…","assets":["assets/chart.png"]}` の両方を読める。
公開ツールは既存項目を保持し、同じ source と内容を再公開すると目的を更新する。同じ source の内容を更新すると一覧では最新版に置き換わる。先に渡したリンクの実ファイルは保持する。
素材のパスは本文の親ディレクトリを基準とする。公開・手動登録のいずれも素材は256件までで、成果物ルートからの深さは64までとする。各版はファイルと素材の相対配置を保つ。空配列の index だけの session は削除時に snapshot を作らない。
外部ツールの生成物も session 内へ実ファイルを保存する。Agent の起動指示は、完了報告前に提示ファイルと index を読み直して
実在・可読性・登録を確認し、確認済みファイルへのリンクと確認してほしい点を報告に含めるよう求める。保存や登録に失敗したものは作成済みと報告しない。
たとえば仕様書と差分を確認してほしいときは `["spec.md", "changes.md"]` とし、この2件だけを sidebar の件数・一覧・統合検索へ出す。
`.index.json` 自体、未登録の素材・作業ファイル、存在しないパスは表示しない。重複は1件にまとめ、空の配列は表示対象なしとする。
明示登録したファイルは拡張子を制限せず、ユーザーが指定したデータ形式も提示できる。
index は1 MiB・20,000件までとし、絶対パス・パス逸脱・制御文字・管理ファイルの登録と不正な JSON は拒否する。
不正な index を読み込めない場合に、未登録のファイルを代わりに表示することはない。

index のない既存 directory は `md` / `txt` / `html` / `htm` / `pdf` / `csv` と画像
`png` / `jpg` / `jpeg` / `gif` / `webp` / `svg` を表示する（拡張子の大文字小文字は区別しない）。
ドットで始まるパス要素と `assets` / `logs` / `tmp` / `cache` / `node_modules` / `target` の下は表示しない。
既存ファイルの削除・自動移動は行わず、過去の保存先にも index を追加して提示対象を絞れる。

旧 session でディレクトリが無い場合は Agent が作成する。コードとして管理するファイルは従来どおり Git / PR に載せる。
生成中の保存先は session 内の `artifacts/` であり、保管先の `.usagi/artifacts/` は workspace root を基準にする。
Agent が生成するときに root 側へ直接書き込む必要はない。横断一覧は両方の保存先に加え、workspace 直下の `artifacts/` にある既存の成果物も同じ掲載規則で表示する。
workspace 直下の成果物は session 削除の保管・削除対象に含めない。

session の削除と orphan worktree の cleanup は、Git / filesystem の削除より前に生成物を
`.usagi/artifacts/<name>/<snapshot-id>/` へコピーする。snapshot ID は毎回新しい UUID で、同名 session の再作成や
削除の再試行でも既存の成果物を上書きしない。空の出力は保管しない。コピー元は変更しないため、削除が失敗した場合も
作業中の成果物が残る。再試行時には別の snapshot が作られることがある。
保管は index と未登録の補助素材も含めた directory 全体を対象とし、保管後の一覧でも同じ掲載規則を使う。

コピーは `.partial-<id>` へ行い、ファイルとディレクトリを同期してから公開名へ rename する。
snapshot の root・各 directory は本人だけが到達できる `0700`、file は `0600` で作成し、保管によって他の OS user へ公開しない。
symlink と特殊ファイルは追跡せず保管を拒否する。走査は各出力で 20,000 entries・64 階層までとする。
通常の削除は保管失敗・上限超過で停止し、元の成果物を保持する。`--force`（MCP は `force: true`）を明示すると、
保管を試み、失敗した場合は理由と未保管成果物の破棄を error log に記録して削除を続ける。
この場合は保管できなかった成果物も session tree とともに破棄される。orphan cleanup の `--force` も同じ扱いである。
保管済み生成物には session 削除や orphan cleanup による自動削除を適用しない。
閲覧入口は [TUI の Artifacts](03-tui.md#artifacts) を参照する。

### session 作成後の setup command

workspace root の `.usagi/config.toml` に setup command を設定すると、daemon は session worktree の構築直後に
その worktree を current directory として上から順に実行する。設定例は次のとおりである。
開いている workspace の Overview から `config` を実行し、`Session setup` 行で Enter を押しても同じ配列を
1 行 1 command の editor で保存できる。UI の入力操作と保存契約は [TUI の session setup editor](03-tui.md#session-setup-editor) を参照する。

```toml
[session]
setup_commands = [
  "npm install",
  "cp .env.example .env",
]
```

各要素は `/bin/sh -lc` に渡す 1 command line であり、空白だけの要素は無視する。設定は create の admission 時に
workspace root から読み、その session incarnation の immutable `setup_plan` として保存してから実行する。このため
実行中に config が変わっても command 列は変わらない。config file が無い場合は何も実行しない。
既存の config file が読めない、TOML が不正、または `[session.cache_cleanup]` の保持条件が不正な場合は、
新規 session の予約前に作成を拒否する。読み取り権限と設定を直してから同じ名前で再試行できる。
完了した操作の再送、既存 session の再利用、fork PR など setup を明示的に省略する作成にはこの検査を適用しない。

setup 中は lifecycle を `initializing` とし、任意長の command 実行中に共有 session lock を保持しない。全 command を
保存順に試し、すべて成功した場合だけ `available` にする。1 件でも失敗した場合は空行を除いた最初の失敗 command の番号（1 始まり）と
`failed(initialize)` を永続化し、通常の session create では作成済み worktree を残す。`session_delegate_brief` は
dispatch 前の確定失敗として既存の durable compensation を開始するため、最終的に worktree と branch を削除する
（[7. MCPサーバのdelegationのatomicity](07-mcp.md#delegation-の-atomicity)）。command の標準入出力や本文は client の error に載せない。
durable `setup_plan` も client projection には公開しない。
daemon が `initializing` のまま中断した場合も、非冪等 command の実行有無を証明できないため自動再実行せず
`failed(initialize)` に収束する。setup command は daemon process の権限で実行されるため、信頼できる workspace config
だけに設定する。

## daemon process lifecycle

`usagi daemon` は daemon 面の process lifecycle を操作する入口である。すべての TUI 起動、daemon-owned
CLI operation、MCP server は共有 bootstrap を通る。release / distributed / development / local の全 channel は、
startup 時に確定した canonical build artifact identity が exact match の active endpoint を再利用する。identity は
build schema、profile、full target、source tree / compiler / feature / rustflags identity を含み、version / target だけの一致や
literal `"unknown"` を same build と扱わない。Git metadata の無い package build も package source set で
識別し、identity read failure は unknown として fail safe にする。

build mismatch の通常 bootstrap は、protocol handshake が互換なら到達可能な old daemon を effect 0 で再利用する。
production / local は接続の副作用として replacement を起こさず、old endpoint と live PTY をそのまま維持する。このため
binary の更新直後も TUI / CLI / MCP は停止中の Agent を巻き込まず接続でき、daemon artifact の更新は明示的な
`usagi daemon restart` / `usagi daemon replace` が担う。development だけは artifact pair と channel から決まる stable
operation ID の typed rollover trigger を **planned replacement** で消費する（`--force` を付けない）。したがって live runtime の有無は
daemon 自身の census が決め、何も live でなければ cold transition、generic Terminal だけが live なら PTY を維持する
seamless rollover になる。live Agent の daemon-provisioned MCP credential は process 間で移送できないため、1 件でもあれば
old active を維持して拒否する（[planned replacement](#planned-replacement)）。移送しない理由は
[7. MCP サーバ#credential を generation 間で移送しない理由](07-mcp.md#credential-を-generation-間で移送しない理由)
が正本である。replacement 後は exact artifact を handshake で
確認してから再接続する。これにより `USAGI_RUNTIME_MODE=development cargo run` は再コンパイル後も起動でき、かつ再 build が
他の client の live Agent を巻き添えにしない。同じ artifact の通常 TUI / CLI / MCP 起動は trigger 0 で daemon を再利用する。intentional な
same-artifact replacement は通常 bootstrap と分離した `usagi daemon replace` が force trigger を発行する。
production / local の mismatch reuse は effect-free であり、cross-process standby / admission consumer が未接続の間も
cold stop/start や二重 spawn に進まない。
unknown identity、`build.artifact.v1` capability の無い old daemon、read / verification failure も old daemon を維持した
typed refusal になる。

したがって TUI の終了や同 build client の再接続だけでは daemon-owned Agent PTY は失われない。一方、cold transition は
旧 owner process を終了するため、その process が持つ PTY master と live Agent / generic Terminal を継続できない。
fresh daemon は unfinished runtime を `identity_unknown` へ reconcile し、旧 `TerminalRef` を live として復元しない。
このため `daemon restart` / `daemon replace` は live generic Terminal があれば PTY を維持する seamless rollover を試み、
live Agent credential を含む安全な handoff の前提が欠ける場合は拒否する。`daemon stop` は渡す先がないため、live runtime を既定で拒否する
（[planned replacement](#planned-replacement)）。検証済み active locator への接続が `ConnectionRefused` になった場合だけ、共有
bootstrap は後述の exact stale-owner recovery を試みる。draining、malformed / unsafe locator、所有権または lifecycle
record の安全性が不明な場合は replacement を起動せず、安全な typed lifecycle error を表示する。client が
daemon-owned terminal や managed session をローカルに代替実行することはない。

```text
same build reconnect
  client -> current.json -> existing daemon process -> existing PTY master

production / local build mismatch
  client -> compatible handshake -> reuse old daemon, effect 0
                                -> old daemon process + PTY remain alive

explicit daemon restart / replace
  client -> stable rollover operation -> typed trigger

development build mismatch
  client -> stable rollover operation -> planned replacement (no --force)
                                     -> nothing live: cold transition -> exact build reconnect
                                     -> live runtime: gated rollover -> PTY preserved
                                                                     -> exact build reconnect
                                     -> refused / still another artifact
                                          -> reuse the reachable daemon, effect 0
                                          -> one log entry per daemon artifact

manual restart / replace, daemon owns live runtime
  client -> census -> seamless prerequisites available -> gated rollover -> PTY preserved
                   -> seamless prerequisite missing -> refused, effect 0
                                                      -> old process + PTY remain alive

manual cold transition (--force, or nothing live)
  client -> stop old -> quiesce / retire endpoint -> old process exit
                                                    -> PTY master is not transferred
         -> start fresh -> reconcile unfinished = identity_unknown
                        -> publish new current.json -> reconnect
```

development の build mismatch は上図の 3 段で収束する。**同じ machine で複数の client（複数の TUI、CLI、MCP）が
同時に動く前提**があり、そのうち 1 つを満足させるために別 client の live Agent を落とさないことを優先する。

| 段 | 条件 | 結果 |
|---|---|---|
| planned replacement | この daemon artifact に対するこの process の最初の観測 | daemon の census が cold transition / seamless rollover を選ぶ。成功後は exact artifact を handshake で確認する |
| reuse | replacement が拒否された、または replacement 後も別 artifact を広告している | 到達可能な daemon をそのまま使い、effect 0。daemon artifact ごとに 1 行だけ日次 error log に記録する |
| refusal | 到達した daemon が別 workspace を持っている | typed workspace refusal。replacement も reuse も行わない |

replacement を試すのは **daemon artifact ごとに 1 回だけ**である。client 自身の artifact は compile-time 定数だが、
replacement が起動する executable は on-disk の現在の内容であり、client が動いている間に再 build されれば両者は
一致し得ない。この場合の再試行は bootstrap ごとに generation を 1 つ churn させるだけなので、2 回目以降の同じ
artifact の観測は reuse に落とす。build が古いままの client を放置するのではなく、mismatch を log に残して
「新しく build したはずの binary が古い挙動をする」状況を追跡できるようにする。

daemon verb を含む process argv は、合成ルートが side effect より前に完全に解析する。本節の表は
解析成功後の lifecycle effect を定義し、文法・usage error・終了 status は
[2. アーキテクチャの process argv contract](02-architecture.md#process-argv-contract) を正本とする。

| コマンド | 動作 |
|---|---|
| `usagi daemon` / `usagi daemon start` | detached `serve` を起動し、active generation への接続を最大 30 秒待つ（[起動窓](#起動窓)）。すでに process が稼働中なら新しい process を起動しない。接続確認後に pid を表示し、観測した[daemon の build](#行頭の-version-は-client-の-build-である)を行末に添える |
| `usagi daemon status` | lifecycle record と exact process-start identity の観測から running / stale / unverified / absent を表示し、running の場合はさらに [endpoint 観測](#endpoint-が応答するかは-process-の生存とは別の観測である)で応答するかを区別し、応答した hello が名乗る [daemon の build](#行頭の-version-は-client-の-build-である)を行末に添える。endpoint が応答した場合だけ tenant inventory を 1 回問い合わせ、同じ owner の record を確認できたときに保持中 root と session / live-or-ownership-unknown runtime 数を表示する。停止中は次の起動を待たない |
| `usagi daemon retire <path>` | 稼働中 daemon の tenant 1 件を明示的に返す。起動 workspace と未完了 lifecycle work は拒否し、live Agent / generic terminal があれば `--force` を要求する |
| `usagi daemon stop` | exact owner の稼働中 daemon に終了を要求し、endpoint cleanup の完了後に lifecycle record を消去する。live runtime を持つ daemon は `--force` なしでは拒否する（[planned replacement](#planned-replacement)）。stale / unverified recordはprocessにsignalを送らず、singleton lock取得とexact record再照合が成立した場合だけstale endpointを回収してから消去する |
| `usagi daemon restart` | 稼働中 daemon を入れ替える。live runtime が無ければ cold transition、live runtime があれば standby を起動し、old active へ `rollover` IPC verb を送って gated handoff を行う。発行済み MCP credential を持つ live Agent がいれば handoff 前に拒否する。successor の active runtime が inventory request に応答してから成功を返す。Agent の中断と同じ会話での作業続行は [Agent integration 更新](#daemon-restart-による-agent-integration-更新) の `--restart-agents` を使う |
| `usagi daemon replace` | exact artifact の意図的な replacement trigger を要求し、その operation で `restart` と同じ transition を実行する。同じ artifact pair / channel は同じ operation ID へ収束する |
| `usagi daemon serve` | 前景で daemon を active role で serve する内部用 subcommand。[workspace / data directory の 2 段 fence](#単一-daemon-の-2-段-fence)を取得してから公開し、[custody を失うと自主終了する](#custody-喪失による-self-shutdown) |
| `usagi daemon serve --standby` | 前景で daemon を standby role で常駐させる（内部用）。fence を取らず、`daemon.json` も `current.json` も書かず、private endpoint だけを bind して registry に standby として登録する（[standby process の lifecycle](#standby-process-の-lifecycle)） |
| `usagi daemon install-service` | platform の supervisor（macOS は LaunchAgent、Linux は systemd user unit）を明示的に install し、前景 `serve` を login と異常終了後に supervise する（[service supervision](#service-supervision)） |
| `usagi daemon uninstall-service` | install 済みの supervisor 定義を停止・無効化して remove する |

### 停止・再起動時の確認手順

`status` と `stop` は呼び出し元の作業ディレクトリを削除した後でも実行できる。
`status` は endpoint の観測中に owner の交代を検出した場合、異なる世代の PID と build が混在しないよう結果を破棄し、再実行を案内する。
`stop` 成功後の bootstrap broker の終了要求は、呼び出し元のワークスペースを解決できた場合に行う。

`restart` の cold transition は `--force` の有無を問わず、停止前に起動先を決める。
接続先の process と generation を検証し、tenant inventory に含まれる起動時のワークスペースを引き継ぐ。
起動時の root を返さない旧版では、一覧の先頭の root を使う。応答から起動先を得られない場合は
`initial-workspace.json` の登録情報と `daemon.json` が一致し、起動時と同じ canonical root と fence の
device・inode を確認できた場合に限って、その root を使う。この記録を signal の根拠にはしない。
稼働を確認した daemon の起動先を特定できない場合は、応答が戻ってから再試行する。明示的に停止してよい場合は
`usagi daemon stop` の後、意図した場所から `usagi daemon start` を実行する。稼働中の owner がいない場合は呼び出し元の作業ディレクトリを使う。
選んだ起動先を解決できない場合は停止前にエラーを返す。`USAGI_HOME` の相対指定は呼び出し元を基準に解決し、起動先が変わっても保存先と runtime mode を維持する。

`lifecycle.lock` の取得は `--force` 指定時に[待ち時間](04-ipc.md#bootstrap-section-の-bounded-wait)を短縮する。先行する更新・停止・再起動の完了を確認してから再実行する。
競合時はエラーに表示されたパスを `lsof` で調べる。同じシェルで中断した操作は `jobs` で確認し、該当するジョブを
`fg` で再開してから再試行する。ロックファイルを削除すると別のプロセスが同時に操作できるため、削除しない。

再起動用の JSON が途中で切れた場合は、まず `usagi doctor --fix` を試す。この操作は daemon を起動しない。
停止中は修復後も `Daemon: Unavailable` と表示して終了コード 1 を返すことがある。`usagi daemon start` で起動を確認する。
稼働中の Agent や端末、未完了の Agent 再開を放棄してよい場合は `usagi daemon stop --force` または
`usagi daemon restart --force` でも復旧を試みる。いずれも修復前の内容を同じディレクトリの
`<元のファイル名>.corrupt-<操作ID>` に残す。所有者・権限を確認できないファイルや、未知の形式でも JSON として読めるものは自動で退避しない。

| 対象 | 復旧の条件 |
|---|---|
| `agent-restart.json` | 256 KiB 以内の壊れた計画を更新用ロックの下で退避する。`doctor --fix` は単一インスタンスロックを取得し、稼働中の owner がいないことを確認してから退避する |
| `generations.json` | 更新時に同じロックの下で保存した控えの device・inode と元ファイルが一致し、チェックサムと世代情報の検証に通れば復元する。控えがない場合、単一インスタンスロックを取得し、既存世代を示す記録もないときだけ空の台帳を作る。控えの保存失敗は確定済みの更新を取り消さない |

### endpoint が応答するかは process の生存とは別の観測である

lifecycle の他の観測はすべて **process** を証明する（`daemon.json` の pid が記録どおりの
process-start identity を保っているか）。これは serve しているかを何も言わない。accept loop を失った
daemon — background worker の panic が process を落としかけたが終了しきっていない、listener を retire したが
record を回収していない — は pid も `daemon.lock` も保ったまま、何にも応答しない。

この状態を「running」と読むと、`status` は誰も到達できない daemon を running と報告し、planned replacement は
到達できない endpoint を必要とする唯一の transition を選ぶ。そこで「記録された owner が endpoint に応答するか」を
独立した観測として持つ。

| 観測 | 意味 |
|---|---|
| 未観測 | probe していない。どちらの主張もしない |
| 応答 | probe 予算の内に応答した。framed な拒否も応答である（daemon が答えている） |
| 沈黙 | probe 予算の内に応答しなかった |

probe を払うのは、稼働中 daemon について主張する verb だけである。`status`（報告する）と
**planned な** `replace`（その transition が当の daemon への request である）の 2 つで、いずれも record が
Alive のときだけ払う。cold な `replace`（`--force`）は応答の有無で停止の可否を判断しないため、この probe を省く。
[再起動先を選ぶ](#停止再起動時の確認手順)ための tenant inventory は 1 回だけ問い合わせる。
`serve` は決して probe しない（自分がこれから publish する endpoint へ接続しにいくことになる）。

**上限は attempt 数で置き、wall clock では置かない。** 1 attempt は connect と hello 全体に
`TerminalLaneBudget::CONNECT_MS` を自分で持つので、wall clock の上限では attempt 数が「どう失敗したか」に
左右される。socket が消えていれば即座に失敗して何十回も試せるが、accept はされて hello が止まる daemon では
1 回に満額かかり、同じ上限が 2 回しか買えない。混雑している daemon — accept backlog が一時的に埋まっている、
handshake が他の仕事の後ろに並んでいる — を**沈黙と読み違えないこと**がこの観測の唯一守るべき性質であり
（読み手はいずれも「この daemon は使えない」と報告する）、試行回数は見えている数でなければならない。

待ちは `attempt 数 × CONNECT_MS + (attempt 数 - 1) × 間隔` を超えず（間隔は attempt の**間**にだけ置く）、
record が Alive かつ何も応答しない daemon に対してだけ発生する。

### 行頭の version は client の build である

lifecycle verb の出力行は `usagi v<version>:` で始まる。この version は**コマンドを実行した client binary の
version** であり、稼働中 daemon の version ではない。更新直後、rollover 前の旧 daemon が動いていても行頭は新しい
version になるため、daemon 自身の build を別に添える。

daemon の build の正本は、daemon が process 起動時に固定し mandatory handshake の server hello で名乗る
build identity である。`daemon.json` には version を複製しない。

| verb | 観測 | 添える句 |
|---|---|---|
| `status` | [endpoint 観測](#endpoint-が応答するかは-process-の生存とは別の観測である)で応答した hello | `; daemon build v<version> (<commit>)` |
| `start`（稼働中） | build 観測の hello 1 回。別途、成功を返す前に active generation への接続を確認する | 同上 |

- client と build が異なれば `differs from this client v<version> (<commit>)` を続ける。両者が artifact を識別できる
  場合は artifact で、どちらかが識別できない場合は version と commit で比べる。
- commit は 7 桁に短縮し、未 commit の変更を含む build の `-dirty` は残す。
- framed な拒否で応答した daemon、hello が失敗した daemon、running と報告しない daemon には句を添えない
  （観測していない build を名乗らない）。

daemon の build は [daemon metrics](04-ipc.md#daemon-metrics) の `build` でも運ばれ、TUI の Daemon modal が表示する
（[3. TUI](03-tui.md#overview-と-modal)）。

### 起動窓

`usagi daemon start` と `usagi daemon restart` は、起動した `serve` が authority を公開して request を
serve できるまで **最大 30 秒**待つ。cold start では `daemon.json` の process と active generation の process が一致し、
その generation の endpoint が認証付き hello に応答して登録情報が変わらないことを確認する。
世代台帳の schema や current と active の対応が不正な場合は、起動成功を返さず、再起動も停止前に中止する。
同時に別の `start` が先に登録された PID を見つけた場合も、同じ確認ができるまで成功を返さない。seamless rollover は standby の
verified readiness に最大30秒を与え、W2 commit 後の promotion にはそこから独立した最大30秒を与えて successor が
harmless inventory request に応答するまで待つ。
cold start は socket を bind するだけでなく、generation registry の
recovery、runtime state の hydrate、serve する workspace の adopt を経てから要求を処理するため、
負荷のかかった host ではここが数秒から十数秒に伸びる。

窓を短く取ると、**健全な daemon が起動している最中に「起動しなかった」と報告する**という最悪の
結果になる。operator は失敗を告げられ、当然の次手であるもう一度の `start` は「すでに稼働中」で
拒否され、実際には daemon が上がっている。窓は「遅いが健全」な場合に合わせて取る。それでも期限を
超えた場合は、起動元が自分の spawn した child を停止・reap してから失敗を返すため、失敗報告後に
同じ child が遅れて authority を登録しない。child が登録前に終了した場合は30秒を待たず終了状態を
報告し、daemon 自身が新しい error log entry に理由を残した場合は早期終了の診断にも載せる。別 process から
`start` / `restart` を呼ぶ lifecycle child は stdout / stderr を capture し、non-zero exit の safe diagnostic を
呼び出し元へ保持するため、入れ子の起動でも拒否理由を `/dev/null` へ捨てない。

> 期限切れの報告は error log の最後の entry を根拠にするため、待っている間に無関係な entry が
> 書かれると、そちらを原因として表示することがある。表示される理由が状況と噛み合わないときは
> log 全体を確認する。

### macOS の service context

macOS では `daemon serve`（active / standby）、bootstrap broker、保留した更新の自動再試行 process が worker を起動する前に、effective UID の
per-user Background bootstrap namespace を選ぶ。process group の分離だけでは起動元の login namespace を
引き継ぐため、logout 後も生存する daemon の子 process が OS ユーザー情報や DNS を参照できなくなる。
kernel の bootstrap port と libSystem の cached port を同じ namespace に揃え、Agent・generic Terminal・broker からの
cold start へ引き継ぐ。通常の CLI / TUI client は呼び出し元の service context を保持する。

namespace を解決・設定できない場合は理由を返して起動を中止する。元の login namespace で起動を続行しない。
UID / GID、cwd、terminal environment、daemon の process-start identity と lifecycle fence は従来の契約に従う。

旧 daemon が起動元の namespace を失った場合、PTY 内の SSH は `No user exists for uid 501` のように失敗する。
binary の更新や既存 PTY を保持する seamless rollover では、その PTY の service context は修復されない。
実行中の Agent / Terminal を終了し、新しい login の外側の端末から `usagi daemon stop`、`usagi daemon start` を順に
実行して daemon と端末を作り直す。

### sandbox bootstrap broker

active daemon は workspace fence を取得して IPC endpoint を bind した後、同じ executable path、runtime mode、canonical workspace を
固定した hidden `bootstrap-broker` process を sandbox 外へ起動する。broker は workspace と executable path の digest で分離した
`<data-dir>/daemon/bootstrap-broker-<digest>.sock`（`0600`、private daemon directory 内）で 1 byte の ping または start だけを受理する。
client から workspace、実行ファイル、argv を受け取らず、start 時は固定済み workspace を cwd として `daemon serve` だけを spawn する。

broker は対応する `bootstrap-broker-<digest>.lock` を process lifetime にわたって保持するため、同じ workspace と executable の
候補 broker は 1 process だけが残る。別 workspace や別 executable は独立した endpoint を使い、誤った workspace・build の daemon を
起動しない。daemon の crash 後も broker は残り、root Agent の read-only sandbox から cold start を仲介する。接続ごとの
read / write には deadline を設け、request byte を送らない client が accept loop を占有し続けることを許さない。

#### broker の終わり方

broker が daemon より長生きするのは意図した設計だが、**終わる手段を持たない設計ではない**。broker の identity は
`(canonical workspace, executable path)` なので、終わらせる手段がないと build ごと・worktree ごとに 1 process ずつ
永久に増える。次の 3 つが broker の終端であり、いずれも同じ accept loop から endpoint を回収して抜ける。

| 終端 | 契機 | 挙動 |
|---|---|---|
| stop 要求 | `usagi daemon stop`（`--force` を含む）が成功したとき | 合成ルートが同じ `(workspace, executable)` の broker へ stop request を送る。broker は ack してから endpoint を閉じる。stop が拒否された場合は送らない（後の cold start に broker が要る） |
| idle 失効 | 最後の request から 1 時間が経過し、かつ daemon endpoint へ接続できないとき | broker 自身の idle watch が 1 分ごとに判定し、条件を満たすと自分の endpoint へ stop request を送って終了する。**request が拒否された場合は watch を続ける** |
| endpoint の消失 | 自分の socket が消えていることに idle watch が気づいたとき | 自分で exit する。回収すべき endpoint は既に存在しない |
| workspace の消失 | workspace directory が消えた後に request が届いたとき | 従来どおり終了して socket を回収する |

idle 失効が **daemon の不在を条件にする**のは、broker の役目が「daemon が死んだときにそこに居ること」だからである。
daemon が動いている間は、どれだけ request が無くても idle とはみなさない。逆に daemon が居らず誰も要求しない状態が続く
workspace は、もう使われていない。`usagi daemon stop` の直後は daemon も broker も残らないため、次の起動は通常の
client bootstrap が broker を起動し直すところから始まる。

**「到達不能」は「idle」とは別の終端である**。broker の endpoint が消えると、client も、idle watch が送る stop request も、
その broker へ二度と届かない。この状態の broker は accept で永久に blocking するだけなので、idle watch は
socket の存在を毎回確かめ、失われていれば stop request を試みずに exit する。data directory ごと消える temporary home
（test fixture の teardown が典型）がこの状態を作る。

同じ理由で、idle watch は **拒否された retirement で降りない**。stop request は daemon が戻っていれば veto されるため、
1 度の拒否で watch を終えると、その daemon が後に死んでも二度と retire できない broker が残る。watch は次の判定へ進む。

cold-start authority を持つ通常 client は `bootstrap.lock` で connect / recovery / start を直列化する。sandbox によって
その lock を開けない client だけが broker へ start を要求し、broker が endpoint の readiness を確認した後、通常の
build identity・workspace handshake を通して接続する。この fallback は data home、workspace、Git common dir を Agent の
writable root へ追加しない。

daemon が provision した MCP child と Agent lifecycle hook は broker を使わず、発行元の既存 daemon へ attach する。
この child が claim する live Agent runtime は発行元 daemon の process memory にしか存在せず、cold start した別 daemon
では復元できないためである。MCP の経路分岐は [7. MCP サーバ#起動と経路](07-mcp.md#起動と経路)を正本とする。

active role の `serve` は process lifetime にわたって単一インスタンス lock を保持する。lock が意味するのは
「この process がこの data directory の **active role** である」ことであり、「この data directory の process が
1 つだけである」ことではない（[単一 daemon の 2 段 fence](#単一-daemon-の-2-段-fence)）。record は daemon の発見と
exact owner 確認に使う。record の owner identity は PID と OS が返す process-start
identity の組であり、macOS では process start time、Linux では `/proc/<pid>/stat` の start time を opaque token
として保存する。

### 単一 daemon の 2 段 fence

**active role の** `serve` は **workspace** と **data directory** の 2 つを、どちらも process lifetime にわたって
fence する。2 つは異なる問いに答えるため、片方が他方を包含しない。

| fence | node | scope | 守る対象 |
|---|---|---|---|
| workspace fence | `<workspace>/.usagi/daemon/daemon.lock` | canonical workspace root。runtime mode と `$USAGI_HOME` に依存しない。daemon は adopt した workspace の数だけ保持する（[tenant registry](#tenant-registry)） | workspace の所有権（`<workspace>/.usagi/sessions/<name>` の worktree、`usagi/<name>` branch、session 名） |
| 単一インスタンス lock | `<data-dir>/daemon/daemon.lock` | mode 別 data directory（[daemon data directory](#daemon-data-directory) が正本） | その data directory の record・locator・endpoint・durable state |

取得順序は **workspace fence → 単一インスタンス lock** に固定する。順序が固定なので、逆向きに競合する 2 つの
start が deadlock することはない。どちらも [IPC endpoint 公開](#daemon-process-lifecycle)の ready hook より前に
取得し、取得できなかった `serve` は record・endpoint に触れずに typed refusal を出して終了する。

2 つの node が同じ path / inode を指す場合（既定 data home で home directory を workspace として起動した場合）は、
workspace fence を取った descriptor を単一インスタンス lock の custody にも使う。同じ inode をもう一度 `flock` して
自分自身に拒否されることはない。論理上の 2 条件と取得順序は変えず、node が異なる通常の workspace では従来どおり
別々の descriptor を保持する。起動後に home directory を追加する場合も、単一インスタンス lock と同じ
private file を指し、保持中の descriptor と device・inode が一致することを確認して共有する。
この tenant を返しても process の lock は解放しない。

#### 2 段 fence が答える問いと、答えない問い

単一インスタンス lock が意味するのは「**この process がこの data directory の active role である**」であり、
「この data directory の process が 1 つだけである」ではない。同じ data directory には
[standby process](#standby-process-の-lifecycle) が同時に存在してよく、standby は
**どちらの fence も取らない**（所有するものが無いため、守る対象が無い）。

したがって active が 1 つであることは 3 つが**重ねて**保証し、どれ 1 つも単独の根拠ではない。

| 権威 | 拒否する対象 | 拒否の形 |
|---|---|---|
| workspace fence | 同じ workspace を所有しようとする 2 つ目の daemon（data directory と mode を問わない） | `flock` が失敗し、読めた場合は unverified な owner pid hint を添えて non-zero で終了する |
| 単一インスタンス lock | 同じ data directory の active role を取ろうとする 2 つ目の daemon | `flock` が失敗し、読めた場合は `daemon.json` の unverified な pid hint を添えて non-zero で終了する |
| durable registry | 生存を証明できる active generation が既に居る registry への activation（[first activation](#first-activation)） | `authority_retained` の typed refusal。**effect zero** |

lock を取れた process でも registry の CAS で拒否されうるのが要点である。lock は 2 つの start を直列化するが、
「lock が空いていた」ことは authority が空いていることの証明ではない（crash 直後の lock は空いていて、registry には
死んだ active の entry が残る）。証明は registry 側が exact な process identity で行い、証明できなければ
**fail closed** する。

standby が fence の外に居ることは fence の契約を弱めない。readiness 中の standby は spawn も reconcile も行わず、
`daemon.json` も `current.json` も書かないため、fence が守る対象（worktree の所有権、record・locator の単一書き手）に
到達しない。handoff commit 後は同じ process・generation・socket のまま active runtime を開き、`daemon.json` を
自分の exact process identity へ切り替える。

workspace fence の node は **runtime mode の子 directory の下に置かない**。data directory は `$USAGI_HOME` と
runtime mode で選ばれるため、同一 workspace に対して mode を変えるだけで別の単一インスタンス lock に届いてしまい、
2 つの独立した lifecycle state が同じ worktree 集合を権威として書き換えられる。fence を workspace 側に置くことで
**1 machine × 1 canonical workspace root に所有者は 1 つ**が成立する（1 つの daemon が複数の workspace を所有しても、
1 つの workspace の所有者は 1 つのままである）。mode split が分離するのは **data** であり、
**workspace の所有権ではない**（git worktree は共有された物理状態なので、mode を分けても分離できない）。

path の綴り違い（末尾セパレータ、`.` / `..`、symlink 経由、macOS の `/tmp` → `/private/tmp` firmlink）でも回避
できない。`flock` は inode に対する排他であり、加えて workspace root は fence 前に canonical 化される。
workspace root の解決は process ごとに 1 回だけ行い、fence と session runtime が同じ値を使う。候補は起動時 cwd だが、
**adopt 済みの workspace のうち、その cwd を含む最長の root** があればそれが勝ち、さらにその workspace の
`sessions.json` に durable な `repository_root` があればそれが勝つ（[workspace state subtree](#workspace-state-subtree)、
[session tree と ignore rules](#session-tree-と-ignore-rules)）。したがって subdirectory や session worktree から
起動しても、runtime が所有しない workspace を fence することはない。

client 起点の auto-start はこの process-side 解決より前に
[workspace fence の cold-start preflight](04-ipc.md#workspace-fence)を通る。`bound` cwd は、既存の adopted root の
最長一致か、その cwd 自身が repository root の場合だけ lifecycle child を起動できる。明示的な `selected` open は
repository でない directory も許可する。この preflight は lifecycle child より前なので、拒否した cwd に fence や
project-local `.usagi` を残さない。記録済みのプロジェクトが同じパスで置き換わっている場合は、
daemon の停止中も `usagi session list` で[登録解除の手順](#workspace-state-subtree)を案内する。

`usagi open <path>` で対象のディレクトリから daemon を起動するときも、相対パスの `USAGI_HOME` は
コマンドを実行したディレクトリを基準に解決する。daemon はその保存先に呼び出し元と同じ runtime mode を適用する。

workspace fence の node には、取得した owner が自分の pid を 1 行書く。ホームの workspace fence は
単一インスタンス lock と同じ node になり得るため、別の workspace で起動した daemon や昇格した standby も
単一インスタンス lock の取得時に pid を更新する。別の data directory の daemon は互いの
`daemon.json` を読めないため、この hint が cross-mode の唯一の発見経路である（`daemon status` は自分の mode の
record しか見ない）。hint は診断専用であり、refusal を決めるのは `flock` である。したがって hint が未公開・破損・
過大な場合は pid を伏せて refuse し、owner の交代中に読んだ場合は直前の owner の pid を示すことがある。node は `<workspace>/.usagi` 配下なので
[ignore rules](#session-tree-と-ignore-rules) の `/*` で git 追跡外になり、`<workspace>/.usagi/daemon/` だけが
daemon-private（`0700`）である（`<workspace>/.usagi` 自体は利用者が見る project metadata なので通常の permission を保つ）。

### custody 喪失による self-shutdown

`serve` は SIGINT / SIGTERM と IPC 由来の shutdown 要求のほかに、**custody（権威）の喪失**でも自主終了する。
daemon は前景の hangup で PTY を失わないよう自前の process group へ detach して起動するため、launcher が
異常終了しても誰にも reap されない。そこで「自分がまだ権威か」を約 1 秒周期で検証し、次のいずれかが崩れた時点で
shared shutdown flag を立てる（SIGTERM と同じ graceful path を通る）。

| invariant | 検証内容 | 崩れた意味 |
|---|---|---|
| lock custody | 保持中の lock 記述子の inode identity（`dev` と `ino`）が、`daemon.lock` path を `stat` した結果と一致する | path が消えた／別 inode に置き換わった。この process はもうその data directory の singleton ではない |
| record custody | `daemon.json` が今もこの pid と OS process-start identity を記録している | 権威が retire された、または別 owner incarnation に置き換わった |

観測自体が失敗した場合は custody を「不明」として serve を継続し、次の周期で再評価する。transient な filesystem
error で正当な daemon を終了させないためであり、終了根拠になるのは観測できた喪失だけである。lock を先に検証するので、
data directory が消えている場合は record を読まずに（＝tree に触れずに）喪失を判定する。

喪失後の cleanup は通常の retirement path を通る。ただし data directory がすでに消えている場合、endpoint retirement と
record clear は **no-op として成功**する（解放した tree を lock 取得のために再作成しない）。client が 0 でも live PTY を所有するため、idle timeout は終了根拠として採用しない（[13. daemon singleton と session
teardown](proposals/13-daemon-singleton-and-teardown.md) はこの契約を採用した設計判断の履歴であり、現行契約の正本は本節）。

IPC endpoint は `serve` が lock を取得して exact process-owner record を登録した後に、明示的な ready hook からだけ公開する。
lock を取得できない replacement は ready hook に到達しないため session request を受理できず、endpoint 公開に
失敗した daemon は endpoint cleanup の完了を証明できた場合だけ exact owner record を消去して終了する。接続済み client は publish 済み generation の lifecycle
snapshot と operation ID を使って再接続する。再送された create は durable operation journal で照合し、worktree
effect を二重に実行しない。

endpoint の公開は **bind** と **claim** の 2 段である。bind は endpoint を *応答する* 状態にし
（generation directory と socket を作るが `current.json` は書かない）、claim は
[durable registry](#durable-registry) へ自分の generation を単一の active として登録してから
`current.json` を publish する。つまり endpoint が *発見可能* になるのは claim の後だけである。この順序が
2 つの不変条件を与える。

| 不変条件 | 破れた場合に起きること |
|---|---|
| registry entry は必ず accept 済みの endpoint を名指す | client が registry から解決した endpoint に到達できない |
| published locator は必ず registry が知る generation を名指す | registry を読む client には active が居ないように見える |

claim の契約と crash boundary は
[first activation](#first-activation) が正本である。claim に失敗した `serve` は locator を publish して
いないため、通常の startup failure として endpoint を retire し record を消去して終了する。

`serve` は singleton lock 取得後、旧 lifecycle record を snapshot し、record の有無にかかわらず stale endpoint recovery を
新 record の保存より先に完了する。recovery 後に record が snapshot と exact 一致することを再確認し、その場合だけ新 incarnation へ
atomic save して publish する。recovery failure または concurrent record replacement では旧 record / replacement を上書きせず、
新 endpoint も公開しない。この pre-registration fence は ordinary `start` と LaunchAgent による直接 `serve` の双方に適用される。

stale endpoint recovery は `generations/` 配下の socket を residue として掃除するが、**registry が retain していて
かつ recorded process を exact に生存証明できる generation の endpoint は掃除しない**。単一インスタンス lock は
active しか排除しないため、lock を取れたことは「他に process が無い」ことの証明にならず、生存中の
[standby](#standby-process-の-lifecycle) の socket は filesystem 上では crash 残骸と見分けが付かない。判断の根拠は
durable な registry entry と process identity であり、証明できない socket は従来どおり掃除する（crash した standby も
これで回収される）。この保護は `serve` の pre-registration recovery と、client bootstrap の
[stale cleanup](#daemon-process-lifecycle) の**両方**に適用される。どちらも同じ lock しか持たないため、
片方だけに掛けると生存中の standby の socket がもう片方で掃かれてしまう。

endpoint bind 後の startup failure では、listener fd と独立した exact generation cleanup token を保持する。
accept-loop panic や join / retire failure で worker または listener を失っても token を再試行し、socket と locator の
不在を証明できた場合だけ lifecycle record を消去する。bind 自体が token 構築前に失敗した場合も、singleton lock を保持する
owner が private generation nodes を検証・回収する。cleanup proof を得られない場合は record を completion fence として
残し、後続の stale `stop` に同じ安全な recovery を委ねる。

accept worker は exit guard を持ち、panic または unexpected exit で shared shutdown fence を立てる。main shutdown wait は
OS signal と同じ fence を監視するため、worker を失ったまま singleton lock と record を永久保持しない。main は wake 後に
join failure を観測しても独立 cleanup token から retirement を試み、cleanup 成功後だけ record を消去する。

admit 済み client worker と connection cleanup worker も panic 時だけ同じ shutdown fence を立てる。request dispatch が shared
runtime lock の内側で panic した場合や cleanup consumer が停止した場合に、daemon が endpoint を公開し workspace fence を保持したまま
機能不全になることを許さない。通常の client disconnect と cleanup worker の planned completion は daemon shutdown を要求しない。

同じ fail-stop 境界は、共有 runtime を更新する maintenance worker、PTY child watcher、standby の client / custody worker、signal
delivery worker にも適用する。回復可能な IO / durable state の error は worker ごとの契約どおり記録して retry または縮退するが、panic
または明示的に planned とされていない長寿命 worker の終了は shared shutdown を要求する。これにより mutex を poison した worker や custody
監視を失った generation が、到達不能な endpoint と workspace / generation ownership を残して生存し続けない。

client worker の retirement barrier は `shutdown(2)` の起こしに依存しない。retirement は**まず flag を公開してから**
socket を shutdown し、worker 側は次の frame を待つ read を毎回 `poll(2)` の bounded な readiness 待ちで囲って、
待ちが空振りするたびにその flag を確認する。これは idle policy ではない（空振りは透過的に再試行され、idle な
subscription の挙動は変わらない）。`shutdown(2)` だけに頼れないのは、Darwin では AF_UNIX socket の複製に対する
`shutdown(2)` が `Ok` を返しながら、すでに `recv` で park している worker を返さないことがあり、しかもその状態では
socket の receive timeout も尊重されないためである。起こしを取りこぼすと barrier が join で無期限に止まり、daemon は
shutdown も rollover も完了できなくなる。readiness 待ちは、その取りこぼしを「1 tick 遅い」に縮退させる。

`serve` は endpoint 公開と worker spawn より前に SIGINT / SIGTERM handler と同期 wait を準備する。handler は signal
受理時点で shared shutdown flag を立てるため、重い endpoint 初期化中に停止要求が届いても、その後に起動する accept loop は
新規 connection を受理しない。handler は process の signal mask を変更せず、その後に起動する child process へ blocked signal を
継承させない。planned stop では signal を受けた owner が次の順序を `daemon.lock` の保持中に完了する。endpoint の
generation fence と unlink 規則は [4. IPC#Unix transport](04-ipc.md#unix-transport) が正本である。

```text
shutdown signal
  -> shared shutdown flag を設定
  -> 新規 connection accept を停止
  -> pre-handshake / admit 済み connection の stream を shutdown
  -> 全 client worker を join
  -> accept loop を join（listener ownership を回収）
  -> owner generation の socket / current locator をこの順に retire
  -> registry の自 generation を retired にして authority を返却
  -> 自 incarnation と一致する場合だけ daemon.json を消去
  -> daemon.lock を process exit で解放
```

authority の返却は locator retirement の**後**である。逆順にすると「registry が知らない `current` が
publish されている」瞬間ができ、後続 start の recovery がそれを fail closed の対象と読む。endpoint
retirement に失敗した場合は authority を返却せず、`daemon.json` を completion fence として残す。

`daemon.json` は endpoint retirement の completion fence である。`status` / `start` / `stop` / `restart` と
ordinary client bootstrap の stale recovery は、record の有無と exact process 観測から成る次の 1 つの判定表を共有する。
同じ観測に対して lifecycle command と bootstrap が別の結論に達することはない。

| record | exact process 観測 | state | lifecycle command の扱い |
|---|---|---|---|
| 無し | — | `absent` | `status` は not running を表示し、`start` は起動し、`stop` は停止対象なしを報告する |
| 有り | PID に存在する process の start identity が保存値と一致 | `running` | `status` は pid を表示し、`start` は起動せず、`stop` は signal して owner cleanup を待つ |
| 有り | PID に process が存在しない | `stale`（owner 消滅） | signal を送らず reclaim し、`start` / `restart` は replacement を 1 つ起動する |
| 有り | PID は存在するが別 incarnation が占有（PID 再利用） | `stale`（PID 再利用） | owner 消滅と同じ扱い。所有者が別 incarnation へ置き換わったことは、所有者が消滅したことの肯定的証拠である |
| 有り | identity 欠落（legacy record）・observation failure・platform 未対応 | `unverified` | PIDへsignalしない。`status`はrecord retainedを表示する。`start` / `stop` / `restart`と到達不能endpointからのbootstrapは、`daemon.lock`を取得でき、lock下のrecord再照合が一致する場合だけsignal-free recoveryへ進む |

`stale` の 2 つの原因は reclaim 可能性が同じでも別の事象なので、`status` は利用者が区別できる文言で報告する。
`unverified` はprocess signalの所有権不明であり、raw PIDをsignalしないことがfail-closedの境界である。一方、
active daemonの所有権は`daemon.lock`が正本なので、lock取得、record全体の再照合、socket-first / locator-lastのretireを
すべて満たす場合は、processへ触れずfilesystem上のstale lifecycle artifactだけを回収する。lockがbusy、recordが変化、
locatorがunsafe、またはcleanupが失敗した場合はrecordを保持する。

record の `pid` は 1 つの process を名指せる値でなければならない。`0`（`kill` が caller の process group を指す）、
`1`（init）、`pid_t` の範囲外（負の PID の wire 表現）は deserialize と registration の両境界で拒否するため、
そのような値は上の判定にも signal 経路にも到達しない。

`stop` は signal 直前にも identity を再検証し、Linux では identity 確認済みの pidfd に SIGTERM を送る。macOS では
`proc_pidinfo` で process start time を直前に再検証してから SIGTERM を送る。legacy record、mismatch、unknown identity
へ raw PID signal を送らない。

running `stop` は SIGTERM を送っても先行消去せず、
owner が retire 成功後に exact record を変更・消去するまで有界に poll する。PID が先に消えて同じ record が残る場合は、
その同じ `stop` が signal-free の stale cleanup へ移り、`daemon.lock` の取得と exact record の再照合に成功した場合だけ
endpoint と record を回収する。これにより owner の process exit と最後の record clear の間で `restart` が失敗したまま
残らない。lock が busy、record が変化、cleanup が失敗、または shutdown window を超えた場合は record を保持するため、
stale locator のまま replacement を起動しない。locator が先に `NotFound` となる短い区間でも live record と
`daemon.lock` が replacement 起動を抑止し、`stop` は最後の record clear まで成功を返さない。

seamless handoff 後は `daemon.json` が active successor を指す一方、predecessor は draining generation として
自分の PTY と singleton lock を保持できる。したがって `stop` / `restart` は lifecycle record だけで live runtime の
有無を決めず、generation registry で exact に生存する全 non-retired generation を観測する。通常の `stop` は draining
generation に live runtime があれば従来どおり拒否する。live runtime が無い cold transition または明示 `--force` は、
registry に記録された exact process identity を再検証して全 non-retired generation へ shutdown を要求し、その消滅を
有界に待ってから stale endpoint / lifecycle record cleanup と replacement 起動へ進む。PID だけ、retired entry、identity
不明な process は signal 対象にしない。

この shutdown 要求は **SIGTERM から SIGKILL へ段階化する**。Agent runtime と generic terminal を持つ daemon は
終了前に PTY child を閉じて reap するため、固定の短い窓では正常な drain の途中で「停止しなかった」と報告されてしまう。
そこで SIGTERM に 30 秒の猶予を与え、それでも残る generation へ exact identity を保ったまま SIGKILL を送り、さらに
5 秒待つ。失敗を返すのは SIGKILL でも消えなかった場合だけで、これは kernel 側で pid が固着している状態を意味する。
`--force` は operator の最後の逃げ道なので、**process を生かしたまま timeout を返さない**ことが要件である。生かしたまま
返すと、以降のあらゆる lifecycle command が同じ generation を理由に拒否し続け、operator の手段が尽きる。

stale `stop` は scoped `daemon.lock` を取得し、lock 下で最初の lifecycle record 全体がまだ exact current record であることを
再確認する。その後 `current.lock` 下で current が指す socket と安全に検証できる orphan socket を先に回収し、exact locator、
exact record の順に消去する。socket removal failure では locator を、locator cleanup failure では record を残すため、各 crash
point は次回 `stop` で再試行できる。locator が既に無い場合も private generation directory 内に安全に回収できない socket node が
無いことを証明してから record を消去する。lock 取得前後に replacement record が保存された場合は何も消去せず fail closed とし、
replacement の record、locator、socket を保持する。

ordinary TUI / CLI bootstrap で検証済み active locator への接続が `ConnectionRefused` になった場合は、手動の
`stop` / `start` を要求せず、次の順序で同じ stale cleanup を一度だけ試みる。reclaim するかどうかは上の判定表で
決めるため、`stop` が拒否する record を bootstrap が回収することはない（逆も同じ）。この順序では connection error
自体を stale 判定に使わない。

```text
bootstrap.lock を保持
  -> lifecycle record 全体を snapshot
  -> daemon.lock の取得を試行
  -> lock 下で record 全体を exact recheck
  -> current.lock 下で socket / current locator をこの順に cleanup
  -> record.lock 下で同じ exact record だけを conditional clear
  -> daemon.lock を解放して replacement を起動し、readiness を確認
```

`daemon.lock` の取得が active usagi owner の不在証明である。lock が busy なら live / starting owner を優先し、record、
socket、locator を変更せず接続を retry する。lock を取得できても、record replacement または cleanup failure では
同様に既存状態を保持して fail closed とする。raw PID の signal-0 結果や `ConnectionRefused` 単独では process の
incarnation と所有権を証明できないため cleanup authority にならず、この recovery は process へ signal を送らない。
`stop` と owner cleanup は最初に読んだ lifecycle record 全体
`(pid, process_start_identity, started_at)` を最後まで保持する。`daemon.json` の save と
conditional clear は private な `record.lock` の同じ cross-process transaction で直列化し、比較と unlink の間に
replacement save が割り込む隙間を作らない。同じ pid が再利用されても process-start identity または `started_at` が
異なる replacement record は
old stop、stale reclaim、遅延 owner cleanup のいずれからも保護される。save は同じ directory の private unique
temporary を完全に write / fsync してから atomic rename し、conditional unlink とともに parent directory も fsync する。
parent directory fsync は platform / filesystem が対応する範囲の best-effort とし、commit 済み rename / unlink を
事後 error として曖昧に報告しない。途中の write、crash、rename failure は既存の正常な record を空または partial JSON に
置換しない。呼出元へ write / rename error を返す経路は temporary の unlink を試み、その cleanup failure も error として返す。
hard crash では unique temporary が残り得るが、後続 save は別名を使うため阻害されない。

この順序は新規 connection を止めるが、accept 済み connection の frame dispatch、reserve/spawn/control effect を
停止しない。shipping `serve` の active generation は [admission fence](#admission-fence) を通して全 connection を
serve し、request ごとに role 付きの lease を発行し、client worker を shutdown 半分とともに保持する
（[client worker の保持](#client-worker-の保持)）。したがって role が `draining` へ移れば control と spawn は
次の request から拒否される。rollover は internal producer を止め、lease を drain してから authority を渡し、
draining generation の resource claim が 0 になった時点で endpoint と process を回収する。
正常終了後の discovery は stale socket への `ConnectionRefused` ではなく `NotFound` になる。client bootstrap は
locator 自体の `NotFound` では replacement を一度起動する。検証済み locator の endpoint 検証または connect 後の
`NotFound` は `ConnectionRefused` 相当に分類し、上記の fenced recovery が完了した場合だけ起動する。その他の接続失敗、
draining、不正 endpoint では replacement を起動せず fail closed にする。

## planned replacement

`usagi daemon restart` と `usagi daemon replace` は同じ一つの経路（`usecase::replacement`）を通る。
manual restart は「稼働中と同じ artifact の forced replacement」である。artifact/channel の既知性は deterministic な
build trigger と同じ規則で検証するが、独立した invocation は毎回新しい durable operation ID を作る。同じ invocation 内の
response-loss retry だけがその operation へ収束するため、後日の restart を完了済み handoff の replay と誤認しない。
`stop` → fresh `start` へ直接降りる bypass は無い。

replacement は 2 つの観測から決まる。どちらも仮定ではなく実測である。

| 観測 | 内容 |
|---|---|
| live runtime | exact owner が生存している daemon について、全 retained generation の shard（および未移行の legacy store）の `reserved` / `running` レコード数。reconcile 待ちのレコードは owner が既に居ないので数えない。census は読むだけで、reconcile / migration / collection を行わない。daemon が稼働していなければ census 自体を取らない |
| seamless refusal | durable な [generation registry](#durable-registry) と [endpoint 観測](#endpoint-が応答するかは-process-の生存とは別の観測である)から導く、live successor へ authority を渡せない理由 |

seamless rollover は old process を draining generation として生かしたまま authority を渡し、その PTY を
replacement 後も維持する。2 process を安全に運用する authority は
[cross-process generation authority](#cross-process-generation-authority) と
[owner-generation runtime shard と global resource allocator](#owner-generation-runtime-shard-と-global-resource-allocator)
に実装済みである。shipping replacement は次の配線をすべて使う。

| 前提 | 状態 |
|---|---|
| authority を渡す**元**（active generation）が registry に登録される | `serve` が起動時に登録する（[first activation](#first-activation)） |
| authority を渡す**先**（standby process）が起動して registry に登録される | `serve --standby` が登録し readiness 後に `verified_build` を立てる（[standby process の lifecycle](#standby-process-の-lifecycle)） |
| active generation が request ごとに role を決め直し、rollover の routing / MCP authority 前提を判定できる | active generation が [admission fence](#admission-fence) と [routing 前提条件](#rollover-の-routing-前提条件)の ledger を通して serve する。control admission を close / drain した後、全 daemon-provisioned MCP credential が 0 のままか再検証する |
| 検証済み standby を active へ昇格させる handoff の起動 | CLI が standby を stage し、old active へ durable operation ID 付き `rollover` IPC verb を送る。old active が successor hello を再検証し、自 process の gate で guarded rollover を駆動する。successor は commit を custody loop で観測し、同じ socket・generation の readiness-only loop を active runtime loop へ切り替える。CLI は current locator と generation を照合し、successor が harmless inventory request に応答してから成功を返す |

seamless refusal は registry を読み、欠けている前提を名前で示す。

| refusal | 意味 |
|---|---|
| `no generation registry` | registry が存在しない。この data directory で daemon が一度も起動していない状態だけがこれに該当する |
| `registry schema unsupported` | registry がこの build の書く schema ではない |
| `registry unreadable` | registry を読めない / parse できない。fail closed |
| `no live registered active` | registry の active と exact process identity の生存を一致させられない |
| `active unreachable` | active generation の process は生存しているが、endpoint が応答しない。rollover は **その daemon が駆動する** handoff（standby を stage し、old active へ IPC verb を送る）なので、到達できない daemon には渡すものが無い |
| `generation limit` | retained generation が上限に達しており、standby を追加できない |
| `draining collection pending` | retained generation 上限を、まだ resource / lease / outbox / capacity claim のいずれかを持つ draining predecessor が占有している。PTY を落として slot を空けず fail closed。その predecessor が何を待っているかを併記する（[generation collection](#generation-collection)） |

registry へ登録された active generation 自身は standby として数えない。`verified_build` は
「その generation の hello がこの artifact を証明した」という意味であり、active は standby role を抜けた
generation なので、seamless の successor 候補にはならない。

残るのは cold transition であり、cold transition は old daemon が持つ PTY をすべて破棄する。
そこで transition は次の 3 通りに分かれる。

| live runtime | 要求 | 結果 |
|---|---|---|
| 0 | planned replacement | cold transition |
| 1 以上、全て generic Terminal | planned replacement、seamless refusal なし | standby を stage し、old active の gate を通した seamless rollover |
| 1 以上、Agent credential あり | planned replacement | typed refusal。old active / current / Agent PTY / credential は維持 |
| 1 以上、Agent credential あり | `restart --restart-agents`、plan が全件成立 | 同じ barrier 内で live Agent を停止してから seamless rollover。successor が exact resume する |
| 1 以上 | planned replacement、seamless refusal あり | typed refusal。old active / current / PTY は維持 |
| 1 以上 | planned replacement、endpoint が沈黙 | typed refusal（`active unreachable`）。rollover IPC には到達しない。到達できない daemon がまだ PTY を所有している可能性は残るため、cold transition へ自動で落とさない |
| 1 以上 | replacement `--force`（`--restart-agents` なし） | 明示的な cold transition |
| 1 以上 | `stop` | 拒否。signal を送らず、`current` も PTY も registry も変更しない |
| 1 以上 | `stop --force` | cold transition |

拒否は typed であり、何を守ったか（Agent runtime 数と generic terminal 数）と、
seamless に保てなかった理由を示す。**守った数は live な種類だけを挙げ**、live でない種類を 0 として並べない。
`daemon stop` は rollover とは別契約であり、渡す先の successor が
そもそも存在しないため seamless refusal を報告しない。live runtime を明示的に手放したかどうかだけを問う。

拒否はさらに **次にできることを名指す**。ただし提示するのは、その拒否を実際に解く経路だけである。

| 拒否 | 提示する経路 |
|---|---|
| live runtime を守った seamless refusal（上表のうち `active unreachable` 以外） | close するか、`--force` の cold transition |
| `active unreachable` | `usagi daemon restart --force` だけ。close は提示しない（応答しない daemon を通して閉じられるものは無い）。`--restart-agents` は**名指しで除外する**（下記） |
| `mcp_authority_retained`（[rollover の routing 前提条件](#rollover-の-routing-前提条件)） | `daemon restart --restart-agents`。同じ provider conversation を resume する |
| `mcp_authority_retained` で、その rollover が既に `--restart-agents` を要求済み | 提示しない。credential が残った事実だけを述べる |

seamless refusal の側が `--restart-agents` を提示しないのは、**その flag も同じ seamless 前提を必要とする**ためである。
前提が欠けている状態で案内すると、利用者は同じ拒否へ戻るだけになる。`active unreachable` だけは
その除外を明文で書く。`--restart-agents` は `--force` を付けても transition を planned に保つ（successor が
会話を resume することがその flag の目的である）ので、`restart --restart-agents --force` は同じ endpoint を
要求して同じ拒否に戻る。応答しない daemon を前にした利用者がまさに手を伸ばす組み合わせなので、
どの組み合わせなら通るのかを拒否自身が述べる。逆に `mcp_authority_retained` は
`--restart-agents` が credential を 0 にして解ける拒否なので、そこでは名指す。守った会話を破棄する `--force` だけを
提示して唯一の破壊的な経路へ送ることも、解けない flag を案内して空振りさせることも避ける。

live Agent の拒否だけは、live runtime を手放さずに進む道が `--force` の他にもう 1 本ある。**`--restart-agents`
は Agent の PTY を維持する経路ではなく、provider conversation を維持したまま Agent process を作り直す経路**で
ある。plan の全件成立条件と停止・再開の順序は
[daemon restart による Agent integration 更新](#daemon-restart-による-agent-integration-更新)を参照する。

## service supervision

`usagi daemon install-service` は、その platform の supervisor へ前景 `serve` を登録する。
どちらも絶対 path の `usagi daemon serve` だけを起動する。

| platform | supervisor | 定義の置き場所 | login 起動 | 異常終了後 |
|---|---|---|---|---|
| macOS | launchd（LaunchAgent） | `~/Library/LaunchAgents/com.usagi.daemon.plist` | `RunAtLoad` | `KeepAlive` |
| Linux | systemd（**user** unit。systemd 240 以降） | `<config dir>/systemd/user/usagi-daemon.service` | `WantedBy=default.target` | `Restart=on-failure` |
| その他 | なし | — | — | — |

Linux が system unit ではなく **user unit** なのは、daemon が 1 人の利用者の PTY と Agent child を所有し、
その利用者の home 配下に data home を解決するからである。system unit は root で動き、まったく別の data home を
解決してしまう。unit の置き場所は `$XDG_CONFIG_HOME`（未設定なら `~/.config`）に従う。

**異常終了後の扱いが 2 つで異なる。** LaunchAgent の `KeepAlive` は無条件なので、意図した
`usagi daemon stop` の後でも launchd が daemon を起動し直す。systemd unit は `Restart=on-failure` を使い、
graceful な停止はそのまま停止として残し、crash だけを回復する。`usagi daemon stop` が停止の正規手段である以上、
supervision がそれを打ち消すべきではないという判断である。

Linux の user unit は既定でログアウト時に停止する。ログアウトをまたいで常駐させる場合は
`loginctl enable-linger <user>` を利用者が別途実行する（特権を要するため usagi は実行しない）。

install-service は supervisor の定義に **data home の組（`USAGI_HOME` の base と `USAGI_RUNTIME_MODE` の
mode）と workspace root だけ**を書き、token・credential・session state は書かない。

### 起動 directory を pin する

supervisor は install した shell の working directory を引き継がない。既定は systemd user unit が利用者の
home、launchd が `/` で、どちらも**利用者が選んだ workspace ではない**。daemon が束ねる workspace は
起動時 directory から決まる（[単一 daemon の 2 段 fence](#単一-daemon-の-2-段-fence)）ため、install-service は
install した process が解決した workspace root を定義へ書き込む（systemd は `WorkingDirectory=`、launchd は
`WorkingDirectory` key）。

pin しない場合は workspace root が home directory になり、利用者が選んだ project ではなく home 全体を daemon が
所有してしまう。workspace fence（`<workspace>/.usagi/daemon/daemon.lock`）と単一インスタンス lock
（`<data-dir>/daemon/daemon.lock`）が既定の `~/.usagi` data home で**同一ファイル**になる場合も、serve は 1 本の
descriptor を共有して安全に起動できるが、誤った workspace を選んだ事実は変わらない。client からの cold start は
`lifecycle_command` が project directory を pin しており、supervised start もこれに揃える。

workspace root が UTF-8 で綴れない場合は、base と同じく lossy 変換せず install を拒否する。

launchd も systemd も、install した shell の環境ではなく **supervisor 自身の環境**で service を起動する。
この組を書かない定義は supervise される daemon に data home を空の環境から再解決させてしまい、install した
process とは別の directory を掴ませる（一方で定義の stderr log path は install した process の selected
directory を指すため、log と daemon の mode が食い違う）。この組を渡す契約は、daemon が起動する Agent MCP
child に渡すもの（[Agent child の data home](#agent-child-の-data-home)）と同じである。base が UTF-8 で
綴れない場合は lossy 変換せず install を拒否する。

systemd unit では、`ExecStart` / `WorkingDirectory` / `Environment=` のように systemd が shell 風に分割する
field を quote し、`%` を `%%` へ escape する。quote しない path に空白が含まれると service は誤った argv で
起動し、escape しない `%` は unit specifier として展開される。`Environment=` は
`systemd.exec(5)` の記載どおり **`NAME=value` 全体**を quote する（値だけを quote する形に依存しない）。

unit が systemd に受理されることは、`systemd-analyze verify` に実際の unit を渡す test で確認する。他の test は
自分が生成した文字列との比較なので、systemd が拒否する directive や quote 形式を通してしまう。

supervisor は process supervisor であり、managed session や Agent の権威を持たない。手動の `start` と
supervisor が競合しても、active role の `serve` が保持する `daemon.lock` がその data directory の active を
決める。lock を取得できない process は IPC endpoint を公開しない。`uninstall-service` は supervision を止めるが、実行中 daemon の
停止は `usagi daemon stop` が担う。macOS / Linux 以外では service 操作は unsupported として失敗し、既存の detached
`start` 経路と client bootstrap による自動起動は変わらない。

## daemon data directory

daemon の process lifecycle と Unix transport は `<data-dir>/daemon/` を使う。これは daemon の
内部状態であり、利用者が編集する設定ファイルではない。

| path | 種別 | 用途 |
|---|---|---|
| `daemon.json` | JSON | 稼働中 daemon の pid と登録時刻を持つ lifecycle record。daemon は起動時に書き、endpoint cleanup 後に exact record だけを消去する |
| `daemon.lock` | lock file | active role の `serve` が保持する単一インスタンス lock（standby は取らない）。process 終了時に OS が解放する |
| `bootstrap.lock` | lock file | client の connect/start/restart/recover bootstrap を cross-process で直列化する |
| `lifecycle.lock` | lock file | 明示的な stop/restart と managed update の最終観測・handoff・serving 検証を直列化する |
| `pending-update.json` | JSON | managed update が保留した最新の build・request ID・再試行状態。worker の寿命から独立して保持する |
| `pending-update.lock` | lock file | 更新予約の保存・完了と worker の最終 empty check を直列化する |
| `pending-update-worker.lock` | lock file | 同じ data home の自動再試行 worker を単一にする |
| `initial-workspace.json` | private JSON | 起動時の owner、canonical root と workspace fence の device・inode。応答がないときの[再起動先](#停止再起動時の確認手順)の確認に使う |
| `agent-restart.json` | durable JSON | 停止前に記録する exact Agent 集合、item ごとの resume operation と完了状態 |
| `agent-restart.lock` | private lock file | 復旧 transaction の作成、同じ operation の進捗更新、operation を照合した削除を直列化する |
| `agent-restart-intent.json` | durable JSON | 新 CLI が保存する続行 intent。operation・source generation・exact runtime 集合が transaction と一致する場合だけ successor が反映する |
| `agent-restart-intent.lock` | private lock file | 続行 intent の保存と operation を照合した削除を直列化する |
| `bootstrap-broker-<digest>.lock` | lock file | sandbox 外の bootstrap broker を canonical workspace・executable path ごとに 1 process へ制限する |
| `bootstrap-broker-<digest>.sock` | private Unix socket | 対応する workspace・executable の read-only sandbox client から cold start だけを受理する |
| `bootstrap-broker-<digest>.json` | JSON | 対応する bootstrap broker の pid と `process_start_identity`。停止・テスト回収時に exact process を識別する |
| `record.lock` | lock file | `daemon.json` の read、save、incarnation-conditional clear を cross-process で直列化する |
| `current.lock` | lock file | current locator の publish と generation-fenced retire を cross-process で直列化する |
| `current.json` | private atomic JSON locator | active daemon generation の Unix socket endpoint を公開する。安全な publication の正本は [4. IPC の Unix transport](04-ipc.md#unix-transport) |
| `generations.json` | durable atomic JSON | cross-process generation registry。schema、document revision、各 generation の role / endpoint / process identity / expected・verified artifact、進行中 handoff を持つ。active role の `serve` は起動時に自分を単一 active として登録し、終了時に返却する（[first activation](#first-activation)）。standby role の `serve` は自分を standby として登録し、readiness 後に `verified_build` を記録する（[standby process の lifecycle](#standby-process-の-lifecycle)） |
| `generations.recovery` | private JSON | 直前に確定した世代記録の内容とチェックサム、対象ファイルの device・inode |
| `generations.lock` | lock file | `generations.json` の read・compare-and-swap を cross-process で直列化する |
| `allocations.json` | durable atomic JSON | global resource allocator。resource claim（owner generation・kind・capacity pool・producer operation・semantic digest・state・revision）、producer launch operation の full outcome、compact tombstone、consume ledger、expiry watermark を持つ（[owner-generation runtime shard と global resource allocator](#owner-generation-runtime-shard-と-global-resource-allocator)） |
| `allocations.lock` | lock file | `allocations.json` の read・compare-and-swap を cross-process で直列化する |
| `shards/<generation>.json` | durable atomic JSON | owner generation ごとの runtime shard。自 generation の resource reservation / child identity / runtime state、その resource の durable record 本体（Agent runtime record と generic terminal record を opaque payload として持つ）、in-flight terminal command、active consumer 向け outbox を持つ。writer はその generation の process だけである |
| `shards/shards.lock` | lock file | shard の read・compare-and-swap と回収を cross-process で直列化する |
| `generations/<generation>/sock` | Unix domain socket | generation ごとの IPC endpoint。socket と locator は所有者・permission・symlink を検証して利用する |
| `w/<digest>/root.json` | JSON | その subtree が属する canonical workspace root。subtree 名は短縮 digest なので、名前だけでは所属を証明できない。読み手は必ずこのファイルと突き合わせ、不一致は miss として次の候補（`<digest>-1`, `-2` …）を見る（[workspace state subtree](#workspace-state-subtree)） |
| `w/<digest>/sessions.json` | JSON | その workspace の managed session の lifecycle、operation journal、stable identity、Agent 作成時の exact creator、trusted repository root。daemon restart をまたいで共有する |
| `lifecycle-migration.json` | JSON | legacy layout（`daemon/sessions.json`）から subtree へ document を移した一方向 migration の記録。移した root・移動先・retire したかを持つ |
| `sessions.json.migrated` | 退役した legacy JSON | 移行時に subtree が既に authoritative な document を持っていた場合、legacy の bytes をここへ退役させる。調査用に残るが、どの build も再び読まない |
| `runtime-migration.json` | durable atomic JSON | legacy store から shard への一方向 migration の記録。schema、移行した generation、adopt 件数、証明不能だった件数を持つ（[legacy record の adoption](#legacy-record-の-adoption)） |
| `agents.json.migrated` / `terminals.json.migrated` | 退役した legacy JSON | migration が rename で退役させた legacy whole-snapshot store。bytes は調査用に残るが、どの build も再び読まない |
| `terminal-visibility.json` | durable atomic JSON | 終了済み terminal tombstone の workspace 横断 visibility ledger（`Observed` / `Dismissed` と compare-and-swap revision）。起動時と retention GC tick で保持中 terminal に prune される |
| `screens/<terminal-id>/<digest>.json` | immutable private JSON | 稼働中 Agent / generic terminal の永続化済み VT screen checkpoint（schema v1）。SHA-256 digest で content-addressed 保管し、総容量 budget（既定 16 MiB）は保存時に超過書き込みをスキップして既存履歴を保護し、未参照ファイルは retention GC で回収する |
| `pr-inventory.json` | durable atomic JSON | session ごとの canonical PR、last-known title/state、user-owned pin/dismiss、safe refresh state |
| `desktop-notifications.json` | durable atomic JSON | desktop notification の発火済み記録（active generation lease 下で atomic JSON として更新） |
| `user-decisions.json` / `.lock` | durable atomic JSON / lock file | workspace / session の意思決定ログと cross-process 直列化 lock |
| `dispatch.json` | durable atomic JSON | dispatchable agent、legacy prompt queue、dispatch run、caller↔worker binding のレジストリ。planned rollover 中の旧 draining generation も更新するため schema は旧 build と共通に保つ。run ID は既存の durable `OperationId` を使う |
| `dispatch-workspaces.json` | durable atomic JSON | Agent の workspace ownership、workspace/session ごとの prompt queue、run retention から独立した immutable session lineage、委譲 admission から child publish までの concurrency reservation。旧 draining generation が `dispatch.json` を whole-snapshot 保存しても未知 field として消されない sidecar |
| `inbox/<caller-session-id>/<caller-agent-id>.jsonl` | durable sequence JSONL | caller agent 単位の完了報告 inbox。fsync append、derived offset index、atomic ACK watermark、cross-process lock で、caller の停止中と daemon restart 後にも未 ACK 報告を保持する |

#### durable store の retention

`dispatch.json`・`dispatch-workspaces.json`・`user-decisions.json` は書き込みのたびに bounded 文書を
read-modify-write する。inbox は sequence journal へ追記し、ACK 済み履歴だけを bounded compaction する。上限が無ければ
N 回の操作で累積 I/O が O(N²) になり、週単位で動かす daemon では操作が永久に重くなり続けるため、各 store は
書き込み経路そのものに上限を持ち、maintenance tick の実行有無に依存しない。

| store | 上限 | 決して落とさないもの |
|---|---|---|
| dispatch registry | `dispatch.json` と `dispatch-workspaces.json` は各 2 MiB。終了済み run は 256 件、365 日を超えた履歴を古い順に破棄し、byte pressure でも最新 32 件を replay 用に残す | `Preparing` / `Running` の run と、その binding・admission。Agent record は履歴ではなく relaunch が再利用する identity なので対象外 |
| caller inbox | 1 caller あたり 4 MiB / 4096 件、ACK 済み 256 件、履歴 365 日。query page は最大 100 件 | 未 ACK の報告。count / byte 上限を保護対象だけで満たす append は既存報告を落とさず capacity error で拒否する |
| `user-decisions.json` | 終了済み 256 件。未応答は workspace あたり 128 件、daemon 全体で 256 件まで | pending の decision と、未 ACK の outbox event が参照する record |

未応答 decision は落とせない（応答を待っている呼び出し元が居る）ため、workspace または daemon 全体の上限に達した
場合は**既存を捨てずに新しい要求を拒否する**。daemon 全体の上限は、retire と adopt を繰り返した workspace ごとの
pending が 1 つの共有文書を無制限に増やすことを防ぐ。拒否は `resource_exhausted` で、durable state を一切変更しない
ため、人が backlog を消化したあとの retry が安全である。

dispatch registry と inbox は書き込み前に pretty JSON / JSONL の実 byte 数を検証する。count / age / byte の順で
安全な終了済み・ACK 済み履歴だけを compact し、それでも上限を満たせない mutation は `resource_exhausted` として
effect zero で拒否する。既存ファイルが byte 上限を超えている場合も全体を parse せず fail-closed にする。

inbox の query は `sequence -> byte offset` index から `cursor` 位置へ seek し、`limit` 件だけを読む。query 自体は
既読化せず、処理済み page の `next_cursor` を別の `agent_inbox_ack` effect で送る。ACK は atomic watermark の単調更新で、
応答 loss 時に同じ page を再読しても未読を失わず、duplicate ACK と restart 後の retry は同じ状態へ収束する。retentionで
消えた位置を明示 cursor が指す場合は expired として拒否し、先頭へ暗黙に読み替えない。

### tenant registry

daemon は起動した workspace だけでなく、**client が選んだ workspace を adopt して同時に serve する**。保持している
workspace 1 件（tenant）は「canonical root・`WorkspaceId`・保持中の workspace fence・lifecycle runtime」の組である。
同じ未保持 root への複数 handshake は miss・fence・runtime open・register を 1 transaction として直列化し、同じ daemon
が先に取った fence を後続 handshake が「別 owner」と誤認しない。後続は登録済み tenant をそのまま再利用する。

```text
daemon process（machine あたり 1 つ）
├─ tenant /…/AccelHack   fence ─ lifecycle runtime ─ w/<digest>/sessions.json
├─ tenant /…/usagi       fence ─ lifecycle runtime ─ w/<digest>/sessions.json
└─ 共有: locator / record / 単一インスタンス lock / generation registry / allocator / shard / dispatch / PR inventory
```

| 契機 | 動作 |
|---|---|
| 起動 | 起動時 cwd の workspace を **initial tenant** として登録する。fence は `serve` が既に取得しているので取り直さない（同じ process が同じ node へ 2 本目の `flock` を試すと拒否される） |
| adopt | client が `selected` で申告した workspace を、その handshake の中で adopt する。canonical 化 → workspace fence 取得 → state subtree 解決 → lifecycle document open → 登録の順で、`serve` の取得順と同じである |
| 拒否 | fence を別 process が持つ、root が解決できない、tenant 上限（既定 32）に達した場合は **その workspace だけ**を typed refusal にする。保持中の tenant の接続は影響を受けない |
| retire | 何もすることが無い状態が 10 分続いた workspace を自動的に返す（[遊休 workspace の retire](#遊休-workspace-の-retire)）。または `daemon retire <path>` が参照中でない 1 tenant を即時に返す。live runtime は `--force` でその workspace のものだけを terminate / reap し、起動 workspace と未完了 lifecycle work は force でも返さない |
| 起動 workspace を返す | この generation の handoff が durable になり、その workspace に仕事が残っていなければ、同じ sweep が起動 workspace の tenant と `serve` の fence を返す（[置き換えられた世代は起動 workspace を返す](#置き換えられた世代は起動-workspace-を返す)） |
| 停止 | shutdown は全 tenant を閉じ、fence を返す |

adopt は client の handshake の中で走るため、fence の待ち時間は起動時（departing owner を待つ 2 秒）より短い
200 ms に固定する。待ち続けると pre-handshake deadline に当たり、拒否ではなく切断として観測されてしまう。

#### 遊休 workspace の retire

adopt した workspace を保持し続けると、一度開いただけの workspace の fence を daemon が一日中握ることになり、
別 mode の daemon がその workspace を取れない。30 秒ごとの sweep が、次の 4 つがすべて成り立つ workspace を返す。

| 条件 | 理由 |
|---|---|
| `serve` が fence した起動 workspace ではない | その fence は process のものなので、tenant を落としても workspace は返らない。この workspace を返す経路は [置き換えられた世代は起動 workspace を返す](#置き換えられた世代は起動-workspace-を返す)だけである |
| registry の外に保持者が居ない | 接続中の client が次の request を送れる workspace は返さない |
| 自分の仕事が無い | 稼働中の generic terminal・Agent runtime、`creating` / `initializing` / `deleting` の session、未決着の operation のいずれも無い（`failed` の行は人を待つものなので保持理由にしない） |
| その状態が 10 分続いた | 離れて戻るたびに fence を churn させない |

観測できないものは **仕事がある**として扱う。runtime の lock が取れない、lifecycle document が読めない場合に
返してしまうと、まだ動いている worktree を 2 人目の owner に渡すことになる。保持を続ける代償は fence 1 つで済む。

返した workspace は次に選ばれたときに adopt し直される。retire は durable state を消さない（state subtree は残る）ため、
その workspace で動く CLI / MCP client（`bound` 申告）も、[workspace fence](04-ipc.md#workspace-fence) の解決が
state subtree から root を引き当てて adopt し直すので、開き直さずにそのまま使える。

**観測は registry の lock を持たずに行う**。live runtime の確認は PTY / Agent runtime の lock を取るが、request 経路は
逆順（runtime の lock → scope 解決 → registry）で進むため、registry の lock を持ったまま観測すると 2 つの順序が
交差して process 全体が停止する。sweep は「候補の選定（lock 内）→ 観測（lock 外）→ 確定（lock 内で再確認）」の
3 相で行い、確定時に参照数と fence を読み直す。

`daemon status` / `daemon retire` は workspace resource を選ばない unbound tenant IPC を共有する。inventory の正本は
ディスクに残る `w/<digest>/root.json` ではなく、稼働中 process の registry である。明示 retire は registry 内で対象を
`retiring` にして新しい resolution を止め、lock 外で lifecycle / runtime を確認・cleanup してから同じ entry と fence を
落とす。cleanup が失敗した場合は entry を再び解決可能に戻すため、race した handshake が解放途中の runtime を掴まない。

**daemon 全体で 1 つしかない registry の prune は、保持中の workspace ではなく「この data directory が知っている
workspace すべて」で判定する**。PR inventory の記録は session を key にし、Agent / dispatch inventory は workspace
ownership を別の durable fence として持つが、どちらも workspace の tenancy より長く生きる。retire で保持集合が縮んだ
ことを「session が消えた」と読むと、閉じただけの workspace の
記録（利用者が付けた pin / dismiss を含む）を消してしまう。判定材料は各 state subtree の lifecycle document で、
1 つでも読めなければ prune しない。

**workspace ごとに 1 つ**の資源（lifecycle document、fence）は tenant が持ち、**daemon ごとに 1 つ**の資源
（PTY registry、Agent runtime とその provisioner、teardown worker、PR inventory）は request が名指す
`workspace_id` で tenant を引く。daemon 全体で 1 つしかない集約（PR inventory の prune、Agent の session 再照合）は
**全 tenant の和**で判定する。1 workspace 分で判定すると他 workspace の記録を消してしまう。

#### 置き換えられた世代は起動 workspace を返す

planned replacement は旧 process を `draining` のまま生かして、所有している PTY を置き換えの向こう側まで serve させる
（[planned replacement](#planned-replacement)）。その process はもう誰の authority でもない: read と自分の terminal だけを
admit し、新しい仕事を起こす request はすべて拒否する。ところが起動 workspace の fence は `serve` が process 寿命で
握るため、遊休 sweep の対象外のまま旧 process が生きている限り保持され続ける。session が 0 件でも、新しい active
generation を含むすべての daemon がその workspace を「別 daemon が所有している（unverified owner pid hint …）」で
拒否される。

そこで同じ 30 秒 sweep が、**authority を durable に手放した generation の起動 workspace** も返す。

| 条件 | 理由 |
|---|---|
| handoff が durable になっている | `draining` という role だけでは足りない。[admission fence](#admission-fence) の barrier は registry commit の**前**に `draining` へ移り、commit しなければ `active` へ戻る。その窓で返すと、`active` に戻った process が自分の起動 workspace を失う |
| 自分の仕事が無い | 遊休 sweep と同じ fail-closed な観測。稼働中の generic terminal・Agent runtime・未完了 lifecycle work のいずれかがあれば、あるいは観測できなければ保持する |
| 単一インスタンス lock が同じ descriptor を共有していない | `$USAGI_HOME` が workspace の配下にあると 2 つの guard は同じ inode になる（[2 段 fence](#単一-daemon-の-2-段-fence)）。fence を返すと単一インスタンス lock も一緒に落ちるので、この場合は process 寿命まで保持する |

遊休 sweep の「registry の外に保持者が居ない」は条件にしない。起動 workspace の tenant handle は process 寿命で
保持される（workspace を申告しない接続がこの tenant に対して admit される）ため、その問いの答えは恒久的に
「居る」であり、条件にすると永久に返せない。代わりに「handoff が durable になった」ことが「もう新しい仕事は
起きない」を保証する。

返すのは registry の entry と fence の両方で、fence を返した後は新しい owner が自分の pid hint を fence node へ
書き直す。entry が消えた後の sweep は何もしないので、解放は高々 1 回である。

**返した後も、その root を申告する client にはこの generation が答え続ける**。handoff は「終わったあとも全参加者が
draining generation に到達できる」場合だけ開始してよく（[handoff protocol](#handoff-protocol)）、返した瞬間に
handshake が `workspace-mismatch` になると、まさにこの generation が保持し続けている terminal を読む client が
到達できなくなる。所有を返すことと答えることは別なので、保持していた tenant handle は残し、起動 root への
`selected` 申告と、起動 root とその配下への `bound` 申告をその handle に解決する（申告ごとの一致規則は保持中の
tenant と同じで、`selected` は完全一致、`bound` は配下を含む）。新しい workspace を開かないことと合わせて、
この generation は
**自分が知っている workspace にだけ答え、どの workspace も新たに fence しない**状態になる
（[4. daemon IPC#workspace fence](04-ipc.md#workspace-fence)）。

返した workspace は `tenant` の inventory から消えるため、`daemon status` にも handshake の拒否メッセージが並べる
serve 中 workspace にも現れない。その generation はまだそこの terminal を serve しているので、「一覧に無い」は
「到達できない」ではない。

standby から昇格した generation は workspace fence も単一インスタンス lock も持たない（[planned replacement](#planned-replacement)）。
返すものが無い一方、その generation の起動 workspace は旧 owner が fence を返した後どの process にも fence されない。
別 mode の daemon がその workspace を取れてしまうこの穴は昇格の時点から存在し、本節の解放はそれを早めるだけで
作り出してはいない。

### workspace state subtree

daemon の state のうち **workspace が所有するもの**（lifecycle document）だけを `daemon/w/<digest>/` の subtree へ
置き、それ以外（locator・record・単一インスタンス lock・generation registry・allocator・shard・dispatch・inbox・
PR inventory）は `daemon/` 直下に残す。前者は workspace ごとに 1 つ、後者は daemon incarnation ごとに 1 つだからである。

| 項目 | 規則 |
|---|---|
| digest | canonical workspace root を domain separation tag と length prefix 付きの SHA-256 に通し、先頭 6 byte を hex 12 文字にする（bootstrap broker key と同じ作り） |
| 所属の証明 | `root.json` の canonical root と[ディレクトリの識別情報](02-architecture.md#クリーンアーキテクチャとの対応)を照合する。識別情報の記録後に同じパスが別のプロジェクトに置き換わると、古い状態の利用を拒否する |
| 衝突 | miss のときは `<digest>-1`, `-2` … と候補を進める。16 件で打ち切り、共有せずに refuse する |
| socket | subtree を経由しない。generation socket は `daemon/generations/<generation>/sock` のままなので、`sun_path` の長さ予算は変わらない |
| 起動時の解決 | 起動 cwd を canonical 化し、**その path を含む adopted root のうち最長のもの**を採用する。subdirectory や session worktree（`<root>/.usagi/sessions/<name>`）から起動しても、workspace root が bind される |
| legacy layout | `daemon/sessions.json` があれば、初回の解決が document をその `repository_root` の subtree へ rename し、`lifecycle-migration.json` に記録する。subtree が既に document を持つ場合は上書きせず、legacy を `sessions.json.migrated` へ退役させる |

登録解除と、確認済みの欠落プロジェクトの整理は、対象の runtime mode で daemon を停止した状態で行う。
`usagi clean --apply` でも、消えたプロジェクトの登録とその daemon データを一緒に処理する。
登録だけが先に削除されていた場合も、Unite と前回のタブ履歴から対象パスを取り除く。
履歴の更新に失敗した場合は、再試行に必要な daemon の記録を残す。
対象の daemon が稼働中なら登録を残す。別の `USAGI_HOME` や runtime mode の daemon が
同じプロジェクトを開いている場合も、使用中のプロジェクトは整理しない。
ほかのプロジェクトの作業を確認し、使用中の daemon と同じ保存先・mode で
`usagi daemon stop` が成功してから再試行する。

CLI だけで使用したプロジェクトなど、TUI の登録一覧に表示されず、`Ctrl-X` で登録を解除できない場合も、
`usagi clean --forget <PATH>` で対象を確認できる。古い状態を保存した `USAGI_HOME` と runtime mode で
プロジェクトのルートを指定し、内容を確認して `usagi clean --forget <PATH> --apply` を実行する。

| 確認対象 | 登録解除時の動作 |
|---|---|
| 書き込み中の処理 | registry の lock と bootstrap・lifecycle・daemon の各 lock を保持する。世代交代や Agent の再起動が未完了の場合、または書き込み可能な世代の停止を確認できない場合は処理を中止する |
| プロジェクトの排他制御 | 元のプロジェクトに `.usagi/` が残っている場合、管理データを消す前に、すべての保存先と mode が共有する `<root>/.usagi/daemon/daemon.lock` を取得し、登録一覧の更新まで保持する。識別情報の一致しないディレクトリには lock を作成しない |
| 所有権 | 対象パスそのものの `root.json` と `sessions.json` の root を照合する。別の workspace と workspace ID や session ID が重複する場合は削除しない |
| 実行状態 | 対象のプロセスが稼働中または所有権不明なら削除しない。停止後の作成・削除途中の session は、Git 操作を再実行せずに記録を消す |
| 再起動時の記録 | `daemon/initial-workspace.json` を読み取り、記録された絶対パスが対象のルートと完全に一致する場合だけこのファイルを消す。記録の有無はプロジェクト内の削除権限に影響しない |
| 共有データ | 対象 ID に属する Agent、端末、dispatch、質問と回答、PR、通知、Memory、タブなどの記録だけを消す。操作 ID の再利用を防ぐ情報は残す |
| プロジェクト内 | 記録した識別情報が一致する場合だけ、現在の mode の usagi 管理ファイルを整理する。識別情報がない旧登録や照合に失敗した場合は、プロジェクト内のファイルに触れない。Git worktree、ブランチ、利用者のファイルは保持する |

所有権の確認に使う lifecycle は、関連データの削除が成功するまで残す。初回の起動に失敗して
`root.json` しかない場合は、その記録から workspace ID を推測せずに未初期化の登録を取り除く。
この場合はプロジェクト内の既存の lock だけを確認し、lock や保存先のディレクトリを作成しない。
最後にプロジェクトの登録一覧を更新する。途中で失敗しても、同じ登録から再試行できる。

同じリポジトリを再び開くと、ディスクに残した `.usagi/sessions/` の worktree を孤立した session として
再検出することがある。リポジトリに旧形式の `.usagi/memory/*.md` が残っている場合も、
新しい共有ストアへ[再度取り込まれることがある](02-architecture.md#markdown-永続化の-commit-contract)。
登録解除ではこれらの作業ファイルや Markdown は削除しない。

runtime mode は `USAGI_RUNTIME_MODE=production`（本番モード）、`USAGI_RUNTIME_MODE=development`（開発モード）、または `USAGI_RUNTIME_MODE=local`（ローカルモード）で明示する。production は `$USAGI_HOME` または `~/.usagi` 自体を使い、development はその `dev/` 子 directory、local はその `local/` 子 directory を使う。3 つの綴りはいずれも明示指定として尊重され、artifact の既定に上書きされない。環境変数を未指定または不正な値にした場合は、**その artifact に焼き込まれた既定 mode**（[artifact の既定 mode](#artifact-の既定-mode)）を使う。プロジェクト内の runtime state も同じ定義を使い、production は `<project_root>/.usagi/`、development は `<project_root>/.usagi/dev/`、local は `<project_root>/.usagi/local/` に保存する。旧 `device/` / `develop/` / `development/` との互換処理は行わない。
したがって development 中・local mode 中に本番用の record / locator / lock / daemon-owned state へ触れず、必要なら `USAGI_RUNTIME_MODE=development cargo run` で local mode のまま開発用状態を選べる。`USAGI_HOME` を明示しても同じ分離を適用する。daemon が起動する Agent の MCP server には選択した mode も転送するため、Agent の完了報告も同じ daemon に届く。

### artifact の既定 mode

`USAGI_RUNTIME_MODE` が未指定または不正な値のときに使う既定 mode は、**その artifact に焼き込まれている**。
利用者の shell が常にこの環境変数を持つことは強制できないため、env だけを既定の決め手にすると、
installer や service が意図した data home と、plain shell で起動した `usagi` が解決する data home が
食い違う。

| artifact | 既定 mode | 根拠 |
|---|---|---|
| source build（`cargo run` / `cargo test`） | local | 開発中の実行が本番 state へ到達しない |
| `production` feature を有効にした build | production | 配布 binary が利用者のデータを `$USAGI_HOME` / `~/.usagi` 自体へ置く |

焼き込みはルートパッケージの `production` feature（`usagi-core` の `production-runtime-mode` を有効にする）で
選ぶ。feature 無しの既定は local であり、**危険な向き（本番 state を書く）に明示的な build 時の指定を要求する**
非対称を保つ。`USAGI_RUNTIME_MODE` は artifact の既定を両方向へ上書きできるため、開発・調査の経路は塞がない。

### private directory の検査起点

通常は private directory までの全親 directory を検査し、root または実行ユーザーの所有、他ユーザーからの
書き込み不可を要求する（root-owned `01777` の一時 directory は許可する）。クラウド環境で `/` の所有者が
別 UID に見える場合は、起動元の shell で `USAGI_TRUST_ROOT` を設定し、検査の起点を明示できる。

```bash
export USAGI_TRUST_ROOT=/workspace
export USAGI_HOME=/workspace/usagi-state
export USAGI_RUNTIME_MODE=local
usagi daemon start
usagi doctor
```

| 条件 | 動作 |
|---|---|
| 未設定 | 従来の全親 directory の検査を使う |
| 起点 | 既存の絶対 path。実行ユーザーが所有し、owner の読み書き・検索を許可し、group/world 書き込みと特殊 permission bit が無い directory に限る |
| 起点より上 | 所有者の検査を環境提供側へ委ねる。親から起点を差し替えられない環境でだけ指定する |
| symlink / `..` | 起点までの symlink と `..`、起点以下の symlink を拒否する |
| 管理領域 | data home 側の private directory chain は起点以下に限る。起点自体は作成・chmod せず、setup 前後に同じ inode と権限を確認する |
| private directory / socket | 従来どおり実行ユーザー所有と `0700` / `0600` を要求する |

`USAGI_HOME` は保存先、`USAGI_TRUST_ROOT` は検査境界であり、役割が異なる。起点は data home を含む directory を選ぶ。
workspace fence の `<workspace>/.usagi/daemon` はこの設定の対象外で、親の `<workspace>/.usagi` が実行ユーザー所有かつ
group/world 書き込み不可であることを従来どおり直接検査する。設定が空・不正・起点外の場合は起動を拒否する。
macOS の `/tmp` や `/var` は symlink なので、起点には `/private/...` の実 path を指定する。
daemon、client、MCP child で同じ設定を使う。managed Agent の MCP 環境へ daemon が転送し、
`daemon install-service` は設定時の値を systemd / launchd 定義へ保存する。
workspace の env binding から検査境界を上書きすることはできない。

### CLI と再開準備の診断

`usagi doctor` は任意 CLI の version と `--help` にある起動オプションを時間・出力量制限付きで確認する。
未対応や確認失敗は警告にする。既存 daemon から予約中・稼働中の Agent 数、hook を受信した数、MCP 子プロセスの
claim が成功した数、再開用 ID を得た数、再起動計画と同じメタデータ検証を通った数を取得する。
初回入力前の AGY など証跡のないタブは未確認。認証成功、接続の継続、再起動の許可を保証する値ではない。
不足するタブは [daemon 画面](03-tui.md) で確認する。

[定期検査](../.github/workflows/agent-cli.yml) は週次と手動で固定版と最新版の CLI を検査する。
Rust の `codex_cli_compatibility_fixture` が出力する合成データの設定を実 Codex に渡し、
Claude の再開後の指示をローカル模擬 API で照合する。最新版では [Codex の非対話再開](../scripts/smoke-codex-resume.mjs) でも
存在しない ID の拒否、同一会話とモデルの継承、本文の重複がないことを確認する。利用者の既存設定や認証情報を引き継がない。
実モデルを使う [AGY 検査](../scripts/smoke-agy.mjs) は別途明示実行する。
`--subagent` は子の開始・終了と親の終了順も検査するため、対応版で子を呼び出せる環境が必要になる。

### doctor --fix の修復範囲

`usagi doctor --fix` は daemon / Agent の起動・停止・入替を行わず、data directory の次の項目だけを修復する。
対象はいずれも実行ユーザーが所有する実体に限り、symlink、他ユーザー所有の node、hardlink された file には触れない。

| 対象 | 修復 |
|---|---|
| data directory と `daemon/` | `0700` へ戻す。owner の read / traverse を失った directory（mode `0000` や `0300`）も対象にする |
| `settings.json` と `daemon/current.json` | `0600` へ戻す。owner の read を失った file も対象にする |
| 残留した endpoint | 到達できる daemon が無く、`daemon.lock` を取得できた場合に限り、読めない・壊れた `current.json`、endpoint が消えた locator、live generation が所有しない generation socket を回収する |
| `daemon.json` | 同じ条件で、壊れた record と、記録した process の生存を確認できない record を削除する |

mode を変える前に `lstat` で所有者と種別を確かめ、開いた descriptor が同じ device / inode を指すことを再確認してから
descriptor 経由で mode を確定する。owner の read を失って開けない node だけは、symlink を辿らない `chmod` で先に mode を
戻してから開き直し、同じ再確認を行う。`daemon.json` が記録する process の生存を確認できた場合は、record・locator・socket の
いずれも変更しない。process が既に居ない record と、start identity を持たないなど生存を観測できない record は、
[daemon record の state](#daemon-process-lifecycle) の `stale` / `unverified` と同じ規則で回収する。process へ signal は送らず、
`daemon.lock` の取得を active daemon の不在証明とする。

### Agent child の data home

daemon が起動する Agent child には、mode を適用する**前**の base（`$USAGI_HOME`）と選択中の mode の両方を渡す。child は同じ mode を base に再適用するので、daemon が使っている directory そのものに戻る。base と selected directory の対応は下表のとおりで、production は selected directory が base 自体である。

| mode | base（child の `$USAGI_HOME`） | daemon の selected directory |
|---|---|---|
| production | `$USAGI_HOME`（既定 `~/.usagi`） | base 自体 |
| development | 同上 | `<base>/dev` |
| local | 同上 | `<base>/local` |

この 2 つは常に 1 つの組として扱い、片方から path 操作でもう片方を導かない。production は base と selected directory が同じ directory なので、「selected directory から 1 階層上が base」と仮定すると data home の**親**（既定では利用者のホームディレクトリ）を選んでしまい、それが child の data home・sandbox の writable root として渡ることになる。

- child の `$USAGI_HOME` には **base** を渡すが、Antigravity / Claude / Codex sandbox の writable root には含めない。root coordinator
  からの cold start は、稼働中 daemon があらかじめ sandbox 外へ起動した固定 workspace の bootstrap broker に委譲する。
  broker は ping と daemon start だけを受理し、session sandbox と同様に data home の mutation は daemon IPC に閉じる。
  child は mode の子 directory を自分で作る必要があるため、root coordinator に selected directory だけを渡すことは
  できない。
- daemon 所有の global settings は **selected directory** から読む。`Storage::open_default` が書く場所と同じである。

開発環境に [Task](https://taskfile.dev/) を導入している場合、リポジトリルートの `Taskfile.yml` から mode を選んで起動できる。`task run` は local mode、`task dev` は development mode、`task prd` は release build の production mode を使う。各 task は `USAGI_RUNTIME_MODE` を明示するため、呼び出し元の環境変数には影響されない。

`usagi daemon` の lifecycle command には mode ごとの task を使う。task が決めるのは runtime mode と build profile だけで、`--` の後ろはそのまま `usagi daemon` へ渡す。したがって subcommand と flag の組み合わせは task 側で列挙しない。

| task | mode | build |
|---|---|---|
| `task daemon -- <args>` | local | debug |
| `task daemon:dev -- <args>` | development | debug |
| `task daemon:prd -- <args>` | production | release |

```bash
task daemon:dev -- status
task daemon:dev -- restart
task daemon:dev -- restart --force   # live runtime を明示的に手放す cold transition
```

`restart` は live runtime があれば seamless rollover を試み、その前提が欠ける場合だけ拒否する。`stop` は live runtime を
`--force` なしでは拒否する（[planned replacement](#planned-replacement)）。`--force` は task 名にかかわらず live PTY を
明示的に手放す cold transition である。`--` を省くと Task が `restart` を task 名として解釈するため、引数は必ず `--` の後ろに置く。

managed session state は repository 内の `.usagi/` ではなく、この shared daemon directory に保存する。最初の
起動時だけ従来の `<repository>/.usagi/lifecycle-state.json` があれば `sessions.json` へ atomically 移行して削除する。
repository-local な `state.json` の session record は採用せず、新しい lifecycle state は空の managed session 集合から始める。
`state.json` に残る notes 等は managed lifecycle とは独立した UI metadata として扱う。
以後の restart は起動 cwd に関係なく、同じ file に保存された trusted root を session runtime と generic terminal の `login-shell` profile の両方に使う。

`daemon.json` は `pid`、OS の `process_start_identity`、`started_at` を持つ。この lifecycle record は durable
incarnation fence であり、stale cleanup と conditional clear は record 全体を比較する。identity field を持たない legacy
record は読み取り可能だが owner unknown であり、自動 signal・stale reclaim・replacement start を行わない。
`pid` の受け入れ範囲と observation からの state 判定は [daemon process lifecycle](#daemon-process-lifecycle) が正本である。
`current.json` の型は generation、daemon directory からの
相対 endpoint、`active` または `draining` の state を持つが、shipping bind は常に `active` を即時 publish し、
standby / draining registry としては使わない。current locator と socket endpoint は永続データではなく、
planned daemon generation の終了時に owner が両方を回収する。locator の atomic publication、crash/failure 後の
復旧、generation-fenced retire の契約は [4. IPC の Unix transport](04-ipc.md#unix-transport) を正本とする。
`bootstrap.lock` / `lifecycle.lock` / `daemon.lock` / `record.lock` / `current.lock` は空の安定した同期 node として残る。この 5 node の
secure create / reopen 契約は共通であり、本節を正本とする。各 path は `O_NOFOLLOW | O_CLOEXEC` で開き、作成 fd を
`create_new` と syscall mode `0600` で作成し、`fchmod(0600)` してから regular file、effective UID、`nlink == 1`、
exact `0600` と `FD_CLOEXEC` を fd 上で検証する。reopen も同じ flags と invariant を要求する。restrictive umask `0777` または
create と `fchmod` の間の abnormal exit が残した、permission bit が `0600` の部分集合である node（mode `000` を含む）は、
private owner directory 内の exact path が symlink でない owner-owned regular single-link file である場合だけ `0600` へ
修復して secure reopen する。group / other bit を持つ broad mode、symlink、hardlink、non-regular node、owner / inode
replacement は修復せず拒否する。migration例外として、旧実装がprocess umaskで残したexact `0644` の
`bootstrap.lock`、data directoryの`daemon.lock`、workspace fenceの`daemon.lock`は、owner-owned regular single-link
fileである場合だけdescriptor検証後に一度`0600`へ正規化する。`record.lock`と`current.lock`は`0644`を含むbroad modeを
修復しない。

fd の lock 取得後には pathname を再度 `lstat` し、path と locked fd の device / inode が一致し、双方が上記 invariant を
満たすことを検証する。open と `flock` の間に path が swap / recreate されて別 inode になった場合は fail closed とし、
別々の inode を二人の writer が同じ lock として使うことを許さない。private directory 自体の mode-limited create と
trusted repair の契約は [4. IPC の Unix transport](04-ipc.md#unix-transport) を正本とする。

`shards/<generation>.json` と `allocations.json` は source-of-truth document として、writer ごとの一意 temporary
file に書き込み・fsync した後に rename で置換する。rename 後は対応可能な platform で parent directory も fsync
するため、途中の document を公開せず、電源断後にも rename を永続化する。保存に失敗した場合は既存の
document を置換せず、失敗した temporary file を削除する。

Agent runtime と generic terminal の durable state は、この owner shard と global allocator が正本である
（[owner-generation runtime shard と global resource allocator](#owner-generation-runtime-shard-と-global-resource-allocator)）。
各 process は自 generation の shard だけを書き、別 generation の document を置換しない。comparison と replacement は
1 つの cross-process lock 下で byte 単位に行うため、古い bytes を読んだ writer は勝てず、新しい document を消さない。
capacity と producer operation の authority は全 generation が共有する `allocations.json` にあり、そこへの write は
すべて compare-and-swap である。したがって draining owner の exit と新 active owner の spawn が同時に起きても
lost update が生じない。

daemon restart 時は全 retained generation の shard を spawn admission より前に読む。Agent runtime は
coordinator、semantic operation ledger、safe outcome を hydrate する。両 snapshot の未終端 runtime は
`identity_unknown` の reconcile state に atomic に移す。通常の Agent operation は `ownership_unknown` outcome
とし、committed resume final は source / replacement relation と完全な `TerminalRef` を保持して replay する。
死んだ daemon の PTY master は復元不能であり、PID だけでは child の所有権を証明できないため、この遷移は
attach、input、resize、kill、replacement spawn を行わない。runtime は元の workspace / session / worktree /
daemon generation / operation fence を保持したまま inventory に `live: false` として投影する。`exited` runtime
はそのまま残り、Agent の success / non-zero-exit outcome は同じ意味で replay する。

child を spawn した process は、その直後に OS へ問い合わせた process-start token と process group を
`ProcessIdentity` として記録する（[child identity](#child-identity)）。ただし record が verifiable であることの
証明は **spawn した process の process-local な観測**であり、durable な bytes ではない。したがって restart 後に
読み直した record は、token が残っていても `identity_unknown` として扱い、attach・input・kill・capacity release・
replacement spawn を行わない。observation が失敗した platform では、固定文字列を identity に昇格させず
`unverified` の record として残す。この record も同じく非 spawnable な safe failure である。ただし startup 時の
read-only OS observation が child の消滅を確定できた retired record は例外で、attach や signal の authority を得る
ことなく capacity を占有しない `interrupted` に移し、resume 用の履歴を保ったまま claim を解放する。OS token が
ある record は PID 不在または PID 再利用、
legacy `unverified` record は PID 不在だけを消滅の証明として採用する。PID が生存する場合、権限不足、platform read
failure はすべて unknown のまま予約を保持する。

旧 snapshot は次の launch による保存でも削除しない。snapshot の JSON 破損、未知 schema、重複 operation、
scope / generation / operation fence の不整合、または reconcile write failure は daemon startup を fail closed
にする。この状態では runtime を公開せず、spawn も snapshot の上書きも行わない。reconcile 件数と store failure
は日次 error log に記録され、session lifecycle vocabulary は変更しない。旧 Agent schema は欠けた semantic key
や outcome から成功を捏造せず、該当 operation を `identity_unknown` の非 spawnable safe failure として現 schema
に移行する。credential は hydrate せず、restart 後も ephemeral に失効する。旧 PTY 自体は resume せず、利用者には
inventory の `live: false` と typed safe error で非 live を明示する。

## PR 検出の投影

committed PTY output、または受理済み `agent_complete.result.pr` の canonical GitHub PR URL から PR identity を
検出する経路の正本はこの節である。検出結果を remote と突き合わせる cadence は
[PR refresh scheduler](#pr-refresh-scheduler) が正本で、別の関心事である。

structured completion の `pr` は caller inbox への fenced delivery が成功した後、worker の stable `SessionId` に対応する
inventory へ投影する。明示的な artifact field なので自動表示候補として扱う。duplicate report は request の artifact を
使わず、inbox に最初に保存された `Completed` report を読み直して同じ URL の投影だけを冪等に再試行する。late report、
`agent_fail`、session を持たない root worker、canonical URL へ変換できない短縮参照や不正値は inventory を変更しない。
inbox delivery は成果報告の authority、PR inventory は補助 projection であるため、projection の保存失敗は完了報告を
巻き戻さない。ただし tool response は retryable error とし、報告が inbox に残っている間は再送で保存済み artifact を再投影できる。

**検出は output の受理と同じ critical section では行わない**。PTY observer が runtime lock 内で行うのは journal への
commit だけで、lock を解放した後に同じ bytes を bounded queue へ submit する。scan と durable write は専用の
projection worker が所有する。したがって runtime lock の保持時間は子プロセスの出力量に依存しない。

| 段 | 実行主体 | lock | IO |
|---|---|---|---|
| journal への commit | PTY observer | runtime lock | なし |
| queue への submit | PTY observer | projection queue のみ | なし |
| scan と inventory 更新 | projection worker | inventory lock | 変化時だけ atomic write |
| structured completion の inventory 更新 | `agent_complete` handler | inbox commit 後に inventory lock | canonical URL による状態変更時だけ atomic write。冪等 retry は同一状態なら write なし |

### 増分検出と carry

端末ごとに空白・制御文字・`'"<>` で token を区切り、未終端の部分を次の chunk へ持ち越す。
`pull/423` が `pull/42` で分割されても、番号が確定するまで記録しない。
保持する token の長さと terminal 数には上限があり、上限を超えた分は持ち越さない。

文章中の URL は token が確定し次第、一覧に追加する。行頭から空白と URL だけが続く間は判定を保留し、
改行（LF・CR・CRLF）で[自動表示候補](03-tui.md#pr-modal-と-browser-effect)とする。
続けて文章が届いた場合はその時点で参考リンクとして記録する。terminal の終了時は改行のない末尾の URL も
参考リンクとして記録する。出力に欠落が生じた行の保留分は破棄する。
全体の reset や terminal 数の上限でどの行が欠けたか分からなくなると、以後、状態を保持していない terminal では
最初の改行を確認してから自動表示候補の判定を再開する。

### bounded queue

queue は未投影データを4 MiB、output・gap・exit・resetを合わせた項目数を4096件に制限する。
byte 上限では **incoming chunk を捨て、同じ順序位置に gap を記録する**。gap は
carry を破棄させる: dropped bytes を跨いで連結すると、出力に存在しなかった PR URL を合成し得るためである。
同一 terminal の隣接 chunk は merge 上限まで coalesce する。異なる terminal の gap や exit は byte を持たないため、
項目数の上限でも検査する。項目を追加できない場合、未処理の全項目を破棄して reset を先頭に置き、その後へ新しい
項目を追加する。worker は reset で全 terminal の未完成 token を破棄し、保存済み PR inventory は保持する。
過負荷中は未処理出力からの PR 検出や exit 時の未終端 token 検出を失う場合があるが、捨てた出力を跨ぐ URL の合成は行わない。

worker の停止は queue の close で行う。close 後に drain し終えると `recv` が終端を返して thread が終わるため、
worker は timer も shutdown flag の polling も持たない。

### durable snapshot の cache

`pr-inventory.json` は process 内で cache し、write-through で更新する。**PR を含まない chunk は store を読み書き
しない**。read は process ごとに 1 回の hydrate だけで、snapshot 応答も同じ cache から返す。write が失敗した場合は
cache を破棄する（memory が durable より先に進んだ状態を残さない）。

自動管理 entry は session ごとに 256 件までとし、上限では canonical URL 順の未保護 entry を入れ替える。
`pinned` または `dismissed` の user-owned entry は回収せず、全枠が保護済みなら新しい自動 discovery を無視する。
旧 snapshot の未保護な超過分も hydrate 時に回収して write-through する。canonical URL は GitHub の owner 39 byte / repository
100 byte 制約を満たすものだけ、provider title は最大 1,024 byte だけを受理する。さらに全 session を含む durable JSON は read と
write の両方を 8 MiB で拒否するため、process cache と whole-snapshot rewrite の最大量は有限である。

同一 process 内で inventory を書くのは projector だけであり、cross-generation の single writer 契約は
[owner-generation runtime shard と global resource allocator](#owner-generation-runtime-shard-と-global-resource-allocator)
の[他の shared writer](#他の-shared-writer) が正本である（draining owner は whole-save せず owner-local event を
publish し、active writer が適用する）。

### metrics

queue が落とした byte 数、coalesce した byte 数、記録した gap 数を公開する。いずれも byte と件数だけで、
terminal output・terminal identity・session identity は含まない。

## PR refresh scheduler

PR refresh/freshness 契約の正本はこの節である。daemon は committed terminal output または structured completion
から検出した canonical GitHub PR URL を `pr-inventory.json` に保存し、単一の低優先度 worker が 250 ms ごとに
schedule を進める。
同じ URL が複数 chunk または複数 session から登録されても scheduler は identity 単位で coalesce し、1 tick
につき最大 2 identity を canonical URL 順に claim し、2 request を並行実行する。remote provider は shell を介さない固定 argv の
`gh pr view <canonical-url> --json title,state,headRefOid,isDraft,reviewDecision,statusCheckRollup` で、1 request を 5 秒で打ち切る。provider は request ごとの
process group で起動し、stdout / stderr を並行して drain しながら各 256 KiB まで保持する。timeout、どちらかの stream の
上限超過、観測失敗では TERM、100 ms の grace、KILL の順に group 全体を停止して parent を reap する。parent が先に終了して
descendant が pipe を保持した場合も同じ回収を行い、raw output や実行環境を error へ載せない。provider 実行中は inventory lock
を保持しないため、slow provider が terminal output の commit や IPC snapshot を停止させない。

| 結果 | durable snapshot | 次回 schedule |
|---|---|---|
| discovery | last-known state を `open`、refresh state を `pending` として追加する | 即時 |
| Open success | safe title/state/draft/check/review を全対象 session に publish し、refresh state を `idle` に戻す | 60 秒後（freshness window） |
| Closed success | 同上 | 15 分後 |
| Merged success | 同上。squash merge 済み branch の安全な削除証明に使う exact `headRefOid` も保存する | schedule から除外 |
| provider / parse failure | last-known title/state を保持し、refresh state を `backing_off` にする | 2 秒から倍増し、最大 60 秒 |

schedule と retry attempt は process-local であり、inventory が durable SSoT である。daemon restart は pin 済み・
dismissed・`headRefOid` 保存済みの merged を除く保存済み identity を canonical URL 順に即時 schedule へ rebuild する。
旧 snapshot の merged entry に `headRefOid` が無い場合は一度だけ再取得して補完する。これにより wall clock や
前 process の一時 timer に依存せず、同じ snapshot から同じ順序で再開する。shutdown signal を受けた worker は
新しい claim を止める。実行中 request も 5 秒の provider timeout で bounded であり、process 終了後に publish
されない。
refresh worker は lifecycle SSoT の session 集合を各 tick で reconcile し、削除済み session の inventory と候補外の
schedule を回収する。PR snapshot の公開 field が変わる操作（失敗時の `backing_off` を含む）は revision を進める。

## desktop notifications

この節が OS 通知の対象・配信・重複抑制の正本である。daemon の背景 worker が保存済みの判断待ちと
PR inventory を約5秒間隔で観測し、TUI を閉じていても通知する。workspace の adopt や Agent の起動は行わず、
retire 済みでも lifecycle に session が残る workspace を対象にする。PR の変化を知る速さは
[PR refresh scheduler](#pr-refresh-scheduler)の取得間隔にも依存する。

| 通知 | 条件 |
|---|---|
| `usagi: decision needed` | 未通知で期限内の pending decision。root または利用可能な session に属するもの |
| `usagi: CI failed` | refresh 成功済みの open PR で CI が failing。draft も対象 |
| `usagi: review ready` | refresh 成功済みの open・非 draft PR で CI が passing または check なし、修正要求なし |

レビュー可能は人が PR を確認するタイミングを示し、必須 check・承認・マージ条件の充足を保証しない。
通知本文は project・session 名と PR 番号だけで、質問の title・本文・選択肢・回答や PR 本文を含めない。
TUI の質問 banner / badge / modal と Attention は従来どおり利用できる。

通知の状態は `<data-dir>/daemon/desktop-notifications.json` に保存する。同じ decision ID、同じ PR head と
通知状態は TUI の再接続・複数起動・daemon 再起動でも再送しない。PR head が変わるか、確認済みの状態が
変化した場合は再通知する。取得中・取得失敗・CI pending は前回状態を保持し、成功や回復とは解釈しない。
同じ workspace の複数 session にある同一 PR は一度だけ通知する。dismiss 済みのコピーは除外し、
pin で固定されたコピーより自動 refresh されるコピーを優先する。解決済み質問や削除済み session の記録は
完全な観測後に回収する。保存上限は4096対象・2 MiB、1回の配信は8件までで、残りは次回に送る。
観測・checkpoint の読み書きに失敗した場合は配信せず、次回に再試行する。

active generation だけが配信し、rollover は進行中の通知処理が終わるまで待つ。checkpoint を OS helper 起動前に
保存するため、保存直後の crash や OS 側の失敗でその通知が届かないことがある。OS の表示と保存は単一 transaction
ではなく、同じ通知を繰り返さない best-effort 配信である。未対応 OS、通知コマンド不在、通知の拒否や desktop service
の不在でも Agent・terminal・daemon の処理は継続する。失敗が続く間はログを一度だけ記録する。

macOS は `launchctl asuser` で実行ユーザーの context を選び、`osascript` の `display notification` を呼ぶ。
Linux は `notify-send` を使用する。ログイン中の desktop と
OS 側の通知許可が必要であり、daemon 停止中・PC の sleep 中の配信は行わない。helper は固定プログラムと
引数ベクトルで起動し、最大2秒、終了猶予100 ms、出力1 KiBで制限して回収する。runtime lock を保持して待たず、
shutdown は helper を中断して worker を join する。

## failure logging

daemon は想定外の失敗を検出した境界で `<data-dir>/logs/error-YYYY-MM-DD.log` に記録する。この節が daemon / TUI
共通の日次 failure log に何を残すかの正本である。

- IPC はすべての完成した response を送信前に観測する。`protocol_mismatch`、`capability_missing`、
  `generation_mismatch`、認証・権限拒否、capacity / backpressure、deadline、ownership、`unavailable`、`internal`
  を異常 response として、request surface、request ID、error code、retry、side effect、error ID、safe message とともに記録する。
- 入力検証、not found / stale target、通常の rollover・revision / idempotency / sequence conflict、busy、cancel、resync は
  client が処理する通常の制御結果であり、failure log へ記録しない。
- accepted socket / handshake / connection worker の異常、PTY allocation 後の child spawn・PID 観測・reader 作成の失敗、
  最外周へ返る IO error を記録する。Agent / terminal child の spawn 失敗は PTY stage、resource identity、OS の error reason
  を保持するため、`agent process could not be started` のような安全な client message だけで原因が失われない。
- IPC、PTY、observer など daemon worker thread の panic は process-wide panic hook が payload、**thread 名**、発生位置、
  PID、build identity（version・commit・target・artifact）、backtrace とともに記録する。build identity は実行中の binary に
  埋め込まれた値で、更新後に旧 daemon が残っている場合も区別できる。main thread の panic はこの hook で記録した後に
  最外周で通常の process error に変換して終了する。thread 名を残すのは、配布 binary の backtrace が frame 名を持たない
  場合でも「どの worker が落ちたか」を残すためである（長命 worker はすべて名前付きで spawn する）。配布 profile が
  symbol table を残す理由は [6. 開発規約](06-conventions.md#リリース)を参照する。
- daemon は lock の停止と client worker の枯渇を、接続の拒否が始まる前に記録する（下表）。

| 観測 | 記録する時点 | 記録しない時点 |
|---|---|---|
| daemon-wide な runtime lock（`agent runtime` / `terminal runtime`） | 1 回の取得待ちが 10 秒に達したとき（lock 名、待ち時間、残っている client worker 数）と、その lock が再び取れたとき | 停止が続いている間 |
| client worker 数（接続を受け付けるたびに判定する） | 接続上限の 3/4 に達したとき | 1/2 以下へ戻るまで（戻ったと判定した時点で 1 件記録する） |

client worker 数は accept のたびに数えるため、接続が来ない間は判定も記録も進まない。lock の停止の記録に添える
client worker 数は、終了したがまだ回収されていない worker も含む。回収は次の accept で行われる。

lock の取得待ちは、5 秒ごとに各 lock を取得する probe thread と、それを 2 秒ごとに観測する watch thread の組で測る。
probe thread は停止した lock でいっしょに止まるので、報告するのは別の thread である。probe は lock の持ち主への弱参照
だけを持ち、shutdown か持ち主の解放で終わる。shutdown では watch thread が probe の終了を最大 1 秒待って join する。
停止した lock で待ち続けている probe は join せずに残すので、lock が戻らなくても shutdown は止まらない。

ログへ request / response body、argv、環境変数、secret、terminal / provider の raw output は記録しない。これにより detached
`serve` の標準エラーが破棄される場合でも、起動失敗や異常終了の原因を日次 error log から確認でき、TUI は同じ失敗の
daemon-authored safe message だけを画面へ表示する。TUI 側の記録・表示契約は [3. TUI](03-tui.md#closeup-pane) に従う。

## durable operation

operation journal は operation ID、owner daemon generation、execution attempt、progress revision、status
を保存する。status は `accepted`、`running`、`cancel_requested`、`succeeded`、`failed`、`cancelled`、
`ambiguous` である。terminal status になった operation を同じ ID で restart しない。

durable store は、受理される create / remove operation の owner generation が daemon と一致することを
検証する。completion は `CompletionFence` と reducer transition の両方を満たす場合だけ反映される。
このため ACK loss や late worker で effect の結果を推測して二重実行しない。

daemon 起動時には未完了の create / initialize / delete journal を reconcile する。中断された create / initialize は
physical effect の完了を証明できないため再実行せず safe failure にして明示 recovery を待つ。中断された **delete は
resume する**（[session teardown worker](#session-teardown-worker)）。

完了した create のうち、journal が **delegated** と記録しているものは追加で reconcile する。`session_delegate_brief` は
worktree を作ってから dispatch するため、その間に daemon が停止すると caller の無い `available` session が残る。起動は
connection 受け付け前に、dispatch store にその operation の run も admission も**無い** delegated session だけを
compensating teardown で巻き戻す。run があれば結末は dispatch 側が所有するため触らない。判定は session 名について
journal 上**最後**の operation を見るため、巻き戻し後に同名で作り直した session を誤って対象にしない。契約の正本は
[7. MCP の delegation の atomicity](07-mcp.md#delegation-の-atomicity) である。

interrupted reconciliation は session を `failed`、対応 operation を terminal `failed` に同じ durable state で記録する。元の `OperationId` の再送は保存済み safe failure を返し、effect を再試行しない。operator が filesystem / Git の状態を確認・修復した後は、明示 recovery または新しい `OperationId` による許可された lifecycle 操作を使う。

旧 reducer が書いた `session.lifecycle = failed` と `operation.status = succeeded` の矛盾した snapshot は daemon open 時に保守的に補正する。failure stage、session name、operation の canonical semantic key が一致する operation だけを `failed` に戻して関連付け、成功 outcome や success hook は生成しない。この移行は effect の再実行可能性を推測しないため、自動 retry は行わず明示 recovery を待つ。

## background worker の待ち方

daemon が常駐して**何もしていない間のコスト**の正本はこの節である。

worker は tick を「10 ms ごとに shutdown flag を見に行く」形では待たない。shutdown 要求は flag が権威で、
edge は condvar が運ぶ。worker は「tick が経過する」か「shutdown が要求される」かのどちらか早い方まで park する
ため、**idle の daemon の timer wakeup は各 worker の意図した tick の回数だけ**になり、shutdown への即応は
tick の長さに依存しない。

| worker | tick | tick が決めるもの |
|---|---|---|
| PR refresh | 250 ms | 検出直後の PR に title / state が付くまでの遅れ（[PR refresh scheduler](#pr-refresh-scheduler)） |
| daemon custody | 1 s | 権威を失った daemon が自分を回収するまでの遅れ（[custody 喪失による self-shutdown](#custody-喪失による-self-shutdown)） |
| session teardown | 1 s | finalization に失敗している間だけ teardown を再試行する間隔。受理は即座に worker を起こす（[session teardown worker](#session-teardown-worker)） |
| decision maintenance | 250 ms | 期限切れの decision が `Pending` として読める残り時間 |
| retention GC | 30 s | idle 時に age budget と最小可視 TTL を反映するまでの遅れ（[final retention と aggregate GC](#final-retention-と-aggregate-gc)） |
| orphan cleanup | 1 s | 依頼された [session 成果物の回収](#session-成果物の自動回収)を始めるまでの遅れ。orphan resource の再棚卸し、[idle Agent の自動 sleep](#idle-agent-の自動-sleep)、[idle Terminal の自動 close](#idle-terminal-の自動-close) は同じ worker が 5 分ごとに間引いて実行する |

IPC accept は tick を持たない。listener の readiness descriptor と、shutdown 要求を写した descriptor を
`poll(2)` で同時に待つため、接続が来るまで wakeup は発生しない。lifecycle owner も同じく park し、
**signal 由来の shutdown と accept worker の異常終了由来の shutdown の両方**で起きる。signal handler は
flag を直接書くだけ（async-signal-safe だが condvar を notify できない）なので、delivery を要求へ変換する
専用の待ち手が signal を blocking で受ける。

tick を持たない待ち（lifecycle owner と、shutdown 要求を descriptor へ写す待ち手）も、condvar の edge だけには
頼らない。edge は即応のための経路で、flag は 1 秒ごとに読み直す。notify が待ち手に届かなかった場合でも、
shutdown は 1 秒以内に観測される。lifecycle owner は `daemon.lock` を持ったまま park しているため、要求を
見逃すと serving が止まった daemon が singleton を握ったまま残る。そうなると全 client の接続は拒否され、
stale recovery も singleton が生きているので owner を回収できない。1 秒の backstop はこの状態を防ぐ。
この読み直しは idle の間も 1 秒に 1 回の timer wakeup として残るため、上の「意図した tick の回数」には
この 2 つの待ち手の backstop も含まれる。

## session 成果物の自動回収

workspace の `.usagi/config.toml` に `[session.cache_cleanup]` を設定すると、active daemon の
5 分ごとの整理処理が、登録済み session を保持したまま指定した成果物ディレクトリを回収する。
ここが session cache retention の設定と動作の正本である。既定の `paths` は空で、自動回収は無効。
Cargo、Node.js などのビルドツールを呼ばず、明示した再生成可能なディレクトリだけを扱う。

```toml
[session.cache_cleanup]
paths = ["target"]
max_age_hours = 168
max_bytes = 10737418240
```

| 設定 | 意味 |
|---|---|
| `paths` | 各 session worktree からの相対ディレクトリ。例: `target`、`node_modules`、`.next`。保存しておきたい成果物は指定しない |
| `max_age_hours` | ディレクトリ内の最新更新からの保存時間。省略時は経過時間で回収しない |
| `max_bytes` | 指定ディレクトリの workspace 合計の割り当て済み bytes に対する soft limit。省略時は容量で回収しない |

`paths` を指定する場合は少なくとも片方の limit を指定する。0 は即時回収を意味する。
`.git` / `.usagi` を経由するパスは filesystem identity からも保護し、Unicode などの表記違いでも回収しない。
同一ディレクトリを指す表記違いは 1 件として計測する。指定した別のディレクトリを内包する場合は、
大文字・小文字などの表記違いを問わず、整理処理全体をエラーとして停止する。
容量の合計は各ディレクトリの計測値を加算する。ディレクトリ内の hardlink は重複計上しないが、
別ディレクトリ・session にまたがる共有 hardlink はそれぞれの計測値に含む。
期限を過ぎたディレクトリを回収し、容量が上限を超えていれば更新の古いものから追加で回収する。
稼働中・起動予約中・process ownership が不明な Agent / generic terminal の session は保持する。
workspace-root にそのような runtime がある場合は、その workspace の全 session を保持する。
現 daemon executable を含むディレクトリ、Git 管理下のファイルを含むディレクトリ、symlink を経由する
ディレクトリも保持する。保護対象があると合計は上限を超えたままになることがある。
Git 管理下かどうかは、session root が repository ならその index で判定する。mirror 構成の session root は
repository ではないため、対象 path を含む最も外側の nested repository の index で判定し、どの repository にも
属さない path は判定できないものとして保持する。
整理開始時と rename 直前に登録済みの Standby / Draining generation を観測した場合も回収を延期する。
usagi 外で起動したビルド、対象ディレクトリ内の binary を別 process として起動する操作、登録前の
Standby binary の準備・起動は観測できない。これらの操作を行う場合は、自動回収を無効にし、
手動の `--apply` も停止してから実行する。

容量は symlink を辿らずに背景 worker が計測する。回収直前には session identity、設定、runtime の
観測を再確認し、計測中に設定・runtime の観測が変われば次の pass に延期する。runtime lock 下では
設定、Git 追跡、filesystem identity、登録済み generation を確認してから短い rename を行う。
再帰的な容量計測と時間のかかる削除は lock を解放してから行う。
中断された削除は session 内の `.usagi/cache-trash/` に残り、次の整理で再試行する。
repository でない session root の `.usagi/cache-trash/` は Git 管理下のファイルを持たないものとして再試行する。
Git 管理下のソース、session、branch、会話履歴は保持される。再開時にはビルド・依存インストールが必要になる。

人間向け CLI の `usagi session cache` は容量、保護状態、回収候補を調べる dry-run を背景処理に渡す。
`usagi session cache --apply` は同じ policy での回収を背景処理に渡す。どちらも計測・削除の完了を待たず、
operation ID と `queued` / `running` を返す。`usagi session cache --status` は最新 job の進捗と
完了結果（`result`）またはエラーを表示し、再計測しない。job の状態は `idle` / `queued` / `running` /
`completed` / `failed`。同じ workspace・mode で処理中の要求はその job にまとめ、同時に回収しない。
計測と回収の mode が違う場合は、処理中の job の完了を確認してから要求する。
job は daemon の現在のプロセス内で保持する。daemon 再起動後は状態が `idle` に戻るため、必要なら再要求する。
既に rename した削除残骸は再起動後も再回収する。Agent の MCP credential からの
workspace 全体への cache 回収は受理しない。自動回収の結果・延期件数と整理処理のエラーは daemon の error log に記録する。

## session teardown worker

session remove の受理契約と teardown 実行位置の正本はこの節である。

**remove は即時受理し、worktree teardown は daemon 所有の worker が実行する。** 要求元の IPC 接続の中で走るのは
fast な durable transition（検証・`Deleting` への遷移・`DeletePlan` の永続化）だけであり、応答はその時点で返る。
巨大な `target/` を持つ session（coverage 実行後は数 GB）の削除は分オーダーになるため、teardown を接続内で走らせると
どの client も attempt deadline（[4. daemon IPC の attempt deadline と reconnect
budget](04-ipc.md#attempt-deadline-と-reconnect-budget)）内に応答を受け取れない。受理を前倒しすることで、削除中も
同じ接続に並んだ他 request（session 一覧・terminal・agent）が即応答し続ける。

```text
client ── session_remove ──▶ IPC handler
                              begin（session lock 下・Deleting へ遷移・DeletePlan を永続化）
                            ◀── accepted { operation_id, revision, snapshot }
                                    │  worker を起床させる
                        teardown worker（1 thread・直列 drain）
                              nested worktree を子から Git で除去 → session tree を除去
                              owner repository から exact session path の登録を除去 → branch 削除
                              session lock を短時間だけ取り、outcome を確定
                                    │
client ── session_list ─────▶ deleting 行 → 完了で消滅（失敗なら failed + 理由）
```

| 性質 | 契約 |
|---|---|
| queue | 新設しない。`lifecycle == deleting` かつ `delete_plan` を持つ record が未完了 teardown の集合である（durable state から導出） |
| 並列度 | worker は 1 本・直列。N 件の削除が同時に filesystem を飽和させない。queue 深さは session 数で有界 |
| 起床 | 起動時、削除の受理時、新しい workspace の登録後に未完了の削除を確認する。一部の workspace の状態を読めなくても、読み取れた分の削除を進める。状態の読み取りか削除結果（成功・失敗）の保存に失敗した場合だけ 1 秒ごとに再試行する。待機中は durable state を読まない |
| 冪等性 | 同一 `operation_id` の再送は journal replay。`deleting` な session への新しい `operation_id` は進行中 operation を返し、teardown を二重投入しない |
| daemon 終了時 | 終了要求を受けると、セッションツリーの走査・削除と、Git 登録・ブランチ回収のためのリポジトリ探索をエントリ単位で中断し、実行中の Git 子プロセスを停止・回収する。worker の終了を待ってロックを解放する |
| resume | 削除が完了した場合は終了要求と重なっても結果を確定する。中断した削除は `deleting` と元の `DeletePlan` を保持し、次の daemon がその workspace を開いたときに再開する。既に消えた対象は削除済みとして扱う |
| 残存登録 | physical tree の除去後、trusted workspace root を Git の実行元にして exact session path の `git worktree remove` を再実行する。中断時に session の `.git` file や directory が先に消えても、owner repository の登録を回収してから branch 削除へ進む。登録の撤去に失敗した場合は branch を残して `failed` にする。対象外の stale worktree は prune しない |
| 既に終端状態 | git が owner repository を解決できない対象と、owner の write を拒否する directory は teardown を止めない。前者は解決可能な repository が無いため no-op として進み、後者は owner の read/write/traverse を回復してから除去を再試行する（[終端状態と復旧](#teardown-が終端状態とみなす形)） |
| completion fence | 確定時の state から再計算する（受理時 revision は teardown 完了時点では陳腐化している）。identity は session incarnation・attempt・受理 operation で fence され、journal の owner generation を使うため restart 後の worker も同じ operation を確定できる |
| 失敗 | `failed` + 原因を含む safe summary（`could not remove the session worktree "<name>": <理由>`）を durable に残す。名前は保持されるため同名 create を local validation で拒否する。未コミット変更の commit/stash や未マージ branch の merge など原因を解消してから失敗 record を remove すると、同名 create が再び通る |
| path confinement | request と `sessions.json` read の両方で canonical session name を検証する。worker は physical tree と owner repository の登録を除去する直前にも target が canonical repository の `.usagi/sessions/` 直下であり、session container/target に symlink escape がなく、repository root・data home・filesystem root 自体ではないことを再検証する。不正・解決不能なら以後の effect を実行しない |
| branch | client の通常の `session_remove` は worktree 撤去後に下記のマージ確認を経て `git branch -d -- usagi/<name>` で branch も削除する。daemon-owned PR inventory に merged PR の exact `headRefOid` があり、撤去後に完全修飾した `refs/heads/usagi/<name>` の HEAD と一致する場合だけ squash merge 済みと証明して `git branch -D` を使う（同名 tag は証明に使わない）。PR inventory を読めない場合は証明なしとして安全な `-d` に退避する。PR 後の commit などが未統合で削除を拒否した場合は branch を残し、session は safe summary を持つ `failed` 行として残るため成果は失われず、同名作成フォームの live validation にも反映される。client が worktree force と `DeletePlan.force_delete_branch` を対で送った remove だけは `git branch -D` で削除する。TUI では Switch の `Ctrl-X`、Closeup の `close -f`、Overview の `session remove <name> --force` と `session remove -s --force`、削除失敗行を Enter で選んで破棄確認へ Yes と答えた recovery がこれを送る。plain `x` / `X` は remove 自体を送らない。`session cleanup`、`--force` を付けない Overview の `session remove`、`--purge-orphan` を伴わない CLI・MCP の force remove は対を送らないため安全な `-d` のままである。daemon 所有の compensating teardown も、dispatch 前で成果がないことが確定しているため同じ `DeletePlan.force_delete_branch` を使う（checkout 中の branch は削除できない） |
| 手動で作る一時 branch | session の削除に合わせて回収したい local branch は `usagi-tmp/<session-name>/<topic>` で作る。通常の remove は各対象 repository でこの接頭辞の枝を `git branch -d` で削除する。worktree force と branch 破棄を対で指定すると `-D` を使う。別 worktree で使用中の枝は Git が保護し、拒否された場合は原因を解消して再試行できる。任意名の枝・tag・remote ref は回収対象外。旧版で受理した削除、orphan recovery、作成の補償削除は元の削除範囲を保つ |
| Agent | worker は対象 `SessionId` の live Agent を fenced terminal identity で terminate/reap する（[reap の上限](#terminate-後の-reap-の上限)）。終了済み・interrupted を含む全対象について、まず terminal state を durable inventory へ保存して global allocator の capacity claim を解放し、その後に Agent runtime record を除去してから worktree を撤去する。Agent の終了またはどちらかの保存に失敗した場合は worktree を残して retry する |
| generic terminal | Agent と同じ順序で、対象 `SessionId` の generic terminal も worktree 撤去より前に terminate/reap し、終了状態を保存して capacity claim を解放してから record を除去する。session の shell terminal も worktree 内に cwd を持つ child と capacity claim を握るため、残すと `git worktree remove` が使用中で失敗し、claim は daemon の生存中ずっと pool を占有する。reap に失敗した場合は record を残して retry する。`SessionId` を持たない workspace-root terminal は対象外である |

通常の branch 削除では、session branch と一時 branch のそれぞれについて、削除直前に
`git show-ref --verify` で `refs/heads/<branch>` と対象 repository の `HEAD` の OID を取得する。
この 2 つの OID を `git merge-base --is-ancestor` に渡し、現在の `HEAD` に統合済みか確認する。
対象 branch が既に消えていれば削除済みとして扱う。branch があっても `HEAD` が未作成なら削除を拒否する。
どちらの参照が欠けていても、同名の tag を代わりに使わない。
`git branch -d` は upstream があればそちらへの統合を確認するため、`git push -u` だけで削除を許す場合がある。
usagi は `HEAD` への統合を確認できた場合だけ `git branch -d` を実行し、Git が拒否した場合も branch を残す。

daemon 起動時は canonical な `.usagi/sessions/` 直下も走査し、lifecycle state に所有者がいない物理 entry を
`Failed` / `Integrity` の recovery row として採用する。採用は attach authority を与えず、actual local branch、dirty、
workspace root の現在の `HEAD` に未統合な commit 件数だけを safe failure summary に投影する（status の filename と Git stderr は
投影しない）。actual branch が `usagi/` namespace の local branchで、worktree が clean、未統合 commit が 0 件の場合だけ
通常の remove を受理し、actual branch と規約上の `usagi/<session-name>` branch を Git の安全な `-d` で回収する。
削除要求ごとに worktree を診断し、dirty、未統合、detached、`usagi/` 外 branch、診断不能、linked worktree でない entry は
worktree `force` 単独でも保護する。利用者は変更を commit/stash し、branch を PR で基点へ統合してから再実行する。
内容を破棄すると確認できた integrity orphan だけは、CLI の
`usagi session remove <name> --force --purge-orphan`、MCP `session_remove` の
`force: true, purge_orphan: true`、または TUI で exact integrity row を選択して `Ctrl-X` を押すことで
exact session target を回収できる。

`purge_orphan` は `force` との対が必須で、新たに削除を受理する対象は `failed/integrity` の orphan と、
その削除に失敗して `failed/delete` になった同じ orphan に限る。削除中の orphan に新しい `operation_id` で
再度要求すると、進行中の operation を返し、破棄許可は変更しない。
削除失敗後の再試行では、残っている worktree を再診断し、前回の破棄許可は引き継がない。
記録した branch と現在の branch が異なる場合や、worktree の一部だけが残って記録した branch を確認できない場合は、
破棄を指定しても削除を拒否する。残ったファイルと Git の登録を手動で確認してから再試行する。
worktree が撤去済みの場合は、記録した branch を再び回収対象にする。

mirror 構成の orphan は nested repository ごとに診断する。全 repository の linked worktree が session tree に揃い、
その actual branch が同じ `usagi/` namespace の local branch で、すべて clean、各 repository の `HEAD` に対する
未統合 commit の合計が 0 件の場合だけ通常の remove を受理する。worktree が欠けた repository が 1 つでもあれば
linked worktree でない entry として扱う。
effect 直前の canonical path confinement は通常 remove と同じく再検証し、session container 外や保護 root を削除対象にしない。

daemon 起動時にも session lifecycle の全 `SessionId` と Agent inventory を照合する。session record が既に無い
Agent は旧 teardown が残した orphan として、terminal state の保存による capacity claim 解放を先行させてから durable
inventory と retention ledger から回収する。したがって record 除去と daemon restart を繰り返しても削除済み session の
claim は Agent concurrency pool を占有し続けない。root Agent は `SessionId` を持たないため、この照合の対象外である。

compensating teardown は、`session_delegate_brief` が作成したが dispatch に至らなかった session を巻き戻すために
daemon 自身が admit する removal である。client が要求できる removal ではなく、force と branch 削除は payload で
選べない。契約の正本は [7. MCP の delegation の atomicity](07-mcp.md#delegation-の-atomicity) である。

client 側の表示は既存の投影で足りる。受理直後から `deleting` 行が見え、完了で消える。TUI は `deleting` 行を
削除中の行として描画し、`SessionLifecycle::capabilities` により attach も再 remove もできない。MCP の
`session_remove` は受理を返す（[7. MCP サーバ](07-mcp.md#session-lifecycle-の受理契約)）。

設計判断（却下した代替案・fence の単位・crash 時の再開契約）は
[13. daemon singleton と session teardown](proposals/13-daemon-singleton-and-teardown.md) を参照する。

### terminate 後の reap の上限

Agent と generic terminal の terminate/reap（session close・teardown、compensate、sleep、interrupt、
`retire --force`）は daemon 全体の runtime lock を保持したまま行うため、kill した child の終了待ちを 2 秒で打ち切る。
kernel が child の終了処理を終えない場合（macOS では exit 途中の process が `E` 状態のまま残ることがある）でも、
他の全接続を lock 待ちで止めないためである。

期限内に reap できなかった child は SIGKILL 済みで以後何も実行しないため、terminate 成功として扱う。
runtime record は process を終了済みとして解決し、capacity claim も解放する。error log には
`action=terminate-reap` を記録し、その child は lock を保持せずに poll する background reaper が、終了した時点で reap する。
kill の送信または status の取得に失敗した場合だけが terminate/reap の失敗である。

### teardown が終端状態とみなす形

teardown の冪等性は physical tree と Git の登録の両方を対象にする。checkout が消えただけでは登録の消滅を意味しない。
以下の状態では、owner repository から対象の登録を回収するか、残った tree を除去できる状態へ戻してから進む。

| 形 | git / OS が返すもの | teardown の扱い |
|---|---|---|
| session の `.git` file または checkout directory が消え、owner repository の登録が残っている | branch 削除が `used by worktree` で拒否される | tree 除去後に owner repository から exact session path の `git worktree remove` を再実行して登録を回収し、その成功後だけ branch 削除へ進む |
| worktree の administrative directory（`.git/worktrees/<name>`）が消え、tree だけ残っている | `git worktree remove` が `fatal: not a git repository: <admin dir>` | worktree の登録は既に無いため no-op として進み、tree の除去へ移る |
| workspace root が repository でなくなっている | マージ確認または branch 削除で Git が `fatal: not a git repository (or any of the parent directories): .git` を返す | 削除すべき branch を持つ repository が無いため no-op として進む |
| session tree の中に、linked worktree として読めない `.git`（空の file、`gitdir:` を持たない file、登録と対応しない pointer）がある | その directory 以下で実行した Git が `fatal: invalid gitfile format: <path>` | linked worktree として数えず、そこでは Git を実行しない。tree の除去でそのまま削除する |
| session tree の中の linked worktree の撤去を Git が拒否する | `git worktree remove` が失敗する（未保存の変更、lock など） | force でない remove は tree を消す前に失敗として止まる。force remove は拒否を error log に記録して tree の除去へ進む |
| 管理対象の worktree が lock されている（`git worktree lock`） | `git worktree remove` / `git worktree remove --force` が `fatal: cannot remove a locked working tree` | force でない remove は lock を解除せず、tree を消す前に失敗として止まる。force remove は tree の除去後に owner repository から `git worktree remove --force --force` で登録を回収し、拒否された理由を error log に記録する。checkout が既に消えている登録も同じ手順で回収する |
| session tree に owner の write を拒否する directory が含まれる | `remove_dir_all` が `PermissionDenied`（directory は自分の子の unlink を拒否する） | owner の read/write/traverse を tree 全体へ回復してから、除去をその attempt で一度だけ再試行する。mode を実際に変えられなかった場合は元の error をそのまま返す。走査は symlink を辿らず link 自体で止まる |

owner の write を拒否する形は session の tree 配下で動いた process が残す。該当 directory が 1 つ残るだけで、
その session は自分で自分を削除できなくなる。teardown は原因を診断せず、除去できる状態へ戻してから進む。

session tree の中身は Agent や build tool が自由に置くため、その内容が force remove を止めることはない。
package manager が cache へ置く空の `.git` file、Agent が作った clone、その clone の linked worktree は、
いずれも tree と一緒に削除する。force remove が Git の拒否を越えて進むのは tree の中の撤去だけであり、
管理対象の worktree の登録は tree の除去後に owner repository から回収する。Git は lock された worktree の登録を
`--force` 1 つでは手放さず、登録が残ると `usagi/<name>` branch の削除も拒否する。そのため force remove は、
この回収を Git が拒否した場合に限り `--force --force` で再実行し、`forced session removal overrides git for <path>: <理由>`
を error log に記録する。再実行も拒否された場合は force でも teardown の失敗である。tree の外の repository が session tree の中へ作った管理対象外の linked worktree は、
撤去を拒否された場合に限り、その repository 側へ登録が残る。

workspace root が repository でない mirror 構成では、teardown は workspace root の下にある nested repository を
列挙し、worktree の登録回収（lock された登録の force 回収を含む）と `usagi/<name>` branch の削除を repository ごとに行う。
この列挙は session create の mirror と [orphan Git resource の棚卸し](#orphan-git-resource-の棚卸し)が共有する。

squash merge の証明も repository ごとに行う。remove は各 repository の `refs/heads/usagi/<name>` の HEAD を読み、
PR inventory の merged PR の `headRefOid` と一致した HEAD だけを `DeletePlan.merged_head_oid` へ `,` 区切りで保存する。
teardown は自分の HEAD がその中にある repository の branch だけを `git branch -D` で削除し、他の repository は
安全な `-d` のままにする。

#### nested directory を Git が repository と認めない場合

列挙は directory が `.git` entry を持つことだけを見る。`.git` が空または壊れている directory では、Git はその場で
失敗するか（内容が gitfile として読めない file）、上位へ探索を続けて workspace を囲む別の repository（workspace の
外にあり得る）を答える（空の directory など）。後者で Git を実行すると、その上位 repository の `usagi/<name>` branch や
worktree 登録に作用してしまう。そのため、列挙した nested directory で session の Git effect を実行する前に
`git rev-parse --resolve-git-dir .git` で、その `.git` entry 自体が repository を指すことを確認する。この probe は
上位を探索しないため、通常の repository、linked worktree、submodule の checkout、`.git` が指す bare repository は
いずれも受理され、それ以外は拒否される。

| probe の結果 | 扱い |
|---|---|
| `.git` entry が repository を指す | その directory で Git を実行する |
| Git が `.git` entry を repository と認めない | 実行せず skip する |
| probe 自体を実行できない | teardown と branch HEAD の読み取りは失敗にする（teardown は次の drain で再試行する）。orphan 診断は診断不能とし、session status は失敗を返す |

この確認は次の処理に適用する。workspace root 自身が repository である場合、および workspace root を直接 Git に渡す
場合には適用せず、従来どおりである。

| 処理 | skip したときの扱い |
|---|---|
| teardown の worktree 登録回収、`usagi/<name>` branch と一時 branch の削除、squash merge の証明に使う branch HEAD の読み取り | `session Git effects skip the nested repository <path>: <理由>` を error log に記録し、残りの repository で続行する |
| orphan session の診断 | 同じ行を記録し、skip が 1 つでもあれば全体を診断不能（登録済み worktree でない entry と同じ扱い）として安全な回収を許可しない |
| session status の観測 | その directory を status に含めない。status は繰り返し読まれるため error log には記録しない |
| session create の mirror | 下記 |

session create は、拒否された nested directory の `.git` entry の中身で扱いを分ける。どちらの場合も上位 repository の
worktree を session tree に作らず、teardown が回収できない resource を残さない。

| `.git` entry | create の扱い |
|---|---|
| 空の file（空白のみを含む）または空の directory | cache や vendored tree に tool が置く marker とみなし、その directory を session tree に含めずに続行する。`session create leaves out the nested directory <path>: <理由>` を error log に記録する |
| それ以外（中身のある壊れた repository） | `nested repository <path> is unusable: <理由>; repair it, or remove <path>/.git …` で create を失敗にし、作成済みの worktree・branch と session tree を補償処理で取り消す |

## terminal ownership

terminal registry は daemon generation が所有する `TerminalRef` を key にする。attach は snapshot と
subscription を atomically 作り、detach と client disconnect は当該 connection の attachment だけを
外す。PTY、output journal、process ownership は client disconnect では解放しない。

raw output は terminal ごとに最大 64 KiB の bounded retention window として offset を付けて保持する。
連続 output は一つの retained segment に coalesce し、上限超過時は古い prefix を byte 単位で trim
するため、byte 数だけでなく segment metadata も bounded である。attach client は snapshot の
`base_offset` と `output_offset` を検証した後、連続する output offset を適用する。journal に残らない
cursor、sequence gap、epoch mismatch は resync を要求する。
registry は terminal grid / scrollback の唯一の権威でもある。terminal ごとに VT screen を 1 つ持ち、
受理した全 byte を feed し、resize で screen を reshape するため、attach / resync / resize の snapshot は
bounded journal の先頭位置に依存しない完全な screen state を返せる（wire 表現と revision の正本は
[4. IPC](04-ipc.md#snapshot-payload-と-revision)）。可視 grid と scrollback の cell の確保数は
terminal ごとに 524,288 cell、process 全体で 2,097,152 cell を上限とする。例えば
80×24 の新規 terminal が最初に保持するのは可視 grid の 1,920 cell で、出力により scrollback が生じた分だけ増える。
process-local budget のうち 524,288 cell は可視 grid のための reserve であり、scrollback は全 terminal の合計で
残りの 1,572,864 cell までしか保持しない。Agent と generic terminal は別の registry を持ち同じ process-local budget を
共有するため、reserve が無いと一方の registry の scrollback が上限を埋め、他方の起動と resize を止める。
新規登録と resize は可視 grid がいずれかの予算を超える geometry を cell 確保と PTY effect の前に拒否する。
resize を PTY が受理したら、新しい行数・列数で収まる分まで古い scrollback を先に捨て、残る各行の
cell 確保数を新しい列数に合わせる。代替画面の表示中は保存した主画面も同時に変更する。
出力によるスクロールでも、次の行を確保する前に必要な分だけ古い履歴を捨てる。予算により捨てた行は
`screen_trimmed_rows` に計上する。

代替画面への切り替え（`DECSET 47 / 1047 / 1049`）では、その terminal の履歴を必要な分だけ減らして両画面の領域を確保する。
履歴の残り枠は両画面で等分し、片方の余りを他方に回す。代替画面に履歴がないときは、主画面が全枠を使える。
他の terminal の保持分を除いた残りと端末ごとの上限のどちらかに両画面の可視 grid が収まらない場合は、
切り替えを見送り、`alternate_screen_refusals` に計上して主画面に出力を続ける。
このとき、切り替え要求を処理した出力までの journal を破棄する。切り替え前の offset で再開する client は
`resync_required` を受け取り、snapshot を再取得する。revision 2 以上では最新の checkpoint を返し、
revision 1 では破棄後の raw tail（直後は空）を返す。

新規登録、resize、viewport を伴う attach の可視 grid が process-local の残りに
収まらないときは、拒否する前に同じ registry の他の screen から古い scrollback を回収する。回収は次の順で行い、
各段階の中では保持量の大きい screen を先にする。可視 grid は回収しない。

| 順 | 回収元 |
|---|---|
| 1 | 終了済み terminal |
| 2 | どの client も attach していない live terminal |
| 3 | client が attach している live terminal |

終了済み terminal の screen は retention が回収するまで残るため、
回収が無いと Agent を繰り返し起動する session が上限を履歴で埋め、以降の
起動がすべて拒否され、起動直後の pane は初期 grid から window の大きさへ広がらない。
回収しても収まらない Agent 起動は `resource_exhausted` として報告し、stale な参照とは区別する。checkpoint payload が frame budget を超える場合も payload 側の古い scrollback を
落として収め、可視 grid だけでも収まらないときは部分的な screen を返さず fail closed とする。

daemon-owned PTY では registry の VT screen が terminal endpoint でもある。child が `CSI 6n` で現在の
cursor position を問い合わせた場合は、query を受理した時点の authoritative cursor から `CSI row;col R`
を PTY へ返す。この terminal protocol reply は user input ではないため input ledger へ記録しない。
Agent と generic terminal は同じ経路を使い、inline TUI が起動前の警告行を含む cursor origin を正しく
取得できるようにする。

terminal input は `(ClientId, TerminalRef, input sequence, RequestId)` で dedupe し、同じ input batch を
別 connection から重複 write しない。input は queue capacity を予約してから enqueue し、ACK は全 byte が
PTY endpoint に書き込まれた後だけ返す。partial write は ambiguous として扱う。

PTY reader は最大 4 KiB の output item を、Agent と generic terminal それぞれ容量 64 item の
bounded observation queue に送る。queue full では reader thread だけを backpressure し、registry owner、
別 client の IPC thread、別 terminal の reader に unbounded allocation を発生させない。queue は FIFO で
output を drop せず、reader が EOF 後に exit を同じ queue へ送るため、最終 output の後にだけ exit が
commit される。slow / absent client は polling cursor を持つだけで reader queue の consumer ではない。

### durable screen checkpoint と generic terminal lineage

稼働中の Agent と generic terminal は、`BackgroundWorker::ScreenCheckpoint`（既定 2 秒周期の debounce と
graceful shutdown 時の最終 flush）によって VT screen のスナップショットを
`<data-dir>/daemon/screens/<terminal-id>/<digest>.json` へ永続化する。書き込みは 2 段階で行う。まず runtime lock の
外側で immutable checkpoint file を atomic に永続化し（C1）、その後で該当 durable shard record の
`screen_checkpoint` 参照（`ScreenCheckpointRef`）を更新する（C2）。これにより `SIGKILL` で途中で落ちても、
未完成ファイルや不整合ポインタが committed 参照へ露出せず、読み出し側（`HistorySnapshot`）は digest と
`VtScreen::from_checkpoint` を検証して fail closed できる。総容量 budget（既定 16 MiB）は保存時に超過書き込みを
`BudgetExhausted` としてスキップすることで既存履歴を保護し、retention GC worker は自 generation が単独 active で
draining 先行 generation が無い場合に限り C1/C2 永続化と直列化した上で全 owner が参照中の `ScreenCheckpointRef` 集合を集め、
未参照ファイルを回収する。

generic terminal の durable record は `TerminalContinuationRef` と `TerminalResumeSourceId` を保持する。
cold restart や crash 後に `Interrupted` / `ReconcileRequired(IdentityUnknown)` となった generic terminal は
[`DaemonRequest::RestorePlan`](04-ipc.md#generic-terminal-request) の候補として露出され、明示的な
[`ResumeTerminal`](04-ipc.md#generic-terminal-request) によって同じ scope と trusted profile の新しい login-shell
PTY へ置き換わる。元 record は `Reclaimed` へ supersede され、retention backpressure で新 record が拒否された場合は
元の状態へ rollback する。

### 共有 viewport（複数 client の geometry）

1 つの terminal は同時に複数の client（別々の TUI window）から attach される。PTY は 1 つしかないため、
**geometry は attach 中の client が要求した viewport の各次元の最小値**とする。要求した client が
勝つ last-writer-wins ではないのは、大きい window の幅で出力された byte を小さい window が自分の幅で
decode すると、折返しと再描画位置がずれて画面が壊れるためである。最小値なら、どの client も自分の
pane より大きい screen を渡されず、余った行・列は空白として描ける。

| 契機 | daemon の扱い |
|---|---|
| `Resize` | 要求を送った client（`ClientId`）の viewport として記録し、最小値を再計算する。変化した場合だけ PTY へ適用して revision を進め、応答の snapshot には**実際に確定した geometry** を載せる。最小値が動かなかった場合、要求を送っただけの client は screen を取り直していないので、下記の resync 対象からは外れない |
| `Attach` | request が載せた viewport をその client の要求として記録し、最小値を再計算してから snapshot を取る。したがって attach 応答の screen は、その要求を織り込んだ geometry である。viewport を載せない client（旧 peer・内部呼び出し）は最小値に寄与しない |
| `Detach` / client disconnect | その client の viewport を外して最小値を再計算する。小さい window が閉じれば残った window の要求へ戻る |
| `Resume`（incremental poll） | その client が最後に渡された geometry と現在の geometry がずれている間は `resync_required` を返す。client は既存の再 attach 経路で screen を取り直す |

viewport は client 単位で持つ（connection 単位ではない）。1 つの TUI は per-request / terminal stream /
poll pump の複数 lane を開くが、いずれも同じ `ClientId` を宣言するため、client が「1 つの window」の
単位である（[4. IPC](04-ipc.md)）。attachment を持たない client の viewport は次の再計算で捨てるので、
この表は同時に terminal を共有している window 数で bounded である。**要求の寿命は attachment の寿命と
同じ**であり、だからこそ `Attach` 自体が要求を載せる。pane を背景へ回した window は要求を手放し、
前面へ戻す window は attach でそれを宣言し直す（別 request を足さない）。

PTY が新しい size を拒否した場合は確定 geometry を変えない。client が PTY の取っていない size で
decode し始めないためで、次の契機で再試行する。exit 済み terminal は最終 screen をそのまま保つ。

通常の terminal と Agent の PTY は、入力先として完全な `TerminalRef` を保持する。書き込みのたびに
`TerminalId` で transport を引き、daemon generation・workspace・session・worktree も一致する場合だけ入力を渡す。
resize と解放も同じ条件で所有者を照合する。

terminal resize は registry の revision と geometry を更新する。terminal exit は final output を append
してから exited state を記録するため、ownership を early release しない。reader が child を reap し、owner が
exit を registry と durable runtime record へ commit した後（exit 後の store write が失敗した場合は
`persist_after_exit` を記録した後）、process-local transport map から完全な `TerminalRef` で fenced entry を
exactly once で外す。これにより PTY master、writer、reader と child handle の FD は attachment の有無にかかわらず
解放される。exit と競合または exit 後に届いた input / resize は別 incarnation の PTY へ fallback せず
`stale_target`、duplicate exit は同じ typed failure となる。detach は subscription だけを冪等に処理し、transport
entry の寿命を延ばさない。

durable terminal record と bounded output journal は transport entry とは別の tombstone state である。exit 後も
最終 status、offset、最大 64 KiB の replay window を attach / resume / resync に返す一方、PTY handle や FD は
保持しない。したがって final replay の保持量は terminal 数に対する byte bound の範囲内であり、transport の
回収を妨げない。

この tombstone は exact `TerminalRef`（daemon generation・terminal・workspace・optional session・worktree を
全て含む）を key に retain され、その `TerminalRef` が retention identity を兼ねる。`completed_inventory` は
generic / Agent 両 owner の `Exited` record だけを列挙し、[4. IPC](04-ipc.md#exited-tombstone-visibility) の
`CompletedTerminalEntry` として返す。running / reserved / reconcile 中 / reclaimed は tombstone ではないため
列挙しない。daemon restart 後は未終端 record が `identity_unknown`（`live: false`）へ reconcile され `Exited`
ではなくなるため、completed inventory には現れない。tombstone の lifetime 上限（aggregate な count / byte / age budget、minimum visibility TTL、soft reserve、
pre-admission reservation、GC と typed expiry）は [final retention と aggregate GC](#final-retention-と-aggregate-gc)
が正本である。

tombstone の可視状態は daemon が唯一の authority として保持する **workspace-global visibility** である。root IPC
server は全 client connection で共有する 1 つの visibility ledger を持ち、connection ごとに生成される terminal owner
がそれを参照する。ledger は exact `TerminalRef` を key に `unobserved < observed < dismissed` の monotonic lattice と
`revision` を保持し、`observe` / `dismiss` の compare-and-swap で更新する。したがって複数 TUI process や再 open は
同じ結果へ収束し、late / out-of-order な write が completed entry を復活させない。visibility は表示 intent であり、
runtime の liveness・PTY ownership・process には一切作用しない（CAS / merge の正本は
[4. IPC](04-ipc.md#exited-tombstone-visibility)）。

generic shell terminal は root IPC server が全 connection で共有する ownership runtime へ渡す。runtime は
generic terminal coordinator、trusted `login-shell` profile resolver、durable terminal store、実 PTY adapter
を一つの ownership loop に保持する。PTY reader は output journal へ drain され、connection close は runtime
に通知して当該 connection の subscription だけを外し、profile resolution や replacement spawn を行わない。

### idle Terminal の自動 close

active daemon は、長時間使われていない generic shell terminal を自動的に閉じる。本節がその条件と設定の正本である。
閉じ忘れた shell は child process と [capacity pool](#capacity-pool) の slot、[terminal screen](#terminal-ownership) を
保持し続けるうえ、live runtime として数えられる間は workspace の retire と
[更新後の daemon 同期](02-architecture.md#入口面-cli-のコマンド-dispatch)を保留させ続けるためである。

shell は Agent と違って再開できないため、対象は保守的に選ぶ。次のすべてを満たす terminal だけを閉じる。

| 条件 | 内容 |
|---|---|
| live | durable state が `running` |
| idle 時間 | 周期処理が数えた idle 時間がしきい値以上である |
| 誰も見ていない | どの client も attach していない |
| foreground job が無い | PTY の foreground process group が shell 自身である |
| 他の process が無い | その PTY を制御端末とする process が shell だけである |
| keep-alive 保護外 | 所属 session に durable `keep_alive` flag が設定されていない（root terminal は session を持たないため従来どおり対象） |

判定に使う観測のどれか 1 つでも得られない場合は、job があるものとして扱い、閉じない。

#### idle 時間の数え方

idle 時間は時刻の差ではなく、周期処理が自分で数える。周期処理は前回の周期処理からの経過を、その間に使われず
attach もされなかった terminal の idle 時間へ加える。1 回に加える経過は 15 分を上限とする。したがって daemon が
観測していなかった時間は idle 時間に数えない。machine の suspend、wall clock の変更、自動 close を無効にしていた期間が
これに当たる。wall clock が戻った場合は経過 0 として扱う。

| 出来事 | idle 時間 |
|---|---|
| terminal へ入力を書き込んだ、terminal が出力した、client が attach した | 破棄し、次の周期処理が 0 から数え直す |
| client が attach している | 数えない。離れたあとの周期処理が 0 から数え始める |
| しきい値に達した周期処理が job（foreground、または他の process）を観測した | 破棄し、次の周期処理が 0 から数え直す |
| daemon restart | 失効する。新しい daemon の最初の周期処理が 0 から数え始める |

出力は誰も attach していなくても数えるため、表示を続ける job は閉じない。TUI は表示中の pane だけを attach するので、
attach 中の terminal は「画面に開いている」ものとして閉じず、pane を離れてからしきい値ぶんの idle 時間が数えられるまでは
閉じない。同じ session の tab として一覧に出ているだけで表示していない terminal は attach していないので、対象になる。
job を観測した terminal は使用中とみなすため、job が終わった直後には閉じず、そこからしきい値ぶんを数え直す。

#### job の判定

foreground job の有無は、daemon が PTY master へ `tcgetpgrp` を行い、起動した shell の process ID と比べて判定する。
job control を持つ shell が editor、`ssh`、pager、長い build へ terminal を渡している間は、出力が無くても閉じない。

prompt に戻った shell は foreground process group でも、background や suspend 中の job を持ちうる。そこで foreground が
shell 自身だった terminal には、その PTY を制御端末とする process を `ps -o pid= -t <tty>`（`/bin/ps`、無ければ
`/usr/bin/ps`）で列挙し、起動した shell の process ID だけが載っている場合に限り閉じる。次の process はいずれも
PTY を制御端末として保持するため、残っている間は閉じない。

| 場合 | 例 |
|---|---|
| background の process | `&` で回した dev server や watcher、`nohup` や `disown` した process |
| suspend した job | `Ctrl-Z` で止めた editor |
| job control を持たない shell の job | `set +m` の shell が実行中の command |
| shell が常駐させる helper | prompt が terminal に残す常駐 process。この shell は自動では閉じない |

`ps` を実行できない、2 秒以内に応答しない、失敗した、出力を解釈できない、出力に shell 自身が載っていない場合は、
他の process があるものとして扱う。応答しない `ps` は daemon が終了させる。2 秒は monotonic clock で測る経過時間であり、
daemon が待機を要求した時間の合計ではない。したがって負荷で待機が延びても、待つ時間は延びない。

次の場合は shell と区別できない。入出力が無く attach もされないまましきい値ぶんの idle 時間が数えられると、
閉じる対象になる。

| 場合 | 例 |
|---|---|
| shell の process を置き換えた | shell 上で `exec <command>` を実行した。process ID が shell のまま変わらない |
| shell が builtin だけで待っている | 子 process を持たずに `read` で入力を待つ script |

こうした使い方で出力しない process を長時間動かす場合は、しきい値を延ばすか `0` で自動 close を無効にする。
列挙に載る process と、shell を閉じたときに失われる process は一致しない。close は shell へ SIGHUP を送り、終了しなければ
SIGKILL したうえで PTY を閉じる。

| process | 列挙に載る（残っている間は閉じない） | shell を閉じたとき |
|---|---|---|
| `&` で回した job、suspend した job | 載る | shell と kernel の hangup で終了する |
| `nohup` や `disown` した process | 載る | 残る |
| `setsid` や daemon 化で terminal を手放した process（`tmux` / `screen` の server など） | 載らない | 残る |

terminal を手放した process は保護の対象にならないが、close の影響も受けない。失われるのは shell 自身の状態である。

#### 設定と効果

しきい値は Global Config の `Terminal idle close`（保存 field `terminal_idle_close_hours`）で、既定は 24 時間である。
[idle Agent の自動 sleep](#idle-agent-の自動-sleep) のしきい値とは独立しており、片方だけを無効にできる。Config は
`off` / 1 / 6 / 12 / 24 / 48 / 72 / 168 時間を選択でき、field を直接編集する場合は 0〜720 を受け付ける。`0` は自動 close を
無効にする。daemon は idle Agent の自動 sleep と同じ 5 分ごとの周期処理でこの値を読み直すため、変更は daemon を
再起動せず次の周期から反映される。settings を読めない間は 1 件も閉じない。無効にしている間と settings を読めない間も、
[保存できなかった close の収束](#保存できなかった-close-の収束)は同じ周期で実行する。draining generation はこの処理を実行しない。
したがって rollover 後に draining generation が保持し続ける shell は、この処理では閉じない。

効果は [session teardown](#session-teardown-worker) が session の generic terminal を閉じるときと同一で、terminal ごとに
行う。close は terminal owner の排他区間で child の終了を待つため、1 回の周期処理が閉じる terminal は 1 つまでとし、
同時に条件を満たした残りは後続の周期処理が 1 つずつ閉じる。child を terminate して reap し、record、PTY slot、screen と journal、retention の予約を破棄する。exited tombstone は
残さないため、閉じた terminal は inventory から消え、TUI の tab も次の inventory 観測で消える。scrollback と実行中だった
shell の状態は復元できない。閉じた terminal は live runtime に数えられなくなる。閉じた terminal ごとに workspace、
session、terminal ID、idle だった時間、しきい値を daemon の日次 log に 1 行で残す。terminate / reap に失敗した terminal は
`running` のまま残して次の周期に再試行し、同じ周期処理は続けて他の terminal を閉じる。失敗した件数は同じ log に残す。
child を reap できたが close を保存できなかった terminal は、shell が終了しているため閉じたものとして log に残す。record の
扱いは[保存できなかった close の収束](#保存できなかった-close-の収束)に従う。

#### 保存できなかった close の収束

generic terminal の close は、child を reap したあと `reclaimed` を保存し、record を破棄してもう一度保存する。この保存に
失敗すると、shell は終了しているのに record が残る。5 分ごとの周期処理は、close の出どころを問わず、こうした close を
やり直す。対象は自動 close、[session teardown](#session-teardown-worker)、workspace の retire のいずれかが child を
reap した record である。

| 残った状態 | 周期処理の効果 |
|---|---|
| `reclaimed` を保存できず、record が `reclaimed` のまま memory に残っている | `reclaimed` を保存し、record を破棄して保存する |
| 同じ close の別の terminal を reap できず、reap 済みの record が `reclaimed` のまま残っている | 同上。reap できなかった terminal には触れない |
| record は破棄したが、破棄後の保存に失敗した | 保存をやり直す |

このやり直しは process へ signal を送らず、child の終了も待たない。保存に失敗し続ける間は、record を残して次の周期に
やり直す。自動 close のしきい値には依存しないため、`0` で無効にしている間と settings を読めない間も実行する。

やり直すのは `reclaimed` のままの record だけである。別の close がすでに破棄した record と、`reclaimed` 以外の状態へ
移った record は対象から外し、破棄しない。

残っている `reclaimed` の record は live な terminal ではない。inventory には `live: false` で載り、exited tombstone には
ならず、入力・resize・attach を受け付けず、PTY slot も live runtime の数も占めない。TUI は `live: false` を観測した
時点でその tab を閉じる。

## terminal launch environment

`login-shell` は daemon 起動時に読み取った public terminal environment から、絶対 path の `SHELL` を
program として選ぶ。存在しない、相対 path、または NUL を含む値は `/bin/sh` へ fallback する。PTY 上では
`-l -i` を渡し、shell の login と interactive startup を有効にする。daemon は client の完全な
workspace / session / worktree ID を `SessionRuntime` の available managed session と照合してから、その同じ
worktree path を cwd として profile resolver に渡す。`session_id` を持たない **root scope** は、
workspace と root worktree identity を daemon の永続 state と照合してから cwd を trusted repository root に
解決する。いずれの scope でも不一致・unavailable なら spawn 前に拒否されるため、`TerminalLaunchRequest` の
scope と実際の cwd は常に同じ scope（managed session または workspace root）を指す。IPC client が任意の
path・argv・environment・root worktree identity を指定することはできない。

| 項目 | 扱い |
|---|---|
| `SHELL` | 起動 program の選択に使い、child environment にも引き継ぐ |
| `TERM` | 親 terminal の値を引き継ぎ、未設定・空・`dumb` の場合は `xterm-256color` へ fallback する |
| `PATH` / `HOME` | 親 terminal の command search path と home directory を引き継ぎ、login startup が追加する設定を妨げない |
| `LANG` / `LC_ALL` / `LC_CTYPE` | UTF-8 と wide character の locale を引き継ぐ |
| `COLORTERM` / `COLORFGBG` / `NO_COLOR` | 色深度・背景色・色無効化の terminal 設定を引き継ぐ（空値は引き継がない） |
| `TERM_PROGRAM` / `TERM_PROGRAM_VERSION` | macOS Terminal などの terminal 固有設定を引き継ぐ |
| `TERM_SESSION_ID` | child では空にして、Terminal.app 固有の session 保存・復元を無効化する |
| `ZDOTDIR` / `XDG_CONFIG_HOME` | shell の user configuration の位置を引き継ぐ |
| `USER` | 親の値を引き継がず、daemon 自身の effective UID（`geteuid`）から解決した OS ユーザー名を渡す |
| その他・secret | profile resolution は収集・保存・転送せず、PTY child は daemon の ambient environment から継承しない |

引き継ぐ変数のうち空文字列または NUL を含む値は generic terminal と Agent の共通基底から除外する（例: 空の
`NO_COLOR=""` は [no-color.org](https://no-color.org/) と同様に色無効化として扱わず child へ渡さない）。また
`launchd` / `systemd` などの非対話起動や `TERM=dumb` で daemon が起動した場合でも、PTY child（特に login shell を
経由せず直接起動する Agent CLI）が色付き出力を維持できるよう、有効な `TERM` が無いときは `xterm-256color` を
補う。利用者が設定 env で `TERM` などを指定した場合は、[9. 環境変数設定#注入のタイミングと優先順位](09-env.md#注入のタイミングと優先順位)のとおり設定 env が上書きする。

実 PTY の spawn 境界は親 environment を必ず clear し、次の許可済み live source だけから child environment を
再構築する。この表が供給元と同名 key の優先順の正本であり、下の source ほど優先する。

| 優先順 | 供給元 | 対象 |
|---|---|---|
| 1 | public terminal profile | 上表の非 secret 変数。generic terminal と Agent の共通基底 |
| 2 | validated Agent adapter provision | adapter が型検証済みの変数名で spawn 時だけ供給する private 値。generic terminal には存在しない |
| 3 | daemon-issued ephemeral provision | sandbox launcher policy など daemon が確定した非 secret の起動値。同名の adapter provision より優先する |

generic terminal と Agent は同じ PTY spawn 境界を通る。空の environment を渡した場合も ambient environment へ
fallback しない。environment の同名 key は上表の優先順で一つに畳み込んでから child に渡す。

durable terminal record には profile、program、public argv、working directory と environment **名**だけを保存する。
environment の値は PTY spawn 時だけに使い、record、IPC payload、output journal には含めない。PTY resize は
daemon-owned master に適用され、detach は subscription のみを外すため、macOS を含む Unix で shell の process
group、signal、resize と clipboard escape sequence を client process が横取りしない。

> **破壊的変更（release note）:** PTY child が allowlist 外の任意 daemon environment を暗黙に継承する挙動は
> 廃止される。その値に依存する shell / Agent 設定は動作しなくなる。durable snapshot と IPC wire の schema は
> 変わらないため、データ移行や wire migration は不要である。

### `USER` の解決

`USER` は public terminal environment で唯一、親から引き継がずに daemon が**解決して**渡す変数である。継承した値は起動元の環境が
選んだ文字列にすぎず、daemon が実際に動作している account と一致する保証がない。一方 macOS の Keychain を使う
child（Claude Code など）は保存済み credential を `$USER` で索引するため、実際に動作している account の名前で
なければ端末で済ませた認証を再利用できず、別 entry を作る。

したがって daemon は**起動時に一度だけ**、自分の effective UID（`geteuid`）を passwd database（`getpwuid_r`）で
OS ユーザー名へ解決し、その値を public terminal environment に入れる。解決結果は process 内で 1 回だけ求めるため、
launch ごとに passwd database を引き直さず、`id` のような subprocess も起動しない。

| 状態 | 渡す値 |
|---|---|
| effective UID から解決できた | 解決した OS ユーザー名（継承値より優先する） |
| 解決できず、継承値が使える（非空・NUL なし） | 継承値 |
| どちらも使えない | `USER` を渡さない（他の変数と pane の起動は妨げない） |

解決できない環境（UID に対応する passwd entry が無い container など）でも spawn は失敗させない。これは
解決できなかった binding だけを落として pane を開く [9. 環境変数設定#secret の解決](09-env.md#secret-の解決)
の fail-safe と同じ方針である。設定 env は供給元の優先順で terminal profile より後に載るため、利用者は `USER` を
明示的に上書きできる。

## agent ownership

Agent runtime は daemon 所有の Agent owner が持つ。owner は production composition が生成した generation coordinator、durable runtime coordinator、Antigravity / Codex / Claude
adapter を解決する code-defined adapter registry、durable runtime store、実 PTY adapter、producer-issued
`OperationId` の idempotency ledger を一つに束ねる。[`agent` launch request](04-ipc.md#agent-launch-request)
は [managed session scope](#authority-と-lifecycle) を解決してから registry で profile を選び、adapter が
one-shot で provision した public launch plan だけを durable snapshot に保存する。argv、environment value、
secret、raw provision error は wire event・snapshot・TUI feedback に現れない。

generation coordinator は Agent admission、terminal control/exit、completion outcome の単一 authority である。
Agent owner は coordinator から active generation を取得して `TerminalRef` と `CompletionFence` を作り、別の
generation field や terminal binding map で owner を再構成しない。各 transition は runtime record と ownership を
自 generation の shard へ 1 回の compare-and-swap で保存するため、一方だけが新 generation を指す状態は
publish されない。

launch は reservation を永続化してから実 PTY を一度だけ spawn し、output journal と terminal registry を
開始する。spawn failure・ambiguous・persist-after-spawn は fenced safe failure または reconcile-required
として保存し、replacement spawn を推測しない。Agent terminal の attach / input / resize / detach / exit は
[terminal ownership](#terminal-ownership) と同じ registry / stream contract を共有し、Agent owner と generic
owner を一つの shared terminal owner が `TerminalRef` の所有元へ routing する。connection close は当該
connection の subscription だけを外し、Agent process・PTY・completion worker は kill しない。

### Agent admission transaction

Agent admission transaction の正本は本節である。daemon は一つの operation に対し、次の順序を崩さない。

```text
validate
  -> prepare dispatch reservation
  -> register ephemeral credential in memory
  -> prepare runtime reservation
  -> spawn once
  -> commit runtime + dispatch as Running
       | failure after spawn
       v
     terminate process group -> reap child -> persist Failed / reconcile-required
```

| phase | durable state | process / credential |
|---|---|---|
| prepare | operation、`Preparing` run、binding、`Starting` agent、terminal/runtime fence、semantic key、credential provenance を保存する | process は存在しない。daemon-minted secret を in-memory caller registry に登録する |
| spawn | prepare 済み operation だけが一度だけ PTY child を起動する | adapter secret は spawn provision にだけ存在し、MCP caller credential は Agent spawn 後の child claim まで daemon memory に留まる |
| commit | runtime process identity と `Running` run/agent を保存する | commit 完了後だけ admission success を返す |
| compensate | post-spawn の runtime/dispatch 保存失敗を safe failure または reconcile-required として保存する | exact terminal owner が process を terminate して reap する。kill した child が期限内に終了しない場合も terminate 済みとして扱い（[terminate 後の reap の上限](#terminate-後の-reap-の上限)）、kill または status 取得に失敗した場合は orphan-running として fail closed する |

pre-spawn の terminal 登録までに失敗した launch は、dispatch admission を failed にする前に runtime reservation も `spawn_failed` へ終端化する。旧バージョンが残した不整合は通常の inventory では live / ready とみなさず、`clean --apply --force` だけが matching dispatch run の failed、runtime の `reserved` または daemon restart 後の `reconcile_required(identity_unknown)`、process identity 未設定を再検証して `spawn_failed` へ収束させる。`identity_unknown` の回収は明示された `--force` を process 不在の acknowledgement として扱う。いずれかが一致しない runtime は clean の候補にせず、process の不存在を暗黙に推測しない。

同じ operation の retry は保存済み semantic key と outcome を replay し、異なる intent は
`idempotency_conflict` になる。`Preparing` / `Starting` は成功 outcome ではなく、daemon restart 時に
`Failed` / ownership unknown へ reconcile される。admission metadata を持たない legacy run、または runtime
ownership を証明できない incomplete record も新しい child を spawn せず、unknown/failed として扱う。

process-local の operation replay cache は canonical intent 本文を複製せず SHA-256 digest だけを持ち、終了・失敗履歴を
2,048 件、2 MiB、24 時間で古い順に回収する。live runtime と durable final が参照する operation は回収対象外であり、
対応する runtime record が aggregate final retention から消えた maintenance pass で通常の cache budget に戻る。
MCP caller credential と報告 phase は runtime の正常終了時にも即時破棄し、session close まで残さない。

credential の durable form は `daemon_minted_ephemeral` という provenance だけである。opaque secret 自体は
dispatch registry、runtime snapshot、IPC、terminal journal、log のいずれにも保存しない。daemon restart では
in-memory caller registry が空になるため、旧 credential は必ず失効する。

### Agent の作成元と起動記録

本節が Agent の作成元を調べるための `launch_provenance` の正本である。daemon は runtime reservation と一緒に、
spawn より先にこの記録を保存する。prompt の内容や client が指定した source から起動元を推測しない。

| field | 内容 |
|---|---|
| `agent_id` | 作成・再利用された Agent の ID。runtime ID と区別し、caller の Agent ID と照合する |
| `created` | 同じ Agent identity の最初の作成記録。既存 Agent の再利用・handoff・exact resume でも保持する |
| `launched` | この runtime を起動した操作。再開時は再開を要求した側の記録になる |
| 各記録の `source` / `entrypoint` | 信頼された daemon 入口が決める分類と操作名 |
| 各記録の `operation_id` / `at` | 起動を受理した operation ID と UTC 時刻。同じ operation の retry は元の記録を返す |
| 各記録の `caller` | MCP から起動・再開を要求した認証済み Agent の `agent_id` と `session_id`。workspace root の caller は `session_id: null`。人や daemon 自身の操作は `caller: null` |
| 各記録の `caller_operation_id` | MCP credential から解決した呼び出し元の実行 ID。caller の最新 run を推測して補わない |
| 各記録の `client` | 要求した IPC client の `surface`、`client_id`、`connection_id`、`request_id`、OS が観測した `peer_pid` |

| `source` | 起動経路と `entrypoint` |
|---|---|
| `manual` | TUI / CLI の `agent`、明示再開 `session_resume`、integration repair `integration_repair` |
| `mcp` | `session_dispatch`、同一 session の `agent_handoff`、`session_delegate_brief` による即時起動、および認証済み Agent による再開 |
| `daemon` | daemon restart に伴う再開 `daemon_restart`。integration revision の更新を伴う場合も同じ分類 |
| `unknown` | 認証済み caller を持たない旧 IPC の直接 dispatch `legacy_dispatch`。接続情報と起動対象の Agent ID を記録するが、要求内の caller ID を認証済みの証拠として採用しない |

旧 IPC の直接 dispatch は既存の起動と dispatch binding の互換を保つが、監査記録の `caller` と `caller_operation_id` は
空のままにする。新しい MCP tool の認証済み dispatch と区別でき、TUI の作成元は **Unknown** と表示する。
保存済みデータの旧分類や未知の分類は `unknown` として読み込み、作成元を推測しない。

`usagi session agents` は現在の workspace の root / session runtime を session 名とともに JSON で列挙する。
例えば同じ session の `created.source: manual` と `created.source: mcp` を区別し、MCP の `caller.agent_id` と
`caller_operation_id`、`operation_id`、`at` から作成の経緯を追える。各 retained runtime の `launched` を比較すれば、その後の再開も確認できる。
各 runtime 行の top-level `operation_id` は保持された durable operation の ID、`agent_id` は dispatch binding または
保存済みの起動記録から確認した Agent ID である。`launch_provenance` のない旧 runtime でも既知の ID を返し、
子 Agent の caller から親の実行を照合できる。根拠がない Agent ID は省略し、作成元を推測しない。
`client.surface` は usagi client が hello に付ける `tui` / `cli` / `mcp` の自己申告で、認証や `source` の判定には使わない。
旧 client は `surface: null` になる。socket peer の PID と daemon 発行の接続 ID は接続時の観測であり、
manual の操作はこれらと client ID で区別する。同じ OS ユーザーの人名までは特定しない。
MCP の `agent_peers` / `session_get` / `agent_list` / `agent_get` も、各 Agent の最新 run に対応する optional な
`launch_provenance` を返す。既存の session creator authority による可視範囲を広げない。

調査時は workspace 内で次の command を実行し、取得時点の一覧を保存する。

```bash
usagi session agents > agents-audit.json
```

| 確認したいこと | 記録の辿り方 |
|---|---|
| 同じ session の Agent が増えた | `runtime.session_id` / `session_name` と `state` を確認し、異なる top-level `agent_id` の `created` を比較する。終了した runtime の履歴と実行中を分ける |
| 誰が MCP で起動したか | `created.caller.agent_id` と `created.caller_operation_id` に一致する親の top-level `agent_id` / `operation_id` を探す。作成元の記録がない旧 runtime や別 session の caller も、既知の ID で照合する |
| TUI / CLI のどの要求か | `created.client.surface` / `peer_pid` / `client_id` / `connection_id` / `request_id` と `created.at` を確認する |
| 再開で runtime だけが増えたか | 同じ `agent_id`、`continuation`、`resumed_from` と `launched.entrypoint` を照合する。元の `created` は再開でも変わらない |

記録を持たない旧バージョンの runtime は `launch_provenance` が欠け、作成元は **Unknown** と表示する。
その Agent を再利用・再開すると `launched` は記録するが、`created: null` を保持する。元の記録が retention で
失われた場合も、新しい起動元を作成元として補わない。履歴は [final retention と aggregate GC](#final-retention-と-aggregate-gc)
および session teardown の対象であり、無期限の監査ログではない。親 runtime が回収されても子の記録に
caller ID と親の operation ID は残るが、回収済みの親の詳細は取得できない。必要な履歴は調査時点で JSON を保存する。provider の native conversation ID、credential、
prompt 本文はこの記録に含めない。

### Provider-native conversation resume

usagi の `SessionId` / `TerminalRef` と provider-native conversation identity は別の型である。daemon は
conversation lineage ごとに secret-free な `AgentContinuationRef` を一度だけ発行し、runtime incarnation ごとに
別の opaque `AgentResumeSourceId` を発行する。前者は live / interrupted / replacement runtime に共通し、後者は
resume source を exact に fence する。いずれも daemon restart を越えて durable だが、provider-native ID ではなく、
新しい lineage や runtime incarnation へ再利用しない。同じ owner generation 内の resume では replacement record の
`resumed_from` と source record の `superseded_by` を同じ atomic shard snapshot に保存する。generation をまたぐ
resume では active owner が foreign shard を書き換えないため、replacement 側の `resumed_from` を durable な正本とし、
全 retained shard の hydrate 時に同じ continuation・scope を持つ foreign source の `superseded_by` だけを derived state
として復元する。各 record の launch scope は runtime terminal の workspace・session・worktree と完全一致しなければならない。
同一 generation 内で counterpart が存在するのに片側だけの relation、resume source ID を欠く relation、循環 lineage、
競合する replacement、重複 source ID、continuation・scope の不一致は startup validation error である。bounded retention が
既に counterpart を回収した片側 relation は historical tombstone として受理する。replacement の `resumed_from` は
回収済み source shard を retain せず、source の `superseded_by` は replacement 回収後も同じ source の再 resume を拒否する。

各 Agent runtime record は利用可能な場合だけ `ProviderResumeRef` を持ち、provider、opaque native session ID/name、adapter revision、完全な launch scope、capture provenance、last-known status / safe phase を保存する。native ID の `Debug` は redacted とし、IPC、status projection、response、event、error、日次 log へ出さない。[agent phase report request](04-ipc.md#agent-phase-report-request) の structured lifecycle hook が native ID を private IPC で運び、durable ID はこの専用 field だけに保存する。public `LaunchPlan.argv`、再現用 `LaunchRequest`、environment、transcript 本文、raw CLI output には複製しない。redaction が保証するのはこれら durable snapshot・IPC・projection・log の各面であり、provider ID は resume 時の一時 provision として子 process の argv に載るため、同一 host の process 一覧には露出し得る（provider CLI の入力契約上不可避）。

新規 interactive launch は Antigravity / Claude / Codex のいずれにも daemon 発行の provider ID を渡さない。Claude / Codex adapter は
`SessionStart` を hidden `usagi agent-phase ready`、Antigravity adapter は `PreInvocation` を
`usagi agent-phase running --hook-event PreInvocation` へ配線し、provider が documented hook JSON の stdin に渡す
current `session_id` または `conversationId` と phase を一緒に報告する。daemon は kernel 由来の hook PID・parent PID・
process group と exact live runtime を照合し、runtime profile から provider を決める。provider と同じ process
group の hook に加えて、provider の direct child で inherited / self-led process group の hook を受理する。hook は
MCP caller credential を継承せず、dispatch scope も取得しない。interactive runtime と AGY headless runtime の structured starting hook
（Claude / Codex の startup / resume / clear / compact と Claude の fork、Antigravity の model invocation）で
`ProviderResumeRef` を `ProviderStructured` provenance の current ID へ
置換するため、同じ process 内で会話が切り替わっても古い ID を再開対象に残さない。Claude / Codex の新規 headless runtime は phase だけを
反映し、resume metadata を作らない。Codex 0.178.0 以上で既存会話に headless 再開した場合は、
起動時に照合した同じ ID を次の再開にも維持する。別 ID の hook は起動イベントも含め拒否する。AGY は headless 終了後も次の exact resume target を保持する。再開時は検証済みの同一 ID を Claude では `claude --resume <id>`、Codex では
`codex resume <id>`、Antigravity では `agy --conversation <id>` の一時 provision に追加する。旧 Claude record の `DaemonIssued` provenance と、profile
revision 4 以前の [Codex structured capture request](04-ipc.md#codex-structured-capture-request) は既存履歴・live
process の移行互換にだけ使う。
非対話の実行中は追加の live prompt や自動催促を PTY に書き込まない。追加の作業は終了後に
inventory から次の exact target を取得して依頼する。

起動時 hook を取り逃した Claude / Codex runtime は、その後の structured prompt / tool / Stop hook が持つ current ID で補完する。
既知の ID を異なる起動後 hook で上書きせず、同じ ID の報告は phase だけを更新する。
Antigravity は各 invocation の `PreInvocation` だけで ID を capture し、後続 hook は phase だけを報告する。
AGY 1.5.22 以降で `rootConversationId` が届いた場合、`conversationId` と異なる子の hook は CLI 内で応答を返し、
親の再開先・phase・完了催促を更新しない。親 ID だけで現在の ID がなければ不正な報告として拒否する。
親 ID がない旧版では従来どおり現在の ID を使う。

この経路の互換条件は provider が documented lifecycle hook と native conversation ID field を提供することである。
Antigravity は managed launch 専用 synthetic workspace の `.agents/hooks.json` と camelCase の `conversationId` を使う。Codex では通常の hook trust review も必要であり、daemon は
`--dangerously-bypass-hook-trust` を渡さない。managed policy による hooks 無効化、Codex hook の未 trust、
非対応 CLI、hook の skip / timeout / non-zero exit、JSON・event name・ID・credential の欠落/不正、
daemon/persistence failure のいずれでも `ProviderResumeRef` を作らず、resume 不可のまま fail-closed にする。
hook input の `transcript_path` は deserialize 対象にせず、provider state / transcript / state database / 設定 /
履歴 file の場所や形式を推測・走査・parse する capture 経路も持たない。native ID/name は先頭 `-` の
option-like 値を拒否し、`--last` / `--continue` の暗黙選択へ CLI parse が切り替わる余地を持たない。

workspace 単位の `AgentInventory` は root と managed session、同一 scope の複数 history を別 item として
deterministic に返す。resumable projection は availability と非機密な reason に加えて、client が interrupted
history を provider 単位で表示できる closed vocabulary（`ProviderKind` と safe な `ProviderResumePhase`）だけを返す。
これらは code-defined enum であり、provider-native ID / argv / cwd / transcript は返さない。metadata を保存していない
record では両 field を省略し、名前・path・profile ID から provider を推測しない。
cross-project view 用の `AgentWorkspaceObservation` はこの inventory に、同じ workspace の dispatch と現在の活動を投影した
managed session ごとの `AgentStatus` を添える。同じ session に複数 Agent がある場合は
`running > starting > failed > idle > exited` の共通順位で決定的に集約し、`session list` と同じ値にする。root Agent は
session status map へ載せない。これにより PTY record の粗い `Live` と dispatch の terminal state
（`Idle` / `Exited` / `Failed`）を混同しない。[現在の phase に基づく活動反映](#agent-phase-の投影)も同じ投影に重ねる。
`AgentResumeTarget` は continuation、source、workspace、optional session、worktree、source runtime incarnation、
adapter revision だけを持つ。旧 schema record は continuation / source を合成せず、target 無しの unavailable item
として起動可能なまま読む。

利用者が [`ResumeAgent`](04-ipc.md#provider-conversation-resume-request) を明示したときだけ、daemon は exact
target の全 public fence を durable source record と完全一致で照合し、provider/profile、native identity、capture
policy、adapter revision、workspace / optional session / worktree、current adapter capability を再検証する。source は
non-live の interrupted / exited / reclaimed runtime でなければならず、同じ continuation の live / reserved /
ownership-unknown replacement、同じ source の in-flight resume、metadata 欠落、stale target は spawn 前に拒否する。
capacity と operation fence の獲得後、選択した source 一件だけを `reclaimed` へ supersede し、他 history は変更しない。
成功時は新しい daemon-owned PTY、`AgentRuntimeId`、完全な `TerminalRef` を生成し、同じ continuation と明示的な
source → replacement relation を返すため、crash 前 PTY への再 attach ではない。

supersede 済み source は最低 visibility TTL を持つ `superseded` final として aggregate retention へ移し、pin を外す。
age / pressure GC が source record を回収するときは generation ownership も同じ pass で忘れるため、source record、
generation terminal、foreign shard が互いを永久に retain しない。`interrupted` / `sleeping` / `identity_unknown` の source は
明示 resume を human acknowledgement として `reclaimed` に閉じ、既に `exited` / `reclaimed` の source も同じ bounded
retention に従う。

producer `OperationId` と target 全体を semantic key にして dedupe する。duplicate click、reconnect、daemon restart
後の replay は同じ durable final / relation / `TerminalRef` へ収束し、新しい spawn や capacity reservation を作らない。
別 target への operation 再利用は idempotency conflict とする。同じ exact target を別 operation で再送した場合は
`superseded_by` の replacement outcome を replay し、failed / in-flight / live / completed のいずれも最初の final から
分岐させない。resume request は daemon が発行した exact target を必須とし、「最新」や provider 種別で選ばない。

retained conversation が名乗る provider 種別は、**その profile を実際に serve する adapter** が決める。
別 provider の metadata は profile の resume を authorize しない。

daemon restart reconciliation は unfinished record の provider status を `interrupted` にするが、自動 resume は行わない。TUI 起動、pane inventory 復元、daemon / macOS 再起動も同様である。schema v1/v2/v3 record は provider metadata または public lineage が欠けたまま schema v4 として読めるが、ID を推測して補完せず resume 不可のままにする。fixture は continuation の restart stability / non-reuse、root と複数 session、同一 scope の複数 history、Claude / Codex の structured `SessionStart` と Antigravity の structured `PreInvocation` capture、scope/revision/incarnation mismatch、ID の public plan argv / snapshot / IPC 非露出、source relation、operation restart replay と exact source の一度だけの spawn を確認する。

### daemon restart による Agent integration 更新

`usagi doctor` は tool、settings、既存 daemon の状態を診断するが、daemon や Agent の起動・停止・入替を行わない。
daemon lifecycle と Agent integration の更新は `usagi daemon restart` が所有する。通常の restart は live Agent の
process-local MCP credential が残っていれば effect-zero で拒否する。`--restart-agents` は daemon 全体の live Agent を一覧化し、
exact resume metadata が全件揃う場合だけ、実行中の prompt / tool も old owner で中断して、successor の current integration で再開する。
複数 workspace の Agent も同じ transaction で扱い、durable workspace identity から各 root を解決する。
`--restart-agents` 自体が実行中の中断を許可し、追加の `--force` は不要である。generic Terminal は維持する。
`--restart-agents` なしの `--force` は Agent と generic Terminal を破棄する cold transition である。
launch 時の hook、sandbox writable roots、argv、private config の変更は provider ごとの integration revision を増分する。
これにより restart は同じ build の runtime でも current adapter で再開できる。

順序は restart plan の effect-free 検証、plan の最初の Agent の workspace を initial tenant にした standby の起動、active-control admission の
close / drain、最初の停止より前の durable recovery transaction、old owner での exact Agent 停止、daemon build の rollover、active generation
による provider-native session ID の exact resume である。requester が W2 後に終了しても daemon worker が item ごとの同じ
operation を再試行し、source relation が二重 spawn を防ぐ。CLI は transaction が消えるまで成功を返さない。これにより old owner の
PTY handle を successor が推測して signal することも、old adapter が新設定を
materialize することもない。停止時の phase が `running` / `waiting` の Agent は、同じ provider conversation を指定した起動に
初期 prompt `continue` を渡して作業を続行する。`ready` / `ended` は追加入力せず復元する。続行の有無は停止前の transaction に
保存し、resume operation の semantic key と起動要求に含めるため、再試行で二重送信せず PTY の準備待ちも不要である。
新 CLI は停止前に operation・source generation・exact runtime 集合を束ねた続行 intent も保存する。
旧 owner が続行 field のない transaction を書く初回の更新でも、新 successor はこの intent と一致する未完了 item だけに続行の指定を反映し、resume 前に永続化する。
一致する intent のない旧 transaction は従来どおり追加入力なしで再開する。
restart 中は停止・切替の段階と再開済み Agent 件数を stderr に表示し、全 item の完了と serving 検証後にだけ完了表示を出す。
exact resume は元の dispatch caller と人への確認依頼の owner も引き継ぐ。再開後の新しい credential で元の質問・回答を polling でき、
同じ idempotency key の再送が質問を複製することも、完了・失敗報告の届け先が自分自身へ変わることもない。
owner は新 runtime の shard に保存するため、旧 generation の書き込みや旧履歴の回収でも失われない。
認証と旧 record の互換性は [MCP の user decision 契約](07-mcp.md#user-decision) を参照する。

復旧 transaction の作成・進捗更新・削除は同じ private lock で直列化する。進捗更新は既存 operation と停止済み source の集合を照合し、
完了 item を未完了へ戻さない。消去済み transaction を遅れて動いた worker が再作成することも、別 operation の transaction を上書き・削除することもない。
commit 前の失敗を old owner が巻き戻す間も active-control lease を保持し、再開処理と後片付けの完了まで次の handoff を待たせる。
exact replacement の spawn が保存済みなら、進捗保存前にその Agent が終了しても item を再開済みとして閉じる。
正常・異常終了の結果は runtime に残し、後の generation が異なる integration の指定で再試行したり `continue` を再送したりしない。
予約だけの record や spawn 失敗は、この spawn 完了判定の根拠にしない。

commit 後、draining owner は残存作業のない non-initial tenant の fence を、旧 client の参照が残っていても解放する。
successor は各 root の fence を取得し、workspace identity を照合してから再開する。successor が追加取得する workspace で、
live generic PTY や未完了 lifecycle work が旧 owner の fence を保持している間は、その解放を待って recovery を再試行する。
CLI の待ち時間を超えても recovery は daemon で継続する。
provider metadata が無い、不整合、または exact lineage を確定できない runtime が1件でもあれば、
modern daemon は全件 effect-before-zero で拒否する。plan 後に Agent が増減または差し替わった場合も、old active が
control admission を close / drain した barrier 内で exact runtime 集合を再検証し、Agent 停止と durable handoff write の間へ
新しい Agent admission を挟ませない。停止後に scope が stale、current adapter が resume 非対応と判明しても、別 conversation は推測しない。
IPC と revision migration の fence は [4. IPC](04-ipc.md#provider-conversation-resume-request) が正本である。

会話 ID を欠く Claude / Codex Agent は次の prompt / tool / Stop hook、Antigravity は次の `PreInvocation` で補完できる。hook 自体が未設定・未承認・非対応なら、
該当 Agent を一度終了して開き直す必要がある。拒否エラーは profile、session、runtime を示し、対象外の Agent は停止しない。
`--force` を追加しても、存在しない会話 ID を推測して再開することはない。

transaction の item が指す exact runtime record が既に存在しない場合（session teardown、source retention を超えた GC、
retire 済み shard の消費などで削除された runtime）は resume できる source が残っていない。source の Agent identity が既に終了していない
別の run を持つ場合（利用者が手動で relaunch / resume した）は、exact resume が peer の存在で拒否され続けるが、
その Agent は既に再び動いている。worker はどちらの item も再試行し続けず完了扱いにし、
全 item の完了後に transaction を削除する。transaction が残っている間の `daemon stop` / `daemon restart` は拒否され、
`--force` を付けた場合だけ残りの resume を放棄して transaction を削除してから、その command の通常の `--force` の意味で進む。

daemon-wide restart plan vocabulary 導入前の daemon は barrier 内の全 Agent 集合を証明できないため、
`--restart-agents` を effect-zero で拒否する。導入直後の一度だけは live Agent を終了して通常の `daemon restart` を行う。
`--force` の cold restart は互換経路として残るが Agent と generic Terminal を破棄するため、自動 exact resume の代替にはしない。

restart 後の Agent owner は hydrate 済み operation を admission より先に照合する。同じ semantic intent は保存済み
accepted / completed / safe failure を replay し、同じ `OperationId` の異なる intent は
`idempotency_conflict` にする。新規 launch の snapshot write は hydrate 済み全 record を含むため、過去の terminal、
binding generation、outcome を脱落させない。

```text
startup: shards/*.json -> validate runtime/ownership binding
                    -> old active owner = retired + identity_unknown
                    -> hydrate GenerationCoordinator
                    -> activate and persist current generation
                    -> open admission

runtime: admission/control/exit/outcome
                    -> exact generation + terminal/runtime fence
                    -> allocator claim, then own shard CAS
```

旧 generation の terminal command、late exit、late completion は owner lookup から別 runtime へ fallback せず
effect 0 となる。process identity の欠落や runtime/ownership binding の破損は owner を推測せず daemon startup または
当該 effect を fail closed にする。schema v1/v2 の legacy snapshot は runtime fence を保持した
`identity_unknown` ownership に移行し、自動 replacement を行わない。

[`terminal inventory`](04-ipc.md#generic-terminal-request) request も shared terminal owner が処理し、
generic owner と Agent owner の両方に scope を問い合わせて結果を merge する。したがって列挙には generic
terminal と Agent terminal の両方が含まれ、各エントリは `TerminalRef`・`kind`・`live`（現 generation が所有し
attach 可能か）だけを持つ。これは client が workspace open 時に live runtime を pane へ復元するための source of
truth である（[3. TUI](03-tui.md#workspace-open-時の-pane-復元) を正本とする）。

Antigravity / Codex / Claude の Agent launch は `McpWiring` capability を要求し、daemon 自身の絶対パスで `usagi mcp` を
子 MCP server として起動する。製品ごとの MCP 設定は adapter provision が spawn 時だけに渡すため、設定 payload は
public launch plan、durable snapshot、IPC response に残らない。注入した usagi MCP tool は agent が確認なしで
呼べる。Codex は spawn 時に `mcp_servers.usagi.required = true` を渡し、usagi tool を欠いた起動を拒否する。
`mcp_servers.usagi.default_tools_approval_mode = "approve"` で注入した `usagi` server を事前許可する。子 server には
daemon 接続に必要な環境だけを forward する。
詳細な MCP caller contract は [7. MCP サーバ](07-mcp.md#起動と経路) を正本とする。Claude も
`--allowedTools mcp__usagi` で同じ server のツールを事前許可する。root 起動と手動対話 session の Claude はそれ以外の MCP server・shell・
ファイル編集・network の通常の permission model を維持する一方、外側 OS sandbox を伴う委譲済み対話 session worker
（`LaunchMode::Interactive` かつ `session_id`・`initial_prompt`・sandbox launcher がすべて揃う起動）には
`--permission-mode bypassPermissions` を渡し、Codex（`--ask-for-approval never`）や Antigravity（`--dangerously-skip-permissions`）と
同様に外側 OS sandbox 内で自律実行できるようにする。Codex は CLI の承認を `never` とし、production の
managed launch では filesystem 境界を daemon の外側 OS sandbox が強制する。内側 sandbox の起動 flag と
launcher が無い構成での挙動は [Claude 起動の多層防御](02-architecture.md#claude-起動の多層防御) を参照する。
daemon が Agent launch に追加する MCP server はこの `usagi` server だけである。

Antigravity は server 単位の事前許可を指定する起動 flag がないため `--dangerously-skip-permissions` を渡す。
これは CLI の承認要求を省略するが、書き込み範囲は daemon の外側 OS sandbox が制限する。
同じ MCP server を daemon data の
`agent-integrations/<workspace-id>/agy/workspace/.agents/mcp_config.json` に書いた設定から起動する。
daemon は専用 workspace configuration directory だけを atomic update し、その synthetic workspace を private `--add-dir` で managed launch
へだけ追加する（worktree を作業 directory に保つ alias の配置は [Claude 起動の多層防御](02-architecture.md#claude-起動の多層防御) の Antigravity workspace integration を参照する）。
integration root が worktree、provider state、temporary directory を含む実効 writable surface と重なる構成は
作成前に拒否し、sandbox でも read-only に戻す。managed launch は `~/.gemini` を writable root にせず、
[agent state の writable root](02-architecture.md#agent-state-の-writable-root) の runtime state だけを writable allowlist にする。
認証は OS keyring を使い、動的 log は `--log-file /dev/null` へ送る。
これにより `~/.gemini/GEMINI.md`、global config、plugin、skill、settings、status/title command script を含む
既存/将来の customization は未作成 path も含めて read-only になり、実 workspace の `.agents/` も置換しない。

daemon が provision した live Agent provider の直系 MCP child だけが、起動後の one-shot IPC claim で runtime に結び付く opaque な
caller credential を受け取る。claim は kernel 由来の peer PID / 親 PID / process group、live runtime、generation と
未使用 caller slot を照合する。MCP child の process group は provider を継承する形と、Codex が child 自身を leader にする
独立 group の両方を認める。credential を Agent environment、provider argv、terminal output へ置かない。
`user_decision_*` はこの credential、claim 済み PID、daemon generation、terminal incarnation、dispatch binding を
照合して owner を再構成し、workspace root は `session_id: None` の root scope として保存する。
手動起動した `usagi mcp`、credential の欠落・偽造・失効、または stale runtime は owner を推測せず
`ownership_unknown` で拒否し、decision state を変更しない。credential は claim response と同じ MCP process の
後続 request 以外へ公開せず、durable snapshot、TUI、terminal journal、argv、log、safe error に保存・公開しない。
この事前許可も spawn 時 argv に限り、durable snapshot や IPC response には残らない。

[`dispatch` request](04-ipc.md#dispatch-request) はこの launch 経路を再実装せずに合成する。daemon は session を lifecycle 経由で upsert し、worker Agent と `DispatchRun` / caller↔worker binding を durable registry に保存してから同じ runtime で prompt を起動する。PTY exit の durable commit 後、Completed / Failed inbox delivery が無ければ caller inbox に NoReport を一度だけ配送する。対話 CLI はターン終了後もプロセスが生き続けるため、委譲済み worker が未報告のまま `Stop`（`AgentPhase::Ended`）を報告した場合も保護する: 自身がアクティブな子 run や未読の子報告を持たない限り、1 回目の未報告 `Ended` で当該 worker PTY へ `agent_complete` / `agent_fail` を促すリマインダーを 1 度だけ送り（書き込み失敗時は既送信にしない）、2 回目の未報告 `Ended` で `InboxKind::NoReport` を確定し run を `NoReport`・agent を `Idle` へ遷移させて caller を起こす。完了・失敗・`NoReport` の caller 通知は phase-gated で行い、live caller が `Running` / `Waiting` の間や、exact resume 直後の Claude / Codex が `SessionStart`（`Ready`）を報告する前は PTY へ衝突送信せず inbox に保持し、`Ready` / `Ended` 到達時に即時配送する（`SessionStart` フックを持たない Antigravity は `None` phase でも未読通知をブロックしない）。PTY wake に添える `Summary:` preview は ANSI escape・制御文字（`Ctrl-C` 等）・Unicode 双方向制御文字・改行を除去・空白正規化し最大 200 文字（超過時は末尾に `…` を付与、空になる場合は `(see inbox)`）の安全な 1 行へサニタイズした上で末尾の Enter だけを送信し、原文の `summary` は durable な `agent_inbox` に無改変で保持する。また pre-spawn の role 解決で `roles.toml` の読み込みまたは解決に失敗した場合は、ファイル本文や `instructions` を含まない安全な診断理由を `ErrorLog` へ記録した上で fail-closed に拒否する。completion と exit は同じ `CompletionFence` を照合するため、late と wrong-generation は state や inbox を変更しない。duplicate completion は inbox を増やさず、最初に確定した message の kind を権威として run / agent status の冪等な遷移だけを再実行する。run と agent の遷移は同じ dispatch registry lock 内で行い、agent は `current_run` が報告対象 run と一致する場合だけ解放するため、同じ Agent identity を再利用した後続 run を旧 report が上書きしない。これにより inbox 保存後の registry 保存失敗を同じ report の再送で収束させ、再送 payload による outcome の差し替えは許さない。

ACK 済みの報告が inbox から削除された後は、dispatch registry の `Completed` / `Failed` / `NoReport` を
確定済みの結果として扱う。報告を再送しても結果を変更せず、worker の PTY が終了しても `NoReport` を追加しない。

Agent の workspace ownership と新しい prompt queue は `dispatch-workspaces.json` に保存する。`dispatch.json` の schema を
変えないため、planned rollover 中に旧 draining generation が Agent exit を whole-snapshot 保存しても ownership を消さない。
sidecar を持たない legacy Agent は、fence 済み workspace lifecycle が `session_id` を解決した session Agent だけをその
workspace へ引き継ぐ。workspace を証明できない legacy root Agent は再利用せず新しい identity を発行する。legacy prompt
も session scope だけを同じ証明で次回 launch へ配送・consume し、root の legacy slot は別 workspace へ推測配送しない。

新規 worker の runtime/model は MCP schema snapshot を信頼せず、spawn の直前に resolved workspace root の current `.usagi/config.toml` allowlist と current executable locator で再検証する。session worktree は worker の cwd としてだけ使う。allowlist 外・不完全な runtime/model は safe `invalid_argument`、CLI 不在は safe `unavailable` となり、reservation や spawn を行わない。既存 `agent.id` はこの再選択を通らず、保存済み agent の session ownership と lifecycle scope をそのまま用いる。allowlist、executable、または MCP wire / durable registry に path、argv、environment、credential、raw CLI output、provider model list は保存しない。

#### Agent CLI の readiness preflight

root は Codex を既定 profile とし、launch する executable 自身の status command を bounded preflight として
Agent owner lock の外で実行する。どの product にどの status command を対応させるかは、profile・executable と同じ
[agent CLI の closed vocabulary](03-tui.md#settings-scope-と-workspace-entry)（core domain settings）が持つ単一の決定関数が答える。
Codex は `codex login status`、Claude は `claude auth status`、Antigravity は `agy models` を使う。
vocabulary に無い product は probe を得られず fail closed で `unavailable` になる。
Claude と Codex の status 確認に先立ち、同じ lock 外で `--version` を最大 2 秒・各 16 KiB で照会する。
保持するのは数値の版だけで、照会失敗は旧版互換の引数を選ぶ。[再開時のプロンプト](10-session-roles.md#prompt-合成)を参照する。
認証 probe は executable の存在と製品が返す non-secret readiness/authentication status だけを判定し、
credential、token、設定 path、CLI 出力、OS error を保存・wire・UIへ渡さない。probe は composition root で
差し替え可能な境界であり、fixture executable を使う確認では実 CLI や実認証を必要としない。

status command の deadline と capture 上限は、status command 自体と同じ vocabulary が product ごとに持つ。
credential を読んで終わる Claude / Codex は 10 秒・各 16 KiB、language server を起動して認証済み
account の model を列挙する Antigravity は 15 秒・各 256 KiB である。全 product で 1 つの budget を共有すると、
probe が遅い・出力が多いという product 固有の性質だけで、install 済みかつ認証済みの CLI が `unavailable` になる。
deadline は hang した CLI を打ち切るための上限であり、典型的な起動時間ではなく、CPU 競合時や自動更新直後の
初回起動を含む最も遅い正常起動より十分大きく取る（`claude auth status` は CPU 競合時に 1 秒を超える）。
probe は shutdown が join する client worker 上で走るため、daemon の shutdown flag が立つと deadline を待たずに
process group を terminate・reap して `unavailable` を返す。長い budget が daemon の停止を遅らせることはない。
root が持つのは product に依らない部分（terminate grace と coalescing）だけである。

probe が readiness を証明できなかったとき、wire には単一の safe message だけを返し、daemon の error log
（`<data dir>/logs/`）に program 名（vocabulary の command 名）と closed な失敗種別（`spawn_failed` /
`exit_failure` / `timed_out` / `output_too_large` / `invalid_output` / `observation_failed`、shutdown が打ち切った probe は
`shutdown`）だけを記録する。
argv、CLI 出力、OS error は記録しない。

同じ provider の同時 probe は 1 child に coalesce する。timeout 時はその exact child を TERM、bounded grace、KILL の順で停止して reap し、
nonzero exit、timeout、不正 UTF-8、上限超過をいずれも credential や raw output を
含まない `unavailable` に正規化する。共通の bounded child runner は独立 process group を TERM、bounded grace、KILL の
順で停止して reap する。capture と stdin worker は nonblocking pipe を使い、cleanup grace 後も
`setsid` した descendant が pipe を保持していれば worker を cancel して join し、未完の観測を timeout として拒否する。
cancel 後も capture 上限内の利用可能な bytes と EOF を確認する。正常終了した child の reader が遅れて実行されても、
閉じた pipe の完全な出力を timeout にせず、開いた pipe や上限を超えて出力し続ける descendant は bounded に拒否する。
1Password の `op read` も同じ nonblocking capture と cleanup を使い、未完の出力を secret value として返さない。
probe の結果は 3 種類の失敗に分けて扱い、wire の safe message もそれぞれ別にする。

| probe の結果 | 意味 | wire message の要旨 |
|---|---|---|
| `spawn_failed` | executable を起動できない（未インストール・`PATH` に無い） | install して retry |
| `exit_failure` | status command が失敗を返した（通常は未ログイン） | CLI で sign in して retry |
| `timed_out` などその他 | status command が応答しない・出力が使えない | CLI が動くか確認して retry |

`exit_failure` で launch を止めるかは、その launch が **TUI で利用者が自分で開いた Agent pane か**で決まる。TUI からの
Agent launch では CLI を起動し、利用者が Agent pane 内の CLI のログイン画面で sign in できるようにする。ただし scope に
queue 済み prompt があれば spawn 前に拒否する。launch はその prompt を spawn 時に CLI へ入力するため、通すと prompt が
ログイン画面へ入力されて失われる。probe は owner lock の外で走り、その間に prompt が queue されうるため、この確認は
reservation と同じ owner lock の中で行う。resume は CLI・MCP・他の Agent からも駆動されるため、`exit_failure` を拒否する。
`spawn_failed` と応答しない probe は、どの launch でも spawn 前に拒否する。

| launch の経路 | `exit_failure` の扱い |
|---|---|
| TUI からの Agent launch（scope に queue 済み prompt が無い） | 起動する |
| TUI からの Agent launch（scope に queue 済み prompt がある） | 拒否する |
| resume（手動・MCP・headless・repair のいずれも） | 拒否する |
| `session_dispatch` / handoff による dispatch | 拒否する |
| daemon restart 後の自動復帰 | 拒否する |

preflight 後に owner lock を取り直し、operation idempotency、generation、
scope、profile revision、current executable、config、concurrency を再検証してから reservation と spawn を行う。Doctor の
`--version` は readiness とは別の typed probe であり、1 秒の deadline と各 16 KiB の output bound を自分で持ち、
child lifecycle だけを同じ bounded child runner に従わせる。

### Agent phase の投影

daemon は managed session ごとに一つの Agent phase を lifecycle projection（`session_list` / `session_status` /
overview の `agent_phase`）へ載せる。この phase の authority は **daemon が観測した runtime state** であり、
エージェントが自分の lifecycle hook で報告した phase はその refinement にすぎない。本節がこの優先順位の正本である。
projection の closed vocabulary は `none` / `ready` / `running` / `waiting` / `paused` / `rate_limited` / `auth_failed` / `turn_failed` / `sleeping` / `ended` / `exited` /
`interrupted` で、core の `AgentPhase` が token と parse の正本である。`none`、`sleeping`、`interrupted` は daemon
観測専用であり、agent lifecycle hook からは報告できない。

観測 state 由来の phase は次のとおり。

| runtime state | phase | 集約重み |
|---|---|---|
| `Running` | `running` | 4 |
| `Reserved` | `ready` | 3 |
| `ReconcileRequired(identity_unknown)` | `interrupted` | 3 |
| `Sleeping` | `sleeping` | 3 |
| `SpawnFailed` / その他の `ReconcileRequired` | `exited` | 2 |
| `Exited` / `Reclaimed` | `ended` | 1 |

報告 phase は [agent phase report request](04-ipc.md#agent-phase-report-request) だけが運び、kernel 由来の hook
process identity で報告元 runtime に束縛される。Claude の command hook は exec form なので provider の direct child として
照合でき、Codex / Antigravity の command hook を含む inherited process group も受理する。各 provider は同じ phase 語彙を使う。
Claude の `PermissionRequest` と入力を求める `Notification` は `waiting` を報告する。
`PostToolUse` は全 CLI で `running` を報告し、旧 hook の `waiting` も同じように解釈する。
Claude Code 2.1.335 以上、Codex 0.150.0 以上では `Interrupt` を `paused` にする。
同じ対応範囲の Claude では `StopFailure` を利用制限（`rate_limited`）、認証失敗（`auth_failed`）、それ以外（`turn_failed`）に分ける。
この 4 状態ではプロセスを生存扱いのままにし、通常終了時の完了催促や未読通知の自動入力を行わない。
Codex は
`approval_policy = "never"` で起動するため `PermissionRequest` を配線しない。

Claude の `Notification` は、利用者の応答を待つ notification type（`permission_prompt` / `worker_permission_prompt` /
`agent_needs_input` / `elicitation_dialog` / `elicitation_url_dialog`）だけを matcher で選んで配線する。応答完了から約 60 秒後に届く `idle_prompt` や
`auth_success` などの type は phase を変えないため、turn を終えた Agent は `ended` のまま残る。配線は Agent の
起動引数で渡すので、matcher は起動または再開のたびに適用され、起動済みの Agent は起動時の配線を使い続ける。

反映は次の規則に従う。

| 報告 phase | projection | 集約重み | durable `ProviderResumePhase` |
|---|---|---|---|
| `exited` | `exited` | 8 | 書かない |
| `ended` | `ended` | 7 | `running` |
| `waiting` | `waiting` | 6 | `running` |
| `paused` / `rate_limited` / `auth_failed` / `turn_failed` | 同じ値 | 6 | `running` |
| `running` | `running` | 5 | `running` |
| `ready` | `ready` | 3 | `starting` |

- 報告が効くのは、その runtime が `Running` である間だけである。したがって報告は reserved / interrupted /
  exited な runtime を live に見せられず、interruption を隠せない。observed exit は最後の報告に勝つ。
- session の phase は、その session に属する runtime のうち集約重みが最大のものを選ぶ。報告 phase の相対順序は
  Home の集約（`done > waiting > running > ready > absent`）と core usecase の共有順位を使うため、最も人の
  対応を要する runtime が session 全体の phase になる。
- unscoped な `session_list` / overview snapshot は加えて `root_agent_phase` を返し、当該 workspace の live な root
  runtime（`session_id: None` かつ `Running`）を `waiting` と中断・ターン失敗を同順位の先頭とし、次いで `running > ready > ended` の優先度で集約する（未報告の live root は
  `ready`、live root 不在時は `none`、scoped MCP caller の応答では省略する）。
- 報告 phase は in-memory であり、runtime の process binding と同じく daemon restart で失効する（restart 後は観測 state
  由来の phase に戻る）。
- Claude / Codex の `SessionStart` (`ready`) と Antigravity の `PreInvocation` (`running`) は current provider ID の capture / 置換と対応する durable phase の保存を一度の
  mutation で行う。それ以外の durable な写像は `ProviderResumeRef.last_known_phase` だけを更新し、
  `last_known_status`（liveness）は書かない。
  値が変わらない報告は snapshot を書き直さない。`exited` を durable に書かないのは、hook の言う `exited` が
  agent 自身の lifecycle 終了であって daemon 所有 process の死ではなく、process 死の authority は PTY exit の
観測だけだからである。provider metadata を持たない runtime（structured capture 前の Antigravity / Claude / Codex など）への報告は
  projection だけを refine し、metadata を合成しない。
- 未知 credential、失効 credential、非 live runtime、malformed request は何も記録せず safe error になる。

表示用 `AgentStatus` の活動反映も本節を正本とする。同じ workspace / session の exact live runtime が lifecycle hook で
`running` / `waiting` または上記の中断・ターン失敗を報告している間は、過去の dispatch の完了・停止・失敗にかかわらず表示用 status を `Running` にする。
完了した dispatch の後に利用者が新しい prompt を送った場合も、現在の活動が Garden に反映される。
`ready` / `ended` / `exited` の報告、live でない runtime、別 workspace、root scope はこの昇格を行わない。
completion MCP の受理は provider の turn 終了を確定しないため、活動 phase を変更しない。受理後も lifecycle hook が
`ended` を報告するまでは実行中の活動を保ち、completion の再送も後続 prompt の活動を上書きしない。

### idle Agent の自動 sleep

active daemon は、長時間使われていない Agent を再開可能な形で自動的に sleep へ移す。本節がその条件と設定の正本である。
放置された Agent は child process、[Agent concurrency](#agent-concurrency-projection) の slot、capacity claim、
[terminal screen](#terminal-ownership) の scrollback を保持し続け、新しい Agent の起動を妨げるためである。

対象は runtime 単位で選ぶ。次のすべてを満たす runtime だけを止める。

| 条件 | 内容 |
|---|---|
| live | durable state が `running` |
| idle な報告 | その runtime 自身が最後に報告した phase が `ready` または `ended`（[Agent phase の投影](#agent-phase-の投影)） |
| 経過時間 | 最後の活動からしきい値以上が経過している |
| 再開可能 | exact provider resume metadata を持ち、現在の profile が resume に対応する |
| keep-alive 保護外 | 所属 session に durable `keep_alive` flag が設定されていない（`usagi session keep-alive <name>` または Switch の `k` で切り替え） |

`running` / `waiting` を報告中の runtime、phase を一度も報告していない runtime、再開情報を持たない runtime は止めない。
session 単位の一致は要求しないため、同じ session の busy な Agent は動かしたまま idle な Agent だけを sleep へ移す。
root Agent も同じ条件で対象になる。

活動として数えるのは phase の報告、client の attach、terminal への入力、live prompt の配送（未受信の
user decision 回答に対する自動再通知を除く）である。いずれも idle の
起点を現在時刻へ戻す。開いたままの pane が行う output の polling は活動に数えない。起点は報告 phase と同じく
in-memory で、daemon restart で失効する。起点を知らない runtime は、周期処理が最初に観測した時刻から数えるため、
再起動直後にまとめて sleep することはない。経過時間は wall clock で測り、時計が戻った場合は経過 0 として扱う。

しきい値は Global Config の `Agent idle sleep`（保存 field `agent_idle_sleep_hours`）で、既定は 24 時間である。Config は
`off` / 1 / 6 / 12 / 24 / 48 / 72 / 168 時間を選択でき、field を直接編集する場合は 0〜720 を受け付ける。`0` は自動 sleep を
無効にする。daemon は [orphan cleanup](#説明されない-claim-の回収) と同じ 5 分ごとの周期処理でこの値を読み直すため、変更は
daemon を再起動せず次の周期から反映される。settings を読めない間は 1 件も sleep させない。draining generation は
この処理を実行しない。

効果は `session sleep`、および [concurrency 満杯時の sleep](#agent-concurrency-projection) と同一である。process と PTY
ownership、concurrency slot、capacity claim を解放し、session、worktree、provider conversation、resume source を保持する。
runtime は inventory と `usagi session agents` に `sleeping` として現れ、他の sleep と同じ exact resume で再開する。
sleep へ移した件数は daemon の日次 log に 1 行で残す。terminate / reap に失敗した runtime は、他の sleep と同じく
`sleeping` にせず `ReconcileRequired(orphan_running)` として残し、その周期の残りの対象は次の周期へ見送って、理由を同じ log に残す。

sleep は Agent の process を止めるため、その Agent が起動して動かし続けている process（dev server、長い build など）も
利用者の操作なしに一緒に終了する。Agent が turn を終えると報告 phase は `ended` になり、以後の活動がなければ
background の process が動いていても idle として数えるためである。daemon が止めるのは Agent process だけで、
process group 全体へは signal を送らないので、Agent が別の session へ切り離した process や hangup を無視する
process は残ることがある。長時間動かす process を Agent に任せる場合は、しきい値を延ばすか `0` で自動 sleep を
無効にする。

どの経路の sleep も、その terminal の scrollback を screen budget へ返す。sleeping の runtime は attach できず出力も
増えないためである。可視 grid は record が回収されるまで保持するので、最後の画面は inspect できる。sleep 前の
scrollback は [ターミナル出力の横断検索](03-tui.md#ターミナル出力の横断検索)の対象から外れる。

### fixture による手動確認

root IPC の Agent fixture は次を確認する。実 CLI を install または login する必要はない。

1. `cargo test --test agent_ipc_e2e` を実行する。
2. 一時 Git repository、data directory、PATH 上の `codex` fixture に対して、root daemon の Unix IPC が omitted
   profile と explicit `codex` を受理することを確認する。
3. fixture が output、attach、input、detach、client disconnect、reattach、exit を通り、同じ operation の replay が
   completed terminal を返すことを確認する。
4. fixture を置かない場合と readiness status が失敗する場合に、PTY を spawn せず、install/sign-in を案内する
   safe `unavailable` だけを返すことを確認する。

pending Agent pane を attachable にするのは、同じ `OperationId` の成功 final が返す完全な `TerminalRef`
だけである。late / duplicate / wrong-generation / wrong-scope の completion は現 incarnation を変更しない。
TUI 側の pending pane と fenced attach policy は [3. TUI](03-tui.md) を正本とする。

## final retention と aggregate GC

per-terminal の bound（64 KiB の replay window、exit 時の PTY / FD 解放）は 1 本の terminal しか縛らない。本節は
その上に載る **aggregate** の契約——daemon 全体・workspace ごとに何本の final を、何 byte、どれだけの期間 retain
できるか、pressure 下でどの順に evict するか——の正本である。exited generic terminal と completed / interrupted
Agent runtime の final tombstone（durable record・bounded replay・journal）だけを対象とし、launch operation
outcome / relation の retention は
[operation ledger の retention / expiry / GC](#operation-ledger-の-retention--expiry--gc)、input sequence / ACK
ledger は [IPC の terminal input identity と cross-connection replay](04-ipc.md#terminal-input-identity-と-cross-connection-replay)
の契約に従う（本節では削除も再定義もしない）。

### budget

daemon は user ごとの data directory を 1 プロセスで所有するため、daemon budget が user budget を兼ねる。
budget は起動時に正規化され、各 cap は最低 1 本の final を通し、soft reserve は hard cap 以下、minimum TTL は
age budget 以下、GC batch は 1 以上になる。

| 項目 | 既定値 | 意味 |
|---|---|---|
| hard count（daemon） | 512 | retained final ＋ 未使用 reservation の総数上限 |
| hard bytes（daemon） | 32 MiB | retained ＋ reserved の総 byte 上限 |
| hard count / bytes（workspace） | 256 / 16 MiB | 1 workspace が占有できる上限 |
| soft reserve（daemon） | 384 / 24 MiB | 到達すると GC と launch backpressure を開始する水位 |
| soft reserve（workspace） | 192 / 12 MiB | 同上を workspace 単位で判定する水位 |
| minimum visibility TTL | 600 秒 | observed / unobserved を問わず pressure eviction から保護する期間 |
| age budget | 86400 秒 | pressure が無くても次の GC pass で回収する上限年齢 |
| worst-case final | 64 KiB | 1 launch が事前予約する final budget |
| GC batch | 64 | 1 pass が evict する上限（bounded work） |
| eviction marker | 1024 件 | typed expiry を返せる compact marker の保持数 |

### admission reservation

launch は spawn の前に worst-case final budget を予約する。予約が hard cap に収まらなければ **PTY を起動せず**
typed `resource_exhausted` で拒否し、minimum TTL 内の final を消して capacity を作ることはしない。

```text
launch -> (soft reserve 超過なら GC) -> reserve worst-case final
            |                                   |
            | reserve 不可                       | reserve 可
            v                                   v
   resource_exhausted（spawn 前）        spawn -> ... -> exit
                                                          |
                                                          v
                                             予約済み capacity へ final を commit
```

予約は exact `TerminalRef` を key に持つため、同じ launch の retry は二重予約にならない。spawn failure・ambiguous・
scope mismatch など final を生まない失敗はすべて予約を返却する。exit 時の commit は失敗しない——予約より大きい
final も保存し、超過分は metric に計上して次の GC が回収する。したがって hard cap を理由に exit 結果を
silent drop することはない。exit 後の store write に失敗した record は reconcile 対象として予約を保持したままにする。

### eviction 順序

GC は age → pressure → emergency の 3 pass を固定順で走らせ、各 pass は決定的な順序で候補を取る。同じ ledger と
同じ時刻なら常に同じ final を evict する。

| pass | 対象 | 順序 |
|---|---|---|
| age | age budget 超過、pin なし | 古い順 → exact `TerminalRef` |
| pressure | minimum TTL 経過、pin なし、pressure 中の scope に属する | class 順 → 古い順 → exact `TerminalRef` |
| emergency | hard cap 超過 scope の全 final（pin と TTL 内も対象） | pin なし優先 → class 順 → 古い順 → exact `TerminalRef` |

class は visibility と lineage から決まり、`dismissed` < `superseded` < `observed` < `unobserved` の順に evict する
（利用者が閉じた history から先に捨て、まだ見ていない history を最後に残す）。TTL 経過後は unobserved も候補に
なる。全件 unobserved の workload と hard cap を両立させるには無期限保護を約束できないためである。

pin は「今まさに client が final replay を drain している terminal」を守る。attach 中に exit した final は pin され、
detach / disconnect で解除される。emergency pass は migration や budget 縮小で **既に** hard cap を超えている場合
だけ動き、pin も TTL 内も対象にするが、silent deletion にはならない（下記 marker と metric に必ず現れる）。

### typed expiry

evict された final は compact な eviction marker（exact `TerminalRef`・kind・理由・時刻・byte 数）を残す。
以後その key への query は marker に基づく typed な expiry を返し、`unknown` や別 runtime の history へ
fallback しない。marker window（既定 1024 件）から溢れた分は「忘れた marker 数」として metric に計上する。

| query 対象 | 応答 |
|---|---|
| retained final | 通常どおり snapshot / replay / completed inventory |
| evict 済み final | `not_found`（retention expired）。runtime は復活させない |
| 一度も owner が持たなかった key | `stale_target`（unknown terminal） |

### GC の起動点と crash safety

GC は startup import、launch admission、exit commit、そして 30 秒周期の collector から起動し、いずれも
bounded work（1 pass = GC batch 件）である。owner は「authority が typed marker を付けて evict した final」だけを
durable record と output journal から外し、store を 1 回書き直す。marker の無い record を消すことはない。

retention の会計は derived state であり、durable な正本は各 owner の record である。daemon 起動時に exited record と
supersede 済み reclaimed record を import して会計を組み直すため、reservation が restart を跨いで leak することも、
eviction 決定が半端に残ることもない。
GC 中の store write 失敗も runtime を復活させず、memory 上の除去はそのまま、次の pass か次回 startup の import で
収束する。既存の unbounded な record も同じ import 経路で移行し、cap 超過分は emergency pass が marker 付きで
段階的に回収する。

### metrics

retained / reserved の件数と byte、最古 final の age、soft pressure の有無、admission rejection 数、evict 件数と
byte、emergency eviction 数、予約超過 byte、忘れた marker 数を公開する。いずれも件数・byte・秒だけで、terminal
output、argv、provider-native ID は含まない。

## metrics observer

daemon は metrics observer ごとに容量 1 の bounded queue を持ち、periodic tick の snapshot を
non-blocking に fan-out する。observer が遅い場合は中間 snapshot を coalesce して drop count を
増やし、切断された observer は次の tick で外す。これは観測用経路なので、session reducer、PTY、
Agent runtime の進行を block しない。登録、解除、再接続時の protocol は
[4. daemon IPC](04-ipc.md#daemon-metrics) を正本とする。

daemon process は composition 時に metrics broker を一つだけ生成する。subscriber の登録・解除、
bounded queue への publish、drop 集計、wire snapshot はこの broker が一元管理し、IPC connection close
でも同じ登録を回収する。daemon restart は新しい process-local broker incarnation を生成するため、
subscriber と drop count は 0 から始まる。TUI は push queue を登録せず snapshot を周期的に取得する。
subscribe する client は再接続後に新しい observer を登録し、その queue を drain する。

daemon の長寿命 worker は、maintenance 10 種（PR refresh、session teardown、custody、retention GC、draining
collection、decision maintenance、tenant retirement、orphan cleanup、desktop notifications、Agent restart recovery）と critical pipeline 3 種
（Agent observer、generic terminal observer、PR projection）の closed vocabulary を共有する。共通境界は panic と unexpected normal exit の両方を worker ごとの
process-local failure bit へ記録して shared shutdown を要求し、metrics broker は endpoint retirement 前に取得された snapshot に
失敗 worker 数を載せる。新しい daemon incarnation では count は 0 へ戻る。

owner-output observer または PR projection の異常終了では、共通の shutdown に加えて failure cleanup が projection
queue を閉じて producer を bounded refusal へ収束させ、observer receiver の終了は backpressure 中の PTY reader を
channel disconnect で解放する。planned shutdown は failure bit を立てず、accept loop の lifecycle owner が source と
projection を閉じた後、maintenance を含む全 worker handle を join する。worker vocabulary、health bitset の幅、worker
count は `BackgroundWorker` が一元管理する。

同じ snapshot は terminal retention で trim / coalesce した byte 数と、PTY observation queue で
backpressure した byte 数も process-local counter として返す。counter と log は byte 数だけを扱い、
terminal output、argv、environment、secret を含めない。

TUI は最新 snapshot を workspace の左ペイン下部にある usagi mascot の足元の右へ表示する。
この観測値は操作対象ではないため、狭い terminal では session 一覧と footer を優先して mascot ごと省略される。

### agent concurrency projection

snapshot は **Agent concurrency の使用中/上限**も返す。値の正本は Agent launch を admit する権威
（in-process の Agent runtime owner）そのものであり、observer は件数を数え直さず、上限の定数を複製しない。
wire 表現は [4. daemon IPC](04-ipc.md#agent-concurrency-projection) が正本である。

対象と非対象を混同しない。

| 語 | 意味 | この projection の対象 |
|---|---|---|
| Agent concurrency | 同時に admit する Agent runtime 数の上限と、その使用中 slot | **これ** |
| generic terminal capacity | generic terminal の pool。Agent pool とは独立で合算しない | 対象外 |

**使用中（`in_use`）の定義は admission が数えるものと同一**である。すなわち reserved（spawn 前の予約）、
running、reconcile 待ちの Agent runtime record を数え、sleeping / exited / reclaimed / spawn 失敗の record は数えない。
上限は 16 である。`in_use == limit` で新しい launch を受けた場合、daemon は `ended` と報告済みで exact resume
metadata を持つ live runtime のうち、operation identity が最古の 1 件を sleep へ移してから admission を再試行する。
running / waiting / ready は自動選択せず、安全な候補がなければ従来どおり concurrency exhausted で拒否する。
sleep は process と PTY ownership、および terminal の scrollback を解放し、session、worktree、provider conversation、
resume source を削除しない。満杯でなくても長時間 idle な runtime を sleep へ移す周期処理は
[idle Agent の自動 sleep](#idle-agent-の自動-sleep) を参照する。

publish は権威側から行う。Agent runtime は record を変更する durable mutation の choke point で、自分の
使用中 slot 数と上限を lock-free な gauge へ書き、broker はそれを読むだけである。この方向にする理由は
**metrics 経路が Agent runtime の lock を待ってはならない**ことにある。owner の lock は PTY spawn を跨いで
保持されるため、metrics tick がそれを待つと表示専用の観測が daemon と他 observer を遅らせる（本節冒頭の
non-blocking 契約に反する）。durable write が失敗した場合も、memory 上の予約は保持されて次の admission を
拒否するため、publish は write の成否ではなく record に従う。

gauge へ誰も publish していない間は「不明」を返し、`in_use: 0` には落とさない。上限も使用中も報告しない
daemon と、idle と報告した daemon を client が区別できるようにするためである。

## cross-process generation authority

2 つの daemon process が一時的に共存する planned restart の前提となる authority である。本節がその契約の正本で、
process 内 1 世代の fence（[generation と orphan safety](#generation-と-orphan-safety)）とは別物である。

shipping `serve` はこの authority の role 取得・handoff・draining collection を駆動する。active role では自分の generation を
registry の単一 active として登録し（[first activation](#first-activation)）、`current.json` を publish し、
正常終了時に返却する。standby role では private endpoint を bind して registry へ standby として登録し、
readiness 後に `verified_build` を立てる（[standby process の lifecycle](#standby-process-の-lifecycle)）。
planned replacement は old active 自身へ `rollover` IPC verb を送り、その process-local gate を閉じて既存 control work を
drain する。その barrier 後に process-local MCP authority と routing / registry revision を再検証し、すべて成立した場合だけ
最初の durable handoff write を行って commit する。refusal では barrier を再び active に戻す。old process は commit 後
`draining` として owner terminal を serve し、[generation collection](#generation-collection)
の条件が揃ったときだけ自動終了する。

### durable registry

`generations.json` は 1 つの document であり、writer は**読んだ bytes と完全一致する場合だけ**置換できる
（compare-and-swap）。commit は document revision をちょうど 1 進める必要があり、遅れた writer は
`stale_revision` で拒否される。未知 schema、破損・切り詰め、重複 generation、`current` と active の不一致、
generation 上限超過は commit 前に検証して**effect zero で拒否**する。

role transition は退役方向にだけ進む。

```text
standby ──▶ active ──▶ draining ──▶ retired
   │           │                       ▲
   └───────────┴───────────────────────┘
```

`standby` は known な expected artifact を宣言した場合だけ slot を取れる。同一 identity の再登録は idempotent で、
lost ACK の再試行が 2 つ目の slot を消費しない。retained generation は最大 2（draining 1 + active 1）であり、
繰り返しの rollover が process を増やさない。

### first activation

registry に retained generation が 1 つも無い状態から、`serve` が自分を単一の active にする経路である。
handoff ではない: 移譲元も移譲先も無く、observable に動かす role も無いので、
[standby readiness](#standby-readiness) を経由せず 1 回の compare-and-swap で
「active はちょうど 1 つ、`current` がそれを名指す」を確立する。artifact を証明する相手が自分自身なので、
cross-process standby が必要とする第三者の hello は要らない。

write 順序は [handoff protocol](#handoff-protocol) の `from` が無い版であり、crash boundary の意味も同じ枠組みで読める。

```text
W1  registry CAS   この generation が active、current = それ
W2  locator write  current.json がこの generation の endpoint を名指す
```

| crash 位置 | durable state | 次の start の挙動 |
|---|---|---|
| W1 より前 | registry entry も locator も無い | 通常どおり activation する |
| W1..W2 | active が死んだ process を名指す、locator 無し | authority を証明できないので fail closed（entry を retire、`current` を空に） |
| W2 の後 | active が死んだ process を名指す、locator がそれを名指す | 同じく fail closed し、locator も retire する |

activation の前には必ず recovery が走る（[handoff protocol](#handoff-protocol) の recovery 表）。
生存を証明できる active が既に居る registry は handoff protocol の領分なので、activation は
`authority_retained` で**effect zero に拒否**する。この拒否は、単一インスタンス lock を取れた process が
それでも registry 上の authority を奪わないことを保証する。

recovery が調停するのは **active と current locator の対**だけである。registry はそれ以外の generation も
retain する（[standby](#standby-readiness) と、rollover 中の `draining` predecessor）ので、activation は
recovery の直後・claim の直前に、**retained だが exact process identity で生存を証明できない generation を
retire する**。

| 誰が回収するか | 対象 | 走る条件 |
|---|---|---|
| recovery（[handoff protocol](#handoff-protocol)） | active（と locator） | activation のたび |
| standby custody | 自分の incumbent が消えた standby | **その standby が生きている**間だけ |
| activation の reclaim | retained な standby / draining のうち生存を証明できないもの | activation のたび |

3 段目が無いと、**SIGKILL された standby の entry を誰も回収しない**。その standby は custody を回す
process をもう持たず、locator も active も名指さないため recovery の対象外で、しかし `retained()` には
数えられる。active が正常に stop したあとは唯一の retained generation として残り、以後の `daemon start` は
すべて `authority_retained` で失敗し続ける（`generations.json` を手で消すまで復旧しない）。

判定は recovery が active に使うものと同じで、`VerifiedAlive` を返せない観測（消滅・PID 再利用・観測不能）は
すべて回収する。生存を証明できた generation が 1 つでも残るなら、これまでどおり `authority_retained` で
effect zero に拒否する。回収が live な standby の entry を落とした場合も、その standby 自身の custody が
`registry entry is gone` を検知して自主終了するので収束する。回収すべき entry が無い registry は書き換えない。

前 incarnation が残した `retired` entry のうち、記録された exact process の不在を OS が答えたものは同じ CAS で
捨てる。retired generation は client から見て既に addressable でない
（[4. IPC の owner generation routing](04-ipc.md#owner-generation-routing)）ため、process が消えた entry は
新しい事実を述べず、restart 1 回ごとに document を 1 entry 太らせるだけである。process の不在を証明できない
`retired` entry は捨てない。その entry は、当該 generation の capacity claim の解放に process の証明が要ることを
示す唯一の durable な証拠だからである（[説明されない claim の回収](#説明されない-claim-の回収)）。残した entry は、
後の first activation が process の不在を観測した時点で捨てる。

artifact identity が unknown な build も activation できる。`verified_build` は「hello がこの artifact を
証明した」という意味なので、比較不能な identity は unknown のまま記録する。その generation は serve するが、
rollover の successor にはならない。

### standby readiness

standby は自分専用の endpoint を bind する（`SecureUnixListener::bind_private`）。この時点で `current.json` は
変更されないため、client は旧 active を見続ける。readiness は read-only の hello 1 往復だけで、runtime store の
reconcile / save、worker 起動、spawn を一切行わない。受理するのは次を**すべて**満たす場合だけである。

| 検証 | 拒否時の挙動 |
|---|---|
| endpoint に応答した peer が登録済み generation 自身であること | old active / current を維持 |
| `build.artifact.v1` と `daemon.generation-handoff.v1` を advertise していること | old active / current を維持 |
| `ServerHello` の artifact が admit 時の expected artifact と exact match すること | old active / current を維持 |

version と target が同じでも source tree が異なる build、どちらか一方でも unknown な identity は match にしない。

### standby process の lifecycle

`usagi daemon serve --standby` が駆動する process の lifecycle である。argv は readiness を standby role で
開始することを確定し、handoff commit 後は同じ process・generation・socket のまま active runtime へ昇格する。

standby は **何も所有しない**。この 1 点から lifecycle の差が全部出る。

| | active role | standby role |
|---|---|---|
| [2 段 fence](#単一-daemon-の-2-段-fence) | 両方を process lifetime 保持する | どちらも取らない |
| `daemon.json` | 自分を owner として登録する | readiness 中は書かず、handoff commit 後に自分の exact identity を登録する |
| endpoint | bind して `current.json` を publish する | `bind_private` し、old active が同じ endpoint を publish する。昇格時に socket を bind し直さない |
| durable runtime state | 起動時に reconcile する | readiness 中は read-only hydrate。昇格後は空の自 owner shard を writer として開き、old owner shard を restart reconcile しない |
| worker | PTY / PR / teardown / retention を起動する | readiness 中は起動せず、昇格後に active worker 群を起動する |
| custody | lock と record（[custody 喪失による self-shutdown](#custody-喪失による-self-shutdown)） | registry entry と live incumbent。昇格後も registry role/process identity を監視する |

段は 7 つで、最初の refusal は**何も作る前**に置く。

```text
1  prepare     shutdown 配送を用意する
2  preflight   生存する「registry が名指す」active がこの data directory を所有していることを証明する
3  bind        bind_private で private endpoint を bind し、readiness handshake に応答し始める
4  admit       preflight を再証明し、registry へ standby 登録 → readiness → verified_build を記録する
5  run         registry role と shutdown 要求を監視する
6  promote     active commit を観測したら readiness loop を止め、同じ listener で active runtime を開く
7  stand down  registry entry を返却してから endpoint を retire する
```

preflight が先にあるのは、standby が現実に受ける refusal（daemon が動いていない、旧 build が registry に登録せず
data directory を所有している）で **他 process の tree に socket を作らない**ためである。`admit` で同じ証明を
繰り返すのは、bind に掛かる時間の間に active が死にうるからで、窓を registry write 1 回の幅に縮める。

| preflight / admit の refusal | 状態 |
|---|---|
| `no generation registry` | registry が無い。この data directory で daemon が一度も起動していない |
| `registry schema unsupported` | この build が書く schema ではない |
| `no live owner` | `daemon.json` が無い、または exact に生存証明できない。standby は serve を**始める**手段ではない |
| `owner unregistered` | 生存 owner が居るが registry の active ではない。**旧 build 混在の fail closed**（登録しない `serve` が所有する directory に standby を付けない） |
| `handoff in flight` | 進行中の handoff が 2 つの role を使い切っている |

これらはすべて **effect zero** である。registry、`current.json`、`daemon.json`、active の endpoint はいずれも動かない。
2 つ目の standby は registry の generation 上限（active 1 + standby 1）に当たり `generation_limit` で拒否される。

stand down の順序は active の**逆**である。active は `current.json`（endpoint を名指すもの）を registry entry より
先に retire するが、standby は何も publish していないため、その registry entry が endpoint を名指す唯一のものになる。
entry を先に返却しないと、「retain された standby が既に消えた socket を名指す」状態が残り、それは rollover が
信じてしまう state である。entry の返却に失敗しても endpoint は retire する。この順序が守っているのは
**process が生きている間**の窓であり、stand down を抜けた時点で process は終了するため、socket file を残しても
応答は返らない（残せば次の sweep が回収すべき residue が増えるだけである）。retain されたままの entry も、
handoff が successor に対して行う生存確認を通らないので successor には選ばれない。報告するのは最初の失敗である。

standby の custody は **自分の registry entry と、後継すべき incumbent** の 2 つである。lock も record も持たない
ため active の 2 invariant は存在しない。約 1 秒周期で registry を読み直し、次のいずれかを観測した時点で graceful
shutdown を要求する（registry が読めない場合は「不明」として継続する）。

| custody loss | 意味 |
|---|---|
| entry が無い | この generation は registry から消えた |
| entry が retired | handoff の fail closed、active 消滅後の recovery、または collection が退役させた |
| entry が別 process を名指す | この process はもうその generation ではない |
| live な active が居ない | 後継すべき authority が消えた（in-flight handoff 中は判定を保留する） |

standby から active / draining への昇格は loss ではない（退役だけが loss であり、昇格した generation は
incumbent 判定の対象からも外れる）。生存判定は他の authority 判定と同じく registry が記録した exact
process-start identity で行い、PID の再利用は incumbent の生存を証明しない。

**incumbent 側の invariant は省略できない。** standby は retained generation であり、activation は retained
generation が 1 つでもある registry を `authority_retained` で拒否する（[first
activation](#first-activation)）。したがって incumbent より長生きした standby は、以後この data directory の
`daemon start` を恒久的に失敗させる。crash 経路だけなら entry の invariant で足りる（次の start の
[recovery](#handoff-protocol) が全 generation を retired にし、standby はそれを観測して終了する）が、**通常の
`daemon stop` は active 自身の entry しか retire しない**ため、standby の entry は無傷のまま残る。この経路を
閉じるのが incumbent custody である。

readiness 中の standby endpoint が答えるのは handshake と typed refusal だけである。`ServerHello` は role を `standby` と名乗り
（owner binding は `active` を要求するので、client がこれを data directory の authority と誤認することはない）、
`daemon.generation-handoff.v1` を advertise する。handshake 後の request は
[admission fence](#admission-fence) を通し、control / spawn / 他 generation の terminal は fence が拒否する。
fence が受理する read も readiness 中は runtime state を所有していないため typed に拒否する。handoff commit 後は
standby accept loop を join してから同じ listener を active server へ渡すため、旧 standby loop と active loop が
同時に request を admit する窓はない。standby accept loop の停止要求はこの planned replacement 専用であり、process 全体の
shutdown とは別 domain にする。client worker の panic または accept loop の予期しない終了は process 全体を shutdown して
registry custody を解放し、planned replacement だけは process を生かしたまま listener を昇格先へ返す。

### handoff protocol

registry と current locator は別の durable object なので、1 回の write で両方を動かせない。書き込み順序を 1 つに固定し、
各境界の意味を durable phase として持つ。

```text
W1  registry CAS   handoff = { operation, from, to, preparing }   まだ observable でない
W2  registry CAS   from→draining, to→active, current = to         commit が observable になる
W3  locator write  current.json が to を指す                       client が commit に追随する
W4  registry CAS   handoff を消し、operation を完了として記録       bookkeeping のみ
```

| crash 境界 | durable phase | recovery |
|---|---|---|
| W1 より前 | handoff なし | 旧 authority のまま |
| W1〜W2 | `preparing` | intent を破棄し旧 authority を維持 |
| W2〜W3 | `committed`・locator は旧 | roll forward（publish してから clear） |
| W3〜W4 | `committed`・locator は新 | roll forward（clear のみ） |
| W4 より後 | handoff なし | 新 authority のまま |

observable になった commit を旧 authority へ rollback しない。rollover reply が失われても W2 が確認できれば roll forward し、
successor が active runtime として inventory request に応答するまで commit 時点から新しい最大30秒を与えて成功へ収束する。後継 process の exact identity を alive と証明できない場合は
旧 authority を復活させず、全 generation を retired にし locator を撤去した **effect zero の fail-closed** に収束する。
ambiguous な partial phase は operation ID で同じ結果へ収束するため、同じ invocation の ACK loss・再試行は 1 つの
outcome になる。独立した concurrent restart は別 operation なので `handoff_in_progress` で拒否する。

### admission fence

authority は request ごとに live な role・revision・resource owner から決め直す。**接続が確立済みという事実は authority に
ならない**。serving role（`active` / `standby`）はいずれもこの fence を通して全 connection を serve する。

| role | control / spawn | 自 generation の terminal IO | 他 generation の resource | read / inventory |
|---|---|---|---|---|
| `active` | 受理 | 受理 | 拒否 | 受理 |
| `draining` | 拒否 | 受理 | 拒否 | 受理 |
| `standby` | 拒否 | 拒否 | 拒否 | 受理 |
| `retired` | 拒否 | 拒否 | 拒否 | 拒否 |

wire request をこの表の縦軸（work の種類）へ写す分類は 1 か所にあり、両 role が同じものを読む。role ごとに
違うのは **その generation が runtime を所有するかどうか**という role 自身の表明だけである。

| wire の `kind`（terminal は `action`） | work の種類 | runtime を名指すか |
|---|---|---|
| `rollover` | active 自身の barrier trigger（lease なし） | no |
| `terminal` / `launch`、`agent`、`resume_agent`、`resume_agent_with_current_integration` | spawn | no |
| `terminal` / `inventory`・`completed_inventory`、`agent_inventory`、`diagnose_agents` | inventory | no |
| `terminal` / `input_outcome` | read | yes |
| `terminal` のその他の action | terminal IO | yes |
| `metrics`、`pr` | read | no |
| 上記以外（`session`、`dispatch`、`*_tool`、未知の kind を含む） | control | no |

未知の `kind` と未知の terminal `action` は **control / terminal IO** 側へ倒す（read へは倒さない）。この build が
名前を知らない request は、その effect の範囲も保証できないからである。runtime を名指す request は、runtime を
所有しない role（standby）では常に「他 generation の resource」に解決され、拒否される。

どの record を名指しているか（ref が stale かどうか）は fence の判断ではなく terminal runtime の判断である。
`TerminalRef` は owner generation を含む exact 一致で fence されるため、他 generation の ref が同 scope の別
terminal へ解決されることはない。fence が担うのは **role の可否と lease** であり、記録を持たない層で
staleness を再判定しない。

`rollover` 自身は active role だけが受理するが、閉じようとしている `ActiveControl` lease は取らない。自身の
lease を待つ deadlock を避けつつ、standby / draining / retired からの trigger は effect zero で拒否する。
その他の active-only work は durable reservation より前に role / revision 付きの RAII admission lease を取り、external effect と
durable commit が終わるまで保持する。lease は request が admit された時点で発行し、**その reply を書き終えるまで
保持する**。認可の後・effect の前に lease が落ちる隙間は作らない。`active → draining` は
**lease の新規発行を止め、既存 lease と active-only background worker が 0 になるまで待ってから** registry /
locator handoff を commit する。effect 後の再検証で発生済みの spawn を取り消せるとは扱わない。owner-terminal の
lease は別 class で継続し、collection は発行停止と 0 確認の後だけ許可する。

barrier は W2 より前は **process local** であり、client からは観測できない。したがって commit 前に handoff が失敗した場合は
barrier を戻して旧 authority を維持する。W2 が成功した後の barrier は durable であり、二度と `active` へ戻らない。

#### client worker の保持

`retired` への遷移と active / standby process の shutdown は、保持した client worker の stream を shutdown して parked な frame read を解除し、**全 JoinHandle を
join してから** endpoint と process を回収する。count だけを待って JoinHandle を捨てることはしない。そのために
serving generation は accept した connection ごとに、worker の JoinHandle と、その stream を外から
`shutdown(2)` できる複製 descriptor を保持する。

pre-handshake の thread / FD 上限と absolute frame deadline は
[4. IPC#frame と handshake](04-ipc.md#frame-と-handshake) が正本である。permit は complete hello response の直後に返すため、
この worker barrier は pre-handshake と admit 済み connection の両方を回収する。pre-handshake permit は hello 後に返すが、
pre-handshake と established を合わせた worker 総数は generation ごとに process の descriptor soft limit から算出した上限へ
制限する（算出規則は [4. daemon IPC](04-ipc.md#frame-と-handshake) が正本）。これは connection の idle timeoutではなく、
同一 UID の正規 hello を使う peer による thread / FD 枯渇も有界にする admission limit である。Agent runtime 上限までの
長寿命 MCP connection と複数 TUI の resident lane は、process に十分な descriptor 予算がある限り固定値 32 を奪い合わない。
established connection は read idle timeout を持たない一方、response は frame ごとの absolute write deadline を持つ。したがって
request を送らず待つ正規 lane は維持し、response を読まない peer が send buffer と worker を無期限に保持する経路だけを閉じる。
期限と frame reset の契約は [4. IPC#frame と handshake](04-ipc.md#frame-と-handshake) を正本とする。

descriptor を複製できなかった connection は worker を起動せず、**request を読む前に close する**。unblock 手段の無い thread を
serve させると retirement が join できず、資源枯渇時に未回収 worker を増やすためである。長命な generation が歴史上の全 connection を持ち続けない
ように、新しい connection を保持する前に **finished な worker だけを join して回収する**。この回収は live な
connection の stream に触らない（`shutdown` を行うのは retirement だけである）。

connection-local ledger の後処理は client worker では owner lock を取らず、owner が一時的に busy でも finished worker の
descriptor と slot の回収を backpressure しない。live census と合流 wake による cleanup 契約は
[4. IPC#stream connection の共有と subscription の無効化](04-ipc.md#stream-connection-の共有と-subscription-の無効化)を正本とする。

retirement が worker set を seal した瞬間に accept loop が最後の connection worker を spawn 済みである race も閉じる。
seal 後の `register` は worker を set へ追加せず、その場で stream を shutdown して JoinHandle を join する。
endpoint cleanup は accept-loop thread 自体の join より後なので、この late registration も endpoint より先に必ず完了する。

### rollover の routing 前提条件

handoff は「終わったあとも全参加者が draining generation に到達できる」場合だけ開始してよい。到達できない
client が 1 つでも残ったまま rollover すると、その client が持つ old terminal は到達不能になるか、
new active の別 terminal へ誤配送される。したがって rollover の入口は最初の durable write より前に次を
検証し、1 つでも満たさなければ typed refusal で止める。refusal は **effect zero** であり、registry、
current locator、admission barrier、全 PTY は元のままである。

active generation は connection ごとに `ClientHello` の routing 回答を記録し、connection が終わったら忘れる。
記録は connection 単位であり client incarnation 単位ではない: 新しい build で再接続した client は回答を
変えられなければならず、去った client は rollover を阻害し続けてはならない。
全 participant の検査と同じ ledger lock で connection admission を freeze し、W2 commit まで保持する。freeze 中に hello を
完了した worker は ledger 登録で待ち、handoff が abort すれば再び active の下で、commit すれば control/spawn を拒否する
draining gate の下で進む。このため検査直後に owner routing 非対応 client が参加する窓はない。

| 参加者 | 条件 | 満たさない場合 |
|---|---|---|
| admit 済みの全 client connection | `ClientHello` に `owner-generation-routing.v1` を広告している | `client_routing_unsupported` |
| 後継 generation | `ServerHello` に同じ capability を広告している | `successor_routing_unsupported` |
| durable registry | この build が書く schema である | `registry_schema_unsupported` |
| durable registry | rollover を計画した revision のままである | `registry_revision_mismatch` |
| active generation の MCP authority | child が未 claim のものを含め、daemon-provisioned caller credential が 0 | `mcp_authority_retained` / `mcp_authority_unavailable` |

client 側の routing 契約は [4. IPC の owner generation routing](04-ipc.md#owner-generation-routing) が正本である。
capability は connection 単位で記録するため、旧 build の client が切断すれば refusal は解け、同じ client が
新しい build で再接続すれば自分の答えを更新する。shipping `daemon restart` はこの gate を最初の durable
handoff write より前に評価し、routing freeze は authority commit を跨いで保持する。

### legacy migration

`serve` は起動時に自分の generation を登録するため（[first activation](#first-activation)）、稼働中の daemon が
registry を持たないことはない。この migration は、registry を書かない build が残した data directory を
この build が引き継ぐ場合の経路である。registry を持たない `daemon.json` + `current.json` の状態は、record が exact な OS process
（`DaemonProcessObservation::Exact`）を指し、かつ locator が読めて endpoint を名指ししている場合だけ active 1 件へ移行する。
process identity を持たない legacy record、PID 再利用、観測不能、locator の欠落・破損はいずれも fail-closed で、
所有者を推測しない。移行した entry は expected artifact が unknown なので、handoff の**移譲元にはなれるが移譲先にはならない**。

## owner-generation runtime shard と global resource allocator

planned restart で draining owner と新 active owner が同時に走る間、runtime state を **owner generation ごとの
shard** に分け、capacity と producer operation の authority を **1 つの global allocator** に集約する。本節がその
契約の正本で、[cross-process generation authority](#cross-process-generation-authority) が「どの generation が
行動してよいか」を決めるのに対し、本節は「各 generation が何を所有できるか」を決める。shipping `serve` の Agent
store と generic terminal store はこの authority の上に載っており、record 本体も自 generation の shard が持つ。

```text
shards/<G1>.json   writer は G1 だけ ── outbox ──▶ allocations.json ──▶ G2 が consume
shards/<G2>.json   writer は G2 だけ
```

shard は writer が 1 つなので merge が不要である。generation をまたぐのは state ではなく **event** であり、
draining owner は自分の outbox に append し、active consumer は global allocator へ apply し、owner は consumed
revision を読んで自分の outbox を回収する。active consumer は旧 shard へ **一切書かない**。
global allocatorの更新はload・純粋なdocument変換・CASを最大64回まで再適用する。別writerが先にcommitした
`stale_revision`は最新documentをreloadして収束させ、上限まで競合が続いた場合だけtyped refusalのままfail closedにする。

### capacity pool

allocator は resource kind ごとに独立した pool を持ち、Agent と generic Terminal の上限を暗黙に合算しない。
claim は `reserved` → `live` → `released` の 3 状態で、`released` は capacity を保持しない。全 retained generation
（active と draining の両方）の claim が同じ pool を消費するため、rollover 中も設定上限を超えない。pool 満杯の
reservation failure は spawn effect zero である。

generic Terminal pool は現在所有している PTY claim の実数を数える最後の OS resource safety ceiling であり、画面メモリの
代理値にはしない。既定値は 64。Global Config の `Terminal PTYs` は 16 / 32 / 64 / 128 / 256 を選択でき、保存 field
`terminal_max_concurrent` を直接編集する場合は 1〜256 を受け付ける。daemon は generation 起動時にこの値を読み、次の
起動から適用する。上限を下げたときも既存 PTY は破棄せず、新規 reservation を使用数が上限未満になるまで拒否する。
screen は [terminal ownership](#terminal-ownership) の保持中 cell 数、raw journal は terminal ごとの保持中 byte 数で独立して
bound するため、上限を64へ上げても64台分の画面を予約しない。

### launch の書き込み順序

Agent は `RuntimeCoordinator`、generic Terminal は `GenericTerminalCoordinator` が launch を進める。
どちらも spawn 前に `Reserved` record を保存し、spawn の結果を受けて再び保存する。保存先の
`ShardedAgentStore` / `ShardedTerminalStore` は `ShardedRuntimeState::commit` を呼び、各保存で
allocator の claim / outcome を先に更新し、その後に owner shard の state と payload を同時に更新する。

```text
L1  allocator CAS   claim reserved + operation reserved
L2  shard CAS       resource reserved + launch record payload
L3  spawn           coordinator が child を起動し identity を取得
L4  allocator CAS   claim live + operation spawned（検証済み Running の保存時）
L5  shard CAS       resource running + identity + launch record payload
```

L1 / L2 が成功するまで spawn しない。L4 / L5 は 1 transaction ではなく、allocator の final が shard の
Running record より先に durable になる。allocator の outcome だけから PTY を復元したり、新しい terminal の
spawn 権限を作ったりしない。

| crash 境界 | 残り得る durable state | startup / 再送での扱い |
|---|---|---|
| L1 より前 | claim も record もない | 通常の admission から開始する |
| L1〜L2 | claim のみ、launch payload はない | hydrate は record を補完しない。別 `TerminalRef` で同じ operation を保存すると `ownership_unknown` で拒否する |
| L2〜L3 | claim と Reserved payload | hydrate は record を `identity_unknown` として復元し、自動 spawn しない |
| L3〜L4 | Reserved payload、未記録の child が存在し得る | Reserved と同様に fail closed。記録から生存・不在を推測しない |
| L4〜L5 | allocator は Spawned、shard は Reserved のままの場合がある | final だけで Running に修復せず、payload に従って `identity_unknown` として復元する |
| L5 より後 | allocator final と Running payload | 消失した所有 process の PTY は再接続・再生成せず、record を `identity_unknown` として復元する |

retired generation の child が OS 観測で確実に消えている場合は、hydrate が対応 record を `Interrupted` にして
claim を解放できる。shard に裏付けのない claim の回収には generation registry の証跡も必要であり、
claim と shard の保存間隔だけを根拠に解放しない。元の `TerminalRef` を保った保存は同じ claim / final に収束し、
同じ operation の final を後続の保存で上書きしない。

definite spawn failure は `SpawnFailed` の保存で claim を解放する。identity が不明な spawn は `Unproven` の
保存で ambiguous outcome と capacity を保持する。ただし保存自体が失敗した場合に ambiguous final が durable に
なったとは扱わない。spawn 成功後の保存失敗では、generic Terminal はメモリ上で `PersistAfterSpawn` の
reconciliation 状態を持つ。
Agent は保存失敗後に spawn 済み child の terminate / reap を試み、成功なら `SpawnFailed`、完遂できなければ
`OrphanRunning` を保存する。補償の保存も失敗した場合は reconciliation が必要な状態として返す。

producer への再送応答は各 coordinator の durable record と intent の照合で決める。generic Terminal は同じ
operation / digest の既存 `TerminalRef` を返し、再送を契機に PTY を起動しない。起動途中の Reserved record を
起動完了まで自動実行する別の executor は持たない。

### producer launch operation

generic Terminal Launch は producer `OperationId` を wire に持ち（[4. IPC の terminal command](04-ipc.md#generic-terminal-request)）、
daemon は durable record をその id と canonical intent digest（trusted profile・fenced scope・geometry）で索引する。
同じ id + 同じ digest は既存の `TerminalRef` を replay し、同じ id + 異なる digest は `idempotency_conflict` として
既存 terminal も capacity も変更しない。digest を持たない旧 record は intent の一致を証明できないため replay せず、
同じく conflict として拒否する。

### exit event の handoff

```text
E1  old shard CAS    resource exited + outbox event(rev)   owner が 1 度だけ publish する
E2  allocator CAS    consumed(rev) + claim released        active が 1 度だけ apply する
E3  old shard CAS    consumed 以下の outbox を破棄          owner が自分の outbox を回収する
```

| crash 境界 | durable state | recovery |
|---|---|---|
| E1 より前 | 何もない | exit を再観測して publish する |
| E1〜E2 | event published | consumer が apply する（再配送は idempotent） |
| E2〜E3 | event applied | owner が次の pass で回収する |
| E3 より後 | pending なし | resource を忘れる |

duplicate、reorder、late delivery、consumer restart は同じ outcome に収束し、capacity 解放は 1 度だけである。
別 owner の resource を名指した event、claim の無い resource の event は refuse され、他の resource を変更しない。

### 説明されない claim の回収

capacity の解放は証拠に基づく。通常の経路は definite failure か、owner generation が publish した exit を active
consumer が apply することであり（[exit event の handoff](#exit-event-の-handoff)）、どちらも **claim に対応する
shard entry があること**を前提にしている。したがって、もう行動できない generation の shard entry が失われた claim は
どちらの経路からも到達できず、pool の slot を永久に占有する。pool は固定サイズなので、これが積み上がると
最終的に **どの session でも Agent を起動できなくなる**。

この節が、説明されない claim を解放する条件の正本である。active generation は hydrate 時にこの取りこぼしを
回収し、`usagi clean` は同じ取りこぼしを daemon の外から回収する
（[1. プロジェクト概要](01-overview.md#現在の実装状態)）。両者は条件を別々に持たない。allocator・retained shard・
generation registry の 3 document から同じ読み方で事実を組み立て、`usagi-core` の 1 つの判定関数
（`usecase::capacity_claim`）の答えにだけ従う。対象は capacity を保持中の claim のうち、次の 3 条件を
**すべて** 満たすものだけである。

| 条件 | 意味 |
|---|---|
| どの retained shard もその resource を説明しない | owner の真実に record が無く、exit を publish する主体が存在しない |
| owner generation がもう行動できないと証明できる | 稼働中かもしれない generation を除外する（下表） |
| outcome が `ambiguous` でない | child が存在し得る final は capacity を保持し続ける。outcome を読めない claim も同じに扱う |

owner generation の状態は `generations.json` から次のように読む。解放を許すのは上 2 行だけである。

| registry が示す owner | 判定 | 理由 |
|---|---|---|
| 載っていない | 解放可 | registry から消えた generation はもう publish できない |
| `retired` で、記録された exact process を OS が不在と観測した | 解放可 | process が無ければ launch を完了させる主体が無い |
| `retired` だが、process の不在を証明できない | 保持 | 生存、観測不能、比較できない identity のいずれも不在の証明にならない |
| `standby` / `active` / `draining` | 保持 | 稼働中で、launch の途中かもしれない |
| registry を読めない（未知の schema、同じ generation の重複を含む） | 保持 | unknown な registry は何も証明しない |

**「説明されない」だけでは leak の証明にならない**。claim は L1 で shard entry より先に durable になるため
（[launch の書き込み順序](#launch-の書き込み順序)）、稼働中の owner にも「shard entry の無い claim」が
commit 1 回分の幅で存在する。とくに rollover 中の draining predecessor は、後継の active generation が hydrate
している間ずっと稼働している。この 2 つを分けるのが owner の状態である。

**`retired` という role だけでは process の不在を証明しない**。recovery の fail closed と activation reclaim は、
生存を証明できなかった generation の entry を **別の process から** `retired` にする
（[first activation](#first-activation)）。その時点で owner が launch の L1〜L2 にいた可能性を否定できないため、
`retired` の owner は記録された process identity の不在を OS が答えた場合だけ「もう行動できない」とみなす。
`retired` entry は次の first activation まで registry に残るので、rollover だけを繰り返す daemon でも、
process が消えた `retired` generation の claim はこの条件で回収される。

first activation は process の不在を証明できない `retired` entry を registry に残す
（[first activation](#first-activation)）。捨てると owner が「載っていない」に変わり、process の証明なしに claim が
解放されるためである。したがって「載っていない」owner は、registry に一度も載らなかったか、process の不在を
観測されてから捨てられたかのどちらかである。

記録された exact process について OS の答えを次のように読む。不在と判定した process も signal の宛先にはしない。

| OS の答え | 判定 | 理由 |
|---|---|---|
| 記録された PID の process が無い | 不在 | その PID を持つ process が存在しない |
| 記録された PID を、同じ形式で別の process-start identity を持つ process が占有している | 不在 | PID は同時に 1 process しか指さず、process-start identity は process の生存中変わらない。別の identity が見えるなら、記録された process は終了している |
| process-start identity が一致する | 生存 | 記録された process そのものである |
| 記録に process-start identity が無い、形式（platform の接頭辞と field 数）が異なる、または OS が答えない | 証明できない | 比較できない identity と観測不能は何も証明しない |

説明されない claim が生じる経路は 2 つである。launch が L1〜L2 で止まった claim は、shard entry が spawn より先に
durable になる（L2 が L3 に先行する）ため、child が spawn されたことがない。もう 1 つは、owner が自分の record から
外した resource の entry が shard から消えた claim である。owner が shard から entry を消すのは、child を持ち得ない
state の entry だけである（[owner が retain しなくなった record](#owner-が-retain-しなくなった-record)）。
どちらの経路でも、owner がもう行動できず outcome が ambiguous でもなければ、claim を
解放しても生存 child に対する二重 spawn は起きない。

registry を読めなかった場合、この回収は **何も解放しない**（fail closed）。retained shard を 1 つでも読めない場合も
同じである。読めない shard が説明する claim を「説明されない」と読み違えないよう、daemon は hydrate 自体を失敗させ、
`usagi clean` は incomplete inventory として警告し claim を 1 つも候補にしない。daemon の外から読む `usagi clean` は
`generations.json` が存在しない場合も registry を読めないものとして扱う。hydrate する自 generation の claim も
対象外で、outbox を経由して exactly-once に解放する契約を維持する。回収件数は startup log に残す。

`usagi clean` は dry-run で解放対象を owner の状態（registry に載っていない／`retired` で process が消えた）とともに
表示する。shard に説明されず owner も稼働中ではないのに、outcome が ambiguous である、または `retired` owner の
process の不在を証明できないために解放しない claim は、候補にせず「kept」として理由つきで表示する。
`--apply` は allocator の更新の中で 3 document を読み直して同じ条件を再判定し、計画後に条件を満たさなくなった
claim の解放を拒否する。

active daemon は 5 分ごとに保持中 workspace の orphan Git resource を再棚卸しし、merged branch と clean
worktree だけを自動回収する。同じ周期で [idle Agent の自動 sleep](#idle-agent-の自動-sleep) と [idle Terminal の自動 close](#idle-terminal-の自動-close) も実行する。draining generation はこの effect を実行しない。dirty worktree、未マージ branch、
failed Agent reservation など force を要する候補は自動回収せず、`usagi clean --apply --force` の明示を必要とする。

### owner が retain しなくなった record

owner の保存は、その kind の record 集合全体を shard へ写す。保存に含まれなくなった resource の entry の扱いは
entry の state で決まり、この節がその正本である。

| shard entry の state | 保存に含まれなくなったとき |
|---|---|
| `Exited` | 未消費の outbox event が残っている間は entry（`payload` は消去）と outbox event を保持し、active consumer が allocator へ適用した後に owner の `reclaim` で entry ごと消す。未消費の outbox event が無ければ entry を消す |
| `Reserved` / `Running` | 消さない。`OwnershipUnknown` にして capacity を保持する（fence） |
| `OwnershipUnknown` | 消さない。記録された child の不在を OS が証明した場合だけ exit を commit する |

`Reserved` / `Running` の entry は child を持ち得る。record が終了状態を保存されないまま消えた場合、entry を消すと
誰も reap しない child を隠すことになるため、fence する。fence は 1 回の保存だけの猶予ではない。fence された entry は、
記録された child identity を OS が definitely gone（不在、または PID 再利用）と答えるまで、保存を何度重ねても
shard に残る。entry を証明なしに消すと claim が「説明されない claim」になり、owner が行動できなくなった時点で、
child を一度も観測しないまま解放されるためである。

owner は保存のたびに fence された entry の child を観測する。不在を証明できた entry は `Exited` にして exit event を
publish し、claim は通常の exit と同じく outbox 経由で 1 度だけ解放される
（[exit event の handoff](#exit-event-の-handoff)）。未消費の outbox event が残っている間に record が保存から落ちても
outbox event と `Exited` entry 自体は失われず（`payload` だけ消去）、active consumer が allocator へ適用して owner が
`reclaim` した時点で entry ごと消える。record が消えた保存の時点で既に不在を証明できる場合は、同じ保存で exit を
commit する。

owner 自身の record が終了状態へ変わっても、`OwnershipUnknown` の entry は `Exited` にならない。identity を証明できない
record は、child を誰も観測しないまま operator が supersede できるため、record の state は child の不在の証明に
ならない。child identity を記録していない entry（spawn 前に fence された reservation、identity を取得できなかった
spawn）は不在を証明する手段が無く、shard が retain されている間 fence されたまま capacity を保持する。owner が
居なくなった後の扱いは[生きていない generation の shard 回収](#生きていない-generation-の-shard-回収)に従う。

coordinator は child の terminate / reap、または exit の観測を終えた resource について、終了状態を保存してから
record を除去する。この順序を守る close は fence を経由せず、claim を保存の中で解放する。generic terminal の
close は、exit を観測したがその保存に失敗した record（`persist_after_exit`）も終了状態として保存する。exit を
観測したのは close を実行する process 自身であり、child は既に reap されているため、signal は送らない。

### orphan Git resource の棚卸し

orphan Git resource の棚卸しは、この周期処理と `usagi clean` が共有する。対象 repository は
[session teardown](#teardown-が終端状態とみなす形) と同じ列挙で決める。
branch の列挙と[マージ確認](#session-teardown-worker)には完全修飾した `refs/heads/usagi/<name>` を使い、
同名の tag があっても local branch の名前と統合状態を判定する。通常の削除では実行直前にもマージを確認する。

| workspace root | 棚卸しする repository | session `<name>` の checkout とみなす path |
|---|---|---|
| Git repository である | workspace root | `.usagi/sessions/<name>` |
| Git repository でなく、配下に repository を持つ（mirror 構成） | 配下の各 nested repository | `.usagi/sessions/<name>/<workspace root からの相対 path>` |
| Git repository でなく、配下にも repository が無い | workspace root（Git の作業ツリー外であれば棚卸ししない） | `.usagi/sessions/<name>` |

mirror 構成では、lifecycle に無い session の `usagi/<name>` branch と worktree 登録を nested repository ごとに
候補にする。これにより、teardown が branch を回収しなかった時期の session や、途中で失敗した teardown が nested
repository に残した branch を回収する。lifecycle は workspace 単位の 1 つであり、登録中 session の branch と
worktree はどの nested repository でも候補にしない。merged の判定はその nested repository の `HEAD` に対して行う。
候補は repository の path とともに報告する。

棚卸しは、列挙した nested directory ごとに `git rev-parse --is-inside-work-tree --show-cdup` で、その directory 自身が
work tree の top-level であることを確認する。`.git` が空または壊れていて Git が失敗する directory、Git が workspace の
外側にある上位 repository を答える directory、work tree を持たない bare repository は棚卸ししない。上位 repository は
workspace の一部ではない。session の Git effect 側の扱いは
[nested directory を Git が repository と認めない場合](#nested-directory-を-git-が-repository-と認めない場合)を参照する。

1 つの repository を複数の workspace が使うことがある。次のどちらかを満たす workspace は、その repository に
session の `usagi/<name>` branch を置く。

| workspace root と repository の関係 | 例 |
|---|---|
| workspace root が repository と同じか、repository を含む | mirror workspace と、その nested repository 自体を開いた workspace |
| workspace root が repository の内側にある | repository の subdirectory（自身は repository でない）を開いた workspace。Git は上位の repository を答える |

`usagi clean` と daemon（周期処理・`SessionAction::Clean`）は、どちらも data home が採用済みとして記録する
workspace のうち上表に該当するものすべての lifecycle を照合し、そのどれかが登録している session の branch を
候補にしない。daemon は自身が保持していない workspace の lifecycle も、自分の state subtree と同じ container に
ある lifecycle document から読む。該当する workspace の lifecycle document の状態による扱いは次のとおりである。

| 他 workspace の lifecycle document | その workspace が到達する repository の branch |
|---|---|
| 読める | 登録している session の branch だけを候補から外す |
| 存在しない | 何も外さない。session は lifecycle document にしか登録されないため、document が無い workspace は session を持たない |
| 存在するが読めず、workspace root が存在する | 1 つも候補にせず withheld とする（fail closed）。読めない document は「session が無い」ことの証拠にならない |
| 存在するが読めず、workspace root が存在しない | 何も外さない。session tree を置く場所が無く、保護すべき session が存在し得ない |

記録された root が絶対 path でない workspace はどの repository にも到達しない。withheld は候補ではなく、`--force` でも
削除しない。`usagi clean` は dry-run と apply の両方で、daemon は `SessionAction::Clean` の応答の `withheld` で、
次の 1 行を repository と読めない workspace の組ごとに示す。state subtree の document を修復するか、使っていない
workspace であればその directory を削除すると解消する。

```text
orphan cleanup keeps <件数> usagi/* branch(es) in <repository> (<branch 名>): workspace <root> shares the
repository and its lifecycle document in <state subtree> could not be read; repair that document, or remove
the directory if the workspace is no longer used
```

daemon の周期処理は同じ行を error log に記録する。記録は workspace ごとに内容が変わったときだけ行い、同じ状態が
続く間は繰り返さない。`usagi clean` は読めない・存在しない lifecycle document を incomplete inventory として警告し、
失敗の exit code を返す。採用済み workspace の列挙自体に失敗した場合、daemon の棚卸しは失敗として何も削除しない。

branch の削除直前には、CLI・daemon とも同じ条件を lifecycle document から読み直して再確認し、他の workspace が
登録した、または読めなくなった場合は削除しない。worktree は自 workspace の `.usagi/sessions/` 配下にあるため、
自 workspace の lifecycle だけで判定する。どちらの経路でも、削除対象外の worktree が checkout 中の branch は
候補にならない。

lock された worktree（`git worktree lock`）は、Git が `--force` 1 つでは登録を手放さない。force でない回収
（周期処理、`usagi clean --apply`）は lock を解除せず、その候補は失敗として残る。`usagi clean --apply --force` は
Git が拒否した場合に限り `git worktree remove --force --force` で再実行し、
`forced cleanup overrides git for <path>: <理由>` を error log に記録する。CLI が直接回収する場合と daemon へ
依頼する場合、workspace root の repository と nested repository のいずれでも同じである。

CLI が daemon へ nested repository の branch を依頼するときは、selector に branch 名と repository の path を載せる。
daemon は自身の棚卸しが作った候補と完全一致する selector だけを受け付けるため、列挙外の repository は選べない。
workspace root が repository である場合の selector は branch 名だけで、従来と同一である。selector の repository を
解釈できない旧 daemon は依頼を拒否し、CLI は daemon の更新・再起動を案内する。

nested repository の worktree は mirror した session tree の一部であり、その除去は session tree の artifact を
削除しない。そのため artifact の archive は、worktree が session tree そのものである場合だけ行う。

Git の作業ツリー外にあり repository を 1 つも持たない workspace は Git inventory を空として扱い、周期処理自体は成功させる。Git worktree / branch
候補は作らない一方、Git に依存しない durable reservation の検査を妨げない。

### child identity

shard の record が持つ child identity は OS が答えた process-start token と process group であり、固定文字列・
wall clock・PID 由来の値は identity にしない。観測結果は `exact` / `gone` / `reused`（PID 再利用）/ `unknown` を
区別する。`gone` と `reused` は「この child はもう走っていない」ことの証明なので final commit に使えるが、
どちらも signal 先にはしない。`unknown` は何も証明しないため fail closed である。verifiable でない identity では
`running` record を作れない。

観測した proof は spawn した process のメモリに置き、**child の exit を durable に commit した時点で解放する**。
解放は exact identity 単位で行い、記録時の `(pid, process-start token, process group)` が今も一致する entry
だけを削除する。PID だけで削除すると、OS がその番号を渡した次の child の proof を消して live な resource を
`identity_unknown` に落とすためである。解放は proof を持つ token の drop で起きるので、commit 済みの exit だけ
でなく、platform が読めなかった wait、受け手のいなくなった observation も同じ経路で解放する。短命 child を
繰り返しても、この registry は baseline に戻る。

### standby hydrate と activation

standby readiness が hydrate するのは single-writer lifecycle store（`sessions.json`）だけである。読むのは 1 回で、
active が authority を取った workspace root と state revision を得る。`daemon restart` の実行 directory が初期化済み
workspace 内ならその subtree を使い、採用外または root 記録だけの partial adoption なら `sessions.json` を持つ
初期化済み subtree を root 順で選ぶ。壊れた lifecycle node は別 subtree へ読み飛ばさず fail closed にする。
replacement は machine-wide なので、standby の hydrate と active へ送る `rollover` control connection は無関係な
実行 directory を新規 workspace として採用せず、readiness と handoff の成否もそこへ依存させない。control
connection は locator・owner record・peer PID・process-start identity・generation を一致させて既存 active へ直接
接続し、通常 client bootstrap の build mismatch 判定を再実行しない。handoff 自体がその判定を消費する replacement
operation であり、ここで再判定すると `RolloverRequired` が自分自身を再帰的に要求するためである。
readiness 中は reconcile / save、worker / tick、spawn を行わず、初期化済み subtree が 1 つも無い場合は
「初期化するのは所有者だけ」として拒否する。

handoff commit 後は readiness-only accept loop を止めて listener を回収し、同じ generation の空 owner shard と
global allocator を active writer として開く。retained shard は owner routing で旧 generation 自身が serve するため、
successor は live resource を cold-restart の `identity_unknown` に reconcile しない。通常の rollover は provider resume を
通常の cold restart では自動実行しないが、`--restart-agents` の successor は old owner が停止済みにした Agent source history
だけを read-only で取り込み、W1 前に保存された durable restart transaction を daemon-owned recovery worker が current
integration で実行する。requester は再開の実行主体ではなく、transaction の完了と active serving を確認するだけである。

### generation collection

old generation が回収可能になるのは、自 shard の live resource 0、in-flight terminal command 0、未 ACK outbox 0、
global capacity claim 0 を **すべて** 検証できた場合だけである。1 つの 0 を他の 0 の代わりにしない。

この 4 つの 0 を観測して自分を終わらせるのは **draining generation 自身の回収 worker** である。draining owner は
handoff 後も自分の PTY を serve し続けるため、その最後の child が exit したことを知り得るのは他ならぬ本人だからで
ある。owner shard（自 generation の resource / in-flight command / outbox）と global allocator（capacity claim）は
別 document だが、draining owner は control / spawn を [admission fence](#admission-fence) で拒否され **新しい claim を
一切発行しない**。したがってここで観測した 0 は増加へ戻らず、2 つの document を別々に読んでも「片方の 0 が別の 0 の
代わり」にはならない。回収は lease と同じ「発行停止 → 0 確認」の形を取る。まず安価に durable state を読み、drained なら
owner-terminal lease の発行を止めて既存 lease が 0 になるまで待ち、**もう一度** durable state を読んでから初めて
retire する。2 回目の読みで claim が残っていれば gate は閉じたまま次の tick へ延期し、再び開くことはない（最初の読みで
live resource が無いことは既に証明済みで、再開は次の 0 観測と owner-terminal effect を競わせるだけだからである）。

drained を確認したら `collect_retired` が gate を `retired` にし、保持した client worker を**全 join してから**
registry role を `retired` として記録する。その後 endpoint を回収し、process は SIGTERM と同じ graceful path で
exit する。retired entry 自体は、次の first activation が process の不在を観測したうえで同じ CAS で compaction する
（[first activation](#first-activation)）。

回収前に SIGKILL された draining の registry entry は、次の start の activation reclaim が回収する。shard が説明する
capacity claim は registry liveness から推測解放しない。owner が exit event を publish 済みなら active successor が consume して 1 度だけ
解放するが、publish 前に死んだ resource は ownership を証明できないため claim を保持したまま fail closed にする。
shard が説明しない claim だけは[説明されない claim の回収](#説明されない-claim-の回収)の条件で解放する。
registry slot の解放と capacity の推測解放を結び付けないことが、PID reuse や生存 child に対する二重 spawn を防ぐ。

PTY が長時間生き続ければ draining generation はその間ずっと残る。これは PTY を守るための正しい挙動だが
generation 上限と衝突する。次の rollover が上限に当たったとき、draining generation が居れば
`draining collection pending` を typed に報告して fail closed になり、居なければ `generation limit` になる
（[planned replacement](#planned-replacement)）。いずれも old active / current / PTY を変更しない。

`draining collection pending` は **その predecessor が待っている条件**も報告する。上限に当たったこと自体は
利用者が動かせないが、上の 4 条件のうち live resource は利用者が閉じられるものなので、どれが残っているかで
次の行動が変わる。条件は predecessor 自身の shard と global allocator から観測し、上と同じ順序で最初に
成立しているものを 1 つ挙げる。

| 観測 | 報告 |
|---|---|
| live resource | `it still serves <Agent runtime 数と generic terminal 数>`。利用者が閉じられる唯一の条件なので、何を閉じればよいかを数で示す |
| in-flight command | `a terminal command it accepted has not completed` |
| 未 consume の outbox | `its exit events have not been applied yet` |
| capacity claim | `it still holds capacity claims` |
| 4 条件すべて解消済み | `its collection pass has not run yet`（回収 worker の次の tick を待っている） |
| shard または allocator を読めない | 条件を併記しない。読まなかった原因を名指さない |

この観測は 3 つの性質を守る。

- **outbox は consume 済みを除いて数える**。owner 自身の判定は自分の outbox を sweep してから読むが、
  外から読む時点でその sweep は走っていない。sweep を前提にした数え方だと、既に適用済みの event を
  「まだ適用されていない」と報告してしまう。
- **allocator を読めなければ何も報告しない**。capacity claim は最後に検査する条件なので、読めない allocator を
  空として扱うと、実在する claim が「何も待っていない」に化ける。
- **この読み出しは書き手にならない**。private directory を作らず、lock node も取らない（registry の
  reader と同じ契約）。`daemon status` や `daemon stop` が、詰まった daemon の持つ lock を待って
  自分も詰まることがあってはならないためである。観測は `draining collection pending` を報告する場合だけ行う。

### operation ledger の retention / expiry / GC

producer operation の記憶は無限には持てないため、collectable な final だけを 3 段で回収する。定期 GC では各段が
独立した compare-and-swap となり、中断後も次の pass で収束する。

```text
G1  allocator CAS   full outcome ──▶ compact tombstone      exact な答えを atomic に置換する
G2  allocator CAS   expiry watermark を進める                その id 以下は永久に expired
G3  allocator CAS   watermark 以下の tombstone を破棄        最後の byte を解放する
```

| 段 | その後の再送が得るもの |
|---|---|
| G1 より前（minimum window 内） | full exact final の verbatim replay |
| G1 の後 | typed `operation_expired`（effect zero） |
| G2 の後 | watermark だけから typed `operation_expired` |
| G3 の後 | 記録が無くても watermark から typed `operation_expired` |

watermark は server が自分で seal した id からだけ進み、client の timestamp では進まない。live な operation を
追い越さないため、走行中の launch が expired 判定されることはない。GC 対象は「collectable な final（ambiguous は
永久に対象外）」かつ「capacity release が 1 度 commit 済み」かつ「consumer dependency 0」の record だけである。
shipping store の新規 reservation は allocator の CAS 内で、追加後の record 数（full outcome と tombstone の合計）
4096 件・serialize 後 4 MiB の上限を検査する。revision 増加の byte 数も含め、競合時は最新 document で再検査する。
上限を超える場合は同じ candidate に安全な GC 段階を適用し、reservation と一緒に commit する。収まらなければ
GC も reservation も保存せず、typed retention backpressure（IPC `resource_exhausted`）で拒否する。
拒否された新規 record・resume source の変更・process-local reservation も戻すため、当該 reservation による
allocator / shard の書込や PTY spawn は起こらず、拒否された起動が capacity や resume source を占有し続けない。
起動前に行う既存 Terminal final の GC は独立した処理であり、その保存は admission の拒否で戻さない。
IPC の producer operation に対する既存の idempotency 契約は変えず、記録済みの refusal の再送は同じ結果を返す。

既存 operation の exact replay、finalization、exit と partial-write retry は新規 admission ではなく、上限下でも
進行できる。digest と完全な resource identity の fence は同じまま適用する。minimum replay window 内の final、
live / ambiguous outcome、expiry horizon 内の tombstone を上限回復だけのために捨てない。

### legacy record の adoption

`terminals.json` / `agents.json` の record を shard へ移せるのは、完全な owner generation を名指し、producer
operation を持ち、child identity が OS 検証可能な場合だけである。それ以外は `ownership_unknown` として shard に
残し、live として数えず、spawn・kill・capacity release を行わない。別 generation を名指す record と重複 record は
shard に入れない。旧 active が real child identity と sharded store の capability を advertise しない場合、planned
rollover は seamless 継続を偽らず、refuse または明示的な cold transition を要求する。

migration は legacy store を持つ最初の起動で 1 度だけ走り、record が名指す generation ごとに shard を作る。
legacy store は旧 build が書いた bytes と file mode のまま読み、shard と allocator には現在の private mode で
書き直す。書き込み順序と各 crash 境界の収束先は次のとおりで、どの境界でも child を spawn / kill しない。

```text
M1  shard CAS（legacy generation ごと）   adopt した document を、shard が無いときだけ作る
M2  allocator CAS                        live として adopt した record の capacity claim
M3  marker + legacy store の退役          一方向の段
```

| crash 境界 | durable state | 次の pass |
|---|---|---|
| M1 より前 | legacy store だけ | 同じ bytes から決定的に adopt する |
| M1..M2 | 一部の shard が adopt 済み | 既にある shard は skip し、残りを adopt する |
| M2..M3 | shard と claim | 両段が idempotent なので再実行する |
| M3 の後 | shard だけ | legacy store は退役済みで、二度と adopt しない |

M3 は marker（`runtime-migration.json`）を durable にした後に legacy store を `*.migrated` へ rename する。
したがって migration は **不可逆** である。旧 build を後から起動しても legacy store が無いため runtime state を
持たない cold start になり、marker がその理由の durable な証拠になる。移行後に legacy store が再び現れた場合
（旧 build が書いた場合）も、同じ fail-closed な規則で adopt するだけで、live record を捏造しない。

producer operation を持たない legacy record は placeholder id を共有するため、allocator の ledger には入れない。
これらは `ownership_unknown` であり、admission も replay もされない。

### 他の shared writer

shard を分けても、draining process が触り得る他の whole-snapshot document に lost update が移るなら意味が無い。
対象は次のとおりで、append-only writer と current state を lock 後に読む schema-stable reducer は cross-process lock で
足りるため fence を要さない。

| shared writer | write mode | draining owner |
|---|---|---|
| `pr-inventory.json` | whole snapshot | 書かない。document へ到達する前に fence が拒否し、active generation の refresh が自分の session を再計算する |
| `sessions.json` | whole snapshot | 拒否（lifecycle admission は既に閉じている） |
| `dispatch.json` | cross-process lock 下の reducer（handoff 間で schema 不変） | 許可 |
| `dispatch-workspaces.json` | whole snapshot | 書かない。ownership 発行と prompt queue は active の control / spawn 経路だけが更新する |
| `inbox/*.jsonl` | append only（cross-process lock） | 許可 |

standby と retired はいずれの document も書かない。read はどの role にも開いている。観測は lost update を
起こさないため、cache の hydrate は fence の対象外である。

`pr-inventory.json` の single writer は port の decorator として実装する。active generation だけが `save` を
document へ通し、それ以外の role は typed refusal になるため、in-process cache（[durable snapshot の cache](#durable-snapshot-の-cache)）
の write-through が二人目の writer になることはない。

### 生きていない generation の shard 回収

owner が居なくなった generation の shard は、その owner 自身では回収できない。active generation は、
in-flight command 0・publish 済み event がすべて consume 済み・capacity claim 0 のうえで、その shard の record を
**誰も retain していない**ときだけ document 全体を削除する。retain の判定は active generation の in-memory truth
（[final retention と aggregate GC](#final-retention-と-aggregate-gc) が collect した後の record 集合）であり、
history が残っている間は shard も残る。

foreign shard は successor が書き換えない。retired owner の shard に `Running` / `OwnershipUnknown` が残っていても、
recorded process identity が OS 観測で definitely gone と証明できた terminal だけは、回収判定用の read-only view で
`Exited` として扱い、その terminal 宛ての in-flight command も drained とみなす。identity が不明、PID だけ一致、または
生存を否定できない場合は fail closed のままである。この補正だけで shard は消さず、allocator claim 0、outbox consume 済み、
retained terminal 0 という他の条件もすべて成立した場合に限って回収する。

## generation と orphan safety

generation coordinator は一つの daemon process 内で Agent admission、terminal control/exit、completion outcome を
current generation に fence する。planned restart では active と standby の 2 process が一時的に共存し、standby は
workspace / data-directory の単一 owner lock を取らず、自分の private endpoint と registry entry だけを持つ。
handoff 後の authority は [cross-process generation authority](#cross-process-generation-authority) が決め、
request ごとの effect は [admission fence](#admission-fence) が決める。

shipping `serve` の Agent / generic Terminal store は owner generation ごとの shard と global allocator を使う。
old generation は `draining` へ移ったあと control / spawn を失い、自分が既に所有する terminal IO と exit publish だけを
継続する。new active の spawn と old owner の exit は別 shard + allocator CAS なので同時に実行しても lost update せず、
同じglobal allocatorで競合したCASはbounded retryで再適用され、old exit の capacity release は event revision により
1 度だけ apply される。draining process は
[generation collection](#generation-collection) の 4 条件と lease 0 を確認して自主終了する。

daemon owner process の exact identity と fenced SIGTERM は lifecycle record に実装されている。そのため PID reuse や
legacy record を daemon owner と推測しない。

process-local generation record の `expected_build` / `build_verified` は既存 snapshot との互換性のために保持する。
cross-process の standby 登録、artifact 検証、rollover、crash recovery と回収は durable authority registry が所有する。
artifact の照合条件と activation の順序は [standby readiness](#standby-readiness) を正本とし、
process-local coordinator に別の lifecycle 判定を持たせない。

current generation の exact fence は stale request の誤適用を防ぎ、owner generation routing は planned restart 中の
旧 PTY を draining endpoint へ送り続ける。回収待ちの draining が generation slot を占有している間の次の restart は
typed `draining collection pending` で拒否し、slot を空けるために live PTY を落とさない。shipping binary・2 daemon
process・実 PTY を通す契約の正本は本節で、最終回帰は
[`tests/agent_ipc_e2e.rs`](../tests/agent_ipc_e2e.rs) が固定する。

spawn reservation は process spawn より先に保存する。crash 後に process identity を証明できない terminal は
`identity_unknown` として扱い、replacement spawn、input、kill を自動で行わない。PID の生存だけでは ownership
を証明しない。daemon crash をまたぐ PTY master FD の継続はこの契約に含めず、
[PTY broker／FD handoff の調査](proposals/07-pty-crash-continuation.md) に分離する。PTY を継続しないまま
crash / cold restart 後の作業面を取り戻す設計も、同じくこの契約の外側として
[restart / crash 後の作業状態の復帰](proposals/16-restart-state-restoration.md) に分離する。
