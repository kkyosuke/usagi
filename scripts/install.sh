#!/bin/bash

set -euo pipefail

readonly REPO="KKyosuke/usagi"
readonly USAGI_DIR="${USAGI_HOME:-$HOME/.usagi}"
readonly BIN_DIR="$USAGI_DIR/bin"
readonly TARGET="$BIN_DIR/usagi"
readonly LOCK_DIR="$USAGI_DIR/update.lock"
readonly LEGACY_RELEASED_PID=2147483647

STAGE_DIR=""
LOCK_HELD=0
LOCK_NODE=""
LOCK_ATTEMPTS=0
SELECTOR_ACTIVE=0
SELECT_VERSION=0
SYNC_DAEMON_ONLY=0
RESTART_AGENTS=0

progress() {
    local done=$1 total=$2 label=$3 bar="" i
    for ((i=0; i<total; i++)); do
        if [ "$i" -lt "$done" ]; then bar+="#"; else bar+="-"; fi
    done
    if [ -t 2 ]; then
        printf '\r\033[2K[%s] %s/%s %s\n' "$bar" "$done" "$total" "$label" >&2
    else
        printf '[%s] %s/%s %s\n' "$bar" "$done" "$total" "$label" >&2
    fi
}

download() {
    if [ -t 2 ]; then
        curl --proto '=https' --tlsv1.2 --path-as-is -fL --progress-bar "$1" -o "$2"
    else
        curl --proto '=https' --tlsv1.2 --path-as-is -fsSL "$1" -o "$2"
    fi
}

cleanup() {
    local status=$? retired node alone=1 legacy_owner
    trap - EXIT
    trap '' HUP INT TERM
    set +e
    if [ "$SELECTOR_ACTIVE" -eq 1 ]; then
        printf '\033[?25h' > /dev/tty 2>/dev/null || true
        SELECTOR_ACTIVE=0
    fi
    if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then
        rm -rf -- "$STAGE_DIR"
    fi
    if [ -n "$LOCK_NODE" ] && [ -d "$LOCK_NODE" ]; then
        # Publish compatibility metadata while the held node still fences late
        # participants. A waiter must never overwrite another holder's PID.
        if [ "$LOCK_HELD" -eq 1 ]; then
            for node in "$LOCK_DIR"/owner.*; do
                [ -d "$node" ] && [ "$node" != "$LOCK_NODE" ] || continue
                [ ! -L "$node" ] || { alone=0; break; }
                if lock_owner_alive "$node"; then alone=0; break; fi
            done
            if [ "$alone" -eq 1 ]; then
                # This exceeds supported Linux/macOS PID limits. A completed
                # update must not become busy when its actual PID is reused.
                printf '%s\n' "$LEGACY_RELEASED_PID" > "$LOCK_NODE/legacy.pid"
                publish_legacy_pid
            elif legacy_owner="$(read_lock_pid "$LOCK_DIR")" &&
                [ "$legacy_owner" = "$$" ]; then
                # Retire our compatibility PID before handing off the node,
                # so legacy recovery cannot delete a queued new participant.
                rm -f -- "$LOCK_DIR/pid"
            fi
        fi
        # Retire atomically before removing metadata so another participant
        # cannot mistake a partially removed live node for a malformed owner.
        retired="$LOCK_DIR/.retired.${LOCK_NODE##*/}"
        if mv -- "$LOCK_NODE" "$retired" 2>/dev/null; then
            rm -rf -- "$retired"
        fi
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
    echo "Error: $*" >&2
    exit 1
}

select_release() {
    local releases release_count selected=1 window_start=1 key sequence version current_version action
    if [ ! -r /dev/tty ]; then
        fail "a terminal is required to select a release"
    fi
    [ ! -L "$USAGI_DIR" ] || fail "usagi directory must not be a symlink"
    [ ! -L "$BIN_DIR" ] || fail "bin directory must not be a symlink"
    [ ! -L "$TARGET" ] || fail "target binary must not be a symlink"
    releases="$(curl --proto '=https' --tlsv1.2 --path-as-is -fsSL "https://api.github.com/repos/${REPO}/releases" | sed -nE 's/^[[:space:]]*"tag_name"[[:space:]]*:[[:space:]]*"v?([0-9]+\.[0-9]+\.[0-9]+)"[,]?$/\1/p' | awk '!seen[$0]++')"
    [ -n "$releases" ] || fail "could not find any stable releases"
    release_count="$(printf '%s\n' "$releases" | wc -l | tr -d ' ')"
    current_version="$(read_version "$TARGET")"

    SELECTOR_ACTIVE=1
    printf '\033[?25l' > /dev/tty
    render_release_selector "$releases" "$release_count" "$selected" "$window_start" 0 "$current_version"
    while true; do
        IFS= read -rsn1 key < /dev/tty || fail "could not read release selection"
        case "$key" in
            '') break ;;
            $'\033')
                IFS= read -rsn2 sequence < /dev/tty || true
                case "$sequence" in
                    '[A')
                        if [ "$selected" -gt 1 ]; then selected=$((selected - 1)); fi
                        ;;
                    '[B')
                        if [ "$selected" -lt "$release_count" ]; then selected=$((selected + 1)); fi
                        ;;
                esac
                ;;
            k)
                if [ "$selected" -gt 1 ]; then selected=$((selected - 1)); fi
                ;;
            j)
                if [ "$selected" -lt "$release_count" ]; then selected=$((selected + 1)); fi
                ;;
            q)
                printf '\033[?25h\nリリース選択をキャンセルしたよ\n' > /dev/tty
                SELECTOR_ACTIVE=0
                exit 0
                ;;
            *) continue ;;
        esac
        if [ "$selected" -lt "$window_start" ]; then
            window_start=$selected
        elif [ "$selected" -ge $((window_start + 5)) ]; then
            window_start=$((selected - 4))
        fi
        render_release_selector "$releases" "$release_count" "$selected" "$window_start" 1 "$current_version"
    done
    printf '\033[?25h' > /dev/tty
    SELECTOR_ACTIVE=0
    version="$(printf '%s\n' "$releases" | sed -n "${selected}p")"
    [ -n "$version" ] || fail "invalid release selection"
    action="$(release_action "$current_version" "$version")"
    case "$action" in
        downgrade)
            printf 'v%s から v%s へダウングレードする？ [y/N] ' "$current_version" "$version" > /dev/tty
            IFS= read -rsn1 key < /dev/tty || fail "could not read downgrade confirmation"
            printf '\n' > /dev/tty
            case "$key" in
                y|Y) ;;
                *) printf 'ダウングレードをキャンセルしたよ\n' > /dev/tty; exit 0 ;;
            esac
            ;;
    esac
    USAGI_VERSION="v${version}"
}

release_action() {
    local current=$1 selected=$2
    if [ -z "$current" ]; then
        printf 'install\n'
    elif [ "$current" = "$selected" ]; then
        printf 'reinstall\n'
    else
        awk -v current="$current" -v selected="$selected" 'BEGIN {
            split(current, a, "."); split(selected, b, ".");
            for (i = 1; i <= 3; i++) {
                if ((a[i] + 0) < (b[i] + 0)) { print "upgrade"; exit }
                if ((a[i] + 0) > (b[i] + 0)) { print "downgrade"; exit }
            }
            print "reinstall"
        }'
    fi
}

resolve_latest_release() {
    local version
    version="$(curl --proto '=https' --tlsv1.2 --path-as-is -fsSL "https://api.github.com/repos/${REPO}/releases/latest" | sed -nE 's/^[[:space:]]*"tag_name"[[:space:]]*:[[:space:]]*"(v?[0-9]+\.[0-9]+\.[0-9]+)"[,]?$/\1/p' | sed -n '1p')"
    [ -n "$version" ] || fail "could not resolve the latest stable release"
    case "$version" in
        v*) USAGI_VERSION=$version ;;
        *) USAGI_VERSION="v${version}" ;;
    esac
}

render_release_selector() {
    local releases=$1 release_count=$2 selected=$3 window_start=$4 redraw=$5 current_version=$6
    local row index version marker badge action c_reset c_bold c_pink c_cyan c_dim
    c_reset=$'\033[0m'
    c_bold=$'\033[1m'
    c_pink=$'\033[95m'
    c_cyan=$'\033[96m'
    c_dim=$'\033[2m'

    version="$(printf '%s\n' "$releases" | sed -n "${selected}p")"
    action="$(release_action "$current_version" "$version")"
    [ "$redraw" -eq 0 ] || printf '\033[14A' > /dev/tty
    printf '%s╭─ usagi update ────────────────────────────╮%s\n' "$c_pink" "$c_reset" > /dev/tty
    printf '│ %sバージョンを選択%s                          │\n' "$c_bold" "$c_reset" > /dev/tty
    printf '│ %s↑/↓ 移動 • Enter 決定 • q キャンセル%s      │\n' "$c_dim" "$c_reset" > /dev/tty
    if [ -n "$current_version" ]; then
        printf '│ 現在: v%-34.34s │\n' "$current_version" > /dev/tty
    else
        printf '│ 現在: 未インストール%22s│\n' '' > /dev/tty
    fi
    case "$action" in
        install) printf '│ 操作: インストール v%-21.21s │\n' "$version" > /dev/tty ;;
        reinstall) printf '│ 操作: 再インストール v%-19.19s │\n' "$version" > /dev/tty ;;
        upgrade) printf '│ 操作: アップグレード v%-19.19s │\n' "$version" > /dev/tty ;;
        downgrade) printf '│ 操作: ダウングレード v%-19.19s │\n' "$version" > /dev/tty ;;
    esac
    printf '%s├───────────────────────────────────────────┤%s\n' "$c_pink" "$c_reset" > /dev/tty
    row=0
    while [ "$row" -lt 5 ]; do
        index=$((window_start + row))
        version="$(printf '%s\n' "$releases" | sed -n "${index}p")"
        marker='  '
        badge=''
        if [ "$index" -eq "$selected" ] && [ -n "$version" ]; then
            marker="${c_pink}>${c_reset} "
        fi
        if [ "$index" -eq 1 ] && [ -n "$version" ]; then
            badge='最新'
        fi
        if [ -n "$version" ]; then
            printf '│ %b%s%-20s%s ' "$marker" "$c_bold" "v${version}" "$c_reset" > /dev/tty
            if [ -n "$badge" ]; then
                printf '%s%s%s%15s│\n' "$c_cyan" "$badge" "$c_reset" '' > /dev/tty
            else
                printf '%19s│\n' '' > /dev/tty
            fi
        else
            printf '│                                           │\n' > /dev/tty
        fi
        row=$((row + 1))
    done
    printf '%s├───────────────────────────────────────────┤%s\n' "$c_pink" "$c_reset" > /dev/tty
    printf '│ %s%2d / %-2d%s%35s│\n' "$c_dim" "$selected" "$release_count" "$c_reset" '' > /dev/tty
    printf '%s╰───────────────────────────────────────────╯%s\n' "$c_pink" "$c_reset" > /dev/tty
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --select-version) SELECT_VERSION=1 ;;
        --sync-daemon-only) SYNC_DAEMON_ONLY=1 ;;
        --restart-agents) RESTART_AGENTS=1 ;;
        *) fail "unknown option: $1" ;;
    esac
    shift
done
if [ "$SYNC_DAEMON_ONLY" -eq 1 ] && [ "$RESTART_AGENTS" -eq 1 ]; then
    fail "automatic synchronization cannot interrupt Agents"
fi
if [ "$RESTART_AGENTS" -eq 1 ] && [ "${USAGI_MANAGED_UPDATE:-}" != "1" ]; then
    fail "Agent restart must be requested with usagi update --restart-agents"
fi

read_version() {
    local bin=$1 output
    [ -x "$bin" ] || return 0
    output="$("$bin" --version 2>/dev/null)" || return 0
    printf '%s\n' "$output" | awk 'NF == 2 && $1 == "usagi" { print $2 }'
}

# Immutable owner nodes let stale recovery and cleanup remove only the exact
# observed incarnation. The shared directory is never replaced or removed.
process_is_live() {
    local error
    if error="$(LC_ALL=C kill -0 "$1" 2>&1)"; then return 0; fi
    # EPERM (including sandbox restrictions) is not proof of death. Only the
    # supported platforms' C-locale ESRCH message permits stale reclamation.
    case "$error" in
        *'No such process'*) return 1 ;;
        *) return 0 ;;
    esac
}

read_lock_metadata() {
    # Published PID/ticket files are immutable regular files. Refuse special
    # files before sed so an unknown owner cannot block a liveness probe.
    [ -f "$1" ] && [ ! -L "$1" ] || return 1
    sed -n '1p' "$1" 2>/dev/null
}

read_lock_pid() {
    local owner
    owner="$(read_lock_metadata "$1/pid")" || return 1
    case "$owner" in
        ''|0|*[!0-9]*) return 1 ;;
    esac
    [ "${#owner}" -le 10 ] || return 1
    owner=$((10#$owner))
    [ "$owner" -gt 0 ] && [ "$owner" -le 2147483647 ] || return 1
    printf '%s\n' "$owner"
}

lock_owner_alive() {
    local owner
    # Missing, unreadable or malformed identity is unknown, not proof of death.
    owner="$(read_lock_pid "$1")" || return 0
    # A reused PID conservatively remains busy. Clock or locale-sensitive
    # process timestamps must never cause a live participant to be reclaimed.
    process_is_live "$owner"
}

read_lock_ticket() {
    local ticket
    ticket="$(read_lock_metadata "$1/ticket")" || return 1
    case "$ticket" in
        ''|*[!0-9]*) return 1 ;;
    esac
    [ "${#ticket}" -le 10 ] || return 1
    ticket=$((10#$ticket))
    [ "$ticket" -gt 0 ] && [ "$ticket" -le 2147483646 ] || return 1
    printf '%s\n' "$ticket"
}

wait_for_update_lock() {
    LOCK_ATTEMPTS=$((LOCK_ATTEMPTS + 1))
    [ "$LOCK_ATTEMPTS" -lt 600 ] || fail "another usagi update is still running"
    sleep 0.1
}

publish_legacy_pid() {
    mv -f -- "$LOCK_NODE/legacy.pid" "$LOCK_DIR/pid"
}

wait_for_legacy_lock() {
    local legacy_owner
    [ ! -L "$LOCK_DIR" ] || fail "update lock directory must not be a symlink"
    # Respect an existing legacy owner. Empty or invalid legacy roots are
    # recovered without deleting the directory or any newer participant.
    while true; do
        if [ ! -e "$LOCK_DIR/pid" ] && [ ! -L "$LOCK_DIR/pid" ]; then break; fi
        if ! legacy_owner="$(read_lock_metadata "$LOCK_DIR/pid")"; then
            wait_for_update_lock
            continue
        fi
        case "$legacy_owner" in
            ''|*[!0-9]*) break ;;
        esac
        [ "${#legacy_owner}" -le 10 ] || break
        legacy_owner=$((10#$legacy_owner))
        [ "$legacy_owner" -gt 0 ] && [ "$legacy_owner" -lt "$LEGACY_RELEASED_PID" ] || break
        process_is_live "$legacy_owner" || break
        # Keep the observed PID until it exits: legacy cleanup removes pid
        # before the directory, and must finish before this directory is reused.
        while process_is_live "$legacy_owner"; do
            wait_for_update_lock
        done
    done
    # Only the admitted bakery owner removes metadata. An earlier observer
    # must not delete a newer holder's PID after its cached owner has exited.
}

acquire_lock() {
    local node candidate name maximum=0 ticket owner blocked owner_pid
    LOCK_ATTEMPTS=0
    [ ! -L "$USAGI_DIR" ] || fail "usagi directory must not be a symlink"
    mkdir -p -- "$USAGI_DIR"
    chmod 700 "$USAGI_DIR"
    [ ! -L "$LOCK_DIR" ] || fail "update lock directory must not be a symlink"
    mkdir -p -m 700 -- "$LOCK_DIR"
    chmod 700 "$LOCK_DIR"

    wait_for_legacy_lock
    [ ! -L "$LOCK_DIR" ] || fail "update lock directory must not be a symlink"
    mkdir -p -m 700 -- "$LOCK_DIR"
    chmod 700 "$LOCK_DIR"

    LOCK_NODE="$(mktemp -d "$LOCK_DIR/.prepare.$$.XXXXXXXX")"
    printf '%s\n' "$$" > "$LOCK_NODE/pid"
    printf '%s\n' "$$" > "$LOCK_NODE/legacy.pid"
    : > "$LOCK_NODE/choosing"
    name=${LOCK_NODE##*/}
    candidate="$LOCK_DIR/owner.${name#.prepare.}"
    mv -- "$LOCK_NODE" "$candidate"
    LOCK_NODE=$candidate
    wait_for_legacy_lock

    # Publish choosing before reading tickets. An earlier participant waits
    # for this doorway to close, including when concurrent tickets are equal.
    for node in "$LOCK_DIR"/owner.*; do
        [ -d "$node" ] || continue
        [ ! -L "$node" ] || fail "update owner node must not be a symlink"
        [ "$node" != "$LOCK_NODE" ] || continue
        if ! lock_owner_alive "$node"; then
            rm -rf -- "$node"
            continue
        fi
        if ! ticket="$(read_lock_ticket "$node")"; then
            [ ! -f "$node/choosing" ] || continue
            # The other doorway may have closed after the failed read. Reread
            # its published ticket before diagnosing malformed metadata.
            if ! ticket="$(read_lock_ticket "$node")"; then
                [ -d "$node" ] || continue
                [ -e "$node/pid" ] || [ -L "$node/pid" ] || continue
                fail "invalid update lock ticket"
            fi
        fi
        [ "$ticket" -le "$maximum" ] || maximum=$ticket
    done
    [ "$maximum" -lt 2147483646 ] || fail "update lock ticket limit reached"
    ticket=$((maximum + 1))
    printf '%s\n' "$ticket" > "$LOCK_NODE/ticket.next"
    mv -- "$LOCK_NODE/ticket.next" "$LOCK_NODE/ticket"
    rm -- "$LOCK_NODE/choosing"

    while true; do
        blocked=0
        for node in "$LOCK_DIR"/owner.*; do
            [ -d "$node" ] || continue
            [ ! -L "$node" ] || fail "update owner node must not be a symlink"
            [ "$node" != "$LOCK_NODE" ] || continue
            if ! lock_owner_alive "$node"; then
                rm -rf -- "$node"
                continue
            fi
            if [ -f "$node/choosing" ]; then
                blocked=1
                break
            fi
            if ! owner="$(read_lock_ticket "$node")"; then
                [ -d "$node" ] || continue
                [ -e "$node/pid" ] || [ -L "$node/pid" ] || continue
                fail "invalid update lock ticket"
            fi
            if [ "$owner" -lt "$ticket" ]; then
                blocked=1
                break
            fi
            if [ "$owner" -eq "$ticket" ]; then
                if ! owner_pid="$(read_lock_pid "$node")"; then
                    [ -d "$node" ] || continue
                    blocked=1
                    break
                fi
                if [ "$owner_pid" -lt "$$" ]; then
                    blocked=1
                    break
                fi
            fi
        done
        [ "$blocked" -ne 0 ] || break
        wait_for_update_lock
    done
    wait_for_legacy_lock
    rm -f -- "$LOCK_DIR/pid"
    [ -d "$LOCK_NODE" ] || fail "update lock owner disappeared"
    LOCK_HELD=1
}

is_valid_semver() {
    local version=$1 core prerelease_identifier build_identifier semver
    core='(0|[1-9][0-9]*)'
    prerelease_identifier='(0|[1-9][0-9]*|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)'
    build_identifier='[0-9A-Za-z-]+'
    semver="^${core}\\.${core}\\.${core}(-${prerelease_identifier}(\\.${prerelease_identifier})*)?(\\+${build_identifier}(\\.${build_identifier})*)?$"
    [[ "$version" =~ $semver ]]
}

platform_asset() {
    local os arch
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    arch="$(uname -m)"
    case "$os" in
        darwin) os=macos ;;
        linux) os=linux ;;
        *) fail "unsupported OS: $os" ;;
    esac
    case "$arch" in
        x86_64) arch=amd64 ;;
        aarch64|arm64) arch=arm64 ;;
        *) fail "unsupported architecture: $arch" ;;
    esac
    case "$os-$arch" in
        linux-amd64|macos-amd64|macos-arm64) ;;
        *) fail "unsupported platform: $os-$arch" ;;
    esac
    printf 'usagi-%s-%s.tar.gz\n' "$os" "$arch"
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        fail "sha256sum or shasum is required"
    fi
}

verify_checksum() {
    local checksum_file=$1 archive=$2 asset=$3 hash listed extra actual
    [ "$(wc -l < "$checksum_file" | tr -d ' ')" -eq 1 ] || fail "invalid checksum artifact for $asset"
    read -r hash listed extra < "$checksum_file" || fail "invalid checksum artifact for $asset"
    [ -z "${extra:-}" ] || fail "invalid checksum artifact for $asset"
    case "$hash" in
        *[!0-9a-fA-F]*|'') fail "invalid checksum artifact for $asset" ;;
    esac
    [ "${#hash}" -eq 64 ] || fail "invalid checksum artifact for $asset"
    [ "$listed" = "$asset" ] || fail "checksum artifact names unexpected asset: $listed"
    actual="$(sha256_of "$archive")"
    [ "$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')" = "$(printf '%s' "$hash" | tr '[:upper:]' '[:lower:]')" ] || \
        fail "checksum mismatch for $asset"
}

verify_archive() {
    local archive=$1 entries details
    entries="$(tar -tzf "$archive")" || fail "could not read $archive"
    [ "$entries" = "usagi" ] || fail "archive must contain exactly one top-level usagi binary"
    details="$(tar -tvzf "$archive")" || fail "could not inspect $archive"
    case "$details" in
        -*) ;;
        *) fail "archive usagi entry must be a regular file" ;;
    esac
}

verify_expected_version() {
    local version_file=$1 candidate=$2 requested=$3 expected actual extra
    [ "$(wc -l < "$version_file" | tr -d ' ')" -eq 1 ] || fail "invalid version artifact"
    read -r expected extra < "$version_file" || fail "invalid version artifact"
    [ -n "$expected" ] && [ -z "${extra:-}" ] || fail "invalid version artifact"
    case "$expected" in
        v*) expected=${expected#v} ;;
    esac
    is_valid_semver "$expected" || fail "invalid version artifact"
    [ "$expected" = "${requested#v}" ] || fail "version artifact does not match requested release $requested"
    [ ! -L "$candidate" ] && [ -f "$candidate" ] || fail "staged usagi must be a regular file"
    actual="$(read_version "$candidate")"
    [ -n "$actual" ] || fail "staged usagi did not report a valid version"
    [ "$actual" = "$expected" ] || fail "staged usagi version $actual does not match release $expected"
    printf '%s\n' "$actual"
}

if [ "$SYNC_DAEMON_ONLY" -eq 1 ]; then
    # Reuse the publication lock so a queued worker always invokes the currently
    # installed binary, never an artifact superseded by a concurrent update.
    # This path performs no download and does not replace any binary.
    acquire_lock
    [ ! -L "$BIN_DIR" ] || fail "bin directory must not be a symlink"
    [ ! -L "$TARGET" ] || fail "target binary must not be a symlink"
    [ -f "$TARGET" ] || fail "target binary must be a regular file"
    publish_legacy_pid
    USAGI_UPDATE_SYNC_OUTCOMES=1 USAGI_UPDATE_SYNC_RETRY=1 "$TARGET" daemon sync-after-update
    exit 0
fi

ASSET_NAME="$(platform_asset)"
if [ "$SELECT_VERSION" -eq 1 ]; then
    select_release
fi
acquire_lock

if [ -z "${USAGI_VERSION:-}" ]; then resolve_latest_release; fi
case "$USAGI_VERSION" in
    v*) is_valid_semver "${USAGI_VERSION#v}" || fail "invalid requested release version" ;;
    *) fail "invalid requested release version" ;;
esac
BASE_URL="https://github.com/${REPO}/releases/download/${USAGI_VERSION}"

[ ! -L "$BIN_DIR" ] || fail "bin directory must not be a symlink"
[ ! -L "$TARGET" ] || fail "target binary must not be a symlink"
mkdir -p -- "$BIN_DIR"
chmod 700 "$BIN_DIR"
STAGE_DIR="$(mktemp -d "$BIN_DIR/.update.XXXXXXXX")"
chmod 700 "$STAGE_DIR"

ARCHIVE="$STAGE_DIR/$ASSET_NAME"
CHECKSUM="$STAGE_DIR/$ASSET_NAME.sha256"
VERSION_FILE="$STAGE_DIR/$ASSET_NAME.version"

echo "$ASSET_NAME をダウンロードして検証中だよ！ぴょん"
PROGRESS_TOTAL=4
if [ "$RESTART_AGENTS" -eq 1 ]; then PROGRESS_TOTAL=6; fi
progress 0 "$PROGRESS_TOTAL" "配布物をダウンロードしています"
download "$BASE_URL/$ASSET_NAME" "$ARCHIVE"
download "$BASE_URL/$ASSET_NAME.sha256" "$CHECKSUM"
download "$BASE_URL/$ASSET_NAME.version" "$VERSION_FILE"

progress 1 "$PROGRESS_TOTAL" "配布物を検証しています"
verify_checksum "$CHECKSUM" "$ARCHIVE" "$ASSET_NAME"
verify_archive "$ARCHIVE"
tar -xzf "$ARCHIVE" -C "$STAGE_DIR" -- usagi
CANDIDATE="$STAGE_DIR/usagi"
[ ! -L "$CANDIDATE" ] && [ -f "$CANDIDATE" ] || fail "staged usagi must be a regular file"
chmod 755 "$CANDIDATE"
NEW_VERSION="$(verify_expected_version "$VERSION_FILE" "$CANDIDATE" "$USAGI_VERSION")"
[ ! -L "$BIN_DIR" ] || fail "bin directory must not be a symlink"
[ ! -L "$TARGET" ] || fail "target binary must not be a symlink"
OLD_VERSION="$(read_version "$TARGET")"
progress 2 "$PROGRESS_TOTAL" "usagi 本体を置き換えています"

# STAGE_DIR is below BIN_DIR, so this rename stays on one filesystem. POSIX
# rename either replaces TARGET atomically or leaves its bytes and mode intact.
# Publish the held PID before commit so even SIGKILL after a downgrade leaves
# metadata that the older embedded installer can recover on its next update.
publish_legacy_pid
[ ! -L "$BIN_DIR" ] || fail "bin directory must not be a symlink"
[ ! -L "$TARGET" ] || fail "target binary must not be a symlink"
mv -f -- "$CANDIDATE" "$TARGET"

# A managed self-update holds update.lock until the exact installed artifact
# has either synchronized the published daemon or refused without changing its
# authority. The hidden daemon verb is the capability boundary: older selected
# releases reject it before any weaker replacement can run.
if [ "${USAGI_MANAGED_UPDATE:-}" = "1" ]; then
    progress 3 "$PROGRESS_TOTAL" "daemon の更新を準備しています"
    printf "daemon の状態を安全に同期中だよ！ぴょん\n"
    SYNC_ARGS=(daemon sync-after-update)
    if [ "$RESTART_AGENTS" -eq 1 ]; then SYNC_ARGS+=(--restart-agents); fi
    set +e
    USAGI_UPDATE_PROGRESS=1 USAGI_UPDATE_SYNC_OUTCOMES=1 USAGI_UPDATE_AUTO_SYNC=1 "$TARGET" "${SYNC_ARGS[@]}"
    SYNC_STATUS=$?
    set -e
    if [ "$SYNC_STATUS" -ne 0 ] && [ "$SYNC_STATUS" -ne 3 ] && [ "$SYNC_STATUS" -ne 4 ]; then
        progress 3 "$PROGRESS_TOTAL" "本体更新済み・daemon の同期は未完了です"
    fi
    case "$SYNC_STATUS" in
        0) ;;
        3) ;; # Binary installed; live connections defer daemon replacement.
        4) ;; # Binary installed; the selected binary queued an automatic retry.
        2)
            fail "selected usagi does not support safe managed daemon synchronization; the existing daemon was left unchanged"
            ;;
        *)
            fail "installed usagi could not complete daemon synchronization; inspect 'usagi daemon status' before retrying"
            ;;
    esac
    if [ "$SYNC_STATUS" -eq 3 ] || [ "$SYNC_STATUS" -eq 4 ]; then
        progress 3 "$PROGRESS_TOTAL" "本体更新済み・daemon の切替は保留中です"
    else
        progress "$PROGRESS_TOTAL" "$PROGRESS_TOTAL" "更新が完了しました"
    fi
else
    progress "$PROGRESS_TOTAL" "$PROGRESS_TOTAL" "本体の更新が完了しました"
fi

if [ -z "$OLD_VERSION" ]; then
    MESSAGE="usagi v${NEW_VERSION} をインストールしたよ！ぴょん"
    FACE="( ◕ω◕)"
elif [ "$OLD_VERSION" = "$NEW_VERSION" ]; then
    MESSAGE="usagi v${NEW_VERSION} は既に最新だよ！再インストールしたぴょん"
    FACE="( -ω-)"
else
    MESSAGE="usagi を v${OLD_VERSION} から v${NEW_VERSION} にぴょんしたよ！"
    OLD_MAJOR="${OLD_VERSION%%.*}"
    NEW_MAJOR="${NEW_VERSION%%.*}"
    OLD_MINOR="${OLD_VERSION#*.}"; OLD_MINOR="${OLD_MINOR%%.*}"
    NEW_MINOR="${NEW_VERSION#*.}"; NEW_MINOR="${NEW_MINOR%%.*}"
    if [ "$OLD_MAJOR" != "$NEW_MAJOR" ]; then
        FACE="(*^ω^)"
    elif [ "$OLD_MINOR" != "$NEW_MINOR" ]; then
        FACE="( ◕ω◕)"
    else
        FACE="( ^ω^)"
    fi
fi

C_RST=$'\033[0m'
C_BOLD=$'\033[1m'
C_PINK=$'\033[95m'
C_CYAN=$'\033[96m'
C_DIM=$'\033[2m'

printf "\n"
printf "   %s(\(\\%s\n" "$C_PINK" "$C_RST"
printf "   %s%s%s  %s%s%s\n" "$C_PINK" "$FACE" "$C_RST" "$C_BOLD" "$MESSAGE" "$C_RST"
printf '   %so_(")(")%s  %s→%s  %s%s/usagi%s\n' "$C_PINK" "$C_RST" "$C_DIM" "$C_RST" "$C_CYAN" "$BIN_DIR" "$C_RST"
printf "\n"
printf "次回の起動から新しい CLI を使えるよ。起動中の TUI は開き直してね。\n"
if [ "${USAGI_MANAGED_UPDATE:-}" = "1" ]; then
    if [ "$SYNC_STATUS" -eq 4 ]; then
        printf "daemon の切り替えを予約したよ。Agent・terminal の終了後に自動で再試行するよ。\n"
    elif [ "$SYNC_STATUS" -eq 3 ]; then
        printf "現在の接続を維持するため、daemon の切り替えは保留しているよ。\n"
    else
        printf "daemon の build を同期したよ（停止中なら起動していないよ）。\n"
    fi
else
    printf "daemon の build が古い場合は 'usagi daemon restart' で入れ替えてね。\n"
fi

case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *)
        echo ""
        echo "次の行を shell の設定ファイル（例: ~/.bashrc、~/.zshrc）へ追加してね："
        echo "  export PATH=\"\$PATH:$BIN_DIR\""
        echo ""
        echo "追加後に shell を再起動するか、'source <設定ファイル>' を実行してね。"
        ;;
esac
