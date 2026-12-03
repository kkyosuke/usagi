#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
INSTALLER="$ROOT/scripts/install.sh"
TEST_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/usagi-install-tests.XXXXXXXX")"
cleanup_test() {
    local status=$? child
    trap - EXIT
    set +e
    if [ "$status" -ne 0 ] && [ -n "${CASE_DIR:-}" ]; then
        printf 'installer regression failed: %s\n' "$CASE_DIR" >&2
        for child in "$CASE_DIR/err" "$CASE_DIR/progress"; do
            if [ -f "$child" ]; then cat "$child" >&2; fi
        done
    fi
    # Unblock and reap fake daemon synchronization before deleting fixtures,
    # including when a startup assertion failed while the child was running.
    if [ -n "${USAGI_SYNC_WAIT_FOR:-}" ]; then touch "$USAGI_SYNC_WAIT_FOR"; fi
    for child in $(jobs -p); do wait "$child"; done
    rm -rf "$TEST_ROOT"
    exit "$status"
}
trap cleanup_test EXIT

case "$(uname -s)" in
    Darwin) TEST_OS=macos ;;
    Linux) TEST_OS=linux ;;
    *) echo "unsupported test OS" >&2; exit 1 ;;
esac
case "$(uname -m)" in
    x86_64) TEST_ARCH=amd64 ;;
    arm64|aarch64) TEST_ARCH=arm64 ;;
    *) echo "unsupported test architecture" >&2; exit 1 ;;
esac
ASSET="usagi-$TEST_OS-$TEST_ARCH.tar.gz"

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

mode() {
    if stat -f '%Lp' "$1" >/dev/null 2>&1; then
        stat -f '%Lp' "$1"
    else
        stat -c '%a' "$1"
    fi
}

make_binary() {
    local path=$1 version=$2 marker=$3
    printf '%s\n' \
        '#!/bin/sh' \
        'case "${1:-}" in' \
        "  --version) printf 'usagi ${version}\\n' ;;" \
        '  daemon)' \
        '    shift' \
        '    [ "${USAGI_SYNC_UNSUPPORTED:-}" != "1" ] || exit 2' \
        '    [ "$#" -ge 1 ] && [ "$1" = "sync-after-update" ] || exit 2' \
        '    if [ "$#" -ne 1 ]; then [ "$#" -eq 2 ] && [ "$2" = "--restart-agents" ] && [ "${USAGI_SYNC_RESTART_SUPPORTED:-1}" = 1 ] || exit 2; fi' \
        '    [ "${USAGI_UPDATE_SYNC_OUTCOMES:-}" = "1" ] || exit 74' \
        '    [ -z "${USAGI_SYNC_LOG:-}" ] || printf "%s|%s\\n" "$PWD" "$*" >> "$USAGI_SYNC_LOG"' \
        '    while [ -n "${USAGI_SYNC_WAIT_FOR:-}" ] && [ ! -e "$USAGI_SYNC_WAIT_FOR" ]; do sleep 0.01; done' \
        '    exit "${USAGI_SYNC_STATUS:-0}"' \
        '    ;;' \
        '  *) exit 2 ;;' \
        'esac' \
        "# ${marker}" > "$path"
    chmod 755 "$path"
}

make_fixture() {
    local dir=$1 version=${2:-2.0.0}
    mkdir -p "$dir/content"
    make_binary "$dir/content/usagi" "$version" candidate
    tar -czf "$dir/$ASSET" -C "$dir/content" usagi
    printf '%s  %s\n' "$(sha256 "$dir/$ASSET")" "$ASSET" > "$dir/$ASSET.sha256"
    printf 'v%s\n' "$version" > "$dir/$ASSET.version"
}

make_fake_curl() {
    local bin_dir=$1
    mkdir -p "$bin_dir"
    cat > "$bin_dir/curl" <<'SH'
#!/bin/sh
set -eu
output=""
url=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o|--proto) [ "$1" != "-o" ] || output=$2; shift 2 ;;
        -*) shift ;;
        *) url=$1; shift ;;
    esac
done
[ -n "$url" ]
if [ -z "$output" ] && [ "$url" = "https://api.github.com/repos/KKyosuke/usagi/releases/latest" ]; then
    printf '%s\n' '{' '  "tag_name": "v2.0.0"' '}'
    exit 0
fi
if [ -z "$output" ] && [ "$url" = "https://api.github.com/repos/KKyosuke/usagi/releases" ]; then
    printf '%s\n' \
        '[' \
        '  {' \
        '    "tag_name": "v7.0.0",' \
        '  },' \
        '  {' \
        '    "tag_name": "v6.0.0",' \
        '  },' \
        '  {' \
        '    "tag_name": "v5.0.0",' \
        '  },' \
        '  {' \
        '    "tag_name": "v4.0.0",' \
        '  },' \
        '  {' \
        '    "tag_name": "v3.0.0",' \
        '  },' \
        '  {' \
        '    "tag_name": "v2.0.0",' \
        '  },' \
        '  {' \
        '    "tag_name": "v0.9.0"' \
        '  }' \
        ']'
    exit 0
fi
[ -n "$output" ]
[ -z "${FAKE_CURL_LOG:-}" ] || printf '%s\n' "$url" >> "$FAKE_CURL_LOG"
[ "$(LC_ALL=C ls -ld "$(dirname "$output")" | cut -c1-10)" = "drwx------" ] || exit 71
if [ -n "${FAKE_CURL_WAIT_FOR:-}" ]; then
    touch "$FAKE_CURL_READY"
    while [ ! -e "$FAKE_CURL_WAIT_FOR" ]; do sleep 0.01; done
fi
if [ -n "${FAKE_CURL_GUARD:-}" ]; then
    mkdir "$FAKE_CURL_GUARD" || exit 70
    trap 'rmdir "$FAKE_CURL_GUARD"' EXIT
    sleep 0.05
fi
cp "$FIXTURE_DIR/${url##*/}" "$output"
SH
    chmod 755 "$bin_dir/curl"
}

prepare_case() {
    CASE_DIR="$TEST_ROOT/$1"
    FIXTURE_DIR="$CASE_DIR/fixture"
    HOME_DIR="$CASE_DIR/home"
    CWD_DIR="$CASE_DIR/cwd"
    FAKE_BIN="$CASE_DIR/fake-bin"
    mkdir -p "$FIXTURE_DIR" "$HOME_DIR/.usagi/bin" "$CWD_DIR"
    make_fixture "$FIXTURE_DIR"
    make_fake_curl "$FAKE_BIN"
    make_binary "$HOME_DIR/.usagi/bin/usagi" 1.0.0 installed-old
    chmod 751 "$HOME_DIR/.usagi/bin/usagi"
    cp "$HOME_DIR/.usagi/bin/usagi" "$CASE_DIR/old-bytes"
}

run_installer() {
    (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" FIXTURE_DIR="$FIXTURE_DIR" \
        PATH="$FAKE_BIN:$PATH" bash "$INSTALLER")
}

run_installer_for_version() {
    (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" FIXTURE_DIR="$FIXTURE_DIR" \
        PATH="$FAKE_BIN:$PATH" USAGI_VERSION=v2.0.0 bash "$INSTALLER")
}

run_managed_installer() {
    (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" FIXTURE_DIR="$FIXTURE_DIR" \
        USAGI_MANAGED_UPDATE=1 PATH="$FAKE_BIN:$PATH" \
        USAGI_VERSION=v2.0.0 bash "$INSTALLER" "$@")
}

run_managed_installer_without_daemon() {
    (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" FIXTURE_DIR="$FIXTURE_DIR" \
        USAGI_MANAGED_UPDATE=1 PATH="$FAKE_BIN:$PATH" USAGI_VERSION=v2.0.0 bash "$INSTALLER")
}

assert_old_preserved() {
    cmp "$CASE_DIR/old-bytes" "$HOME_DIR/.usagi/bin/usagi"
    [ "$(mode "$HOME_DIR/.usagi/bin/usagi")" = 751 ]
}

expect_failure() {
    if run_installer >"$CASE_DIR/out" 2>"$CASE_DIR/err"; then
        echo "expected installer failure for $CASE_DIR" >&2
        exit 1
    fi
    assert_old_preserved
}

USAGI_HOME="$TEST_ROOT/ambient-usagi"
export USAGI_HOME

prepare_case success
make_binary "$CWD_DIR/usagi" 99.0.0 malicious-cwd-sentinel
cp "$CWD_DIR/usagi" "$CASE_DIR/sentinel"
FAKE_CURL_LOG="$CASE_DIR/curl.log"
export FAKE_CURL_LOG
run_installer >"$CASE_DIR/out"
unset FAKE_CURL_LOG
grep -q '次回の起動から新しい CLI を使える' "$CASE_DIR/out"
grep -q "daemon の build が古い場合は 'usagi daemon restart'" "$CASE_DIR/out"
grep -q "$ASSET をダウンロードして検証中" "$CASE_DIR/out"
grep -q '次の行を shell の設定ファイル' "$CASE_DIR/out"
grep -q 'releases/download/v2.0.0/' "$CASE_DIR/curl.log"
if grep -Eq 'raw\.githubusercontent\.com|/releases/latest/download/' "$CASE_DIR/curl.log"; then
    echo "latest update crossed a mutable installer or release URL" >&2
    exit 1
fi
[ "$(readlink "$HOME_DIR/.usagi/bin/usagi" 2>/dev/null || true)" = "" ]
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 2.0.0" ]
[ "$(mode "$HOME_DIR/.usagi/bin/usagi")" = 755 ]
cmp "$CASE_DIR/sentinel" "$CWD_DIR/usagi"
[ -z "$(find "$HOME_DIR/.usagi/bin" -maxdepth 1 -name '.update.*' -print)" ]

prepare_case selected-version
run_installer_for_version >/dev/null
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 2.0.0" ]

prepare_case 'spaces in configured home'
run_installer >"$CASE_DIR/out"
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 2.0.0" ]
grep -q 'v1.0.0 から v2.0.0' "$CASE_DIR/out"
[ "$(mode "$HOME_DIR/.usagi/update.lock")" = 700 ]
[ -z "$(find "$HOME_DIR/.usagi/update.lock" -name 'owner.*' -print)" ]

prepare_case managed-update
USAGI_SYNC_LOG="$CASE_DIR/sync.log"
export USAGI_SYNC_LOG
run_managed_installer >"$CASE_DIR/out"
unset USAGI_SYNC_LOG
grep -q 'daemon の build を同期した' "$CASE_DIR/out"
grep -q "^$CWD_DIR|sync-after-update$" "$CASE_DIR/sync.log"
if grep -q "usagi doctor --fix" "$CASE_DIR/out"; then
    echo "managed update printed the standalone daemon instruction" >&2
    exit 1
fi

prepare_case managed-update-with-agent-restart
USAGI_SYNC_LOG="$CASE_DIR/sync.log"
export USAGI_SYNC_LOG
run_managed_installer --restart-agents >"$CASE_DIR/out" 2>"$CASE_DIR/progress"
unset USAGI_SYNC_LOG
grep -q '^.*|sync-after-update --restart-agents$' "$CASE_DIR/sync.log"
grep -q '\[###---\] 3/6' "$CASE_DIR/progress"
grep -q '\[######\] 6/6' "$CASE_DIR/progress"
if LC_ALL=C grep -q $'\033' "$CASE_DIR/progress"; then
    echo "redirected progress contains terminal escapes" >&2
    exit 1
fi

prepare_case managed-update-with-unsupported-agent-restart
USAGI_SYNC_RESTART_SUPPORTED=0
export USAGI_SYNC_RESTART_SUPPORTED
if run_managed_installer --restart-agents >"$CASE_DIR/out" 2>"$CASE_DIR/progress"; then
    echo "unsupported Agent restart must not silently become ordinary synchronization" >&2
    exit 1
fi
unset USAGI_SYNC_RESTART_SUPPORTED
grep -q 'existing daemon was left unchanged' "$CASE_DIR/progress"
grep -q '\[###---\] 3/6 本体更新済み・daemon の同期は未完了' "$CASE_DIR/progress"
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 2.0.0" ]
if grep -q '6/6' "$CASE_DIR/progress"; then exit 1; fi

prepare_case managed-update-without-daemon
USAGI_SYNC_LOG="$CASE_DIR/sync.log"
export USAGI_SYNC_LOG
run_managed_installer_without_daemon >"$CASE_DIR/out"
unset USAGI_SYNC_LOG
grep -q 'daemon の build を同期した' "$CASE_DIR/out"
grep -q '^.*|sync-after-update$' "$CASE_DIR/sync.log"

prepare_case managed-update-unsupported
USAGI_SYNC_UNSUPPORTED=1
export USAGI_SYNC_UNSUPPORTED
if run_managed_installer >"$CASE_DIR/out" 2>"$CASE_DIR/err"; then
    echo "expected an old selected release to refuse managed synchronization" >&2
    exit 1
fi
unset USAGI_SYNC_UNSUPPORTED
grep -q 'does not support safe managed daemon synchronization' "$CASE_DIR/err"
grep -q '\[###-\] 3/4 本体更新済み・daemon の同期は未完了' "$CASE_DIR/err"
if grep -q '4/4' "$CASE_DIR/err"; then exit 1; fi
[ "$($HOME_DIR/.usagi/bin/usagi --version)" = "usagi 2.0.0" ]

prepare_case managed-update-post-commit-failure
USAGI_SYNC_STATUS=1
export USAGI_SYNC_STATUS
if run_managed_installer --restart-agents >"$CASE_DIR/out" 2>"$CASE_DIR/err"; then
    echo "expected a failed managed synchronization to fail the update" >&2
    exit 1
fi
unset USAGI_SYNC_STATUS
grep -q 'could not complete daemon synchronization' "$CASE_DIR/err"
grep -q "inspect 'usagi daemon status'" "$CASE_DIR/err"
grep -q '\[###---\] 3/6 本体更新済み・daemon の同期は未完了' "$CASE_DIR/err"
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 2.0.0" ]
if grep -q '6/6' "$CASE_DIR/err"; then exit 1; fi
if grep -q 'left unchanged' "$CASE_DIR/err"; then
    echo "generic synchronization failure made an invalid pre-commit guarantee" >&2
    exit 1
fi

prepare_case managed-update-deferred-for-live-connections
USAGI_SYNC_STATUS=3
export USAGI_SYNC_STATUS
run_managed_installer >"$CASE_DIR/out" 2>"$CASE_DIR/err"
unset USAGI_SYNC_STATUS
[ "$($HOME_DIR/.usagi/bin/usagi --version)" = "usagi 2.0.0" ]
grep -q 'v1.0.0 から v2.0.0' "$CASE_DIR/out"
grep -q 'daemon の切り替えは保留' "$CASE_DIR/out"
grep -q '現在の接続を維持' "$CASE_DIR/out"
grep -q '本体更新済み・daemon の切替は保留中' "$CASE_DIR/err"
if grep -q '4/4' "$CASE_DIR/err"; then exit 1; fi
if grep -q 'daemon の build を同期した' "$CASE_DIR/out"; then
    echo "deferred synchronization incorrectly reported a serving successor" >&2
    exit 1
fi

prepare_case managed-update-automatic-retry-queued
USAGI_SYNC_STATUS=4
export USAGI_SYNC_STATUS
run_managed_installer >"$CASE_DIR/out" 2>"$CASE_DIR/err"
unset USAGI_SYNC_STATUS
grep -q 'daemon の切り替えを予約' "$CASE_DIR/out"
grep -q '終了後に自動で再試行' "$CASE_DIR/out"
grep -q '本体更新済み・daemon の切替は保留中' "$CASE_DIR/err"
if grep -q '4/4' "$CASE_DIR/err"; then exit 1; fi

prepare_case deferred-sync-only
USAGI_SYNC_LOG="$CASE_DIR/sync.log"
USAGI_SYNC_STATUS=3
export USAGI_SYNC_LOG USAGI_SYNC_STATUS
set +e
HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" PATH="$FAKE_BIN:$PATH" \
    bash "$INSTALLER" --sync-daemon-only >"$CASE_DIR/out" 2>"$CASE_DIR/err"
SYNC_ONLY_STATUS=$?
set -e
unset USAGI_SYNC_LOG USAGI_SYNC_STATUS
[ "$SYNC_ONLY_STATUS" -eq 3 ]
assert_old_preserved
grep -q 'sync-after-update' "$CASE_DIR/sync.log"
[ ! -s "$CASE_DIR/out" ]
[ ! -s "$CASE_DIR/err" ]

prepare_case managed-update-lock-covers-daemon-sync
USAGI_SYNC_LOG="$CASE_DIR/sync.log"
USAGI_SYNC_WAIT_FOR="$CASE_DIR/release-sync"
export USAGI_SYNC_LOG USAGI_SYNC_WAIT_FOR
run_managed_installer >"$CASE_DIR/first.out" 2>"$CASE_DIR/first.err" &
FIRST_PID=$!
for _ in $(seq 1 1500); do
    [ -s "$CASE_DIR/sync.log" ] && break
    sleep 0.01
done
if [ ! -s "$CASE_DIR/sync.log" ]; then
    cat "$CASE_DIR/first.err" >&2
    echo "managed update did not reach daemon synchronization" >&2
    exit 1
fi
[ "$(wc -l < "$CASE_DIR/sync.log" | tr -d ' ')" -eq 1 ]
run_managed_installer >"$CASE_DIR/second.out" 2>"$CASE_DIR/second.err" &
SECOND_PID=$!
sleep 0.1
kill -0 "$SECOND_PID"
[ "$(wc -l < "$CASE_DIR/sync.log" | tr -d ' ')" -eq 1 ]
touch "$CASE_DIR/release-sync"
wait "$FIRST_PID"
wait "$SECOND_PID"
unset USAGI_SYNC_LOG USAGI_SYNC_WAIT_FOR
[ "$(wc -l < "$CASE_DIR/sync.log" | tr -d ' ')" -eq 2 ]

prepare_case signal-cleanup-and-retry
python3 "$ROOT/scripts/tests/install-signals.py" "$INSTALLER" "$HOME_DIR" "$FIXTURE_DIR" "$FAKE_BIN" "$CWD_DIR"

prepare_case unsupported-linux-arm64
cat > "$FAKE_BIN/uname" <<'SH'
#!/bin/sh
case "$1" in
    -s) printf 'Linux\n' ;;
    -m) printf 'aarch64\n' ;;
    *) exit 64 ;;
esac
SH
chmod 755 "$FAKE_BIN/uname"
cat > "$FAKE_BIN/curl" <<SH
#!/bin/sh
touch "$CASE_DIR/curl-called"
exit 70
SH
chmod 755 "$FAKE_BIN/curl"
if (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" \
    FIXTURE_DIR="$FIXTURE_DIR" PATH="$FAKE_BIN:$PATH" \
    bash "$INSTALLER" --select-version) >"$CASE_DIR/out" 2>"$CASE_DIR/err"; then
    echo "expected Linux arm64 to be rejected" >&2
    exit 1
fi
grep -q 'unsupported platform: linux-arm64' "$CASE_DIR/err"
[ ! -e "$CASE_DIR/curl-called" ]
assert_old_preserved

prepare_case interactive-selector
make_binary "$HOME_DIR/.usagi/bin/usagi" 3.0.0 installed-newer
FAKE_CURL_LOG="$CASE_DIR/curl.log"
export FAKE_CURL_LOG
python3 - "$INSTALLER" "$HOME_DIR" "$FIXTURE_DIR" "$FAKE_BIN" "$CWD_DIR" > "$CASE_DIR/selector.out" <<'PY'
import os
import pty
import select
import sys
import time

installer, home, fixture, fake_bin, cwd = sys.argv[1:]
env = os.environ.copy()
env.update(
    HOME=home,
    USAGI_HOME=os.path.join(home, ".usagi"),
    FIXTURE_DIR=fixture,
    PATH=f"{fake_bin}:{env['PATH']}",
)
pid, fd = pty.fork()
if pid == 0:
    os.chdir(cwd)
    os.execvpe("bash", ["bash", installer, "--select-version"], env)

captured = bytearray()
deadline = time.time() + 10
selection_sent = False
confirmation_sent = False
status = None
while time.time() < deadline:
    ready, _, _ = select.select([fd], [], [], 0.1)
    if ready:
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            chunk = b""
        if not chunk:
            pass
        else:
            captured.extend(chunk)
            if not selection_sent and b"usagi update" in captured and captured.count(b"\n") >= 12:
                os.write(fd, b"\x1b[A" + b"\x1b[B" * 5 + b"\r")
                selection_sent = True
            if selection_sent and not confirmation_sent and b"[y/N]" in captured:
                os.write(fd, b"y")
                confirmation_sent = True
    done, status = os.waitpid(pid, os.WNOHANG)
    if done:
        if os.waitstatus_to_exitcode(status) != 0:
            sys.stderr.buffer.write(captured)
            raise SystemExit(os.waitstatus_to_exitcode(status))
        break
else:
    os.kill(pid, 9)
    raise SystemExit("interactive selector timed out")

if status is None:
    raise SystemExit("interactive selector did not exit")

sys.stdout.buffer.write(captured)
PY
unset FAKE_CURL_LOG
grep -q 'releases/download/v2.0.0/' "$CASE_DIR/curl.log"
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 2.0.0" ]
[ ! -e "$USAGI_HOME" ]
python3 - "$CASE_DIR/selector.out" <<'PY'
import re
import sys
import unicodedata


def display_width(value):
    return sum(2 if unicodedata.east_asian_width(char) in ("W", "F") else 1 for char in value)

text = open(sys.argv[1], "rb").read().decode(errors="replace")
plain = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", text)
assert "バージョンを選択" in plain
assert "↑/↓ 移動 • Enter 決定 • q キャンセル" in plain
assert "現在: v3.0.0" in plain
assert "操作: ダウングレード v2.0.0" in plain
assert "v3.0.0 から v2.0.0 へダウングレードする？" in plain
assert text.count("\x1b[14A") == 6
first_frame = plain.split("╰", 1)[0]
rows = [line for line in first_frame.splitlines() if line.startswith("│")]
release_rows = rows[4:9]
assert len(release_rows) == 5, release_rows
assert sum("v" in row for row in release_rows) == 5, release_rows
assert all(display_width(row) == 45 for row in rows), [
    (display_width(row), row) for row in rows
]
PY

prepare_case downgrade-cancel
make_binary "$HOME_DIR/.usagi/bin/usagi" 3.0.0 installed-newer
python3 - "$INSTALLER" "$HOME_DIR" "$FIXTURE_DIR" "$FAKE_BIN" "$CWD_DIR" > "$CASE_DIR/cancel.out" <<'PY'
import os
import pty
import select
import sys
import time

installer, home, fixture, fake_bin, cwd = sys.argv[1:]
env = os.environ.copy()
env.update(HOME=home, FIXTURE_DIR=fixture, PATH=f"{fake_bin}:{env['PATH']}")
env.pop("USAGI_HOME", None)
pid, fd = pty.fork()
if pid == 0:
    os.chdir(cwd)
    os.execvpe("bash", ["bash", installer, "--select-version"], env)

captured = bytearray()
deadline = time.time() + 10
selection_sent = False
confirmation_sent = False
status = None
while time.time() < deadline:
    ready, _, _ = select.select([fd], [], [], 0.1)
    if ready:
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            chunk = b""
        captured.extend(chunk)
        if not selection_sent and b"usagi update" in captured and captured.count(b"\n") >= 12:
            os.write(fd, b"\x1b[B" * 5 + b"\r")
            selection_sent = True
        if selection_sent and not confirmation_sent and b"[y/N]" in captured:
            os.write(fd, b"n")
            confirmation_sent = True
    done, status = os.waitpid(pid, os.WNOHANG)
    if done:
        break
else:
    os.kill(pid, 9)
    raise SystemExit("downgrade cancellation timed out")

if status is None or os.waitstatus_to_exitcode(status) != 0:
    sys.stderr.buffer.write(captured)
    raise SystemExit("downgrade cancellation was not successful")
sys.stdout.buffer.write(captured)
PY
grep -q 'ダウングレードをキャンセルしたよ' "$CASE_DIR/cancel.out"
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 3.0.0" ]

prepare_case interactive-cancel
python3 - "$INSTALLER" "$HOME_DIR" "$FIXTURE_DIR" "$FAKE_BIN" "$CWD_DIR" > "$CASE_DIR/cancel.out" <<'PY'
import os
import pty
import select
import sys
import time

installer, home, fixture, fake_bin, cwd = sys.argv[1:]
env = os.environ.copy()
env.update(HOME=home, FIXTURE_DIR=fixture, PATH=f"{fake_bin}:{env['PATH']}")
env.pop("USAGI_HOME", None)
pid, fd = pty.fork()
if pid == 0:
    os.chdir(cwd)
    os.execvpe("bash", ["bash", installer, "--select-version"], env)

captured = bytearray()
deadline = time.time() + 10
sent = False
status = None
while time.time() < deadline:
    ready, _, _ = select.select([fd], [], [], 0.1)
    if ready:
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            chunk = b""
        captured.extend(chunk)
        if not sent and b"usagi update" in captured and captured.count(b"\n") >= 12:
            os.write(fd, b"q")
            sent = True
    done, status = os.waitpid(pid, os.WNOHANG)
    if done:
        break
else:
    os.kill(pid, 9)
    raise SystemExit("interactive cancellation timed out")

if status is None or os.waitstatus_to_exitcode(status) != 0:
    sys.stderr.buffer.write(captured)
    raise SystemExit("release selection cancellation was not successful")
sys.stdout.buffer.write(captured)
PY
grep -q 'リリース選択をキャンセルしたよ' "$CASE_DIR/cancel.out"
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 1.0.0" ]

prepare_case bad-checksum
printf '%064d  %s\n' 0 "$ASSET" > "$FIXTURE_DIR/$ASSET.sha256"
expect_failure

prepare_case mismatched-asset-name
printf '%s  %s\n' "$(sha256 "$FIXTURE_DIR/$ASSET")" "other-$ASSET" > "$FIXTURE_DIR/$ASSET.sha256"
expect_failure

prepare_case truncated
head -c 20 "$FIXTURE_DIR/$ASSET" > "$FIXTURE_DIR/truncated"
mv "$FIXTURE_DIR/truncated" "$FIXTURE_DIR/$ASSET"
printf '%s  %s\n' "$(sha256 "$FIXTURE_DIR/$ASSET")" "$ASSET" > "$FIXTURE_DIR/$ASSET.sha256"
expect_failure

prepare_case unexpected-entry
printf 'extra\n' > "$FIXTURE_DIR/content/extra"
tar -czf "$FIXTURE_DIR/$ASSET" -C "$FIXTURE_DIR/content" usagi extra
printf '%s  %s\n' "$(sha256 "$FIXTURE_DIR/$ASSET")" "$ASSET" > "$FIXTURE_DIR/$ASSET.sha256"
expect_failure

prepare_case symlink-entry
rm "$FIXTURE_DIR/content/usagi"
ln -s /tmp/not-usagi "$FIXTURE_DIR/content/usagi"
tar -czf "$FIXTURE_DIR/$ASSET" -C "$FIXTURE_DIR/content" usagi
printf '%s  %s\n' "$(sha256 "$FIXTURE_DIR/$ASSET")" "$ASSET" > "$FIXTURE_DIR/$ASSET.sha256"
expect_failure

prepare_case wrong-version
printf 'v2.0.1\n' > "$FIXTURE_DIR/$ASSET.version"
expect_failure

# Even an internally consistent archive/checksum/version response cannot cross
# the exact tag identity selected before artifact downloads.
prepare_case latest-response-swap
make_fixture "$FIXTURE_DIR" 3.0.0
expect_failure

prepare_case selected-response-swap
make_fixture "$FIXTURE_DIR" 3.0.0
if run_installer_for_version >"$CASE_DIR/out" 2>"$CASE_DIR/err"; then
    echo "expected selected release response swap to fail" >&2
    exit 1
fi
assert_old_preserved

prepare_case missing-verification-artifact
rm "$FIXTURE_DIR/$ASSET.version"
expect_failure

prepare_case rename-failure
cat > "$FAKE_BIN/mv" <<'SH'
#!/bin/sh
exit 73
SH
chmod 755 "$FAKE_BIN/mv"
expect_failure

prepare_case concurrent
FAKE_CURL_GUARD="$CASE_DIR/curl-active"
export FAKE_CURL_GUARD
run_installer >"$CASE_DIR/first.out" 2>"$CASE_DIR/first.err" &
first_pid=$!
run_installer >"$CASE_DIR/second.out" 2>"$CASE_DIR/second.err" &
second_pid=$!
wait "$first_pid"
wait "$second_pid"
unset FAKE_CURL_GUARD
prepare_case invalid-version-traversal
if (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" FIXTURE_DIR="$FIXTURE_DIR" \
    PATH="$FAKE_BIN:$PATH" USAGI_VERSION='v1.0.0/../../evil' bash "$INSTALLER" >"$CASE_DIR/out" 2>"$CASE_DIR/err"); then
    echo "expected USAGI_VERSION path traversal to fail" >&2
    exit 1
fi
assert_old_preserved

prepare_case symlink-target-binary
mv "$HOME_DIR/.usagi/bin/usagi" "$CASE_DIR/real-usagi"
ln -s "$CASE_DIR/real-usagi" "$HOME_DIR/.usagi/bin/usagi"
if run_installer >"$CASE_DIR/out" 2>"$CASE_DIR/err"; then
    echo "expected symlinked target binary to fail" >&2
    exit 1
fi
cmp "$CASE_DIR/old-bytes" "$CASE_DIR/real-usagi"
if (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" \
    PATH="$FAKE_BIN:$PATH" bash "$INSTALLER" --sync-daemon-only >"$CASE_DIR/sync.out" 2>"$CASE_DIR/sync.err"); then
    echo "expected --sync-daemon-only with symlinked target binary to fail" >&2
    exit 1
fi
grep -q "target binary must not be a symlink" "$CASE_DIR/sync.err"
rm "$HOME_DIR/.usagi/bin/usagi"
if (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" \
    PATH="$FAKE_BIN:$PATH" bash "$INSTALLER" --sync-daemon-only >"$CASE_DIR/sync-missing.out" 2>"$CASE_DIR/sync-missing.err"); then
    echo "expected --sync-daemon-only with missing target binary to fail" >&2
    exit 1
fi
grep -q "target binary must be a regular file" "$CASE_DIR/sync-missing.err"
mkdir "$HOME_DIR/.usagi/bin/usagi"
if (cd "$CWD_DIR" && HOME="$HOME_DIR" USAGI_HOME="$HOME_DIR/.usagi" \
    PATH="$FAKE_BIN:$PATH" bash "$INSTALLER" --sync-daemon-only >"$CASE_DIR/sync-dir.out" 2>"$CASE_DIR/sync-dir.err"); then
    echo "expected --sync-daemon-only with directory target to fail" >&2
    exit 1
fi
grep -q "target binary must be a regular file" "$CASE_DIR/sync-dir.err"
rmdir "$HOME_DIR/.usagi/bin/usagi"

prepare_case legacy-zero-padded-pid
mkdir -p "$HOME_DIR/.usagi/update.lock"
printf '00\n' > "$HOME_DIR/.usagi/update.lock/pid"
run_installer >/dev/null
[ "$("$HOME_DIR/.usagi/bin/usagi" --version)" = "usagi 2.0.0" ]

python3 "$ROOT/scripts/tests/install-lock.py" "$INSTALLER" "$TEST_ROOT"

echo "install.sh regression tests passed"
