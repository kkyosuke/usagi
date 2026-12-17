#!/usr/bin/env ruby
# frozen_string_literal: true

# Interrupt the real installer before/after commit, then retry the update.
require_relative 'install-process'
require 'open3'

def check_version(data, version)
  text, status = Open3.capture2((data / 'bin/usagi').to_s, '--version')
  assert(status.success? && text.strip == "usagi #{version}", text)
end

def interrupt_update(phase, sig)
  installer, original_home, fixture, fake_bin, cwd = ARGV
  crashed = sig == 'KILL'
  directory = Pathname(original_home).parent / "#{phase}-sig#{sig.downcase}"
  directory.mkdir
  home = directory / 'home'
  FileUtils.cp_r(original_home, home)
  data = home / '.usagi'
  ready = directory / 'ready'
  release = directory / 'release'
  env = {
    'HOME' => home.to_s, 'USAGI_HOME' => data.to_s, 'FIXTURE_DIR' => fixture,
    'PATH' => "#{fake_bin}:#{ENV.fetch('PATH')}",
    'USAGI_MANAGED_UPDATE' => '1', 'USAGI_VERSION' => 'v2.0.0'
  }
  markers = if phase == 'download'
              { 'FAKE_CURL_READY' => ready.to_s, 'FAKE_CURL_WAIT_FOR' => release.to_s }
            else
              { 'USAGI_SYNC_LOG' => ready.to_s, 'USAGI_SYNC_WAIT_FOR' => release.to_s }
            end
  child = InstallerProcess.new('bash', installer, cwd: cwd, env: env.merge(markers))
  begin
    child.await_marker(ready)
    assert((data / 'update.lock/pid').read.strip == child.pid.to_s) if crashed
    child.signal(sig)
    # Bash handles a trapped signal after its foreground command exits.
    FileUtils.touch(release)
    child.finish(crashed ? -Signal.list[sig] : 128 + Signal.list[sig])
    check_version(data, phase == 'download' ? '1.0.0' : '2.0.0')
    if crashed
      # SIGKILL cannot run cleanup. An older installer must recover the PID
      # published before the atomic rename and release the lock.
      legacy = InstallerProcess.new('/bin/bash', LEGACY_INSTALLER, data.to_s, directory.to_s)
      legacy.await_marker(directory / 'acquired-legacy')
      FileUtils.touch(directory / 'release-legacy')
      legacy.finish
      assert(!(data / 'update.lock').exist?)
    else
      assert(!child.stdout.include?('次回の起動から新しい CLI'), child.stdout)
      assert((data / 'bin').glob('.update.*').empty?)
      assert((data / 'update.lock').glob('owner.*').empty?)
    end
    retry_child = InstallerProcess.new('bash', installer, cwd: cwd, env: env)
    retry_child.finish
    assert(retry_child.stdout.include?('daemon の build を同期した'), retry_child.stdout)
    check_version(data, '2.0.0')
    puts crashed ? 'installer_sigkill_after_replacement_allows_legacy_recovery_and_retry: passed' :
      "installer_#{phase}_sig#{sig.downcase}_cleanup_and_retry: passed"
  ensure
    FileUtils.touch([release, directory / 'release-legacy'])
    [child, legacy, retry_child].compact.each(&:close)
  end
end

%w[download sync].product(%w[HUP INT TERM]) { |phase, sig| interrupt_update(phase, sig) }
interrupt_update('sync', 'KILL')
