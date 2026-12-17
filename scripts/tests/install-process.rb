# frozen_string_literal: true

require 'fileutils'
require 'pathname'
require 'tempfile'

LEGACY_INSTALLER = File.join(__dir__, 'fixtures/install-legacy-lock.sh')

def assert(condition, message = 'assertion failed')
  raise message unless condition
end

def monotonic
  Process.clock_gettime(Process::CLOCK_MONOTONIC)
end

# Isolate each shell and its foreground commands in a session. Regular files
# let us inspect output without blocking on a descendant holding a pipe open.
class InstallerProcess
  attr_reader :pid

  def initialize(*command, env: {}, cwd: Dir.pwd)
    @stdout = Tempfile.new('installer-stdout')
    @stderr = Tempfile.new('installer-stderr')
    @pid = fork do
      Process.setsid
      %w[HUP INT TERM].each { |sig| Signal.trap(sig, 'DEFAULT') }
      exec(env, *command, chdir: cwd, out: @stdout, err: @stderr)
    end
  end

  def status
    @status ||= Process.waitpid2(pid, Process::WNOHANG)&.last
  end

  def signal(sig)
    Process.kill(sig, pid)
  end

  def await_marker(path)
    deadline = monotonic + 15
    until path.exist?
      raise "installer exited before #{path}: #{stderr}" if status
      raise "missing #{path}" if monotonic >= deadline

      sleep 0.005
    end
  end

  def finish(expected = 0, timeout: 15)
    deadline = monotonic + timeout
    until status
      raise "installer timed out: #{stderr}" if monotonic >= deadline

      sleep 0.005
    end
    result = status.exitstatus || -status.termsig
    raise "expected #{expected}, got #{result}: #{stdout} #{stderr}" unless result == expected

    stderr
  end

  def stdout
    File.read(@stdout.path, encoding: Encoding::UTF_8)
  end

  def stderr
    File.read(@stderr.path, encoding: Encoding::UTF_8)
  end

  def close
    unless status
      # A fork may not have called setsid yet if setup failed immediately.
      Process.kill('KILL', Process.getpgid(pid) == pid ? -pid : pid)
      @status = Process.waitpid2(pid).last
    end
  rescue Errno::ESRCH
    @status = Process.waitpid2(pid).last
  ensure
    @stdout.close!
    @stderr.close!
  end
end
