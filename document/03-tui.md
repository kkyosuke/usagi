# 3. TUI

> [ドキュメント目次](README.md) ｜ ← 前へ [2. アーキテクチャ](02-architecture.md) ｜ 次へ → [4. daemon IPC](04-ipc.md)

v2 TUI の現在の画面遷移、live pane、および TUI-local resume state の仕様である。daemon
の resource schema や wire protocol は本書では所有せず、[4. daemon IPC](04-ipc.md) と
[5. daemon](05-daemon.md) を境界の正本とする。

## 目次

- [この文書の読み方](#この文書の読み方)
- [画面と入力](#画面と入力)
- [project tab と workspace deck](#project-tab-と-workspace-deck)
- [統合検索](#統合検索)
- [Memory の検索](#memory-の検索)
- [定型プロンプト（Prompt Snippets）](#定型プロンプトprompt-snippets)
- [横断コマンドパレット](#横断コマンドパレット)
- [ターミナル出力の横断検索](#ターミナル出力の横断検索)
- [workspace の離脱と終了](#workspace-の離脱と終了)
- [settings scope と workspace entry](#settings-scope-と-workspace-entry)
- [workspace の選択と daemon](#workspace-の選択と-daemon)
- [Production screen graph harness](#production-screen-graph-harness)
- [Home と target](#home-と-target)
  - [Switch の右ペインは cursor の preview](#switch-の右ペインは-cursor-の-preview)
- [workspace terminal drawer](#workspace-terminal-drawer)
- [指示モード（Director mode）](#指示モードdirector-mode)
- [Home frame loop と背景観測 lane](#home-frame-loop-と背景観測-lane)
- [frame 予算](#frame-予算)
- [Session sidebar rows](#session-sidebar-rows)
- [Session memo](#session-memo)
- [Overview と modal](#overview-と-modal)
- [session garden](#session-garden)
  - [Garden Action Center](#garden-action-center)
  - [responsive layout](#responsive-layout)
  - [右の session 一覧](#右の-session-一覧)
- [PR modal と browser effect](#pr-modal-と-browser-effect)
- [Sidebar mascot](#sidebar-mascot)
  - [daemon health indicator](#daemon-health-indicator)
  - [session 状態別件数](#session-状態別件数)
  - [Agent concurrency](#agent-concurrency)
- [Closeup pane](#closeup-pane)
- [Closeup の agent CLI 選択](#closeup-の-agent-cli-選択)
- [Closeup 入力の拒否表示](#closeup-入力の拒否表示)
- [Closeup Agent の手動確認](#closeup-agent-の手動確認)
- [workspace open 時の pane 復元](#workspace-open-時の-pane-復元)
- [resume data compatibility](#resume-data-compatibility)
- [exited terminal の completed entry](#exited-terminal-の-completed-entry)
- [interrupted Agent の tab 投影と選択時 resume](#interrupted-agent-の-tab-投影と選択時-resume)
- [feedback と終了](#feedback-と終了)

## この文書の読み方

前半は Welcome から Home までの画面遷移、workspace deck、入力所有を扱う。Home を変更するときは target と drawer、
frame loop、sidebar / modal の順に確認し、session の個別 pane を変更するときは Closeup 以降を読む。後半の resume と
feedback は TUI-local な投影だけを所有し、resource identity と wire は [4. daemon IPC](04-ipc.md)、session / Agent の
lifecycle は [5. daemon](05-daemon.md) を参照する。全画面を横断したキーボード操作と割り振り規則は
[11. キーバインド](11-keybindings.md)を正本とする。

## 画面と入力

Welcome はマスコットと Success の太字のロゴ、`Open last projects`、`Open / add projects`、
`Clone repository` をまとめる。Open・New・Config はマスコットの位置を端末の高さで固定する。Config / Quit はメニューの直下、
操作ヒントだけを最下行に表示する。高さ 20 行未満では項目間の余白を省く。Welcome は高さ 13 行以上で起動時のマスコットを同じ位置に保つ。13 行未満のとき、または 13〜19 行で折り返した通知が収まらないときはマスコットを省く。
前回の作業があれば再開を初期選択にし、project 名を薄く 1 行で添える。件数・active project の補足行、
Recent のカード、番号ショートカットは置かない。履歴がなければ Open を選ぶ。
Config / Quit も上下移動に加え `←`/`h`・`→`/`l` の横移動で選択できる。各項目は角括弧で囲まず、選択中の項目には先頭に `›` マーカーと accent 色の太字を付け（`NO_COLOR` 環境でも選択位置を判別できる）、
通常ラベルは白（ライトテーマでは高コントラスト色）、ショートカットは常に dim で表示する。選択が変わってもラベル・ショートカットの位置を保つ。

Open / add projects は `Tab` で Projects / Recent / Directory を切り替える。Projects は最終利用時刻の降順、
同時刻は名前の大文字・小文字を区別しない順に登録済み workspace を表示する。常時表示する Filter 欄は入力に合わせて
絞り込み、↑↓ で選択する。`Space` で複数選択し、`Enter` で開く。mark がなければ選択中の 1 件を開く。
Recent は単体 workspace と保存済み Unite deck の履歴を検索して開く。Directory は既存ディレクトリを入力し、
共通の open 経路で canonicalize・登録して開く。入力エラーは画面上に表示し、入力を保持する。
project を離れて Welcome に戻ると保存済み履歴を読み直すため、同じ起動中に追加した project やグループも Recent に現れる。
Projects の `Ctrl-X` は選択中の登録を 1 件だけ解除する確認を開く。ほかの行のマークは削除対象に含めない。
ディレクトリの消失を確認できた登録は Projects に残し、タブ列に警告アイコンと件数、行には `⚠ Folder missing` を表示する。
該当行での `Enter` はその 1 件、フィルタが空のときの `C` は一覧内でフォルダが消失した全登録の削除確認を開く。
どの確認も初期選択はキャンセルで、`Esc` または `n` で中止できる。欠損を理由に削除する場合は確定時に消失を再確認する。
フォルダを元に戻せば次の読み込みで通常の行に戻る。Recent・Home の `+ Open`・再開候補には既存のメンバーを順序通り表示する。

登録解除を確定すると、対象の usagi セッション、復帰情報、Memory、通知などの管理データを削除し、
Unite と前回のタブ履歴から該当パスを取り除く。残ったメンバーと順序が同じ Unite 履歴は、最終利用時刻が新しい方にまとめる。
元のディレクトリと確認できた場合は、現在の実行モードの workspace 設定、メモ、セッションの表示順・お気に入りも削除する。
リポジトリのファイル、ブランチ、worktree、共有設定は残す。フォルダの消失や置き換え、古い登録などで元のディレクトリを確認できない場合は、
その場所のファイルに触れない。パスが同じでも別のプロジェクトへの置き換えを検知した場合は、以前のセッションを開かず、
Open の `Ctrl-X` で古い登録を解除するよう案内する。解除後に開くと新規登録になる。

daemon が使用中の場合は登録を残して画面に通知する。ほかの project への影響を確認して `usagi daemon stop` を実行し、
再度登録解除を確定する。削除途中の失敗でも登録を残し、同じ操作で再試行できる。
ほかの画面で同じパスを登録し直した場合は、古い確認から新しい登録を削除できない。古いタブ構成から履歴の書き戻しも行わない。

New と Config はそれぞれの backend port を通じて作成・保存し、失敗時は入力中の draft を保持する。

前回の作業は user-data scope の `last-projects.json` に project の順序と active path を versioned/atomic に保存する。
タブに相対パスや重複したパスがある場合や、active path がタブに含まれない場合は、保存済みの履歴を上書きしない。
Recent の timestamp とは独立し、再開で同じタブ順と active project を復元する。登録解除された member は復元対象から除き、
active が除かれた場合は残った先頭へ戻す。保存のない既存環境は最新の Recent を最初の再開候補にする。
再開は project を開く操作であり、停止中の Agent の自動起動は行わない。

New は Clone（リポジトリを新しいディレクトリへ clone）と Existing（既存ディレクトリを登録）の
2 モードを持ち、`←→` でモードを切り替え、`↑↓`/Tab でフィールドを移動する。必須項目が揃った状態で
`Enter` を押すと作成を実行する。必須項目が欠けているときの `Enter` は、最初に不足しているフィールドの
安全なメッセージを notice に出して同画面に留まり、入力は保持する。
Location / Path 上の Tab は `WorkspaceLoader` port が列挙した直下の directory 名だけを受け取り、view の純粋な
状態操作で prefix filtering・sort・候補巡回を行う。filesystem 列挙は合成ルートが所有する。

`Enter` は作成の副作用（ディレクトリ作成・`git clone`・registry への登録）に進む前に事前検証し、
弾いた場合は何も作らないまま同画面に留まって draft を保持する。したがって入力を直してそのまま再実行できる。
事前検証する条件は次のとおりで、いずれも安全で具体的な 1 行メッセージを notice に出す。

- **入力された workspace がすでに存在する**: 既に登録済みの path、または Clone の宛先ディレクトリが
  既に存在する場合は、作成へ進まずエラーを表示する（同一性は path の完全一致で判定する）。
- **不正なパス**: Clone の directory 名にパス区切り（`/` `\`）や `.` / `..` が含まれる、Existing の
  path が存在しない・ディレクトリでない場合はエラーにする。
- 前後の空白は判定前に trim する。判定は正規化せず完全一致で行うため決定的で、Unicode を含む名前も
  不当に弾かない。

作成は token と検証済み request identity を持つ effect として、entry loop の外にある単一 worker へ dispatch する。
実行中も entry loop は tick・描画・入力・resize を処理し、New は spinner を更新する。同時に実行する作成は 1 件で、
実行中の編集と `Enter` は無視する。completion は token と request の両方が pending operation と一致するときだけ採用し、
stale / duplicate completion が別の draft や workspace を開くことはない。

作成が成功すると、その workspace を Open / Recent と同じ snapshot/composition 経路で 1 回だけ Home へ遷移する。
作成が失敗すると、入力中の draft を保ったまま安全な notice を出して同画面に留まり、そのまま修正・再実行できる。
実行中の `Esc` は操作の画面上の待機を cancel して Welcome へ戻り、completion は workspace を開かず破棄する。
worker 内の `git clone` 自体は強制終了しないため、処理が完了するまで新しい作成は開始しない。失敗・cancel のどちらでも
既存 directory は削除せず、clone が途中まで作った destination も自動削除しない。`Ctrl+C` / `Ctrl+Q` は TUI を終了する。

Welcome の Config は、`Global` 見出しに全体へ適用する Theme・Icons・Modal mode・Terminal PTYs・Agent idle sleep・Terminal idle close・PR auto-open・Environment、`Workspace init` 見出しに
新規 workspace の初期値となる Agent・Memory を表示する。開いている workspace の Overview で `config` を
実行した場合は、Home 上の overlay modal に Agent・Environment・Base branch・Session setup・Cache cleanup・Memory を表示し、scope 表示は行わない。overlay の背景は project tab bar を含む通常の workspace frame と同じ行配置を保つ。どちらも
`↑↓` で行を、`←→` で値を切り替える。
未保存の値には `●` が付く。Theme 設定（`system` / `dark` / `light`）はダーク／ライトパレットを切り替え、`system` は `COLORFGBG`、`NO_COLOR` は無彩色装飾へ従う（[09-env.md](09-env.md#tui-表示が参照する環境変数)）。また高さ 24 行未満の短い端末では Config や各 overlay modal がリスト・テキスト領域を縮退させ、`[ Save ]` ボタン・エラー・フッタヒントを画面内に保つ。

dirty な Save 行で `Enter` を押すと保存フローが始まり、実際の settings / Environment / Session setup / Cache cleanup の永続化を背景 worker へ渡す。
描画スレッドはその完了を待つ間も spinner と **`Saving settings…` / `Saving environment…` / `Saving session setup…` / `Saving cache cleanup…`** を更新する。
保存が成功すると Save button が **`saved`** 表示へ変わり、
短い確認表示ののち、ユーザー操作なしで呼び出し元へ自動的に戻る。Welcome の Config は Welcome へ戻る。
Overview の Config は、その workspace を settings port に束縛し、live pane と session を背景に維持したまま Home へ戻る。
保存が失敗した場合は
自動で戻らず Config に留まり、`Save failed: …` の notice を出す。draft は dirty のまま保たれるため、
その場で確認・修正して再試行できる。
保存中の入力は worker を再投入せず消費するため、保存の再押下（連打）で二重に走ることはない。保存開始前の `Esc` は
呼び出し元へ戻る。Welcome または `usagi config` から開いた全画面 Config では `Ctrl+C` / `Ctrl+Q` で終了する。
Workspace 上の overlay modal では両キーを消費して Config に留まり、背面の Home へ終了操作を伝播しない。

フォーカス中で編集可能な 1 行入力は共通の block cursor を使う。挿入位置の grapheme cluster（見た目上の1文字）を
入力値と同じ意味色の reverse-video で示し、空欄または行末では反転した空白 1 セルを示す。
この表示は文字を横へ押し出さず、全角文字や結合文字も 1 grapheme cluster 単位で扱う。非フォーカス値、読み取り専用値、
候補・選択行の強調はそれぞれの既存表示を維持する。

編集可能な 1 行入力（New フォーム・Open の Filter・Overview / Closeup palette など、共通入力
widget を使う各欄）は、キャレット移動・範囲選択を一貫して扱う。`←`/`→` で 1 文字ずつ、`Home` で
行頭・`End` で行末へキャレットを移す。テキスト入力にフォーカスがある間は emacs の `Ctrl-A` が行頭・
`Ctrl-E` が行末で、`Ctrl-E` は `End` と等価である。`Shift`+`←`/`→` はキャレットから 1 文字ずつ選択を
広げ、`Shift`+`Home`/`End` は行頭 / 行末まで一括選択する。選択中に文字を打つとその文字へ置換し、
`Backspace`/`Delete` は選択範囲をまとめて消してキャレットを削除位置へ置く。`Shift` を伴わない移動
（`←`/`→`/`Home`/`End`）と `Esc` は選択を解除する。選択・置換・削除はいずれも grapheme cluster 境界に乗り、
CJK / 全角を含んでもハイライト幅が見た目とずれない。

`Ctrl-A` / `Home` は文脈依存である。上記のとおり編集可能入力にフォーカスがある間はキャレットを行頭へ
移すが、フォーカスの無い Home の navigation（Switch）では従来どおり `+ new session` を開く（[Home
management input](#home-と-target) 参照）。この境界は「テキスト入力にフォーカスがあるか」で切り分け、
両者の意味が衝突しない。

## project tab と workspace deck

Home の最上段には project tab bar を常時 1 行表示する。deck が 1 件でも `+ Open` を表示し、active tab の既存 Home だけを
その下へ全面表示する。通常の sidebar は複数 workspace の session を混ぜないが、全幅の
[Session Garden](#session-garden) は開いている全 project の session をまとめる。tab は deck の安定した順序で
1 から採番し、active は accent + bold、inactive は dim で描く。狭幅では active を必ず残す contiguous window へ縮め、隠れた件数を
`… +N` として示す。描画と click hit-test は同じ canonical path 付き projection を使う。`+ Open` は左右 1 cell の padding を
含む inline button で、`+`、label、左右の padding のどこを押しても同じ Add workspace overlay を開く。

各 tab は `1 usagi (3)` のように名前の後ろへ session 件数を表示し、0 件も `(0)` と示す。
件数は project に保持する session 一覧の全件で、root scope や Agent / terminal の数を含めず、lifecycle では絞らない。
active project は一覧更新に追従し、inactive project は最後に取得した一覧の件数を保持して再選択時に更新する。
件数部分も同じ project のクリック領域に含め、狭幅では tab 全体と一緒に省略する。

| 入力 | 動作 |
|---|---|
| OpenWorkspace / `+ Open` click | Add workspace overlay。登録済み workspace を filter し、`Space` で複数選択、`Enter` で末尾へ追加する（mark がなければカーソル行の未オープン候補を追加する）。`Tab` で Directory 入力へ切り替えると、未登録の既存ディレクトリを同じ open 経路で canonicalize・登録・追加する。表示中の open workspace は `Ctrl-X` で閉じる |
| ActivateWorkspace / tab click | 1〜9 番目またはクリックした project tab を active にする |
| OpenWorkspaceSwitcher | 全 project / session の fuzzy finder。名前の部分一致または文字順一致で絞り、`↑↓` / `Enter` で project または session を開く。フィルタが空のときは数字 1〜9 で対応する project へ直接切り替える |
| finder の `Ctrl-X` | 選択 project tab を deck から detach する。session row では何も変更せず、workspace 登録、session、daemon terminal は削除・終了しない |

直接の `Ctrl+1` … `Ctrl+9` / `Ctrl++` は標準 binding にしない。legacy terminal では Control と数字・記号を一意に報告できないため、
live PTY と management surface の両方で解決できる 1 秒の `Ctrl-O` leader を使う。leader がない plain digit / `+` は従来どおり live PTY へ
1 回だけ渡す。project shortcut は Switch、Closeup、Director、project overlay より先に process shell が消費する。

Add workspace overlay を表示している間は、global `workspaces.json` を frame thread の外で 250ms 間隔に再取得する。別の
usagi が `usagi open`、Welcome の New、または別の `+ Open` から登録した workspace は、現在の filter・選択・Directory
入力を維持したまま候補へ反映する。overlay が閉じている間はこの再取得を行わず、Home の frame budget にファイル IO を置かない。

Add は現在の Home composition を背面に保ち、既存 tab を checked で示す。checked row の `Ctrl-X` は finder の project row と同じ
project close を実行し、未追加 row では何もしない。filter 入力の plain `x` は従来どおり文字として扱う。選択した全 workspace の snapshot と settings を
現在の composition を保ったまま背景 worker で準備し、`Opening workspace N / total…` の spinner を表示する。
`Esc` は画面上の待機を取り消し、完了済みの late result を破棄して元の workspace authority を再申告する。
1 件でも失敗すれば membership を変更せず notice を出す。成功時だけ追加した先頭を active にし、
旧 composition を drop してから新しい composition を作る。通常切替も同じ prepare → commit 境界を使うため、失敗時は current workspace と
その接続を保つ。既に開いている tab への通常切替は、project tab bar を全画面 loading で置き換えない。target tab と、その tab が
deck に保持する session 一覧を通信なしで即時に描く。snapshot を短い猶予内に準備できれば spinner は出さず、時間がかかった場合だけ
右 content pane に表示する。待機中の `Esc` 以外の入力は次の workspace frame へ順序を保って繰り越す。cancel / open error 後に current
workspace の authority を再申告する間も同じ部分描画を使う。準備完了後は fresh snapshot で session 一覧と content を置き換える。
project ごとに最後にフォーカスしていた stable `SessionId` を deck が保持し、再選択時はその session row へ Switch のカーソルを戻す。
session が fresh snapshot から消えていた場合は復元せず、session があれば一覧先頭、なければ neutral という既定選択を使う。
カーソルの復元だけでは Closeup を開かない。
未保存の create / notes / environment / roles editor がある間は切替・active close を拒否する。

TUI が resident に持つ `ControllerBackendComposition` は active workspace の 1 件だけである。切替 return が旧 workspace の port、pump、worker、
subscription をすべて drop してから次の factory を呼ぶ。drop は daemon-owned Agent / terminal / operation を停止せず detach だけを行い、
再選択時は daemon inventory と durable tab intent から同じ runtime へ attach する。

2 件以上の ordered canonical path は user-data scope の versioned/atomic `unites.json` に保存する。同じ順序は touch し、Recent では registry の
workspace overview と read-time join して `Recent::Unite` を組み立てる。登録解除時に保存済みのメンバーも整理する。未登録・欠損メンバーは読み取り時にも除外し、0 件は表示しない。
破損または future version の Unite store は single-workspace Recent を壊さず、保存済み Unite card の選択は同じ tab 順を再構築する。

Home を開く入口は direct workspace、Welcome の再開、Open の選択、New の作成成功で共通である。
いずれも workspace snapshot を同じ production backend factory に渡し、factory が生成した
`DaemonBackend` と同一の port set を使う。Home controller が発行した Effect は
`DaemonBackend::dispatch` だけが解釈し、session / Agent / terminal、notes / environment、workspace command、
decision、PR snapshot / preview、browser、desktop notification へ振り分ける。別の screen-graph executor や
production fallback stub は持たない。

composition が一つの接続として保持する Agent runtime adapter は aggregate だが、利用側へは用途別の境界を渡す。pane launch worker は
`PaneLaunchCommandPort`、live terminal session は `TerminalStreamPort`、session refresh は `SessionRefreshPort` だけを見る。
aggregate の既定実装が resize、input outcome、inventory を成功として捏造することはなく、未接続なら `Unavailable` を返す。
`SessionRefreshPort` と `WorkspaceLoader::record_unite` も adapter ごとの明示実装を必須とし、capability の欠落を trait default の
no-op 成功で隠さない。

Home の top-level `update` は event family の routing を担い、独立した状態機械は `controller/` の feature reducer が担う。
現在 decision snapshot・unread marker・editor convergence は `controller/decision.rs` が所有し、workspace router に modal の
内部遷移を重複させない。新しい独立 modal / projection を追加するときも同じ境界へ分離する。

**Home からは Welcome へ戻れる**。入口は片道ではなく、workspace を離れて別の workspace を開くために
プロセスを終了する必要はない。離脱と終了の区別、および離脱時の teardown は
[workspace の離脱と終了](#workspace-の離脱と終了)を正本とする。

### workspace 横断の対応待ち

project bar 右端の `Action needed` または `Ctrl-O i` は、開いている全 project の受信箱を開く。
この節が横断一覧の表示・観測契約の正本である。登録済みでも deck に開いていない workspace は対象外とする。

`Since last check`（狭幅では Δ）は、開いている project の前回確認以降の質問・停止・掲載済みの新しい成果物・代表成果を session 単位でまとめる。
検索語が空で一覧を表示できる広さのときにこのタブに切り替えると、取得済み project の比較基準をローカルに保存する。端末の再起動後も引き継ぐ。
初回は現在確認できる項目を表示する。Enter で先頭の質問・対象 session・成果物または PR へ移る。
代表成果は Updates からも再度開ける。PR を成果に指定した完了報告は通常の CI・レビュー通知と別に扱う。

受信箱は `Action needed`（要対応）、`Updates`（お知らせ）、`Since last check` の表示を持ち、開くたびに要対応を選ぶ。
usagi 内で質問への回答や停止したタスクへの対応が必要な項目を最初に示し、実行中や作成・削除待ちなどの進行状況は
Updates に表示する。GitHub の PR レビュー・マージ待ち、CI 失敗・待機、修正要求、PR 状態の取得中は
受信箱の両方の表示・件数・確認中の判定から除外する。PR 状態は各 session の PR 一覧で確認する。

| 表示 | 項目の先頭 | 内容 | 開く先 |
|---|---|---|---|
| Action needed | Answer question | 回答待ちの質問 | 選んだ質問の回答画面 |
| Action needed | Check stopped task | session / Agent の失敗・中断 | 対象 session |
| Updates | Waiting | 作成・削除、Agent の待機 | 対象 session |
| Updates | Running | 実行中の Agent | 対象 session |

各項目は「次にすること・project / session」と「理由」の 2 行で表示する。狭幅では操作・対象・理由を 3 行に分ける。
選択項目を開く操作は footer の `Enter: Answer question` / `Open questions` / `Open session` に示す。
`Tab` または左右キー、見出しのクリックで要対応とお知らせを切り替える。文字入力は現在の表示の操作・名前・理由を検索する。
検索は大文字・小文字を区別しない連続一致で、各 field 内の一致位置が早いもの、同順位では対応種別の順に並べる。
離れた文字や field 間の文字をつなげて一致させず、一致部分を grapheme を壊さず強調する。
`↑↓` は項目移動、`PageUp` / `PageDown` は表示中の項目数ずつ移動し、`Enter` または項目のクリックで対象を開く。
`Esc` は受信箱を閉じる。小さい画面では常設説明・空白・footer を縮め、理由と「選択位置 / 検索結果件数」を残す。
横幅に応じて要対応タブを `Actions` と短縮する。理由まで描けない場合はリサイズを案内し、見えていない項目の Enter は実行しない。
更新時も workspace と項目の identity で選択を保ち、選択項目が消えた直後の Enter は別項目を開かない。
移動時は session identity を再確認し、未保存の編集があれば切り替えを拒否する。
質問 ID を移動先まで引き継ぐ。質問は取得中に別項目を開けず、最新 snapshot の該当質問を回答画面で開く。
個別の質問を開いても、ほかの質問の未読状態は保持する。
古い観測で選んだ質問が見つからなくても、後続の更新で同じ ID を確認できればその回答画面を開く。
対象が消失・取得失敗した場合は説明を表示し、一覧の先頭へ置き換えない。質問の読み込み・エラー画面を閉じた後の返答で再度開かない。
個別の質問を表示した後も、更新や取得失敗だけで別項目へ置き換えない。
旧応答で個別の識別情報がない場合は、従来どおり質問一覧を開く（wire 契約は [IPC](04-ipc.md) を参照）。

対応待ちがなければ「対応不要」、状態を確認できていない場合は「確認済みの対応待ちはない」と区別して表示する。
状態を取得できない project 数は、自動で再試行中の情報として本文の下に表示し、選択できる対応項目にしない。
Director と Garden は、[daemon の報告](05-daemon.md#agent-phase-の投影)に応じて `paused`、`rate limited`、`auth failed`、`turn failed` を区別する。
これらはプロセスが生存している状態でのターンの停止であり、PTY が失われた `interrupted` とは別に扱う。
横断受信箱では `Check stopped task` に分類し、停止理由を表示する。
Idle や正常終了だけでは人の対応待ちと判定しない。Agent の Waiting は CLI の権限確認などでも発生するため、
明示的な質問がなければ Updates に表示し、人に terminal の確認を促さない。

project bar の右端は操作から余白で分け、確認できた対応待ちがあるときだけ黄色で表示する。
件数には最新の観測の質問・停止だけを数え、進行状況や未確認の項目を加えない。

| 右端の表示 | 意味 |
|---|---|
| `! Action needed (N)`（黄色） | 全 project を確認済みで、対応待ちが N 件ある（狭幅時は `!N` へ縮退） |
| `! Action needed (N+)`（黄色） | 確認できた対応待ちが N 件あり、未確認の project もある（狭幅時は `!N+` へ縮退） |
| `Checking status…`（dim） | 確認できた対応待ちはなく、未確認の project がある |
| `No action needed`（dim） | 全 project を確認済みで対応待ちがない（狭幅時は省略） |

端末幅が狭いときは `+ Open` を `+` に、対応待ちバッジを `!N`（`!N+`）へ段階的に縮退し、極狭幅でも未対応件数バッジの視認性とクリック対象を維持する。

project tab の黄色い `!N` は確認できた対応待ちの件数、控えめな `?` は project の未取得・失敗・古い観測を示す。
背景観測は Garden を閉じていても継続し、1 round 最大16 project を順番に巡回する。成功後3秒、全件取得失敗後5秒で再取得する。
30秒以上更新されない結果は Stale とする。取得失敗時は以前の観測を保持するが、受信箱の項目・件数・移動の対象から外す。
状態不明の表示は未取得・失敗した project を含み、未取得を「対応待ちゼロ」とみなさない。
観測は専用 worker が稼働済み daemon の保存済み状態だけを読み、workspace の adopt、daemon/Agent 起動、terminal attach、状態の変更は行わない。
各接続・request は250ms・再試行なしで読み、workspace 切り替え時は次の request を中止して worker を回収する。

## 統合検索

`Ctrl-O` の後に `Ctrl-F`（または `f`）を押すと統合検索が開く。`Tab` で次、`Shift-Tab` で前の対象に切り替え、検索語は保持する。

| 対象 | 検索する内容 |
|---|---|
| All | 開いている project の session・観測済みタブ・コマンド、保持中の terminal 出力、Artifact、および現在の workspace の Memory |
| Terminal | 開いている project の Agent / Terminal の保持出力 |
| Artifact | 開いている project の session と保管済み Artifact のファイル名・パス |
| Current session | 検索を開いた時に選択されていた session の操作・タブ・保持出力・Artifact |

Current session は Switch の cursor / Closeup の active session に固定する。session が選択されていない場合はその旨を表示する。
Terminal は大文字小文字を区別する文字列検索、Artifact はパスの fuzzy 検索、Memory は既存の本文検索を使う。
Artifact のファイル本文は検索しない。空の検索語では操作・Artifact・Memory の一覧を表示し、terminal 出力の検索は入力後に始める。

`↑↓` / `PgUp` / `PgDn` で選び、`Enter` で該当タブ・操作・Artifact の外部表示・Memory 本文を開く。
本文では `Esc` で結果に戻り、結果では `Esc` で閉じる。`Ctrl-O f` で検索語と対象を保って再取得する。
本文から戻っても省略・取得不能の集計を保持する。高さが足りない場合は補足情報を省き、選択中の結果・本文を優先して表示する。
検索中の文字入力や貼り付けは背面の terminal に送らない。古い query・対象・閉じ直し前の応答は破棄する。

外部の検索は背景 worker で行い、最大 16 project、操作候補と Artifact は各 100 件、Memory は 100 件に制限する。
Current session は対象 project / session を絞ってから上限を適用する。terminal の上限は[ターミナル出力の横断検索](#ターミナル出力の横断検索)と同じ。
省略・取得不能を表示し、移動時には既存の ID・利用可否・Artifact の安全な読み取りを再確認する。

## Memory の検索

`Ctrl-O m` で現在の workspace の Memory ストア（daemon data home の `agent-memory/<workspace-id>/.usagi/memory/`、未作成時の読み取りのみ workspace の `.usagi/memory/` へフォールバック）を検索する。
初回作成・編集・削除または Agent 起動時に `agent-memory/<workspace-id>/.usagi/memory/` が未初期化であれば、旧 `<repo>/.usagi/memory/` の通常 Markdown ファイルを一度だけ atomic に移行する（最後の 1 件を削除して空になっても旧 repo 側の記憶を再復活させない）。初回移行のロック待ちもキャンセルできる。移行先の確定前に中止した場合は次回に再試行する。複数 workspace を切り替えても各 workspace ごとの daemon memory root を保持する。
既存の Memory 検索と同じ大文字小文字を区別しない部分一致で、名前・タイトル・本文を対象にする。空の検索語では一覧を表示し、検索語は最大 256 文字。
選択中 session の worktree や他の project のストアは含めない。検索画面で再度 `Ctrl-O m` を押すと検索語を保って即時再取得する。
文字入力による検索更新は 80ms デバウンスで連続打鍵をまとめ、検索語の変更・画面を閉じる操作・project 切り替えでは、古い検索・保存・削除のストアロック待ちや走査を取り消し、遅れて届いた結果を表示しない。

| 操作 | 動作 |
|---|---|
| 文字入力・貼り付け | 全文検索を更新する（80ms デバウンス） |
| `↑` / `↓` / `PgUp` / `PgDn` | 結果の選択、本文ではスクロール |
| `Enter` | 選択した正確な source file の現在の本文を開く |
| 一覧の `Ctrl-N`、本文の `n` / `Ctrl-N` | 新規 Memory 作成フォームを開く |
| 本文の `e` | 選択中 Memory の編集フォームを開く（ファイル名と `name` が一致する正規ファイルのみ対象、derived 修復ロックを待たずに読込） |
| 既存の Memory を編集中に `Ctrl-N` | タイトル・種別・本文を引き継いで新規作成フォームを開き、空の Name 欄に移る |
| 一覧・本文の `Ctrl-X` | 選択中 Memory の削除確認を開く（既定は `[ no ]`。`←→` / `Tab` で選択、`Enter` で確定、`y` で即削除、`n` / `Esc` で取消） |
| 作成・編集フォームの `Tab` / `Shift-Tab` / `←→` / `Ctrl-S` / `Esc` | 項目移動（Name / Title / Type / Body / Save）、種別切替、保存、取消（未保存時は `Save / Discard / Keep editing` 確認） |
| 本文の `←` / `→`、`Home` / `End` | 横に移動、先頭 / 末尾行に移動 |
| `Esc` | 本文から結果に戻る、結果から閉じる |

結果は更新日時の降順で最大 100 件表示し、省略件数と取得失敗を明示する。
各結果で Memory の種別を確認できる。本文の閲覧は最大 512 KiB の UTF-8 通常ファイルだけを読み、symlink・範囲外の
パス・バイナリは拒否する（単一の symlink・ディレクトリ・読取不能ファイルがあっても健全な兄弟ファイルは検索・一覧を継続する）。本文を開いた時点で検索語が残っていれば最初の一致行から表示する。
検索時点からファイルが変更・削除された場合、現在の内容または取得失敗を表示する。

本文の入力と貼り付けには[スニペットと共通の編集規則](#memory-とスニペットの本文入力)を適用する。
作成時は `name`（最大 128 文字）を slug 化して重複作成と予約名 `memory`（`MEMORY.md` 衝突）を拒否し、編集時は既存の `name` を維持したまま
`created_at` と `related` を保持して保存する（`title` は最大 256 文字、編集本文の上限は 256 KiB）。メタデータを含む Markdown 全体が 320 KiB を超える保存は拒否し、既存の内容を維持する。編集フォーム読込時の内容指紋（SHA-256）を保存時に検証し、編集中に外部（MCP 等）から更新・削除されていた場合は上書き・無言復活せずエラーを表示して下書きを保持する。
下書きを別名で残すには `Ctrl-N` を押し、未使用の名前を入力して `Ctrl-S` で保存する。元の Memory が削除されていても、slug 化すると元の名前と一致する入力は拒否する。

削除時は一覧または本文の表示に使ったファイル全体の SHA-256 を、ストアの書込ロックを保持したまま再照合する。
確認中に他の Agent が更新した場合は削除を中止する。確認画面を閉じ、一覧を更新してから再確認する。
削除に成功すると `MEMORY.md` と索引を更新する。
検索・本文読み取り・作成・編集・削除は単一の背景 worker で処理し、入力変更や画面を閉じた後の古い応答は破棄する。
編集フォーム表示中は `Ctrl-O m` 再押下で下書きを保持し、他の `Ctrl-O` オーバーレイや workspace 切替も下書き破棄を防ぐため案内を出して抑止する。
保存・削除の実行中はモーダル操作およびグローバル `Ctrl-O` 切替・project bar クリックを抑止して完了を待ち、入力・貼り付け・未割り当てキーを背面の terminal へ送らない。

## 定型プロンプト（Prompt Snippets）

`Ctrl-O e` でグローバルカタログ（`<data_home>/snippets.toml`）と現在の workspace カタログ（`<repo>/.usagi/snippets.toml`）を
統合表示する Prompt Snippets モーダルを開く。同じ ID のスニペットは workspace 定義がグローバル定義を上書きする
（一覧に `workspace · overrides global` と表示）。

カタログ形式は `version = 1` の TOML（未知フィールド拒否、最大 1 MiB、symlink・非通常ファイル拒否）で、`[snippets.<id>]` に
`title`（最大 128 文字、制御文字・双方向制御文字禁止）と `body`（最大 64 KiB、改行・タブ以外の制御文字および双方向制御文字禁止）を持つ。`<id>` は小文字 ASCII kebab-case（1–64 バイト）。
保存と削除はディレクトリ単位の advisory lock（`StoreLock`）と 1 MiB 上限検査付きの atomic write で保護する。
保存・削除時にはロック中に、一覧から選んだ scope と ID のタイトル・本文を読み込み時の値と照合する。
編集中に更新・削除されていた場合は保存を中止し、下書きを残す。`Ctrl-N` または `Save as new` を選ぶと、
同じ scope でタイトルと本文を引き継ぎ、別の未使用 ID を入力して保存できる。
削除の確認中に内容が変わった場合は削除を中止する。`Esc` で一覧に戻り、`Ctrl-O e` で再読み込みしてから確認し直す。
対象がすでにない場合は削除済みと表示し、同じ ID の別の scope には触れない。

一覧では ID・タイトル・本文の大文字小文字を区別しない部分一致フィルタと下部プレビュー（3 行を超える場合は省略行数を表示）を提供し、確定したスニペット本文は
フォーカス中の live Agent / terminal へ bracketed paste モードに追従して送信する。改行を含む複数行スニペットは bracketed paste を有効化した端末へのみ挿入し、非対応端末での意図しないコマンド実行を防ぐ。新規作成・元の scope での編集・削除確認
（workspace 上書きを削除するとグローバル定義へ復帰）も同じモーダル内で完結し、編集中・削除確認中の再読込は下書きを保護する。
キー操作の正本は [11. キーバインド](11-keybindings.md#workspace-画面) を参照する。

フォーカス中の live terminal が無い状態、または複数行スニペットを bracketed paste 非対応の端末へ挿入しようとした場合は、モーダル内に案内メッセージを表示して安全に留まる。
読み書きは単一の背景 worker で実行し、stale な応答はトークンで破棄する。

### Memory とスニペットの本文入力

ここが両フォームの `Body` 欄の編集規則の正本である。左右の移動と削除は結合文字や絵文字を含む書記素単位で行う。
貼り付けたテキストは CRLF と CR を LF に統一し、改行とタブを除く制御文字および双方向制御文字を取り除いてから UTF-8 のバイト数を数える。

本文が上限を超えると、その打鍵または貼り付け全体を拒否し、下書きとカーソル位置を保ったまま上限を表示する。
本文を削るか、収まる長さにして入力し直すとエラーが消え、保存できる。カーソルや項目の移動だけでは保存を再開しない。

## 横断コマンドパレット

`Ctrl-O k` で、開いている project を横断して検索する。名前・project の path・session 名・説明を対象に、
空白で区切った各語が一致する候補を表示する。検索入力は最大 256 文字で、Unicode の文字編集と貼り付けに対応する。
キーの一覧は [11. キーバインド](11-keybindings.md#workspace-共通コマンド) を参照。

| 候補 | Enter の動作 |
|---|---|
| Project | 対象 project の Switch を開く |
| Session | 利用可能な session の Closeup を開く |
| Tab · Agent / Terminal | 観測済みの該当タブを選択。workspace root のタブは対応する drawer を開く |
| Command | 対象 workspace / session の Overview / Closeup にコマンド名を入力。引数を編集し、もう一度 Enter で通常の実行経路へ進む |

コマンド候補は既存の Overview / Closeup 定義（`diff` を含む）を使う。
削除などの確認は通常の実行経路が担当する。パレットで対象を開くだけでは Agent の起動・再開は行わない。

各候補に種別と project / session の文脈を表示し、project の同名は path で区別する。
session 一覧は deck の最新観測、タブはその project を表示した際に観測した情報を使う。
まだ表示していない project のタブや terminal 出力本文は検索対象に含めない。
移動時には workspace・session・タブの内部 ID と利用可否を再確認する。
削除・再作成で選択先が消えた場合は再選択を促し、同名の別対象へ移動しない。
検索開始時に候補がない場合は、候補が現れた時に先頭を選択する。以降は並び替えで選択対象を変えない。
別 project のタブ復元を待つ間にユーザーが操作した場合は、遅れてそのタブへ移動しない。

検索中の文字・貼り付け・未割り当てキーは背面の terminal へ送らない。Esc で背面の入力に戻れる。
入力中の Overview / Closeup、編集中の画面や確認ダイアログが背面にある場合は、完了またはキャンセルしてから移動する。
検索結果が多い場合は選択位置を追ってスクロールし、低い画面では検索欄と選択候補を優先する。

## ターミナル出力の横断検索

`Ctrl-O /` で、開いている project の Agent / Terminal が daemon のメモリに保持する出力を検索する。
表示済みのタブに加え、開いている別 project のタブも対象になる。ANSI 制御列を除いた表示セルに対する、
大文字小文字を区別する文字列検索で、物理行ごとに照合する。自動折り返しをまたぐ文字列は一致しない。
検索語の濁点やアクセントも[画面と同じ規則](#live-terminal-の出力表示と入力)で合成し、セル内の結合文字を途中で分割する一致は除く。
検索入力は最大 256 文字。結果には project / session / terminal の所属、一致行と前後の文脈を表示する。

検索は画面描画と独立した worker で行う。文字列の変更・閉じ直し後に古い検索結果を適用しない。
結果は検索時点の snapshot で、追加出力は `Tab` の再検索で取り込む。空の結果と取得不能を区別し、
保持履歴の欠落・検索上限による省略を `limited/omitted`、取得不能を `unavailable` として表示する。

| 境界 | 上限・扱い |
|---|---|
| project | deck で開いている先頭 16 件。成功した project 数 / 開いている総数を表示 |
| terminal | project ごとに最大 64 件。Agent と Terminal の保持対象を含む |
| 検索量 | project ごとに最大 20,000 行・表示文字の UTF-8 2 MiB・100 一致 |
| 古い出力 | daemon が捨てた履歴、別 generation の画面、再起動前のログを復元・永続収集しない |
| 終了した terminal | snapshot が残っていれば検索し、終了状態を表示。タブがなくなった場合は移動を拒否 |

`Enter` は内部 ID とタブの利用可否を確認して対象を開く。検索時と同じ出力位置・画面サイズ・buffer・
履歴起点で、現在のセルも一致する場合にスクロールして強調する。検索後に出力・サイズ・保持範囲が変わった場合は
再検索を促し、別の行を一致位置として開かない。入力中のダイアログや draft がある場合は先に完了・キャンセルする。
文字入力・貼り付け・未割り当てキーを背面の PTY へ送らない。

検索は人間の TUI 専用の読み取りであり、検索だけでは terminal の attach・resize・入力・Agent 再開を行わない。
MCP の `terminal_read` が持つ同一 scope の読み取り権限は広げない。

## workspace の離脱と終了

**離脱（Welcome へ戻る）と終了（プロセスを終える）は別の答えである**。どちらも Home の
[exit prompt](#feedback-と終了)（`Ctrl-Q`）から選ぶが、選択肢・キー・
効果が分かれているため、片方のキーを打ち間違えてもう片方に落ちることはない。

| 答え | キー | 効果 |
|---|---|---|
| `welcome` | `w` | この workspace を離れて Welcome へ戻る。プロセスは続く |
| `quit` | `q` / `y` | この TUI client を終了する |
| `stay` | `n` / `Esc` | この workspace に留まる |

Switch の `←` / `→` は exit prompt を開かず、隣の project tab へ直接移動する。数字 shortcut や
tab click と同じく target を先に prepare し、成功した場合だけ現在の workspace loop を抜ける。次の
composition は teardown 完了後に開始し、prepare が失敗した場合は現在の workspace と tab を保つ。

離脱、左右移動、終了はいずれも **active workspace のために確立した資源をすべて落とす**。terminal lane・poll lane・
pane launch client・restore client の接続、Home の 4 つの[背景観測 lane](#home-frame-loop-と背景観測-lane)
（decision / session / PR / metrics）はいずれも workspace の frame loop が所有しており、loop を抜けることが teardown そのものである。
したがって**次の workspace を開く時点で、前の workspace の port・pump・worker は 1 つも残っていない**。
唯一の例外は restore observation の client で、これは「hung な restore を終了が待たない」ために
切り離した worker が持つ（[背景 observation lane](#背景-observation-lane)）。

daemon-owned の terminal と operation は離脱でも停止しない。**離脱の意味は detach と同じ**であり、接続を
閉じることで daemon が subscription を解放する（[connection epoch と subscription 無効化](#connection-epoch-と-subscription-無効化)）。
専用の detach request は送らない。

**プロセス内で同時に接続する daemon は 1 つだけである**。接続は workspace ごとに開き直す：離脱で旧 workspace の
接続を完全に閉じてから、次の workspace として handshake をやり直す（[workspace の選択と
daemon](#workspace-の選択と-daemon)）。多くの場合その接続先は同じ daemon process だが、pane・pump の所有者を
曖昧にしないため、接続そのものは 1 本に保つ。戻った Welcome から別 workspace を選んだときの fence 拒否も、
起動直後と同じく**その画面に留まって notice に出す**。無言で前の workspace へ戻ることはしない。

Home から戻った Welcome は保存済みの前回のタブ構成を読み直し、再開を選択する。
`usagi open <path>` の直接起動も同じ保存経路を使い、離脱時は合成ルートが registry と Recent を読み直して entry 画面へ入る。

## settings scope と workspace entry

TUI settings の保存先と解決順序は次のとおりである。この節が v2 settings scope の正本である。

| 設定 | 保存先 | 読み取り・反映 |
|---|---|---|
| Global | build channel ごとの user data directory にある `settings.json` | Theme・Icons・Modal mode・Terminal PTYs・Agent idle sleep・Terminal idle close・PR auto-open・Environment はすべての workspace に適用する。Agent・Memory は新規 workspace の初期値として使う。ファイルが無ければ core `Settings` の既定値、欠損 field と未知 enum token も field ごとの既定値へ縮退する |
| Workspace | 対象 repository の `.usagi/settings.json`（development mode は `.usagi/dev/settings.json`、local mode は `.usagi/local/settings.json`） | Agent・Base branch・Memory を保持する。workspace 登録時に Global の初期値を一度コピーし、以後の Global 変更は反映しない。欠損 field は Global を継承する |
| Workspace session setup | 対象 repository の `.usagi/config.toml` | session worktree 作成直後に順番に実行する command 列と `[session.cache_cleanup]` ポリシーを保持する。Global scope はなく、新規 session の admission 時や cache 掃除時に読み取る |

通常の Config 保存は対象 scope の cross-process lock 内で最新 settings を読み直し、開いた時点の値と異なる項目（`●`）だけを更新して atomic write する。
別の画面で変更した他の項目は保持し、Workspace で Global を継承している項目は変更しない限り継承を続ける。
同じ項目を複数の Config で変更した場合は最後に保存した値を採用する。保存に失敗した場合は下書きを保持し、再試行時も最新の設定に変更を反映する。

Global Config は Theme・Icons・Modal mode・Terminal PTYs・Agent idle sleep・Terminal idle close・PR auto-open・Agent・Memory を所有し、Environment 行の
editor は global `env` だけを同じ scope lock 下で保存する。通常の Config 保存は `env` を保持する。
Workspace Config は Agent・Base branch・Memory、workspace `env`、session setup command、cache cleanup policy を所有する。workspace の Environment editor は
workspace scope だけを読み書きし、global `env` を表示・変更しない。
Session setup editor は `.usagi/config.toml` の `[session].setup_commands` だけを、Cache cleanup editor は `[session.cache_cleanup]` だけを atomic に置換し、コメントと `[agents]` を含む他の TOML 設定を保持する。

Icons は global-only の `icon_mode`、Terminal PTYs は global-only の `terminal_max_concurrent`、Agent idle sleep は global-only の `agent_idle_sleep_hours`、Agent は `default_model`、Base branch は fully-qualified Git ref の `default_branch`、Memory は `memory_enabled` として保存する。Terminal PTYs は次の daemon generation の起動時に反映され、値域と resource policy は [daemon の capacity pool](05-daemon.md#capacity-pool) を正本とする。Agent idle sleep は daemon を再起動せずに反映され、条件と値域は [idle Agent の自動 sleep](05-daemon.md#idle-agent-の自動-sleep) を正本とする。Terminal idle close は global-only の `terminal_idle_close_hours` として保存し、同じく daemon を再起動せずに反映される。条件と値域は [idle Terminal の自動 close](05-daemon.md#idle-terminal-の自動-close) を正本とする。
`icon_mode` は `nerd_font`（既定）または `text` である。端末から利用者が設定した font の glyph coverage を
確実には判定できないため自動検出は行わず、patched font がない場合は Global Config の Icons 行で `text` を選ぶ。
Home の対応は次のとおりで、Nerd Font glyph は Private Use Area の codepoint を使う。

| 表示面 | `nerd_font` | `text` fallback |
|---|---|---|
| PR 件数 | `U+EA64` | `PR` |
| Artifacts 件数 | package variant `U+F03D6` | `Artifacts` |
| session cursor | rabbit `U+F0907` | `>` |
| Agents / Agent concurrency | `U+F085` | `Agents`（狭幅は `A`） |
| CPU / peak RSS | `U+F2DB` / `U+F233` と `peak RSS` | `CPU` / `peak RSS` |
| pending decision | bell `U+F0F3` | `!` |
| Switch / Closeup mode | `U+F0EC` / `U+F00E` と mode 名 | mode 名 |

Base branch の `current checkout` は `default_branch` を空にし、session 作成時点の checkout branch を使う。保存した ref が現在の branch inventory にあれば session 作成 picker の初期値にし、削除済みなどで見つからなければ current checkout へ戻す。
`default_model` は選択可能な Agent CLI の closed vocabulary（`claude` / `codex` / `agy`）であり、Config 画面の
Agent 行と Closeup の [`agent -m`](#closeup-の-agent-cli-選択) が同じ語彙を共有する。`agy` は Antigravity CLI を表す。
Memory の Global 初期値は `true` である。Workspace ファイルに残る旧 Theme / Modal mode field は読み飛ばし、
全体設定を上書きしない。Global ファイルに残る旧 `local_llm` field と、どちらのファイルにも残りうる旧 `issue_enabled` field も読み飛ばし、次の保存時に除去する。
Global と Workspace に残る旧 `team_template` も読み飛ばし、各 settings ファイルを次に保存するときに除去する。役割と委譲先の設定は [session role](10-session-roles.md#catalog) を参照する。
MCP server は起動時に解決した Memory の実効値を tool 公開・実行へ適用する。
無効時の tool 範囲と server lifetime の契約は [MCP サーバ](07-mcp.md#tool-面) を正本とする。

Workspace 設定の保存は project store の cross-process lock を取得し、version envelope を付けた local
settings 形式へ temp file、fsync、rename の順で atomic write する。形式 migration は発生しない。壊れた JSON や
読み取り不能な `settings.json` は Config を開いた時にエラーと既定値を表示し、通常の保存を受け付けない。修復後は Config を開き直す。
Home entry は workspace local の読み取り失敗時に Global、Global も読めない場合は core の既定値へ縮退する。
Global の JSON を解析できない場合も workspace は開ける。既存の Workspace 設定は保持し、未作成なら初期値のコピーは
Global を正常に読み込めるようになってから次に workspace を開くまで保留する。

direct workspace、Welcome の Open / 再開、New の作成成功は、snapshot の workspace path を identity として
settings port を毎回束縛し直す。次に Global とその workspace の Local を解決し、effective な Icons と Modal mode を
Overview / Closeup を生成する Home runtime へ渡す。この束縛は workspace entry ごとの lifecycle であり、直前に
開いた workspace の port や modal state を次の workspace へ持ち越さない。Config へ入るたびにも現在の束縛から
両 scope を読み直すため、保存後の再 entry とプロセス再起動で同じ値になる。

## workspace の選択と daemon

session 一覧・scope・PR inventory は daemon が権威である。daemon は起動した workspace に加えて、**client が選んだ
workspace を adopt して同時に serve する**（[5. daemon#tenant registry](05-daemon.md#tenant-registry)）。一方 TUI が開く workspace は、起動した
directory ではなく利用者の選択（`usagi open <path>`、Welcome の再開、Open 一覧、New の作成
成功）で決まる。この節はその 2 つを一致させる契約の正本であり、wire の申告と admit 条件は
[4. daemon IPC#workspace fence](04-ipc.md#workspace-fence) が正本である。

**TUI は開いた workspace を申告する**。workspace 画面のために daemon へ出す最初の request の前に、選択した root を
canonical 化して `selected` として申告するため、daemon は「serve していない workspace の一覧を返す」ことができない。
したがって *ある workspace の title の下に別 workspace の session 一覧* は表示されない。

| 状況 | 挙動 |
|---|---|
| daemon が動いていない | 選択した workspace で daemon を起動する（起動する lifecycle child の cwd が選択した root になる）。起動した directory に束縛された daemon は作らない |
| daemon が選択した workspace を serve している | そのまま開く。TUI の起動 directory は問わない（workspace 内・subdirectory・session worktree・workspace 外のいずれでもよい） |
| daemon が別の workspace を serve している | 稼働中の daemon がその workspace を **adopt して**開く（[5. daemon#tenant registry](05-daemon.md#tenant-registry)）。daemon を止める必要はない |
| 選択した workspace を別の daemon が所有している | 開かずに拒否し、所有者と復帰手順を提示する。registry への登録も Recent の更新も行わない |
| 選択した path が UTF-8 でない | 開かずに拒否する。daemon の権威記録（`sessions.json`）と workspace registry はどちらも JSON なので、その root は書き留められず**どの daemon も所有できない**。daemon を起動もしない |

拒否の提示先は入口ごとに異なるが、内容は同じ 1 つの message である。

| 入口 | 提示 |
|---|---|
| Welcome の再開、Open 一覧 | その画面に留まり notice に出す。折り返して全文を表示するので理由と手順が切れない。続けて serve されている workspace を選べる |
| New の作成成功後の open | draft を保ったまま同画面の notice に出す |
| `usagi open <path>` | 端末があれば **Welcome（切り替え画面）を開き、その 1 フレーム目に notice として出す**。端末が無ければ TUI を開かず stderr へ 1 行で出す |

**daemon へ到達できないことは、この表の拒否と同じ扱いにする**。workspace が今開けない理由が
「この daemon は別 workspace を serve している」でも「daemon へ到達できない」でも、利用者に必要なのは
*画面に留まったまま理由を知り、別の workspace を選ぶか同じものを開き直すこと*である。したがって
どちらも entry 画面の notice になり、TUI を畳まない。とくに後者で畳むと、wedge した daemon が
利用者を shell へ締め出してしまう。daemon が応答した上での失敗（decode 失敗など）は待っても変わらないので
従来どおり伝播する。

entry 画面（Welcome・Open・New・Config）は **daemon を必要としない**。表示に使うのは registry と Recent という
local store と前回のタブ構成だけであり、workspace 切り替え画面はどの directory からでも開ける必要がある。ここで daemon の readiness を
確かめると、起動 directory に束縛された daemon を作ってしまい、その後のどの workspace の open も拒否されることに
なるため、daemon 接続は workspace を開く時点まで遅らせる。表示専用の daemon metrics も同じ理由で daemon を起動せず、
daemon が居なければ metrics 無しで動作する。

## Production screen graph harness

TUI の production wiring は、direct Workspace、Welcome の再開、Open の選択、New の作成成功を
`run_screen_graph_with_backend` の同じ deterministic harness で検証する。harness は terminal、workspace loader、
settings、controller backend factory、Agent/terminal port を注入し、実端末や daemon socket を開かずに、各入口が
同じ settings と production port set を受け取ること、全 Effect route、成功・失敗 completion、`Ctrl-O` を含む
global chord、terminal reconnect を固定する。unit test module の harness 組み立て自体は production code ではないため
`composition` 例外とし、そこで駆動される controller・presentation・runtime mapping は coverage 対象に保つ。

実端末の raw mode / draw / read、daemon socket、filesystem、platform process の薄い adapter だけを `real_io`、
production port の束縛だけを `composition`、fake port の generic 単相化だけを `generic_monomorphization` として
機械可読コメント付きで除外する。reducer、Effect routing、entry selection、input classifier、completion / error
projection は除外しない。例外の理由・期限・証拠 test は
[coverage exclusion policy](06-conventions.md#coverageoff-例外)に従い、`scripts/coverage-off-lint.rb` で検査する。

各 Effect は実 action を 1 回開始するか、安全な明示 error completion を 1 件返す。session create は成功時も
要求 token と作成された `SessionId` を持つ `OperationResult` を返す。失敗だけを返して成功を snapshot 更新に
暗黙化しない。terminal の `open` は同じ target の live terminal を再利用し、`new` は target の worktree を
cwd に native terminal を開くため、controller は両者を別 effect として host まで保持する。notes と environment の保存は target の集合全体を永続化し、
decision / PR / browser / notification は daemon または platform adapter の結果を controller へ還流する。
従来 silent no-op だった操作も成功扱いせず、画面に安全な結果を返す。永続データの migration は発生しない。

対話的な `usagi` / `usagi hop` の Welcome 起動時は、110ms 間隔で 14 フレームのスプラッシュを再生する。うさぎと完了後の `USAGI` ロゴは Welcome と同じ位置・スタイルで表示する。
ピンクの usagi を先に表示し、`USAGI` を暗い緑から Success の太字へフェードインしてから Welcome を描く。
非対話環境と `usagi config` はスプラッシュを再生しない。

スプラッシュは**スキップできる**。この 2 つを両方満たす。

- **打鍵で中断する**。フレーム間の待機は「その時間を上限に入力を 1 つ待つ」ため、キーが届いた時点で
  残りのフレームを捨てて Welcome を描く。**中断に使ったキーはスキップとして消費する**（「何かキーを
  押すと飛ばせる」の標準的な契約）。以前は入力を読まずスプラッシュ中の打鍵を Welcome の最初の入力へ
  渡していたが、これは端末由来の紛れ込んだバイトも同じように次の画面へ流し込むため、消費する側に
  倒した。起こし待ちの tick と端末リサイズは打鍵ではないので、アニメーションの速度を保つ。
- **1 プロセスで 1 回だけ再生する**。[workspace を離れて戻った Welcome](#workspace-の離脱と終了) は起動では
  ないため、2 回目以降は 1 フレームも描かない。中断しても Welcome の初期状態は変わらない。

実端末は raw mode、alternate screen、cursor、mouse、自動折返しを合成ルートで管理する。TUI は端末非依存の
event stream を reducer に渡し、frame diff だけを返す。**alternate screen へ切り替える前に、主画面を消去して
そのスクロールバックを破棄する**。端末は alternate screen の表示中も主画面を参照できるように作られており
（macOS Terminal は View > Show/Hide Alternate Screen として提供する）、mouse reporting はホイールしか
奪えないため、スクロールバー・トラックパッド・キーボードの経路では起動前のコマンドが見えてしまう。
主画面を消してそのスクロールバックを破棄することでしか、この経路は塞げない。TUI の実行中は自動折返しを
無効化し、右下セルへの描画がスクロールを起こさないようにする。resize は前 frame を無効化して全体を再描画し、終了時は端末属性、折返し設定、
alternate screen を復元する（破棄したスクロールバックは戻らない）。frame diff が実端末へ渡すエスケープ列は
SGR（色・文字属性）だけに限定し、view text に混入した画面消去・カーソル移動・DEC private mode などの
端末制御列は描画境界で破棄する。

端末から届く SGR マウス制御列は、先頭の `Esc` と座標部分が別の読み取りに分かれても mouse event として
扱い、座標を入力欄や Agent の文字入力へ流さない。復元の先読みは 32ms、候補の長さは 20 文字を上限とする。
待機時間を超えた未完の候補は次の入力周期へ保持し、その間も backend event と tick を処理する。単独の `Esc` は
先読み後に通知し、遅れて届く座標部分の復元も継続する。候補がマウス制御列でないと判明した場合は、保持した
入力を元の順序で処理する。貼り付けはマウス制御列として解釈しない。

## Home と target

Home の navigation target は managed `Session(SessionId)` である。表示名と配列 index は identity に
使わない。selected は cursor、active は command と Closeup の managed session であり、cursor の移動だけでは
active を変更しない。session が 0 件なら selected / active はともに `None` 相当の中立状態となり、
`+ new session` action を暗黙には選択しない。矢印で action row を明示選択して `Enter` / `t` を入力するか、
`Ctrl-A` を入力した場合だけ作成フォームを開く。

session row と daemon 発行の `SessionId` は同じ snapshot から同数かつ ID が一意な組として受け取り、常に一組として置き換える。
identity が欠ける、件数が一致しない、または ID が重複する refresh は全行を非actionableとして破棄し、表示名や以前のIDから補完しない。

Closeup の `agent` / `terminal` action は active managed session の `SessionId` から scope を導出する。
managed session が無い Home は Closeup を開かず、これらの effect を発行しない。`Target::Root` と
`session_id: None` は daemon の workspace-root scope 語彙として残るが、通常 Home の Closeup entry からは
生成しない。

daemon snapshot または lifecycle refresh で selected / active session が消えたか使用不能になった場合、
表示順上の surviving session へ決定的に着地する。surviving session が無ければ selected / active は中立状態となり、
削除済み session を target にした古い local state を実行に使わず、`+ new session` action も暗黙には選択しない。
削除要求を受理した後も `deleting` 行が snapshot に残る間は selected cursor をその stable identity に保持し、
行が消えた refresh で初めて surviving session へ移す。

Home の mode は Switch と Closeup である。**右ペインは、その pane が入力を所有していない間つねに dim で
表示する**（tab strip、content、footer を含む）。active な明度へ戻すのは、Closeup で選択中の tab が live
terminal であり、かつその前面に何も無い frame だけである。したがって次はすべて dim になり、その間の右ペインの
scroll、tab close / reorder、text selection、copy、link open は入力を受け取らない。

| dim になる frame | 入力の所有者 |
|---|---|
| Switch | 左 sidebar |
| Closeup で pending / interrupted tab を選択中（live terminal viewport が無い） | Closeup の management input |
| overlay・Closeup action modal が前面にある | その overlay |
| [指示モード](#指示モードdirector-mode)の drawer が入力を所有している | drawer の root conversation |
| [workspace terminal drawer](#workspace-terminal-drawer)が入力を所有している | drawer の root shell |

Switch の `←` / `→` は、上部に開いている project tab の安定した並びで前 / 次へ移動する。端では
反対側へ循環し、tab が 1 件だけなら no-op になる。overlay、Closeup、編集欄、Director drawer が
前面にある間はそれぞれが左右キーを所有し、project tab の移動には使わない。

Overview、Closeup action、PR、preview、Git diff、text、notes、
environment、pending user decision、session 作成失敗 dialog は Home の背景を残す overlay として開き、最前面の overlay が入力を受け取る。

Switch の session 行で `f` を押すと、お気に入り登録・解除を切り替える。お気に入りは名前の前に黄色の `★` を表示する。
登録は workspace ごとのローカル設定として session の固有 ID に紐づき、再起動後も保持する。同名の session を
作り直しても引き継がない。既存の親子階層・並び順を保ち、保存に失敗した場合は通知して表示を変更しない。
読込・保存は順序を保つ背景 worker で処理し、ロック待ち中も入力と再描画を続ける。保存成功の結果を受け取った次の
描画で星を更新する。workspace を離れると受付待ちの操作と実行中のロック待ちを中止し、worker の終了を待つ。
既にロックを取得した保存は完了させる。worker を起動できない場合や受付待ちの上限に達した場合は通知し、その操作を再試行できる。
保存ファイルとロックファイルは開いた descriptor で通常ファイルと確認してから使い、FIFO・device・directory は通知付きで拒否する。
FIFO の writer を待たずに拒否するため、workspace を離れるときの worker 終了も妨げない。
`+ new session` 行、Closeup、前面 modal ではこの shortcut を実行しない。

Switch の利用可能な session 行では、表示名を変更できる（[キーバインド](11-keybindings.md#workspace-画面)）。
編集フォームは現在の表示名を初期値にし、前後の空白を除いた1〜64文字の名前を保存する。日本語・絵文字・空白を
使え、制御文字は入力から除く。保存中は編集・二重送信を止め、失敗時は入力を保持して再試行できる。
保存は背景の session command worker が行い、daemon の最新一覧で対象の固有 ID が利用可能か確認する。
表示名は repository-local な `state.json` の `session_display_names` に固有 ID ごとに保持するため、再起動後も
反映され、同名で作り直した別 session には引き継がない。worktree path、Git branch、CLI・MCP の対象名は
変わらない。新規作成行、Closeup、他の前面 modal からはリネームを開始しない。

### Switch の右ペインは cursor の preview

Switch は左 sidebar が navigation を持つため、右ペインは cursor（hover）が指す session の preview である。
見出しの session 名、tab strip、agent phase 行、live terminal の viewport はいずれも cursor 行に追従し、
footer は `[Switch] preview pane` と表示して、まだ command の対象ではないことを示す。Closeup は active
managed session を描き、footer は `[Closeup] active pane` になる。

| mode / cursor 行 | 右ペインが描く対象 |
|---|---|
| Switch・session 行 | その session（cursor が指す hover 対象） |
| Switch・`+ new session` 行 | active managed session（session を指していないため target へ退避する） |
| Switch・session 行・Director drawer が開いている | その session（drawer の背景でも cursor が指す hover 対象を維持する） |
| Closeup | active managed session |

preview は表示だけを移し、command target（active）と live PTY 入力の宛先は動かさない。cursor の移動が
active を変えないのは [Home と target](#home-と-target) のとおりで、Switch は PTY へキーを流さないため、
入力は常に active target の focus 済み tab へ向かう。一度も開かれていない session を hover した場合は、
未起動 target と同じ空の pane を描く。client が daemon へ attach する foreground terminal は preview に
追従するため、通常は同時に attach する live terminal は 1 つである。workspace drawer が開いている間は、
背景の右ペインが Switch の cursor に追従したまま、最後に開いた drawer の root surface が foreground input を
所有する。このとき背景の managed terminal は read-only attachment として通常の Home geometry のまま残り、drawer の
幅・高さや全幅 / 全高への縮退では resize しない。drawer は PR modal と同様に完成済みの Home frame へ合成するだけで、
覆われた managed terminal は同じ geometry のまま出力を取得し続ける。root shell だけを開いた場合はその上、Director も
開いた場合は overlay の左側に見えている範囲でも出力を取得し続ける。
Director と root shell が同時に開いていれば、入力を持たない root surface も read-only で attach する。したがって
最大 3 本の terminal が同時に更新され、drawer を開いたことでは選択 session の Agent content を閉じたり静止させたりしない。

Pending user decision は daemon 全体の pending snapshot から投影し、表示中以外の workspace の質問も受け取る。
snapshot の受け取り先は現在の workspace composition ID で fence し、古い composition の応答は捨てる。overlay は pending
一覧と editor に owner（`workspace 名 / session 名`。root は `workspace root`、未表示の workspace / session は
`workspace <ID 先頭 8 桁>` / `session <ID 先頭 8 桁>`）と title を表示し、選択すると title、prompt、option label/description、期限、freeform が許可された場合だけその
editor を表示する。Esc は editor から一覧へ戻り、一覧では overlay を閉じるだけで durable decision を変更しない。
project の切替では最後に観測した pending 一覧と未読状態を引き継ぎ、閉じた質問を新着として再表示しない。
次の daemon snapshot で新しく届いた質問だけを Switch 上で自動表示し（Closeup で live PTY に集中している間は modal で入力を奪わず header badge と banner で通知する）、回答済み・期限切れの質問とその未読状態を取り除く。
submit は質問元の workspace ID と stable decision ID を指定して stable option ID または空でない許可済み freeform を送る。row は daemon の resolve confirmation まで
残り、resolve error・disconnect・resync 後も snapshot で再試行可能な pending state に収束する。modal が開いて
いる間は Home、Closeup、terminal の背景入力を dispatch しない。

modal は端末の幅・高さの 4/5 に広がる（内幅 70〜120 桁、本文 18〜40 行。本文は上下 1 行ずつ背景を残す高さまで縮む）。
decision の title、prompt、option label/description、freeform は modal 幅で折り返す。表示域を超える editor の
内容は `PageUp` / `PageDown` で読み進め、`↑` / `↓` で選択肢・補足コメント・自由入力を表示順に移動する。
先頭と末尾では移動を止める。入力欄から選択肢へ上で戻ると元の選択肢へ移り、下書きとチェック状態を保持する。
選択肢は囲み枠や丸印を付けず、太字のラベルと説明・メリット・注意点を余白でまとめる。
単一選択はラベルの反転表示で選択状態を示し、補足コメントへ移っても送信対象の強調を残す。
複数選択は `[x]` / `[ ]` がチェック状態、`›` とラベルの強調が操作中の項目を示す。
説明は本文と同じ明るさで描く。補足コメント、自由入力、未回答一覧、送信前確認の回答は枠で区切る。
項目が表示域に収まる場合は全体を表示し、長い選択肢は先頭から読み進める。
本文が1行しか表示できない端末では、選択肢のラベル・質問タイトル・編集中の入力末尾を優先して表示する。
編集・送信前確認の PgUp/PgDn は表示域の行数以内で移動し、低い端末でも途中の本文を飛び越えない。
入力中の欄は独立した背景色と末尾の block caret で示す。空欄・幅いっぱいの入力・日本語の折り返しでも caret を表示する。
freeform を入力・削除・paste した場合は入力欄へ表示を移し、長い prompt や option の後でも入力末尾の caret を表示する。
単一選択でも送信するのは現在選択中の欄の回答である。自由入力から矢印で選択肢へ戻った場合は選択 ID を送信し、
自由入力の下書きは次に入力を再開するまで保持する。
選択肢がない自由入力専用の質問は、最初から自由入力欄にフォーカスする。矢印・Tab は入力欄を離れず、
選択肢への補足コメント欄や選択・切替の操作ヒントは表示しない。Enter で送信または送信前確認へ進む。

pending 一覧・回答 editor・送信前の確認画面の本文は mouse drag で範囲選択でき、離すと表示テキストを OS clipboard に
コピーする。modal の外枠や背景は含めず、複数行は表示行ごとに改行する。選択範囲はハイライトで残り、OS 標準の copy shortcut
（macOS: Command+C、Linux: Ctrl+Shift+C、Windows: Ctrl+C）で再コピーできる。コピーの結果は modal 内に表示する。
範囲未選択で copy shortcut を押しても clipboard は変更しない。本文下の余白に範囲コピー操作のヒントを表示し、
操作後は結果を表示する。本文が1行の端末でも選択内容と操作案内を隠さない。
結合文字・肌色修飾・旗・ZWJ を含む絵文字は見た目上の1文字全体をコピーし、ハイライトも途中で分割しない。
本文の折り返しと図の省略表示も同じ単位で行い、行末で絵文字の一部だけを残さない。収まらない絵文字は次の行へ送り、
省略表示では1文字全体を省く。ANSI style の境界が文字の途中にあっても省略位置を分割しない。
スクロール・resize・本文の編集・質問の切り替えで選択を解除し、paste は自由入力・補足コメントの入力先へ送る。
質問モーダルが前面でも project bar の操作を受け付け、本文の選択・コピーは利用者の操作として idle 時間をリセットする。

比較表・テキスト図がある質問は、最初に説明の先頭を表示する。表はセルを折り返して列を揃え、狭い画面では
列見出し付きの項目表示に切り替えて内容を残す。列見出しやセルの絵文字が列幅に収まらない場合も項目表示に切り替え、
見た目上の1文字全体を表示・コピーできる。図は空白と改行を保持し、`←` / `→` で横方向へ読み進める。
説明全体の縦移動には `PageUp` / `PageDown` を使う。補足の入力形式と上限は [MCP](07-mcp.md#tool-面) を正本とする。

`allow_comment` が有効なら選択肢の後に補足コメント、`allow_freeform` が有効ならその後に自由入力を並べる。
上下キーだけで各欄へ移動でき、Tab でも欄を切り替えられる。選択を変えずにコメントへ移る場合は Tab を使い、footer にもその操作を表示する。
文字入力・paste はフォーカス中の入力欄だけを編集し、選択肢の表示中に回答モードを切り替えない。
footer は回答の概要・件数と必要なキー操作を単色の控えめな文字で表示する。色付きのモードボタンは表示しない。
狭い画面では送信・戻る操作を優先する。未回答一覧には質問ごとの単一・複数選択・自由入力のみの種別を表示する。
コメントは任意で、選択 ID と一緒に送信する。自由入力を選んだときはコメント下書きを送らず、
コメント欄に `Not included with freeform`、footer に `custom answer only` と表示する。
`require_confirmation` が有効なら Enter は送信前の確認画面を開く。選択名・ID・補足コメント、または自由入力を
表示し、`Review · not sent` と回答件数・コメント有無でまだ送信していないことを示す。
Enter で送信し、Esc で下書きを保持して編集に戻る。PgUp/PgDn で長い回答も確認できる。
確認中の通常文字入力は回答を変更せず、送信時には期限などを再検証する。両 flag の省略時はコメント欄・送信前確認を表示しない。
自由入力の空欄や複数選択の件数不足には、入力・必要件数を具体的に案内する。
選択肢にメリット・注意点がある場合は、その案の説明の下に `Pro:` / `Con:` として表示する。
長文と改行は端末幅で折り返し、PgUp/PgDn で全項目を読める。ページ移動は現在の表示位置から最大8行で、
本文の表示行数が8行未満ならその行数ずつ進む。先頭・末尾で移動を繰り返しても、逆方向の操作はすぐに反映する。メリット・注意点は比較用の説明であり、それ自体は回答に含めない。
推奨案がある質問は、最初に対象の名前と推奨理由を表示し、選択肢にも `[recommended]` を付ける。
推奨案によってカーソル位置やチェックを変更しない。選択件数が指定された質問では、footer に現在の件数と
最小・最大件数を表示する。上限で別項目をチェックすると入力を保持したまま解除を案内し、件数不足の送信では
必要な件数をエラーとして表示する。推奨・件数の request 形式は [MCP](07-mcp.md#tool-面) を参照する。

複数選択では `↑` / `↓` で移動、`Space` でチェックの追加・解除、`Enter` で送信する。初期状態は未選択で、
チェック数と `[ ]` / `[x]` を表示し、未選択では送信しない。自由入力も許可される場合は上下キーで
自由入力欄へ移動し、現在の欄の回答だけを送信する。両方の入力内容は切り替えや同じ質問の snapshot 更新で保持する。
送信エラー時も入力を保持し、daemon の resolve confirmation を受け取ってから質問を閉じる。
回答確定前に取得した一覧が遅れて届いても、その質問を回答待ち・未読に戻さず、回答画面を再度開かない。
workspace を切り替えても、回答済みの質問を再び開かない。

質問一覧の `Tab` で、回答待ちの質問と `Answers awaiting receipt`（Agent の受信確認待ちの回答）を切り替える。
回答待ちの質問がなく保存済み回答だけがある場合は、Home header の `Saved answers (N)` から一覧を開ける。
保存済み回答は質問本文・選択・補足コメント・自由回答を読み取り専用で表示し、開くだけでは受信確認も破棄もしない。
依頼元 session の削除後もこの一覧から確認できる。`d` で破棄確認を開き、`Enter` で保存回答を破棄する。
確認中の `Esc` は回答を保持したまま戻る。破棄すると Agent はその回答を受け取れなくなる。
破棄確定後も、遅れて届いた一覧で保存済み回答を再表示しない。
保存済み回答は新しい質問の自動表示、未読件数、回答待ちの通知には含めない。

pending decision がある間、Home header の右上に Icons 設定に応じた bell または `!` indicator と
`Reply needed (N)`（N は回答待ちの質問数、狭幅時は `Reply (N)` → `!N` へ段階的に縮退）を warning 色（黄）で表示し、未読がある間は太字にする。新しい pending decision を resync で
観測すると、その直下の banner に owner（一覧と同じ表記）と decision の title（summary）を warning 色で表示する。
indicatorをクリックすると existing decision modal を開き、未読表示を既読にする。既読にしても pending の間は badge を残す。modal が前面の場合はベル・banner を含む背景入力を受け取らない。未読は TUI-local の
stable decision ID 集合であり、同じ snapshot の replay、reconnect、resync は再び未読にしない。decision が
resolve/cancel/expire で pending snapshot から消えると未読も消える。また、`Ctrl-O` を押して 2 打目を待機している間は Home footer 左端のモード名を同じ幅の反転色の `Ctrl-O …` バッジに切り替える。後続の操作案内の位置は変わらない。

OS 通知は [daemon の desktop notifications](05-daemon.md#desktop-notifications) が所有する。
TUI は質問の banner / badge / modal を表示し、OS 通知を重ねて送らない。
browser、external terminal の helper process は合成ルートの共通 reaper が上限付きで追跡し、
TUI thread では待たずに `try_wait` で非同期に回収する。追跡枠が満杯なら新しい helper は spawn せず、
既存の safe feedback として扱う。長寿命の external terminal launcher が残っていても、短命 helper の回収は
独立して進む。終了時は新規受付を止め、終了済み child を回収するが、起動中の外部 application は kill しない。

Home 背景の dim は各 ANSI span の reset（`0` / 省略形）と通常輝度指定（`22`）の後にも維持し、行末で必ず
reset する。入力を所有しない右ペインでは terminal 内 UI の focus 表現である bold、blink、reverse、背景色と
物理カーソル位置を抑止する。SGR の faint は背景色へ効かない terminal があるため、focus 行だけが明るく残る状態を
許さない。overlay は dim 済みの背景へ後から合成するため、modal 自身の style と可読性を優先する。

左 sidebar の marker は Home target 表示の正本である。Switch では selected cursor を stable identity から照合し、
それだけを選択表示として描く。Closeup から Switch へ戻った際の current target に緑の rail は残さない。Switch の cursor ではない
session / `+ new session` 行は dim の非アクティブ色で描き、selected session の Accent は
保つ。Closeup では session を Accent で描き、current session だけを太字にする。`+ new session` は
色付けされるときは常に Success（緑）で、accent（青）へは決して落ちない。cursor が乗る Switch の選択時は
Success の太字、Closeup は Success の非太字で描き、太字は Switch の選択時だけに限る。Switch で cursor が
乗っていない `+ new session` は上記の非アクティブ dim に従う（この dim だけが Success 色を上書きする）。この Success 色は
full sidebar 行・rail の `+`・右ペイン preview 見出しで共有する単一の役割決定であり、生の ANSI 色ではなく
意味的 palette 役割で描くため、theme を retune しても追従し accent（青）へは落ちない。Closeup では cursor を
描かず、current marker だけを残す。session cursor は Icons 設定に応じた rabbit または `>` と太字の名前、
`+ new session` は Switch で選択されていても chevron を描かない。cursor ではない current target は緑の `▎`
で示す。`+ new session` と pending
skeleton は current target にならない。名前・補足・marker は ANSI を閉じた表示幅で clip/pad するため、
CJK、結合文字、極小幅でも後続行の style や列幅を壊さない。

Switch で cursor ではない session の補足行は、相対時刻・PR・Git summary の意味色を保ったまま dim にする。各
ANSI span の reset 後にも dim を再適用するため、Git の色 span が続いても相対時刻だけが明るく
戻らない。cursor が指す session の補足行は、相対時刻・PR を dim のまま描く一方、Git summary の意味色を通常輝度で
描き、選択対象の Git 状態を非アクティブ行と区別する。Closeup の補足行は相対時刻を含めて通常輝度で描く。

Home controller の management input では、Switch の `Ctrl-A` は新規 session 作成フォームを開く。session 行を
選択中の `Ctrl-X` は force-remove 確認モーダル（既定は安全な `[ no ]`）を開き、確定時に `force: true, force_delete_branch: true` の `session remove` を送って未コミット worktree と
未マージ branch の両方を破棄する（daemon 側の branch 削除は
[5. daemon の session teardown worker](05-daemon.md#session-teardown-worker)）。safe remove を送らないのは、未追跡のビルド生成物と未マージ branch を持つ実作業後の session では
Git がほぼ常に拒否し、到達できる結果が `failed/delete` 行とその後の強制再試行だけになるためである。
plain `x` / `X` は session を削除しない。`+ new session`
行では削除しない。削除要求後は対象の `deleting` 行に cursor を表示したままにし、削除完了で行が消えた時点で
隣の surviving session（無ければ `+ new session`）へ移す。`deleting` 行での `Ctrl-X` は削除を再送しない。
選択中の row が daemon 診断済みの `failed/integrity` orphan である場合は、同じ `Ctrl-X` が
`purge_orphan: true` も加えた exact-target remove を送る。その他の lifecycle / failure stage、または overlay
表示中は purge を送らない。
`Ctrl-Q` は exit prompt を開く（離脱と終了の区別は
[workspace の離脱と終了](#workspace-の離脱と終了)）。Switch の `Ctrl-C` は何もしない。中断 Agent など入力先の live pane がない Closeup の `Ctrl-C` は終了確認を開き、連打では終了しない。live pane から離れた直後の最初の `Ctrl-C` は無視する。Closeup の generic terminal では、leader が
待機していない `Ctrl-C` は foreground command を割り込んで画面をクリアし、prompt を先頭へ戻す。Agent pane の `Ctrl-C` は Agent CLI へ通常の SIGINT として渡す。`Ctrl-Q` / `Ctrl-D` / `Ctrl-X` は global control chord として入力 owner に渡す。Closeup の `Ctrl-O o` は
Switch へ戻り、Switch 中の `Ctrl-O` は単体では mode を変えない。Closeup action modal が前面にある間の `Esc` /
`Ctrl-C` は modal だけを閉じて背面の Closeup へ戻る（live pane の有無に依らない）。overlay を開いて
いない Closeup の generic terminal 上の `Ctrl-O x` / `Ctrl-O Ctrl-X` は shell を終了するため、次の `terminal open` は終了済み terminal を再利用せず新しい prompt から始まる。前面 overlay は共通入力境界で
`Ctrl-C` / `Ctrl-Q` を route より先に所有し、通常は overlay に留まる。例外は `Ctrl-C` で背面へ戻る Closeup action
modal と、`Ctrl-C` を acknowledge として閉じる session 作成エラーだけであり、いずれも TUI の終了には伝播しない。

daemon 未登録の `.usagi/sessions/<name>` が見つかった場合は、attach 不能・remove 可能な `failed` recovery row として
sidebar に現れ、failure detail に actual branch、dirty、未統合 commit 件数を表示する。この exact orphan は `Ctrl-X` で
`--force --purge-orphan` 相当の回収を要求できる。削除に失敗した場合の再試行条件は
[5. daemon の session teardown worker](05-daemon.md#session-teardown-worker) を参照する。

左 sidebar は、実 session・`+ new session` の左クリックで cursor だけを移し、active session や mode を
変更しない。実 session は、同じ stable `SessionId` を 400ms 以内（境界を含む）にもう一度左クリックした場合だけ、
Enter と同じくその session を active target にして Closeup を開く。座標や表示順は同一性の判定に使わないため、
scroll や daemon snapshot によって同じセルの session が入れ替わっても Closeup を誤って開かない。
`+ new session`・mascot・footer はダブルクリックの対象外であり、それらへの click は直前の session click と
結合しない。modal と inline 作成中は背景の sidebar click を受け取らず、その前後の click も結合しない。daemon
snapshot で session 一覧を置き換えた場合も、置換前後の click は同じ `SessionId` が残っていても結合しない。

workspace の terminal 入力は、route・overlay・drawer・pane tab の有無にかかわらず、process-wide な
`LiveInputClassifier` が最初に分類する。pending な `Ctrl-O` prefix（leader）が次の入力を所有し、leader が無い場合は
`Ctrl-C` / `Ctrl-Q` / `Ctrl-D` / `Ctrl-X` を control chord として解決する。leader の follow-up は全 surface で
`Ctrl` の有無を同一視して下表のアクションに解決し、それ以外は消費する。tab 切替（`Ctrl-O [` / `Ctrl-O ]`、または2打目も `Ctrl` を押したままの
`Ctrl-O Ctrl-[` / `Ctrl-O Ctrl-]`）は reducer が所有するが、scroll・tab close・copy は
reducer に持ち込まず shell と `TerminalSession` が所有する（scroll offset・選択・feedback は shell 側の状態）。

分類後の入力所有者は tab の有無で決まる。tab が無い Closeup は management input が所有し、空の pane を
表示する。この状態では `a` が Agent、`t` が Terminal を直接起動し、`Enter` が action modal を開く。tab が 1 つ以上ある
Closeup では、leader 以外の入力を修飾キーを含めて live terminal への passthrough として扱う。

controller reducer path も同じ投影を使う。**tab を 1 枚も持たない** target の Closeup への遷移は overlay を
開かず、空の pane surface へ着地する。live PTY を持たない tab（interrupted Agent history）だけを
持つ target も tab surface へ着地するので、`Ctrl-O` の pane control はそのまま届く。最後の live tab が exit しても
tab が残っていれば action overlay へは戻らない。runtime は `PaneTabAvailability` を `LivePaneAvailability` より先に
sample するため、live pane を失った時点の判定は現在の tab 有無を見る。adapter は prefix の next / previous 結果を
`CtrlN` / `CtrlP` として reducer に渡し、reducer は pane 所有者へ tab selection effect を要求するだけで、tab
identity は保持しない。tab 巡回は live PTY の有無ではなく tab の有無で有効になる。

leader shortcut と action の完全な対応表は
[キーバインドの workspace 共通コマンド](11-keybindings.md#workspace-共通コマンド)だけを正本とする。
実装では入力分類器の実行可能 catalog から contextual help を投影し、同じ割り当てを view に複製しない。
この文書は route・overlay・drawer ごとの効果と所有権だけを記述する。

follow-up の letter は `a` / `b` / `d` / `g` / `n` / `o` / `p` / `r` / `s` / `t` / `v` / `w` / `x` / `z` である。
leader 後は 2 打目の `Ctrl` の有無を同一視し、semantic key と raw control byte のどちらでも同じ action に正規化する。
たとえば `Ctrl-O n` と `Ctrl-O Ctrl-N` はどちらも New、`Ctrl-O p` と `Ctrl-O Ctrl-P` はどちらも Pull Request になる。
`Ctrl-O` leader がない単体 letter は PTY へ送る。`?` / `,` / `[` / `]` / `{` / `}` / `↑` / `↓` / `End` も
leader が生きている間だけ予約する。
leader は 1 秒で失効し、その他の未知の
follow-up、key release、raw byte を含む次の入力を 1 件だけ握って捨て、その時点で必ず reset する。
auto-repeat は press と同じ follow-up として 1 件だけ解決する。ちょうど 1 秒の timeout 境界では leader は失効済みであり、単一 raw
control byte と semantic control event は同じ global shortcut に解決する。

Windows の `Ctrl+C` は terminal 出力を選択中なら copy とし、選択が無い場合は PTY へ SIGINT として送る。

## workspace terminal drawer

root scope（`session_id: None`）の generic Terminal は、managed session の Closeup や Agent-only の
[指示モード](#指示モードdirector-mode)には混ぜず、単独時は Home 全幅の下端から重なる workspace terminal drawer に表示する。
Home header の `[ ⌂ Shell ]` button、`Ctrl-O Ctrl-T`、または互換操作の `Ctrl-O t` で toggle し、閉じた状態から開く操作は root scope の
選択済み live Terminal tab が復元されていればその terminal へ再びフォーカスする。既知の live tab が無い場合だけ
`OpenTerminal` を発行し、daemon に live Terminal があれば同じ runtime を再利用し、無ければ新規に起動する。

drawer は root generic Terminal ごとに `Terminal 1`、`Terminal 2` …のタブを表示する。drawer 内の `Ctrl-O n`（または `Ctrl-O Ctrl-N`）は
`OpenTerminal(new)` で新しいタブを追加し、`Ctrl-O [` / `Ctrl-O ]` は root Agent を混ぜず terminal タブだけを
次 / 前へ循環する。tab の click も表示中の terminal-only index を stable tab identity へ解決して選択する。
`Ctrl-O x` は選択中の shell を終了してタブを閉じ、最後の terminal タブが無くなれば drawer も閉じる。
shell 自身が終了した場合も同じように最後のタブで drawer を閉じる。

generic shell の `Ctrl-L` は primary screen の retained scrollback、選択、scroll 位置を破棄し、入力行を viewport の
先頭へ戻す。その後も同じ control byte を PTY へ渡すため、readline は編集中の入力を先頭行へ再描画する。alternate screen は
アプリケーションが所有するため、TUI 側では消去しない。generic shell の `Ctrl-C` reset も割込み後に同じ clear を適用する。

drawer の通常高は Home の 55% とし、10 rows 以上 32 rows 以下へ clamp する。背景に必要な高さを残せない短い端末では
header の直下から下端までを使う。terminal viewport は border、title、footer を除いた drawer 専用 geometry で計算し、
`Ctrl-O z`（または `Ctrl-O Ctrl-Z`）は同じ border、title、tab、footer を保ったまま高さだけを画面いっぱいへ切り替える。
再入力で通常高へ戻り、選択 tab、scrollback、入力 sequence、terminal process は変更しない。
完成済みの Home frame の上へ合成する。背景 Home は header を除いて dim にするが、managed terminal の geometry と
attachment は変えず、全高 drawer に完全に覆われても維持する。`[ ⌂ Shell ]` と `[ ♛ Director ]` は同じ header layout で描画・hit-test し、
2 つの drawer は同時に同じ layer へ開ける。Director が背景を残す通常幅では workspace terminal drawer の右端を
Director の左端に合わせ、Shell と Director を左右に並べる。Shell の terminal viewport と PTY はこの狭い幅へ resize し、
Director を閉じると単独時の全幅へ戻す。選択 session の Agent pane は drawer 背景として通常の Home geometry を維持する。
Director が全幅へ縮退する狭幅では Shell をゼロ幅に resize せず、従来の全幅 geometry のまま維持し、
入力を所有する drawer を前面に描く（Director にフォーカスがあれば Shell の描画をスキップして Director だけを前面に描き、全高 Shell が背面に残っていても Home header の最上行を覆わない。Shell にフォーカスがあれば Shell を前面に重ねる）。
最後に開いた drawer が入力を所有し、もう一方の見えている panel をクリックすると、drawer を閉じずに入力を移す。
2 つの drawer の toggle（`Ctrl-O Ctrl-T` / `Ctrl-O t`、`Ctrl-O Ctrl-G` / `Ctrl-O g` と header button）は入力の所有と無関係に独立しており、開いている drawer は
閉じ、閉じている drawer は開いて入力を所有させる。入力を所有する drawer を閉じた場合は、残った drawer へ入力を戻す。
Shell drawer も Director と同じく Home の上に重ねる overlay であり、開閉で背景 Home の sidebar・pane を再 layout しない。
managed Closeup と root Agent/Terminal の各選択状態はこの切替で保持し、workspace terminal へ再びフォーカスしたときは
最後に選択していた terminal tab を開く。

workspace terminal drawer が入力を所有している間は selected root generic Terminal が keyboard、paste、scroll、selection、copy、link、pointer を所有する。
Director が後から入力を取得した場合も root terminal は描画と出力購読を継続するが、入力は受け取らない。
Director が重なっている間も、左側に見えている Shell の terminal viewport をクリックすれば同じ press で Shell へ focus が移り、
drag selection と OS 標準 copy shortcut を利用できる。各 drawer の title は入力所有側を `FOCUS` の reverse 表示、非所有側を
`click to focus` の dim 表示にして、keyboard と pointer の送信先を明示する。
`Esc` は shell へ送るため drawer を閉じない。drawer を閉じる操作は `Ctrl-O Ctrl-T` / `Ctrl-O t` または header button に限定する。
workspace open / daemon reconnect では live root generic Terminal を inventory から復元するが、drawer は自動で開かず、
明示的に開くまで背景で detached のまま保持する。root Diff は引き続き admission しない。

## 指示モード（Director mode）

root scope（`session_id: None`）の Agent へ指示を出し、session を作らせる面を**指示モード**（英語 / identifier は
`director`）と呼ぶ。この節が指示モードの名称と仕様の正本である。managed session の実作業を見る面
（[Closeup pane](#closeup-pane)）とは役割が異なり、指示モードは Home header の下から右端へ重なる drawer として現れる。

Director shell は `Organization` と `Director Console` を持ち、`New Conversation` から root Agent を起動する。
初回は Organization を表示し、drawer を閉じて再 open すると直前の route に戻る。
各画面は `Director / …` breadcrumb を表示する。Organization は Conversation 一覧と選択 Conversation の Agent / Session tree、
Console は選択した root Agent の PTY を表示する。provider 固有 ID、prompt、inbox 本文は表示しない。

Home header の右端には Unicode の chess queen を使う `[ ♛ Director ]` button を表示し、drawer title も
`♛ Director` とする。glyph は直接描画し、狭幅でも
Unicode display width による clip と hit-test を維持する。workspace identity は直上の project tab だけに表示する。
mode toggle、pending decision の notice badge、button は 1 つの
header layout が表示幅と click range を同時に計算する。そのため notice の有無や狭幅での clip があっても、
描画された button / badge と hit-test は同じ terminal cell を指す。

button の強調は mode toggle と同じ「入力 focus を持つ面がアクセント」の対比を基本としつつ、drawer を閉じている間も
バックグラウンドの委譲状況を見落とさないよう状態件数を compact に示す。root Director および Director 起点の委譲子孫 session
（人間が手動作成した session や `Deleting` 中の session は除く）に稼働中・待機中・失敗が無いときは `[ ♛ Director ]` を
選択されていない mode chip と同じ dim で描き、Switch / Closeup のどちらでも accent を持たない。稼働中（running / starting / creating /
initializing）があるときは `[ ♛ Director ·N ]` を accent で、応答待ち（waiting）または失敗（failed）があるときは
`[ ♛ Director !N ]`（`waiting + failed` 件数）を warning + bold で優先表示する。この集計は初回 workspace open と定期 refresh で
受け取る daemon の `session_list` snapshot（各 session の `agent_phase` と unscoped `root_agent_phase`）も反映し、
権限プロンプト等で `waiting` になった root Director や子孫 session を即時 `!N`（子孫 session は Organization tree でも `waiting` / `running`）として示す。drawer を開いたうち Director が focus を持つ
frame では件数付きラベルのまま accent + reverse になり、入力先が一意に読める。狭幅で mode toggle を落として button だけを
clip する場合も、描画幅と hit-test は同じ header layout を共有する。

button または `Ctrl-O g`（`Ctrl-O Ctrl-G`）は、Switch、managed-session Closeup、live pane のいずれからも同じ
指示モードの open/closed state を toggle し、close 中も Director route を保持する。drawer の通常幅は端末幅の 60% とし、
56 columns 以上 96 columns 以下へ clamp する。56 columns の drawer と 24 columns の背景を
同時に保てない幅では全幅へ縮退する。PR modal と同じ合成 overlay であり、背景 Home は header を残して ANSI span ごと dim にするが、
完全に隠れる managed terminal も通常の Home geometry と attachment を維持する。
Console の terminal viewport は drawer の border、breadcrumb、separator、footer を除いて計算し、
managed-session Closeup の right pane viewport とは別の pure geometry とする。背景に見えている managed Agent は
その通常の right pane viewport の幅と attachment、出力 poll を維持し、dim 表示中も live output を描く。

Organization は、root scope（`session_id: None`）の live / pending / interrupted Conversation 一覧と、
選択 Conversation の Agent / Session tree を表示する。Conversation が未選択なら tree を表示せず選択を促す。
tree は選択 Conversation が作成した session とその子孫だけを含む。
同じ親の子を `├─` と末尾の `└─` で区別し、上の階層に次の兄弟が続く位置には `│` を表示する。
作成者との対応が不明な session を別の Conversation に割り当てない（[所属情報の正本](10-session-roles.md#safe-projection-と非永続データ)）。
Conversation 一覧は選択行に追従する viewport を持ち、長い一覧でも選択行と Console を開く操作を表示する。
Agent / Session tree は `Ctrl-O ↑` / `Ctrl-O ↓` またはマウスホイールでスクロールし、`Ctrl-O End` で末尾へ移る。現在カーソル行には `› ` と強調色を表示し、子 session 行をクリックすると drawer を閉じて対象 session の Closeup を開く。
ホイールはフォーカス中の Director の本文内だけで受け付け、背景や Shell 上では tree を動かさない。
表示位置と総行数、表示範囲外の件数を示し、Conversation の切替時はその tree の先頭へ戻る。
親 session を削除しても保存済みの所属を使って生存中の子孫を表示する。tree の行を置けない高さでは resize を促す。
組織図の状態は session の作成中・初期化中・削除中・失敗を Agent の活動状態より優先して表示する。
利用可能な session は Agent の状態を表示し、Agent がまだ無ければ `ready` とする。
Shell と同時に開いている場合、タブ切替はフォーカス中の drawer にだけ作用する。
Shell にフォーカスを移しても、Director Console は選択中の Conversation とその中断理由を保持する。
generic Terminal は専用の [workspace terminal drawer](#workspace-terminal-drawer) に投影し、
Diff と Terminal pending/action は Director の restore projection と pane admission で拒否する。`↑` / `↓` は Conversation を
stable tab identity で選び、`Ctrl-O ↑` / `Ctrl-O ↓` / `Ctrl-O End` で Organization tree（Director root および子 session 行）を移動・スクロールする。`Enter` は Director root 行なら root Agent Console、子 session 行なら drawer を閉じて対象 session の Closeup を開く。Console だけが terminal view を描き、


drawer の開閉状態にかかわらず `Ctrl-O n`（または `Ctrl-O Ctrl-N`）、または `[ New ]` の mouse-down hit で
`New Conversation` を開く。合成ルートから注入された起動できる CLI
（[正本](#closeup-の-agent-cli-選択)）だけを
`claude`、`codex`、`agy` の順で picker に表示する。
設定済み default が候補ならそこを、なければ先頭候補を highlight するが、自動確定はしない。`↑↓` は循環選択し、
`Enter` は選択した CLI の explicit profile を確定する。`Esc` は保存済み Director route / selection と drawer open
状態を変えず picker だけを閉じる。候補が 0 件なら installation と Config の確認を促す
safe empty state を表示し、daemon request を発行しない。

live Agent の Director Console は managed session の Agent pane と同じ入力経路を使う。通常文字、IME の
確定文字列、paste、`Enter`、`Esc`、編集キーは追加の入力欄へ保持せず selected root Agent の PTY へ直接送る。
terminal selection / copy と `Ctrl-O` control は既存の live terminal contract を共有する。`Ctrl-O b` は PTY に送らず
Organization へ戻る。

Director を開いた状態で最後の live / starting root Agent が exit、close、launch failure、または authoritative restore により
消えても drawer と route は保持する。Console は safe failure / stopped detail を表示し、中断タブでは `Ctrl-O r resume · Ctrl-O b Org · Ctrl-O g close` の操作ヒントを示して `Ctrl-O r` での再開や `Ctrl-O b` での parent 復帰を案内する。
drawer 全体を閉じるのは `Ctrl-O g`、header button、またはOrganizationの `Esc` である。

picker の viewport は selection に追従し、候補が picker の行数を超える端末でも highlight 中の候補を必ず描く。
窓の外に残る候補は `↑ N more` / `↓ N more` へ畳むが、この indicator は候補と同じ行数を分け合うため、
両立できない高さでは候補行を優先して indicator を落とす。候補を 1 行も置けない高さ（Home header を含め drawer chrome が
8 行を占めるため Home 高さ 8 行以下、80x8 相当）では footer を `Terminal too short to choose` に替え、
`Enter` は launch を発行しない。表示されていない CLI が起動することはない。

picker の確定は fresh `OperationId`、`session_id: None`、選択した explicit profile を持つ既存 daemon Agent
launch path を 1 回だけ呼ぶ。TUI は argv / cwd / provider model path / secret を組み立てない。request 前に root
pending slot を 1 枚作り、同じ operation・semantic digest・root scope を持つ successful final の exact
`TerminalRef` と continuation だけを live conversation へ昇格する。operation が完了するまで New を fence するため、
double Enter、duplicate completion、reconnect replay は 1 request / 1 tab へ収束する。
root New の pending / completion は terminal の `workspace_id` と `session_id: None` を
`Target::Root` に照合してから root registry entry だけへ admit する。scope が一致しない completion は拒否し、
現在 active / selected な managed-session entry へ fallback しない。New を繰り返しても増えるのは drawer の
conversation だけで、managed Closeup の tab count・identity・selection は変わらない。

成功時は root `AgentTabIntent` の order への追加と新 conversation の selection を 1 回の CAS mutation で commit
してから pending slot を live にする。Starting 中に追加の Enter や戻る操作を消費しても、成功時は新しい
conversation を選択する。待機中に Shell へ入力を移した場合は Shell の選択と入力先を保ち、Director 側だけを
新 conversation に更新する。閉じた drawer を完了通知で開き直すことはない。
write / CAS / future-schema failure、profile rejection、daemon 不通、
wrong workspace / session / operation / semantic final は pending を失敗表示へ遷移させ、元の route・既存 conversation・selection・
terminal bytes を変更しない。daemon runtime が既に成功していて intent の commit だけが失敗した場合も、TUI は
local success を捏造せず、既存 intent contract の safe error を表示する。

coherent inventory は drawer が閉じていても root target の `AgentTabIntent` と reconcile し、保存済み order /
selection を準備する。保存済み exact ref が trusted live なら同じ `TerminalRef`、同 lineage が
resumable なら同じ slot の interrupted tab を投影する。inventory-only conversation は deterministic order で末尾へ
加え、消失した selection は同 slot より後の surviving tab、なければ先頭、conversation が無ければ empty state へ
縮退する。drawer 自体は observation から自動 open しない。

drawer open 時は root の selected live Agent を foreground attach し、drawer 専用 viewport geometry を使う。
選択中 Agent へ既存の ordered input / ACK、terminal-local な scroll / selection / feedback、copy / link を接続する。
drawer の背後にある managed-session selected live tab も read-only で attach し、覆われる範囲にかかわらず通常の right pane geometry と
live output を維持する。他の root tab と選択外の managed pane は detached background である。drawer close 時は root
subscription を detach し、右ペインに残る managed terminal の attachment を維持する。detach 中の terminal は別 pane の
geometry へ resize せず、**attach 自体がその pane の viewport を宣言する**。daemon は detach と一緒にその window の
[共有 viewport](05-daemon.md#共有-viewport複数-client-の-geometry) の要求を捨てるため、再 attach では毎回宣言し直す
必要がある（黙って attach すると、他 window の小さい viewport がその window の終了後も残ってしまう）。宣言は
attach request に載るので追加の往復は無く、`Resize` は pane の実サイズが変わったときだけ送る。
どちらの操作も PTY/process を kill / spawn しない。terminal coordinator は bounded cache に保持するため、同じ connection epoch
上の再 attach は `input_seq`、未収束 input fence、その後ろの queue、復号済み screen を引き継ぐ。cache から
eviction された terminal も attach 応答の `next_input_seq` を採用し、daemon ledger より前へ巻き戻さない。
connection epoch が変わった場合だけ sequence は daemon とともに 0 へ戻る。

interrupted tab は read-only で、open / reconnect / restore から provider resume を発行しない。利用者が tab click・
next / previous・Garden のうさぎで明示選択したとき、resume 可能なら既存の exact resume contract を実行する。
`Ctrl-O r` は選択済み tab の明示再試行にも使える。operation / source / relation / lineage / root scope / new exact
`TerminalRef` がすべて一致した成功だけを同 slot の live Agent tab へ置換する。drawer を閉じている間に応答した置換は
root background entry だけを更新し、managed foreground を奪わない。resume 不可の明示選択は削除確認を前面に出す。

drawer open 中は focus 中の Director route が sidebar、managed pane、Home header の別 action、通常の global action の入力を
所有し、それらへ key / click / pointer を伝播しない。Organization と New Conversation は management
surface であり、通常文字や `Enter` を背面の PTY へ送らない。Director Console だけが root Agent terminal input と
`Ctrl-O` tab controls を受理し、追加の入力 bar や command composer は持たない。`[ New ]`（起動中は `[ Starting… ]` の幅全体）の mouse-down は
drawer が先に消費し、同じ pointer gesture を背景 Closeup の click / focus / attach 選択へ fallthrough させない。picker 中や起動中の
button 再クリックは inert とし、launch は明示的な `Enter` だけが発行する。開閉は Home mode、selected cursor、active managed
session、managed pane の selected tab、terminal scroll / text selection を変更しない。既存 modal が前面にある間は drawer
shortcut と header button を受理せず、modal と drawer は同時に visible にならない。

Director Console が live Agent を attach している間の `Esc` は Agent CLI が所有し、PTY へ `0x1b` を 1 回だけ送る。
Console から parent route へ戻る操作は `Ctrl-O b`、drawer 全体を閉じる操作は `Ctrl-O g` または header button である。
Console が non-live の場合だけ `Esc` でも Organization へ戻る。Organization の `Esc` は drawer を閉じる。

New Conversation の `Choosing` / `Empty` と launch pending (`Launching`) は排他的な foreground input owner
である。この owner は picker の予約操作以外の keyboard / paste / terminal copy / pointer と、tab の選択・移動・
close・resume、terminal scroll を inert に消費する。したがって背後の root Agent PTY bytes、pane/tab state、scroll、text
selection、attach/detach は変化しない。terminal resize と backend/timer tick だけは owner を越えて通常の frame 処理へ進む。
Choosing / Empty の `Esc` は draft を破棄して開始前の exact Director route へ戻り、PTY へは届かない。launch pending の
`Esc` / `Ctrl-O b` は route を変えず消費する。開始前 route の操作 hint を残さず breadcrumb / waiting
body を表示する。pending operation と一致した launch 成功は Console へ進み、失敗は開始前の route を保つ。
Organization から起動した場合も、pending 中の追加 `Enter`・会話選択・tree スクロールは消費し、route と選択を変えない。

入力 context の優先順位と遷移は次のとおりである。

| 現在の context | 入力 | 次の context / effect |
|---|---|---|
| modal | drawer chord / button | modal を維持し、drawer は開かない |
| Organization | `Enter` / `Esc` | 選択 Conversation の Console（子 session 行なら対象 session の Closeup） / drawer close |
| Director Console（live） | `Esc` / 通常文字 / `Enter` | selected root Agent PTY |
| Director Console | DirectorBack | Organization |
| Director route | Director / header button | drawer を閉じ、route と背面の selection / focus を保持する |
| Director route | DirectorNew / `[ New ]` click | New Conversation。背景への effect は発行しない |
| New Conversation | `↑` / `↓` | provider 選択だけを循環する |
| New Conversation | `Esc` | draft を捨て、開始前の exact route へ戻る |
| New Conversation | `Enter` | root scope launch を 1 件発行する |

## Home frame loop と背景観測 lane

**描画スレッドは daemon を同期で叩かない。** Home の 1 frame は `非ブロッキング drain → 純粋な projection → draw →
入力` だけで構成し、daemon への request はすべて背景 lane が発行する。この不変条件は Home の 4 lane（decision /
session / PR / metrics）と、live terminal の
[背景 observation lane](#背景-observation-lane)（foreground poll pump / background inventory pump）に共通である。
Garden が前面にある間だけ動く
[inactive project の Agent 観測](#inactive-project-の-agent-観測)も同じ不変条件に従い、1 round ずつ detach した
worker が request を発行して frame は結果を drain するだけである。

Home の 4 lane はそれぞれ**専用の常駐 worker thread と専用の永続接続**を持ち、cadence は 250ms〜1s の範囲に clamp する。
worker は workspace を開いたときに 1 本ずつ起動して閉じるまで生存するため、frame が thread を作ることはない。

| lane | 観測対象 | primitive | cadence | 起動する契機 | cold-start |
|---|---|---|---|---|---|
| decision | 全 workspace の保留中の user decision | `UserDecision::ListAll` | 500ms。失敗中は 500ms から 8s 上限の指数 backoff | 最初の `RefreshDecisions` | しない |
| session | 他 client（MCP server / CLI）が変えた session lifecycle | `Session::List` | 1s。失敗中は 1s から 8s 上限の指数 backoff | frame loop 開始時の wake | する（高々 3 回） |
| PR | daemon が所有する session ごとの PR inventory | `PrBatch` | 1s。失敗中は 1s から 8s 上限の指数 backoff | 観測対象 session 集合の反映と PR modal の明示要求 | しない |
| metrics | mascot の daemon metrics | `Metrics::Snapshot` | 1s。失敗中は 1s から 8s 上限の指数 backoff | 最初の描画 | しない |

- **lane は駆動されるまで dormant である**。worker thread は composition と同時に起動するが、上表の契機で起こされるまで
  request も接続も発行しない。したがって composition を組み立てただけで daemon IO は起きない。
- **request rate は frame rate に比例しない**。idle な Home が生む daemon request は上表の cadence だけで決まり、
  接続確立は lane あたり workspace の生存中に原則 1 回（transport 断のあとの再接続のみ追加）である。
- **同種の未処理要求は最新 1 件に畳む**（coalesce）。lane の in-flight request は高々 1 件で、cadence 1 周期に何度
  refresh を要求しても発行される request は 1 件である。畳んだぶん、他 client が作った session の反映は最大で
  cadence 1 周期ぶん遅れる。これは受け入れる遅延であり、利用者自身の操作（作成・削除）は lane を待たず command 自身の
  結果で反映する。
- **順序は daemon の lifecycle revision で調停する**。lane の観測が利用者の command より前に始まって後に届いた場合、
  revision が古いので破棄する。どの lane が観測したかに関わらず最新の daemon 状態が勝つ。
- **session snapshot の受理は Agent inventory の再観測も要求する**。同じ lifecycle revision の snapshot でも、
  MCP など別 client が session 作成後に起動した Agent を専用 restore worker で取得し、sidebar・Garden・pane tab へ反映する。
  workspace の切り替えは不要である。観測中に届いた要求は追加 1 回に畳み、取得失敗中の backoff は維持する。
  古い revision・失敗・未着の snapshot は再観測を要求せず、再観測だけでは Agent を起動・再開しない。
- **cold-start の権限は session lane だけが持つ**。observation lane（decision / PR / metrics）は起動中の daemon へ attach
  するだけで、`bootstrap.lock` の取得も lifecycle subprocess の起動も readiness 待ちも行わない。session lane は attach に
  失敗したときだけ cold-start へ落ち、その回数は workspace あたり 3 回に bound する。いずれも背景 thread 上で起き、
  描画スレッドが subprocess や sleep を実行することはない。
- **tick と resize は inventory を触らない**。terminal の wake-up（tick）と端末リサイズはどちらも再描画の機会であって
  観測の機会ではない。frame loop はこの 2 つを別のキーとして受け取り、どちらでも lane を起こさないため、ウィンドウの
  ドラッグリサイズは 1 event につき 1 回の再描画だけを費やす。実サイズは frame 先頭の `term.size()` から読む。
- **観測対象の張り替えも effect である**。PR lane は「いまある session の集合」を観測するため、集合が変われば
  lane を張り替える必要がある。frame loop は key / pointer / tick と同じく、**daemon snapshot を還元して返った
  effect も dispatch する**（効果の出どころで区別しない）。session 一覧の変化が lane へ届くのはこの経路だけで、
  ここで落とすと workspace を開いた時点の session しか観測されず、あとから作った session の PR がどの面にも出ない。
- **明示要求は自力で回復する**。PR modal の要求は、対象 session が lane の集合に無ければ自分で加えてから起こす。
  観測対象でない session を要求しても答えが返らない、という行き止まりを作らない。
- **lane が応答しなくても frame は進む**。lane が hung / 不在でも frame loop は drain が空振りするだけなので、描画・
  入力・modal・quit は待たされない。
- **1 frame が取り込む completion は各 queue 128 件まで**とする。producer が大量の結果を一度に届けても残りは次の
  frame へ持ち越し、入力と描画を starvation させない。
- **失敗の表示は失敗の連続に対して 1 回である**。cadence ごとに notice を積まない。decision lane は失敗状態へ入った
  ときに 1 回だけ notice を出し、次に成功したらその抑止を解く。session lane の失敗は refresh を要求した完了経路の
  notice として 1 回だけ出る。metrics lane の失敗は直前の sample を保持して mascot をちらつかせない。PR lane の失敗表示は
  [PR modal と browser effect](#pr-modal-と-browser-effect) が正本である。
- **decision 一覧は全ページを揃えてから反映する**。[一覧取得の契約](07-mcp.md#user-decision)に従い、途中で一覧が
  変わった場合や通信に失敗した場合は直前の一覧と未読状態を保持し、次の観測で先頭から再取得する。

## frame 予算

frame loop は 16ms（約 62Hz）で回る。[背景観測 lane](#home-frame-loop-と背景観測-lane) が daemon への同期 request を
frame から追い出したのに続き、**ローカルのファイル IO と全画面の再構築も frame 予算から外す**。この節が、1 tick が
何を払い何を払わないかの正本である。

| 作業 | idle な tick で払うか | 決めるもの |
|---|---|---|
| lane の bounded drain（decision / session / PR / metrics / terminal / pane completion） | 払う | 毎 tick、各 queue 最大 128 件 |
| restore retry の admission、pane launch の投入、入力処理 | 払う | 毎 tick 無条件 |
| `.usagi/sessions` のディレクトリ走査 | 払わない | inline create フォームが開いているか |
| frame の構築と端末への diff | 変化した tick だけ払う | frame material が前 frame と異なるか |

**描画だけを skip する。** drain と admission は毎 tick 走るため、skip された tick でも lane の観測は取り込まれ、
restore の再試行は期限どおり始まり、キー入力は同じ tick で処理される。skip は入力から反映までの latency を増やさない。
Home の時計 material は分単位へ丸め、session membership の集合は workspace revision が変わったときだけ再構築する。
branch catalog の Git subprocess も Home の初回描画後に one-shot worker で読み、完了時だけ material を更新する。
worker は workspace-resident catalog port を共有せず、接続を持たない専用 adapter を factory から受け取るため、
Git が停止しても workspace の teardown と次 workspace の composition を妨げない。
mouse wheel の同方向・同一 cell の burst は terminal adapter が steps 付きの 1 input へ畳み、移動量を保ったまま
1 回の再描画で反映する。pointer が別 surface へ移った event は畳まず FIFO 順を保つ。

### create フォームの衝突ヒント

inline の `+ new session` フォームは、名前が既存の worktree と衝突することを daemon への往復より前に伝える。
その材料は `<workspace>/.usagi/sessions` の 1 回の `read_dir` である。

- 走査は**フォームが開いている間だけ**行う。閉じている間はディレクトリに触れず、ヒントは空である。
- フォームを開いた frame で 1 回走査し、開いたままなら**最大 500ms に 1 回**まで再走査する。
- 閉じるとヒントを捨てるため、開き直しは cadence 窓の内側でも必ず走査し直す。
- ヒントは best-effort である。開いている間に他 client が作った worktree を取りこぼしても、**作成を拒否する権威は
  daemon 側**にあり、送信時に改めて検査される。

### frame material と再描画の判定

再描画するかどうかは、**renderer の入力（frame material）を前 frame のものと比較して**決める。「何かが変わった」を
イベントごとに手で立てる dirty flag 方式は取らない。material が等しければ frame も等しいという等式が成り立つのは、
**renderer が material 以外の値を読まない**からである。この規約のために、`render_home` は実時計を自分で読むのを
やめて呼び出し側から受け取る。renderer に新しい入力を足すときは material にも足す。
session 行の material は workspace の観測だけでなく、お気に入りと[メモの保存結果](#session-memo)も含める。

| 面 | material |
|---|---|
| Home | 端末サイズ、`HomeProjection`（reducer state・session 行・metrics・git 差分・live terminal 出力・pane tab・overlay modal・create pending）、quit 確認、create / Agent / terminal 起動失敗 dialog、秒単位に丸めた現在時刻 |
| Welcome / Open / New / Config | 端末サイズと、その画面のフォーム |

**時刻も material である**。sidebar の session 行が出す相対時刻（`now` / `3m ago`）は実時計に依存するので、時計を
material に含めないと idle な Home で表示が止まる。丸め単位は 1 秒で、相対時刻の最小粒度（分）より細かいため遅れは
生じず、時計だけを理由とする再描画は最大でも毎秒 1 回である。entry 画面が受け取る時刻は起動時に固定した値なので
material ではない。

entry 画面は時間駆動の要素を持たないため、idle な tick は**一切描画しない**。Home には
[mascot](#sidebar-mascot) の瞬きがある。うさぎは 6 tick 周期だが見た目は 3 種類（休み・瞬き・耳）しかないため、
material は同じ見た目の tick を 1 つに畳む。瞬きの間隔は畳む前と変わらず、idle な Home の再描画は約半分になる。
除去や pending tab のように毎 tick 動くアニメーションが画面にある間は畳まず、従来どおり毎 tick 描画する。

modal（workspace config、config の save wave）は frame loop の外から端末へ直接描くため、戻った直後の tick は
material にかかわらず必ず描き直す。

## Session sidebar rows

Home sidebar は `session* → + new session` の順序と stable session identity を保つ。作成 action は
1 行、各 session は固定 3 行（1 行目 まとめ / 2 行目 変更履歴 / 3 行目 Agent）で描画する。`main` 行・root divider・`Sessions` 見出しは表示しない。session が
0 件なら `+ new session` が唯一の selectable row となる。作成中の skeleton は `+ new session` の直前に置く。session の 1 行目は cursor / active marker、表示名、常に幅を
予約する note icon に加え、daemon projection に assignment がある場合だけ `◆ Manager` / `● Worker`（独自roleは `• role-id`）を描く。Director の直下には字下げを付けず、session の子には `└─` と深さに応じた字下げを表示名の前へ置く。既定では子孫は親の直後にまとめ、同じ親を持つ session と最上位の session 同士は snapshot の順序を保つ。キー操作の移動順もこの表示順と一致し、更新時は選択中・操作中の session identity を維持する。親が一覧に存在しない session は最上位に表示する。role icon と階層は表示専用で、attach / remove の可否は従来どおり lifecycle capability だけから決める。
Switch では選択中 session を上下に並べ替えられる（[キーバインド](11-keybindings.md#workspace-画面)）。並べ替えは1行単位で、親子関係を変更せず手動の表示順を優先する。選択中・操作中の identity は変わらず、`+ new session` 行は末尾に固定する。手動順は並べ替えのたびに workspace ごとに保存し、daemon 更新、project 切り替え、TUI の再起動後も維持する。削除された identity は取り除き、新しい identity は末尾へ追加する。手動順が未設定の workspace は既定順で表示する。

予約する note icon を表示する。note icon は既存の text overlay を開く入力を増やさず、内容の有無だけを示す。

2 行目は daemon snapshot の `last_active`、または旧 record の `created_at` を基準に、`now`、`12m ago`、`3h ago`
のような相対時刻で表示し、dismissed でない PR があれば先頭の PR 番号と残り件数を続ける。Git の検査が完了した session は、remote の既定 branch（`origin/HEAD`）を優先した base との差分として `↑ahead ↓behind + added - removed` を続ける。base branch 名は表示しない。追加数は緑、削除数は赤で描く。相対時刻・commit 差分・追加数・削除数は、表示中の全 session で共有する固定幅の列に配置する。検査は sidebar の描画とは別スレッドで行い、完了後は 1 秒以上あけて現在の session 集合を再検査する。未完了・取得不能・意味を持たない base branch 自身の状態は表示しない。PR title の解決はこの行の前提にしない。snapshot に無い
session は selected / active を surviving session、または `+ new session` / active なしへ縮退させる。空一覧でも作成 action は残る。作成に失敗した `failed` session は
Danger 表現で `failed` タグとその失敗理由（daemon の安全な `failure.summary`）を 2 行目に表示し、使用可能な行と区別する。
削除に失敗した session は赤い session 名と `remove failed` だけに縮め、backend の詳細を sidebar へ出さない。

3 行目はその session に属する Agent の状態を示す。Agent 1 体につき記号 1 つを注目順
（入力待ち・中断・ターン失敗、次いで `running → ready → interrupted → sleep → idle → done`）に並べ、同順位の tie-break を stable
`AgentRuntimeId` 順にするため、phase が変わらない限り並びは frame をまたいで動かない。記号の右には
`1 wait · 2 run` のように phase ごとの件数を置き、幅が足りない場合は件数だけを落として記号列を残す。
記号も置けない幅では、描けなかった Agent 数を `+N` に畳む。Agent を 1 体も持たない session は `—` を出し、
「0 体」と「まだ観測していない」を同じ空行に潰さない。行の順序・記号・語彙は
[Session Garden](#session-garden) の plot と共有し、両者は同じ投影を読む。この投影は controller が観測した
runtime-local phase に、最新の coherent Agent inventory を重ねたものである
（重複する `AgentRuntimeId` は、daemon が報告した phase をそのまま保つ runtime-local phase を優先する）。
どの runtime を数えるかは inventory が決め、[区画とうさぎ](#区画とうさぎ) と同じ規則で
tab を持たない runtime は数えない。色は phase そのものの
情報なので cursor 行では落とさず、cursor でない Switch 行だけを 2 行目の Git 列と同じ規則で行ごと沈める。

行数は Agent の有無で変えない。pointer の hit-test は row 種別だけから行数を導き、view が重ねる daemon
inventory を知らないため、Agent に依存した行数は click を 1 行ずらす。使用できない session（`failed`・削除中）も
同じ 3 行を占める。

Switch で `+ new session` を選び Enter（または `t`）を押すと、その行が `+ new: <name>` の
inline 入力欄へ置き換わる。置き換わった入力欄でも `+ new` affordance は静的な `+ new session` と同じ
Success（緑）で描き、入力中の名前と block caret は白で描く。新規 session 作成の affordance、入力欄、作成中
skeleton には Accent（青）を使わないため、静的行から入力欄へ移っても affordance の緑が途切れない。
入力欄はその行が入力を所有しているため、選択を表す `>` chevron は描かず、空のマーカー列で affordance を静的
ラベルと揃える。名前を入力して Enter を押すと通常の `session create <name>` と同じ daemon
request を非同期に開始し、完了まで行の直前に 3 行の skeleton を表示する。skeleton の activity glyph、session 名、Agent placeholder は Success（緑）で同じ
左から右へ流れる低速の wave で描き、静的な点滅にはしない。daemon が同一 `OperationId` と revision を持つ `session.created`
完了 hook を返したときだけ、skeleton をその response 内の snapshot row に置き換えて loading を終了する。IME に依存しない `Ctrl-A` も
同じ inline 入力を開く。`Ctrl-A` は選択カーソルも `+ new session` 行へ移動する。Esc は入力を取り消す。作成は名前、read-only base branch picker、read-only role picker を受け取り、profile / model は指定せず daemon の workspace default policy に委ねる。base picker は local branch と remote-tracking branch を `local:<name>` / `remote:<remote>/<name>` と表示し、remote の symbolic `HEAD` は `remote:<remote>/(default)` と表示する。Config の Base branch が現在の inventory にあればそれを、なければ現在 checkout 中の local branch を初期選択する。remote の `HEAD` 以外の symbolic alias は候補に含めない。
`↑↓` で base、`Tab` / `Shift-Tab` で role を切り替える。候補があるときは未指定でも `role: (none)  (Tab)` を表示する。
daemon へは選択した fully-qualified ref と role ID だけを送る。branch inventory または role catalog を読めない場合は対応する picker を空に縮退させ、base が空なら従来どおり `HEAD` を使う。
[セッション名の規則](01-overview.md#session-command)に反する文字や長さ、daemon snapshot に表示中の session や read-only に検出した `.usagi/sessions/` の既存 worktree との重複は、入力中に caret 行の下に error として表示する。空の名前は Enter 時に error を表示する。
未マージ branch の安全な削除に失敗した session も `failed` 行として snapshot に残るため、その branch が所有する名前には入力中から `session name already exists` を表示する。error は caret 行と同じ 1 行に詰めて末尾を切り捨てるのではなく、sidebar 幅（`unicode-width` 準拠の表示桁数）に合わせて caret 行の**下へ折り返して**表示するため、CJK を含む長い安全文でも切れずに読める。折り返した行数は `+ new session` 行の高さ計上（viewport の scroll 起点と footer）と一致させ、error が伸びてもレイアウトがずれない。これらは local validation で daemon へ送る前に弾き、入力（draft）は失わないので、error を直して再送できる。local validation の error（入力に付随）と、daemon が受付後に作成を拒否したときの表示は別物として扱う。前者は入力欄の直下に出し、後者は下記の作成失敗 dialog で安全な message だけを提示する。
作成 request の受付後、完了まで入力がなければ、作成された session を選択して Closeup へ移る。完了前に入力があればこの自動遷移を取り消し、
作成完了後もその時点の操作 surface を保つ。`+ new session` の入力欄に `pr#<番号>`、`issue#<番号>`、または `https://github.com/<owner>/<repo>/(pull|issues)/<番号>` を直接入力・貼り付けすると、通常の名前の代わりに GitHub PR / Issue 起点のセッション作成として daemon へ送られる（Overview の `session create [<name>] [--pr <ref> | --issue <ref>] [--role <id>] [--base <ref>]` からも同じ経路で実行できる）。PR 起点時は daemon が PR head を取得して base とするため base picker の選択は使わず、Issue 起点時は選択中の base をそのまま使う。取得・検証・初期メモ投入の正本は [5. daemon#session tree と ignore rules](05-daemon.md#session-tree-と-ignore-rules) を参照。
完了 snapshot は sidebar row と daemon-issued session ID を同時に置換するため、`a` のような短い名前も
表示名ではなく stable ID で後続の Agent / terminal request を送る。snapshot の schema が不正な場合は raw
IPC body を画面やログへ出さず、安全な error を画面に表示して `<data dir>/logs/error-YYYY-MM-DD.log` に schema
error を記録する。

daemon が受け付けた作成 request がその後に失敗したときは、Home 背景を残す confirmation/dialog style の
error modal で安全なメッセージを提示する。表示するのは安全化した safe message だけで、raw protocol /
internal / secret detail、path、stdout / stderr は画面に出さない。失敗種別ごとの固定文と `error_id` だけを表示し、
raw detail は TUI state に保持しない。その safe message は dialog 幅に合わせて折り返し、途中で切り捨てず全文を
表示する（box は行数に合わせて伸びる）。折り返しは左の 2 桁 indent と同じ幅を右にも確保するため、枠いっぱいに
折り返した行でも枠の左右の内側余白は対称に保たれる。この dialog は skeleton・pending row を片付けたうえで開くため、
`Enter` / `Esc` / `Ctrl+C` で閉じると Home（Switch）へ戻り、作成入力や中途半端な作成状態を残さない。作成
フォームなど別の overlay が前面にある間に失敗が届いた場合は、その overlay を壊さず従来どおり notice へ退避する。
これは入力段階の inline validation（未受付の名前を行の下に error 表示する挙動）とは別で、dialog は受付後の
daemon 失敗だけを扱う。

作成完了では要求名と daemon snapshot の session ID の対応を照合する。別クライアントが同時に追加した
session を今回の作成結果として選ばず、対応する identity が欠ける・重複する応答は失敗として表示する。

session create / remove / refresh の backend admission は workspace ごとに容量 1 とし、内部 queue は持たない。cleanup queue も
daemon command を並列投入せず、直前の remove が消えた authoritative snapshot を受け取ってから次の1件だけを送る。先行 command の
worker が daemon port を所有している間に届いた 2 件目は backend action を開始せず、create なら要求 token に対応する
失敗 `OperationResult`、remove / refresh なら安全な Busy notice を即座に 1 件返す。したがって 2 件目の skeleton や
pending overlay は残らず、実行順序・queue cancel policy は発生しない。worker panic は安全な失敗 completion に変換して
admission を回復し、遅延・順序外の worker completion は command 世代で fence して現在の pending 表示を上書きしない。
workspace を離れた場合は実行中の daemon operation 自体を取り消さず、worker は completion 経路を 1 回完了して終了する。
completion の受け取り口は 1 つの workspace composition ではなく project deck が持つため、project を切り替えても completion は失われない。
admission はこの deck-level lane が workspace ごとに 1 件として持ち、composition をまたいでも同じ workspace の 2 件目は Busy になる。
離れている間に完了した場合は、その安全な outcome を当該 workspace へ持ち越し、同じ workspace を再び開いたフレームで提示する。
create の成功は作成された session を名指す notice を出し、row が無通知で現れることはない。create の失敗は上記の作成失敗 dialog を開く
（前面に別の overlay か workspace drawer があれば従来どおり notice へ退避する）。daemon が `Ok` を返しても新しい session を返さなかった場合は、
滞在中と同じく失敗として扱う。remove / sleep は成功なら説明すべき表示が残らないので破棄し、失敗だけを安全な notice として提示する。
持ち越した outcome の提示は、そのフレームの Closeup 復帰と Garden visit の**後**に行う。どちらも overlay を閉じる event を適用するため、
先に提示すると開いた dialog を同じフレームで消してしまう。
再び開いた composition はその workspace がまだ実行中の command をそのまま引き継ぐため、遅れて届いた completion が stale として捨てられることもない。
引き継いだ command がまだ実行中なら**作成中 skeleton と削除中 skeleton を同じ対象で描き直す**ので、戻った直後の sidebar に実行中である手掛かりが残る。
引き継いだ command の完了は、開始した composition の reducer sink がすでに閉じているため、skeleton を消すと同時に上記の持ち越し経路で提示する。
したがって skeleton が黙って消えることはない。次に開く workspace は factory から fresh port を取得する。
なお lane は project deck と同じ寿命なので、deck 自体を抜けて project 一覧へ戻ると持ち越しは失われる。

GIF はこの projection に含めない。sidebar は read-only の Git summary だけを表示し、変更の詳細閲覧は [Git diff](#git-diff) modal で行う。既存の Closeup / overlay の入力所有者と操作を維持する。

狭幅では cursor / active marker、表示名、note icon を優先し、補足行を ANSI-safe・Unicode display width 準拠で
clip する。viewport は session ごとの 3 行 footprint を使い、mascot の予約より選択中 row を優先する。作成中
skeleton は session 行と同じ 3 行として、選択できる row の予算の外に確保する。

## Session memo

Switch の利用可能な session 行で `n` を押すと、右ペイン上部のメモ枠を同じ位置・幅の編集枠に切り替える。
編集時は本文・保存状態・操作案内のために枠を下へ広げ、選択中の session 名をタイトルに表示する。
右ペインが狭い、または高さが足りない場合は中央の編集モーダルを使う。
既存本文を直接編集し、`Enter` は改行、矢印はカーソル移動、貼り付けは複数行に対応する。
タブは画面上では 1 セルとして表示し、保存時は元の文字を保持する。
`Ctrl-S` は保存成功後に元の Switch 行へ戻る。保存中は入力と再送を止め、失敗時は本文を保持してエラーを表示する。
編集を始めた時点からメモ本文が変更またはクリアされている場合は、書き込まずに保存済みの本文の抜粋またはクリアされたことを表示する。
下書きを保持して `Keep editing` を初期選択し、`Discard` は下書きを破棄して閉じる。`Overwrite` を選んで確定した場合も、
確認中に本文が再び変わっていれば、最新の内容で再確認する。保存時に対象の session が利用できなくなっていた場合は、
確認を閉じて下書きとエラーを表示する。todo や decision だけの更新は競合とせず、そのまま保持する。
読み込み失敗時は `Enter` で再試行でき、読み込み完了前の保存は受け付けない。
`Esc` は未変更なら閉じ、未保存変更があれば Save / Discard / Keep editing を選ぶ。
`+ new session`、作成失敗、削除中の行は編集対象にならない。

Switch は選択中の session のメモを右ペイン上部のタブ直下に、枠付きのプレビューとして最大 3 行重ねて表示する。
本文は通常の明るさで表示し、背後の端末プレビューを dim にする。表示・編集中とも長い行を表示幅で折り返す。
プレビューは折り返し後の最大 3 行を表示し、編集時はカーソルのある行が見えるよう縦にスクロールする。
折り返しは表示だけに適用し、保存する本文へ改行を追加しない。
空のメモはタブ下の余白に `n: add memo` の案内だけを表示する。
端末以外のプレビューでは Agent の状態・エラー、読み込み表示をメモの下に配置する。
高さが足りないときは状態表示を優先してメモを省略する。
note icon はノート形で、Icons の Text 設定では `▤` を使う。
プレビューは入力を持たない表示レイヤーで、メモの有無によって PTY の
サイズを変えない。Closeup では `Ctrl-O s` で active session のメモを明示的に開く。

TUI と MCP の `session_note_get` / `session_note_update` は同じ scratchpad を使用する。
枠には agent との共有メモであることを明記する。agent が MCP から保存した内容もここに表示される。
メモと session 表示名の更新では、`state.json` の `updated_at` を保存順に進める。複数の処理が同じ時刻を取得した場合や、
時刻の取得順と保存順が異なる場合も、Switch は保存直後のプレビューを後から保存されたメモに更新する。
保存先と認証境界は [MCP の scratchpad](07-mcp.md#session-scratchpad) を正本とする。

## Overview と modal

前面に入力 modal / drawer がない Home では `?` で、現在の surface が受理するキーボードショートカットを表示する。
live pane は通常の `?` を PTY へ渡し、`Ctrl-O ?` で同じ Keyboard help を開く。Help は読み取り専用の最前面 input owner
として背面への入力を止めるが、daemon 更新と terminal 観測は継続する。Overview / Closeup palette が既に開いている場合の
plain `?` は filter / command line の文字入力として扱う。全画面の Help alias と表示内容は
[11. キーバインド](11-keybindings.md#全画面共通)を正本とする。

Overview palette の Tab は選択中のトップレベル command を補完する。`session` の第 1 引数は
登録済み subcommand の一意な prefix を補完する。`cleanup` の追加により `session c` は曖昧なので入力を変えず、
`session cl` は `session cleanup`、`session cr` は `session create` になる。未知または曖昧な prefix は入力を変えない。

Config の `Modal mode` は Overview と Closeup の command surface に共通して適用される。`Action` は
入力欄を command filter として使い、`↑`/`↓` で候補を選択して Enter で実行する。`→` は選択した
command の subcommand picker を開き、`←` は閉じる。Closeup の候補は選択位置に追従してスクロールし、footer を残す。`Prompt` は入力した command line を Enter で解釈・実行する。
`config` は引数を取らず、現在開いている workspace の Config を Agent / Environment / Base branch / Session setup / Cache cleanup / Memory の overlay modal で開く。
`artifact` は [workspace と全 session の生成物一覧](#artifacts)を開く。
`garden` は引数を取らず、[session garden](#session-garden) を手動で開く。Garden を描けない
64 桁未満または 14 行未満の端末では Home を覆わず、必要な最小サイズを notice で示す。
`roles [workspace|global]` は [`roles.toml`](10-session-roles.md#rolestoml-の設定例) のエディタを開く。
`←→↑↓`・`Home` / `End`・`Backspace` / `Delete` で書記素単位で移動・編集し、`PageUp` / `PageDown` で 1 ページ移動する。
`Ctrl-S` で設定を検証して保存する。通常の保存後はカーソルとスクロール位置を維持し、検証に失敗した場合は下書きを残してエラーを表示する。
保存中は `Esc` を含むキー操作を受け付けない。未保存の変更があるときに `Esc` で閉じるか `Tab` / `Shift-Tab` で設定先を切り替えると、`Save / Discard / Keep editing` の確認を表示する。
`clean` は daemon lifecycle に紐付かない managed worktree / `usagi/*` branch と、dispatch run が既に failed なのに pre-spawn の `reserved` runtime だけが残った Agent reservation を dry-run で数える。daemon restart がその予約を `reconcile_required(identity_unknown)` へ変換した場合も同じ候補として数える。`clean --apply` は merged branch と clean worktree だけを削除し、dirty worktree、unmerged branch、失敗済み Agent reservation は `clean --apply --force` の二重の明示がある場合だけ回収する。Agent reservation は matching `OperationId` の dispatch run が failed、runtime が `reserved` または `reconcile_required(identity_unknown)`、process identity が未設定、という全条件を daemon が再確認し、running runtime や process identity を持つ曖昧な runtime を候補にしない。処理は workspace fence を保持する daemon 内で inventory と lifecycle を再照合して実行し、途中で session が active になった Git resource には作用しない。active daemon は保持中の全 workspace へ同じ non-force cleanup を 5 分ごとに適用するため、merged branch と clean worktree は手動実行なしでも回収される。dirty / unmerged resource と失敗済み Agent reservation は自動回収せず、引き続き明示的な `clean --apply --force` を必要とする。棚卸しする repository の決め方（mirror 構成の nested repository を含む）は [orphan Git resource の棚卸し](05-daemon.md#orphan-git-resource-の棚卸し)が正本である。
`session cleanup` は session として登録中の worktree を対象にする別の操作である。resident PR lane の snapshot に dismissed でない PR が1件以上あり、そのすべてが Merged、Agent phase が absent または done、daemon lifecycle が remove 可能な session だけを queue に並べる。Space で個別選択、`a` で全件選択、Enter で開始し、Esc は queue を閉じる。各 remove は force を付けず、daemon の削除結果から対象 `SessionId` が消えた snapshot を受け取った場合だけ、選択済みの次の identity を再検証して送る。PR が open / closed へ変わった row、Agent が再開した row、削除不能になった row は dispatch 前に候補から外す。dirty worktree、未マージ branch、稼働中 terminal など daemon が拒否した場合は安全な notice を queue に残して自動継続を止める。
`restore` は引数を取らず、daemon の [`DaemonRequest::RestorePlan`](04-ipc.md#generic-terminal-request) を読み取り専用で取得して **Restore Plan modal** を開く。modal は workspace root と各 session に残る interrupted / sleeping Agent と interrupted generic terminal を一覧し（利用不能 session に属する項目は `resumable: false` として表示を残し最後の画面を確認できる）、永続化済み screen checkpoint の有無を `[screen]` で示す。開いただけでは一切起動せず、`Space` で個別選択、`a` で resume 可能な項目を全選択・全解除し、`Enter` の明示確定で選択済み項目ごとに独立した `OperationId` を割り当てて個別に resume（Agent は `ResumeAgent`、generic terminal は `ResumeTerminal`）を実行する。一部が失敗しても他項目の結果を保持し、失敗項目は `Enter` で新しい `OperationId` により再試行でき、`r` で最新 plan を再取得する。
Global Config で保存した Modal mode は、次に開く Overview / Closeup から新しい選択方式が反映される。Terminal PTYs は次の daemon 起動から反映される。Memory の
MCP公開設定は [MCP server の設定反映](07-mcp.md#tool-面) に従い、MCP再接続後に反映される。

`session create <name>`、`session list`、`session overview`、`session resume <name>`、`session sleep <name> | --all`、`session keep-alive <name> [--off]`、`session cache [--apply | --status]`、`session remove <name> [--force]` は
Overview の実行 port を通じて daemon IPC request になる。この実行 port は起動経路に依存せず、
Welcome→Open・Welcome の再開・direct な Workspace entry のいずれで開いた workspace でも同じ
daemon-authoritative な port を通る。screen graph は workspace 起動ごとに port を新しく生成し、
daemon の snapshot revision を workspace 間で持ち越さない。remove の target は command の name に限定し、
現在選択中の session record や root を暗黙に使わない。daemon が request を受理できない場合は、
modal に安全な error を表示する。

`session list` は Home の一覧を更新する。`session overview` は作業中の workspace の変更をバックグラウンドで一度集計し、
session ごとの変更パス数・lifecycle・Agent の状態と、複数の session が変更したパス・該当する session 名を表示する。
変更数を取得できなかった session は `unavailable` と表示し、[重複パスの集計](04-ipc.md#managed-session-request)から除く。
読み込み中も `Esc` で閉じられる。閉じた後に届く結果は破棄し、Home の一覧と選択を維持する。

Overview の `daemon` は workspace の daemon status modal を開く。modal は最新の metrics observation と
daemon-authoritative な session projection を使い、health、CPU / peak RSS、接続 client 数、managed session の
running / waiting / failed 件数、Agent concurrency の使用中 / 上限、workspace 全体の Agent runtime inventory を
一画面に表示する。health の次の行は daemon process の build（`daemon v<version> (<commit>)`。commit を持たない build は
`daemon v<version>`、version を持たない build は `daemon unknown build`）で、metrics の `build` を正本にする。この TUI の build と異なれば warning 色で `≠ client v<version> (<commit>)` を続け、更新後に旧 daemon が
残っていることを示す。build を報告しない daemon と metrics 未取得のときは `daemon build —` と表示する
（比較規則は [5. daemon](05-daemon.md#行頭の-version-は-client-の-build-である)）。runtime は root または stable `SessionId` で結合した session label、状態、表示専用の短縮 runtime ID を持つ。
対応版の daemon では、稼働中の Agent のうち再開情報の検証を通った件数を `resume ready` に示す。
再開情報が足りないタブを先頭にし、`hook`、`MCP`、`ID` の観測済みを `+`、未確認を `?`、
再開のためのメタデータ検証結果を `ready` または `check` で表示する。タブは短縮 runtime ID と session 名で識別できる。
modal を開くたびに既存の coalesced restore lane へ新しい coherent inventory を要求し、取得までは待機表示にする。
一覧が表示域を超える場合は収まる先頭行と残件数を表示する。値は診断専用であり、
launch admission や ownership の判断には使わない。metrics 未取得と Agent concurrency 未報告はそれぞれ
`waiting for daemon observation` / `unreported` と表示し、Agent inventory の初回取得前も待機表示にして idle と読み替えない。

同じ modal は `Start` / `Restart` / `Stop` の lifecycle action を持つ。`↑` / `↓` / `←` / `→` / `Tab` / `Shift-Tab` で選択し、
Enter で 1 件だけ非同期に実行する（ただし `Stop` は実行前に `[ yes ] / [ no ]` の確認モーダルを挟み、既定選択は `[ no ]`）。`s` / `r` / `x` はそれぞれ Start / Restart / Stop 確認の直接 shortcut である。
処理中は二重送信と選択変更を抑止し、workspace identity・action・TUI-local token が一致する completion だけを結果として表示する。
Stop により接続先が消えても lifecycle 操作は daemon IPC connection そのものに依存しないため、modal に留まって
Start を実行できる。metrics と inventory の observation lane は daemon を cold start せず、復帰後に再接続する。

modal の action は常に non-force である。Restart は live runtime を保持する seamless rollover を試み、Stop は live
Agent / terminal があれば daemon 側で拒否される。live PTY を破棄し得る `--force` は誤操作できないよう CLI にだけ残す。
live Agent の枠は対象 tab で `Ctrl-D` により Agent を終了して解放する。Esc は操作中を含め modal だけを閉じ、
既に受理された lifecycle command は取り消さない。

`session sleep <name>`（および Switch の `s`）は、対象 session の idle Agent process と PTY を止めて concurrency slot を解放する。
実行できるのは daemon が `ready` または `ended` と観測し、exact provider resume metadata を保持する Agent だけである。
running / waiting の Agent や再開情報を持たない Agent が 1 件でもあれば、process を止めず request 全体を拒否する。
`session sleep --all` は workspace 内の available session のうち keep-alive 保護中を除く全対象を session 単位の atomicity で評価し、eligible な idle Agent をまとめて sleep する（busy または unresumable な live Agent を含む session はスキップする）。
`session keep-alive <name> [--off]`（および Switch の `k`）は、対象 session の keep-alive 保護を切り替える。保護中の session は
sidebar 行に `∞` マーカーで表示され、[idle Agent の自動 sleep](05-daemon.md#idle-agent-の自動-sleep)、
[idle Terminal の自動 close](05-daemon.md#idle-terminal-の自動-close)、および `session sleep --all` の対象外になる。
`session cache [--apply | --status]` は [session 成果物の自動回収](05-daemon.md#session-成果物の自動回収) と同じ daemon job を TUI から計測・回収・状態確認し、結果を notice として表示する。
sleep は session、worktree、provider conversation を削除せず、phase を `sleeping` として表示する。
daemon が長時間 idle な Agent を自動で sleep へ移した場合も同じ表示と再開導線になる
（[idle Agent の自動 sleep](05-daemon.md#idle-agent-の自動-sleep)）。

`session resume <name>` はその session の provider conversation を明示的に再開する。TUI は新しい
`OperationId` で pending Agent tab を作り、daemon が返す新しい完全な `TerminalRef` だけを同じ pending tab へ
昇格する。この pending pane を伴う経路は controller の `ResumeAgent` effect だけが所有し、他の session command
port は resume を受理しない。provider-native ID は受け取らず表示もしない。live Agent、resume metadata の欠落、
scope/revision 不一致は安全な error として収束し、provider の last session や旧 PTY を推測しない。
`sleeping` は明示的に中断された resumable history と同じ再開導線へ入り、resume 成功時は新しい PTY と runtime identity を得る。
sidebar は daemon snapshot の `available` session に加えて、名前を占有し続ける `failed` session も
失敗 stage に応じた状態付きで表示する。`failed` 行は使用不可（`can_use=false`）なので新しい pane の launch を提示せず、
削除可能（`can_remove=true`）なので `Ctrl-X` の force remove を受け付ける。ただし、その session に daemon 所有の
既存 pane tab が残っている場合だけ Enter で Closeup を開ける。これは Agent へ `Ctrl-D` を送り global slot を解放する
回収経路であり、session の scope や checkout を再び使用可能にはしない。各行の可否は snapshot の lifecycle
から client 側で導出する（`SessionLifecycle::capabilities` が正本）。ただし delete stage の `failed` 行を Enter で選択した場合は
既存 pane より先に「強制削除しますか？」の Yes/No modal を開く。Yes は同じ stable session identity の
worktree 強制削除と未マージ branch の破棄を許可した remove を送信し、No / Esc は何も削除せず閉じる。
これは Enter が attach ではなく破壊的操作になる行での確認であり、`Ctrl-X` が送る force remove と同じ内容を送る。
Closeup の `close -f` は command 上で force を明示する別経路である。`deleting` session も表示し、削除中の行
（Danger の `✂` と wave）として描く。daemon は remove を受理した時点で応答し、worktree の撤去は daemon 所有の
worker が続けるため（[5. daemon の session teardown worker](05-daemon.md#session-teardown-worker)）、この行は
撤去が終わるまで（巨大な `target/` では分オーダー）残り、完了で消える。`deleting` は使用不可かつ削除不可
（`can_use=false` / `can_remove=false`）なので、新しい pane の launch も再 remove も提示しない。既存 pane tab が残る間だけは
`failed` と同じ回収用 Closeup を開ける。この表示は daemon の lifecycle だけを
根拠にするため、削除を要求していない別の TUI や再起動後の TUI でも同じ行が削除中として見える。reservation 状態
（`creating` / `initializing`）は 1 request で完結し、作成中 skeleton という固有の表現を持つため一覧に出さない。
いずれの場合も attach 対象は広がらず、scope 解決は引き続き `available` だけを対象とする。

### env editor

Overview の `env [workspace|global]` と Closeup の `env` は Config と同じ複数行 textarea の環境変数 editor を開く。
Overview は引数なし（または `workspace`）でこの workspace のスコープ、`global` で全 workspace 共通のスコープを編集する。
Closeup は**引数を取らず workspace スコープだけ**を編集し、Workspace Config と同じ複数行 textarea を表示する。
`env global` など引数付きの Closeup 入力は editor を開かず安全な notice で拒否する。Closeup から開いた場合も
対象 session 固有の環境を作らず、この workspace に属する root / session の次回 pane 起動へ共通して効く。
保存場所・スコープの合成・secret の解決・注入は [9. 環境変数設定](09-env.md) が正本で、ここでは editor の
操作だけを述べる。

Global / Workspace Config は Theme や Modal mode と同じラベル列にある `Env  [ N variables ]` を選んで Enter を押すと、
その Config scope の editor を開く。`N` はその scope に保存した変数の数で、Workspace Config では global から継承する変数を含めない。
開く直前に対象 scope の最新 binding を読み、`NAME=value` を 1 行 1 binding とする複数行 textarea に表示する。
textarea は背景色で入力領域を示し、空行には placeholder を表示しない。Enter は textarea 内で改行する。
Global / Workspace いずれの editor でも `Ctrl-S`、または `Tab` / `Shift-Tab` で Save action へ移動して Enter を押すと、編集中 scope の
`env` だけを全置換保存する。
行を取り除くと binding を削除できる。Esc は未保存の変更がなければ元の画面に戻り、未保存の draft があれば保存 / 破棄 / 編集継続の確認モーダルを開く。

Config、Overview、Closeup textarea の入力は次のとおりである。

| 入力 | 動作 |
|---|---|
| 文字 / `Backspace` / `←→` | textarea を編集する |
| `↑↓` | 前後の行へ caret を移動する。短い行をまたいでも元の列を保持する |
| `Delete` / `Home` / `End` | caret の位置または端を基準に編集・移動する |
| `Enter`（textarea） | 改行する |
| `Ctrl-S` | 編集中の `env` を保存する |
| `Tab` / `Shift-Tab` | textarea と Save action の focus を切り替える |
| `Enter`（Save action） | 編集中の `env` を保存する |
| `Esc` | editor を閉じる（未保存の変更があれば確認モーダルを開く） |

Overview と Closeup は Config と同じ背景色付き textarea と中央の Save action を表示する。
Overview の scope は開くコマンドで決まり editor 内では切り替えない。Overview workspace / global と Closeup はいずれも `Tab` / `Shift-Tab` で Save action へ移り、
Enter または `Ctrl-S` で編集中スコープの binding 全体を保存する。
Overview と Closeup の `env` が開いている間は、`Ctrl-O s` を押してもメモに切り替えず、下書きとカーソル位置を保つ。
Overview と Closeup は保存完了の `EnvironmentSaved` を受けると editor を閉じる。入力の検証エラーまたは保存エラー時は editor を開いたまま入力とエラーを保持する。

- Config、Overview、Closeup の workspace editor は workspace binding だけを表示する。global binding を編集可能と誤認させず、
  保存時も global settings を変更しない。
- 保存は差分ではなく編集中スコープの全置換で、消した変数は取り除かれる。相手スコープの binding は
  変わらない。
- 読み込みに失敗した場合や、[保存済みの変数をそのまま表示・保存できない場合](09-env.md#binding-の書式と検証)は編集・保存を受け付けない。
  Config では `Env` 行に留まり、Overview と Closeup ではエラーを表示する。後者は `Esc` で閉じ、原因を解消してから開き直す。
- Overview と Closeup は読み込み中と保存中にその状態を表示する。保存結果を受け取るまで `Esc` で閉じず、再保存・編集・スコープ切り替えを受け付けない。
- 入力行が `NAME=value` の形でない場合や、名前が移植可能な識別子でない場合は、安全なエラーを表示する。
  入力の検証や保存に失敗しても下書きを保持し、editor 内で再試行できる。

### session setup editor

Workspace Config の `Session setup  [ N commands ]` を選んで Enter を押すと、session worktree 作成後に
実行する command 列を複数行 textarea で編集できる。1 行を `/bin/sh -lc` に渡す 1 command として扱い、
保存時に空行と各行の前後の空白を取り除く。`Ctrl-S`、または `Tab` / `Shift-Tab` で Save action に移って Enter を押すと
`.usagi/config.toml` の `[session].setup_commands` だけを全置換する。Esc は未保存の変更がなければ閉じ、未保存の draft があれば保存 / 破棄 / 編集継続の確認モーダルを開く。
保存は workspace config の cross-process lock と atomic write を使い、同じファイルのコメント、順序、
`[agents]` など session setup 以外の設定を保持する。既存の command に改行、前後の空白、表示時に取り除かれる制御文字などがあり、
元の command 列をそのまま保存できない場合は editor を開かず、`.usagi/config.toml` での直接編集を案内する。
読み込み・検証・保存に失敗した場合は source を上書きせず、安全な error と入力 draft を保持して再試行できる。
実行時の順序、lifecycle、失敗時の扱いは [daemon の setup command](05-daemon.md#session-作成後の-setup-command) を正本とする。

### cache cleanup editor

Workspace Config の `Cache cleanup  [ off | N paths ]` を選んで Enter を押すと、`.usagi/config.toml` の
`[session.cache_cleanup]`（`paths`、`max_age_hours`、`max_bytes`）を複数行 textarea で編集できる。
`paths = target, node_modules` のように `key = value` 形式で記述し、空の状態で保存すると自動回収を無効化する。
`paths` はカンマで区切り、各パスの前後の空白を取り除く。`cache,backup` のように 1 つのパスにカンマを含む場合や、
前後の空白や制御文字が消えて回収対象が変わる場合は editor を開かず、`.usagi/config.toml` での直接編集を案内する。
`Ctrl-S`、または `Tab` / `Shift-Tab` で Save action に移って Enter を押すと domain の安全規則（相対パス限定、
`.git` / `.usagi` 禁止、重複パス禁止、`paths` 非空時は `max_age_hours` または `max_bytes` 必須）を検証してから
workspace config の cross-process lock と atomic write で `[session.cache_cleanup]` だけを保存し、他の設定やコメントを保持する。
Esc は未保存の変更がなければ閉じ、未保存の draft があれば保存 / 破棄 / 編集継続の確認モーダルを開く。回収条件と daemon の動作は [session 成果物の自動回収](05-daemon.md#session-成果物の自動回収) を正本とする。

## session garden

session を庭の巣穴、その session に属する Agent runtime をうさぎとして眺める screen saver である。
Home の一時的な全幅レイヤーで、開いている project tab 全件の session と観測済み Agent を 1 画面へ置く。active project は daemon 権威の
lifecycle・最新の coherent Agent inventory・controller が runtime ごとに保持する Agent phase を写す。inactive project は
session / lifecycle を最後に準備または active だった daemon snapshot の cache として保持し、Agent membership だけは
[cross-project 観測](#inactive-project-の-agent-観測)で daemon から読み直してうさぎを描く。inactive controller は
resident にせず、観測できていない membership を推測もしない。背面の route・active target・pane・terminal subscription は変えず、
閉じると表示前と同じ Home へ戻る。設計判断は
[15. session garden](proposals/15-session-garden.md) を参照する。

Garden は header と footer を 1 つずつ持つ固定 viewport で、横移動を持たない。全 session の区画と全 Agent のうさぎが
同時に収まるよう、端末寸法と件数から表示密度を自動選択する。幅 99 桁以上では右に session 一覧を置き、庭と同じ
projection から project → session → Agent の階層を表示する。庭のうさぎは小さくして全羽を残し、右の一覧だけを縦にスクロールする。

開き方は 2 つある。Overview の `garden` command で手動で開くか、Home が一定時間 idle になったときに
自動で開く。

### Garden Action Center

Garden は独立した通知画面を開かず、区画そのものを Action Center として使う。header は session 数と
うさぎの数に加えて、対応が必要な session 数を `1 needs attention` / `N need attention` で表示する。対象が無ければ
`all clear` と表示する。1 session に pending decision と waiting Agent が同時にあっても 1 件として数え、
同じ対応先を症状の数だけ重複計上しない。

| 対応が必要な状態 | Garden での投影 |
|---|---|
| 開いている project の pending user decision | owner session の status 行へ `action · N decisions` を最優先で表示する |
| session lifecycle または dispatch の failure | failure pose / `failed` status を保ち、header の attention 件数へ加える |
| `waiting` / `interrupted` Agent | 既存のうさぎの pose と status を保ち、header の attention 件数へ加える |

区画またはうさぎの click は該当 project / session の Closeup へ移動する。
うさぎからは対応する Agent tab まで選択する。Action Center は
別の route、modal、永続 unread store を持たず、daemon / controller の現在の projection から毎 frame 導出する。
inactive project の pending decision も共通の decision snapshot を workspace / session ID で結合して attention
件数へ加える。Agent membership と lifecycle は従来の観測・cache から投影する。

### responsive layout

幅 99 桁以上では、仕切りと庭の左右の余白を除く幅の 30%（端数切り捨て、34〜48 桁）を右の一覧に使う。
幅を広げても庭の列数は減らない。右一覧がある場合は、残る 64 桁 × 13 行以上の領域に
共通の庭を表示する。この共通の庭では session 名と状態を右の一覧だけに置き、
庭の下側には重複する巣穴や立札を描かず、
その領域もうさぎの移動に使う。
うさぎは画面内の互いに重ならない範囲で歩行・飲水・食事と、Agent phase に沿った姿勢を繰り返す。
周期の半分以上は立ち止まり、周囲を見る間に耳を小さく動かす。歩行の姿勢も数 frame 保持してゆったり切り替える。
右の Agent 行には毛色に対応する四角を添える。session 内の羽数による上限は設けない。

右一覧があり、Garden 本体が 21 行以上なら、庭の描画領域の下半分に全羽が収まる最大のドット絵を選ぶ。
1 羽の区画は[通常](assets/session-garden-night.png)が 12 桁 × 9 行、[小型](assets/session-garden-small.png)が 9 桁 × 7 行。
Garden 本体が 120 桁 × 24 行なら、6 羽までが通常、7〜9 羽が小型となる。
端末の 1 セルを背景色と下半分の `▄` で 2 ドットに分ける。太陽と月は描画先で縦横に同じ半径を使い、
小屋は岸辺に合わせて 2 種類の絵から選ぶ。
`COLORTERM=truecolor` または `24bit` では RGB、その他は 256 色を使う。
空と湖の配色は端末のローカル時刻に合わせて分単位で変わる。6 時から 18 時まで太陽が、残りの時間は月が山の間を移動する。
位置情報は使わない。朝（5 時台〜7 時台）は小鳥が横切り花が揺れる。昼（8 時台〜15 時台）は雲がゆっくり動く。
夕方は窓が暖色へ移り、17 時半から 19 時半にかけて明るい星から順に見える。夜にはときどき流れ星が横切る。
うさぎは周囲を見る間にまばたき、耳の動き、前足で顔を洗う仕草を見せる。入力待ちの「?」は仕草の間も残す。
動きは Garden clock の約 2 tick ごとに更新し、`USAGI_REDUCE_MOTION=1` では時刻と時間帯の景色だけを更新する。
時刻を固定したサンプルは `cargo run -q -p usagi-tui --example garden_sample -- --at=06:30` で表示できる。
`--animation` を加えると同じ時刻の 1 周分の連続フレームを出力する。

`NO_COLOR` が空でない場合や、上の条件を満たさない共通の庭では文字絵を使う。端末寸法と総 Agent 数から歩ける範囲を
均等に割り当て、全羽が収まる最大の姿（4 行のうさぎ、2 行の小さなうさぎ、2 桁の `兎`）を選ぶ。
Agent が増えても池・餌場・木を残す。

右一覧が無く、庭が 80 桁 × 18 行未満の場合は従来の compact 表示を使う。全 session と各 session の 3 羽以下の Agent が収まる場合は
28 桁 × 8 行の区画を並べ、それ以外は 14 桁 × 2 行の card、8 桁 × 1 行の line、2 桁 × 1 行の glyph の順に縮める。
Agent のいない session も残すが、立札の容量を超える異常な session 数では Agent を優先する。
右の一覧が無い共通の庭では、session の入口を保つため巣穴と立札を庭の下側へ並べ、Agent を収めるために
その領域を先に縮める。景観とうさぎの最小 glyph さえ同時に置けない件数では、
庭の領域内で compact 表示へ切り替えて Agent のクリック範囲を優先する。

どの密度でも観測済み Agent は 1 runtime 1 うさぎ・1 hitbox であり、省略数には畳まない。session lifecycle や dispatch が
`starting` / `completed` / `stopped` / `failed` でも runtime identity は失わず、姿と状態だけを変える。inactive project の
項目も同じ target を持ち、project を activate / restore してから stable `AgentRuntimeId` を照合する。restore 中に Agent が
閉じた場合は session の Closeup へ安全に留まり、並び位置が同じ別 Agent を選ばない。renderer は raw error、prompt、
terminal output、provider-native ID を受け取らない。

### 右の session 一覧

project 見出しの右端に session 件数を揃え、project 間は session 間より広い余白で区切る。
各 session の状態記号・太字の表示名・淡い managed branch・Agent 件数を並べる。
branch は canonical session name から得た `usagi/<name>` で、変更可能な表示名や project 名から推測しない。
Agent は注目順に 1 runtime 1 行で表示し、状態の文言と短い runtime ID を固定の列に揃える。未観測の project は lifecycle が
`Available` なら `project inactive`、遷移中または失敗済みなら `cached · creating` / `cached · deleting` /
`cached · failed` と表示する。Home 側の選択状態は Garden の一覧に表示しない。

庭のうさぎへマウスを重ねると、右一覧の同じ session 名と該当 Agent 行に状態色を保った下線を付ける。
該当 Agent 行がページ外にあるときは、一覧の見出しを上下の矢印、session 名、短い runtime ID に切り替える。
長い名前は省略し、ID は残す。自動スクロールはせず、ポインターが離れると見出しを元に戻す。
判定は毎 frame のうさぎのクリック範囲を使い、うさぎが移動してポインターから離れると下線も外れる。
マウス移動は Garden を閉じず、session の選択や背面の端末入力・テキスト選択を発生させない。
Garden を開き直すと前回の hover は消える。右一覧がない小さい端末では下線を表示しない。

| 操作 | 動作 |
|---|---|
| session 名・branch・件数を click | その session の Closeup を開く |
| Agent 行を click | その runtime の Agent tab を開く。別 project では project 切替後に同じ ID を照合する |
| `↑` / `↓`、`Page Up` / `Page Down` | 一覧を 1 行 / 1 page スクロールする |
| 一覧上の mouse wheel、下端の `↑ Previous` / `↓ Next` | 一覧だけをスクロールする。庭と背面の選択は動かない |
| 一覧の project 見出し・余白を click | Garden を開いたまま保つ |

一覧が端末に収まらない場合も全行へ到達でき、snapshot 更新で行数が減れば scroll 位置を末尾へ収める。
幅 99 桁未満では一覧を省き、従来の庭を全幅で描く。この場合は上下キーや wheel も通常の wake-up 操作になる。

### 区画とうさぎ

1 区画は 1 session、1 うさぎは 1 Agent runtime である。project が複数なら session label の先頭へ `project /` を置く。
session lifecycle は区画と各うさぎの姿、Agent phase は各うさぎの姿と状態へ投影する。利用可能な session に runtime が
無ければ `no agents`、inactive project をまだ観測していなければ `project inactive` と表示する。遷移中または失敗した
cached lifecycle は `cached · creating` / `cached · deleting` / `cached · failed` と明示する。Agent membership を観測済みなら
cached lifecycle にかかわらず全 runtime をうさぎとして保ち、lifecycle は各うさぎの `starting` / `closing` / `failed` の
姿へ反映する。

**どの runtime が居るかは最新の coherent Agent inventory が決める**。Closeup の tab strip と同じ observation を
membership の権威にするので、庭のうさぎは常に「開ける tab を持つ Agent」と一致する。inventory が
`reserved` / `live` / `interrupted` で保持する runtime だけが 1 羽になり、`exited` / `reclaimed`（閉じた）と
`unavailable`（起動に失敗した・所有を証明できない）は tab を持たないのでうさぎにも sidebar の記号にもならない。
controller の runtime-local phase は session が生きている限り積み上がるため、この絞り込みが無いと利用者が
閉じた Agent が `done` のうさぎとして庭に残る。

`interrupted` は保存済みのタブ表示 intent に従う。削除済みの会話は Garden のうさぎ・右一覧・件数と
左サイドバーから除外し、明示的な再表示で復帰する。同じ会話を live / reserved runtime が保持する場合も
中断元を重複表示しない。履歴そのものは daemon に保持する。

phase は 2 つの投影を重ねて決める。同じ `AgentRuntimeId` を controller が既に観測していれば、daemon が報告した
phase をそのまま保つ runtime-local phase を優先する。まだ観測していない live runtime は inventory の
`reported_phase` を使用する。報告前や旧 daemon の場合は inventory の state
（`reserved → ready`、`live → running`、`interrupted → interrupted`）で描く。inventory を 1 度も観測していない
（起動直後・`daemon` surface を開いた直後の再取得中）間は、controller が持つ runtime-local phase のうち
exact terminal が live / interrupted pane に残るものだけを描き、削除済み履歴を復活させない。
workspace root の runtime と、Home に存在しない session の runtime は区画へ加えない。
dispatch status も区画へ重ねる。active project は `session list`、inactive project は観測した
`AgentWorkspaceObservation.session_statuses` を使い、どちらも全 Agent を
`running > starting > failed > idle > exited` の共通順位で
決定的に集約する。record の挿入順や「current run がある最初の1件」で結果を変えない。`starting` / `idle` /
`exited` / `failed` は inventory の粗い `live → running` より強く、全うさぎの姿と状態を starting / calm / stopped /
failed にする。ただし観測済み runtime の数と stable identity は変えず、各うさぎの hitbox も保つ。dispatch が `running`
の間は runtime-local の `waiting` / `interrupted` pose をより粗い running pose で潰さない。
両 observation の status は [daemon の現在の活動を反映した集約](05-daemon.md#agent-phase-の投影)を使い、
以前の dispatch の完了表示が新しい prompt の実行を隠さない。

右一覧では複数の runtime を sidebar と同じ注目順に並べ、同順位なら `AgentRuntimeId` 順にする。
この順序と状態内訳の語彙は
[Session sidebar rows](#session-sidebar-rows) の agent 行と共有する（同じ session の Agent が
2 つの一覧で違う数・違う順に見えることが無いよう、投影も 1 つに束ねる）。
庭の区画は session 内で runtime ID 順に割り当て、同じ顔ぶれなら phase の変化で区画を交換しない。
Garden 内では描画上限を設けず、
responsive layout が全 runtime をより小さい表現へ切り替える。うさぎの上や区画には pose と重複する `walking` のような
action caption を表示しない。
controller が runtime の `Ended` / `Exited` を観測した runtime（tab は残っており、inventory も保持している）は
瞬きへ戻さず、`done` の静止 pose で描く。workspace root の runtime は session 区画に属さないため描かない。
共通の庭では各うさぎの実際の描画位置と大きさを hitbox にする。右の一覧がある場合、session 自体の hitbox は
一覧だけに置く。compact の詳細区画の幅は羽数で変えず、
各うさぎの hitbox を別に置く。compact の card / line / glyph はその全範囲を各うさぎの hitbox にする。Home の
session 選択状態は Garden に投影せず、右の一覧が無い庭の立札もすべて同じ dim で表示する。`Failed` は daemon projection が安全化した短い failure summary だけを
`failed · <summary>` として幅内に表示し、raw error、path、provider-native ID は renderer へ渡さない。

共通の庭の `Running` は歩行・飲水・食事を続け、生活 cycle の木陰で休む時間も目を開いた作業姿勢を保つ。
装飾の周期だけで睡眠姿勢へ切り替わらず、`Waiting` / `Interrupted` と dispatch の完了・停止はそれぞれの姿勢で表す。
compact 詳細区画の `Running` は hop・bound・sniff・dig・look の 5 動作を繰り返し、各姿勢を 3 frame 保持する。各 runtime の stable `AgentRuntimeId` から
動作順と開始位置をずらすため、同じ phase のうさぎも一斉に同じ動きをしない。うさぎ本体の色は ID から 5 色の palette の
1 色（クリーム・ピーチ・淡いピンク・ラベンダー・アイスブルー）を選び、同じ ID・tick・size なら同じ色と pose になって refresh で見た目が飛ばない。compact の dense 表示ではうさぎを静止させ、
背景だけをゆっくり動かして大量の Agent がいる画面のちらつきを抑える。
`Waiting` は `?` を保ったまま耳をゆっくり交互表示する。`Creating` / `Initializing` は
土中から現れる 2 pose、`Deleting` は位置を固定して段階的に dim にする。animation は相対時刻ラベルの分単位の壁時計から
分離し、shell の monotonic な 16 ms logical clock を 8 tick ずつ保持する約 8 fps の Garden clock で進める。同じ pose を
描く tick は canonical tick へ畳み、frame key にはこの canonical tick を載せる。Garden の背面に隠れた mascot clock は
key に入れないため、通常 Home は Garden のために毎秒再構築されない。
composition root は起動時に `USAGI_REDUCE_MOTION=1` を読み、boolean を projection へ注入する。この設定では
うさぎ・空・草の全 pose を静止姿勢に固定する。

文字絵の庭は端末の背景色を保ち、workspace 名から決定的に配置した `.` / `*` の空と、余白を挟んだ小さな草花の群れで構成する。
文字絵の共通の庭は丸みのある淡い青の池、苗をずらして植えたセージの小さな畑、高さと枝ぶりの異なる木立、土色の幹を使う。
草花はうさぎの背面に描き、クリック範囲を持たない。右の一覧が無い場合だけ巣穴も描く。
compact 詳細区画も同じ草色・土色の 2 層を使う。景観の装飾色は状態表示の色と分離する。
星は同じ cell で明滅し、草は同じ根元で小さく向きを変えるため、Agent の稼働状態を偽らず背景だけに ambient motion を足す。
PR が未マージからマージ済みに変わったことを観測すると約 3 秒だけお祝いを表示する。
共通の庭の大きなうさぎには、クリック範囲内に花色の小さな光を添える。操作を遮る overlay は開かない。
動きを減らす設定では光と姿勢を静止させる。
うさぎの各行は pose 全体で耳と顔の中心軸を揃え、左向き・右向き・各 lifecycle を切り替えても耳だけ横へずれない。
詳細区画は `Ready` に足元の草、`Done` に `z`、`Failed` に枯れ草を小さく添える。通常動作は action caption を
反復せず pose・顔・phase glyph で伝える。footer は左にうさぎの click 操作、右に任意キーで起こす操作を分けて表示する。

### inactive project の Agent 観測

Garden は開いている project 全件を描くが、workspace controller が resident なのは active project 1 つだけである。
残りの project のうさぎは、**Garden が画面に出ている間だけ**動く read-only の観測 lane が daemon から読む。

| 性質 | 内容 |
|---|---|
| 何を読むか | project ごとの `AgentWorkspaceObservation`。`AgentInventory` の runtime detail と、session ごとの daemon-authoritative な dispatch status を同じ応答で読む。request が名指しした `WorkspaceId` を daemon が自分の record から filter して答えるので、その project の tenant へ接続し直さない |
| 表示 intent | 各観測で同じ project の保存済み表示 intent を再読込し、中断タブと同じ規則で削除済み・重複履歴を除外する。読込失敗時はその観測を採用せず、直前の表示を保つ |
| いつ読むか | Garden が前面にある間だけ。1 round ずつ直列で、成功後は 3 秒、daemon が 1 件も答えなかった round のあとは 5 秒あけて次の round に入る。Garden を閉じても対応待ちの観測は継続し、Agent inventory の取得だけを止める |
| 何をしないか | daemon の cold start、session の変更、terminal の attach。observation 専用の port を使い、active project の lane とは接続を共有しない |
| 上限 | 1 round で観測する project は 16 件まで。超えた分は次 round 以降に巡回する |

観測が届いた区画は active project と同じ規則（[区画とうさぎ](#区画とうさぎ)）でうさぎを描く。届く前・daemon が
居ない・上限を超えた区画は `project inactive` を保ち、うさぎを推測しない。runtime phase は inventory の粗い state
（`reserved → ready`、`live → running`、`interrupted → interrupted`）だが、session の `starting` / `idle` / `exited` /
`failed` は同じ observation の dispatch status を優先し、粗い `live` を running と数えない。複数 Agent の status は
active project と同じ共通順位で集約済みである。runtime-local phase を持つのは controller が resident な
active project だけである。

**session と lifecycle は cache のままである**。inactive project の session 一覧・lifecycle・failure summary は、
その tab が最後に active だったときの daemon snapshot で、そこで新しく生まれた session は tab を開くまで区画にならない。
cached lifecycle が `Available` でなくても、Agent membership を観測できていれば runtime ごとのうさぎを描き、各うさぎを
`starting` / `closing` / `failed` の姿にする。membership が未観測なら `cached · creating` などの session summary だけを
表示する（[区画とうさぎ](#区画とうさぎ)）。

### 自動表示

**最終操作から 5 分**で開く。キー、paste、pointer の press と wheel、端末 copy、live pane への passthrough、
terminal resize が「操作」で、受けるたびに monotonic clock 上の最終操作時刻を更新する。frame tick、
daemon / backend event、Agent や terminal の出力は操作ではないので idle を延長しない。したがって Agent が
動き続けていても、人が操作していなければ Garden は開く。

次のいずれかが前面にある間は自動表示しない。未送信の入力や destructive action の確認を screen saver で
覆わないためである。

| 前面 | 自動表示 |
|---|---|
| overlay（確認 dialog・編集中の form・Overview / Closeup / Daemon などの surface） | しない |
| Director drawer | しない |
| overlay の無い Switch | する |
| overlay の無い Closeup（live terminal を含む） | する |

端末が 64 桁 × 14 行に満たない場合も開かない（操作できる一覧を screen saver で覆わない）。14 行のうち最上段は
project tab bar、残る 13 行を Garden 本体として使う。閾値の判定は
frame loop が monotonic time と user input を観測して経過時間を controller へ注入する形で行い、controller
自身は時計を持たない。Overview から手動で開いた直後にこの寸法を満たさない場合も、描画前に Garden を閉じて必要寸法を
notice に表示するため、見えない overlay が入力だけを所有する状態にはしない。

### 起こし方とクリック遷移

| 入力 | 挙動 |
|---|---|
| 一覧のスクロール以外の key / paste / wheel / pointer drag | 最初の入力を wake-up として消費して Home へ戻る。背面の terminal や form へは渡さない。上下・page key と一覧上の wheel は[一覧の操作](#右の-session-一覧)に従う |
| terminal resize | Garden を閉じ、idle timer を測り直す |
| active project のうさぎを single click | 移動中の hitbox に束縛した stable `SessionId` を選択・active にして Garden を閉じ、既存の Closeup へ入り、**押したうさぎ自身の Agent tab を選ぶ**。double click 待ちは無い |
| inactive project の巣穴・うさぎを click | stable `WorkspaceId` から project tab を準備・active にし、fresh snapshot に同じ `SessionId` があればその Closeup を開く。押した相手が[観測されたうさぎ](#inactive-project-の-agent-観測)なら、controller の準備後に同じ runtime の Agent tab を選ぶ |
| うさぎ以外の巣穴（立札・状態行・入口）を click | 同じ project / session の Closeup へ入るところまでで、tab の選択は動かさない |
| 庭の巣穴・うさぎの外を click | click を消費して Garden を閉じ、表示前の Home へ戻る。右の一覧内は[一覧の操作](#右の-session-一覧)に従う |

click は frame を描いたのと同じ layout 関数が返す rectangle に当てて解決する。rectangle は巣穴に stable
`WorkspaceId` / `SessionId`、うさぎ 1 羽に stable `AgentRuntimeId` を束縛する。詳細区画ではうさぎの rectangle を
session 区画より先に解決し、dense 表示では項目全体をそのうさぎへ束縛する。
controller は画面座標から session 順や羽の順を再計算しないため、CJK label・terminal resize・表示上限で click target が
ずれない。Agent が観測済みなら session lifecycle や PR merge の表示中も runtime identity を保つ。Agent がいない session の
lifecycle pose と PR merge 表示だけは `AgentRuntimeId` を束縛せず、session の訪問になる。

tab の選択も stable identity だけで引く。押されたうさぎの runtime が持つ terminal incarnation（live tab）、
または会話 lineage（中断 tab）と一致する tab を選び、一致する tab が無ければ（押した瞬間に終了した、pane を
まだ復元していない）session の Closeup をそのまま残す。位置の近い無関係な tab は選ばない。

click と同時に session が fresh snapshot から消えていた場合は stale target を実行せず、Garden を閉じるだけにする。
うさぎの click は sidebar の activation と同じ経路を通るので、使用できない checkout（`failed`）は選択されるが
attach されない。inactive project の訪問は project tab と同じ prepare → commit 境界を通り、準備に失敗した場合は
current project を保ったまま project switcher に安全な理由を表示する。session を変更する daemon command は発行しない。

## PR modal と browser effect

workspace entry は各 `SessionId` の daemon PR snapshot を読み、dismissed でない PR の件数を
sidebar の右端に Icons 設定に応じた PR icon または `PR` label とともに固定列で投影する。
`Ctrl-O p`、または PR 表示＋件数のクリックは、対象 `SessionId` について resident PR lane を wake する。
dismissed でない PR がある場合だけ同じ PR modal を表示し、snapshot が空なら modal は閉じたままにする。
snapshot が届くまでの間、TUI が持つのは request だけで modal は描かない。前面の overlay が modal を持たない
request を描くと、キー入力を受け取らない空の枠が残るためである。cache に PR があればその内容で即座に開き、
届いた snapshot で中身を更新する。request が届く前に別の surface が前面を取っていた場合、遅れて届いた
snapshot はその操作を奪わずに request を捨てる。modal の枠タイトルは `Pull Request` の 1 か所だけに置く。repository は連続する PR 群の見出しとして 1 回表示し、その下の各行へ状態・番号・title・CI / review を
1 回だけ表示する。選択中 PR の同じ番号や URL を別の詳細行へ重複表示しない。modal の枠外をクリックすると閉じ、枠内と枠外のクリックはいずれも背後の project bar・header・pane・sidebar へ伝播しない。sidebar projection は新しい revision だけで進み、
開き直した modal は同じ cache を即時利用する。表示用 cache は target（workspace root と各 session）ごとに
1 つで、sidebar badge・modal・status tab はすべてこの同じ行を読む。target ごとの初回 snapshot は baseline として
cache にだけ保存し、後続 revision で新しい URL を初めて検知したときは、他の modal や Director drawer が前面に
ない場合に、その target の PR modal を検知した行を選択して自動で開く。[端末出力からの検出](05-daemon.md#増分検出と-carry)では、
改行までに PR URL とその前後の空白だけが出力された行を自動表示候補とする。文章中の参考リンクは一覧にだけ追加する。
title / state だけの更新、重複・古い revision、
dismissed PR は自動表示せず、前面の操作を奪わない。古い revision の snapshot は modal の行も error 表示も
書き換えない。別 target の値は対象 target の cache にだけ反映する。

Global Config の `PR auto-open` は `always` / `switch only` / `notify only` / `never` を選ぶ。既定の
`switch only` は live terminal の入力を奪わず Switch だけで自動表示する。`notify only` は modal の代わりに notice、
`never` は sidebar badge だけを更新する。

resident PR lane は render thread の外で daemon との persistent connection を所有し、1 秒以下の bounded cadence で
現在の session 集合を 1 件の batch snapshot request で観測する。session の追加・削除は集合を全置換して即時 wake し、結果は frame loop の non-blocking
drain から controller へ戻す。したがって daemon RPC の timeout が workspace の初回 frame や入力を止めることはない。
snapshot が取れない場合は安全な unavailable 表示に留まり、legacy workspace state
や TUI scanner を production の fallback にしない。Open、Closed、Merged、Dismissed、owner/repository、draft、CI、review decision と title を表示し、
dismissed を新規検出として通知しない。

snapshot の `refresh` は daemon-owned freshness metadata である。`pending` は初回取得待ち、`idle` は freshness
window 内の成功、`backing_off` は last-known title/state を表示したまま remote retry を待つ状態を表す。TUI は
独自 timer、`gh` 呼び出し、失敗時の空 snapshot への置換を行わない。refresh の間隔、dedupe、backoff、restart、
shutdown の正本は [daemon の PR refresh scheduler](05-daemon.md#pr-refresh-scheduler) とする。

modal 上部は All / Open / Closed / Merged の status tab を横に並べ、`←→` で tab、`↑↓` で表示中の PR を循環する。tab の絞り込みは対象 target の同じ inventory を読み直すため、tab を往復しても一覧は失われない。選択した tab に一致する PR がなくても modal は閉じず、空表示のまま別の tab へ移動できる。dismissed でない PR が inventory 全体からなくなった場合だけ modal を閉じる。
`c` は canonical URL の clipboard copy、`Ctrl-X` は daemon に dismissed tombstone を保存する。Enter は選択中の canonical HTTPS PR URL を browser effect に 1 回渡す。合成ルートは macOS では
`open`、Linux では `xdg-open`、Windows では `rundll32 url.dll,FileProtocolHandler <url>` を argv として実行する。URL を shell command に補間せず、検証失敗、
未対応 platform、起動失敗は TUI を終了させず safe feedback にする。同じ browser effect は
[live terminal の URL クリック](#live-terminal-の出力表示と入力)でも再利用する。
PR が Merged へ遷移した session は短時間の celebration state を持ち、その間 Garden が表示中なら当該 plot のうさぎが
`PR merged!` と一度だけ喜ぶ。reduced motion では点滅を止める。
同じ daemon-authoritative PR projection は `session cleanup` の候補判定にも使う。queue は表示名や row index を削除 target にせず、
選択時から完了まで stable `SessionId` を保持する。複数選択を一度に backend へ投入せず、各成功 snapshot 後に次を送るため、
workspace 単位で容量1の session-command admission と競合しない。失敗 notice または delete failure lifecycle を受けた場合は
in-flight を解除して停止し、残りを暗黙に続行しない。
Closeup の `close [-f|--force]` は、選択中 session の削除を Overview と同じ daemon session-command port へ
直接依頼し、`-f` と `--force` は同値である。force は dirty な worktree と未マージの
session ブランチの両方を破棄する。target、未知 flag、重複 flag は安全に拒否する。

`session remove -s [--force]`（`--select` も同義）は、現在選択中の row を即時削除せず、中央の
session checklist を開く。`↑`/`↓` または `j`/`k` で cursor を移動し、Space で複数 row を選び、Enter で
選んだ session の削除を開始する。選択済み候補と `Enter: remove` action は Danger（赤）で描き、未選択候補と
`Esc: cancel` は破壊的でない表現を保つ。Esc は選択を捨てて元の Switch / Closeup surface に戻る。空一覧、未選択の
Enter、modal 表示中の背景入力は安全な no-op であり、追加の確認 step はない。modal は開いた snapshot の
stable `SessionId` を entry の incarnation fence として保持する。refresh により削除不能または消失した entry は
request 前に除外するため、同名再作成や一覧更新で別の session を削除しない。`--force` は dirty worktree と
未マージの session branch に加えて保管に失敗した成果物も破棄するため、modal 内にも警告を表示する。
成果物の扱いは [削除前の保管](05-daemon.md#session-artifacts-と削除前の保管) を参照する。指定しなければ safe remove である。

modal の共通枠は本文の上下左右に 1 セル分の内側余白を持つ。短い端末でも overlay は上下に Home 背景を1行ずつ残す。
modal は view ごとに予約した body 行数で描画する。候補数、empty state、result、error、loading、editor の
内容が変化しても、開いている modal の枠高さは変わらない。端末が短い場合は予約領域を安全に clip し、
Home 背景との合成範囲を越えない。

### 共通 body-composition kit

枠・配置の primitive（`boxed` / `render_modal` / `render_over` / `fixed_body` / `modal_inner_width`）の 1 段上に、
各 modal が共通で使う **body 組み立ての約束事**を `widgets/modal.rs` に集約する。view は「何を表示するか」だけを
持ち、余白・style・reserve は kit に委ねる。

| helper | 生成する行 |
|---|---|
| `content_line(text, inner)` | body の 2 桁インデント + 内側幅への clip |
| `caption(text)` | dim の見出し・注記行（2 桁インデント） |
| `heading(text)` | accent 太字の見出し行（editor / 詳細 modal） |
| `empty_notice(text)` | dim の空状態行（`(none)` / `no pull requests` など） |
| `footer(hints)` | dim の help / フッタ行 |
| `selection_marker(selected)` | 選択行の danger 太字 `›`（`widgets/select.rs` と同一経路） |
| `scroll_above(n)` / `scroll_below(n)` | dim の scroll indicator `↑ N more` / `↓ N more` |
| `render_body` / `render_body_over` | body 予約（`fixed_body`）＋中央配置／背景合成の双子。over は小端末で `height − 4` に clamp |
| `choice_buttons(selected, choices)` | 固定幅の選択ボタン列。label は共通幅へ pad するため focus で geometry が動かない |
| `render_choice_over(.., selected, ChoiceView)` | 3 択以上の prompt を背景へ合成する。footer は複数行を受ける |

インデント・footer 文言・選択マーカー・scroll 文言は 1 経路に統一する。移行では表示を byte 単位で回帰させない
ことを基本とし、次の 3 か所だけを意図的に統一した（対応する test を更新済み）。

- **text-viewer の scroll indicator**: 旧 `↑ N lines`（インデントなし）を、list modal と同じ `↑ N more`
  （2 桁インデント）へ揃えた。
- **Overview の action-mode footer**: インデントの無かった footer を、他の footer と同じ 2 桁インデントへ揃えた。
- **共通マーカー**: `›` は `selection_marker` の 1 経路に集約し、`widgets/select.rs` の focus カーソルも再利用する。

### 共通 confirmation component

Yes/No の確認は `widgets/modal.rs` の `render_confirmation_over` 1 経路で描く。表示内容は
`ConfirmationView` に集約し、`ConfirmationView::confirmation(title, inner_width, heading, message)` が
標準の既定（danger の confirm・warning の cancel・`[ yes ] [ no ]` ボタンで既定選択 `[ no ]`・`Enter: select   y: yes   Esc/n: no   ←→/Tab: choose` の footer）を組む。呼び出し側は公開フィールドで label・role・footer 文言を差し替え、
`.compact(hints)` で単一キー hint の button なし variant（focus トグルを持たない prompt 用）に切り替える。
footer 行は body-composition kit の `footer` helper を通す。

| 経路 | variant | footer hints |
|---|---|---|
| open の Unregister workspace | Yes/No ボタン（既定 `[ no ]`） | `Enter: select   y: yes   Esc/n: no   ←→/Tab: choose` |
| open の registry cleanup | Yes/No ボタン（既定 `[ no ]`） | `Enter: select   y: yes   Esc/n: no   ←→/Tab: choose` |
| 欠損 workspace の選択 | `Remove` / `Cancel` ボタン（既定 `[ cancel ]`） | `Enter: select   y: remove   Esc/n: cancel   ←→/Tab: choose` |

ボタン付き variant の Yes/No 選択状態は `ConfirmationModal` が持ち、既定では安全側（`[ no ]` / `[ cancel ]`）を選択する。compact variant は選択状態を
持たない（state 引数を読まない）。open の cleanup も unregister と同じ interactive な `ConfirmationModal` overlay 経路で合成する。

Open、Recent、Unite は選択 path を開く前に同じ read-only preflight を通す。`NotFound` または
directory ではない path があれば
対象 path（複数なら件数）を `Workspace not found` confirmation に表示し、通常の open はまだ開始しない。
`Remove` は確定直前に登録と欠損を再検証し、[Projects の登録解除](#画面と入力)と同じ範囲の管理データを削除する。
ディレクトリが復活した場合や同じ場所にファイルやリンクがある場合は欠損として削除しない。権限エラーなどで消失を確認できないときも登録を保つ。

Home の [exit prompt](#workspace-の離脱と終了) は 2 択ではないため `render_choice_over` を使うが、
ボタンの幅と focus 表示は `confirmation_buttons` と同じ `choice_buttons` を通るので、2 択と 3 択の
見た目は 1 つの規則から出る。

### 形別コンポーネント

body-composition kit の 1 段上に、modal を「形（shape）」ごとの薄い composition helper として整理する。
各 modal の view には固有の state・キー解釈・内容だけを残し、行の並べ方・scroll viewport・選択・prompt と
いった形の共通部分を `widgets/modal.rs` の shape helper へ寄せる。

| shape | 対象 modal | shape helper | 共通化する部分 |
|---|---|---|---|
| list | Prs / Closeup / remove / Preview file finder | `list_window` + `scroll_window` + `selection_marker` | 選択追従の viewport・カーソルマーカー・`↑/↓ N more`・行 clip |
| decision | Decisions（一覧・option・入力・送信前確認） | 枠単位の viewport + `compact_boxed` + `scroll_window` + `selection_marker` | 項目の境界・枠単位の選択追従・折り返し・scroll indicator |
| text-viewer | Preview document（`text_overlay`。PR error の Unavailable も） | `viewport_window` + `scroll_window` | offset 起点の読み取り専用 scroll・scroll indicator |
| editor | Notes / Environment / Decisions（editor） | `content_line` + `caption` / `heading` + `footer` | draft 行・section 切替・error 行・footer |
| palette | Overview / Closeup | `prompt_line` / `filter_line` + `subcommand_row` + list helper | command 入力の `❯`、マーカーなしの filter 入力、前方一致候補、inline subcommand picker、result / footer |

- **scroll viewport は 1 経路**。選択追従（list）は `list_window(len, selected, capacity)`、offset 起点
  （text-viewer）は `viewport_window(len, offset, capacity)` が半開区間 `[start, end)` を返し、`scroll_window(rows, start, end)`
  が `↑ N more` / `↓ N more` を挟んで窓を描く。pr_modal の旧 `visible_bounds` と text_overlay の inline scroll 計算は
  この 3 helper に統合した。
- **palette の command 入力行は `prompt_line(value, cursor)`**（danger `❯` + accent block caret）、選択肢を絞る filter 入力行は `filter_line(value, cursor)`（選択マーカーなし + accent block caret）に集約し、Overview と
  Closeup（prompt）が同じ prompt を描く。inline subcommand picker は `subcommand_row(label, selected)` に寄せる。
  subcommand の quiet な `›` は list の danger カーソルとは別に保つ。
- **決定 modal の選択カーソル**は `selection_marker` の danger `›` を使い、枠とラベルの強調とは別に現在の選択肢を示す。

### File Preview

`Ctrl-O v` は選択中 session の File Preview overlay を大きな中央 modal で開く。この modal だけは寸法を固定せず、
枠が端末サイズに追随し、finder と本文の双方が同じ枠を使う。希望寸法は内側 108 桁 / 本文 24 行を下限に、
端末が下限より大きければ背景を左右 3 桁・上下 2 行だけ残した残り全部を取る。下限に満たない端末では余白を
削って端末いっぱいへ clip するため、見え方は従来と変わらない。Switch では sidebar cursor の
session、Closeup では active session の worktree を検索し、`+ new session` 行では開かない。候補は `git ls-files` が返す tracked file と
gitignore 対象外の未追跡 file に限定し、fuzzy subsequence match で絞り込む。順位はファイル名に当たった候補を
常にディレクトリだけに当たった候補より上に置き、そのうえで連続一致・単語境界（`/` `_` `-` `.` と camelCase）・
早い開始・短い候補を上位にする。query が全部小文字なら大文字小文字を無視し、大文字を含むと区別する（smart case）。
順位付けは query か候補群が変わったときに 1 回だけ行い、描画はその結果を読むだけである。
All は何も入力していない間、全件を並べず「最近開いた file（最大 5 件）」と「変更 file（最大 8 件）」だけを
見出し付きで出す。recent は同じ target の overlay を閉じても残り、file を開くたびに先頭へ来る。履歴を持てる
target は直近 8 つで、いちばん長く使われていない target のものから落とす。履歴も変更も無いときは、群の総数を
添えて検索を促す 1 行を出す。1 文字でも
入力すると群の全件が対象になり、`Backspace` で消せば元の起点へ戻る。全件をそのまま眺めるのは Tracked の
担当である。Changed / Tracked は入力の有無にかかわらずその群をそのまま並べる。
候補行はファイル名を先頭の列に、親ディレクトリをその右へ dim で描き、filter が一致した cell だけを反転する。
名前の列幅は画面に出ている候補のうちいちばん長い名前に合わせ、枠の半分を上限とする（全角は 2 桁として数える）。
filter 行の右端には、filter が空なら群の総数、入力中なら `一致数/総数` を出す（読み込み中と、幅が足りない
端末では出さない）。filter があって一致 0 件のときは query・群・総数と次の操作を書き、filter が空で候補も
無いときは群の名前だけを書く。
finder 上部の All / Changed / Tracked を `←` / `→` で切り替える。All は tracked と gitignore 対象外の
未追跡 file、Changed は integration base から変更された削除済みでない tracked file と同じ未追跡 file、
Tracked は tracked file だけを表示する。integration base は `origin/HEAD`、local `main`、local `master`、
現在の `HEAD` の順に、HEAD と共通祖先を持つ最初の ref を使う。独立した履歴や shallow clone で共通祖先を取得できない候補は飛ばす。最初の commit 前は staged file と未追跡 file を
Changed とする。変更一覧の取得失敗は All でも error として表示し、「変更なし」には置き換えない。文字 / paste / `Backspace` で fuzzy filter を編集し、`↑` / `↓` で選択、
`Enter` で file 本文へ進む。scope を切り替えた後に古い scope の取得結果が届いても表示へ採用しない。

枠が十分広いとき（内側 96 桁以上）、finder は右半分に選択中 file の中身を出す。選択が変わるたびに読み直すので、
開かずに中身を確かめられる。pane の読み取りは finder の一覧要求とも `Enter` で開いた本文とも別の identity を持ち、
遅れて届いた pane の結果が本文を上書きすることはない。本文から finder へ戻ったときも、cursor の下の file を
読み直す。読めない file（binary・大きすぎる・UTF-8 でない）は pane の中だけで理由を出し、一覧は開いたままにする。
狭い端末では pane を出さず一覧だけを出す。pane も一覧・本文と同じ resident preview lane を使うため、同時に走るのは
常に 1 件で、新しい要求は未着手の古い要求を置き換える。

一覧取得と本文読み取りは render thread ではなく、pending 1件・completion 1件の resident preview lane で実行する。
新しい要求は未着手の古い要求を置換し、`Esc` は pending と実行中結果を fence する。`git ls-files` は2秒・stdout/stderr
各8 MiBの上限を持ち、超過・timeout・非zero終了は内容を表示しない。候補は最大20,000件である。

本文は UTF-8 regular file の読み取り専用 text-viewer で、512 KiB を上限とする。binary、UTF-8 でない file、
directory、FIFO、target root 外へ解決される path は safe error として表示し、内容を読まない。FIFO の writer を待たずに拒否する。pathはroot directoryの
descriptorから各要素をno-followで開き、検査後のsymlink差し替えでroot外へ向けられない。表示行に含まれる terminal
control / bidi control は無害化する。`/` は大文字小文字を区別する literal 検索を開始し、入力中の文字 / paste /
`Backspace` で query を編集する。先頭から最大 20,000 件の一致箇所を highlight して現在位置を強調し、検索入力を
終えた後は `n` / `N` で次 / 前の一致へ循環する。`l` は行番号、`w` は長い行の折り返しを切り替え、どちらも
初期値は off である。
検索入力中の `Enter` / `Esc` は query を保持して入力を終える。通常の本文で `Esc` を押すと候補、fuzzy filter、
file scope、行番号 / 折り返し設定を保持した finder へ戻り、finder の `Esc` は overlay を閉じる。

### Artifacts

生成物の閲覧操作はこの節を正本とする。保存・保管の契約は
[daemon の session artifacts](05-daemon.md#session-artifacts-と削除前の保管)を参照する。

| 入口 | 表示対象 |
|---|---|
| session 行の Artifacts アイコンと件数をクリック | クリックした session の生成物 |
| Closeup の `artifact` | 選択中 session の生成物 |
| Closeup の `artifact all` | workspace 直下・全 session・保管済みの生成物 |
| Overview の `artifact` / `artifact all` | workspace 直下・全 session・保管済みの生成物 |

Artifacts はユーザー向けの成果物がある利用可能な session で、Agent 状態行の右端にアイコンと件数を下線付きで表示する。
件数・一覧・統合検索は[成果物の掲載規則](05-daemon.md#session-artifacts-と削除前の保管)に従う。
未取得・0件の場合は表示しない。取得に失敗した場合は件数の代わりに `!` を表示し、クリックして一覧内のエラーを確認できる。
件数は背景で約1秒ごとに更新する。次の取得が成功すると件数表示へ戻り、0件なら表示を消す。
表示は PR 件数などと同じ [Icons 設定](#settings-scope-と-workspace-entry)に従い、`nerd_font` では箱のアイコンと件数、`text` では `Artifacts N` とする。クリックしても現在の pane と session 選択は保持する。
`Ctrl-O f` は[統合検索](#統合検索)を開く。`Tab` で Artifact を選ぶと成果物を横断検索できる。
sidebar が16桁未満の場合は label を省略し、`artifact` コマンドまたは統合検索から開く。
TUI を開いた後に作成した session や、別の client が追加した session の成果物も、開き直さずに閲覧する。
削除後に同名の session を作り直した場合は、新しい session の成果物を表示する。
削除・削除中を検知した session の一覧や本文は閉じる。読み込みと外部表示は worker 上で最新の daemon の
session ID・利用可否を確認し、処理中に対象が変わった結果も破棄する。古い一覧から同名の新しい session を開かない。

sidebar のクリック対象は表示済み frame の配置から解決する。警告の吹き出し・作成中の表示・スクロールで
行の位置が変わっても、表示した session と操作対象の ID を一致させる。クリックで一覧を開いた操作も
後続入力として扱い、session 作成や pane 起動の完了で閲覧中の一覧や入力先を切り替えない。

一覧は Pull Request と同じ中央モーダルで、session 名・active / retained・ファイル名を行に表示する。
workspace 直下の成果物は session 欄に `workspace` と表示する。
統合検索などから直接開いた場合は、選択した 1 件をすぐに一覧に表示する。
選択中の相対 path も表示するため、同名のファイルや異なる保管 snapshot を区別できる。
文字入力で session 名や path を絞り、↑↓ で選ぶ。Enter は選択ファイルを OS の関連付けアプリで開く。

一覧と本文で `Ctrl-S` を押すと「Save a copy」が開く。初期値は `~/` で、絶対パスを貼り付けると初期値を置き換える。
`Tab` で入力末尾のフォルダ名を補完する。候補が 1 件なら末尾に `/` を付け、複数なら共通部分と候補を表示する。続けて `Tab` を押すと候補を順に選べる。
隠しフォルダは `.` を入力したときだけ候補に含める。候補が 128 件を超えた場合は文字を追加して絞り込む。
既存の保存先フォルダを絶対パス、`~`、または `~/Downloads` のような形式で入力・貼り付けし、`Enter` で確定する。
選択ファイル 1 件（64 MiB 以下）を元のファイル名でコピーし、関連素材は含めない。保存先のフォルダ作成や同名ファイルの上書きは行わない。
保存に失敗したら入力したフォルダを修正して再試行できる。`Esc` は確定前なら取り消し、保存処理中なら入力画面を閉じて処理を続ける。
保存が完了すると元の一覧または本文に戻り、選択と絞り込みを維持する。選択がない場合や本文の検索入力中は保存画面を開かない。

一覧と本文の `Ctrl-C` は選択中の成果物の絶対パスをクリップボードにコピーする。コピー元は一覧に掲載された元ファイルで、保管済みなら保管先のパスになる。
選択と絞り込みを保ったまま結果をモーダル内に表示する。選択がない場合や本文の検索入力中はコピーしない。`c` は一覧の絞り込みや本文検索に入力できる。
外部表示の対象は txt / md / csv / json / html / htm / pdf /
png / jpg / jpeg / gif / webp / svg で、実行ファイルや application bundle は渡さない。
外部表示に未対応の形式には、その旨と Tab によるテキスト表示の案内を出す。directory や
特殊ファイルの拒否とは区別する。
外部表示の処理中・成功・失敗は一覧内に表示し、失敗しても選択と絞り込みを保持する。
成功表示は OS の起動 helper の正常終了を意味する。helper の異常終了は失敗として表示し、標準入出力は端末へ流さない。
2 秒以内に終了を確認できない場合は `Open result unconfirmed. Check the external app.` と表示し、外部アプリでの確認を案内する。
テキスト本文から外部表示を要求した場合も、結果をスクロール位置にかかわらず本文の上に表示する。
別のファイルへ移動した場合や一覧を閉じた場合、遅れて返る結果は新しい閲覧へ表示しない。
一覧の Tab は File Preview のテキスト本文を開き、本文の Tab は関連付けアプリで開く。
本文の検索入力中は Tab で外部表示せず、Enter / Esc で検索入力を終えてから受け付ける。
外部表示は専用 worker が検証済み file を、本人だけが読める OS temporary directory へコピーして開く。
公開ツールで登録した項目を選ぶと一覧に確認点を表示する。HTML / Markdown / SVG の外部表示は登録時に指定された素材だけを同じ相対配置へコピーする。従来のパス文字列だけの項目は相対参照を保つため同じ Artifact directory をコピーする。画像・PDF・通常テキスト等は選択 file だけをコピーする。
元の file の差し替えや session 削除で、外部アプリが別の path を開かないようにする。directory は `0700`、file は `0600` とする。
1 回のコピーは asset を含めて 64 MiB までで、実行中 1 件・待機 1 件を超える要求は一覧へ再試行の案内を返す。
アプリは helper 終了や TUI 終了後にも読み込むため、成功・未確認のコピーは OS の temporary 領域へ残す。
未確認の helper やアプリは終了させず、自然終了を回収する。失敗が確認できたコピーは取り除く。
本文から Esc で一覧へ、一覧から Esc で元画面へ戻る。空の一覧には確認用のファイルを `artifacts/.index.json` に登録する案内を表示する。

Git の tracked / changed / ignore 判定を使わず、`artifacts/` の掲載対象ファイルを列挙する。横断一覧は
workspace 直下の `artifacts/`、`.usagi/sessions/<name>/artifacts/` と `.usagi/artifacts/<name>/<snapshot-id>/` を対象とし、作成途中の保管先は表示しない。
たとえば `artifacts/workspace-member-removal/index.html` は `artifact` の一覧から Enter で開ける。
ファイル一覧は開き直すと更新される。パス逸脱・symlink・特殊ファイルは拒否し、読み込み失敗は一覧内に表示する。
テキストのサイズ上限・UTF-8 判定・制御文字の無害化は File Preview と共通である。

### Git diff

選択中 session または workspace root の unified diff を読み取り専用の中央モーダルで表示する。選択先自体が Git 作業ツリーのルートであることを確認し、上位のリポジトリしか見つからない場合は差分を表示しない。入口は workspace 共通の `Ctrl-O u`（選択中 session があればその worktree、なければ workspace root）、Closeup の `diff [base]`、Overview の `diff [base]`、およびコマンドパレットの `diff` である。モーダル内のキー割り当ては [11. キーバインド](11-keybindings.md#modal-と-drawer) を正本とする。

| 比較モード | 内容 |
|---|---|
| `Working tree` | `HEAD` に対する作業ツリー・staged の変更（初回 commit 前は index の staged 変更）と untracked 非無視ファイル |
| `vs <base>` | integration base（`refs/remotes/origin/HEAD` / `refs/heads/main` / `refs/heads/master`、なければ `HEAD`）との merge-base 差分と untracked 非無視ファイル |

削除をステージした後、同じパスに未追跡のファイルを作り直すと、削除した内容（`D`）と現在の内容（`?`）を別々の行で確認できる。表示件数の上限には 2 件として数える。
再読込や比較モードの切替では、同じパスに複数の行があれば選択中の状態と一致する行を優先する。

広幅端末では左にファイル一覧（状態バッジ `A`/`M`/`D`/`R`/`?` と `+A/-D`）、右に unified diff 本文（追加・削除・hunk ヘッダの配色付き）を並べる。狭幅端末では focus 中のペインを全幅表示する。Git の実行は専用背景 worker で `-c core.quotePath=false --no-ext-diff --no-textconv --no-color --unified=3 --src-prefix=a/ --dst-prefix=b/` に制約し、2 秒 timeout・2 MiB 出力上限・最大 200 ファイル・1 ファイル 2,000 行上限で打ち切り、`PreviewAuthority` と request ID で古い応答や削除済み session の結果を拒否する。untracked ファイルは File Preview と同じ安全読込境界を通り、バイナリや 512 KiB 超のファイルは省略通知として一覧に残す。

## Sidebar mascot

Home の左 sidebar は footer の直上に usagi を表示する。frame は reducer が所有する tick でだけ
進み、瞬きと耳の動きは純粋 render で決まる。装飾 animation は 6-phase clock の各 phase を 8 tick 保持し、
見た目が同じ 4 つの resting phase は同じ frame へ畳んで約 4fps に抑える。
`USAGI_REDUCE_MOTION=1` では静止する。mascot block の直下には常に 1 行の空行を予約し、footer、
session viewport、pending row と重ならない。狭いペインでは menu の viewport を優先して mascot block 全体を
省略する。この tick が idle な Home の再描画をどれだけ発生させるかは [frame 予算](#frame-予算) が決める。

presentation が表示安全な message を供給した場合だけ、mascot の上に黄色太字の角丸 speech bubble を出す。
bubble は `╰─┬─╯` の tail を mascot の頭へ向け、Unicode 表示幅で折り返し、各行を sidebar 幅に clip する。
message が無いときは無言の mascot のままで、renderer はダミー文言を生成しない。bubble と mascot は装飾であり、
入力 focus や terminal tab の input owner を取得しない。modal は Home frame の上に合成されるため、mascot は背景の
一部として残る。

message の既定の供給元は**正常系以外の daemon 状態**である。[feedback](#feedback-と終了) が daemon 切断・再同期要求・
操作エラー・端末エラーのいずれかのとき、その安全な要約を 2 行の bubble にして bottom-left のうさぎに出し、一目で
異常に気づけるようにする。健全な正常系（feedback 無し・進行中 progress・再接続完了）はうさぎを無言に保つ。error ID を
含む詳細は footer の feedback 行に委ね、bubble には載せない。呼び出し側が明示 message を与えた場合はそちらを優先する。

mascot の右には最大 3 行の観測 status（sidecar）を並べる。sidecar は rabbit 自身の行に重ねて描くため、
mascot block の予約行数を増やさず session viewport の容量を奪わない。各行は rabbit の幅に揃えた同じ列から
始まり、幅が足りないときは rabbit との間隔を詰めてから sidebar 幅に合わせて clip する。現在の供給元は上から
[daemon health indicator](#daemon-health-indicator)（異常時だけ）、[session 状態別件数](#session-状態別件数)、
[Agent concurrency](#agent-concurrency)、daemon metrics（CPU / peak RSS）の 4 つで、表示 prefix は Icons 設定に従い、mascot block ごと
省略される狭幅ではいずれも表示しない。後ろ 2 つは同じ metrics snapshot から来るため、snapshot が無ければ
どちらも出ない。

`peak RSS` は [daemon 起動後の最大常駐メモリ量](04-ipc.md#daemon-metrics) を示す。
daemon status modal では MiB、sidebar では 1 GiB 未満を MiB、1 GiB 以上を GiB で表示する。

**供給元は 4 つだが枠は 3 行しかない**。4 つとも語ることがあるときは **Agent concurrency 行が譲る**
（異常な daemon の方が急を要する報せであり、常設の件数・CPU / peak RSS 行の位置も動かさないため）。この取捨は
合成側で明示的に行う。widget の上限に任せると、代わりに最下段の CPU / peak RSS 行が無言で消えるからである。

### daemon health indicator

sidecar の最上段に、**異常または要注意のときだけ** daemon health の 1 行を出す。**正常なら行を出さない**ので、
正常時の Home frame は indicator 導入前と同一である。3 行が揃っても mascot の予約行数は変わらない。

health は**診断専用の projection** である。reducer state に載らず、Effect を生まず、command の可否・resource
ownership・fence の判定には一切参加しない。材料は表示専用の daemon metrics
（[4. daemon IPC](04-ipc.md)）だけで、永続化もしない。daemon 切断・再同期要求は
[feedback](#feedback-と終了) と mascot の speech bubble が正本であり、health はそれを二重に報告しない。
health が担うのは「観測できているか」と counter 由来の劣化だけである。

| 判定 | 表示ラベル | 条件 | 表示 |
|---|---|---|---|
| （静か） | — | 一度も観測していない（daemon 不在・lane 未起動）、または劣化していない | 行を出さない |
| daemon 無応答 | `daemon unresponsive` | 観測済みで、最新 sample が 30s 以上古い | danger |
| metrics 停滞 | `metrics lag` | 観測済みで、最新 sample が 6s 以上古い | warning |
| 端末出力の欠落 | `output dropped` | retention window から捨てた量が 1MiB/s 以上を 3 sample 連続 | warning |
| 端末出力の滞留 | `output backed up` | PTY reader が queue 待ちした量が 256KiB/s 以上を 3 sample 連続 | warning |
| PR 検出の欠落 | `PR scan partial` | PR projection queue の満杯で確定済み出力を scan せず捨てた | warning |
| 更新の取りこぼし | `updates dropped` | metrics tick の取りこぼしが毎秒 1 件以上を 3 sample 連続 | warning |
| background worker 停止 | `worker stopped` | 長寿命 worker が異常終了し daemon が graceful shutdown を開始した | danger |

daemon metrics の counter は process の生存期間で単調増加するため、値や「一度でも増えたか」で判定すると
**一度警告したら消えない indicator** になる。加えて端末出力の欠落は bounded retention window の通常動作で、
忙しい agent では常時増える。そのため判定は次の 4 つを守る。

- **rate で見る**。sample 間の差分を経過時間で割った毎秒レートを閾値と比べる。単発のバーストは通らない。
- **連続で見る**。閾値超えが規定 sample 数続いて初めて点灯する（PR 検出の欠落は通常動作でないため 1 回で点灯する）。
- **減衰する**。点灯は最後の該当 sample から 10s で消えるため、事象が止まれば indicator も消える。
- **再 baseline する**。counter の後退（daemon 再起動）、sample 時刻の後退、schema の変化、5s を超える観測の
  空白（再接続直後）では差分を取らない。したがって再接続の 1 発目が警告になることはない。

観測の停滞（freshness）は counter 由来の理由より優先する。停滞した snapshot から計算したレートを表示しない。
worker 停止は同じ daemon incarnation では回復しないため、endpoint retirement 前の snapshot に process-local failure count が
1 以上なら点灯する。graceful shutdown 後に起動した新しい incarnation では count は 0 へ戻る。
metrics lane の失敗中も直前 sample が保持されるため（[背景観測 lane](#home-frame-loop-と背景観測-lane)）、
「観測が止まった」ことは sample の時刻でしか判定できない。判定は sample 列と現在時刻だけの純関数であり、
現在時刻は renderer の入力（[frame material](#frame-material-と再描画の判定)）として渡す。

表示は `⚠` と短い理由だけで、raw な端末出力・path・secret・error ID を載せない。理由は閉じた語彙から選ぶため、
自由文が indicator に流れ込む経路そのものが無い。**Nerd Font glyph は使わない**（`⚠` は speech bubble と同じ
BMP 記号）。狭い sidebar では文言を落として記号だけに縮退し、記号も置けない幅では行を出さない。

### session 状態別件数

sidecar の常設行として、表示中 session の **running / waiting / failed 件数**を出す。件数は daemon 権威の
projection から毎フレーム導出する派生値であり、[metrics](04-ipc.md) schema にも TUI の reducer state にも
別の情報源を作らない。導出の入力は 2 つとも既に Home へ届いているものを使う。

| 入力 | 権威 |
|---|---|
| session ごとの lifecycle | daemon の session lifecycle snapshot |
| session scope の Agent phase 集約 | daemon の Agent phase 報告（[interrupted Agent の tab 投影](#interrupted-agent-の-tab-投影と選択時-resume)と同じ projection） |

分類は既存語彙だけで決め、新しい状態語彙を増やさない。1 session はちょうど 1 クラスに属するため、3 つの
件数の合計が session 数を超えない。

| クラス | 条件 | 色 |
|---|---|---|
| `fail` | lifecycle が `failed` | Danger |
| `wait` | `fail` でなく、phase 集約が `waiting` | Warning |
| `run` | `fail` でなく、phase 集約が `running` | Success |
| （非計上） | 上記以外（`absent` / `ready` / `done`） | — |

- 優先順位は `fail` > `wait` > `run` である。`failed` 行に古い phase 報告が残っている 1 フレームでも二重計上しない。
- **`failed` は lifecycle だけが権威**である。`ended` / `exited` / `interrupted` は phase 集約の `done` へ畳まれて
  非計上となり、失敗としては数えない。`interrupted` は daemon 再起動後に runtime identity を証明できなかった
  daemon 所有の projection 状態で、resume 可能な履歴であるため（[interrupted Agent の tab 投影](#interrupted-agent-の-tab-投影と選択時-resume)）、
  使用不能な checkout を意味する `failed` とは別の事実である。
- **0 件のクラスは描かない**。3 つとも 0（session が 0 件の場合を含む）なら行自体を出さない。
- **daemon metrics が無くても出る**。件数は metrics observation と独立に導出するため、metrics 未取得でも
  sidecar にこの行だけが載る。
- 表示専用であり、click や絞り込みの操作は持たない。

### Agent concurrency

sidecar の常設行として、daemon が Agent launch を admit する際の **使用中/上限**を出す。値は daemon の admission
権威が報告した [agent concurrency projection](04-ipc.md#agent-concurrency-projection) そのものであり、TUI は
runtime を数え直さず、上限の定数も持たない。対象は Agent runtime の pool だけで、generic terminal capacity とは別物である（正本は
[5. daemon](05-daemon.md#agent-concurrency-projection)）。

| 状態 | 表示 | 色 |
|---|---|---|
| 使用中あり（上限未満） | Agent icon / `Agents` と `3/16` | 上限の 3/4 未満は dim、3/4 以上は Warning |
| 上限到達（次の Agent launch は拒否される） | Agent icon / `Agents` と `16/16` | Danger |
| idle と報告された | Agent icon / `Agents` と `0/16` | dim |
| daemon が報告しない（metrics schema 3 より前の peer） | Agent icon / `Agents` と `—` | dim |

- **`0/16` と `—` を描き分ける**。前者は「daemon が idle と報告した」であり、後者は「daemon が何も言っていない」
  である。報告されない level を 0 と描くと、枠が空いているという誤った断定になる。
- 表示専用であり、この行から launch の可否を判断しない。次の launch を拒否するかは daemon が admit の瞬間に決める。
- 狭幅では他の mascot 行と同じ幅へ clip し、うさぎ自体が入らない幅では mascot block ごと省略される。
- **sidecar の 3 行が埋まるときはこの行が譲る**。[daemon health indicator](#daemon-health-indicator) が点灯し、
  かつ [session 状態別件数](#session-状態別件数)と daemon metrics も出ている場合、この行だけを落として
  health / 件数 / CPU・memory の 3 行を残す。異常時の frame は indicator 導入時と同一に保たれる。

## Closeup pane

Closeup pane の tab state は target-scoped registry が正本である。workspace root と各 session は同じ
registry API の別 entry を持ち、entry は pending、live tab、stable selection、forced action modal state を
所有する。session の切替は entry を破棄しないため、session A の create / completion / exit / close は session B
の tab、選択、modal state を変えない。background target の event はその entry だけを還元し、表示中 target の
attach や Closeup 遷移を発生させない。

Closeup tab は pending operation、live `TerminalRef`、または terminal を持たない完了済み document を持つ。pending completion は同じ
`OperationId` にだけ対応し、terminal live tab は完全な `TerminalRef`、完了済み document tab は operation で識別する。表示中 target の選択中 live tab だけを
attach し、選択外または background target の tab は background のまま保持する。

右ペインは session 名の右に tab を Chrome 風の chip として描き、その直下に active marker を置く。前面の Closeup では表示中の chip をクリックして tab を切り替えられる。click は描画と同じ表示幅・clipping で解決し、表示 index を pane reducer が所有する stable identity に変換して選択する。chip の表示順・label は表示専用であり、選択は pending / document の `OperationId` または terminal live の完全な `TerminalRef` から投影する。
幅が狭い場合も ANSI を閉じた上で chip を clipping する。pending chip は固定幅のまま tab 名の文字ごとに
低速の highlight wave を流す。
Agent の live / interrupted chip と daemon modal の runtime 一覧には、daemon の起動記録から作成元 badge を添える。
badge は完全な `TerminalRef` と一致した runtime からだけ投影する。分類と Unknown の意味、CLI からの詳しい調査は
[Agent の作成元と起動記録](05-daemon.md#agent-の作成元と起動記録)を参照。
tab が無い target は、灰色の静的うさぎと `a: agent / t: terminal / Enter: actions` の案内を、それぞれ
右ペイン幅の中央に表示する。描画前に clip して各灰色 SGR を reset で閉じるため、狭幅でも後続の
画面へ色が漏れない。この空状態は tick や runtime 接続に依存しない。overlay はこの Home frame を背景のまま合成する。

Closeup action modal の表示と input owner は explicit overlay と forced action state から導く。ここでの
「tab 有無」は pending・live・document のいずれの tab も 1 枚として数える（live pane の有無ではない）ため、起動待ちの
pending tab がある間も action modal を自動表示せず、その wave を覆わない。Switch で
`Ctrl-O Ctrl-A` を実行した場合は、選択 target の Closeup action を開いて modal に input を渡す。tab が 1 枚も無い
Closeup は空の pane を表示し、`a` / `t` で直接起動し、`Enter` で action modal を開く。tab が 1 つ以上で
forced state が無い Closeup は tab が input を所有し、action modal は自動表示しない。tab があるときに action modal
を再び出すのは `Ctrl-O Ctrl-A` だけである。action modal が前面にある間の `Esc` / `Ctrl-C` は、tab の有無や forced
表示か base surface かに依らず、modal だけを閉じて背面の Closeup へ戻る。Switch へ戻る操作は
`Ctrl-O Ctrl-O` が所有する。modal が所有する間、tab selection、close、terminal passthrough は dispatch しない。

Closeup action で `agent`、`terminal`、または `diff` を確定すると、同じ pending tab を即座に一覧へ表示する。completion まで
入力がなければ completion はその tab を選択して live / document tab に置換し、入力があれば自動選択を取り消す。この focus は
session 作成と同じ interaction gate であり、受付時の interaction count を completion 時と照合して一致したときだけ steal する
（読んでいる画面から focus を奪わない）。diff は terminal identity を持たない
document tab として完了し、安全な document 本文を tab の content area に描画する。session の `terminal` は daemon が stable session / worktree scope を解決して起動する
`login-shell` であり、TUI はローカル PTY を生成しない。session が利用可能でない、または daemon が応答しない場合は
pending tab を取り除き、daemon が返した安全な理由を `Terminal failed to open` modal に表示する。
modal は `Enter` / `Esc` / `Ctrl-C` で閉じ、同じ理由を空 pane の feedback にも保持する。
別の modal がすでに入力を所有している場合はそれを奪わず、Home notice に理由を保持する。
`Ctrl-O [` / `Ctrl-O ]` は tab を巡回し、`Ctrl-O {` / `Ctrl-O }` は
選択 tab を前後へ並べ替える。`Ctrl-O x` / `Ctrl-O Ctrl-X` は generic Terminal / document / interrupted Agent tab と、
daemon へ未送信の client-owned pending launch を閉じる。close 後は次の tab（末尾なら直前）を stable identity で選択し、最後の tab を
閉じたときだけ target selection と Closeup action の空状態へ戻る。generic Terminal の close は foreground command を
割り込んだ後に shell へ `exit` を送り、tab を閉じて終了観測まで同じ terminal の復元を fence する。このため後続の
`terminal open` は終了済み terminal を inventory から再利用せず、新しい shell を起動する。終了観測より先に open が同じ
terminal を返した場合は `terminal is still closing; try again` として拒否し、古い scrollback を再表示しない。pending launch は送信済み operation を推測して再送・cancel しない。

`terminal new` は embedded pane を作らず、選択 session の worktree を cwd とするプラットフォーム標準の terminal を
別ウィンドウで開く。起動要求を発行した時点で Closeup action modal だけを閉じ、背面の Closeup へ戻る。

live Agent tab は daemon inventory に存在する限り表示し、client-side の detach だけでは非表示にしない。
live Agent で `Ctrl-O x` / `Ctrl-O Ctrl-X` を入力すると、対象 CLI へ `Ctrl-D` と同じ EOT (`0x04`) を送り、runtime の終了を
要求する。tab は入力直後に推測で消さず、daemon が終了を観測した時点で閉じ、同じ観測で sidebar・Garden の membership と
実行枠を更新する。終了入力を配送できなかった場合は tab を残して pane の safe feedback を表示する。

interrupted Agent は終了対象の live PTY を持たないため、同じ close chord で選択 lineage を TUI の durable display intent へ
dismiss して tab を閉じる。この mutation は continuation・session scope・最後の exact `TerminalRef` を一括保存するため、local
slot が失われ inventory からだけ復元された tab でも、refresh・daemon reconnect・TUI reopen で復活しない。保存失敗や CAS
競合では tab を閉じず safe notice を表示する。dismiss は provider conversation や daemon runtime record を削除せず、resume / spawn
も発火しない。

shell が attach するのは、現在の active target に属する selected foreground terminal、2 つの workspace drawer を同時に
開いた場合の入力を持たない root surface、workspace drawer の背後に置く selected managed terminal だけである。通常は 1 件、
drawer が 1 つなら root foreground と read-only な managed background の 2 件、両方なら最大 3 件になる。drawer が背景を
全幅 / 全高で覆っても managed background は通常の Home geometry で維持し、drawer の開閉だけでは resize / detach しない。
drawer 以外の遷移で surface / target / tab が表示対象から外れた時点でその subscription を detach する。
その他の background target と選択外 tab の terminal coordinator は bounded cache にだけ保持し、foreground stream lane からは外す。
**定常状態の観測のために 1 frame が同期 request を出すことはない**: foreground の出力取得も background tab の exit 観測も
[背景 observation lane](#背景-observation-lane) が別 thread で行い、描画スレッドはその結果を非ブロッキングに drain するだけである
（利用者の操作が起こす attach / input / resize / detach は従来どおり描画スレッドから同期送信する）。
どちらの lane が exit を報告した tab も自動で閉じる。最後の live tab が exit したとき、tab が 1 枚も残らなければ
Closeup の action 空状態へ戻る（interrupted history などの非 live tab が残っている場合は tab surface に留まる）。
描画スレッドから同期送信する attach / input / resize / detach も含め、request ごとの実効 deadline は
[4. daemon IPC#terminal lane の per-request budget](04-ipc.md#terminal-lane-の-per-request-budget) が正本である。

### pane launch の command worker と常駐 stream の分離

Agent / terminal の launch は session create と同じく worker で実行する。ただし **launch command の client と常駐する terminal
stream の client は別物**である。worker は共有された launch client を借りるだけで、live pane の subscription・poll・input・
resize・detach を担う stream client には触れない。したがって launch が遅い・応答しない・panic する間も既存 pane の IO と TUI の
入力・終了はそのまま続き、focus 中のキーストロークが busy で失われることはない。pending chip は request を受け付けたフレームから
completion まで既存の共有 shimmer wave を表示し続ける。completion が到着した後の次フレームでは、request 受付後に入力が
なかった場合だけ同じ stable identity の live / document tab を選択する。

launch の admission と失敗の収束は次の規則で bound する。Agent / generic terminal、workspace root / session、foreground /
background のいずれも同じ規則に従う。

| 事象 | 規則 |
|---|---|
| 同時 launch | launch client を使う worker は同時に 1 件だけで、残りは可視の pending tab として queue に並び completion 後に着手する |
| queue 上限の超過 | daemon へ送らず、その 1 pane を typed Busy completion で即座に完了させる（pending tab を無制限に積み上げない） |
| worker panic | catch して同じ pane を safe failure completion へ収束させる。client は借用されただけなので失われず、次の launch は通る |
| completion channel の消失（workspace exit） | worker の送信は無害に捨てられ、stream client も launch client も worker と一緒に失われない |
| late / 重複 / 未 admit の completion | launch fence が一致した completion だけが admission slot を解放し、operation fence が一致した pane だけを完了させる |

hung request 自体の deadline は本節の責務ではなく、
[IPC の attempt deadline と reconnect budget](04-ipc.md#attempt-deadline-と-reconnect-budget)が所有する。pane launch は
通常の TUI 操作とは別の background policy を使うため、設定 env の `op read` が 1Password の承認を待っても interactive
deadline では失敗せず、pending chip のまま daemon の bounded な secret 解決完了を待つ。

#### 同一 process の pending operation identity

pending pane と daemon の答えを結ぶ identity は、**controller が pending tab のために発行した 1 つの `OperationId`**
だけである。この節はその同一 process 内の規則の正本で、wire 側の identity と digest の契約は
[4. daemon IPC#agent operation identity と final の相関](04-ipc.md#agent-operation-identity-と-final-の相関)（Agent）と
[4. daemon IPC#generic terminal request](04-ipc.md#generic-terminal-request)（generic Terminal）が正本である。

| 段 | 規則 |
|---|---|
| controller → worker | pending tab を作った `OperationId` をそのまま launch request に載せる。Agent / generic terminal、workspace root / session で同じ |
| worker → daemon client | client adapter は別の `OperationId` を発行せず、その identity をそのまま daemon へ送る。Agent の答えは request と同じ identity・同じ intent digest・request scope に属する `TerminalRef` を検証してから返し、generic Terminal は同じ identity を [#518 の launch operation 契約](04-ipc.md#generic-terminal-request)へ渡す |
| daemon の答え → pending | その identity の pending tab がこの process に残っている間だけ完了させる。close 済み・置換済みの tab は復活させない |
| 検証に落ちた答え | pane を成功させず safe failure に収束させる（別 operation の side effect を pending へ promote しない） |

response が失われた・timeout した場合は、その pane を安全な失敗として閉じるだけで、**別の `OperationId` で blind retry
しない**。TUI を開き直したときの in-flight launch の replay や `OperationId` の再利用も行わず、復元は
[workspace open 時の pane 復元](#workspace-open-時の-pane-復元) の inventory 観測だけが決める。

### live terminal の出力表示と入力

選択中の foreground live terminal tab は、daemon が所有する PTY の出力を右ペインへ描画し、キー入力をその PTY へ
そのまま送る。TUI が使う同期 IPC client は push される stream event を受け取れないため、出力は **poll** で
取得する: foreground 化したときに一度 attach して daemon の **semantic screen checkpoint** と output offset を
受け取り、以降は redraw ごとに `Resume { after_offset }` で offset 以降の出力だけを取得する。attach では
checkpoint から screen を復元し（履歴の control byte を再生しない）、以降の suffix を**その復元済み parser**へ
feed する。screen は最小の VT screen（印字・
`CR` / `LF` / `BS` / `HT`・行折返し・カーソル移動・背景色を引き継ぐ行/画面消去（BCE）・文字削除/消去（DCH / ECH）・scroll region を含む画面スクロール・Reverse Index（`ESC M`）・SGR の色と属性（標準/256/RGB の `;`・`:` サブパラメータ形式および太字・薄字・斜体・下線・反転・取り消し線）・alternate screen buffer）で、
その screen 行を右ペインへ clip して表示する。背景色・反転・下線・取り消し線を持つ空白セルおよび空白行は末尾トリムで落とさず描画を維持する。PTY output の適用は parser state だけを更新し、retained scrollback 全体の
描画 cache は作らない。各 frame は現在の viewport に必要な行 window だけを ANSI 付き表示へ投影し、URL 検出もその
window に接する折返し logical line までに限定する。このため通常の output・idle redraw・scroll 操作は 10,000 行の
scrollback 全体を文字列化・全走査せず、表示行数と必要な折返し範囲に比例する。selection / copy は利用者が明示的に
開始したときだけ untrimmed な retained cells 全体を snapshot し、ドラッグ中の出力から選択対象を固定する。選択 highlight が
残っている frame も全 snapshot を再投影せず、通常表示と同じ viewport window だけを ANSI 付き表示へ投影する。
live の input cursor は現在セルを反転して表示する。output offset に gap があるとき、または daemon が
resync を要求したときは local に継ぎ足さず、daemon の atomic snapshot（再 attach）で置き換えて、その後の出力取得を継続する。

行末まで文字が埋まると、次の文字を印字するまで自動折り返しを保留し、右端にカーソルを表示する。
全角文字では左右どちらのセルにカーソルがあっても 1 文字全体を反転する。
保留中に改行（`LF`）やカーソルの上下・左移動を受け取ると、保留を解除し、右端のセルを起点に移動する。
例えば幅 4 桁の端末で `abcd` の直後に `LF` と `X` が届くと、`X` は次の行の 4 桁目に表示される。
結合文字や色の変更、カーソル位置の問い合わせでは折り返しの保留を維持する。

幅 0 の結合文字は同じ行でカーソル直前の文字に付ける。例えば「カ」と結合濁点を別々に受信しても、
表示とコピー結果は「ガ」になる。行末や全角文字の後でも、元の文字の幅・色とカーソル位置を保つ。
表示幅が変わらない組を順に 1 文字に合成し、合成できない記号は到着順に 1 セルあたり 2 個まで保持する。
行頭や空白の直後の結合文字、表示幅を変える記号、上限を超える記号は無視する。

checkpoint は `output_offset` 時点の完全な screen state（可視 grid・scrollback とその oldest-row origin・cursor・saved cursor・
scroll region・SGR・alternate と背景 primary buffer・decoder の途中状態・DEC synchronized output（mode 2026）の bounded な未 commit bytes・application cursor / bracketed paste / mouse protocol）を含むため、retention の先頭が
UTF-8 / CSI / OSC / SGR / alternate の途中でも reconnect 前後で可視セル・cursor・style が一致し、
`cells_with_scrollback` を使う selection / copy history も untrimmed な参照と一致する。
DEC synchronized output の開始から終了までは committed screen を描画し続け、終了 sequence が PTY chunk を跨いでも
更新後の frame を atomic に公開する。未完了 bytes は 128 KiB で上限を設け、終端を失った stream は上限到達時に通常描画へ
fail open して daemon/TUI の保持量を bounded に保つ。

`Resume`（poll）は**描画スレッドでは行わない**。専用接続を持つ背景スレッド（foreground poll pump）が、attach 済みの
terminal を fetch して per-terminal の read-ahead バッファへ積み、描画スレッドは redraw ごとにそのバッファを**非ブロッキングに
drain** するだけである。daemon が一時的に応答できない間（例: dispatch 中に agent lock を保持している間）に固まるのは背景
スレッドの fetch だけで、描画・入力ループは即座に応答を続ける。attach で得た output offset を pump に登録し、再 attach
（reconnect / resync）では新しい snapshot offset で登録し直してバッファと fetch offset をリセットする。`Resume` は daemon 側で
接続にも subscription にも紐づかない stateless な操作なので、この専用接続の破棄・再接続は input の subscription・exactly-once
ledger・input sequence に影響しない。`Resize` は attach / input とは別の deadline 付き接続で送る（低頻度なので描画スレッドから
同期送信でよい）。失敗した geometry 同期は 100ms から 2s 上限の指数 backoff で再試行し、frame tick ごとに socket を
開き直さない。要求 geometry は pending として保持し、daemon の ACK までは decoded local screen を最後に同期済みの
geometry から破壊的に縮めない。成功した resize だけが local screen の geometry を確定し、foreground poll pump を
interactive cadence へ wake する。attach / input / detach は
従来どおり単一接続に載せる。この共有接続の epoch と subscription 無効化は
[connection epoch と subscription 無効化](#connection-epoch-と-subscription-無効化) が正本である。

#### stream 失敗の回復

**exit 以外の stream 失敗は、すべて同じ再 attach で回復する**。attach は subscription を取り直し、daemon の
atomic checkpoint から screen を組み直し、daemon 自身の `next_input_seq` を採用するため、失った cursor・
古くなった `TerminalRef`・input ordering のずれのいずれに対しても回復手段はこの 1 つである。したがって pane は
失敗の種類で運命を分けず、100ms から 2s 上限の指数 backoff で再 attach を続ける。
foreground poll worker の fetch が panic した場合も worker を終了させず、途中まで使用した owner 接続を破棄してから
一過性の接続失敗として同じ再 attach に流す。次の fetch は新しい owner 接続を確立する。
これにより daemon・Agent・PTY が動作中なのに観測 thread だけが消え、最後の screen が永久に静止する状態を作らない。

| 状態 | いつ入るか | 次に何が起きるか |
|---|---|---|
| live | attach 済みで streaming 中 | 出力を適用し、入力を PTY へ送る |
| 再接続待ち | exit 以外の attach / `Resume` 失敗（daemon 不通・resync 要求・stale な参照・ownership 不明・input ordering のずれ） | backoff 満了ごとに再 attach する。復帰するまで最後の screen を静止表示し、入力は安全な理由付きで拒否する |
| detach 済み | target / tab が現在の frame から不可視になった | 自分からは再 attach しない。再び foreground または Director 背景として可視になった frame で attach する |
| exit 済み | process の終了を観測した | 最終 screen を保持し、tab は inventory 観測とともに閉じる |

detach と失敗の区別は状態名ではなく**予約された再試行の有無**であり、背景へ回した pane が勝手に attach を
奪い返すことも、失敗した pane が TUI の再起動まで回復しないこともない。daemon が拒否し続ける失敗
（二度と受理されない `TerminalRef` など）も同じ backoff で再試行し続ける。上限に達した backoff で
attach 1 往復 / 2s、しかも attach 済みの表示対象（通常 1 件、workspace drawer 中でも最大 3 件）に限られるため、
「自力で戻れない pane を表示し続けない」ことを優先する。

再 attach で live へ戻った pane は、失敗の種類にかかわらず reconnect として扱い、`Reconnected` feedback と
PR target の再同期を 1 度だけ発行する。

入力の順序は fence ではなく**待機 queue が空であること**が所有する。fence が外れたあとの drain が失敗で
中断されると queue だけが残るため、その状態で受け取った keystroke は PTY へ直接書かず queue の末尾へ入れ、
pane が live へ戻った frame で古い順に送る。

#### 背景 observation lane

daemon の出力・exit を観測する lane は 2 本あり、どちらも描画スレッドの外で、専用接続と bounded cadence を持つ。
Home の inventory（decision / session / PR / metrics）を観測する 4 lane は
[Home frame loop と背景観測 lane](#home-frame-loop-と背景観測-lane) が正本で、この 2 本とは観測対象も cadence も別である。

| lane | 観測対象 | primitive | cadence |
|---|---|---|---|
| foreground poll pump | attach 済みの表示対象 terminal（通常 1 件、workspace drawer 中は root surface と managed background の最大 3 件）の出力 | `Resume { after_offset }` | 出力がある間は interactive（8ms）。無出力が続くと 64ms 上限まで倍々に後退し、出力・attach・入力・resize で即座に interactive へ戻る |
| background inventory pump | detach 済み background tab の **exit metadata だけ** | scope 単位の `Inventory` | 2s。失敗中は 500ms から 8s 上限の指数 backoff |

この分離により、idle な TUI が生む daemon request は frame rate（約 62.5Hz）ではなく上表の cadence で決まり、pane 数にも比例しない
（foreground は attachment 対象 surface 数により高々 3 件、background は tab 数ではなく **scope 数**に比例する）。

- background lane は `Attach` も terminal 単位の `Resume` も**送らない**。workspace drawer の背景として attach 済みの
  managed terminal は foreground poll pump が扱い、background lane へ重複登録しない。detach 済み tab の観測 primitive は
  scope inventory だけである。
- background で bound するのは exit metadata の観測時刻（cadence + queue 遅延 + request deadline 1 回分）だけであり、**final output byte の取得時刻は bound しない**。
  final output は tab を foreground 化して再 attach したとき、または [completed entry](#exited-terminal-の-completed-entry) を history から明示選択したときに
  read-only に読む。
- inventory が `live: false` として列挙した tracked terminal だけを exit として扱う。reply から単に欠落している entry は exit とみなさず、
  次の観測へ持ち越す（partial / 誤 routing な inventory で tab を閉じないため）。要求した scope 外の entry を含む reply は失敗として backoff する。
  exit の適用待ちの間は同じ `TerminalRef` を再登録しない。同じ scope に新しい terminal が加わればすぐに観測する。
- background lane は各 scope への送信前にも watch の世代を確認し、対象が変わった古い要求を省く。
  workspace を閉じるときは処理中の scope の観測を終えた時点で停止し、残りの scope への要求を送らない。
- 各 lane は完了を **exact `TerminalRef` / scope + connection epoch + 要求時の cursor / watch generation** で fence する。focus 切替、resync、
  [epoch 変化](#connection-epoch-と-subscription-無効化)、tab の開閉で in-flight だった応答は新しい cursor へ適用せず捨てる。
- 1 つの ref / scope につき in-flight request は高々 1 件で、遅い owner に対しては request を積まず round を coalesce する。read-ahead バッファ、
  watch する scope / terminal 数、exit queue、1 frame あたりの exit 適用数はいずれも bounded である。バッファ上限超過は resync 要求へ変換する。
- lane が劣化した（fetch 失敗、overflow resync、inventory 失敗、scope 不一致、queue / watch の drop）ときだけ、workspace を閉じるときに
  各 lane の counter を [failure log](05-daemon.md#failure-logging) へ 1 行記録する。描画スレッドの外で完了する lane の失敗は UI に出ないため、
  これが後から追跡できる唯一の痕跡である。

#### connection epoch と subscription 無効化

attach / input / detach は**全 pane が 1 本の persistent connection を共有する**。daemon は connection が終わる
とその connection の attachment をすべて解放するため、wire の subscription id だけでは attachment を特定できない。
client は subscription を `{wire id, connection epoch}` として session に結び付け、epoch は**共有 transport を
破棄した時点で**進める（次に開いた時点ではない。破棄と再接続の間に古い subscription を current と誤認しないため）。

| 失敗 | 共有 connection | epoch | 他 pane への影響 |
|---|---|---|---|
| 完全に受信した protocol error（`resync_required` / `stale_target` など）、decode できない `Ok` body、非終端の `Accepted` | 保持する | 変わらない | 無い。当該 pane だけが resync / typed feedback へ進み、他 pane は subscription と ledger を保つ |
| transport 破断（EOF、frame 破損、write 失敗） | 破棄する | 進む | 全 pane の subscription が同時に無効になる |
| resize lane・[foreground poll pump・background inventory pump](#背景-observation-lane) の失敗 | 触らない | 変わらない | 無い。当該 lane だけを開き直し、attachment も input ledger も無効化しない |

epoch が進んだ session は、`Resume` も `Input` も送る前に **fresh attach** を行う。したがって recovery 後の最初の
打鍵は新しい subscription で一度だけ書かれ、解放済み attachment に対する effect-zero 拒否で失われない。
無効化された subscription の `Input` は接続を開く前に client 内で拒否するため、effect は確定して 0 である。
[background inventory pump](#背景-observation-lane) も同じ epoch で fence する。epoch が進むと in-flight の観測結果を捨て、
新しい epoch が使えるようになった時点から exit metadata の観測上限を測り直す。

detach は次の 2 つを local no-op として扱う。どちらも現在の connection と、他 pane が持つ attachment を変えない。

| local no-op にする detach | 理由 |
|---|---|
| old epoch の subscription | daemon はその attachment を connection とともに解放済みで、現在の connection には存在しない subscription の解放を要求することになる |
| 同じ terminal の新しい attach に置き換えられた superseded subscription | 新しい attachment とその出力登録（poll pump）は置き換え後の subscription が所有する |

epoch は attach ごとに新しい resource を作らず、client-local な transport の incarnation を数えるだけである。
replacement terminal を spawn することはない。どの endpoint へ送るかは epoch ではなく request が持つ
`TerminalRef.daemon_generation` が決め、connection と cursor は generation ごとに独立して保持する
（[4. IPC の owner generation routing](04-ipc.md#owner-generation-routing)）。

epoch は lane 集合全体を数える。1 つの lane を失ったときに全 subscription を無効化するのは、無効化しすぎても
再 attach で済む一方、無効化が足りないと daemon が既に解放した attachment で input を fence してしまうためである。
generation が 1 つのときは、この 2 つは同じ意味になる。

#### snapshot negotiation と legacy 限定表示

TUI は checkpoint 経路を **capability と negotiated revision の両方**で判定する（wire 契約の正本は
[4. daemon IPC#snapshot payload と revision](04-ipc.md#snapshot-payload-と-revision)）。

| daemon | client が使う経路 | 表示 |
|---|---|---|
| `terminal.screen-checkpoint.v1` を広告し共通 revision が 2 | checkpoint から復元し、suffix を feed | 履歴を含む通常表示 |
| capability 不在、または共通 revision が 1 | **legacy raw tail を parser へ流さない** | 履歴復元不可の限定表示。空の screen から `output_offset` 以降の live 出力だけを描画し、footer に履歴が復元できない旨を表示する |

任意の byte 境界で切られた raw tail は UTF-8 / CSI / OSC の途中から始まり得るため、限定表示では tail を
**一切 decode しない**（escape を文字として露出させない）。capability を真実源とするので、revision だけが
2 に見えても capability を広告しない daemon は限定表示へ fail closed する。

#### 要求 geometry と実効 geometry

pane が要求する geometry と、terminal が実際に取っている geometry は別物である。**同じ terminal は
複数の TUI window から同時に attach され、PTY は attach 中の全 window の要求の最小値を取る**
（正本は [5. daemon#共有 viewport（複数 client の geometry）](05-daemon.md#共有-viewport複数-client-の-geometry)）。
したがって client は次のように扱う。

| 値 | 何か | 使い道 |
|---|---|---|
| 要求 geometry | 自分の pane の viewport | attach request に載せて宣言し、以後は pane のサイズが変わったときだけ `Resize` で送る。最小値に負けても frame ごとに再送しない |
| 実効 geometry | attach snapshot と resize 応答が返す daemon 権威の geometry | local screen を組む幅・高さ。pane より小さければ余りは空白のまま描く |

実効 geometry が要求より**大きい**場合は pane に収まらないため、同期 fence を解いて次の redraw で
自分の viewport を再要求する。実効 geometry が要求と異なる間は「他の window と共有中でその viewport は
`cols`x`rows`」を footer feedback に出す（他の失敗表示があればそちらを優先する）。

#### revision fence

復元は revision fence を通す。old / new state を混在させず、失敗した snapshot は表示しない。

| fence | 条件 | 挙動 |
|---|---|---|
| revision | snapshot の terminal `revision` が既に適用した revision より小さい（stale snapshot） | その snapshot を破棄して subscription を外し、同一 attach 内で 1 度だけ atomic snapshot を再取得する。なお古いなら typed resync（`Reconnecting` + backoff）へ落とし、直前の screen をそのまま残す |

checkpoint の geometry は fence の対象ではなく、**採用する**。daemon が単一 PTY の権威であり、
自分の要求と違う geometry の snapshot を拒否すると、小さい window と共有した瞬間に再 attach を
繰り返しながら壊れた幅で描き続けることになるためである。bound 違反で reject された checkpoint
（未知 schema version・範囲外 geometry など）は同じ経路で fail closed する。resize が daemon へ
届かなかった attach も daemon 権威の geometry で復元し、viewport 同期の失敗だけを feedback に
表示する（attach 可能な terminal を隠さない）。

terminal pane の接続状態と footer feedback は `TerminalSession` の状態をそのまま投影する。

| 状態 | 入力 | poll / retry UX |
|---|---|---|
| `Live` | subscription と input sequence で送信。subscription が[無効化された epoch](#connection-epoch-と-subscription-無効化) のものなら、送信前に fresh attach する | output offset から継続取得する。epoch が無効化されている場合は `Resume` の前に fresh attach する |
| `Reconnecting` | 新しい入力は typed failure として拒否する。直前の ACK を失った場合はその入力を未配送と断定せず effect unknown を表示する | 100ms から始まり 2s を上限とする指数 backoff 後、同じ `TerminalRef` を attach して snapshot resync する |
| `Disconnected` | typed failure として拒否 | stale target または明示的 detach の終端で、自動 retry しない |
| `Orphaned` | typed failure として拒否 | ownership unknown の終端で、自動 retry しない |
| `Exited` | typed failure として拒否 | 最終画面を保持し、自動 retry しない |

一時的な `unavailable`、input effect unknown、および
[revision fence](#revision-fence) が拒否した snapshot が `Reconnecting` へ遷移する。再 attach 成功時は backoff をresetし、新しい
connection-owned subscriptionを使う。input sequenceはclient-local connection epochが変わった場合だけ0へresetし、
同じepoch上のcursor-gap/resync/detach→reattachではdaemon ledgerに合わせてnext sequenceを保持する。
tab close / detach は予約済み retry を取り消す。
retry 中に replacement terminal を spawn せず、stale / orphaned / exited を一時切断として再試行しない。

primary screen から押し出された行は 10,000 行を上限とする local scrollback として保持し、right pane は live bottom を基準に
表示する。alternate screen のスクロールは現在の full-screen frame の一部であり、過去 frame を scrollback へ混在させない。ホイールは live program の DEC input mode に従う。mouse reporting（1000 / 1002 / 1003）が有効なら pointer cell を program の encoding（既定 / UTF-8 / SGR）で PTY へ送り、mouse reporting のない alternate screen では application cursor mode に合わせた上下キーを送る。通常の primary screen のときだけ、ホイール上/下で usagi の retained history を古い出力方向／live bottom 方向へ 3 行移動する。描画前に ready になった同方向・同一 cell の wheel burst は最大 32 notch まで 1 action に集約し、移動量を保ったまま frame rebuild / diff / flush を 1 回にする。逆方向・別 cell または wheel 以外の最初の event は次回へ保持して入力順序を変えず、上限到達時はいったん描画する。`Ctrl-O ↑` / `Ctrl-O ↓` は program の mode に関係なく usagi の履歴を 1 行ずつ動かす。新しい
snapshot で履歴が短くなった場合は offset を有効範囲へ正規化する。`↑` / `↓` は scrollback 操作に予約せず、PTY の
history navigation へそのまま送る。right pane の footer の直前には常に 1 行の空白を置く。

**live bottom から離れている間、表示中の行は Agent の追記で動かない**。viewport が live bottom
（offset 0）にある間だけ新しい出力へ追従し、遡っている間は追記された行数を offset へ足し戻して同じ
retained 行を描き続ける。live Agent は読んでいる最中も出力するため、この保持がないと 1 行遡るたびに
窓が同じだけ前へ滑り、履歴の同じ位置に留まれない（[指示モード](#指示モードdirector-mode)の root Agent で顕著）。
live bottom へ戻すと追従を再開する。各 primary / alternate buffer は oldest retained row の
monotonic origin を持ち、viewport は row count と origin の両方から追記数を算出する。したがって 10,000 行上限や
daemon の cell / checkpoint frame budget で oldest row の eviction と追記が同時に起き、retained row count が
変わらない場合も同じ surviving content を保持する。buffer が切り替わった場合は別の座標系として扱い、
一方の origin を他方の追記量へ混ぜない。保持している間は live bottom までの距離が会話とともに伸びるため、
`Ctrl-O End`（ScrollBottom）が 1 手で live bottom へ戻して追従を再開する。

出力は mouse drag により選択でき、drag 開始時の press cell から終点までを含めて、drag を離すと選択した ANSI を含まない表示テキストを OS clipboard にコピーする。
複数の物理行を選択すると、PTY の明示改行の直前にある行末の空白を除いて改行する。自動折り返しは改行を挿入せず、
全角文字が収まらずに空いた右端のセルや、端末幅の拡大や文字の削除でできた行末の余白を除いて連結する。
幅 4 桁で折り返した `abc界` と `abc 界` は再接続後もそれぞれ元の文字列になる。右端に空白を出力した後で
カーソルがその桁に戻っても、折り返しの手前の空白は残る。選択の終点までに明示的に選んだ空白も残す。

drag 中も drag を離した後も、選択範囲は右ペインに reverse-video で示し続ける。Agent の返信描画が primary / alternate screen の
DECSTBM scroll region を動かした場合は、VT parser が報告する retained-row motion を同じ buffer の選択表示へ適用する。
したがってコピー対象は drag 開始時の snapshot のまま変えず、ハイライトだけが選択した行と一緒に自動スクロールする。
scroll region から完全に押し出された行はハイライトから外す。選択は右ペイン content 内の通常左クリック、次の drag が
新しい選択を始めるか、その terminal が論理 close / bounded cache eviction されるまで terminal identity ごとに保持する。
別 terminal へ focus が移った間は非表示になり、focus が戻ると scroll offset・selection・feedback を復元する（release で即座に消えない）。保持中の選択は OS 標準の copy shortcut（macOS: Command+C、Linux: Ctrl+Shift+C、Windows: Ctrl+C）で再コピーできる。この click は text selection
だけを解除し、sidebar の navigation / activation、modal の入力所有、PTY への入力を変えない。選択の可視化は選択した桁全体に及び、行末の空白 padding や
選択範囲に含まれる空行も反転する（agent が描く空白 padding 中心の画面でも選択が消えない）。各 OS の copy shortcut 以外のキー入力は
コピーに使わず、`Ctrl-C` を含めて live terminal へそのまま送る。
clipboard adapter は macOS の `pbcopy`、Windows の `clip.exe`、
Wayland の `wl-copy`、X11 の `xclip` / `xsel` を現在の環境に応じて使う。利用可能な backend がない場合は copy を成功扱いにせず、
安全な feedback を表示する。各 backend は専用 process group と stdin writer を同じ owner が持ち、250ms の deadline 後は
TERM → 50ms grace → KILL → reap を完了してから次の fallback へ進む。親が先に終了して子孫だけが pipe を保持する場合も
同じ cleanup を適用し、writer/reader を残さない。copy は同期 `&mut ClipboardPort` の単一 lane なので同時 worker/queue を作らず、
burst も1件ずつ収束する。入力は1 MiB、stdout/stderr は各8 KiBを上限とし、超過時は既存 clipboard を成功扱いで変更しない。

出力中の `http(s)` URL は左クリックで OS 既定ブラウザに開ける。URL が載るセルは下線で装飾し、クリック可能で
あることを示す。drag で非空の選択が成立した release は**コピー**、選択が生じない素のクリックだけを**リンクオープン**として扱い、
両者は排他である（選択中はリンクを開かない）。クリック位置のセルを保持中の行/列へ写し、行末で折り返した URL は 1 本に結合して
開く。端末の自動折り返しに加え、agent（Claude Code など）が自身の幅で URL を折り返し、続きを字下げした行も、右端（1 列の余白を許容）まで達した行の末尾と次の行の字下げ後の先頭がともに URL 文字であれば字下げを除いて結合する。
`│`・`┃`・`║`・`|` の縦罫線と左右 1 桁の空白で区切られた表では、同じ位置のセル内で折り返した URL も
結合し、前半・後半のどちらからでも開ける。罫線・余白・隣の列はリンクに含めず、横罫線や列位置の変化を越えて結合しない。
折り返しはセルの最終桁が空白でないことから推定するため、折り返しと同じ配置の明示的な改行は区別しない。
URL 上でないセルのクリックはブラウザを開かず、通常クリックとして保持中の選択だけを解除し、scrollback offset は変えない。検出・検証は純粋コアが担い（`http(s)`
スキームのみ許可し、制御文字・ESC・空白・非 ASCII を拒否する）、起動直前にも再検証してから argv で spawn するため、ANSI/端末制御
列がブラウザ引数へ渡らない。起動は [PR modal と browser effect](#pr-modal-と-browser-effect) と同じ browser effect（macOS `open` /
Linux `xdg-open` / Windows `rundll32 url.dll,FileProtocolHandler <url>`）を使い、未対応 platform・起動失敗は TUI を乱さず safe feedback にする。
pointer の release は PTY へ入力として転送しない。

live terminal に focus がある間、leader が無い `Ctrl-C` / `Ctrl-Q` / `Ctrl-D` / `Ctrl-X` / `Ctrl-?`（`Ctrl-/`）以外の
非 prefix キー入力（修飾キー・raw bytes・Tab・矢印など）は management ではなく PTY へ送られる。Director Console も同じ
経路を使い、通常文字・paste・編集キー・`Enter` を横取りする command composer や入力 bar は置かない。
修飾キーなしの矢印は通常 CSI 列、`Home` / `End` はシェルの行頭・行末移動に使う `Ctrl-A` / `Ctrl-E` として送る。
プログラムがアプリケーションカーソルモード（DECSET 1）を有効にすると、再接続直後も含めてこの 6 キーを SS3 列で送る。
`Ctrl-A` / `Ctrl-E` 自体はどちらのモードでも同じ制御文字として送り、`Enter` は `CR` に符号化する。

端末では bracketed paste（DECSET 2004）を有効にし、複数行の貼り付けを 1 つの paste イベントとして受け取る。PTY 側の program が DECSET 2004 を要求している間だけ bracketed paste マーカー（`ESC[200~` … `ESC[201~`）で包んで転送し、agent が埋め込まれた改行ごとに 1 行ずつ実行せず 1 ブロックとして挿入できるようにする（貼り付け内に含まれる終了マーカーは注入対策として除去する）。要求していない間は元の text をそのまま転送し、マーカーを文字として混入させない。tab 巡回、PR modal、Closeup/Switch の遷移は
`Ctrl-O` prefix（tab の `Ctrl-O [` / `Ctrl-O ]`、PR の `Ctrl-O p`、Preview の `Ctrl-O v`、Switch の `Ctrl-O o`）だけが所有する。前面 modal や forced action modal がある間は
その modal が入力を所有する。入力は subscription と単調増加する input sequence で fence し、同じ打鍵を二重送信しない。
daemon の input ACK は `Written` だけを通常成功とする。`Failed` は 0 byte 適用を表示し、`Ambiguous` は
`applied_prefix` byte 適用後の effect が不確定であることを表示する。`Cached` は内側の outcome へ正規化する。
これら有効な ACK は非成功を含めて sequence を 1 つ進め、既存 subscription を保ったまま次の入力を送れる。

Live でない、subscription がない、または definitive な送信前 failure は success と扱わず、未配送を safe feedback として
footer に表示する。一方、request write 後に transport / ACK を失った入力は delivery が unknown であり、未配送と断定しない。
その入力を blind replay せず `Reconnecting` へ移り、利用者が不確定な command を認識できる feedback を残す。
未知の ACK variant、範囲外の `applied_prefix`、過剰に深い `Cached` も同じく fail closed とする。
ACK lossと`Ambiguous`のmutation uncertaintyはtransport recoveryや後続`Written`では消さず、複数件をcount + first/latestで
集約する。現行UIにはclear操作を置かず、session破棄と daemon の durable outcome resolution だけがこれを解く。後から
stale/orphaned/exited/resize failureが起きた場合はcurrent terminal errorを先に表示し、prior input uncertaintyも同じfooter
feedbackへ合成して隠さない。

ACK を失った入力は表示だけでなく、その pane の **ordering fence** になる。fence がある間の打鍵は PTY へ送らず生成順に
bounded queue（既定 64 件 / 8 KiB）へ保持し、footer は「順序を保って保留中」であることと待ち件数を示す。queue が満杯に
なった打鍵は typed backpressure として拒否し、黙って捨てたり順序を入れ替えたりしない。fence は次の redraw tick で
daemon へ**当該 operation の outcome 照会**を送って解消する（同じ bytes は再送しない）。`Written` なら uncertainty を
撤回して queue を順序どおり流し、`Failed` / `Ambiguous` なら outcome をそのまま投影してから流す。daemon が記録を
持たない `unknown` の場合は fence を latch し、以後は照会も再送も行わない。fresh connection epoch は
`input_seq` を 0 へ戻すが、未収束 operation と queue は保持する。identity・wire・ledger の bound は
[4. daemon IPC#terminal input identity と cross-connection replay](04-ipc.md#terminal-input-identity-と-cross-connection-replay) を正本とする。

terminal は起動時点と resize 後の右ペイン実幅・高さで geometry を要求するため、shell の right prompt も pane 内に収まる。geometry が変わると TUI は PTY と decoded local screen を resize する。過去の cursor 移動列は新しい幅で再生せず、過去行を含む既存セルを clip して行数を増やさない。daemon 不通・stale・orphan は安全な
feedback だけを表示し、local PTY を生成しない。

Closeup の `agent [-m <cli>]` は既存 session だけで実行できる。TUI は選択した CLI を product-neutral な
profile ID（`claude` / `codex` / `agy`）へ解決して durable operation に渡し、argv・model・secret は組み立てない。
TUI は daemon の accepted response 後に Agent pending tab を置き、同じ operation の成功 final が返す
完全な `TerminalRef` にだけ attach する。daemon 不通、拒否、未知・古い completion では local spawn や
名前からの terminal 推測をしない。

daemon inventory の tab 復元は presentation の `restore`、attach/resume、stream、resync は
`terminal_session::TerminalSession` が担当する。output cursor に gap が
ある場合は local output を継ぎ足さず、daemon の atomic snapshot で置き換える。resize は geometry の
変化時に送り、失敗した場合は同じ pending geometry を capped exponential backoff で再試行する。ACK 後にだけ
右ペインの VT screen を resize して PTY と同じ viewport に確定する。detach はこの client の
subscription を外すだけで、PTY を kill しない。daemon が exit を報告した terminal または Agent は、その
live tab と client subscription を直ちに外し、残る tab または Closeup の空状態へ戻る。

`agent [-m <cli>]` は active な session だけを対象にする。`-m` を省略した request は
[config の `default_model`](#settings-scope-と-workspace-entry) を解決して明示 profile として送る。controller が発行した
`OperationId` は pending tab と IPC request で同一のまま保持され、adapter は同じ ID の effect を一度しか
送らない。accepted の間は Agent pending tab を残し、replay を含む final は workspace と session が一致する
完全な `TerminalRef` のときだけ pane reducer へ渡し、選択された tab に `TerminalSession` が attach する。

```text
Closeup agent ─► LaunchAgent(operation, profile?) ─► daemon Agent request
       │                         │                         │
       │                         └─► pending Agent tab      └─► accepted / replayed final
       │                                                           │
       └─ root / invalid profile: safe inline feedback             └─► fenced TerminalRef ─► attach
```

transport failure、unknown / duplicate final、別 workspace または別 session の terminal final は local spawn、
request retry、attach を行わない。failure は pending tab を除去し、daemon が安全と保証した文言を
`Agent failed to start` modal と空 pane の feedback に表示するとともに
`<data dir>/logs/error-YYYY-MM-DD.log` に記録する。modal は `Enter` / `Esc` / `Ctrl-C` で閉じる。
別の modal が入力を所有している場合はそれを奪わず、Home notice に理由を保持する。確認して閉じると、
tab-less Closeup の action modal に戻る。TUI の Agent / terminal daemon 接続、request、response correlation / decode
の異常と、画面全体へ返る未処理の IO error も同じログへ action と safe reason を記録する。request body、argv、
環境変数、provider 出力は記録しない。

## Closeup の agent CLI 選択

Closeup の `agent` は `-m`（長形式 `--model`）で起動する agent CLI を選ぶ。この節が v2 の agent CLI 選択の正本である。

| 入力 | 起動する CLI | daemon profile / model |
|---|---|---|
| `agent` | config の `default_model` | 解決した CLI の profile（既定 model） |
| `agent -m claude` | Claude Code | `claude`（既定 model） |
| `agent -m claude:<model>` | Claude Code | `claude` / `.usagi/config.toml` で許可された `<model>` |
| `agent -m codex` / `codex:<model>` | Codex | `codex` / 既定または許可された `<model>` |
| `agent -m agy` / `agy:<model>` | Google Antigravity CLI | `agy` / 既定または許可された `<model>` |

- **候補は起動できる CLI と workspace 許可モデルだけ**である。合成ルートは起動時に provider CLI を実行せず、executable の PATH lookup
  だけで `AvailableModels` snapshot を一度作り、process lifetime を通して
  Config、Closeup、Director に同じ値を注入する。加えて workspace の `.usagi/config.toml`（`[agents.<cli>].models`）で
  設定された非 `default` モデルを `<cli>:<model>` 候補として Action menu の展開行・Tab 補完・Director の `New` chooser に表示する。
  候補にならない CLI は `that agent CLI is not installed`、未設定のモデルは `that model is not configured for this agent CLI` として
  TUI 側で拒否し、daemon 側でも `.usagi/config.toml` の allowlist を fail-closed で再検証する。
  - snapshot は process lifetime を通して固定である。CLI の install を反映するには TUI を起動し直す。
- **default は config の `default_model`** である。Action menu の展開行は default の行に `(default)` を付ける。
  `<cli>:default` はモデル未指定と同じく provider CLI の既定モデルを使う。
  default の CLI が install されていない場合は `the configured agent CLI is not installed` として拒否する。
- daemon が CLI の未認証・readiness 不成立などで起動を拒否した場合は、daemon が返した安全な復旧理由を error modal に
  表示する。protocol rejection を接続失敗へ置き換えないため、`agent -m codex` では install・sign-in を確認して再試行
  すべきことを画面上で判断できる。
- **Tab 補完**は Prompt mode の入力欄と Action menu の filter で同じ文法を使う。`agent -m a` → `agent -m agy`、
  `agent --` → `agent --model` のように候補が 1 つなら確定し、**候補が複数のときは Tab を押すたびに巡回する**
  （`agent -m c` → `agent -m claude` → `agent -m codex` → `agent -m claude`）。曖昧さで Tab が無反応になることはない。
  Action mode では `→` で `agent` 行を展開し、`↑↓` で `-m <cli>` を選ぶ。filter へ引数区切りを含む
  command line（`agent -m codex` など）を直接入力した場合も、その入力全体を submit する。
- daemon の同時実行枠が満杯の場合は `Agent slots full; exit one with Ctrl-D, retry` を表示する。すべての既存 Agent は
  tab に表示されるため、終了する Agent を選択して `Ctrl-D` を送ってから再試行する。Agent tab の close は非表示化しない。
- 位置引数（`agent codex`）も同じ語彙・同じ install 判定で受け付ける。`-m` の重複、値の欠落、複数選択、未知の flag は
  安全な文言で拒否し、modal を閉じない（拒否の文言は [Closeup 入力の拒否表示](#closeup-入力の拒否表示) が正本）。
- CLI 名の解決は大文字小文字を区別せず、`-` / `_` / `.` を同じ区切りとして扱う。`agy` は Antigravity CLI の executable と profile ID の両方を表す。

## Closeup 入力の拒否表示

Closeup の command 入力（Prompt mode の入力欄・Action menu の確定）が拒否されたとき、その理由を modal の中に
表示する。この節が Closeup の拒否表示と Tab 補完の巡回の正本である。

拒否された submit は effect を 1 つも生まず overlay を閉じないため、**画面に理由が出ないと Enter が無反応の
キーと区別できない**。したがって modal は最後の拒否理由を 1 行の danger 行として持つ。

| 状況 | 画面 |
|---|---|
| submit が拒否された | modal は開いたまま、入力を保持し、拒否理由を danger 行で表示する |
| submit が受理された | overlay が閉じ、modal（と拒否理由）は破棄される。起動は pending tab の wave が示す |
| 入力を編集した | 拒否理由は消える（古い理由を残さない） |

- 表示位置は modal の body 内で、Prompt mode は入力欄の直下、Action mode は入力欄と action 一覧の間である。
  どちらも枠の高さを変えず、Action mode で picker を展開しても押し出されない。理由の文言は幅で clip する。
- 文言は reducer が持つ安全な文言そのもの（`unknown agent CLI` / `that agent CLI is not installed` /
  `the configured agent CLI is not installed` / `agent accepts one -m selection` / `-m requires an agent CLI name` /
  `unknown agent flag` / `unknown closeup command: "…"` / `invalid close arguments` /
  `env takes no arguments (usage: env)` など）で、host path・argv・認証情報は含まない。
- **Tab 補完は候補を巡回する**。候補が 1 つなら確定し、複数なら Tab を押すたびに次の候補へ進み、末尾で先頭へ戻る。
  巡回は Tab を押し始めた時点の入力を基準に測るため、Tab 自身の置き換えで基準を失わない。入力の編集・`↑↓`・
  `→`/`←` は巡回を終わらせ、次の Tab は新しい入力から数え直す。command 名の補完は選択中の行から始まるので、
  `↑↓` で選んだ command はそのまま Tab で確定できる。

## Closeup Agent の手動確認

Agent profile を利用できる daemon を起動し、既存 session を選択して Closeup を開く。次の操作は実装済みの
runtime bridge を確認する手順である。profile の install 状態、認証内容、argv は画面に入力・表示しない。

| 操作 | 確認結果 |
| --- | --- |
| Action menu の Agent、または `agent -m codex` を確定する | 同じ session の `Agent` tab が出て、wave が daemon の pending operation を示す |
| matching final を daemon が replay する | pending が Agent tab に一度だけ置換され、選択中なら attach される |
| Agent が stdout を出力する | 選択中 Agent tab の pane に出力が表示される |
| 選択中 Agent tab で入力し、端末を resize する | 入力は一度だけ daemon に届き、geometry 変更時の resize は成功するまで再試行される |
| daemon を切断して再接続する | process を作り直さず、inventory で検証済みの選択 tab だけが attach/resync される |
| profile 未準備・daemon 不通・Agent exit を発生させる | pending tab は消え、Closeup の空 pane に戻る。起動が失敗した場合（Agent の正常終了と異なり）は、その safe reason を notice として表示する |

## workspace open 時の pane 復元

daemon は terminal / Agent runtime の権威 owner であり、TUI を閉じても runtime は daemon 内で継続する。
そのため workspace を開き直した（同じ client の再 open、または 2 つ目の client の open）とき、root scope の
**live Agent** は[指示モード](#指示モードdirector-mode)、root scope の **live generic Terminal** は
[workspace terminal drawer](#workspace-terminal-drawer)、各 available session scope の
**live Agent / Terminal** は Closeup の pane tab に復元する。root scope の Diff は復元しない。planned restart 中は active と draining の
両 generation が inventory に答え、完全な `TerminalRef` で merge / dedup した結果を投影する
（[4. IPC の owner generation routing](04-ipc.md#owner-generation-routing)）。

指示モードの live terminal 本文は Closeup 右ペインと同じ viewport component を使う。retained
scrollback 全行を受け取る選択中の frame でも、本文は live bottom を基準に `scroll` を反映した window だけを描き、
表示幅で clip する。copy・選択・link 操作の feedback は本文へ追加せず footer に表示し、feedback がある frame では
drawer の key hint より feedback を優先する。interrupted Agent の safe reason は terminal 本文ではなく専用の detail
行に表示する。

この inventory 復元は provider conversation resume を開始しない。managed session の `identity_unknown` /
interrupted Agent は sidebar の第 2 行、root scope の interrupted Agent は指示モードの選択中
conversation の専用 detail 行に、ID を含まない safe reason を表示する。TUI 起動、workspace open、daemon reconnect は
resume を自動送信しない。利用者による interrupted tab の明示選択が exact resume を開始し、選択済み tab は
`Ctrl-O r` でも再試行できる。managed session の CLI 操作には `session resume <name>` も使える。

- **two-source reconciliation**: daemon の unified terminal / Agent inventory が membership・liveness・PTY ownership の正本、
  `<data-dir>/tui/workspaces/<workspace-id>/agent-tabs.json` の `AgentTabIntent` が Agent tab の表示順・target ごとの保存選択の
  正本である。local state は workspace identity、完全な last-known `TerminalRef`、
  provider-neutral な `AgentContinuationRef` だけを持ち、provider ID、argv、environment、transcript、terminal output を
  保存しない。generic Terminal tab は従来どおり inventory だけから復元する。
- **タイミング**: 初回 frame を paint した後、UI event loop と別の daemon connection で
  [`terminal inventory`](04-ipc.md#generic-terminal-request) / `agent_inventory` / `terminal inventory` の順に取得する。
  前後の terminal snapshot が同一で、live Agent が両 inventory で一対一に対応する全量 observation だけを適用する。
  Agent launch / resume が成功した場合、または foreground poll / background inventory が Agent terminal の終了を検知した
  場合は、この dedicated restore lane を即座に wake し、session lifecycle の次回変更を待たずに sidebar・Garden・tab strip
  の membership を再観測する。
  transport・partial・不整合は controller 所有の capped exponential backoff で再試行し、初回 frame・キー入力・animation を
  待たせない。失敗時は last valid intent を空 snapshot で上書きせず、generic tab だけを部分適用せず、local spawn もしない。
  成功後も dedicated restore port を保持する。restore socket の passive EOF を検知し、current endpoint が再び接続可能になった
  ときだけ monotonic / coalesced connection epoch を 1 件発行して、その epoch につき fresh observation を一度送る。接続可能性は
  raw socket の open/close ではなく `unbound` hello の完了で判定し、framed protocol refusal も endpoint 到達として扱う。frame tick
  自体は inventory RPC を発行しない。restore request が slow / hung でも off-thread worker 内に隔離されるが、request deadline
  そのものは [IPC の attempt deadline と reconnect budget](04-ipc.md#attempt-deadline-と-reconnect-budget)の責務である。
- **投影**: saved Agent は完全な `TerminalRef` が両 inventory で trusted live と確認できたときだけ保存順で復元する。
  inventory にだけある live Agent は各 target の末尾へ continuation 順に追加する。
  generic Terminal は `TerminalRef` の昇順で、managed session では Agent の後ろ、root では
  workspace terminal drawer に追加する。
  `TerminalRef` は daemon 世代、terminal ID、workspace ID、session ID（root が先）、worktree ID の順に、
  各 ID を正規形 UUID の辞書順で比較する。saved ref が non-live でも同じ continuation が resumable なら slot intent を保持し、
  interrupted tab として root drawer または managed-session Closeup へ投影する。表示中 surface の selected foreground
  tab に加え、workspace drawer の背景にある selected managed tab だけを通常の Home geometry で attach / resync し、
  drawer に覆われても維持する。その他の background target と選択外 tab は detached のまま保持する。
  再観測時は、各 target の選択 tab が復元後も存在する限り現在の選択を維持する。live Agent / generic Terminal・
  interrupted・Pending・Diff のどれも再観測だけでは選択を奪われない。初回復元と選択 tab が消えた場合は保存選択・
  inventory の fallback を使う。
- **遅延応答 fence**: restore dispatch 時の UI interaction count と pane-registry revision を結果に持たせる。双方が一致する
  結果だけが durable Observe と pane projection を適用できる。遅延・順序外の結果は全体を拒否し、専用 port が戻り次第、
  fresh fence で一度だけ再観測する。後続の reorder・selection を上書きせず focus を奪わない。transport failure と
  fence rejection が同時なら transport failure を優先して outage backoff を維持する。
- **commit**: Agent tab の確定した order / selection は file lock 下の atomic read-modify-write で commit する。
  revision CAS が競合した場合は最新 state を読み直して stable continuation key ごとに mutation を適用する。stale
  Observe は最新 exact ref を stale candidate へ置換せず fresh observation を要求する。保存失敗時は reorder / selection の
  可視 UI を変えず、typed safe notice を表示する。coherent restore の
  `Observe` 保存だけが失敗した場合も、既存 Agent / pending / generic の順序と選択を変更せず、inventory-only Agent を表示しない。
  generic inventory の新規 ref だけを append / exact-dedup し、次の保存成功 observation が全量 membership / order を確定する。
- **session removal**: 成功した lifecycle snapshot の available session 集合は target 存在について authoritative である。集合から
  消えた session は target の selection / slots を同一 commit で除去する。他 target は保持する。session が allowed のまま
  inventory から runtime だけが欠落した場合は dormant slot を保持し、
  history retention の根拠にしない。available 集合の変更自体が controller の coalesced observation を1件要求する。既存 outage の
  backoff は短絡せず、旧集合で in-flight の結果は session-set fence で拒否して fresh 集合を一度だけ再観測する。

誤復元・二重 tab を防ぐため、次を守る。

| 入力 | 判定 | 動作 |
|---|---|---|
| schema 1 の legacy dismissal が保存されている | file load 時の schema migration | dismissal を一度だけ消去し、slot identity と order は保持する |
| schema 2 の dismissal が保存されている | current user intent | 同じ lineage の live / interrupted Agent を自動投影しない |
| saved exact ref が trusted live | unified terminal と Agent inventory の双方に完全一致 | 保存 slot へ live tab を 1 枚投影する |
| saved ref は non-live、同じ continuation は resumable | durable history は存在 | slot intent を保持して interrupted tab を投影するが、復元処理から resume しない |
| `live: false`（死んだ process / exited / orphan / identity_unknown） | attach 不可 | live tab を作らない。PTY master 復元不能は interrupted 契約に委ねる |
| authoritative に削除された session | 成功した lifecycle snapshot の available session 集合から消えた | target / selection / slots を同一 commit で除去する |
| allowed session 内の inventory 欠落 | session 自体は lifecycle snapshot に残る | dormant slot を保持し、別 target を復元する |
| scope mismatch（別 workspace / worktree / session） | daemon が scope 完全一致で filter | 列挙されない |
| saved generation が current active と異なるが、その owner generation が saved exact ref を live として列挙した | merged inventory が owner 自身の答えを持つ | 保存 slot へ live tab を 1 枚投影し、attach / input は owner endpoint へ配送する（[4. IPC の owner generation routing](04-ipc.md#owner-generation-routing)） |
| saved generation の owner が answer しなかった | partial inventory は absence ではない | last-known tab を `reconnecting` として保持し、interrupted へ変換しない |
| saved generation が trusted registry から消えた | verified retirement | tab を回収する。attach も input も別 generation へ再配送しない |
| exact-equal terminal row の重複 | `TerminalRef` / kind / live がすべて同じ | normalize して 1 row にする |
| conflicting terminal row / duplicate live continuation / Agent↔terminal 非全単射 | 同じ fenced ref の kind / live が競合する、または live Agent 対応が一意でない | observation 全体を拒否して retry する |
| daemon 不通 / partial / cross-RPC 不整合 inventory | coherent な全量 observation ではない | 全 pane restore を適用せず retry し、intent を変更せず local PTY も作らない |
| corrupt schema | current schema として読めない | private peer へ quarantine し、空 intent から安全に再構築する |
| future schema | current build より新しい | 元 bytes を保持して read-only にし、restore / mutation を適用せず typed notice を表示する |

### legacy dismissal の移行

schema 1 の `dismissed` / `dismissed_terminals` は、Agent close が live runtime の終了操作になる前の hide/reopen UX が書いた値である。
file adapter は schema 1 を読むと slot identity・order・selection を保持し、両 dismissal 集合だけを空にして schema 2 へ移行する。
移行後に interrupted close が書く schema 2 dismissal は current user intent であり、通常の coherent observation は消去しない。
future schema は元 bytes を保持して read-only とし、corrupt / scope 不整合は従来どおり quarantine する。

## resume data compatibility

旧 state の欠落は空の `AgentTabIntent` として読む。schema は versioned で、旧値から continuation や terminal を
推測する migration は行わない。TUI-local resume state が持てる terminal identity は完全な `TerminalRef`、Agent lineage
identity は daemon-issued `AgentContinuationRef` だけである。表示名、path、provider ID、単独の terminal ID から terminal
を探し直したり、新しい terminal を spawn したりしない。

| 復元時の入力 | 判定 | fallback |
|---|---|---|
| saved managed session target が snapshot に無い | target identity が stale | active pane にせず、Home は surviving session または `+ new session` へ reconcile する |
| saved `TerminalRef` が live inventory に無いが continuation history は残る | attach 不可 | slot を保持し live tab は投影しない |
| inventory から continuation が消えた | absence は retention / GC の証明ではない | slot を保持する。aggregate allocator / retention policy は [daemon の final retention と aggregate GC](05-daemon.md#final-retention-と-aggregate-gc)の責務 |
| terminal ID が同じでも daemon generation など fencing field が異なる | old / stale data | trusted owner が無ければ attach せず、名前や ID から置換しない |
| attach / resync が ownership unknown または transport failure | 継続性を証明できない | safe feedback を表示し input を無効化する |

この migration は旧値を推測変換しない fail-closed policy である。TUI-local data は表示・選択の
復元候補に限られ、terminal、PTY、session mutation の所有権は daemon に残る。

## exited terminal の completed entry

live restore（[workspace open 時の pane 復元](#workspace-open-時の-pane-復元)）が `live` runtime だけを tab へ
戻すのに対し、TUI 不在中・一時切断中に exit した Agent / generic Terminal の
tombstone へは、fresh TUI が **completed / read-only entry** として到達する。daemon が tombstone を retain し、
[`completed_inventory`](04-ipc.md#exited-tombstone-visibility) で final replay locator・exit status・workspace-global
visibility を返す（daemon 側の正本は [5. daemon](05-daemon.md#terminal-ownership)）。接続中に exit したときも、
final output を保持したまま completed entry へ到達可能にし、即時 auto-close で final を到達不能にしない。

completed entry は **read-only** である。input / resize / live Resume / spawn を一切送らず、daemon の bounded final
replay を表示するだけである。live tab とは別 identity（完全な `TerminalRef`）で持ち、`live` restore の tab と衝突しない。

tombstone が到達可能である期間は daemon の aggregate retention が決める（正本は
[5. daemon](05-daemon.md#final-retention-と-aggregate-gc)）。final は observed / unobserved を問わず minimum
visibility TTL の間は保護されるので、その間に completed entry を表示して `observe` / `dismiss` できる。TTL 経過後の
final は pressure 下で決定的な順に回収され、`dismissed` が最初、まだ見ていない `unobserved` が最後になる。回収後の
history 選択は typed な expiry になり、別 terminal の history へ fallback しない。TUI は inventory から entry が消えたことを
retention の証明として扱わず、この typed 応答だけを根拠にする。

### workspace-global visibility の投影

visibility は client-local な「既読」flag ではなく、daemon が authority を持つ workspace-global state（`unobserved <
observed < dismissed` の lattice と revision）である。TUI は completed inventory を取得し、次の純粋 projection で
completed tab と visibility command を決める。projection は入力の純粋関数なので、CAS conflict を merge した後の
再取得でも同じ結果へ収束する。

| tombstone の visibility | history からの明示選択 | 投影 |
|---|---|---|
| `unobserved` | なし | completed tab を一度だけ自動表示し、`observe`（CAS）を送って「一度見た」を記録する |
| `observed` / `dismissed` | なし | 自動表示しない（再通知・二重 tab を作らない） |
| `unobserved` / `observed` / `dismissed` | あり | 該当 exact `TerminalRef` を read-only で表示する。`dismissed` は解除せず runtime も resume しない |

- `observe` / `dismiss` は expected revision を伴う CAS で送る。conflict は authoritative snapshot を返すので、
  それへ merge して再投影する。late / out-of-order な write は `dismissed` を下げず、completed tab を復活させない。
  process-local な「見た」flag を authority にしない。
- 別 exact `TerminalRef` incarnation の visibility は独立する。close / dismiss しても別 incarnation を誤抑止しない。

## interrupted Agent の tab 投影と選択時 resume

daemon の crash / `SIGKILL` / cold stop-start / OS 再起動のあとでは旧 PTY は失われている。daemon は各 conversation
lineage を **interrupted runtime** と exact resume source として保持し、[`agent_inventory`](04-ipc.md#provider-conversation-resume-request)
で返す。TUI はこの inventory を、`live` restore（[workspace open 時の pane 復元](#workspace-open-時の-pane-復元)）とは
別の **interrupted tab** 群へ投影する純粋 reducer を持つ。projection は入力の純粋関数なので、refresh・reconnect・
重複 inventory でも同じ tab 集合へ収束し、二重 tab を作らない。

interrupted tab は live tab ではない。subscription、input、resize を一切持たず、保持する `TerminalRef` は
「もう attach してはいけない旧 incarnation」の識別と表示順のための値である。tab が持つ表示情報は closed vocabulary
（provider 種別・safe reason・safe phase）だけで、provider-native ID、argv、cwd、transcript、raw daemon error は
label・detail・feedback・log のいずれにも出さない。

### 投影規則

| inventory の入力 | 判定 | 投影 |
|---|---|---|
| runtime state = `interrupted`、scope が current workspace root または refresh 済み session 集合の内側 | 復帰候補 | continuation ごとに interrupted tab を 1 枚作り、root は drawer、managed session は Closeup へ投影する |
| 同じ continuation を `live` / `reserved` runtime が保持している | live が authority | interrupted tab を作らず live tab へ収束する |
| runtime state = `exited` / `reclaimed` | 完了 history | interrupted tab にしない（[completed entry](#exited-terminal-の-completed-entry) の責務） |
| 同じ continuation の interrupted record が複数 | resume 可能なものを優先し、次に daemon 世代、terminal ID の順で大きいものを選ぶ | 同順位なら先頭の 1 件を残す |
| exact-equal な inventory row の重複 | 同じ lineage | 1 枚に collapse する |
| `AgentRuntimeRef` の session と terminal の session が不一致 | scope を信頼できない | 投影しない |
| workspace / allowed session の外側、または別 workspace の inventory | scope mismatch | 投影しない |
| current dismissal が保存されている | 同じ continuation の interrupted runtime | tab を自動投影せず、inventory refresh / reconnect でも復活させない |
| resumable item が無い / `available: false` / reason が `explicit_resume_available` でない | metadata 不足・live 保持・supersede 済み | tab は表示するが resume 不可にし、safe reason だけを出す |
| target の lineage / runtime / workspace / session / worktree が当該 runtime と一致しない | 信頼できない target | target を捨て、resume 不可として表示する |

saved 表示順（[workspace open 時の two-source reconciliation](#workspace-open-時の-pane-復元)の slot 順）を
持つ lineage はその位置を保つ。local state に無い lineage はその後に、session ID（root が先）、daemon 世代、
terminal ID、continuation の順で昇順に並ぶ。したがって local state を失っても inventory から安全に再構成でき、
provider ID を推測しない。

sidebar の Agent 件数と Garden のうさぎは、この reducer が pane registry に残した exact
`(AgentContinuationRef, TerminalRef)` 集合を membership の正本にする。raw inventory に interrupted record があっても、
live lineage、dismissal、workspace / allowed session、session identity の fence で tab が落ちた場合は件数にも加えない。
したがって表示された interrupted Agent には必ず選択・resume・Remove / Keep の操作経路がある。daemon status modal は
診断面なので raw inventory row を引き続き表示できるが、actionable な sidebar / Garden membership には使わない。

### 明示 resume の検証

resume は利用者の明示操作だけが発火する。tab click、next / previous、Garden のうさぎ選択、または選択済み tab の
`Ctrl-O r` が該当する。TUI 起動、workspace open、inventory refresh、daemon reconnect、planned restart は
resume request を作らない。要求は選択中の exact tab の `AgentResumeTarget` と新しい
`OperationId` だけを送り、応答は次を **すべて** 満たしたときにだけ同じ tab を live へ置き換える。

| 検証 | 不一致時 |
|---|---|
| 応答の operation が、その tab で in-flight な operation と一致する | stale な応答として無視する |
| daemon が source → replacement relation を返した | 確認できないため置換しない（通常 launch の応答では置換しない） |
| 応答の `AgentContinuationRef` が tab の lineage と一致する | 別 conversation として拒否する |
| relation の `source` が tab の target の source と一致し、replacement runtime が source runtime と別 incarnation である | 別 source / 再利用として拒否する |
| relation の `replacement_terminal` と応答 `TerminalRef` が完全一致し、旧 `TerminalRef` と異なり、tab の scope 内である | 新しい terminal を得られていないため拒否する |

同じ tab に対する重複操作（double click）は in-flight な operation へ収束し、2 つ目の request も spawn も作らない。
拒否・失敗は interrupted tab をそのまま残し、provider ID を含まない safe reason と retry 可否だけを表示する。
daemon が返した拒否理由を表示し、成功・失敗のどちらでも inventory を非同期に再取得する。古い resume source や
応答を失った起動結果を最新の観測へ反映し、更新後の明示再試行では最新の exact target を使う。自動再試行はしない。
他の tab、他の history、selection、provider conversation、runtime record は変更しない。

### surface ごとの表示と操作

投影された interrupted tab は target ごとの pane registry entry に入り、root と managed session の history は
互いに混ざらない。classic の root は[指示モード](#指示モードdirector-mode)の Organization と Director Console、managed session は Closeup の live tab と
同じ tab strip に表示する。live restore は live membership だけを所有し、interrupted tab の membership・順序・
selection は projection だけが所有する。

cold restart 直後のように **interrupted tab しか無い target** でも、classic の root drawer は Organization、
managed-session Closeup は action launcher ではなく tab strip へ着地する（[Closeup pane](#closeup-pane) の入力所有者は
live PTY の有無ではなく tab の有無で決まる）。history tab は managed-session Closeup と root drawer のどちらでも
click または `Ctrl-O [` / `Ctrl-O ]` で明示選択する。resume 可能なら選択時に exact resume を開始し、選択済み tab は
`Ctrl-O r` で再試行できる。resume 不可なら Remove / Keep の確認 modal を開く。

| 状態 | tab label | 選択時の body |
|---|---|---|
| resume 可能 | `Claude (interrupted)` / `Codex (interrupted)`（metadata 無しは `Agent (interrupted)`） | `This conversation was interrupted. Resume starts a new Agent for it.` |
| resume 不可 | 同上 | 当該 [safe reason](#投影規則)（provider ID を含まない 1 行） |
| resume 中 | `Claude (resuming)` | `resuming this conversation` |

操作は次の順に進む。

1. resume 可能な interrupted tab の明示選択（または選択済み tab の `Ctrl-O r`）が opaque `AgentResumeTarget` と
   新しい `OperationId` を daemon へ送り、**その tab だけ**を resume 中にする。tab の位置・selection・他 tab は変わらない。
2. 応答が[明示 resume の検証](#明示-resume-の検証)をすべて満たしたときだけ、同じ slot の tab を新しい exact
   `TerminalRef` の live Agent tab へ置き換える。foreground だった tab だけが attach / resync する。
3. 置換した lineage は [two-source reconciliation](#workspace-open-時の-pane-復元)の slot intent へ新しい
   `TerminalRef` として commit するので、次の observation でも同じ位置に残る。
4. 拒否・失敗は tab を interrupted のまま残して safe feedback を出す。in-flight な operation を持つ tab は、
   inventory から source が消えても消滅しない（利用者の request が答えを受け取るまで tab が残る）。
5. live tab の `Ctrl-O x` は CLI へ `Ctrl-D` と同じ EOT を送り、daemon が runtime の終了を観測した時点で tab を閉じる。
   interrupted tab では EOT を送らず、exact lineage の dismissal を永続化できた時点で tab を閉じる。どちらも別 runtime の
   resume / spawn は発火しない。
6. resume 不可の tab を明示選択すると safe reason を載せ、Keep を初期選択にした Remove / Keep modal を開く。modal は `Enter` で
   選択中の回答、`y` で Remove、`Esc` / `n` で Keep を確定し、`←` / `→` / `Tab` で回答を切り替える。Remove は exact lineage の
   dismissal を永続化してからその tab だけを閉じ、失敗時は tab を残す。modal が開いている間は `Ctrl-D` を含む入力を
   背後の pane へ渡さない。

resume 不可の tab の選択と `Ctrl-O r` は削除確認を開くだけで daemon request を作らない。選択されていない tab、
interrupted tab を持たない selection、inventory refresh・reconnect・workspace open・planned restart も同様である。

planned な `daemon restart` は旧 generation の PTY を保持したまま control authority だけを移す別 failure mode である。
その間の tab は interrupted ではなく、owner generation の endpoint へ配送される live tab のままである
（[4. IPC の owner generation routing](04-ipc.md#owner-generation-routing)）。TUI client の routing は同 IPC 契約、
rollover 自体の起動は [daemon の planned replacement](05-daemon.md#planned-replacement)の責務であり、
本 projection は crash / cold restart を旧 PTY の継続と偽らないことだけを保証する。

### interrupted generic terminal と最後の画面履歴

daemon の cold restart や crash 後に残った generic terminal は、[`DaemonRequest::RestorePlan`](04-ipc.md#generic-terminal-request)
の同期結果から target ごとの pane registry へ interrupted generic terminal tab（`Terminal (interrupted)` / resume 中は `Terminal (resuming)`）
として投影される。generic terminal の interrupted tab は選択しただけでは自動起動しない。

interrupted Agent tab・interrupted generic terminal tab のいずれでも、daemon が永続化済み screen checkpoint
（`ScreenCheckpointRef`）を保持している場合、その tab をフォーカスしたタイミングで read-only の
[`HistorySnapshot`](04-ipc.md#generic-terminal-request) を off-thread で 1 回取得する。応答は
`VtScreen::from_checkpoint` で検証し、エスケープシーケンスを除去したプレーンテキスト行として、先頭に
`[History · last observed YYYY-MM-DD HH:MM:SS UTC · not live]` のバナーを添えて右ペインへ表示する。
live PTY のように入力を受け付けたり、継続中と誤認させる表示にはしない。

フォーカス中の interrupted generic terminal tab で明示的に resume を実行すると（キー操作は
[11. キーバインド](11-keybindings.md#workspace-共通コマンド)）、新しい `OperationId` で `ResumeTerminal` を送り、
daemon が返した新しい live shell の `TerminalRef` で同じ tab を置き換える。

## feedback と終了

phase、operation / terminal error、disconnect、reconnect、resync は safe message と error ID だけを
TUI-local feedback として表示する。transport の内部 detail や secret は表示しない。orphan state では
terminal input を送らない。

表示テキストの安全条件は core の `presentation_text` predicate が正本である。C0/C1 control、DEL、改行・tab、
directional mark / embedding / override / isolate の bidi control は workspace 名として永続化せず、単一行入力と
pasteでも受け付けない。外部境界から届く `Notice` / `SafeMessage` は同じ条件へ正規化して240 scalar以内に制限し、
最終防壁として `Frame` と幅計算・clip・wrapも不安全なscalarを描かない。通常の結合文字やZWJ emojiは拒否せず、
テキスト入力ではgrapheme cluster単位で移動・選択・削除する。live PTY byte streamはこの入力制約の対象ではなく、
VT parserで解釈済みのcell projectionだけがFrameへ入る。

`Ctrl-Q` は **exit prompt** を開く。この modal だけが workspace を出る唯一の
経路であり、`welcome`（Welcome へ戻る）／`quit`（TUI を閉じる）／`stay`（留まる）の 3 択を提示する。
どちらの答えでも daemon-owned の terminal や operation は停止しない。3 択の意味・キー・teardown は
[workspace の離脱と終了](#workspace-の離脱と終了)を正本とする。

modal は[共通 body-composition kit](#共通-body-composition-kit)の choice variant（`render_choice_over`）で
`[ welcome ] [ quit ] [ stay ]` を表示する。ボタンの幅と focus 表示は Yes/No の
[共通 confirmation component](#共通-confirmation-component)と同じ規則を共有するため、2 択と 3 択の見た目が
分岐しない。`Enter` は選択中のボタンを確定し、左右・Tab は focus を巡回する。modal を開いた時点の focus は
`quit` なので、`Ctrl-Q` + `Enter` は従来どおり TUI を閉じる。
