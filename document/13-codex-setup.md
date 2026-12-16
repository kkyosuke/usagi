# 13. Codex Cloud の初期セットアップ

> [ドキュメント目次](README.md) ｜ ← 前へ [12. インストールと更新](12-installation.md)

この章は Codex Cloud の Linux x86_64 環境で usagi を開発するための初期セットアップの正本である。
配布版を使う場合は [インストールと更新](12-installation.md) を参照する。

## 目次

- [環境を準備する](#環境を準備する)
- [Rust と依存関係を導入する](#rust-と依存関係を導入する)
- [任意のツールを追加する](#任意のツールを追加する)
- [環境を保存して復元を確認する](#環境を保存して復元を確認する)

## 環境を準備する

Codex Cloud の環境設定で `KKyosuke/usagi` を選択し、環境のセットアップ用チャットを開く。
以下のコマンドは Bash でリポジトリのルートから実行する。配置先が異なる場合は最初のパスを読み替える。

```bash
cd /workspace/usagi
git status --short --branch
command -v curl git cc sha256sum tar
```

初回は Rust の配布元、crates.io、GitHub への接続が必要になる。
[Cargo.lock](../Cargo.lock) にある WezTerm とそのサブモジュールも Git で取得する。
接続が拒否された場合は Cloud 環境のネットワーク設定とリポジトリのアクセス範囲を確認する。
[.codex/config.toml](../.codex/config.toml) は Codex CLI のプロジェクト設定であり、Cloud 側の権限は変更しない。

## Rust と依存関係を導入する

Rust の日付と必須コンポーネントは [rust-toolchain.toml](../rust-toolchain.toml) に従う。
以下の処理は rustup がない場合だけインストーラーを取得し、SHA-256 を検証してから実行する。

```bash
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
(
  set -eu
  if ! command -v rustup >/dev/null; then
    work=$(mktemp -d)
    trap 'rm -f "$work/rustup-init" && rmdir "$work"' EXIT
    curl -fsSL --retry 3 -o "$work/rustup-init" \
      https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-unknown-linux-gnu/rustup-init
    echo "b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55  $work/rustup-init" | sha256sum -c -
    chmod +x "$work/rustup-init"
    "$work/rustup-init" -y --profile minimal --default-toolchain none
  fi
  rustup install --no-update --no-self-update --profile minimal
  rustup show active-toolchain
  rustup component list --installed
  cargo fetch --locked
  cargo fmt --all -- --check
  cargo check --workspace --all-targets --frozen
)
```

`cargo fetch --locked` でロックファイルを維持したまま依存関係を取得する。
最後の `cargo check` が `Finished` で終了すれば、ネットワークを使わずに全ターゲットを検査できる。
テストの実行範囲は [開発規約](06-conventions.md) を参照する。

## 任意のツールを追加する

[Taskfile.yml](../Taskfile.yml) のタスクを実行する場合は Task、テストを並列実行する場合は cargo-nextest を導入する。
次の例は Linux x86_64 用のバイナリを検証し、同名のファイルがあれば上書きする。

```bash
(
  set -eu
  mkdir -p "$HOME/.local/bin"
  work=$(mktemp -d)
  cd "$work"
  install_tool() {
    curl -fsSL --retry 3 -o "$1.tar.gz" "https://github.com/$2"
    echo "$3  $1.tar.gz" | sha256sum -c -
    tar -xzf "$1.tar.gz" "$1"
    install -m 755 "$1" "$HOME/.local/bin/$1"
    rm "$1.tar.gz" "$1"
  }
  install_tool task go-task/task/releases/download/v3.55.0/task_linux_amd64.tar.gz \
    82ed42072d958476ee5da1619366bcc6bff06cc567eb1403e83be3b03a21dd03
  install_tool cargo-nextest nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154-x86_64-unknown-linux-gnu.tar.gz \
    4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31
  cd - >/dev/null
  rmdir "$work"
  task --list
  cargo nextest --version
)
```

## 環境を保存して復元を確認する

1. セットアップ用チャットで処理の終了を待つ。認証情報は環境のシークレット設定で扱い、トークンや個人ファイルを保存対象に含めない。
2. 保存先と共有範囲を確認し、**Save for future chats** で環境を保存して公開完了を待つ。通常のチャットで設定を保存しても、手動で導入したツールやファイルは引き継がれない。
3. 保存した環境を選んで新しいチャットを開き、リポジトリのルートで次を実行する。既存のチャットは以前の環境を使い続ける。

```bash
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
rustup show active-toolchain
cargo fetch --frozen
cargo check --workspace --all-targets --frozen
```

任意のツールを導入した場合は `task --list` と `cargo nextest --version` も確認する。
Rust の指定や依存関係が更新されてキャッシュが不足した場合は、
[導入手順](#rust-と依存関係を導入する) をセットアップ用チャットで再実行して保存する。
