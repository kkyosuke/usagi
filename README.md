# usagi

セッションのビルド成果物が増える場合は、[session 成果物の自動回収](document/05-daemon.md#session-成果物の自動回収)
を設定すると、セッションを保持したまま保存期間・容量上限で整理できる。
`usagi session cache` で容量を計測し、`usagi session cache --status` で回収候補と結果を確認する。

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="document/assets/usagi-logo.svg">
  <img src="document/assets/usagi-icon.svg" alt="usagi" height="64">
</picture>

**AI エージェントの並列開発を、session・worktree・terminal ごと束ねる TUI / CLI**

[![Test](https://github.com/KKyosuke/usagi/actions/workflows/test.yml/badge.svg)](https://github.com/KKyosuke/usagi/actions/workflows/test.yml)
[![Coverage](https://github.com/KKyosuke/usagi/actions/workflows/coverage.yml/badge.svg)](https://github.com/KKyosuke/usagi/actions/workflows/coverage.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024-orange.svg?logo=rust&logoColor=white)](https://rust-lang.org/)

</div>

`usagi` は、複数の AI エージェントや shell を隔離された Git worktree で動かし、
作業の開始から PR の確認までをひとつの画面で管理するツールです。

## 目次

- [何を解決したいのか](#何を解決したいのか)
- [インストール](#インストール)
- [はじめる](#はじめる)
- [基本概念](#基本概念)
- [ドキュメント](#ドキュメント)
- [開発](#開発)
- [ライセンス](#ライセンス)

## 何を解決したいのか

AI エージェントを並列に使うと、branch、terminal、作業状況、PR が分散しやすくなります。
`usagi` は作業単位を **session** にまとめ、次の問題を解消します。

| 困りごと | `usagi` での扱い |
|---|---|
| 複数の作業が同じ checkout で衝突する | session ごとに独立した worktree を作る |
| 並列作業で同じファイルを変更していないか確認したい | [TUI の `session overview`](document/03-tui.md#overview-と-modal) または [`usagi session overview`](document/04-ipc.md#managed-session-request) で各 session の変更パス数と重複するパスを確認する |
| Agent と terminal が散らばり、状態を追いにくい | workspace をまたいで TUI から一覧・操作する |
| project ごとの session 数をひと目で把握したい | [上部の project tab](document/03-tui.md#project-tab-と-workspace-deck) で件数を確認する |
| 増えた機能や検索対象をまとめて探したい | [統合検索](document/03-tui.md#統合検索)。`Tab` で All / Terminal / Artifact / Current session を切り替える |
| 複数の Agent / Terminal の出力からエラーを探したい | [ターミナル出力の横断検索](document/03-tui.md#ターミナル出力の横断検索) で保持中の出力を検索 |
| session・タブ・操作の場所を探すのに時間がかかる | [横断コマンドパレット](document/03-tui.md#横断コマンドパレット) で検索して開く |
| UI を閉じると長い処理まで止まる | daemon が process を所有し、再接続できる |
| daemon 再起動・クラッシュ後に作業面を戻したい | Overview の `restore` で中断された Agent と shell を一覧から一括復帰でき、各タブでは[最後の画面履歴](document/03-tui.md#interrupted-generic-terminal-と最後の画面履歴)を読み取り専用で確認できる |
| 委譲先や PR までの流れが分断される | session、Agent、差分、PR、note を同じ作業単位で扱う |
| GitHub の PR / Issue からすぐ作業を始めたい | `usagi session create --pr` / `--issue` や TUI の `+ new session`（`pr#番号` / `issue#番号` / GitHub URL）で [PR/Issue 起点のセッション](document/05-daemon.md#session-tree-と-ignore-rules)を作成し、初期メモと PR head を自動で揃える |
| 過去の Memory を探したり管理したりしたい | [Memory 検索](document/03-tui.md#memory-の検索) で検索・閲覧・作成・編集・削除できる。保存上限はメタデータを含めて 320 KiB。[履歴](document/01-overview.md#memory-の履歴と復元) を有効にすると更新・削除前の版を復元できる |
| 仕様書や変更差分など、確認を頼まれたファイルを開きたい | session 行の [Artifacts アイコンと件数](document/03-tui.md#artifacts)から対象を選び、Enter で開く。`artifact` の横断一覧はプロジェクト直下の成果物も表示し、削除後の保管済み成果物も検索できる |

[MCP で Memory を更新](document/07-mcp.md#memory-の保存先と名前)する際は、`My_Note` と `my-note` のような似た名前も区別できるよう、保存済みの `name` をそのまま指定してください。

`Ctrl-O` → `Ctrl-F` で統合検索を開き、`Tab` で検索対象を切り替えられます。
小さい画面でも選択中の結果を優先して表示します。
`Ctrl-O` の次のキーを待つ間は、左下のモード名が `Ctrl-O …` に変わり、操作案内の位置は変わりません。
起動時のうさぎは高さ 13 行の端末でもメニューと一緒に表示されます。小さい画面で長い通知があるときは、うさぎを省いて復旧手順の表示を優先します。

セッション削除時に片付けたいローカルブランチは `usagi-tmp/<セッション名>/<枝名>` で作れます。
セッション内の Agent は追加のローカルブランチをすべてこの名前で作るように指示されます。
たとえば `review` セッションなら `git switch -c usagi-tmp/review/experiment` です。
セッションのブランチも一時ブランチも、`git push -u` しただけでは通常の削除で消えません。
未マージで削除に失敗した場合は、作業元のブランチにマージしてから再試行してください。
管理記録のない作業ツリーの削除を再試行するときは、前回の失敗後に加えた変更も保護します。
[セッション削除の仕様](document/05-daemon.md#session-teardown-worker)

確認用ファイルは Agent が `.work/` から `artifact_publish` で公開します。一覧でファイルを選ぶと、Agent が添えた確認点を読めます。
一覧や本文で `Ctrl-S` を押すと、保存先の入力欄が `~/` から始まります。`Tab` でフォルダ名を補完し、`Enter` で選択ファイルをコピーできます。絶対パスの貼り付けにも対応し、同名のファイルは上書きしません。
`Ctrl-C` で絶対パスをクリップボードにコピーできます。`s` と `c` はそのまま検索に使えます。
Artifacts は本人だけが読める状態で保管し、外部アプリでは閲覧用のコピーを開きます。
Agent は成果物の保存・一覧登録を確認してから、実ファイルへのリンクを報告するよう指示されます。
session 削除の `--force` は、保管に失敗した成果物も破棄します。
詳細は [削除前の成果物保管](document/05-daemon.md#session-artifacts-と削除前の保管) を参照してください。

受信箱の `Since last check` で前回から増えた質問・停止・成果物を確認できます。完了報告で指定されたレポートや PR はその場から開けます。

`Ctrl-O n` で新しい会話を開き、CLI を選んで Director に「認証機能を追加して、検索を高速化し、保存時のバグも直して」のように目的を伝えます。
事前の設定や担当の指定は不要です。Director が目的とリスクに応じて、分担やレビューの要否を判断します。
例えば、認証機能は Manager が実装とレビューを取りまとめ、軽微な修正は Director が Worker に直接任せられます。
「調査だけ」「レビューは別の Agent に」のように進め方も指定できます。
`Ctrl-O b` で [Organization](document/03-tui.md#指示モードdirector-mode) に戻ると、各担当の進捗を確認できます。

専門の担当を追加するには、Overview で `roles workspace`（このプロジェクト）または `roles global`（全プロジェクト）を開き、
[設定例](document/10-session-roles.md#rolestoml-の設定例) を参考に編集して `Ctrl-S` で保存します。

複数の workspace の対応待ちは、右上の黄色い `Action needed` から確認し、質問への回答・停止したタスクへの対応へ進めます。
対象は usagi 内で操作が必要な項目で、GitHub の PR・CI 状態は受信箱に含めません。
一覧は「要対応」と進行状況の `Updates` に分かれ、最初に対応が必要な項目だけを表示します。
選んだ質問の回答画面や該当 session へ進め、状態を未取得の project は「確認中」として区別します。
分類と表示は [workspace 横断の対応待ち](document/03-tui.md#workspace-横断の対応待ち) を参照してください。
TUI を閉じても、稼働中 daemon が判断待ち・CI 失敗・レビュー可能を desktop に通知します。
通知条件と OS の要件は [desktop notifications](document/05-daemon.md#desktop-notifications) を参照してください。

Director と Garden では、対応する CLI の手動中断、利用制限、認証エラーを区別できます。[状態の判定](document/05-daemon.md#agent-phase-の投影)を参照してください。
[ロールごとの思考量](document/10-session-roles.md#ロールごとの思考量)を CLI 別、モデル別に設定できます。未指定なら既定値を使います。
Claude Code は対応版で再開直後から更新したロールを使用します。Antigravity CLI の親子会話の扱いは [Agent の再開](document/05-daemon.md#agent-ownership)を参照してください。
対応する Agent は Claude、Google Antigravity CLI（`agy`）、OpenAI Codex です。通常の shell も同じ画面で利用できます。
AGY と Codex 0.178.0 以降では、[再開先を指定](document/01-overview.md)して `--headless-prompt` で同じ会話に一度だけ追加の作業を依頼できます。
[Config](document/03-tui.md#settings-scope-と-workspace-entry) の通常の保存では、`●` が付いた項目だけを更新します。設定の読み込みに失敗した場合は、ファイルを修復してから Config を開き直してください。
Workspace Config の `Env` で確認・編集できるのは、その workspace に保存した変数だけです。全 workspace 共通の変数は Overview の `env global` で編集できます。
Overview や Closeup では、[環境変数エディタ](document/03-tui.md#env-editor)を閉じてから `Ctrl-O s` でメモを開けます。
[予約済みの環境変数](document/09-env.md#workspace-が-bind-できない変数)が原因で起動できない場合は、エラーに表示された変数を Workspace Config の `Env` から削除して保存してください。
Closeup の `agent -m <cli>` や Director の新規起動では `.usagi/config.toml` で設定した `<cli>:<model>` 指定にも対応し、`Ctrl-O e` でグローバル / workspace 共通の定型プロンプト（スニペット）を管理・挿入できます。
[Memory](document/03-tui.md#memory-の検索) や[スニペット](document/03-tui.md#定型プロンプトprompt-snippets)の編集中に別の画面で更新や削除があった場合は、`Ctrl-N` で下書きを引き継ぎ、未使用の名前（スニペットでは ID）を入力して `Ctrl-S` で保存できます。
[Memory とスニペットの本文](document/03-tui.md#memory-とスニペットの本文入力)に上限を超えるテキストを貼り付けると、下書きを保ったまま上限を表示します。短くして貼り付け直してください。
MCP 委譲の設定は
[runtime/model 選択](document/07-mcp.md#runtimemodel-選択)、CLI による機能差は
[Antigravity CLI の互換範囲](document/02-architecture.md#antigravity-cli-の互換範囲)を参照してください。
macOS では daemon が [ユーザー用の service context](document/05-daemon.md#macos-の-service-context) を使い、
logout 後も端末の OS ユーザー情報・DNS の参照先を保持します。
macOS の「Keychain Not Found」ダイアログを避けるため、画面検証用に Chrome や Chromium を自動起動する Agent には、[一時プロファイルとテスト用キーチェーンを使うよう指示します](document/10-session-roles.md#prompt-合成)。
よく使う session は [Switch モード](document/03-tui.md#home-と-target) でお気に入りに登録でき、表示名も変更できます。
お気に入りは保存中も操作でき、登録・解除の結果は session 一覧のお気に入りマーカーへ反映されます。
Agent 同士は [handoff・message](document/07-mcp.md#同じ-session-の-agent-間通信) でやり取りします。
MCP で作成した session の Agent も、[背景観測](document/03-tui.md#home-frame-loop-と背景観測-lane)でワークスペースを切り替えずに表示へ反映されます。
MCP を接続する Agent には、起動時に人への質問を [user decision](document/10-session-roles.md#tools-fragment) で送り、TUI で回答できるよう指示します。回答すると、質問したチャットに通知が届きます。チャットが停止中なら、同じ会話を再開したときに届きます。
質問は別のワークスペースを表示中でも届き、質問元のワークスペース・session を確認してその場で回答できます。
回答確定後の質問が遅れた一覧更新で再び開かれることはなく、破棄した回答も一覧へ戻りません。
Agent は保留中の質問と未受信の回答を一覧から回収でき、作成時に通信が切れて質問IDを受け取れなかった場合も再取得できます。回答はAgentが明示的に受信確認するまで保持します。依頼元がなくなった回答もTUIの保存済み回答一覧で確認し、人が明示的に破棄できます。取得手順は [User decision](document/07-mcp.md#user-decision) を参照してください。
質問には比較表・テキスト図・推奨案と理由を添えられ、複数選択にも TUI のチェック操作で回答できます。選択件数の指定や、選択肢ごとのメリット・注意点の表示にも対応しています。選択への補足コメントや、送信前の確認画面も利用できます。
選択肢は余白と行の強調で読みやすく表示し、上下キーでコメント・自由入力まで移動できます。長文は現在の表示位置から PgUp/PgDn で読み進められます。画面下部には回答件数と必要な操作を控えめに表示します。詳しい表示と操作は [TUI の仕様](document/03-tui.md#home-と-target) を参照してください。
質問モーダルの本文はドラッグして選択・コピーでき、自由入力や補足コメントへ貼り付けられます。
モーダル下部に範囲コピーの操作案内を表示します。
折り返しや省略表示でも絵文字を途中で分割せず、低い画面でもコピー結果が本文を隠しません。
比較表の列に絵文字が収まらない場合は、見出し付きの項目表示へ切り替えて全文を表示します。
実装範囲と入口面の全体像は [プロジェクト概要](document/01-overview.md) を参照してください。

## インストール

公開 release の installer を利用する方法が最短です。
各版の変更一覧は [GitHub Releases](https://github.com/KKyosuke/usagi/releases) で確認できます。

```bash
curl -fsSL https://raw.githubusercontent.com/KKyosuke/usagi/main/scripts/install.sh | bash
```

```bash
usagi doctor  # CLI の起動オプション、設定、接続実績、再開準備を確認
```

[`USAGI_HOME` に相対パスを指定した場合](document/12-installation.md#更新)、`usagi update` はコマンドを実行したディレクトリを基準に更新先を決めます。
`usagi update` は、実行中 Agent や複数プロジェクトの端末を継続するため daemon の切り替えを保留した場合も binary の更新成功を表示し、切り替えをバックグラウンドで自動再試行します。
更新中の中断は非 0 で終了し、旧版へ戻した後も再更新できます。
切り替えの扱いは [更新](document/12-installation.md#更新) を参照してください。
Agent の停止・本体更新・daemon 切替・同じ会話での再開をまとめて行う場合は `usagi update --restart-agents` を使います。
更新中はダウンロード・検証・切替の進捗バーと Agent の再開件数を表示します。
導入済み binary へ切り替える場合は `usagi daemon restart --restart-agents` を使います。
別のディレクトリから `usagi daemon restart` を実行しても、稼働中の daemon の応答または起動時の記録から元のワークスペースを確認して再起動します。
稼働中の daemon の起動先を確認できない場合は、停止前にエラーを返します。
`usagi daemon start` は接続できることを確認してから成功を表示します。
削除済みのディレクトリからも `usagi daemon status` と `usagi daemon stop` を実行できます。
ロックの競合や再起動用の記録の破損が表示された場合は、[停止・再起動時の確認手順](document/05-daemon.md#停止再起動時の確認手順)を参照してください。
セッションの削除中に daemon を再起動すると、[未完了の削除](document/05-daemon.md#session-teardown-worker)は対象のワークスペースを開いたときに再開します。
同じ会話への再開では、人への確認依頼と回答、委譲元への完了通知も引き継ぎます。
同じ会話での作業再開と再開できない場合の扱いは [daemon の Agent 更新](document/05-daemon.md#daemon-restart-による-agent-integration-更新) を参照してください。
中断タブの再開エラーと再試行の扱いは [TUI の明示 resume](document/03-tui.md#明示-resume-の検証) を参照してください。

対応環境と必要なツール、導入先の指定、ソースからのビルド、更新、shell 補完は
[インストールと更新](document/12-installation.md) を参照してください。

## はじめる

対象の Git リポジトリを開きます。引数を省略すると、現在のディレクトリを開きます。

```bash
usagi open /path/to/project
```

`USAGI_HOME` が相対パスなら、[保存先](document/05-daemon.md#単一-daemon-の-2-段-fence)の基準は `usagi open` を実行したディレクトリです。

TUI が開いたら、次の順に進めます。

1. `+ new session` から作業名と base branch を選ぶ。
2. 作成した session で `agent` または `terminal` を実行する。
3. [File Preview](document/03-tui.md#file-preview)、[Git diff](document/03-tui.md#git-diff) と PR の状態を確認しながら作業する。Git diff は選択先が Git 作業ツリーのルートのときに表示される。

Agent・terminal の出力では、表のセル内で折り返した URL も[クリックしてブラウザで開けます](document/03-tui.md#live-terminal-の出力表示と入力)。
文章中の GitHub PR リンクは[PR 一覧](document/03-tui.md#pr-modal-と-browser-effect)に追加されます。リンクの前後で出力が分かれても、一覧が自動で開くことはありません。
同じ作業の[完了報告](document/07-mcp.md#session-lifecycle-の受理契約)が再送されても、PR 一覧には初回の報告に含まれる URL だけが反映されます。

行末まで文字が埋まっても、カーソルは右端に表示されます。改行やカーソル移動で余分な空行が入らず、上書き位置もずれません。
折り返した行をコピーすると、全角文字の手前やペインを広げたときにできた余白が除かれ、元の語間の空白は残ります。
濁点やアクセントが別々に届いた「ガ」「じ」「é」も、再接続後まで正しく表示・検索・コピーできます。
[端末内のアプリ](document/11-keybindings.md#live-terminal)では、矢印や `Home` / `End` のほか、`Insert` と `F1`〜`F12` も使えます。

ペインを広げると、[画面の保持上限](document/05-daemon.md#terminal-ownership)に合わせて古い出力から履歴が短くなることがあります。
主画面と代替画面を同時に保持できない場合は、主画面に出力を続けます。

session 作成直後の環境構築は、開いた workspace の Overview から `config` を実行して
[`Session setup`](document/03-tui.md#session-setup-editor) を編集するか、`.usagi/config.toml` の
[`[session].setup_commands`](document/05-daemon.md#session-作成後の-setup-command) に直接設定できます。
コマンドの行末に空白を残す場合は、設定ファイルを直接編集してください。

起動時のうさぎと `USAGI` ロゴは Welcome に切り替わっても同じ位置・色のまま表示されます。Welcome は選択中の項目を色と太字で示します。
Config / Quit はメニューの直下、操作ヒントは画面最下部に表示します。
次回からは `usagi` の Welcome で `Enter` を押すと、前回の project タブ構成と選択中の project を開けます。
`o` の Open / add projects では登録済み project・Recent・Directory を切り替え、複数 project の選択や既存ディレクトリの追加ができます。
Clone は `e`、全体の Config は `c` から開きます。

Projects で `Ctrl-X` を押すと、選んだ project の[登録解除の確認](document/03-tui.md#画面と入力)が開きます。
`⚠ Folder missing` の行では `Enter` でも確認できます。確定すると、登録と履歴に加えて usagi の全セッションと Memory を削除します。
元の project と確認できた場合は workspace 設定やメモも削除します。
リポジトリのファイル、ブランチ、worktree は残ります。同じ場所に別の project を置いた場合は、古い登録を解除してから開き直してください。
daemon が使用中の場合は、ほかの project への影響を確認してから `usagi daemon stop` を実行し、登録解除をやり直してください。

CLI だけで利用して Projects に表示されない場合も、対象のルートで [`usagi clean --forget .`](document/01-overview.md#プロジェクトを指定して管理データを削除する) を実行すると削除範囲を確認できます。
表示されたパスとセッション数を確認し、その project の全セッション、Memory、履歴などを削除する場合は `usagi clean --forget . --apply` を実行してください。

サイドバーでは、既定で子 session を親の直下にまとめ、Switch で[表示順を並べ替え](document/03-tui.md#session-sidebar-rows)られます。ワークスペースを開き直しても、その順序を引き継ぎます。
[Session Garden](document/03-tui.md#session-garden) では、[Agent の状態に沿って動くうさぎ](document/03-tui.md#区画とうさぎ)と庭、project ごとの一覧から作業状況を確認できます。うさぎへマウスを重ねると対応する行を強調し、クリックで Agent を開けます。PR のマージ時には短いお祝いを表示します。
広いカラー端末の[湖畔の庭](document/assets/session-garden-night.png)では、朝に小鳥が飛び、昼に雲が流れ、夕暮れに小屋の窓が灯ります。夜には月と、ときどき流れ星も見えます。
うさぎが増えると[小さなドット絵](document/assets/session-garden-small.png)、[文字絵の庭](document/assets/session-garden.gif)の順に切り替わります。入力待ちになっても隣のうさぎと場所を交換しません。
右の一覧に対応する行が見えないときは、うさぎにマウスを重ねると一覧の上端に方向と名前、短い ID が出ます。

削除した中断タブの[表示規則](document/03-tui.md#区画とうさぎ)は、Garden の右一覧・件数と左サイドバーで共通です。
中断 Agent の Closeup でも、Ctrl+C は[終了確認](document/03-tui.md)を通します。
Agent タブと daemon の状態画面では、手動・MCP・daemon の作成元を表示します。
24 時間使われていない Agent は、会話を保持したまま自動で sleep し、あとから同じ会話を再開できます。待ち時間と無効化は Config の `Agent idle sleep` で設定し、止めたくない session は Switch の `k`（`usagi session keep-alive <name>`）で keep-alive 保護できます（[idle Agent の自動 sleep](document/05-daemon.md#idle-agent-の自動-sleep)）。
sleep は Agent の process を止めるため、その Agent が起動した dev server や長い build も一緒に終了します。手動で sleep するには Switch の `s` または Overview の `session sleep <name> | --all` を使い、成果物回収は Overview の `session cache` と Workspace Config の [`Cache cleanup`](document/03-tui.md#cache-cleanup-editor) から操作できます。
回収対象のディレクトリ名にカンマを含む場合は、`.usagi/config.toml` を直接編集してください。
24 時間入出力が無く、画面に開いておらず、prompt に戻っていて、background や suspend 中の job も残っていない Terminal の shell は自動で閉じます（keep-alive 保護中の session を除く）。閉じた shell は再開できません。machine を suspend していた時間は 24 時間に数えません。shell 上で `exec` した process は shell と区別できないため、そうした使い方で出力しない process を長時間動かす場合は keep-alive を有効にするか待ち時間を延ばすか `off` にしてください。待ち時間と無効化は Config の `Terminal idle close` で設定します（[idle Terminal の自動 close](document/05-daemon.md#idle-terminal-の自動-close)）。
同じ session に複数の Agent がある場合は `usagi session agents` で、各 runtime の作成時刻・起動操作・呼び出し元を調べられます。
記録の読み方と過去データの扱いは [Agent の作成元と起動記録](document/05-daemon.md#agent-の作成元と起動記録)を参照してください。
画面の詳細は [TUI](document/03-tui.md)、全キーボード操作は
[キーバインド](document/11-keybindings.md) を参照してください。
スクロールなどのマウス操作で届く制御列が分割されても、[TUI の端末入力](document/03-tui.md)で復元し、座標の数値が文字入力へ混ざるのを防ぎます。

Switch では選択中の session の [メモ](document/03-tui.md#session-memo) が右ペイン上部に表示され、`n` で同じ枠を編集できます。メモは Agent と共有され、長文は画面幅で折り返します。
`Ctrl-S` で保存した内容は、その session の Agent も MCP の `session_note_get` から読めます。
Agent が更新したメモも Switch のプレビューに反映されます。編集中なら、下書きを残したまま保存済みの内容を確認できます。

不要になった孤立資源は `usagi clean --dry-run` で確認できます。Git の表示設定で隠した未追跡ファイルも、
無視対象を除いて作業中の変更として扱います。削除条件と daemon 稼働中の動作は
[孤立資源の削除](document/01-overview.md#孤立資源の削除)を参照してください。
session の削除状況は一覧から確認できます。時間のかかる worktree 撤去や、削除途中の失敗からの再試行は
[session teardown worker](document/05-daemon.md#session-teardown-worker)を参照してください。

起動失敗や daemon の異常終了を調べる際は、[failure log](document/05-daemon.md#failure-logging)を確認してください。

Agent は起動前に CLI の認証状態を確認し、確認失敗の理由を daemon log に記録します。
詳しくは[起動前の認証確認](document/05-daemon.md#agent-cli-の-readiness-preflight)を参照してください。

## 基本概念

| 用語 | 意味 |
|---|---|
| workspace | `usagi` で開く Git リポジトリ |
| session | ひとつの作業と、その worktree・Agent・terminal・差分・PR を束ねる単位 |
| daemon | session と process の状態を所有し、TUI を閉じた後も作業を継続する process |
| Director | 会話ごとの委譲先 session を確認し、root Agent と作業を進める画面。親 session の削除後も所属を保持し、長い組織図はスクロールでき、初期化失敗や削除中の状態も確認できます（[操作方法](document/03-tui.md#指示モードdirector-mode)） |
| [ロール](document/10-session-roles.md#catalog) | Director / Manager / Worker / Reviewer / Planner / Implementer / Tester を必要に応じて使い分けます。`roles.toml` で担当や委譲先を変更できます。 |

Agent は組み込みの MCP server を通じて session の作成・観測・委譲、memory などを扱えます。
完了報告や Agent 間のメッセージが長いと、指定した件数に達する前に[次のページ](document/07-mcp.md#session-lifecycle-の受理契約)に続く場合があります。
`initialize` 応答の [`instructions`](document/07-mcp.md#server-instructions) で接続状態に合わせた使い方・権限境界・詳細ガイドへの導線を返すため、外部の MCP クライアントからもそのまま利用できます。
詳しい操作と authority の境界は [MCP サーバ](document/07-mcp.md) を参照してください。

## ドキュメント

| 知りたいこと | ドキュメント |
|---|---|
| 全体像、CLI command | [プロジェクト概要](document/01-overview.md) |
| 対応環境、インストール、更新、shell 補完 | [インストールと更新](document/12-installation.md) |
| 画面、設定、操作 | [TUI](document/03-tui.md) / [キーバインド](document/11-keybindings.md) |
| session と process の lifecycle | [daemon](document/05-daemon.md) |
| Agent 連携、委譲 | [MCP サーバ](document/07-mcp.md) / [session role](document/10-session-roles.md) |
| 環境変数、secret | [環境変数設定](document/09-env.md) |
| コード構成、依存関係 | [アーキテクチャ](document/02-architecture.md) |
| Agent・セッション別の利用量と推定料金 | [利用量レポート](document/01-overview.md#利用量レポート) |
| branch、commit、PR、品質基準 | [開発規約](document/06-conventions.md) |

すべての仕様文書は [ドキュメント目次](document/README.md) から参照できます。

## 開発

Codex Cloud で開発する場合は、[初期セットアップ](document/13-codex-setup.md) で Rust の導入から環境の保存まで確認できます。

toolchain は `rust-toolchain.toml` に固定されています。環境構築、開発フロー、品質 gate、PR の手順は
[開発規約](document/06-conventions.md) を参照してください。

複数のセッションで開発を進めるときは、次のコマンドが使えます。
いずれも作成時と同じ[セッション名](document/01-overview.md#session-command)を指定できます。

| やりたいこと | コマンドと手順 |
|---|---|
| 先行作業の承認後に次の作業やレビューを依頼する | [`usagi session-workflow`](.agents/session-workflow.md) |
| GitHub Actions の失敗を確認し、担当した Agent に修正を依頼する | [`usagi ci-followup`](.agents/ci-followup.md) |
| ステージ状態と指定した未追跡ファイルを含めて変更を保存し、適用できるか確認してから新しいセッションに復元する | [`usagi session-checkpoint`](.agents/session-checkpoint.md) |

クラウド環境の親ディレクトリの所有権が通常と異なる場合は、
[`USAGI_TRUST_ROOT` で検査の起点を指定](document/05-daemon.md#private-directory-の検査起点)できます。

### ホームページの確認と公開

リポジトリのルートで [`./website/build.sh`](website/build.sh) を実行し、`website/dist/index.html` をブラウザで開きます。
「Session Garden」で朝・昼・夕方・夜の表示例を切り替え、拡大表示や静止画でも選んだ時間帯の景色と時刻が一致することを確認します。
Ruby 3.1 以降と Wrangler CLI があれば、`ruby website/wrangler.rb deploy --dry-run` で公開前の検証もできます。

Cloudflare Workers の設定は [`website/wrangler.yaml`](website/wrangler.yaml) で管理します。
Wrangler は YAML を直接読めないため、[変換スクリプト](website/wrangler.rb) が同じディレクトリに一時的な JSON を生成して渡します。
配信対象は `website/dist/` のみです。

1. Cloudflare で `kyosuke.dev` ゾーンを有効にします。初回は `usagi.kyosuke.dev` に既存の DNS レコードや他の Worker の割り当てがないことを確認してください。Wrangler が確認なしで上書きする場合があります。
2. GitHub の **Settings → Environments → web → Environment secrets** で、アカウント ID を `CLOUDFLARE_ACCOUNT_ID`、下表の権限を持つ API トークンを `CLOUDFLARE_API_TOKEN` として登録します。
3. **Actions → [Deploy website](.github/workflows/deploy-website.yml) → Run workflow** で `main` を選択します。検証に成功すると、公開ジョブだけが `web` 環境を使って `usagi.kyosuke.dev` に公開します。ホームページ関連の PR では、環境やシークレットを使わずにビルドと検証を行います。

| 操作 | API トークンに必要な権限 |
|---|---|
| `usagi-homepage` の新規作成 | 対象アカウントの Workers 製品全体に `Admin` |
| 作成済みの Worker の更新 | 対象アカウントの Workers 製品全体に `Editor` |
| カスタムドメインの初回設定・変更・解除 | 上記に加えて `kyosuke.dev` ゾーンに `Zone → Workers Routes → Write` |

## ライセンス

[MIT](LICENSE)
