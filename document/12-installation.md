# 12. インストールと更新

> [ドキュメント目次](README.md) ｜ ← 前へ [11. キーバインド](11-keybindings.md) ｜ 次へ → [13. Codex Cloud の初期セットアップ](13-codex-setup.md)

利用者向けの対応環境、インストール、更新、shell 補完の正本である。
公開 CLI の command tree は [1. プロジェクト概要](01-overview.md#入口面)、
各 command の最終的な構文は `usagi <command> --help` を正本とする。

## 目次

- [対応環境と必要なもの](#対応環境と必要なもの)
- [installer で導入する](#installer-で導入する)
- [ソースからビルドする](#ソースからビルドする)
- [更新](#更新)
- [shell 補完](#shell-補完)

## 対応環境と必要なもの

公開 release と installer が対応する platform は次の 3 つである。

| OS | architecture |
|---|---|
| macOS | amd64 / arm64（Apple Silicon） |
| Linux | amd64 |

daemon IPC、PTY、process・permission API が Unix の機能を使うため、Windows は対象外である。
installer は Bash、`curl`、`tar`、`sha256sum` または `shasum` を使う。

`usagi` の利用には Git が必要である。AI Agent を起動する場合は、利用する Agent の CLI も用意する。
対応する Agent 名と executable の組は
[Closeup の Agent CLI 選択](03-tui.md#closeup-の-agent-cli-選択)を正本とする。
ソースからビルドする場合だけ、`rust-toolchain.toml` が指定する Rust / Cargo も必要である。

## installer で導入する

次の installer は最新の公開 release を `~/.usagi/bin/usagi` へ導入する。

```bash
curl -fsSL https://raw.githubusercontent.com/KKyosuke/usagi/main/scripts/install.sh | bash
```

`USAGI_HOME` を指定すると、その directory の `bin/usagi` へ導入する。空白を含む path も指定できる。

```bash
curl -fsSL https://raw.githubusercontent.com/KKyosuke/usagi/main/scripts/install.sh | USAGI_HOME="$HOME/usagi tools" bash
```

installer は archive の SHA-256 と release version artifact を検証してから binary を差し替える。
archive 構造、検証、atomic replacement の内部契約は
[入口面 CLI のコマンド dispatch](02-architecture.md#入口面-cli-のコマンド-dispatch)を正本とする。

`~/.usagi/bin` が `PATH` に無い場合、installer は shell の設定ファイルへの追記方法を表示する。
導入後は診断画面で Git、Agent CLI、設定、daemon の状態を確認できる。

```bash
usagi doctor
```

## ソースからビルドする

`rust-toolchain.toml` の toolchain で release binary をビルドする。

```bash
git clone https://github.com/KKyosuke/usagi.git
cd usagi
cargo build --release
```

生成される binary は `target/release/usagi` にある。Cargo の bin directory へ導入する場合は次を使う。

```bash
cargo install --path . --locked
```

ソースからビルドした binary は、`USAGI_RUNTIME_MODE` を指定しなければ `~/.usagi/local/` を使う。
公開 release の artifact は `~/.usagi/` を使う。保存先と mode の決定規則は
[artifact の既定 mode](05-daemon.md#artifact-の既定-mode)を正本とする。

## 更新

最新版へ更新する場合は `usagi update`、公開済みの release を選ぶ場合は `-v` を使う。

```bash
usagi update
usagi update -v
usagi update --restart-agents
usagi update -v --restart-agents
```

`USAGI_HOME` が相対パスの場合は、`usagi update` を実行したディレクトリを基準に導入先を決める。
更新ロック、`bin/usagi` の置換、daemon の同期には同じ導入先を使う。

`--restart-agents` は、検証済み binary の導入後に実行中の Agent を中断し、daemon を切り替えて同じ provider conversation で再開する。
複数プロジェクトの Agent も対象になり、作業中だった Agent には初期 prompt `continue` を渡す。追加の `daemon restart` は不要である。
再開情報が揃わなければ Agent を停止せずエラーを返す。本体の導入後に切替が失敗した場合は、新 binary を維持し、未完了と表示する。
選択した旧 release がこの flag に未対応の場合も、通常の同期へ降格せずエラーを返す。

更新中は stderr に段階ごとの進捗バーを表示し、端末では download の転送進捗も表示する。
`--restart-agents` は「取得 → 検証 → 導入 → Agent 停止 → daemon 切替 → Agent 再開」の6段階を示し、再開中は完了件数も表示する。
時間から見積もった百分率ではなく、完了した段階数を示す。切替を保留した場合は本体の導入までを表示し、全体を完了扱いにしない。
再開済みの件数を確認できない間は、件数を表示せず再開状況の確認中と表示する。
出力をリダイレクトした場合は、制御文字を含まない行単位の進捗になる。

更新後の CLI は次回起動から使われるため、起動中の TUI は終了して開き直す。
Agent の MCP client も再接続し、新しい `usagi mcp` process から tool 一覧と guide を取得する。
既存の MCP server は更新前のバイナリで動き続けるため、daemon の切り替えだけでは tool 一覧と guide は更新されない。
`--restart-agents` を省略した通常の更新では、実行中の Agent が daemon の切り替えを妨げる場合も binary の更新は成功し、切り替えの保留を表示する。
複数プロジェクトを保持し、いずれかに実行中の端末や Agent が残る場合も切り替えを保留するため、更新後も各プロジェクトを
開き直せる。自動再試行に対応する版は保留時に切り替えを予約し、独立した待機プロセスが5秒間隔で再試行する。
`update` や TUI を終了しても待機は続く。TUI の接続だけでは保留せず、全プロジェクトの Agent・terminal が終了すれば
切り替えられる。Agent の応答が終わって入力待ちになっても、プロセスと MCP 接続が残る間は保留が続く。
予約先の build と待機・再試行・失敗の状態は `usagi daemon status` の `pending daemon update` で確認する。
自動再試行に未対応の旧版を選んだ場合は予約したと表示せず、従来どおり終了後に `usagi daemon restart` で切り替える。
更新時の download・検証・atomic replacement と内部 daemon 同期は
[入口面 CLI のコマンド dispatch](02-architecture.md#入口面-cli-のコマンド-dispatch)、
live Agent を含む daemon の安全な引き継ぎと拒否条件は
[planned replacement](05-daemon.md#planned-replacement)を正本とする。
予約の永続化と installer lock 内の再試行は
[入口面 CLI のコマンド dispatch](02-architecture.md#入口面-cli-のコマンド-dispatch)を正本とする。

同じ保存先への更新は順番に実行する。更新 process が crash しても、次の更新が残った owner を回収する。
現行 installer で旧版へ戻した後も、旧版の `usagi update` から再更新できる。
バイナリ置換後の強制終了でも旧方式が読み取れる保持 PID を残し、直列に行う次の更新で回収する。
旧版と現行版の installer を同時に使う場合の範囲は、上記の内部契約を参照する。

HUP / INT / TERM による中断はそれぞれ終了コード 129 / 130 / 143 で終了し、更新成功を表示しない。
staging と自身の lock owner は cleanup する。置換前の中断では旧 binary を維持し、置換後の daemon 同期中に
中断した場合は導入済みの新 binary を維持する。どちらも次の `usagi update` で再試行できる。

managed daemon 同期を持たない旧版から初めて更新する 1 回だけは、実行中の旧 `update` 自体を
遡及的に変更できないため binary の差し替えだけで終了する。その場合は更新後の `usagi update` または
`usagi daemon restart` をもう一度実行し、binary と daemon を揃える。

## shell 補完

`usagi completion <shell>` は CLI 定義から補完スクリプトを標準出力へ生成する。

```bash
# Bash: 現在の shell で読み込む
source <(usagi completion bash)

# Zsh: 補完関数の directory へ保存する
mkdir -p ~/.zfunc
usagi completion zsh > ~/.zfunc/_usagi

# Fish: user completion directory へ保存する
mkdir -p ~/.config/fish/completions
usagi completion fish > ~/.config/fish/completions/usagi.fish
```

Zsh で `~/.zfunc` をまだ使っていない場合は、次を `~/.zshrc` に追加する。
既に `compinit` を初期化している場合は、`fpath` の行だけをその初期化より前に置く。

```zsh
fpath=(~/.zfunc $fpath)
autoload -Uz compinit
compinit
```

生成元と補完候補の内部契約は
[入口面 CLI のコマンド dispatch](02-architecture.md#入口面-cli-のコマンド-dispatch)を正本とする。
