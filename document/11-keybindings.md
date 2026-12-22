# 11. キーバインド

> [ドキュメント目次](README.md) ｜ ← 前へ [10. session role](10-session-roles.md) ｜ 次へ → [12. インストールと更新](12-installation.md)

TUI のキーバインド、入力所有権、割り振り規則について、利用者向け文書では本書だけを正本とする。
実行時の正本は `terminal_input::PREFIX_SHORTCUTS` の実行可能 catalog であり、contextual help も同じ
record から生成する。CI は catalog の key/action 組と本書の workspace 共通表を相互検査し、README や
[3. TUI](03-tui.md)に対応表を複製しない。画面遷移と各操作の詳細は TUI 仕様を参照する。本書は
キーボード入力だけを対象とし、クリック、ドラッグ、ホイールは TUI 仕様を正本とする。

## この文書の読み方

基本の操作は前半の prefix と画面別の表を参照し、端末への入力転送と特殊なキーの解釈は後半で確認する。
画面間で共有するキーと例外を一つの正本に保つため、この文書にまとめる。

## 目次

- [この文書の読み方](#この文書の読み方)
- [割り振り規則](#割り振り規則)
- [全画面共通](#全画面共通)
- [workspace 共通コマンド](#workspace-共通コマンド)
- [entry 画面](#entry-画面)
- [workspace 画面](#workspace-画面)
- [modal と drawer](#modal-と-drawer)
- [テキスト編集](#テキスト編集)
- [live terminal](#live-terminal)

## 割り振り規則

| 種別 | 規則 |
|---|---|
| ヘルプ | `Ctrl-?`（portable alias: `Ctrl-/`）は全画面、plain `?` は前面に入力modal / drawerがないworkspace、`Ctrl-O ?` はlive paneで、現在の最前面surfaceに有効なキーだけを表示する |
| workspace 共通操作 | `Ctrl-O` を leader とする 2 打鍵へ集約し、2 打目は 1 action だけを持つ |
| session / project 移動 | `Ctrl+Option+↑/↓` は前 / 次の session、`Ctrl+Option+←/→` は前 / 次の project とし、Closeup の live terminal より先に解決する |
| tab | `[` / `]` は前 / 次の選択、`{` / `}` は前 / 次への並べ替えとする |
| 対象の除去 | `Ctrl-X` は選択中の対象を remove / detach / dismiss する。plain `x` / `X` に副作用を割り当てない |
| tab の終了 | `Ctrl-O x` は現在の pane tab を閉じる。`x` の「現在対象を閉じる」という意味を維持し、session remove とは入力 scope を分ける |
| 強制削除 | Switch の `Ctrl-X` は既定 `[ no ]` の確認モーダルを開き、確定時に選択中 session を `--force` で削除して未コミット worktree と未マージ branch を破棄する。daemon が診断した integrity orphan では同じ `Ctrl-X` が `--force --purge-orphan` 相当になる |
| modal 内操作 | `Enter` は決定、`Esc` は取消、矢印は選択、`Tab` は focus / mode 移動として再利用する |
| 文字入力 | plain letter は入力欄と live terminal へ渡す。workspace 共通操作に plain letter を使わない |

同じ scope で異なる action が同じ入力を持つ状態を衝突とする。`Ctrl-X` の remove / detach / dismiss のように、
異なる画面でも「現在選択している対象を一覧から除く」という同じ意味を保つ割り当ては同じ action family とする。
`Enter` / `Esc` / 矢印などの標準 modal 操作も同じ意味で再利用する。

## 全画面共通

| 入力 | 動作 |
|---|---|
| `Ctrl-?` / `Ctrl-/` | 現在の画面、modal、drawerで使用できるコマンドを表示 |
| help表示中の `Ctrl-?` / `Ctrl-/` / `Esc` | helpを閉じる |

従来型terminalが `Ctrl-/` または `Ctrl-Shift-/` を raw `0x1f` として送る場合も同じhelpとして扱う。
`0x7f` はterminalによってBackspaceを表すためhelpには割り当てない。helpは最前面の入力ownerになり、表示中の
その他の入力を背面のフォームやlive terminalへ渡さない。workspaceではdaemon更新とterminal観測を止めずに
表示を更新する。

## workspace 共通コマンド

`Ctrl+Option+矢印` は前面に modal / drawer がない Switch と Closeup で動作する。`↑/↓` は利用可能な
managed session だけを循環し、Switch では cursor を、Closeup では active session を移動して移動先の Closeup に留まる。
`←/→` は open project を循環し、Closeup から移動した場合は移動先 project の記憶済み（なければ先頭の利用可能な）
session の Closeup に留まる。terminal が Control と Option（Alt）の修飾を区別して報告できない場合は予約せず、
通常の terminal 入力として扱う。

| 入力 | action | 動作 |
|---|---|---|
| `Ctrl+Option+↑` / `Ctrl+Option+↓` | PreviousSession / NextSession | 前 / 次の session |
| `Ctrl+Option+←` / `Ctrl+Option+→` | PreviousWorkspace / NextWorkspace | 前 / 次の project |

`Ctrl-O` の次の入力は 1 秒以内に行う（待機中は Home フッタに `Ctrl-O …` バッジを表示する）。workspace の route・modal・drawer・pane の有無にかかわらず、
keyboard enhancement 対応terminalでは2打目の `Ctrl` の有無を同一視するため、たとえば
`Ctrl-O p` と `Ctrl-O Ctrl-P`、`Ctrl-O [` と `Ctrl-O Ctrl-[` はそれぞれ同じ操作になる。
従来型terminalが `Ctrl-[` / `Ctrl-]` を raw `0x1b` / `0x1d` として送る場合も、前 / 次のtabとして扱う。
この形式では `Ctrl-[` と `Ctrl-3`、`Ctrl-]` と `Ctrl-5` を区別できないため、leader 待機中はtab移動を優先する。
project 3 / 5 を番号で選ぶ場合は `Ctrl-O` の後に `Ctrl` を離して数字を入力する。同様に raw `0x1f` はhelpを
優先するため、project 7 は `Ctrl` を離して選ぶ。

| 入力 | action | 動作 |
|---|---|---|
| `Ctrl-O +` | OpenWorkspace | workspace 追加 |
| `Ctrl-O 0` | OpenWorkspaceSwitcher | project / session finder |
| `Ctrl-O /` | OpenOutputSearch | 開いている project の Agent / Terminal の保持出力を検索 |
| `Ctrl-O k` | OpenCommandPalette | 開いている project の session・観測済みタブ・コマンドを横断検索 |
| `Ctrl-O i` | OpenAttention | 全 project の受信箱（Action needed / Updates） |
| `Ctrl-O 1` … `9` | ActivateWorkspace | project tab を番号で選択 |
| `Ctrl-O ?` | KeyboardHelp | live paneで使えるキーボードショートカットを表示 |
| `Ctrl-O o` | Switch | Switchへ戻る |
| `Ctrl-O a` | OpenCloseupModal | 選択中targetのAction |
| `Ctrl-O [` | PreviousTab | 前のpane tab |
| `Ctrl-O ]` | NextTab | 次のpane tab |
| `Ctrl-O {` | MoveTabPrevious | pane tabを前へ並べ替え |
| `Ctrl-O }` | MoveTabNext | pane tabを次へ並べ替え |
| `Ctrl-O p` | OpenPullRequests | Pull Request一覧 |
| `Ctrl-O v` | OpenPreview | File Preview |
| `Ctrl-O u` | OpenDiff | 選択中 session または workspace root の Git diff を開く |
| `Ctrl-O m` | OpenKnowledgeSearch | 現在の workspace の Memory を検索・閲覧・作成・編集・削除 |
| `Ctrl-O e` | OpenSnippets | 定型プロンプト（Prompt Snippets）一覧・挿入・編集・削除 |
| `Ctrl-O f` | OpenUnifiedSearch | 統合検索。`Tab` で All / Terminal / Artifact / Current session を切り替え |
| `Ctrl-O d` | OpenDecisions | pending Decision一覧 |
| `Ctrl-O s` | OpenNotes | Scratchpad |
| `Ctrl-O ,` | OpenGarden | Session Garden |
| `Ctrl-O g` | Director | Director drawer toggle。初回は Organization。再 open は直前 route |
| `Ctrl-O b` | DirectorBack | Director 内で一階層戻る |
| `Ctrl-O t` | RootTerminal | workspace root Shell drawer |
| `Ctrl-O z` | RootTerminalFullHeight | Shell drawerの高さ切替 |
| `Ctrl-O n` | DirectorNew | Director の New Conversation。Shell 選択中は新しい terminal tab |
| `Ctrl-O x` | CloseTab | 選択中pane tabの終了／取消／dismiss |
| `Ctrl-O r` | ResumeTab | 選択済み interrupted Agent / generic terminal tabの再開／再試行。Agentがresume不可なら削除確認 |
| `Ctrl-O ↑` | ScrollUp | retained outputを1行上へ |
| `Ctrl-O ↓` | ScrollDown | retained outputを1行下へ |
| `Ctrl-O End` | ScrollBottom | live bottomへ戻る |

未割り当ての follow-up は消費して leader をresetする。leaderを伴わない文字・数字・記号はlive terminalへ渡す。

## entry 画面

| 画面 | 入力 | 動作 |
|---|---|---|
| Welcome | `↑` / `k`、`↓` / `j` | 前 / 次の項目 |
| Welcome | `←` / `h`、`→` / `l` | Config / Quit 間の横移動 |
| Welcome | `Enter` | 選択項目を開く |
| Welcome | `r` / `o` / `e` / `c` / `q` | 前回の project / Open・追加 / Clone / Config / Quit |
| Welcome | `Esc` / `Ctrl-C` / `Ctrl-Q` | Quit |
| Open | `↑` / `↓` | workspace選択（端末に収まらない分は窓がscrollし、残り件数を一覧下に出す） |
| Open | 文字 / paste / `Backspace` / `Delete` | filter または Directory の path 編集 |
| Open | `Tab` / `Shift-Tab` | Projects / Recent / Directory |
| Open | `Space` | Projects で複数 project を mark |
| Open | `Enter` | project を開く。Projects の `⚠ Folder missing` 行では登録と管理データの削除を確認（既定はキャンセル） |
| Open | `Ctrl-X` | Projects で選択中の 1 件の[登録解除を確認](03-tui.md#画面と入力)。確定すると履歴、セッション、Memory、workspace 設定も削除。リポジトリと worktree は残す |
| Open | `C`（空フィルタ時） | Projects でフォルダが消失した登録と管理データの一括削除を確認 |
| Open | `Esc` | Welcomeへ戻る |
| 登録解除確認 | `←` / `→` / `Tab` / `Shift-Tab` | Confirm / Cancel（既定 `[ no ]` / `[ cancel ]`） |
| 登録解除確認 | `Enter` / `y` / `Y` | 選択ボタンを確定 / 即時 confirm |
| 登録解除確認 | `n` / `N` / `Esc` | cancel |
| 登録cleanup確認 | `←` / `→` / `Tab` / `Shift-Tab` | Clean / Cancel（既定 `[ no ]`） |
| 登録cleanup確認 | `Enter` / `y` / `Y` | 選択ボタンを確定 / 即時 clean |
| 登録cleanup確認 | `n` / `N` / `Esc` | cancel |
| New | `↑` / `↓` | field移動 |
| New | `Tab` / `Shift-Tab` | directory補完 / 前のfieldへ移動 |
| New | `←` / `→` | modeまたはcaret移動 |
| New | `Enter` | create |
| New | `Esc` | Welcomeへ戻る（未保存の入力があれば保存 / 破棄 / 編集継続を確認）。create待機中は画面上の待機をcancel |
| Config | `↑` / `k`、`↓` / `j` | field移動 |
| Config | `←` / `h`、`→` / `l` | 値変更 |
| Config | `Enter` | editor / picker / save |
| Config | `Esc` | 戻る（未保存の変更があれば保存 / 破棄 / 編集継続を確認） |
| Environment editor | `Enter` | textareaでは改行、Saveでは保存 |
| Environment editor | `Tab` / `Shift-Tab` | textarea / Save移動 |
| Environment editor | `Ctrl-S` | 保存 |
| Environment editor | 矢印、`Home` / `End` | caret移動 |
| Environment editor | 文字 / paste / `Backspace` / `Delete` | source編集 |
| Environment editor | `Esc` | 閉じる（未保存の変更があれば保存 / 破棄 / 編集継続を確認） |
| Session setup editor | `Enter` | textareaでは改行、Saveでは保存 |
| Session setup editor | `Tab` / `Shift-Tab` | textarea / Save移動 |
| Session setup editor | `Ctrl-S` | 保存 |
| Session setup editor | 矢印、`Home` / `End` | caret移動 |
| Session setup editor | 文字 / paste / `Backspace` / `Delete` | 1行1commandのsource編集 |
| Session setup editor | `Esc` | 閉じる（未保存の変更があれば保存 / 破棄 / 編集継続を確認） |
| Cache cleanup editor | `Enter` | textareaでは改行、Saveでは保存 |
| Cache cleanup editor | `Tab` / `Shift-Tab` | textarea / Save移動 |
| Cache cleanup editor | `Ctrl-S` | 保存 |
| Cache cleanup editor | 矢印、`Home` / `End` | caret移動 |
| Cache cleanup editor | 文字 / paste / `Backspace` / `Delete` | `paths` / `max_age_hours` / `max_bytes` のsource編集 |
| Cache cleanup editor | `Esc` | 閉じる（未保存の変更があれば保存 / 破棄 / 編集継続を確認） |
| Roles editor | `Tab` / `Shift-Tab` | global / workspace scope |
| Roles editor | `Ctrl-S` | 保存 |
| Roles editor | `←` / `→` / `↑` / `↓`、`Home` / `End`、`PgUp` / `PgDn` | caret / page移動 |
| Roles editor | 文字 / paste / `Enter` / `Backspace` / `Delete` | source編集 |
| Roles editor | `Esc` | 閉じる（未保存の変更があれば保存 / 破棄 / 編集継続を確認） |

entry画面の `Ctrl-C` / `Ctrl-Q` はTUIを終了する。workspace上のConfig overlayでは両方を消費し、
背面のworkspace終了へ伝播しない。

## workspace 画面

| surface | 入力 | 動作 |
|---|---|---|
| Switch | `↑` / `↓` | session row選択 |
| Switch | `P` / `N` | 選択中のsessionを1行上 / 下へ並べ替え（端では停止） |
| Switch | `←` / `→` | 前 / 次のproject tab |
| Switch | `Enter` / `t` | session Closeup、または選択したnew session |
| Switch | `Ctrl-A` / `Home` | new session form |
| Switch | `n` | 選択中 session の memo 編集 |
| Switch | `r` | 選択中 session の表示名を編集 |
| Switch | `k` | 選択中 session の keep-alive 保護（自動 sleep / 自動 close 除外）を切り替え |
| Switch | `s` | 選択中 session の idle Agent を sleep |
| Rename session | 文字 / paste / `Backspace` | 表示名を編集 |
| Rename session | `Enter` / `Esc` | 保存 / 取消 |
| Switch | `:` | Overview palette |
| Switch / live pane以外のCloseup | `?` | 現在のsurfaceで使えるキーボードショートカットを表示 |
| Switch | `Ctrl-X` | 選択sessionのforce remove確認モーダルを開く（既定 `[ no ]`。確定時に未コミットworktreeと未マージbranchを破棄し、`failed/integrity` orphanはpurgeも付ける） |
| Switch | `Ctrl-Q` | workspace離脱／TUI終了確認 |
| Switch | `Ctrl-C` | no-op |
| management surface | `Ctrl-D` | no-op。EOTはlive terminalだけに送る |
| Add workspace | `Tab` / `Shift-Tab` | registered / directory |
| Add workspace | `↑` / `↓` | registered row選択 |
| Add workspace | 文字 / paste / `Backspace` / `Delete` / `←→` / `Home` / `End` | filterまたはpath編集 |
| Add workspace | `Space` | 追加対象をmark |
| Add workspace | `Ctrl-X` | 開いているprojectをdetach |
| Add workspace | `Enter` / `Esc` | mark済み（無ければカーソル行の未オープン候補）をadd / cancel |
| project / session finder | `↑` / `↓` | row選択 |
| project / session finder | 文字 / paste / `Backspace` / `Delete` / `←→` / `Home` / `End` | fuzzy filter |
| project / session finder | `1` … `9`（空フィルタ時） | projectへ直接移動 |
| project / session finder | `Ctrl-X` | project rowをdetach。session rowではno-op |
| project / session finder | `Enter` / `Esc` | open / cancel |
| tabのないCloseup | `a` / `t` | Agent / Terminal |
| tabのないCloseup | `Enter` | Action modal |
| tabのあるCloseup | `Ctrl-O ?` | live paneで使えるキーボードショートカットを表示 |
| Overview palette | `↑` / `↓` | candidate / history |
| 統合検索 | `Tab` / `Shift-Tab` | 検索語を保って検索対象を切り替え |
| 統合検索 | `Enter` / `Esc` / `Ctrl-O f` | 選択結果を開く / 戻る・閉じる / 再検索 |
| Memory 検索 | 文字入力 / 貼り付け | 全文検索 |
| Memory 検索 | `Enter`、`Ctrl-N`、`Ctrl-X`、`Esc`、`Ctrl-O m` | 本文を開く、新規作成、削除確認、結果へ戻る / 閉じる、再取得 |
| Memory 本文 | `e`、`n` / `Ctrl-N`、`Ctrl-X` | 編集、新規作成、削除確認 |
| Memory 本文 | `↑↓` / `PgUp` / `PgDn`、`←→`、`Home` / `End` | 縦移動、横移動、先頭 / 末尾行 |
| Memory 作成・編集 | `Tab` / `Shift-Tab`、`←→` / `Space`、`Ctrl-S`、`Esc` | 項目移動、種別切替、保存、取消（未保存確認あり） |
| Memory 編集 | `Ctrl-N` | 下書きを引き継いで別名で新規作成（未使用の名前を入力して `Ctrl-S` で保存） |
| Memory 削除確認 | `←→` / `Tab`、`Enter`、`y`、`n` / `Esc` | 選択（既定 `[ no ]`）、確定、即削除、取消 |
| Prompt Snippets | 文字入力 / 貼り付け、`↑↓` / `PgUp` / `PgDn` | スニペット絞り込み、選択 |
| Prompt Snippets | `Enter`、`Ctrl-N`、`Ctrl-E`、`Ctrl-X`、`Esc` | live terminal へ挿入、新規作成、編集、削除確認、閉じる |
| Prompt Snippets 編集 | `Tab` / `Shift-Tab`、`←→` / `Space`、`Ctrl-S`、`Esc` | 項目移動、scope 切替（新規時）、保存、キャンセル（未保存確認あり） |
| Prompt Snippets 保存競合 | `Ctrl-N` または `Save as new` で `Enter` | 下書きを保ったまま、同じ scope で別の ID を入力 |
| Prompt Snippets 削除確認 | `←→` / `Tab`、`Enter`、`y`、`n` / `Esc` | 選択（既定 `[ no ]`）、確定、即削除、キャンセル |
| ターミナル出力検索 | 文字入力 / 貼り付け・編集キー | 検索文字列を編集（大文字小文字を区別する文字列検索） |
| ターミナル出力検索 | `↑` / `↓` / `PgUp` / `PgDn` | 一致の選択 |
| ターミナル出力検索 | `Enter` / `Tab` / `Esc` | 一致位置を開く / 再検索 / 閉じる |
| 横断コマンドパレット | 文字入力 / 貼り付け | 名前・project・session・説明を空白区切りで絞り込み |
| 横断コマンドパレット | `↑` / `↓` / `PgUp` / `PgDn` | 検索結果の選択 |
| 横断コマンドパレット | `←` / `→` / `Home` / `End` / `Backspace` / `Delete` | 検索文字列の編集 |
| 横断コマンドパレット | `Enter` / `Esc` | 対象を開く（コマンドは既存入力画面へ引き継ぐ） / 閉じる |
| Overview palette | `←` / `→` | caret移動 |
| Overview palette | `Tab` / `Enter` / `Esc` | complete / run / close |
| Session overview | `↑↓` / `k`・`j`、`PgUp` / `PgDn`、`Home` / `End` | 1 行移動、10 行移動、先頭 / 末尾行 |
| Session overview | `Esc` / `q` | 閉じる |
| Closeup Action | `↑` / `↓` | action選択 |
| Closeup Action | `←` / `→` | collapse / expand |
| Closeup Action | `Tab` / `Enter` / `Esc` | complete / run / close |
| Create session | `↑` / `↓` | branch選択 |
| Create session | `Tab` / `Shift-Tab` | role選択 |
| Create session | `Enter` / `Esc` | create / cancel |
| Create session error | `Enter` / `Esc` / `Ctrl-C` | dismiss |

## modal と drawer

| surface | 入力 | 動作 |
|---|---|---|
| Exit confirmation | `←` / `→` / `Tab` / `Shift-Tab` | choice移動 |
| Exit confirmation | `w` | Welcome |
| Exit confirmation | `q` / `Q` / `y` / `Y` | Quit |
| Exit confirmation | `n` / `N` / `Esc` | Stay |
| Exit confirmation | `Enter` | 選択choiceを決定 |
| Force remove confirmation | `←` / `→` / `Tab` / `Shift-Tab` | Yes / No（既定 `[ no ]`） |
| Force remove confirmation | `Enter` / `y` / `Y` | 選択ボタンを確定 / 即時 force remove |
| Force remove confirmation | `n` / `N` / `Esc` | cancel |
| Cleanup queue | `↑` / `↓` | session選択 |
| Cleanup queue | `Space` | mark |
| Cleanup queue | `a` / `A` | 全選択 / 全解除 |
| Cleanup queue | `Enter` / `Esc` | remove開始 / close |
| Restore plan | `↑` / `↓` / `j` / `k` | 復帰候補の選択 |
| Restore plan | `Space` | 選択項目の復帰対象を切替 |
| Restore plan | `a` / `A` | resume可能項目を全選択 / 全解除 |
| Restore plan | `Enter` | 選択済み項目の復帰を開始／失敗項目を再試行 |
| Restore plan | `r` / `R` | restore planを再取得 |
| Restore plan | `Esc` / `q` | close |
| Pull Request | `←` / `→` | status tab |
| Pull Request | `↑` / `↓` | PR選択 |
| Pull Request | `c` | URL copy |
| Pull Request | `Ctrl-X` | 選択PRをdismiss |
| Pull Request | `Enter` / `Esc` | browserで開く / close |
| Preview file finder | 文字 / paste / `Backspace` | fuzzy filter編集 |
| Preview file finder | `←` / `→` | file group（All / Changed / Tracked）切替 |
| Artifacts 一覧・本文 | `Ctrl-S` | 選択ファイルのコピー先フォルダを入力（本文の検索入力中は無効） |
| Artifacts 保存先 | `Tab` | `~/` からフォルダ名を補完、複数候補を順に選択 |
| Artifacts 保存先 | `Enter` / `Esc` | 既存フォルダに元の名前で保存（上書きなし） / 取消（確定後は画面だけ閉じる） |
| Artifacts 一覧・本文 | `Ctrl-C` | 選択した成果物の絶対パスをコピー（本文の検索入力中は無効） |
| Preview file finder | `↑` / `↓` / `Enter` / `Esc` | file選択 / preview（Artifact一覧では外部表示、Tabで本文） / close |
| Preview document | `↑` / `↓` / `Esc` | scroll / file一覧へ戻る |
| Preview document | `/`、`n` / `N`、`l`、`w`、`Tab` | 本文検索開始、次 / 前の一致、行番号切替、折り返し切替、Artifact外部表示 |
| Git diff | `Tab` / `Enter` | file 一覧と patch 表示の focus 切替 / file 選択から patch へ移動 |
| Git diff | `↑` / `k`、`↓` / `j`、`PgUp` / `PgDn`、`g` / `Home` / `G` | file 選択または patch の縦移動（先頭 / 末尾を含む） |
| Git diff | `[` / `]`、`←` / `h`、`→` / `l` | 前 / 次の hunk へ移動、patch の横スクロール |
| Git diff | `b` / `r` / `Esc` / `q` | Working tree と base 比較の切替 / 再読込 / 閉じる |
| Scratchpad | 文字 / paste / `Backspace` / `Delete` | メモ本文を編集（複数行 paste 対応） |
| Scratchpad | 矢印 / `Home` / `End` | メモのカーソル移動 |
| Scratchpad | `Enter` | 改行。読み込み失敗時は再試行 |
| Scratchpad | `Ctrl-S` | 保存して閉じる |
| Scratchpad | `Esc` | 閉じる。未保存なら保存 / 破棄 / 編集継続を選択 |
| Scratchpad close confirmation | `←` / `→` / `Tab` / `Shift-Tab` / `Enter` / `Esc` | 選択 / 決定 / 編集継続 |
| Scratchpad close confirmation | `s` / `d` / `k` / `c` | 保存 / 破棄 / 編集継続を直接選択 |
| Scratchpad 保存競合 | `←` / `→` / `Tab` / `Shift-Tab`、`Enter`、`Esc` | 上書き / 破棄 / 編集継続を選択、決定、編集継続。`Ctrl-S` の再押下では上書きしない |
| Daemon control | `↑` / `↓` / `←` / `→` / `Tab` / `Shift-Tab` | Start / Restart / Stopを選択 |
| Daemon control | `s` / `r` / `x` | Start / Restart を直接実行、Stop は確認モーダル（既定 `[ no ]`）を開く |
| Daemon control | `Enter` / `Esc` | 選択actionを実行（Stop は確認モーダルを開く） / close |
| Decision list | `↑` / `↓` | decision選択 |
| Decision list | `Enter` / `Esc` | open / close |
| Decision answer | `↑` / `↓` | option選択 |
| Decision answer | `Tab` / `Shift-Tab` | 選択肢 / comment / freeform 欄を順・逆循環（許可時） |
| Decision answer | `PgUp` / `PgDn` | prompt scroll |
| Decision answer | 文字 / paste / `Backspace` | freeform・comment編集 |
| Decision answer | `Enter` / `Esc` | submit / listへ戻る（未保存の編集があれば保存 / 破棄 / 編集継続を確認） |
| Organization | `↑` / `↓` | Conversation 選択 |
| Organization | `Ctrl-O ↑` / `Ctrl-O ↓` / `Ctrl-O End` | Organization tree の移動・scroll（Director / 子 session 選択） |
| Organization | `Enter` | Director root 行なら Director Console、子 session 行なら対象 session の Closeup |
| Organization | `Esc` | Director を閉じる |
| Director Console | `Ctrl-O [` / `Ctrl-O ]` | conversation 選択 |
| Director Console | `Ctrl-O x` / `Ctrl-O r` | close / resume |
| Director Console | `Ctrl-O ↑` / `Ctrl-O ↓` / `Ctrl-O End` | scroll |
| Director Console | 文字 / paste / `Enter` / `Esc` / 編集キー | selected Agent PTY へ直接送る |
| Director Console | `Ctrl-O b` | Organization へ戻る |
| New Conversation | `↑` / `↓` | provider 選択 |
| New Conversation | `Enter` / `Esc` / `Ctrl-C` | launch / 開始前 route へ戻る |
| Root Shell | `Ctrl-O n` | terminal tab追加 |
| Root Shell | `Ctrl-O [` / `Ctrl-O ]` | terminal tab選択 |
| Root Shell | `Ctrl-O z` / `Ctrl-O x` | 高さ切替 / terminal終了 |
| Root Shell | `Ctrl-O ↑` / `Ctrl-O ↓` / `Ctrl-O End` | scroll |
| Garden | `↑` / `↓`、`Page Up` / `Page Down` | 右の session 一覧をスクロール（幅 99 桁以上） |
| Garden | マウス移動 | うさぎに重ねると右一覧の対応行を強調する。画面は閉じない |
| Garden | その他のキー / paste | wakeして閉じる |

前面に入力modal / drawerがないworkspaceの `?`、live paneの `Ctrl-O ?`、全画面の `Ctrl-?` / `Ctrl-/` は
同じ Keyboard help を開き、現在の最前面surfaceが受理する全キーボード操作を表示する。plain `?` はOverview /
Closeup paletteなどの文字入力中には入力文字として扱う。

## テキスト編集

| 入力 | 動作 |
|---|---|
| 文字 / paste | caret位置へ挿入、選択中は置換 |
| `←` / `→` | 1 grapheme cluster（見た目上の1文字）移動 |
| `Home` / `Ctrl-A` | 行頭 |
| `End` / `Ctrl-E` | 行末 |
| `Shift-←` / `Shift-→` | 1 grapheme clusterずつ選択 |
| `Shift-Home` / `Shift-End` | 行頭 / 行末まで選択 |
| `Backspace` / `Delete` | 前 / 後ろの1 grapheme cluster、または選択範囲を削除 |

画面固有の `Tab` / `Enter` / `Esc` は各表を優先する。`Ctrl-X` は入力欄のcutには使わず、一覧で選択中の対象を
除く操作だけに使う。

## live terminal

leader待機中でない入力は、terminalが選択を保持している場合のcopy chordを除きPTYへ送る。

| 入力 | 動作 |
|---|---|
| `Ctrl-C` | AgentではSIGINT。generic shellではinterrupt後にretained scrollbackをclear |
| `Ctrl-D` | EOT |
| `Ctrl-Q` | byte `0x11` |
| `Ctrl-X` | live terminalではbyte `0x18`。Switchではforce remove確認モーダル（既定 `[ no ]`）を開き、確定時に通常はforce remove、選択中のintegrity orphanはpurgeも付ける |
| generic shellの`Ctrl-L` | retained scrollbackと選択をclearし、同じbyteをPTYへ送る |
| macOS `Command-C` | terminal選択をcopy |
| Linux `Ctrl-Shift-C` | terminal選択をcopy |
| Windows `Ctrl-C` | 選択中はcopy、未選択はinterrupt |
| `Esc`、文字、`Enter`、`Tab`、`Backspace`、矢印、`Home` / `End`、`Insert`、`F1`〜`F12` | [端末内のプログラムへ送る](03-tui.md#live-terminal-の出力表示と入力) |

TUI は semantic な `Ctrl-X` と raw `0x18` を同じ入力として扱い、Switch では選択中の exact lifecycle を見て
force remove に purge を付けるかどうかを決める。
