# 9. 環境変数設定

> [ドキュメント目次](README.md) ｜ ← 前へ [8. coverage exclusion inventory](08-coverage.md) ｜ 次へ → [10. session role](10-session-roles.md)

usagi が起動する Agent / terminal の子プロセスへ注入する環境変数の設定。**本書が env 設定の正本**である
（保存場所・スコープの合成・secret の解決・注入のタイミング）。編集 UI の操作は
[3. TUI#env editor](03-tui.md#env-editor)、クレート責務は [2. アーキテクチャ](02-architecture.md) を参照する。

## 目次

- [スコープと保存場所](#スコープと保存場所)
- [binding の書式と検証](#binding-の書式と検証)
- [実効環境の合成](#実効環境の合成)
- [secret の解決](#secret-の解決)
- [注入のタイミングと優先順位](#注入のタイミングと優先順位)
- [TUI 表示が参照する環境変数](#tui-表示が参照する環境変数)

## スコープと保存場所

env は 2 層で持つ。global は全 workspace が継承し、workspace はそこへ追加・上書きする。

| スコープ | 保存先 | JSON キー | 効く範囲 |
|---|---|---|---|
| global | `<データディレクトリ>/settings.json` | `env` | すべての workspace |
| workspace | `<workspace>/.usagi/settings.json` | `env` | その workspace（root / session の全 pane） |

- データディレクトリの解決は `$USAGI_HOME` → `~/.usagi` で、runtime mode（`dev` / `local`）の
  サブディレクトリを含む。
- どちらも `name → value` の map で、名前順に並ぶ。値は**平文**か**secret reference**のいずれか
  （[binding の書式と検証](#binding-の書式と検証)）。**解決済みの secret は保存しない**。
- settings file は Config の設定と共有する。[通常の Config 保存](03-tui.md#settings-scope-と-workspace-entry)では global / workspace の
  どちらの `env` も保持し、継承した変数を workspace ファイルへコピーしない。

## binding の書式と検証

editor は 1 行 1 binding の `NAME=value` を受け取り、保存時に次の検証を通ったものだけを永続化する。
保存されたものが、そのまま注入される候補になる。

| 項目 | 規則 |
|---|---|
| 名前 | 先頭は英字または `_`、以降は英数字または `_`（移植可能な識別子）。それ以外は保存できない |
| 値 | 前後の空白を除去する。空値や NUL を含む値は保存できない。変数を削除するときは行ごと取り除く |
| secret 参照 | `op://` で始まり、続くパスが空でない値。それ以外は平文として扱う |
| 重複 | 同名は後の行が勝ち、map は名前順に正規化される |

保存済みの binding に改行や端末の制御文字を含む値、前後に空白がある値などがあると、
`NAME=value` 形式で保存し直すだけで内容が変わる。この場合は対象スコープの変数名や値を表示せず、
対応する [`settings.json`](#スコープと保存場所) を直接編集するよう案内する。

### workspace が bind できない変数

次の名前は workspace binding から拒否する。前後の空白を除いた名前で判定し、launch admission で secret 解決より前に拒否する。
global binding は利用者が管理する trusted baseline として扱い、この拒否対象には含めない。
起動時に `Workspace Config > Env: remove reserved variables: CARGO_TARGET_DIR, GH_TOKEN` のように表示されたら、
Workspace Config の `Env` から該当する変数の行を削除して保存し、再度起動する。
一覧が画面に収まらない場合は、エラーログ（`<データディレクトリ>/logs/error-YYYY-MM-DD.log`）で全件を確認できる。

前後の空白を除いた変数名が不正な形式の場合や 128 バイトを超える場合は、名前の代わりに `<env entry N>` と表示する。
N は workspace の `settings.json` にある `env` の全キーを名前順に並べたときの位置を 1 から数えたものである。

たとえば `GH_TOKEN` は global と同じ値でも workspace にあると拒否される。global に設定済みなら、その設定を継承できる。

| 変数 | 拒否する理由 |
|---|---|
| `PATH` / `TMPDIR` / `HOME` / `XDG_*` / `USAGI_*`（`USAGI_CLAUDE_SANDBOX_PASSTHROUGH`・`USAGI_TRUST_ROOT`・`USAGI_HOME` など全 prefix） | Agent launcher と daemon が使う filesystem・IPC・sandbox の境界そのものを差し替えられる。private directory の検査境界は [daemon](05-daemon.md#private-directory-の検査起点) を参照 |
| `ANTHROPIC_*` / `CLAUDE_*` / `OPENAI_*` / `CODEX_*` / `GEMINI_*` / `GOOGLE_GEMINI_BASE_URL` / `GOOGLE_API_KEY` / `GH_*` / `GITHUB_*` / `OP_*`（`OP_SERVICE_ACCOUNT_TOKEN` を除く） | managed launch の宛先・アカウント・model・CLI 認証設定を差し替えられる。`.usagi/settings.json` は repository に入るため、checkout 側が session の prompt・file 内容・credential を別の server へ送れてしまう |
| `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`（小文字含む） / `SSL_CERT_FILE` / `SSL_CERT_DIR` / `NODE_EXTRA_CA_CERTS` / `REQUESTS_CA_BUNDLE` / `CURL_CA_BUNDLE` | TLS 検証や通信経路を差し替えて API トラフィックを中継・傍受できてしまう |
| `GIT_*` / `LD_*` / `DYLD_*` / `BASH_FUNC_*` / `ZDOTDIR` / `BASH_ENV` / `ENV` / `SHELL` / `PROMPT_COMMAND` / `CDPATH` / `IFS` / `GLOBIGNORE` / `PAGER` / `MANPAGER` / `LESSOPEN` / `LESSCLOSE` / `BROWSER` / `EDITOR` / `VISUAL` / `CC` / `CXX` / `MAKEFLAGS` / `GOFLAGS` / `NODE_OPTIONS` / `NODE_PATH` / `PYTHONPATH` / `PYTHONSTARTUP` / `PYTHONHOME` / `RUBYOPT` / `RUBYLIB` / `PERL5OPT` / `PERL5LIB` / `JAVA_TOOL_OPTIONS` / `CARGO_*` / `RUSTC_*` / `NPM_CONFIG_*`（大文字・小文字区別なし） | 動的リンカ、シェル初期化、pager/editor/browser、コンパイラ/ビルドツール、git 実行境界、言語ランタイムの起動時フックを差し替えて任意コードを実行できてしまう |

binding と secret reference の resource 上限は domain の env policy が正本であり、global / workspace の各保存文書と
合成後の launch admission が同じ検証を使う。

| 対象 | 上限 | 超過時 |
|---|---:|---|
| 1 scope または合成後の binding | 128 | 保存・load または launch admission を拒否 |
| 1 scope または合成後の secret reference | 32 | 保存・load または launch admission を拒否 |
| 1 launch で同時実行する `op read` | 4 | 残りを bounded queue で待機 |
| daemon が保持する解決済み secret | 256 | 最も長く使われていないものから 1 件ずつ evict |

上限超過を launch admission で検出した場合は secret resolver と PTY child を一つも spawn せず、安全な validation / provision
error を返す。global と workspace がそれぞれ保存上限内でも、合成後に上限を超える組み合わせは同じように拒否する。

## 実効環境の合成

実効 binding は global に workspace を重ねた結果で、同名は workspace が勝つ。

```
global settings.json   env: { GH_TOKEN: op://…, RUST_LOG: info }
                              │              │
workspace settings.json  env: {              RUST_LOG: debug, PROJECT: usagi }
                              ▼              ▼
実効 binding            { GH_TOKEN: op://…, RUST_LOG: debug, PROJECT: usagi }
```

Overview の workspace editor も Config / Closeup と同じ textarea を使い、scope の誤編集を避けるため
workspace binding だけを表示する（[3. TUI#env editor](03-tui.md#env-editor)）。

global binding は Welcome の Config にある `Env  [ N variables ]` から編集できる。
Overview の `env global` も同じ global settings を編集する。workspace binding は Workspace Config の同じ行、Overview、
Closeup の `env` から編集する。
Config、Overview、Closeup は editor を開く直前に対象 scope の最新値を複数行 textarea へ読み、対象 scope の `env` だけを全置換保存する。
Workspace Config、Overview の workspace editor、Closeup は global binding を表示・変更しない。
Overview と Closeup で workspace の変数を保存するときは、書き込み前に継承元の global 設定を読み取る。
読み取りに失敗すると workspace の設定を変更せずに下書きを保持する。保存成功時は書き込んだ値をそのまま返す。

## secret の解決

平文の値は解決を要さずそのまま注入する。`op://` の値だけを 1Password CLI（`op read --no-newline`）で
解決する。

- 解決は Agent / Terminal の owner lock を取る前に行う。起動要求ごとに一時スナップショットを作り、
  provision は同じ thread・workspace の値だけを読み、要求の終了時にスナップショットを外す。
  未準備の provision は外部コマンドを実行せず拒否する。値を durable record や IPC へ渡さない。
- Terminal の既知の起動 operation は owner が再送・競合を判定し、新しい secret 解決を行わない。
  新規起動は geometry・PTY 同時実行上限・trusted profile の検証を準備前に通し、起動の admission でも再確認する。
- secret cache の lock は memory の参照・更新中だけ保持する。同じ credential・scope・参照の並行要求は
  1 件の進行中 read を共有し、別参照や secret を使わない起動をその read の待ちに巻き込まない。
- 解決は最大 4 worker の bounded queue で行う（1 参照 = 1 subprocess）。1 件あたり 30 秒の deadline を持つ。
  binding の結果は完了順でなく名前順へ戻して merge する。
- `op` の stdout / stderr は stream ごとに最大 64 KiB だけ保持する。実行中は上限後も nonblocking pipe を drain して
  child を backpressure で停止させず、どちらかが上限を超えた binding は raw output を返さない安全な failure として落とす。
- `op` は child handle の owner が新しい process group に入れて起動する。deadline 時はその owned group へ graceful
  terminate を送り、2 秒の bounded wait 後も残る場合は kill して exact child を reap する。EOF を得られない capture も
  bounded cleanup 後に cancel して両 reader を join し、`setsid` した descendant の pipe 保持で無期限に待たない。
  未完の出力は secret value として返さず failure にする。main child が正常終了しても、残った owned descendant への
  terminate / kill で初めて閉じた pipe は完全な出力の証拠にしない。任意 PID や owner が証明できない process は signal 対象にしない。
- 正常終了、非 zero、output 超過、deadline、reader failure のいずれでも stdout / stderr の両 reader を join してから
  結果を返す。片方の reader が panic または read error になっても、もう片方を detach しない。
- `op` の認証は CLI 側の通常の仕組みに従う。`op signin` セッションに加え、env editor で平文の
  `OP_SERVICE_ACCOUNT_TOKEN` を設定できる。global と workspace の両方にある場合は workspace が勝つ。
  daemon はこの値を通常の設定 env から取り除き、自身が所有する `op read` subprocess だけへ渡すため、
  Agent / terminal、durable state、error log には注入しない。
- **解決に失敗した binding は注入せず、その変数だけを落として error ログに記録する**（変数名と参照は
  記録し、解決値は記録しない）。vault がロックされていても pane は開く。
- TUI の pane launch は background の専用 IPC policy でこの bounded queue の完了を待つ。1Password の承認モーダル中も
  通常操作用の短い deadline では pending pane を失敗にせず、描画・入力・quit は待たせない。policy の値は
  [daemon IPC](04-ipc.md#attempt-deadline-と-reconnect-budget)を正本とする。
- 解決した secret は daemon の memory だけにキャッシュする。キーは **credential・scope・参照**の組で、
  scope は binding をどちらが宣言したかで決まる。

  | binding の scope | キャッシュの有効範囲 | 理由 |
  |---|---|---|
  | global | この daemon が持つ全 workspace | daemon は data directory ごとに 1 process で複数 workspace を adopt するため（[5. daemon#tenant registry](05-daemon.md#tenant-registry)）、global に置いた参照は workspace をいくつ開いても 1 回しか読まない |
  | workspace | その workspace だけ | `.usagi/settings.json` は repository に入る。checkout が名指しした参照は、利用者が自分の global binding に与えた承認を流用せず、自分で 1Password の承認を得る |

- credential は `OP_SERVICE_ACCOUNT_TOKEN` の digest をキーにする（token そのものは持たない）。token が
  異なれば別のキーになるので、別の token で解決した値は配らない。token を使わない `op signin` セッションの
  アカウントはこのキーに含まれないため、**サインインするアカウントを変えたら daemon を起動し直す**。
- 参照を編集すればその binding だけ、`OP_SERVICE_ACCOUNT_TOKEN` を**新しい** token に変えれば全参照を
  次の pane 起動で解決し直す。以前使った token に戻した場合は、その token で読んだ値をそのまま再利用する。
  参照を変えずに 1Password 側で secret を rotate した場合はキャッシュから判別できないため、
  daemon の起動し直しで反映する。
- 解決に失敗した参照はキャッシュせず、次の起動で再試行する。上限に達したキャッシュは**最も長く使われて
  いないもの**から 1 件ずつ evict する（全体を捨てると、上限を超える working set では毎回すべて読み直す
  ことになる）。

## 注入のタイミングと優先順位

PTY を所有するのは daemon なので、**daemon が起動時に自分で 2 つの settings ファイルを読み**、解決して
子プロセス環境へ入れる。環境変数の値と secret は IPC の wire field ではない（[4. IPC](04-ipc.md)）。

| 面 | 合成順（後が勝つ） |
|---|---|
| Agent pane | 継承した端末特性 → **設定 env** → adapter の provision → daemon 発行の ephemeral 値 |
| terminal pane | 継承した端末特性（`TERM` / `PATH` など） → **設定 env** |

- 設定 env は端末特性を上書きできるが、daemon が子を daemon 自身へ結び付けるための値（MCP 配線・
  credential）を置き換えることはできない。
- 端末特性は明示的な allowlist だけで、親環境を無差別にコピーしない（`GH_TOKEN` などの secret は child へ
  渡らない）。この allowlist の内容と供給元の優先順は
  [5. daemon#terminal launch environment](05-daemon.md#terminal-launch-environment) が正本である。
- allowlist のうち `USER` だけは継承値ではなく、daemon が起動時に自分の effective UID（`geteuid`）から解決した
  OS ユーザー名を渡す（正本は [5. daemon#`USER` の解決](05-daemon.md#user-の解決)）。設定 env の `USER` は
  この解決値も上書きする。
- AGY の system context は daemon 発行の `USAGI_AGY_SYSTEM_PROMPT` として launch 時だけ注入する。
  設定 env より優先し、値を argv・durable snapshot・workspace 設定ファイルへ保存しない。`PreInvocation` の hidden hook が
  transient system message に変換する。MCP を無効にした起動でも同じ system context を渡す。
- durable な launch snapshot に載るのは**変数名の allowlist だけ**で、値・secret は載らない。
- 反映は**新しく開く pane から**。既に動いている pane は起動時の環境を保ち続ける。

## TUI 表示が参照する環境変数

TUI 本体の配色・テーマ解決は次の環境変数を参照する（子プロセスへは設定 env として注入しない）。

| 変数 | 役割 |
|---|---|
| `NO_COLOR` | 非空の値が設定されているとき、TUI の前景色・背景色 SGR をすべて省略し、太字・下線・反転などの文字装飾だけを保つ（[no-color.org](https://no-color.org/) 準拠） |
| `COLORFGBG` | Theme 設定が `system` のとき末尾の背景色番号を解釈し、`7` または `15`（標準的なライト背景）ならライトパレット、それ以外はダークパレットを選ぶ |
