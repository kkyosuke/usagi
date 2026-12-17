#!/usr/bin/env ruby
# frozen_string_literal: true

# Deterministic process interleavings for the installer's lock protocol.
require_relative 'install-process'
require 'tmpdir'

def definition(source, name)
  source[/^#{name}\(\) \{\n.*?^\}/m] or raise "missing function #{name}"
end

source = File.read(ARGV.fetch(0), encoding: Encoding::UTF_8)
declaration = source.lines.grep(/^readonly LEGACY_RELEASED_PID=/).fetch(0)
functions = %w[
  cleanup fail process_is_live read_lock_metadata read_lock_pid lock_owner_alive
  read_lock_ticket wait_for_update_lock publish_legacy_pid wait_for_legacy_lock acquire_lock
].map { |name| definition(source, name) }
functions << definition(source, 'read_lock_ticket').sub('read_lock_ticket()', 'observed_read_lock_ticket()')
traps = source.lines.grep(/^trap /)

bootstrap = +<<'SH'
set -euo pipefail
USAGI_DIR=$1
LOCK_DIR="$USAGI_DIR/update.lock"
ROLE=$2
COORD=$3
LOCK_NODE=""
LOCK_HELD=0
LOCK_ATTEMPTS=0
STAGE_DIR=""
SELECTOR_ACTIVE=0
SH
bootstrap << declaration << functions.join("\n") << "\n" << traps.join
bootstrap << <<'SH'
read_lock_ticket() {
    local value status=0
    value="$(observed_read_lock_ticket "$1")" || status=$?
    if [ -n "${READ_FAILURE_BARRIER_NODE:-}" ] &&
        [ "$1" = "$READ_FAILURE_BARRIER_NODE" ] && [ "$status" -ne 0 ] &&
        [ ! -e "$COORD/read-failed-$ROLE" ]; then
        touch "$COORD/read-failed-$ROLE"
        while [ ! -e "$COORD/read-$ROLE" ]; do command sleep 0.01; done
    fi
    printf '%s\n' "$value"
    return "$status"
}
kill() {
    if [ "$1" = -0 ] && [ "${REUSED_PID:-}" = "$2" ]; then
        # Model an unrelated long-lived process taking a released PID.
        return 0
    fi
    if [ -n "${LIVENESS_ERROR:-}" ]; then
        printf '%s\n' "$LIVENESS_ERROR" >&2
        return 1
    fi
    command kill "$@"
}
mv() {
    local destination="" value
    for value in "$@"; do destination=$value; done
    case "${destination##*/}" in
        pid)
            if [ "${BREADCRUMB_BARRIER:-0}" -eq 1 ]; then
                touch "$COORD/breadcrumb-ready-$ROLE"
                while [ ! -e "$COORD/breadcrumb-$ROLE" ]; do command sleep 0.01; done
            fi
            ;;
        owner.*)
            command mv "$@"
            printf '%s\n' "$destination" > "$COORD/node-$ROLE"
            if [ "${PUBLISH_BARRIER:-0}" -eq 1 ]; then
                touch "$COORD/published-$ROLE"
                while [ ! -e "$COORD/publish-$ROLE" ]; do command sleep 0.01; done
            fi
            return
            ;;
        ticket)
            if [ "${TICKET_BARRIER:-0}" -eq 1 ]; then
                touch "$COORD/ticket-ready-$ROLE"
                while [ ! -e "$COORD/ticket-$ROLE" ]; do command sleep 0.01; done
            fi
            ;;
    esac
    command mv "$@"
}
rm() {
    local destination="" value
    for value in "$@"; do destination=$value; done
    case "${destination##*/}" in
        pid)
            if [ "${ADMISSION_BARRIER:-0}" -eq 1 ]; then
                touch "$COORD/admission-ready-$ROLE"
                while [ ! -e "$COORD/admission-$ROLE" ]; do command sleep 0.01; done
            fi
            ;;
        .retired.*)
            if [ "${RETIRE_BARRIER:-0}" -eq 1 ]; then
                printf '%s\n' "$destination" > "$COORD/retired-node-$ROLE"
                touch "$COORD/retired-$ROLE"
                while [ ! -e "$COORD/retire-$ROLE" ]; do command sleep 0.01; done
            fi
            ;;
    esac
    if [ -n "${DEAD_NODE:-}" ] && [ "$destination" = "$DEAD_NODE" ]; then
        touch "$COORD/delete-ready-$ROLE"
        while [ ! -e "$COORD/delete-$ROLE" ]; do command sleep 0.01; done
        command rm "$@"
        touch "$COORD/deleted-$ROLE"
    else
        command rm "$@"
    fi
}
sleep() {
    if [ "${FAST_WAIT:-0}" -eq 1 ]; then
        # Exercise the production deadline boundary without hundreds of
        # forked metadata probes in each failure-policy fixture.
        [ "$LOCK_ATTEMPTS" -ge 596 ] || LOCK_ATTEMPTS=596
        return 0
    fi
    touch "$COORD/waiting-$ROLE"
    command sleep "$@"
}
sed() {
    if [ -n "${PID_READ_ERROR:-}" ] && [ "$3" = "$PID_READ_ERROR" ]; then
        return 1
    fi
    if [ "${FAST_WAIT:-0}" -eq 1 ] && [ "$1" = -n ] && [ "$2" = 1p ]; then
        local line=""
        IFS= read -r line < "$3" || true
        printf '%s\n' "$line"
    else
        command sed "$@"
    fi
}
if [ "${START_BARRIER:-0}" -eq 1 ]; then
    touch "$COORD/started-$ROLE"
    while [ ! -e "$COORD/start-$ROLE" ]; do command sleep 0.01; done
fi
acquire_lock
[ "$LOCK_HELD" -eq 1 ]
mkdir "$COORD/critical" || fail "two live update lock holders"
touch "$COORD/acquired-$ROLE"
if [ "${PUBLISH_LEGACY_PID:-0}" -eq 1 ]; then
    if [ "${LEGACY_PUBLISH_BARRIER:-0}" -eq 1 ]; then
        touch "$COORD/legacy-publish-ready-$ROLE"
        while [ ! -e "$COORD/legacy-publish-$ROLE" ]; do command sleep 0.01; done
    fi
    publish_legacy_pid
    touch "$COORD/legacy-published-$ROLE"
fi
while [ ! -e "$COORD/release-$ROLE" ]; do command sleep 0.01; done
rmdir "$COORD/critical"
SH
BOOTSTRAP = bootstrap.freeze

# The frozen legacy shell makes 600 attempts with external mkdir and sed.
# Allow slower CI forks without changing the installer retry budget.
LEGACY_TIMEOUT = 60

class LockCase
  attr_reader :root, :home, :coord

  def initialize(root, name)
    @root = root / name
    @home = @root / 'home'
    @coord = @root / 'barriers'
    @coord.mkpath
    @children = []
  end

  def launch(role, **options)
    env = options.transform_keys(&:to_s).transform_values(&:to_s)
    start('/bin/bash', '-c', BOOTSTRAP, 'install-lock-test', home.to_s, role, coord.to_s, env: env)
  end

  def launch_legacy(lock)
    script = <<'SH'
set -eu
printf '%s\n' "$$" > "$1/pid"
touch "$2/legacy-ready"
while [ ! -e "$2/release-legacy" ]; do sleep 0.01; done
rm -rf -- "$1"
SH
    start('/bin/bash', '-c', script, 'legacy', lock.to_s, coord.to_s)
  end

  def launch_legacy_acquirer
    start('/bin/bash', LEGACY_INSTALLER, home.to_s, coord.to_s)
  end

  def start(*args, env: {})
    child = InstallerProcess.new(*args, env: env)
    @children << child
    child
  end

  def await_marker(name)
    path = coord / name
    deadline = monotonic + 15
    until path.exist?
      @children.each do |child|
        raise child.stderr if child.status && !child.status.success?
      end
      raise "#{root.basename}: missing #{name}" if monotonic >= deadline

      sleep 0.005
    end
  end

  def signal(name)
    FileUtils.touch(coord / name)
  end

  def node(role)
    Pathname((coord / "node-#{role}").read.strip)
  end

  def finish(child, expected = 0, timeout: 15)
    error = child.finish(expected, timeout: timeout)
    @children.delete(child)
    child.close
    error
  end

  def close
    @children.each(&:close)
    @children.clear
  end
end

def with_case(root, name)
  fixture = LockCase.new(root, name)
  yield fixture
ensure
  fixture&.close
end

def ticket_publication_and_retirement_after_a_failed_read(root)
  [false, true].each do |retire|
    with_case(root, "doorway-" + (retire ? "retirement" : "publication")) do |fixture|
      publishing = fixture.launch("b", TICKET_BARRIER: 1)
      fixture.await_marker("ticket-ready-b")
      scanning = fixture.launch("a", READ_FAILURE_BARRIER_NODE: fixture.node("b"))
      fixture.await_marker("read-failed-a")
      if retire
        publishing.signal("TERM")
        fixture.signal("ticket-b")
        fixture.finish(publishing, 128 + Signal.list["TERM"])
        assert(!fixture.node("b").exist?)
      else
        fixture.signal("ticket-b")
        fixture.await_marker("waiting-b")
        assert((fixture.node("b") / "ticket").read.strip == "1")
        assert(!(fixture.node("b") / "choosing").exist?)
      end
      fixture.signal("read-a")
      unless retire
        fixture.await_marker("acquired-b")
        fixture.await_marker("waiting-a")
        assert((fixture.node("a") / "ticket").read.strip == "2")
        assert(!(fixture.coord / "acquired-a").exist?)
        fixture.signal("release-b")
        fixture.finish(publishing)
      end
      fixture.await_marker("acquired-a")
      fixture.signal("release-a")
      fixture.finish(scanning)
    end
  end
end

def unreadable_identity_is_unknown_until_timeout(root)
  [false, true].each do |legacy|
    with_case(root, "unreadable-pid-" + (legacy ? "legacy" : "node")) do |fixture|
      lock = fixture.home / "update.lock"
      owner = legacy ? lock : lock / "owner.fixture"
      owner.mkpath
      pid = owner / "pid"
      pid.write(Process.pid.to_s + "\n")
      unless legacy
        (owner / "ticket").write("1\n")
      end
      child = fixture.launch("a", FAST_WAIT: 1, PID_READ_ERROR: pid)
      assert(fixture.finish(child, 1).include?("another usagi update"))
      assert(owner.directory? && pid.read.strip == Process.pid.to_s)
      if legacy
        assert(lock.glob("owner.*").empty?)
      else
        assert(lock.glob("owner.*") == [owner])
      end
    end
  end
  with_case(root, "unreadable-pid-with-equal-tickets") do |fixture|
    holder = fixture.launch("b", PUBLISH_BARRIER: 1, TICKET_BARRIER: 1)
    fixture.await_marker("published-b")
    denied = fixture.launch("a", TICKET_BARRIER: 1, FAST_WAIT: 1, PID_READ_ERROR: fixture.node("b") / "pid")
    fixture.await_marker("ticket-ready-a")
    fixture.signal("publish-b")
    fixture.await_marker("ticket-ready-b")
    fixture.signal("ticket-b")
    fixture.await_marker("waiting-b")
    fixture.signal("ticket-a")
    assert(fixture.finish(denied, 1).include?("another usagi update"))
    fixture.await_marker("acquired-b")
    assert((fixture.node("b") / "ticket").read.strip == "1")
    assert(fixture.node("b").directory?)
    fixture.signal("release-b")
    fixture.finish(holder)
  end
end

def malformed_identity_and_special_metadata_remain_closed(root)
  [
    ["empty-pid", "pid", "empty", false],
    ["missing-pid", "pid", "missing", false],
    ["invalid-pid", "pid", "invalid", false],
    ["large-pid", "pid", "large", false],
    ["fifo-pid", "pid", "fifo", false],
    ["fifo-legacy-pid", "pid", "fifo", true],
    ["directory-pid", "pid", "directory", false],
    ["directory-legacy-pid", "pid", "directory", true],
    ["symlink-pid", "pid", "symlink", false],
    ["fifo-ticket", "ticket", "fifo", false],
    ["directory-ticket", "ticket", "directory", false],
    ["symlink-ticket", "ticket", "symlink", false]
  ].each do |label, field, shape, legacy|
    with_case(root, label) do |fixture|
      lock = fixture.home / "update.lock"
      owner = legacy ? lock : lock / "owner.fixture"
      owner.mkpath
      (owner / "pid").write(Process.pid.to_s + "\n")
      unless legacy
        (owner / "ticket").write("1\n")
      end
      path = owner / field
      path.unlink
      if shape == "fifo"
        File.mkfifo(path)
      elsif shape == "directory"
        path.mkdir
      elsif shape == "symlink"
        target = owner / "metadata-source"
        target.write("1\n")
        File.symlink(target, path)
      elsif shape != "missing"
        path.write({ "empty" => "", "invalid" => "invalid\n", "large" => "99999999999\n" }.fetch(shape))
      end
      child = fixture.launch("a", FAST_WAIT: 1)
      expected = field == "ticket" ? "invalid update lock ticket" : "another usagi update"
      assert(fixture.finish(child, 1).include?(expected))
      assert(owner.directory?)
      assert(path.exist? == (shape != "missing"))
    end
  end
end

def concurrent_stale_recovery(root)
  with_case(root, "stale-recovery-and-equal-tickets") do |fixture|
    dead = fixture.home / "update.lock/owner.dead"
    dead.mkpath
    (dead / "pid").write("2147483647\n")
    FileUtils.touch(dead / "choosing")
    children = ["a", "b"].to_h do |role|
      [role, fixture.launch(role, PUBLISH_BARRIER: 1, TICKET_BARRIER: 1, DEAD_NODE: dead)]
    end
    children.each_key do |role|
      fixture.await_marker("published-#{role}")
      node = fixture.node(role)
      assert((node / "pid").file? && (node / "choosing").file?)
      assert(!(node / "ticket").exist?)
      fixture.signal("publish-#{role}")
    end
    children.each_key do |role|
      fixture.await_marker("delete-ready-#{role}")
    end
    children.each_key do |role|
      fixture.signal("delete-#{role}")
      fixture.await_marker("deleted-#{role}")
      assert(children.keys.all? { |owner| fixture.node(owner).directory? })
    end
    children.each_key do |role|
      fixture.await_marker("ticket-ready-#{role}")
    end
    children.each_key do |role|
      fixture.signal("ticket-#{role}")
    end
    winner, loser = children.keys.sort_by { |role| children[role].pid }
    fixture.await_marker("acquired-#{winner}")
    fixture.await_marker("waiting-#{loser}")
    assert(!(fixture.coord / "acquired-#{loser}").exist?)
    assert(children.keys.all? { |role| (fixture.node(role) / "ticket").read.strip == "1" })
    fixture.signal("release-#{winner}")
    fixture.finish(children[winner])
    fixture.await_marker("acquired-#{loser}")
    assert(fixture.node(loser).directory?, "cleanup removed another incarnation")
    assert(!fixture.node(winner).exist?)
    fixture.signal("release-#{loser}")
    fixture.finish(children[loser])
    assert((fixture.home / "update.lock").glob("owner.*").empty?)
  end
end

def late_lower_pid(root)
  with_case(root, "late-lower-pid") do |fixture|
    children = ["a", "b", "c"].to_h do |role|
      [role, fixture.launch(role, START_BARRIER: 1, PUBLISH_BARRIER: 1, TICKET_BARRIER: 1)]
    end
    children.each_key do |role|
      fixture.await_marker("started-#{role}")
    end
    lower, first, second = children.keys.sort_by { |role| children[role].pid }
    [first, second].each do |role|
      fixture.signal("start-#{role}")
      fixture.await_marker("published-#{role}")
    end
    [first, second].each do |role|
      fixture.signal("publish-#{role}")
      fixture.await_marker("ticket-ready-#{role}")
    end
    [first, second].each do |role|
      fixture.signal("ticket-#{role}")
    end
    fixture.await_marker("acquired-#{first}")
    fixture.await_marker("waiting-#{second}")
    fixture.signal("start-#{lower}")
    fixture.await_marker("published-#{lower}")
    fixture.signal("publish-#{lower}")
    fixture.await_marker("ticket-ready-#{lower}")
    fixture.signal("ticket-#{lower}")
    fixture.await_marker("waiting-#{lower}")
    assert(!(fixture.coord / "acquired-#{lower}").exist?)
    assert((fixture.node(lower) / "ticket").read.strip == "2")
    fixture.signal("release-#{first}")
    fixture.finish(children[first])
    fixture.await_marker("acquired-#{second}")
    assert(!(fixture.coord / "acquired-#{lower}").exist?)
    fixture.signal("release-#{second}")
    fixture.finish(children[second])
    fixture.await_marker("acquired-#{lower}")
    fixture.signal("release-#{lower}")
    fixture.finish(children[lower])
  end
end

def crash_in_choosing(root)
  with_case(root, "live-choosing-then-crash") do |fixture|
    crashed = fixture.launch("a", PUBLISH_BARRIER: 1)
    fixture.await_marker("published-a")
    waiting = fixture.launch("b")
    fixture.await_marker("waiting-b")
    assert(!(fixture.coord / "acquired-b").exist?, "live choosing owner was ignored")
    crashed.signal("KILL")
    fixture.finish(crashed, -Signal.list["KILL"])
    fixture.await_marker("acquired-b")
    assert(!fixture.node("a").exist?)
    fixture.signal("release-b")
    fixture.finish(waiting)
  end
end

def legacy_and_empty_root(root)
  with_case(root, "legacy-owner") do |fixture|
    lock = fixture.home / "update.lock"
    lock.mkpath
    legacy = fixture.launch_legacy(lock)
    fixture.await_marker("legacy-ready")
    waiting = fixture.launch("a")
    fixture.await_marker("waiting-a")
    assert(lock.glob("owner.*").empty?, "new owner published before legacy exit")
    fixture.signal("release-legacy")
    fixture.finish(legacy)
    fixture.await_marker("acquired-a")
    fixture.signal("release-a")
    fixture.finish(waiting)
    assert(lock.directory?, "new lock root must remain stable")
    # The stable root retains a recoverable, never-live marker after release.
    unpublished = lock / ".prepare.crashed-without-pid"
    unpublished.mkdir
    ["", "0\n", "invalid\n"].each_with_index do |value, index|
      (lock / "pid").write(value)
      role = "b#{index}"
      again = fixture.launch(role)
      fixture.await_marker("acquired-#{role}")
      assert(!(lock / "pid").exist?, "active nodes must not publish a stale legacy PID")
      fixture.signal("release-#{role}")
      fixture.finish(again)
    end
    assert(unpublished.directory?, "unpublished nodes are inert")
    assert(lock.stat.mode & 0o777 == 0o700)
    assert((lock / "pid").read.strip == "2147483647")
  end
end

def legacy_fixture_failure_cleanup_reaps_the_unreleased_child(root)
  with_case(root, "legacy-failure-cleanup") do |fixture|
    lock = fixture.home / "update.lock"
    lock.mkpath
    legacy = fixture.launch_legacy(lock)
    begin
      fixture.await_marker("legacy-ready")
      assert(Process.getpgid(legacy.pid) == legacy.pid, "legacy fixture does not own its process group")
      fixture.close
      assert(legacy.status, "failure cleanup left the legacy fixture running")
    ensure
      legacy.close unless legacy.status
    end
  end
end

def new_legacy_new_updates_remain_usable(root)
  with_case(root, "new-legacy-new-updates") do |fixture|
    first = fixture.launch("new-before-downgrade")
    fixture.await_marker("acquired-new-before-downgrade")
    fixture.signal("release-new-before-downgrade")
    fixture.finish(first)
    lock = fixture.home / "update.lock"
    assert(lock.directory?, "new cleanup must preserve the stable root")
    assert(lock.glob("owner.*").empty?)
    legacy = fixture.launch_legacy_acquirer
    fixture.await_marker("acquired-legacy")
    assert((lock / "pid").read.strip == legacy.pid.to_s)
    waiting = fixture.launch("new-after-upgrade")
    fixture.await_marker("waiting-new-after-upgrade")
    assert(!(fixture.coord / "acquired-new-after-upgrade").exist?)
    fixture.signal("release-legacy")
    fixture.finish(legacy)
    fixture.await_marker("acquired-new-after-upgrade")
    fixture.signal("release-new-after-upgrade")
    fixture.finish(waiting)
    assert(lock.directory? && lock.glob("owner.*").empty?)
  end
end

def queued_or_cancelled_owners_do_not_enable_legacy_entry(root)
  [false, true].each do |cancel_waiter|
    with_case(root, "legacy-during-" + (cancel_waiter ? "cancelled" : "queued")) do |fixture|
      first = fixture.launch("a")
      fixture.await_marker("acquired-a")
      second = fixture.launch("b")
      fixture.await_marker("waiting-b")
      if cancel_waiter
        second.signal("TERM")
        fixture.finish(second, 128 + Signal.list["TERM"])
        holder, role = first, "a"
      else
        fixture.signal("release-a")
        fixture.finish(first)
        fixture.await_marker("acquired-b")
        holder, role = second, "b"
      end
      legacy = fixture.launch_legacy_acquirer
      assert(fixture.finish(legacy, 1, timeout: LEGACY_TIMEOUT).include?("another usagi update"))
      assert(fixture.node(role).directory?, "legacy recovery deleted a live owner")
      assert(holder.status.nil? && (fixture.coord / "critical").directory?)
      fixture.signal("release-#{role}")
      fixture.finish(holder)
    end
  end
end

def late_publication_clears_a_breadcrumb_before_admission(root)
  with_case(root, "late-breadcrumb") do |fixture|
    first = fixture.launch("a", BREADCRUMB_BARRIER: 1)
    fixture.await_marker("acquired-a")
    fixture.signal("release-a")
    fixture.await_marker("breadcrumb-ready-a")
    second = fixture.launch("b")
    fixture.await_marker("waiting-b")
    assert(!(fixture.coord / "acquired-b").exist?)
    fixture.signal("breadcrumb-a")
    fixture.finish(first)
    fixture.await_marker("acquired-b")
    legacy = fixture.launch_legacy_acquirer
    assert(fixture.finish(legacy, 1, timeout: LEGACY_TIMEOUT).include?("another usagi update"))
    assert(fixture.node("b").directory?)
    fixture.signal("release-b")
    fixture.finish(second)
  end
end

def committed_holder_preserves_queued_or_cancelled_owners(root)
  [false, true].each do |cancel_waiter|
    with_case(root, "committed-" + (cancel_waiter ? "cancelled" : "queued")) do |fixture|
      first = fixture.launch("a", PUBLISH_LEGACY_PID: 1, LEGACY_PUBLISH_BARRIER: 1)
      fixture.await_marker("legacy-publish-ready-a")
      second = fixture.launch("b", PUBLISH_LEGACY_PID: 1, ADMISSION_BARRIER: 1)
      fixture.await_marker("waiting-b")
      fixture.signal("legacy-publish-a")
      fixture.await_marker("legacy-published-a")
      if cancel_waiter
        second.signal("TERM")
        fixture.finish(second, 128 + Signal.list["TERM"])
        assert((fixture.home / "update.lock/pid").read.strip == first.pid.to_s)
        holder, role = first, "a"
      else
        fixture.signal("release-a")
        fixture.finish(first)
        # Pause immediately before B's final metadata removal, while
        # its published owner is still queued and A has fully exited.
        fixture.await_marker("admission-ready-b")
        holder, role = second, "b"
      end
      legacy = fixture.launch_legacy_acquirer
      deadline = monotonic + LEGACY_TIMEOUT
      while legacy.status.nil? && !(fixture.coord / "acquired-legacy").exist?
        assert(monotonic < deadline, "legacy neither acquired nor timed out")
        sleep 0.005
      end
      if (fixture.coord / "acquired-legacy").exist?
        fixture.signal("release-legacy")
        fixture.finish(legacy)
        raise "legacy recovery deleted a live queued owner"
      end
      assert(fixture.finish(legacy, 1, timeout: LEGACY_TIMEOUT).include?("another usagi update"))
      assert(fixture.node(role).directory? && holder.status.nil?)
      unless cancel_waiter
        fixture.signal("admission-b")
        fixture.await_marker("legacy-published-b")
      end
      fixture.signal("release-#{role}")
      fixture.finish(holder)
      assert((fixture.home / "update.lock/pid").read.strip == "2147483647")
      legacy = fixture.launch_legacy_acquirer
      fixture.await_marker("acquired-legacy")
      fixture.signal("release-legacy")
      fixture.finish(legacy)
      assert(!(fixture.home / "update.lock").exist?)
    end
  end
end

def solo_cleanup_does_not_confuse_pid_reuse_with_an_update(root)
  [false, true].each do |restricted_probe|
    with_case(root, "solo-pid-reuse-" + (restricted_probe ? "restricted" : "normal")) do |fixture|
      first = fixture.launch("a", PUBLISH_LEGACY_PID: 1)
      fixture.await_marker("legacy-published-a")
      fixture.signal("release-a")
      fixture.finish(first)
      options = restricted_probe ? { LIVENESS_ERROR: "Operation not permitted" } : {}
      second = fixture.launch("b", FAST_WAIT: 1, REUSED_PID: first.pid, **options)
      fixture.await_marker("acquired-b")
      fixture.signal("release-b")
      fixture.finish(second)
      legacy = fixture.launch_legacy_acquirer
      fixture.await_marker("acquired-legacy")
      fixture.signal("release-legacy")
      fixture.finish(legacy)
      assert(!(fixture.home / "update.lock").exist?)
    end
  end
end

def invalid_ticket_and_timeout(root)
  [
    ["overflow", "2147483646", "ticket limit"],
    ["out-of-range", "2147483647", "invalid update lock ticket"],
    ["oversized", "99999999999", "invalid update lock ticket"],
    ["zero", "0", "invalid update lock ticket"],
    ["malformed", "invalid", "invalid update lock ticket"],
    ["timeout", "1", "another usagi update"]
  ].each do |label, ticket, expected|
    with_case(root, label) do |fixture|
      live = fixture.home / "update.lock/owner.fixture"
      live.mkpath
      (live / "pid").write(Process.pid.to_s + "\n")
      (live / "ticket").write(ticket + "\n")
      child = fixture.launch("a", FAST_WAIT: 1)
      error = fixture.finish(child, 1)
      assert(error.include?(expected), error)
      assert(live.directory?, "failure cleanup removed another owner")
      assert(live.parent.glob("owner.*") == [live])
    end
  end
end

def symlinks_and_signal_cleanup(root)
  [
    ["root-symlink", nil],
    ["node-symlink", nil],
    ["hup-while-waiting", Signal.list["HUP"]],
    ["int-while-waiting", Signal.list["INT"]],
    ["term-while-waiting", Signal.list["TERM"]]
  ].each do |label, interrupted|
    with_case(root, label) do |fixture|
      outside = fixture.root / "unrelated"
      outside.mkdir
      outside.chmod(0o755) # Establish the expected mode even under a restrictive umask.
      (outside / "pid").write(Process.pid.to_s + "\n")
      (outside / "ticket").write("1\n")
      fixture.home.mkdir
      lock = fixture.home / "update.lock"
      if label == "root-symlink"
        File.symlink(outside, lock)
      else
        lock.mkdir
        live = lock / "owner.fixture"
        if label == "node-symlink"
          File.symlink(outside, live)
        else
          live.mkdir
          (live / "pid").write(Process.pid.to_s + "\n")
          (live / "ticket").write("1\n")
        end
      end
      child = fixture.launch("a")
      if interrupted
        fixture.await_marker("waiting-a")
        assert(fixture.node("a").directory?)
        child.signal(interrupted)
        fixture.finish(child, 128 + interrupted)
        assert(live.directory? && !fixture.node("a").exist?)
      else
        assert(fixture.finish(child, 1).include?("symlink"))
      end
      assert(outside.children.map { |path| path.basename.to_s }.sort == ["pid", "ticket"])
      assert(outside.stat.mode & 0o777 == 0o755)
    end
  end
end

def retiring_a_live_owner_does_not_expose_partial_metadata(root)
  with_case(root, "atomic-retirement") do |fixture|
    first = fixture.launch("a", RETIRE_BARRIER: 1)
    fixture.await_marker("acquired-a")
    second = fixture.launch("b")
    fixture.await_marker("waiting-b")
    fixture.signal("release-a")
    fixture.await_marker("retired-a")
    retired = Pathname((fixture.coord / "retired-node-a").read.strip)
    assert(retired.directory? && !fixture.node("a").exist?)
    assert(first.status.nil?, "the retired owner's PID is still alive")
    fixture.await_marker("acquired-b")
    fixture.signal("release-b")
    fixture.finish(second)
    assert(retired.directory?, "another cleanup must not remove the retired incarnation")
    fixture.signal("retire-a")
    fixture.finish(first)
    assert(!retired.exist? && (fixture.home / "update.lock").directory?)
  end
end

def failed_liveness_probes_preserve_owners_until_timeout(root)
  [
    ["permission-denied", "Operation not permitted"],
    ["unknown-failure", "liveness probe unavailable"]
  ].each do |label, error|
    [false, true].each do |legacy|
      with_case(root, label + (legacy ? "-legacy" : "-node")) do |fixture|
        lock = fixture.home / "update.lock"
        owner = legacy ? lock : lock / "owner.fixture"
        owner.mkpath
        (owner / "pid").write(Process.pid.to_s + "\n")
        unless legacy
          (owner / "ticket").write("1\n")
        end
        child = fixture.launch("a", FAST_WAIT: 1, LIVENESS_ERROR: error)
        assert(fixture.finish(child, 1).include?("another usagi update"))
        assert(owner.directory? && (owner / "pid").file?)
        unless legacy
          assert(lock.glob("owner.*") == [owner])
        else
          assert(lock.glob("owner.*").empty?)
        end
      end
    end
  end
end

Dir.mktmpdir('lock', ARGV.fetch(1)) do |temporary|
  root = Pathname(temporary)
  %i[
    concurrent_stale_recovery
    late_lower_pid
    crash_in_choosing
    legacy_and_empty_root
    new_legacy_new_updates_remain_usable
    queued_or_cancelled_owners_do_not_enable_legacy_entry
    late_publication_clears_a_breadcrumb_before_admission
    committed_holder_preserves_queued_or_cancelled_owners
    solo_cleanup_does_not_confuse_pid_reuse_with_an_update
    legacy_fixture_failure_cleanup_reaps_the_unreleased_child
    invalid_ticket_and_timeout
    symlinks_and_signal_cleanup
    retiring_a_live_owner_does_not_expose_partial_metadata
    failed_liveness_probes_preserve_owners_until_timeout
    ticket_publication_and_retirement_after_a_failed_read
    unreadable_identity_is_unknown_until_timeout
    malformed_identity_and_special_metadata_remain_closed
  ].each do |test|
    send(test, root)
    puts "#{test}: passed"
  end
end
