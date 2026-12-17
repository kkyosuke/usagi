#!/usr/bin/env ruby
# frozen_string_literal: true

require 'pty'
require 'timeout'

def check_frame(text)
  plain = text.gsub(/\e\[[0-9;?]*[A-Za-z]/, '')
  ['バージョンを選択', '↑/↓ 移動 • Enter 決定 • q キャンセル', '現在: v3.0.0',
   '操作: ダウングレード v2.0.0', 'v3.0.0 から v2.0.0 へダウングレードする？'].each do |label|
    raise "missing #{label}" unless plain.include?(label)
  end
  raise 'expected six redraws' unless text.scan("\e[14A").length == 6

  rows = plain.partition('╰').first.lines.map(&:chomp).grep(/^│/)
  releases = rows[4, 5]
  raise rows.inspect unless releases.length == 5 && releases.all? { |row| row.include?('v') }

  rows.each do |row|
    # Japanese text is wide. Box drawing, arrows and bullets use one column.
    width = row.each_char.sum { |ch| ch.match?(/[\p{Han}\p{Hiragana}\p{Katakana}ー！-～]/) ? 2 : 1 }
    raise "unexpected width #{width}: #{row}" unless width == 45
  end
end

mode, installer, home, fixture, fake_bin, cwd = ARGV
keys, answer = {
  'select' => ["\e[A" + "\e[B" * 5 + "\r", 'y'],
  'decline' => ["\e[B" * 5 + "\r", 'n'],
  'cancel' => ['q', nil]
}.fetch(mode)
env = {
  'HOME' => home, 'FIXTURE_DIR' => fixture, 'PATH' => "#{fake_bin}:#{ENV.fetch('PATH')}",
  'USAGI_HOME' => (File.join(home, '.usagi') if mode == 'select')
}
output = ''.b
reader, writer, pid = PTY.spawn(env, 'bash', installer, '--select-version', chdir: cwd)
status = nil
begin
  Timeout.timeout(10) do
    loop do
      begin
        output << reader.readpartial(4096)
      rescue Errno::EIO, EOFError # Linux and macOS signal PTY hangup differently.
        break
      end
      if keys && output.include?('usagi update') && output.count("\n") >= 12
        writer.write(keys)
        keys = nil
      end
      if !keys && answer && output.include?('[y/N]')
        writer.write(answer)
        answer = nil
      end
    end
    _, status = Process.waitpid2(pid)
    raise "selector failed (#{status})" unless status.success?
  end
  check_frame(output.force_encoding('UTF-8').scrub) if mode == 'select'
  STDOUT.write(output)
rescue StandardError
  STDERR.write(output)
  raise
ensure
  reader.close
  writer.close
  unless status
    begin
      Process.kill('KILL', pid)
      Process.waitpid(pid)
    rescue Errno::ESRCH, Errno::ECHILD
      # Already exited.
    end
  end
end
