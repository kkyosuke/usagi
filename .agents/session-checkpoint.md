# セッションの Git 作業を別のセッションに復元する

> [作業手順の目次](README.md) ｜ [セッション操作](../document/01-overview.md#session-command)

`usagi session-checkpoint` は managed session の HEAD、ステージ内容、
作業ツリーを保存する。保存元を変更せず、新しいセッションで作業を再開できる。
Agent の会話、プロセス、端末履歴は対象外である。

## 目次

- [保存と一覧](#保存と一覧)
- [新しいセッションへの復元](#新しいセッションへの復元)
- [保存先と制約](#保存先と制約)

## 保存と一覧

Unix 環境で Git と usagi CLI を使用する。信頼できるリポジトリのワークスペースルートで、
編集やビルドを止めて実行する。保存元と復元先には[通常のセッション名](../document/01-overview.md#session-command)を使う。
保存名は ASCII 英数字で始まる 1〜48 文字の ASCII 英数字・`-`・`_` に限る。
同じワークスペースの保存名は上書きできない。
`HOME` は絶対パスで指定する。未設定なら OS の既定のホームを使い、空文字や相対パスなら処理を中止する。
`GIT_DIR` や `GIT_INDEX_FILE` など環境からの上書き設定は解除する。
`GIT_` から始まる環境変数のうち、許可するのは `GIT_PAGER` と `GIT_TERMINAL_PROMPT` のみである。

```bash
usagi session list
git -C .usagi/sessions/dev status --short
usagi session-checkpoint save dev before-refactor
usagi session-checkpoint list
```

一覧の列は保存名、元のセッション名、保存時点の HEAD である。
保存元が `-` から始まる場合は `usagi session-checkpoint save -- -dev before-refactor` のように指定する。
既定では追跡中の変更とステージした新規ファイルを保存する。未追跡ファイルは内容を確認し、
セッションルートからの相対パスを `--include` で 1 ファイルずつ指定する。先頭の `./` は省略できる。
`*` や `[1]` もファイル名の一部として扱う。シェルが展開しないようにパスを引用する。

```bash
usagi session-checkpoint save dev with-tests --include tests/case.py --include './tests/data[1].bin'
```

無視対象、ディレクトリ、未追跡のシンボリックリンクは指定できない。
削除をステージした後に同名のファイルを作り直した場合も、作り直した内容は `--include` で指定した場合だけ保存する。
復元後も削除はステージ済みで、作り直したファイルは未追跡のままになる。

`save` は Git の `diff.context` 設定にかかわらず、変更の前後に最大 3 行の文脈を含める。
保存前に、その時点の HEAD を一時インデックスに読み込み、ステージ内容と作業ツリーの
パッチをそれぞれ同じ HEAD に適用できるか検査する。どちらかが検査に失敗すると、
保存ファイルも Git 参照も作成しない。

## 新しいセッションへの復元

```bash
usagi session-checkpoint restore before-refactor --into retry
git -C .usagi/sessions/retry status --short
git -C .usagi/sessions/retry diff --cached
git -C .usagi/sessions/retry diff
```

復元先が `-` から始まる場合は `--into=-retry` のように `=` で指定する。

`restore` は保存済み HEAD に対して[保存時と同じ検査](#保存と一覧)を行う。
旧版で文脈のないパッチを保存した場合など、パッチを適用できないときは
一時ブランチやセッションを作成する前に停止する。
検査を通過すると保存済み HEAD に一時ブランチを作り、`usagi session create` の `--base` に渡す。
新規作成時の [setup command](../document/05-daemon.md#session-作成後の-setup-command) も通常どおり実行される。
副作用の有無を事前に確認し、復元中は同名セッションを作成したり Agent を起動したりしない。

既存のセッション、同名ブランチ、既存の復元先パスには適用しない。
作成後に ID、リポジトリ、ブランチ、HEAD、Agent の不在と変更の有無を照合する。
保存元と復元先の両方でインデックスを検査し、`assume-unchanged` や `skip-worktree` により
`git status` が変更を見落とす可能性のあるファイルがある場合は処理を止める。
daemon が初期化した無視対象の `.work/.gitignore`、`artifacts/.gitignore`、`artifacts/.index.json` は初期内容を照合して保持する。
その他の無視対象やセットアップによる変更が残る場合、またはパッチが `.work`・`artifacts` 配下を変更する場合は停止する。
作成したセッションでも両パッチを再検査してから適用する。途中で I/O エラーなどが起きると、セッションに
一部の変更が残り得る。自動削除はしない。失敗時は `usagi session list` と対象の Git 状態を確認し、
原因を解決してから別の未使用名で復元する。

## 保存先と制約

| 保存先 | 内容 |
|---|---|
| `~/.usagi-checkpoints/<workspace-id>/<保存名>.json` | 所有者専用のファイル。識別子、HEAD、HEAD からステージ内容と作業ツリーへの 2 本のバイナリ対応パッチ |
| `refs/usagi/checkpoints/<workspace-id>/<保存ファイルの SHA-256>` | 元の HEAD を保持するローカル Git 参照 |

パッチは暗号化されない。追跡ファイルの秘密情報も含み得るため、保存前に差分を確認し、保存ファイルを共有しない。
同じマシン、ユーザー、ワークスペース、Git リポジトリで両方の保存先を保持する。
旧 Python 版の保存ファイルも同じ場所から読み込める。保存ファイルを整形すると Git 参照との照合に失敗する。
Git と session CLI の各呼び出しには 120 秒の制限があり、差分を含む標準出力・標準エラーの上限はそれぞれ 16 MiB である。
上限を超えた場合は処理を止める。
保存には元の Git インデックスと更新時刻が同じ一時コピーを使う。これにより、チェックアウト直後に
同じサイズの内容に書き換えたファイルも Git が再検査する。元のインデックスには書き込まない。

標準の `.usagi/sessions/<name>` と `usagi/<name>` を使う利用可能なセッションが対象である。
未解決の競合、部分チェックアウト、サブモジュール、`git add -N`、特殊な Git フィルターの利用は対象外とする。
動作確認には、一時 Git リポジトリと疑似 CLI を使う `cargo test -p usagi-cli --lib checkpoint` を実行する。
