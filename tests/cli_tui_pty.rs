//! 実 PTY 上で合成ルートの raw mode / 代替スクリーン lifetime を通す結合テスト。

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use usagi_core::domain::agent::AgentProfileId;
use usagi_core::domain::id::{OperationId, SessionId, TerminalRef, WorkspaceId};
use usagi_core::domain::settings::{ModalSelectionMode, Settings};
use usagi_core::domain::terminal_launch::{
    TerminalLaunchRequest, TerminalLaunchScope, TerminalProfileId,
};
use usagi_core::domain::workspace_layout::{SESSIONS_DIR, STATE_DIR};
use usagi_core::infrastructure::client::{ClientPolicy, DaemonClient, IpcClient};
use usagi_core::infrastructure::ipc::{
    AgentLaunchIntent, DaemonReply, DaemonRequest, SessionAction, TerminalAction, TerminalGeometry,
    TerminalLaunchIntent, TerminalRequest,
};
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_daemon::infrastructure::unix_transport::{
    connect_current, ensure_private_dir_all, read_locator,
};
use usagi_tui::presentation::widgets::display_width;
use usagi_tui::usecase::application::agent_tab_intent::AgentTabIntent;
use usagi_tui::usecase::application::terminal_screen::TerminalScreen;

/// 起動する usagi プロセスはすべてこの fixture 経由にする（cwd の fixture 固定と daemon の reap）。
#[path = "support/daemon.rs"]
mod daemon_fixture;
#[path = "support/git.rs"]
mod git_fixture;

use daemon_fixture::{Channel, DaemonHome};

fn channel_data_dir(home: &Path) -> PathBuf {
    Channel::Local.data_dir(home)
}

/// Claude は必ず OS sandbox launcher の中で起動するため、`bwrap` を持たない Linux CI では
/// fail-closed で起動が拒否される。この debug ビルド専用 seam は launcher と `--settings` フックの
/// live 配線をそのまま通したまま拘束だけを外し、E2E を platform 非依存にする
/// （[`usagi_core::usecase::claude_sandbox::passthrough_requested`]）。
const SANDBOX_PASSTHROUGH: &str =
    usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE;

/// 実 PTY テストは shipping binary・daemon・fixture provider を同時に走らせるため CPU を占有する。
/// 並行させると frame 待ちが product の失敗ではなく CPU 競合による timeout になるので、この file の
/// テストは直列に実行する。列は `tests/agent_ipc_e2e.rs` と共有し、同じチェックアウトの別 process
/// （`cargo test` と `cargo llvm-cov`）も同じ 1 本に載せる。
fn serial() -> daemon_fixture::HeavyE2eLock {
    daemon_fixture::heavy_e2e_lock()
}

fn shipping_build_identity() -> usagi_core::infrastructure::ipc::BuildIdentity {
    usagi_core::infrastructure::ipc::build_identity(
        env!("CARGO_PKG_VERSION"),
        env!("USAGI_BUILD_COMMIT"),
        env!("USAGI_BUILD_TARGET"),
        env!("USAGI_BUILD_PROFILE"),
        env!("USAGI_BUILD_SOURCE_ID"),
    )
}

/// 100×24 の PTY master/slave pair を開く。
///
/// `openpty` の返す fd は close-on-exec ではないため、この pair を明示的に CLOEXEC にする。
/// そうしないと、PTY を開いた後に起動した usagi プロセス（`hop`）だけでなく、そこから
/// bootstrap される**常駐 daemon**まで master / slave を継承してしまう。daemon はテストより
/// 長生きするので、テスト終了時に master / slave を閉じても reader が EOF を受け取れず
/// `join()` が永久に待つ。子へ渡す stdio は `try_clone` → `dup2` 経路で CLOEXEC が外れるため、
/// この設定は PTY 上の TUI 起動を妨げない。
fn open_pty() -> io::Result<(File, File)> {
    let mut master_fd = -1;
    let mut slave_fd = -1;
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: output pointers refer to writable local integers, `size` is initialized, and the
    // optional terminal-name / termios pointers are null. A successful call returns two owned fds.
    let result = unsafe {
        libc::openpty(
            &raw mut master_fd,
            &raw mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    for fd in [master_fd, slave_fd] {
        // SAFETY: `openpty` succeeded, so both descriptors are valid and owned here.
        // `FD_CLOEXEC` is the only `F_SETFD` flag, so setting it clobbers nothing.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            let error = io::Error::last_os_error();
            // SAFETY: both descriptors are still owned and unclosed at this point.
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            return Err(error);
        }
    }
    // SAFETY: `openpty` succeeded and transferred two distinct, valid descriptors to this caller.
    let pair = unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
    Ok(pair)
}

fn write_prompt_settings(home: &Path) {
    let data_dir = channel_data_dir(home);
    ensure_private_dir_all(&data_dir).unwrap();
    let storage = Storage::new(data_dir);
    let _guard = storage.lock().unwrap();
    storage
        .save_settings(&Settings {
            modal_selection_mode: ModalSelectionMode::Prompt,
            ..Settings::default()
        })
        .unwrap();
}

fn terminal_attributes(terminal: &File) -> io::Result<libc::termios> {
    let mut attributes = std::mem::MaybeUninit::uninit();
    // SAFETY: `attributes` points to writable storage for one termios value and `terminal` owns a
    // live PTY slave descriptor for the duration of the call.
    if unsafe { libc::tcgetattr(terminal.as_raw_fd(), attributes.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `tcgetattr` initialized every field of `attributes`.
    Ok(unsafe { attributes.assume_init() })
}

/// PTY の window size を更新して、foreground process に resize を通知する。
fn resize_pty(terminal: &File, columns: u16, rows: u16) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `terminal` owns the PTY master and `size` points to a fully initialized winsize.
    if unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_pty_shared(mut master: File, output: &Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0_u8; 4096];
    loop {
        match master.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => output.lock().unwrap().extend_from_slice(&chunk[..read]),
            // Linux PTYs report EIO, while Darwin normally reports EOF, after the final slave
            // descriptor closes. Both mean the captured stream is complete.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
            Err(error) => panic!("PTY outputの読み取りに失敗: {error}"),
        }
    }
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            child.kill()?;
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "PTY上のusagiが終了しなかった",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct TuiChild(Child);

impl Deref for TuiChild {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for TuiChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for TuiChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

const CLEAN_SYSTEM_PATH: &str = "/usr/bin:/bin";

fn spawn_hop(home: &DaemonHome, workspace: &Path, slave: &File) -> io::Result<TuiChild> {
    spawn_hop_with_path(home, workspace, CLEAN_SYSTEM_PATH, slave)
}

fn spawn_hop_with_path(
    home: &DaemonHome,
    workspace: &Path,
    path: &str,
    slave: &File,
) -> io::Result<TuiChild> {
    home.command_at(Channel::Local, workspace, &["hop".as_ref()])
        .env("PATH", path)
        .env(SANDBOX_PASSTHROUGH, "1")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave.try_clone()?))
        .spawn()
        .map(TuiChild)
}

fn send(master: &mut File, input: &[u8]) {
    master.write_all(input).unwrap();
    master.flush().unwrap();
}

/// Click the center cell of one visible label using a real SGR mouse event.
///
/// Deriving the coordinate from the rendered frame keeps this boundary test
/// independent of drawer placement while still checking that rendering and the
/// product's pointer hitbox agree. SGR coordinates are one-based.
fn click_visible_label(
    master: &mut File,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    label: &str,
) {
    click_visible_label_at_size(master, output, baseline, 24, 100, label);
}

fn click_visible_label_at_size(
    master: &mut File,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    rows: usize,
    columns: usize,
    label: &str,
) {
    let screen = screen_since_at_size(output, baseline, rows, columns)
        .expect("a rendered frame before pointer input");
    let (row, line, offset) = screen
        .lines()
        .enumerate()
        .find_map(|(row, line)| line.find(label).map(|offset| (row, line, offset)))
        .unwrap_or_else(|| panic!("visible pointer label {label:?} was not rendered: {screen:?}"));
    let column = display_width(&line[..offset]) + display_width(label) / 2 + 1;
    let row = row + 1;
    send(
        master,
        format!("\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m").as_bytes(),
    );
}

fn click_director_button(master: &mut File, output: &Arc<Mutex<Vec<u8>>>, baseline: usize) {
    click_visible_label(master, output, baseline, "[ ♛ Director ]");
}

fn toggle_director_with_key(master: &mut File) {
    send(master, b"\x0f\x07");
}

fn short_home() -> DaemonHome {
    DaemonHome::new()
}

/// Teardown gives up whatever the fixture daemon still owns: a planned stop
/// refuses while a runtime is live (#507), and these flows end with live panes.
fn stop_daemon(home: &DaemonHome) {
    let output = home.run(&["daemon".as_ref(), "stop".as_ref(), "--force".as_ref()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git(workspace: &Path, args: &[&str]) {
    git_fixture::run(workspace, args);
}

/// provider-native な会話 ID。fixture は production の共通 `SessionStart`
/// phase hook でこれを報告し、resume argv にそのまま現れる。画面へ出てはならない。
const CODEX_LINEAGE: &str = "tui-codex-lineage";
const CLAUDE_ROOT_LINEAGE: &str = "tui-claude-root-lineage";
const CLAUDE_SESSION_LINEAGE: &str = "tui-claude-session-lineage";
/// capture が申告する transcript / cwd。どちらも provider 由来の sensitive metadata で、
/// 画面にも log にも出てはならない。
const CODEX_TRANSCRIPT: &str = "/must/not/be/read.jsonl";
const CODEX_CAPTURED_CWD: &str = "/must/not/be/shown";

/// Escape one UTF-8 path for the double-quoted shell word in the provider
/// script. Instrumented target paths may contain a literal `$HOME`, which must
/// remain path text rather than being expanded by the fixture shell.
fn shell_double_quote_content(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('$', "\\$")
        .replace('`', "\\`")
        .replace('"', "\\\"")
}

/// PATH 上に置く Codex / Claude fixture と、その観測用ファイル群。
///
/// 各 provider は spawn ごとに count へ 1 行、argv へ 1 行を追記する。したがって
/// 「child が何回起動したか」と「resume argv が exact な provider session ID を運んだか」を
/// プロセス外から観測できる。argv は**ファイルにだけ**書くので、画面へ出ていないことの
/// assertion と両立する。
struct AgentFixtures {
    bin: PathBuf,
    codex_count: PathBuf,
    codex_argv: PathBuf,
    claude_count: PathBuf,
    claude_argv: PathBuf,
    claude_inputs: PathBuf,
}

impl AgentFixtures {
    fn new(root: &Path) -> Self {
        Self {
            bin: root.join("bin"),
            codex_count: root.join("codex-count"),
            codex_argv: root.join("codex-argv"),
            claude_count: root.join("claude-count"),
            claude_argv: root.join("claude-argv"),
            claude_inputs: root.join("claude-inputs"),
        }
    }

    /// 起動する usagi プロセスへ渡す PATH。
    fn path_env(&self) -> String {
        format!("{}:/usr/bin:/bin", self.bin.display())
    }

    fn write(&self) {
        fs::create_dir_all(&self.bin).unwrap();
        // resume 起動は `resume <provider session id>` を argv に持つ。すべての
        // SessionStart が同じ phase hook で現在の lineage を再確認する。
        let codex = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then exit 0; fi\nprintf '%s\\n' \"$*\" >> \"{argv}\"\nresuming=false\nfor argument in \"$@\"; do if [ \"$argument\" = resume ]; then resuming=true; fi; done\nprintf '%s' '{{\"session_id\":\"{lineage}\",\"transcript_path\":\"{transcript}\",\"cwd\":\"{cwd}\",\"hook_event_name\":\"SessionStart\",\"model\":\"fixture\"}}' | \"{usagi}\" agent-phase ready || exit 8\nprintf 'spawn\\n' >> \"{count}\"\nif [ \"$resuming\" = true ]; then printf 'codex-resumed-unique:%s\\n' \"$$\"; else printf 'codex-ready-unique:%s\\n' \"$$\"; fi\nwhile IFS= read line; do printf 'codex-input:%s\\n' \"$line\"; done\n",
            argv = self.codex_argv.display(),
            lineage = CODEX_LINEAGE,
            transcript = CODEX_TRANSCRIPT,
            cwd = CODEX_CAPTURED_CWD,
            usagi = shell_double_quote_content(env!("CARGO_BIN_EXE_usagi")),
            count = self.codex_count.display(),
        );
        // 起動 argv も 1 spawn 1 行として記録し、live 配線（`--settings` / system prompt）と、
        // hook で得た Claude ID が resume でだけ `--resume` に現れることを観測する。
        // argv 値に含まれる改行だけを観測ログ上の空白へ正規化する。
        let claude = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\nif [ \"$1\" = auth ] && [ \"$2\" = status ]; then exit 0; fi\nprintf '%s' \"$*\" | tr '\\n' ' ' >> \"{argv}\"\nprintf '\\n' >> \"{argv}\"\nlineage='{root_lineage}'\ncase \"$*\" in *'セッション専用の worktree'*) lineage='{session_lineage}' ;; esac\nresuming=false\nprevious=\nfor argument in \"$@\"; do\n  if [ \"$previous\" = --resume ]; then lineage=\"$argument\"; fi\n  if [ \"$argument\" = --resume ]; then resuming=true; fi\n  previous=\"$argument\"\ndone\nprintf '%s' \"{{\\\"session_id\\\":\\\"$lineage\\\",\\\"transcript_path\\\":\\\"/must/not/be/read-claude.jsonl\\\",\\\"cwd\\\":\\\"/must/not/be/shown-claude\\\",\\\"hook_event_name\\\":\\\"SessionStart\\\",\\\"source\\\":\\\"startup\\\",\\\"model\\\":\\\"fixture\\\"}}\" | \"{usagi}\" agent-phase ready || exit 8\nprintf 'spawn\\n' >> \"{count}\"\nif [ \"$resuming\" = true ]; then printf 'claude-resumed-unique:%s\\n' \"$$\"; else printf 'claude-ready-unique:%s\\n' \"$$\"; fi\nwhile IFS= read line; do printf 'claude-input:%s\\n' \"$line\"; printf '%s\\n' \"$line\" >> \"{inputs}\"; done\n",
            argv = self.claude_argv.display(),
            count = self.claude_count.display(),
            inputs = self.claude_inputs.display(),
            root_lineage = CLAUDE_ROOT_LINEAGE,
            session_lineage = CLAUDE_SESSION_LINEAGE,
            usagi = shell_double_quote_content(env!("CARGO_BIN_EXE_usagi")),
        );
        for (name, script) in [("codex", codex), ("claude", claude)] {
            let path = self.bin.join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn codex_spawns(&self) -> usize {
        spawn_count(&self.codex_count)
    }

    fn claude_spawns(&self) -> usize {
        spawn_count(&self.claude_count)
    }

    fn codex_launch_argv(&self) -> Vec<String> {
        argv_lines(&self.codex_argv)
    }

    fn claude_launch_argv(&self) -> Vec<String> {
        argv_lines(&self.claude_argv)
    }
}

/// fixture provider が今までに起動した child の数。
fn spawn_count(provider: &Path) -> usize {
    fs::read_to_string(provider).map_or_default(|text| text.lines().count())
}

/// fixture provider が記録した起動 argv（1 spawn 1 行、起動順）。
fn argv_lines(provider: &Path) -> Vec<String> {
    fs::read_to_string(provider)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn write_terminal_fixture(path: &Path, count: &Path) {
    let script = format!(
        "#!/bin/sh\nprintf 'spawn\\n' >> \"{}\"\nprintf 'generic-ready-unique:%s\\n' \"$$\"\nwhile IFS= read line; do printf 'generic-input:%s\\n' \"$line\"; done\n",
        count.display()
    );
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn read_agent_intent(home: &Path) -> AgentTabIntent {
    let root = channel_data_dir(home).join("tui/workspaces");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path().join("agent-tabs.json");
                if let Ok(text) = fs::read_to_string(path)
                    && let Ok(intent) = serde_json::from_str(&text)
                {
                    return intent;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "Agent tab intent was not committed"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_agent_tabs(home: &Path, expected: usize) -> AgentTabIntent {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let intent = read_agent_intent(home);
        if intent
            .targets
            .iter()
            .map(|target| target.tabs.len())
            .sum::<usize>()
            >= expected
        {
            return intent;
        }
        assert!(
            Instant::now() < deadline,
            "Agent tab intent did not reach {expected} tabs"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_agent_intent(
    home: &Path,
    predicate: impl Fn(&AgentTabIntent) -> bool,
) -> AgentTabIntent {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let intent = read_agent_intent(home);
        if predicate(&intent) {
            return intent;
        }
        assert!(
            Instant::now() < deadline,
            "Agent tab intent did not reach the expected state: {intent:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn daemon_pid(home: &Path) -> u64 {
    let text = fs::read_to_string(channel_data_dir(home).join("daemon/daemon.json")).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap()["pid"]
        .as_u64()
        .unwrap()
}

fn daemon_generation(home: &Path) -> String {
    read_locator(&channel_data_dir(home).join("daemon"))
        .unwrap()
        .generation
        .0
}

fn agent_processes(home: &Path, expected: usize) -> Vec<(TerminalRef, u64)> {
    let data_dir = channel_data_dir(home);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let records = durable_records(&data_dir);
        let mut processes = records
            .iter()
            .filter(|record| record["state"] == "running")
            .filter_map(|record| {
                let terminal =
                    serde_json::from_value(record["runtime"]["terminal"].clone()).ok()?;
                let pid = record["process"]["pid"].as_u64()?;
                process_is_alive(pid).then_some((terminal, pid))
            })
            .collect::<Vec<_>>();
        processes.sort_by_key(|(terminal, _)| serde_json::to_string(terminal).unwrap());
        if processes.len() == expected {
            return processes;
        }
        assert!(
            Instant::now() < deadline,
            "Agent process identities did not reach exactly {expected} live entries: {records:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn generic_terminal_process(home: &Path) -> (TerminalRef, u64) {
    let data_dir = channel_data_dir(home);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_snapshot;
    loop {
        let records = durable_records(&data_dir);
        last_snapshot = format!("{records:?}");
        let process = Some(records).and_then(|records| {
            let generic: Vec<_> = records
                .iter()
                .filter(|record| record["terminal"].is_object())
                .cloned()
                .collect();
            let [record] = generic.as_slice() else {
                return None;
            };
            if record["state"] != "running" {
                return None;
            }
            let terminal = serde_json::from_value(record["terminal"].clone()).ok()?;
            let pid = record["process"]["pid"].as_u64()?;
            process_is_alive(pid).then_some((terminal, pid))
        });
        if let Some(process) = process {
            return process;
        }
        assert!(
            Instant::now() < deadline,
            "one live generic terminal process was not persisted: {last_snapshot}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn process_is_alive(pid: u64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 checks existence/permission without delivering a signal
    // or otherwise mutating the target process.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn continuation_for(
    intent: &AgentTabIntent,
    terminal: &TerminalRef,
) -> usagi_core::domain::id::AgentContinuationRef {
    intent
        .targets
        .iter()
        .flat_map(|target| &target.tabs)
        .find(|slot| slot.terminal == *terminal)
        .expect("terminal has a durable Agent continuation")
        .continuation
}

fn daemon_client(home: &Path) -> IpcClient<std::os::unix::net::UnixStream> {
    let data_dir = channel_data_dir(home);
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        if let Ok(stream) = connect_current(&data_dir) {
            break stream;
        }
        assert!(Instant::now() < deadline, "daemon socket was unavailable");
        thread::sleep(Duration::from_millis(20));
    };
    let auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    IpcClient::connect_with_auth(
        stream,
        "agent-tab-intent-e2e".to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        daemon_fixture::client_workspace(&data_dir),
        auth.as_deref(),
    )
    .unwrap()
}

/// A client bound to one specific workspace, for a daemon holding several.
///
/// [`daemon_client`] declares whichever workspace the fixture adopted first,
/// which is ambiguous once a test opens two of them.
fn daemon_client_at(
    home: &Path,
    workspace_root: &Path,
) -> IpcClient<std::os::unix::net::UnixStream> {
    let data_dir = channel_data_dir(home);
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        if let Ok(stream) = connect_current(&data_dir) {
            break stream;
        }
        assert!(Instant::now() < deadline, "daemon socket was unavailable");
        thread::sleep(Duration::from_millis(20));
    };
    let auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    IpcClient::connect_with_auth(
        stream,
        "workspace-switch-e2e".to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        usagi_core::infrastructure::ipc::ClientWorkspace::Selected {
            root: usagi_core::infrastructure::paths::wire_workspace_root(
                usagi_core::infrastructure::paths::canonical_workspace_root(workspace_root)
                    .expect("the fixture workspace resolves"),
            ),
        },
        auth.as_deref(),
    )
    .unwrap()
}

fn create_session_in(home: &Path, workspace_root: &Path, name: &str) -> SessionId {
    let mut client = daemon_client_at(home, workspace_root);
    let reply = client
        .request(DaemonRequest::Session {
            action: SessionAction::Create,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"name": name}),
        })
        .unwrap();
    let body = match reply {
        DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
    };
    let session = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == name)
        .unwrap();
    serde_json::from_value(session["session_id"].clone()).unwrap()
}

fn create_session(home: &Path, name: &str) -> (WorkspaceId, SessionId) {
    let mut client = daemon_client(home);
    let reply = client
        .request(DaemonRequest::Session {
            action: SessionAction::Create,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"name": name}),
        })
        .unwrap();
    let body = match reply {
        DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
    };
    let workspace = serde_json::from_value(body["workspace_id"].clone()).unwrap();
    let session = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == name)
        .unwrap();
    let session = serde_json::from_value(session["session_id"].clone()).unwrap();
    (workspace, session)
}

fn launch_agent(
    home: &Path,
    workspace: WorkspaceId,
    session: Option<SessionId>,
    profile: &str,
) -> TerminalRef {
    let mut client = daemon_client(home);
    let reply = client
        .request(DaemonRequest::Agent {
            operation_id: OperationId::new().to_string(),
            intent: AgentLaunchIntent {
                workspace,
                session,
                profile: Some(AgentProfileId::new(profile).unwrap()),
                model: None,
            },
        })
        .unwrap();
    let DaemonReply::Accepted { body, .. } = reply else {
        panic!("Agent launch was not admitted: {reply:?}");
    };
    serde_json::from_value(body["terminal"].clone()).unwrap()
}

/// `expected` 件の live generic terminal が persist されるまで待ち、その exact ref と pid を返す。
fn generic_terminal_processes(home: &Path, expected: usize) -> Vec<(TerminalRef, u64)> {
    let data_dir = channel_data_dir(home);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_snapshot;
    loop {
        let records = durable_records(&data_dir);
        last_snapshot = format!("{records:?}");
        let processes = records
            .iter()
            .filter(|record| record["state"] == "running" && record["terminal"].is_object())
            .filter_map(|record| {
                let terminal = serde_json::from_value(record["terminal"].clone()).ok()?;
                let pid = record["process"]["pid"].as_u64()?;
                process_is_alive(pid).then_some((terminal, pid))
            })
            .collect::<Vec<_>>();
        if processes.len() == expected {
            return processes;
        }
        assert!(
            Instant::now() < deadline,
            "{expected} live generic terminal processes were not persisted: {last_snapshot}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// `sibling` と同じ scope に、TUI を介さない real IPC client から generic terminal を 1 本起動する。
fn launch_generic_terminal(home: &Path, sibling: &TerminalRef) -> TerminalRef {
    let mut client = daemon_client(home);
    let payload = serde_json::to_value(TerminalRequest::Launch {
        intent: TerminalLaunchIntent {
            request: TerminalLaunchRequest {
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                scope: TerminalLaunchScope {
                    workspace_id: sibling.workspace_id,
                    session_id: sibling.session_id,
                    worktree_id: sibling.worktree_id,
                },
            },
            geometry: TerminalGeometry { cols: 80, rows: 20 },
            launch_operation: None,
        },
    })
    .unwrap();
    let reply = client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload,
        })
        .unwrap();
    let (DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) = reply;
    serde_json::from_value(body["terminal"].clone()).unwrap()
}

/// 右ペインに現在描かれている terminal の fixture pid。selected tab の replay だけが見えるので、
/// これは foreground の process を指す。
fn displayed_terminal_pid(output: &Arc<Mutex<Vec<u8>>>, baseline: usize) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let screen = screen_since(output, baseline).unwrap_or_default();
        let pid = screen
            .split("generic-ready-unique:")
            .nth(1)
            .map(|tail| {
                tail.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .and_then(|digits| digits.parse::<u64>().ok());
        if let Some(pid) = pid {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "no terminal replay marker was displayed; screen={screen:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_file_lines(path: &Path, expected: usize) {
    const FIXTURE_SPAWN_TIMEOUT: Duration = Duration::from_secs(20);

    let deadline = Instant::now() + FIXTURE_SPAWN_TIMEOUT;
    loop {
        let lines = fs::read_to_string(path).map_or_default(|text| text.lines().count());
        if lines >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "fixture did not record {expected} spawn(s) within {FIXTURE_SPAWN_TIMEOUT:?}: path={}, observed={lines}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn capture_len(output: &Arc<Mutex<Vec<u8>>>) -> usize {
    output.lock().unwrap().len()
}

fn screen_since(output: &Arc<Mutex<Vec<u8>>>, baseline: usize) -> Option<String> {
    screen_since_at_size(output, baseline, 24, 100)
}

fn screen_since_at_size(
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    rows: usize,
    columns: usize,
) -> Option<String> {
    const ALT_SCREEN_START: &[u8] = b"\x1b[?1049h";
    let captured = output.lock().unwrap();
    let bytes = captured.get(baseline..)?;
    if !bytes
        .windows(ALT_SCREEN_START.len())
        .any(|window| window == ALT_SCREEN_START)
    {
        return None;
    }
    let mut screen = TerminalScreen::new(rows, columns);
    screen.advance(bytes);
    Some(screen.cells().join("\n"))
}

fn wait_for_screen_since_at_size(
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    rows: usize,
    columns: usize,
    needle: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let screen = screen_since_at_size(output, baseline, rows, columns).unwrap_or_default();
        if screen.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle} at {columns}x{rows}; screen={screen:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_screen_since(output: &Arc<Mutex<Vec<u8>>>, baseline: usize, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if screen_since(output, baseline).is_some_and(|screen| screen.contains(needle)) {
            return;
        }
        if Instant::now() >= deadline {
            // The PTY reader owns a separate clone. Recheck after observing the
            // deadline so output appended between the loop condition and this
            // branch cannot turn a successful product observation into a flaky
            // timeout.
            let screen = screen_since(output, baseline).unwrap_or_default();
            if screen.contains(needle) {
                return;
            }
            let tail = {
                let captured = output.lock().unwrap();
                let tail_start = captured.len().saturating_sub(8_000);
                String::from_utf8_lossy(&captured[tail_start..]).into_owned()
            };
            let all = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
            // 固定の文言リストで照合しない。product 側の文言が変わると、実際に keystroke が
            // 捨てられていた失敗まで `feedback=[]` と表示され、原因を取り違える（実際に起きた）。
            // 語尾だけを手掛かりに、描画された行そのものを出す。
            let input_feedback = dropped_keystroke_notice(output, baseline)
                .into_iter()
                .chain(
                    [
                        "terminal stream is unavailable",
                        "terminal session is no longer available",
                    ]
                    .into_iter()
                    .filter(|message| all.contains(message))
                    .map(ToOwned::to_owned),
                )
                .collect::<Vec<_>>();
            panic!(
                "timed out waiting for {needle}; feedback={input_feedback:?}; screen={screen:?}; raw tail={tail}"
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// TUI が keystroke を届けられなかったときに status bar へ出す語尾。
///
/// `usagi_tui` の `terminal_session` は、lane が reconnect 中・resync 中・所有者不明などの
/// 状態で受けた keystroke を**捨て**、理由ごとに違う前置きと この語尾で報告する。
const KEYSTROKE_DROPPED: &str = "keystroke not delivered";

/// 現在の画面が「直前の keystroke を捨てた」と言っているならその行。
fn dropped_keystroke_notice(output: &Arc<Mutex<Vec<u8>>>, baseline: usize) -> Option<String> {
    screen_since(output, baseline)?
        .lines()
        .find(|line| line.contains(KEYSTROKE_DROPPED))
        .map(str::trim)
        .map(ToOwned::to_owned)
}

/// 生きた pane へ 1 行入力し、TUI が「届かなかった」と報告したら送り直す。
///
/// 捨てられた keystroke は**待っても現れない**ので、deadline をいくら伸ばしても直らない。
/// 逆に、instrumentation 下（`cargo llvm-cov`）のように単に遅いだけの run では、TUI は何も
/// 報告しないのでそのまま待つ。つまり「遅い」と「落ちた」を product 自身の報告で切り分け、
/// 落ちたときだけ送り直す。
fn send_line_until_delivered(
    master: &mut File,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    line: &str,
    echo: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    // 捨てられた報告が画面に残っている間、際限なく打ち直さないための間隔。待ちの代用ではなく
    // 「打ち直しても状況が変わらないうちは打ち直さない」ための最小間隔である。
    let resend_interval = Duration::from_millis(200);
    send(master, format!("{line}\r").as_bytes());
    let mut last_send = Instant::now();
    loop {
        if screen_since(output, baseline).is_some_and(|screen| {
            screen.contains(echo)
                || screen
                    .chars()
                    .filter(|character| !character.is_whitespace() && *character != '│')
                    .collect::<String>()
                    .contains(echo)
        }) {
            return;
        }
        let dropped = dropped_keystroke_notice(output, baseline);
        if dropped.is_some() && last_send.elapsed() >= resend_interval {
            send(master, format!("{line}\r").as_bytes());
            last_send = Instant::now();
        }
        assert!(
            Instant::now() < deadline,
            "{echo} never echoed; last drop notice={dropped:?}; screen={:?}",
            screen_since(output, baseline).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_screen_absent_since(output: &Arc<Mutex<Vec<u8>>>, baseline: usize, needle: &str) {
    wait_for_screen_absent_since_at_size(output, baseline, 24, 100, needle);
}

fn wait_for_screen_absent_since_at_size(
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    rows: usize,
    columns: usize,
    needle: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if screen_since_at_size(output, baseline, rows, columns)
            .is_some_and(|screen| !screen.contains(needle))
        {
            return;
        }
        if Instant::now() >= deadline {
            let screen = screen_since_at_size(output, baseline, rows, columns).unwrap_or_default();
            panic!("timed out waiting for {needle} to close; screen={screen:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn open_registered_workspace(master: &mut File, output: &Arc<Mutex<Vec<u8>>>, baseline: usize) {
    wait_for_screen_since(output, baseline, "Open last projects");
    send(master, b"\r");
    wait_for_screen_since(output, baseline, "[switch]");
}

fn submit_closeup_command(
    master: &mut File,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    command: &str,
) {
    send(master, b"\r");
    wait_for_screen_since(output, baseline, "[Closeup] active pane");
    send(master, b"\r");
    wait_for_screen_since(output, baseline, "Type a command:");
    send(master, format!("{command}\r").as_bytes());
    wait_for_screen_absent_since(output, baseline, "Type a command:");
}

fn activate_selected_live_pane(master: &mut File, output: &Arc<Mutex<Vec<u8>>>, baseline: usize) {
    send(master, b"\r");
    wait_for_screen_since(output, baseline, "[closeup]");
}

fn quit_from_switch(
    master: &mut File,
    child: &mut Child,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
) -> ExitStatus {
    // The left footer is the route authority. The right pane may still show a
    // terminal-exit notice while its asynchronous cleanup settles, so requiring
    // its ordinary preview footer makes an otherwise completed teardown flaky.
    wait_for_screen_since(output, baseline, "[switch]");
    send(master, b"\x11");
    wait_for_screen_since(output, baseline, "Leave this workspace?");
    send(master, b"\r");
    wait_with_timeout(child, Duration::from_secs(10)).expect("TUI quits normally")
}

fn quit_workspace(
    master: &mut File,
    child: &mut Child,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
) -> ExitStatus {
    // Leave a live pane for Switch first; bare Ctrl-Q belongs to the PTY while
    // the live terminal owns input.
    send(master, b"\x0f\x0f");
    quit_from_switch(master, child, output, baseline)
}

/// 描画された tab strip が選択中として印を付けている tab の label。
///
/// widget は選択 chip の真下だけを `▔` で埋めるので、marker の列範囲で chip 行を切ると
/// その chip だけが取れる。selection の判定を label 文字列の探索ではなく描画された marker から
/// 行うため、同じ label が複数あっても取り違えない。
fn selected_tab_label(screen: &str) -> Option<String> {
    let rows = screen
        .lines()
        .map(|row| row.chars().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    for index in 1..rows.len() {
        let marker = &rows[index];
        let Some(start) = marker.iter().position(|cell| *cell == '▔') else {
            continue;
        };
        let width = marker[start..]
            .iter()
            .take_while(|cell| **cell == '▔')
            .count();
        let chips = &rows[index - 1];
        if start + width > chips.len() {
            continue;
        }
        let label = chips[start..start + width].iter().collect::<String>();
        return Some(label.trim().to_owned());
    }
    None
}

/// 描画された tab strip が持つ generic terminal chip の数。
///
/// chip 行は選択 marker (`▔`) 行の直上なので、`selected_tab_label` と同じ方法で行を特定し、
/// その行の label 出現数だけを数える。tab の identity ではなく「何枚描かれているか」だけを見る。
fn terminal_tab_count(screen: &str) -> usize {
    let rows = screen
        .lines()
        .map(|row| row.chars().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    for index in 1..rows.len() {
        if !rows[index].contains(&'▔') {
            continue;
        }
        return rows[index - 1]
            .iter()
            .collect::<String>()
            .matches("Terminal")
            .count();
    }
    0
}

/// tab strip が `expected` 枚の generic terminal tab を描くまで待つ。
///
/// background exit の観測は inventory cadence（2s）＋ backoff に律速されるので、frame 単位ではなく
/// この上限で待つ。
fn wait_for_tab_count(output: &Arc<Mutex<Vec<u8>>>, baseline: usize, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let screen = screen_since(output, baseline).unwrap_or_default();
        if terminal_tab_count(&screen) == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "tab strip never settled on {expected} terminal tabs; screen={screen:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// fixture terminal の子 process を落とす。TUI は attach していないので、これは daemon 側だけで
/// 起きる exit である。
fn kill_process(pid: u64) {
    let pid = i32::try_from(pid).expect("fixture pid fits in pid_t");
    // SAFETY: `pid` is a live child of the daemon observed by this test and the
    // call only delivers a signal to it.
    let result = unsafe { libc::kill(pid, libc::SIGKILL) };
    assert_eq!(result, 0, "failed to kill the background terminal process");
}

/// Wait briefly for the TUI to emit fresh PTY bytes after an input event.
fn wait_for_capture_advance(output: &Arc<Mutex<Vec<u8>>>, previous: usize, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if capture_len(output) > previous {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// `Ctrl-O ]` の実キー入力で tab を巡回し、`label` の tab が選択されるまで待つ。
///
/// selection は描画された marker から読むので、durable な復元順に依存しない。
fn select_tab_by_label(
    master: &mut File,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    label: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let screen = screen_since(output, baseline).unwrap_or_default();
        let current = selected_tab_label(&screen);
        if current.as_deref() == Some(label) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "tab {label} was never selected; screen={screen:?}"
        );
        send(master, b"\x0f]");
        let step_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < step_deadline {
            let next = screen_since(output, baseline).unwrap_or_default();
            if selected_tab_label(&next) != current {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Director / Organization の Conversation 行を実キーで巡回する。
///
/// Organization は全 Conversation を同時に表示し、`↑` / `↓` で選択する。
/// 画面上の `›` を観測するため、永続化された順序には依存しない。
fn select_organization_conversation_by_label(
    master: &mut File,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    label: &str,
) {
    let selected = format!("› {label}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let screen = screen_since(output, baseline).unwrap_or_default();
        if screen.contains(&selected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Organization Conversation {label} was never selected; screen={screen:?}"
        );
        let current_row = screen
            .lines()
            .find(|line| line.contains('›'))
            .map(str::to_owned);
        send(master, b"\x1b[B");
        let step_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < step_deadline {
            let next = screen_since(output, baseline).unwrap_or_default();
            let next_row = next
                .lines()
                .find(|line| line.contains('›'))
                .map(str::to_owned);
            if next.contains(&selected) || next_row != current_row {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Select one Organization Conversation and enter its direct-input Console.
fn open_conversation_console_by_label(
    master: &mut File,
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    label: &str,
) {
    select_organization_conversation_by_label(master, output, baseline, label);
    send(master, b"\r");
    wait_for_screen_since(output, baseline, "Director / Organization / Console");
}

/// Wait until Organization has projected the expected number of Conversations.
/// This fences Enter against the asynchronous inventory append performed after
/// a fresh TUI open.
fn wait_for_organization_conversations(
    output: &Arc<Mutex<Vec<u8>>>,
    baseline: usize,
    expected: usize,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let screen = screen_since(output, baseline).unwrap_or_default();
        let count = screen
            .lines()
            .skip_while(|line| !line.contains("Conversations"))
            .skip(1)
            .take_while(|line| !line.contains("Agent / Sessions"))
            .filter(|line| line.contains("Agent ") || line.contains("(interrupted)"))
            .count();
        if count >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Organization never projected {expected} Conversations; screen={screen:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// `count` が `expected` に達し、そのまま留まることを確認する。
///
/// 「double click が child spawn 1 件へ収束する」のように「増えない」ことが主張の中身である
/// 場合、到達を待つだけでは 2 個目の spawn を見逃す。到達後に settle 窓を置いて再確認する。
fn assert_spawns_settle(count: &Path, expected: usize) {
    wait_for_file_lines(count, expected);
    let observed = fs::read_to_string(count).map_or_default(|text| text.lines().count());
    assert_eq!(
        observed,
        expected,
        "{} spawned too many children",
        count.display()
    );
    thread::sleep(Duration::from_millis(400));
    let settled = fs::read_to_string(count).map_or_default(|text| text.lines().count());
    assert_eq!(
        settled,
        expected,
        "{} spawned an extra child after settling",
        count.display()
    );
}

/// この home が記録した exact な daemon incarnation を SIGKILL する。
///
/// cold failure は `daemon stop` では代用できない（stop は live resource を retire して
/// しまう）。pid だけでなく process-start identity も突き合わせるので、pid 再利用や
/// 置き換わった daemon を撃つことはない。
fn sigkill_daemon(home: &Path) -> (u64, String) {
    let pid = daemon_pid(home);
    let generation = daemon_generation(home);
    let record = fs::read_to_string(channel_data_dir(home).join("daemon/daemon.json")).unwrap();
    let recorded =
        serde_json::from_str::<serde_json::Value>(&record).unwrap()["process_start_identity"]
            .as_str()
            .expect("daemon record carries its process-start identity")
            .to_owned();
    assert_eq!(
        recorded,
        daemon_fixture::process_start_identity(u32::try_from(pid).unwrap()),
        "the recorded daemon pid is no longer that incarnation"
    );
    // SAFETY: identity を直前に照合した、このテストの home が記録した daemon だけを撃つ。
    unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_is_alive(pid) {
        assert!(Instant::now() < deadline, "the daemon survived SIGKILL");
        thread::sleep(Duration::from_millis(20));
    }
    (pid, generation)
}

/// `pids` のプロセスがすべて消えるまで待つ。
///
/// daemon を SIGKILL すると PTY master が閉じ、その子 provider は EOF で終了する。
/// 「旧 PTY が live 復元されない」ことの前提は、まず旧 child が本当に消えていることである。
fn wait_for_dead_processes(pids: &[u64]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if pids.iter().all(|pid| !process_is_alive(*pid)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "provider children survived the cold failure: {pids:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// `baseline` 以降に PTY へ書かれた**生バイト列**に、どの秘密も現れないことを確認する。
///
/// VT parse 後の frame ではなく生ストリームを見るため、描画された画面だけでなく
/// stderr へ落ちた診断（log）も同じ 1 か所で押さえられる。
fn assert_no_sensitive_output(output: &Arc<Mutex<Vec<u8>>>, baseline: usize, secrets: &[&str]) {
    let captured = output.lock().unwrap();
    let stream = String::from_utf8_lossy(&captured[baseline.min(captured.len())..]);
    for secret in secrets {
        assert!(
            !stream.contains(secret),
            "the shipping TUI leaked {secret} to its terminal"
        );
    }
}

/// 出荷 binary が実端末へ出した mode 遷移を、生バイト列で確認する。
///
/// 入場・退場の対称性（alternate screen・cursor・mouse reporting）に加えて、
/// **起動前の主画面を隠す**契約もここで押さえる。alternate screen だけでは隠せない:
/// 端末は alternate screen 表示中も主画面を参照できるため、主画面そのものを空に
/// してからでないと、スクロールで起動前のコマンドが見えてしまう。
fn assert_terminal_modes_entered_and_restored(output: &str) {
    assert!(output.contains("\u{1b}[?1049h"), "PTY output: {output}");
    assert!(output.contains("\u{1b}[?1049l"), "PTY output: {output}");
    assert!(output.contains("\u{1b}[?25l"), "PTY output: {output}");
    assert!(output.contains("\u{1b}[?25h"), "PTY output: {output}");
    assert!(output.contains("\u{1b}[?1000h"), "PTY output: {output}");
    assert!(output.contains("\u{1b}[?1000l"), "PTY output: {output}");
    assert!(
        output.matches("\u{1b}[?1049h").count() >= 2,
        "both entries must use the alternate screen: {output}"
    );
    assert!(
        output.matches("\u{1b}[?1049l").count() >= 2,
        "both exits must restore the primary screen: {output}"
    );
    // 入場時の主画面消去も `\e[2J` を出すため、renderer の全面再描画だけを数える。
    // 入場側は必ず `\e[2J\e[3J` と続けて出るので、その分を差し引けば
    // 「初回描画と resize 再描画」の 2 件という本来の下限が保てる。
    let entry_clears = output.matches("\u{1b}[2J\u{1b}[3J").count();
    let renderer_clears = output
        .matches("\u{1b}[2J")
        .count()
        .saturating_sub(entry_clears);
    assert!(
        renderer_clears >= 2,
        "the initial and resized surfaces must both be cleared: {output}"
    );
    assert!(
        entry_clears >= 2,
        "both entries must purge the primary scrollback: {output}"
    );
    let first_purge = output
        .find("\u{1b}[3J")
        .unwrap_or_else(|| panic!("the entry must purge the primary scrollback: {output}"));
    let first_alternate_screen = output
        .find("\u{1b}[?1049h")
        .unwrap_or_else(|| panic!("the entry must use the alternate screen: {output}"));
    assert!(
        first_purge < first_alternate_screen,
        "the primary scrollback must be purged before the alternate screen hides it: {output}"
    );
}

#[test]
fn real_pty_entry_resize_quit_and_reattach_restore_terminal() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = roots.path().join("pty-workspace");
    std::fs::create_dir(&workspace).unwrap();

    // 非対話 open も同じ本番合成ルートを通して Recent 用の registry entry を作る。
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .output()
        .expect("workspaceを事前登録できる");
    assert!(registered.status.success());

    let (mut master, slave) = open_pty().unwrap();
    let attributes_before = terminal_attributes(&slave).unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut child = spawn_hop(&home, &workspace, &slave).expect("PTY上でusagi hopを起動できる");

    // #554. Since the frame loop skips a redraw whose material is unchanged,
    // every step below waits for the *screen* rather than sleeping. Welcome is
    // the strongest place to pin it: that screen has no animation at all, so a
    // gate that swallowed an input would leave it frozen forever instead of
    // being rescued by the next tick. #556 makes the wait load-bearing for a
    // second reason: a key typed during the startup splash is consumed as its
    // skip, so Enter has to reach Welcome itself to resume the last project.
    wait_for_screen_since(&captured, baseline, "Open last projects");
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "[switch]");
    // Resize while Home is visible. The runtime must invalidate the diff base and repaint the
    // new surface instead of leaving cells from the former 100-column frame behind.
    resize_pty(&master, 80, 20).unwrap();
    // The workspace loop observes resize on the next frame boundary. `x` is a no-op key
    // which requests that boundary without changing the visible Home state.
    send(&mut master, b"x");
    // Ctrl-Q opens the TUI-close confirmation; Enter accepts it and detaches.
    // (`q` alone is inert in the controller Home loop.) Waiting for the
    // confirmation instead of sleeping is what pins the keystroke's reflection.
    send(&mut master, b"\x11");
    wait_for_screen_since(&captured, baseline, "Leave this workspace?");
    send(&mut master, b"\r");

    let status = match wait_with_timeout(&mut child, Duration::from_secs(5)) {
        Ok(status) => status,
        Err(error) => {
            drop(slave);
            drop(master);
            reader.join().unwrap();
            let captured = captured.lock().unwrap().clone();
            panic!(
                "{error}: {}",
                String::from_utf8_lossy(&captured).replace('\u{1b}', "<ESC>")
            );
        }
    };
    let attributes_after = terminal_attributes(&slave).unwrap();

    // One client can leave and immediately attach again to the same OS terminal.  A leaked raw
    // flag, alternate screen, mouse capture, or hidden cursor would make this second entry flaky.
    assert!(status.success());
    assert_eq!(attributes_after.c_iflag, attributes_before.c_iflag);
    assert_eq!(attributes_after.c_oflag, attributes_before.c_oflag);
    assert_eq!(attributes_after.c_cflag, attributes_before.c_cflag);
    assert_eq!(attributes_after.c_lflag, attributes_before.c_lflag);
    assert_eq!(attributes_after.c_cc, attributes_before.c_cc);

    let reattach_baseline = capture_len(&captured);
    let mut reattached =
        spawn_hop(&home, &workspace, &slave).expect("同じPTYへ再接続してhopを起動できる");
    wait_for_screen_since(&captured, reattach_baseline, "Open last projects");
    send(&mut master, b"q");
    let reattached_status = wait_with_timeout(&mut reattached, Duration::from_secs(5)).unwrap();
    let attributes_reattached = terminal_attributes(&slave).unwrap();

    // slave をすべて閉じると reader が EOF/EIO を受け取れる。
    drop(slave);
    drop(master);
    reader.join().unwrap();
    let captured = captured.lock().unwrap().clone();
    let output = String::from_utf8_lossy(&captured);

    assert!(status.success(), "PTY output: {output}");
    assert!(reattached_status.success(), "PTY output: {output}");
    assert!(
        output.contains("Open last projects"),
        "PTY output: {output}"
    );
    assert!(output.contains("pty-workspace"), "PTY output: {output}");
    assert!(output.contains("+ new session"), "PTY output: {output}");
    assert!(!output.contains("workspace main"), "PTY output: {output}");
    assert_terminal_modes_entered_and_restored(&output);

    assert_eq!(attributes_reattached.c_iflag, attributes_before.c_iflag);
    assert_eq!(attributes_reattached.c_oflag, attributes_before.c_oflag);
    assert_eq!(attributes_reattached.c_cflag, attributes_before.c_cflag);
    assert_eq!(attributes_reattached.c_lflag, attributes_before.c_lflag);
    assert_eq!(attributes_reattached.c_cc, attributes_before.c_cc);
    stop_daemon(&home);
}

#[test]
fn real_pty_roles_editor_ctrl_s_persists_workspace_catalog() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = roots.path().join("roles-editor-workspace");
    fs::create_dir(&workspace).unwrap();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .output()
        .expect("workspace registers before the TUI opens it");
    assert!(registered.status.success());
    let roles = workspace.join(".usagi/roles.toml");
    fs::create_dir_all(roles.parent().unwrap()).unwrap();
    fs::write(&roles, "version = 1\n").unwrap();

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut child = spawn_hop(&home, &workspace, &slave).expect("TUI starts on the PTY");
    open_registered_workspace(&mut master, &captured, baseline);

    send(&mut master, b":");
    wait_for_screen_since(&captured, baseline, "workspace commands");
    send(&mut master, b"roles workspace\r");
    wait_for_screen_since(&captured, baseline, "version = 1");
    send(&mut master, b"# saved through ctrl-s");
    send(&mut master, b"\x13");

    let expected = "version = 1\n# saved through ctrl-s";
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if fs::read_to_string(&roles).ok().as_deref() == Some(expected) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Ctrl-S did not persist the Roles editor source"
        );
        thread::sleep(Duration::from_millis(20));
    }

    send(&mut master, b"\x1b");
    // Esc closes the editor, but the status bar keeps printing `[switch]` *while
    // the overlay is still drawn* — so `quit_from_switch`'s own wait is already
    // satisfied and would send Ctrl-Q into the editor, which swallows it and
    // never opens the leave prompt. Observe the overlay actually closing instead
    // of assuming the redraw won the race with the next keystroke.
    //
    // The needle must be drawn in *every* modal state. The Ctrl-S hint is not:
    // `render_roles_over` replaces that footer with `Saving…` until the save
    // completion event lands, and the file above can be on disk before the TUI
    // has processed it — so waiting for the hint's absence would be satisfied
    // with the overlay still open, reinstating the very race this fixes. The
    // second footer is unconditional.
    wait_for_screen_absent_since(&captured, baseline, "PgUp/PgDn: page");
    assert!(quit_from_switch(&mut master, &mut child, &captured, baseline).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
    stop_daemon(&home);
}

/// #556: leaving a workspace returns to Welcome inside the same process, and
/// re-entering it from there completes instead of hanging. The workspace's ports
/// are dropped on the way out, so the second entry establishes a fresh daemon
/// connection, pumps, and lanes — a leaked subscription or an un-joined pump
/// would stall this second `[switch]` frame.
#[test]
fn real_pty_leaving_a_workspace_returns_to_welcome_and_re_entry_does_not_hang() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = roots.path().join("leave-workspace");
    std::fs::create_dir(&workspace).unwrap();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .output()
        .expect("workspace registers before the TUI opens it");
    assert!(registered.status.success());

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut child = spawn_hop(&home, &workspace, &slave).expect("usagi hop starts on the PTY");

    // Welcome → workspace.
    open_registered_workspace(&mut master, &captured, baseline);

    // Ctrl-Q opens the exit prompt; `w` leaves for Welcome without ending the
    // process. The workspace surface goes away and the switcher comes back.
    send(&mut master, b"\x11");
    wait_for_screen_since(&captured, baseline, "Leave this workspace?");
    send(&mut master, b"w");
    wait_for_screen_absent_since(&captured, baseline, "[switch]");
    wait_for_screen_since(&captured, baseline, "Open last projects");
    assert!(
        child.try_wait().unwrap().is_none(),
        "leaving a workspace must not end the process"
    );

    // Re-entry from the returned Welcome reaches Home again, then `q` at the
    // prompt ends the process.
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "[switch]");
    send(&mut master, b"\x11");
    wait_for_screen_since(&captured, baseline, "Leave this workspace?");
    send(&mut master, b"q");

    let status = match wait_with_timeout(&mut child, Duration::from_secs(10)) {
        Ok(status) => status,
        Err(error) => {
            drop(slave);
            drop(master);
            let _ = reader.join();
            let screen = screen_since(&captured, baseline).unwrap_or_default();
            panic!("{error}: screen={screen:?}");
        }
    };
    assert!(status.success());

    drop(slave);
    drop(master);
    let _ = reader.join();
    stop_daemon(&home);
}

/// Project tabs switch through the shipping `Ctrl-O` prefix without costing the
/// first workspace's runtimes: the daemon adopts the added workspace, and the
/// Agent left running in the first one keeps its exact PTY child (#721).
///
/// The daemon is stopped before the TUI starts, so the switch is the moment the
/// second workspace is adopted rather than something an earlier `open` already
/// arranged.
#[test]
#[allow(clippy::too_many_lines)] // The two-project-tab switch is intentionally chronological.
fn real_pty_project_tabs_add_switch_and_reattach_the_same_agent() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let home = short_home();
    let first = roots.path().join("switch-first");
    let second = roots.path().join("switch-second");
    for workspace in [&first, &second] {
        fs::create_dir(workspace).unwrap();
        git(workspace, &["init", "-q"]);
        git(workspace, &["config", "user.email", "tui-e2e@example.test"]);
        git(workspace, &["config", "user.name", "TUI E2E"]);
        fs::write(workspace.join("README.md"), "fixture\n").unwrap();
        git(workspace, &["add", "README.md"]);
        git(workspace, &["commit", "-qm", "fixture"]);
    }

    write_prompt_settings(home.path());
    let fixtures = AgentFixtures::new(fixture.path());
    fixtures.write();
    let fixture_path = fixtures.path_env();

    // Register both workspaces, then stop the daemon: the TUI below cold-starts
    // one for the workspace it opens, and must adopt the other when it switches.
    for workspace in [&first, &second] {
        let registered = home
            .command_at(
                Channel::Local,
                workspace,
                &["open".as_ref(), workspace.as_os_str()],
            )
            .env("PATH", &fixture_path)
            .env(SANDBOX_PASSTHROUGH, "1")
            .output()
            .expect("workspace registers with fixture provider");
        assert!(registered.status.success());
    }
    // A session in each workspace, so both Home screens have a scope to open.
    // Declaring the workspace explicitly is what keeps this unambiguous while
    // the daemon holds two of them.
    create_session_in(home.path(), &first, "first-session");
    create_session_in(home.path(), &second, "second-session");
    stop_daemon(&home);

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    // The TUI cold-starts the daemon, so the provider fixture must be in its
    // PATH before the first Agent launch.
    let mut child = spawn_hop_with_path(&home, &first, &fixture_path, &slave)
        .expect("usagi hop starts on the PTY");

    // Choose the first workspace by name through the project picker.
    wait_for_screen_since(&captured, baseline, "Open last projects");
    send(&mut master, b"o");
    wait_for_screen_since(&captured, baseline, "Filter:");
    send(&mut master, b"switch-first\r");
    wait_for_screen_since(&captured, baseline, "[switch]");
    wait_for_screen_since(&captured, baseline, "switch-first");

    // A live Agent child in the first workspace. A plain digit has no leader,
    // so it reaches the provider exactly once instead of activating project 1.
    submit_closeup_command(&mut master, &captured, baseline, "agent -m codex");
    wait_for_screen_since(&captured, baseline, "codex-ready-unique:");
    let original_agent = agent_processes(home.path(), 1)[0].clone();
    send_line_until_delivered(&mut master, &captured, baseline, "1", "codex-input:1");
    assert_spawns_settle(&fixtures.codex_count, 1);

    // Add the second registered workspace over the current Home. The first row
    // is the checked/disabled current tab; Down selects the second row.
    send(&mut master, b"\x0f+");
    wait_for_screen_since(&captured, baseline, "Add workspace");
    send(&mut master, b"\x1b[B \r");
    wait_for_screen_since(&captured, baseline, "second-session");

    // Addition activates project 2. Ctrl-O 1 returns to the first project and
    // the durable Agent tab reattaches to the same daemon-owned runtime.
    send(&mut master, b"\x0f1");
    wait_for_screen_since(&captured, baseline, "first-session");
    activate_selected_live_pane(&mut master, &captured, baseline);
    wait_for_screen_since(&captured, baseline, "codex-input:1");
    assert_eq!(
        agent_processes(home.path(), 1),
        vec![original_agent.clone()]
    );
    assert_eq!(fixtures.codex_spawns(), 1);
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "after-project-switch",
        "codex-input:after-project-switch",
    );

    // Both numbered directions remain process-level even from a focused live
    // Agent pane; neither prefix byte reaches the provider.
    send(&mut master, b"\x0f2");
    wait_for_screen_since(&captured, baseline, "second-session");
    send(&mut master, b"\x0f1");
    wait_for_screen_since(&captured, baseline, "first-session");

    // The first workspace's child survived every switch, and both workspaces now
    // have their own state subtree under the one daemon.
    assert!(
        process_is_alive(original_agent.1),
        "switching workspaces must not end the first workspace's runtimes"
    );
    assert_eq!(agent_processes(home.path(), 1), vec![original_agent]);
    assert_eq!(fixtures.codex_spawns(), 1);
    let adopted = usagi_core::infrastructure::workspace_state::adopted(
        &Channel::Local.data_dir(home.path()).join("daemon"),
    )
    .expect("the adopted workspaces are readable")
    .into_iter()
    .map(|state| state.root().to_path_buf())
    .collect::<Vec<_>>();
    for workspace in [&first, &second] {
        let root = usagi_core::infrastructure::paths::canonical_workspace_root(workspace).unwrap();
        assert!(adopted.contains(&root), "{adopted:?}");
    }
    let expected_unite = vec![
        usagi_core::infrastructure::paths::canonical_workspace_root(&first).unwrap(),
        usagi_core::infrastructure::paths::canonical_workspace_root(&second).unwrap(),
    ];
    assert!(
        Storage::new(channel_data_dir(home.path()))
            .load_unites()
            .unwrap()
            .iter()
            .any(|unite| unite.paths == expected_unite)
    );

    send(&mut master, b"\x11");
    wait_for_screen_since(&captured, baseline, "Leave this workspace?");
    send(&mut master, b"q");
    let status = match wait_with_timeout(&mut child, Duration::from_secs(10)) {
        Ok(status) => status,
        Err(error) => {
            drop(slave);
            drop(master);
            let _ = reader.join();
            let screen = screen_since(&captured, baseline).unwrap_or_default();
            panic!("{error}: screen={screen:?}");
        }
    };
    assert!(status.success());

    drop(slave);
    drop(master);
    let _ = reader.join();
    stop_daemon(&home);
}

#[test]
#[allow(clippy::too_many_lines)] // The normal-exit and SIGKILL lifecycle is intentionally chronological.
fn real_pty_generic_terminal_survives_normal_quit_and_tui_sigkill_without_respawn() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("generic-terminal-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());

    let shell = fixture.path().join("fixture-shell");
    let spawn_count = fixture.path().join("shell-spawn-count");
    write_terminal_fixture(&shell, &spawn_count);
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("SHELL", &shell)
        .output()
        .expect("workspace registers with fixture login shell");
    assert!(registered.status.success());
    let _ = create_session(home.path(), "generic-terminal");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    // Launch the generic terminal through the shipping Closeup command, verify
    // live input, then perform the ordinary detach-and-quit path.
    let first_baseline = capture_len(&captured);
    let mut first = spawn_hop(&home, &workspace, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, first_baseline);
    submit_closeup_command(&mut master, &captured, first_baseline, "terminal open");
    wait_for_screen_since(&captured, first_baseline, "generic-ready-unique:");
    let original_process = generic_terminal_process(home.path());
    wait_for_screen_since(
        &captured,
        first_baseline,
        &format!("generic-ready-unique:{}", original_process.1),
    );
    send_line_until_delivered(
        &mut master,
        &captured,
        first_baseline,
        "generic-initial",
        "generic-input:generic-initial",
    );
    let original_daemon = daemon_pid(home.path());
    let original_generation = daemon_generation(home.path());
    assert!(quit_workspace(&mut master, &mut first, &captured, first_baseline).success());
    assert_eq!(generic_terminal_process(home.path()), original_process);

    // A fresh shipping TUI replays the retained output from the same exact ref,
    // then accepts new input. Kill this TUI process so the daemon observes an
    // abrupt EOF rather than a Detach request.
    let killed_baseline = capture_len(&captured);
    let mut killed_tui = spawn_hop(&home, &workspace, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, killed_baseline);
    activate_selected_live_pane(&mut master, &captured, killed_baseline);
    wait_for_screen_since(&captured, killed_baseline, "generic-input:generic-initial");
    send_line_until_delivered(
        &mut master,
        &captured,
        killed_baseline,
        "generic-before-kill",
        "generic-input:generic-before-kill",
    );
    killed_tui.kill().unwrap();
    let killed = killed_tui.wait().unwrap();
    assert_eq!(killed.signal(), Some(libc::SIGKILL));
    assert_eq!(daemon_pid(home.path()), original_daemon);
    assert_eq!(daemon_generation(home.path()), original_generation);
    assert_eq!(generic_terminal_process(home.path()), original_process);
    assert_eq!(fs::read_to_string(&spawn_count).unwrap().lines().count(), 1);

    // Fresh open after abrupt EOF proves replay and bidirectional input on the
    // same child process. Quit normally so a second reopen can repeat the fence.
    let after_kill_baseline = capture_len(&captured);
    let mut after_kill = spawn_hop(&home, &workspace, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, after_kill_baseline);
    activate_selected_live_pane(&mut master, &captured, after_kill_baseline);
    wait_for_screen_since(
        &captured,
        after_kill_baseline,
        "generic-input:generic-before-kill",
    );
    send_line_until_delivered(
        &mut master,
        &captured,
        after_kill_baseline,
        "generic-after-kill",
        "generic-input:generic-after-kill",
    );
    assert!(
        quit_workspace(&mut master, &mut after_kill, &captured, after_kill_baseline,).success()
    );

    let second_reopen_baseline = capture_len(&captured);
    let mut second_reopen = spawn_hop(&home, &workspace, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, second_reopen_baseline);
    activate_selected_live_pane(&mut master, &captured, second_reopen_baseline);
    wait_for_screen_since(
        &captured,
        second_reopen_baseline,
        "generic-input:generic-after-kill",
    );
    send_line_until_delivered(
        &mut master,
        &captured,
        second_reopen_baseline,
        "generic-second-reopen",
        "generic-input:generic-second-reopen",
    );
    assert!(
        quit_workspace(
            &mut master,
            &mut second_reopen,
            &captured,
            second_reopen_baseline,
        )
        .success()
    );

    assert_eq!(daemon_pid(home.path()), original_daemon);
    assert_eq!(daemon_generation(home.path()), original_generation);
    assert_eq!(generic_terminal_process(home.path()), original_process);
    assert_eq!(fs::read_to_string(&spawn_count).unwrap().lines().count(), 1);

    drop(slave);
    drop(master);
    reader.join().unwrap();
}

/// テストが指示した瞬間だけ大量出力する Codex fixture。
///
/// `trigger` file が現れたら 1400 行（約 128 KiB）を吐き、終わったら `done` file を置く。
/// テストは drawer を開いて root Agent を起動した**あと**に trigger を書く。実 Agent CLI が
/// drawer の背後で描画し続ける状況と同じ burst を作り、その末尾が drawer を閉じる前に
/// dimmed managed pane へ届くことを観測する。固定 sleep ではなくこの 2 つの file が前提条件の
/// 観測点である。
fn write_bursting_codex(fixtures: &AgentFixtures, trigger: &Path, done: &Path) {
    let script = format!(
        // Twenty-five long rows hard-wrap past the retained viewport.
        // They also hard-wrap in the Director's narrower left-hand band, so a
        // larger legacy burst tests transport backpressure instead of redraw.
        "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then exit 0; fi\nprintf 'spawn\\n' >> \"{count}\"\nprintf 'codex-ready-unique:%s\\n' \"$$\"\n(\n  while [ ! -f \"{trigger}\" ]; do sleep 0.05; done\n  i=0\n  while [ $i -lt 25 ]; do printf 'codex-noise:%s\\n' \"$i-0123456789012345678901234567890123456789012345678901234567890123456789012345678901234\"; i=$((i+1)); done\n  printf 'dim-live-done\\n'\n  printf 'done\\n' > \"{done}\"\n) &\nwhile IFS= read input; do printf 'codex-input:%s\\n' \"$input\"; done\n",
        count = fixtures.codex_count.display(),
        trigger = trigger.display(),
        done = done.display(),
    );
    let path = fixtures.bin.join("codex");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// 実 daemon・実 PTY: 報告された操作列（session Agent → 指示モードで root Agent → drawer を
/// 閉じる）を実キー・実クリックで通し、managed Agent tab が drawer の背後でも live に動き、
/// 戻ってきた後も入力を受け付けることを固定する。
///
/// この E2E が固定するのは受け渡しそのものであり、daemon が attach / `Resume` を拒否したときの
/// 回復ではない（refusal を実 daemon へ注入する経路が無いため）。その回復は
/// `terminal_session` の unit test（`a_refused_reattach_after_the_drawer_handoff_recovers_on_the_next_backoff`
/// ほか）が port 越しに固定する。
#[test]
fn real_pty_root_launch_keeps_the_managed_agent_tab_live() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture_root = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("director-freeze-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());
    let fixtures = AgentFixtures::new(fixture_root.path());
    fixtures.write();
    let burst_trigger = fixture_root.path().join("burst-trigger");
    let burst_done = fixture_root.path().join("burst-done");
    write_bursting_codex(&fixtures, &burst_trigger, &burst_done);
    let fixture_path = fixtures.path_env();
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .env(SANDBOX_PASSTHROUGH, "1")
        .output()
        .expect("workspace registers");
    assert!(registered.status.success());
    let _ = create_session(home.path(), "director-freeze");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut tui = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);
    submit_closeup_command(&mut master, &captured, baseline, "agent -m codex");
    wait_for_screen_since(&captured, baseline, "codex-ready-unique:");
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "session-before",
        "codex-input:session-before",
    );

    // 指示モードで root Agent（claude）を起動する。
    click_director_button(&mut master, &captured, baseline);
    wait_for_screen_since(&captured, baseline, "Director / Organization");
    send(&mut master, b"\x0fn");
    wait_for_screen_since(&captured, baseline, "↑↓: select");
    send(&mut master, b"\x1b[A");
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "claude-ready-unique:");
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "root-hello",
        "claude-input:root-hello",
    );
    // 通常の Home sidebar の右に残る背景 terminal へ burst を流す。100 桁では
    // Director 左側の managed pane は 3 桁だけ見えるため、完了 marker の先頭を
    // drawer が開いている間に観測して output poll の継続を固定する。
    wait_for_screen_since(&captured, baseline, "♛ Director");
    fs::write(&burst_trigger, "go\n").unwrap();
    wait_for_file_lines(&burst_done, 1);
    wait_for_screen_since(&captured, baseline, "dim");

    // drawer を閉じると、live のまま更新されていた managed Agent が入力 owner へ戻る。
    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, baseline, "[closeup]");
    wait_for_screen_since(&captured, baseline, "dim-live-done");
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "session-after",
        "codex-input:session-after",
    );
    assert!(quit_workspace(&mut master, &mut tui, &captured, baseline).success());
    stop_daemon(&home);
    drop(master);
    drop(slave);
    reader.join().unwrap();
}

#[test]
fn real_pty_closeup_agent_m_codex_launches_codex_in_the_managed_session() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture_root = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("agent-model-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());
    let fixtures = AgentFixtures::new(fixture_root.path());
    fixtures.write();
    let fixture_path = fixtures.path_env();
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .env(SANDBOX_PASSTHROUGH, "1")
        .output()
        .expect("workspace registers");
    assert!(registered.status.success());
    let _ = create_session(home.path(), "agent-model");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut tui = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);
    submit_closeup_command(&mut master, &captured, baseline, "agent -m codex");
    wait_for_screen_since(&captured, baseline, "codex-ready-unique:");
    assert_spawns_settle(&fixtures.codex_count, 1);
    assert_eq!(fixtures.claude_spawns(), 0);
    assert!(quit_workspace(&mut master, &mut tui, &captured, baseline).success());

    stop_daemon(&home);
    drop(master);
    drop(slave);
    reader.join().unwrap();
}

/// 実 daemon・実 PTY 2 本: detach された background tab の process が exit したとき、
/// scope inventory lane **だけ**がそれを観測して tab を閉じ、foreground pane は流れ続ける。
///
/// background tab には `Attach` も `Resume` も送らないので、観測しても process は増えない
/// （[3. TUI#背景 observation lane](../document/03-tui.md)）。
/// 応答を止めた daemon が、出荷 TUI を固めないことの product 上の bound。
///
/// attach/input lane は以前 deadline を持たない生 socket で、`Input` を書いたあと daemon が
/// 答えなければ描画スレッドが無期限に停止した（#553）。lane は request ごとに
/// `TerminalLaneBudget` で armed になったので、SIGSTOP した daemon（＝accept も応答もしないが
/// socket は生きている、hung daemon そのものの形）に対しても、live pane へのキー入力・switch
/// overlay の描画・quit がすべて wall-clock で有界に戻る。修正前はこのテストが timeout する。
#[test]
fn real_pty_hung_daemon_bounds_redraw_and_quit_with_an_attached_pane() {
    /// 全体の wall-clock 上限。frame ごとの lane budget そのものは real socket + real clock の
    /// unit test（`a_hung_daemon_bounds_one_keystroke_and_resolves_it_by_ledger_query` ほか）が
    /// 押さえる。ここが固定するのは product 上の事実 —— quit が**有限時間で終わる**こと —— で、
    /// 修正前はここが無期限だった。frame 予算そのものの縮小は #551 の担当である。
    const QUIT_BOUND: Duration = Duration::from_secs(45);

    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("hung-daemon-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());

    let shell = fixture.path().join("fixture-shell");
    let spawn_count = fixture.path().join("shell-spawn-count");
    write_terminal_fixture(&shell, &spawn_count);
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("SHELL", &shell)
        .output()
        .expect("workspace registers with fixture login shell");
    assert!(registered.status.success());
    let _ = create_session(home.path(), "hung-daemon");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut tui = spawn_hop(&home, &workspace, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);
    submit_closeup_command(&mut master, &captured, baseline, "terminal open");
    wait_for_screen_since(&captured, baseline, "generic-ready-unique:");
    activate_selected_live_pane(&mut master, &captured, baseline);

    // The pane really is live and attached before the daemon is frozen, so the
    // quit below has a real subscription to release over the frozen lane rather
    // than nothing to do.
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "before-freeze",
        "generic-input:before-freeze",
    );
    // Leave the pane for Switch while the daemon still answers; bare Ctrl-Q
    // belongs to the PTY while the live terminal owns input.
    send(&mut master, b"\x0f\x0f");
    wait_for_screen_since(&captured, baseline, "[switch]");

    // SIGSTOP is the exact hung-daemon shape: the process answers nothing while
    // its listening socket and every established connection stay open, so only a
    // client-side deadline can end a wait on it.
    let daemon = daemon_pid(home.path());
    // SAFETY: `daemon` is the pid this test's own `DaemonHome` recorded, and the
    // call only suspends that process.
    assert_eq!(
        unsafe { libc::kill(libc::pid_t::try_from(daemon).unwrap(), libc::SIGSTOP) },
        0,
        "the fixture daemon could not be suspended"
    );

    // Quitting releases the attached pane's subscription over a lane that will
    // never answer. Reaching the confirmation frame proves the render loop kept
    // drawing, and the exit proves the release did not wait forever.
    let frozen_at = Instant::now();
    send(&mut master, b"\x11");
    wait_for_screen_since(&captured, baseline, "Leave this workspace?");
    send(&mut master, b"\r");
    let status =
        wait_with_timeout(&mut tui, QUIT_BOUND).expect("the TUI quits within a wall-clock bound");
    let elapsed = frozen_at.elapsed();

    // SAFETY: same pid, resumed so the fixture teardown can stop it normally.
    unsafe { libc::kill(libc::pid_t::try_from(daemon).unwrap(), libc::SIGCONT) };

    assert!(
        status.success(),
        "the TUI quit cleanly against a hung daemon"
    );
    assert!(
        elapsed < QUIT_BOUND,
        "redraw and quit stayed bounded against a hung daemon: {elapsed:?}"
    );

    drop(slave);
    drop(master);
    reader.join().unwrap();
    stop_daemon(&home);
}

#[test]
fn real_pty_background_terminal_exit_closes_its_tab_through_scope_inventory() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("background-exit-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());

    let shell = fixture.path().join("fixture-shell");
    let spawn_count = fixture.path().join("shell-spawn-count");
    write_terminal_fixture(&shell, &spawn_count);
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("SHELL", &shell)
        .output()
        .expect("workspace registers with fixture login shell");
    assert!(registered.status.success());
    let _ = create_session(home.path(), "background-exit");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    // The first shipping TUI launches one terminal through the Closeup command,
    // then quits. Its exact ref carries the launch scope the second terminal is
    // started in.
    let first_baseline = capture_len(&captured);
    let mut first = spawn_hop(&home, &workspace, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, first_baseline);
    submit_closeup_command(&mut master, &captured, first_baseline, "terminal open");
    wait_for_screen_since(&captured, first_baseline, "generic-ready-unique:");
    let (first_terminal, _) = generic_terminal_process(home.path());
    assert!(quit_workspace(&mut master, &mut first, &captured, first_baseline).success());

    // A second terminal in the same scope, launched by another real IPC client so
    // the next TUI open restores two tabs: one foreground, one detached.
    launch_generic_terminal(home.path(), &first_terminal);
    wait_for_file_lines(&spawn_count, 2);
    let processes = generic_terminal_processes(home.path(), 2);

    let baseline = capture_len(&captured);
    let mut tui = spawn_hop(&home, &workspace, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);
    activate_selected_live_pane(&mut master, &captured, baseline);
    wait_for_tab_count(&captured, baseline, 2);
    // The right pane replays the selected terminal, so the marker on screen names
    // the foreground process; the other one is the detached background tab.
    let foreground_pid = displayed_terminal_pid(&captured, baseline);
    let background_pid = processes
        .iter()
        .map(|(_, pid)| *pid)
        .find(|pid| *pid != foreground_pid)
        .expect("the second terminal is the background tab");

    // Kill the background terminal's process. Nothing in this TUI is attached to
    // it, so the bounded per-scope inventory observation is the only thing that
    // can make the exit visible.
    assert!(process_is_alive(background_pid));
    kill_process(background_pid);
    wait_for_tab_count(&captured, baseline, 1);

    // The foreground pane kept its own stream across that observation, and
    // observing a background tab never attached or respawned anything.
    activate_selected_live_pane(&mut master, &captured, baseline);
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "foreground-after-background-exit",
        "generic-input:foreground-after-background-exit",
    );
    assert_eq!(fs::read_to_string(&spawn_count).unwrap().lines().count(), 2);
    assert_eq!(displayed_terminal_pid(&captured, baseline), foreground_pid);

    assert!(quit_workspace(&mut master, &mut tui, &captured, baseline).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
}

/// #575 root-target separation, #576 drawer entry/input ownership, #577
/// root-Agent projection/intent, and #578 picker launch converge here through
/// the shipping composition rather than their reducer seams.
#[test]
#[allow(clippy::too_many_lines)] // One chronological multi-open PTY lifecycle is easier to audit intact.
fn real_pty_mixed_agents_keep_every_runtime_visible_across_reopen_without_respawn() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture_root = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("agent-tabs-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());

    let fixtures = AgentFixtures::new(fixture_root.path());
    fixtures.write();
    let codex_count = fixtures.codex_count.clone();
    let codex_argv = fixtures.codex_argv.clone();
    let claude_count = fixtures.claude_count.clone();
    let claude_argv = fixtures.claude_argv.clone();
    let fixture_path = fixtures.path_env();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .env(SANDBOX_PASSTHROUGH, "1")
        .output()
        .expect("workspace registers");
    assert!(registered.status.success());
    let (workspace_id, session_id) = create_session(home.path(), "mixed-scope");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    // First shipping TUI: open the root drawer from the real header button,
    // launch root Codex from the injected CLI picker, prove its PTY accepts
    // input, then close the drawer with the real key path and quit normally.
    // Two Claude runtimes are launched below by another real IPC client so the
    // next TUI open covers inventory-only deterministic append in both root and
    // managed-session scopes.
    let first_baseline = capture_len(&captured);
    let mut first = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, first_baseline);
    click_director_button(&mut master, &captured, first_baseline);
    wait_for_screen_since(&captured, first_baseline, "Director / Organization");
    send(&mut master, b"\x0fn");
    wait_for_screen_since(&captured, first_baseline, "↑↓: select");
    // The configured OpenAI default explicitly highlights installed Codex.
    // Confirm it through the picker. Replay/idempotency is asserted below from
    // the durable one-tab/one-spawn result across repeated TUI opens.
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, first_baseline, "codex-ready-unique:");
    assert_spawns_settle(&codex_count, 1);
    let first_intent = wait_for_agent_tabs(home.path(), 1);
    assert_eq!(first_intent.workspace_id, workspace_id);
    assert!(first_intent.dismissed.is_empty());
    assert_eq!(
        first_intent
            .targets
            .iter()
            .map(|target| target.tabs.len())
            .sum::<usize>(),
        1
    );
    let codex_terminal = first_intent.targets[0].tabs[0].terminal.clone();
    let first_pid = daemon_pid(home.path());
    let first_generation = daemon_generation(home.path());
    let initial_processes = agent_processes(home.path(), 1);
    let codex_pid = initial_processes
        .iter()
        .find(|(terminal, _)| terminal == &codex_terminal)
        .map(|(_, pid)| *pid)
        .expect("Codex TerminalRef has a live child PID");
    wait_for_screen_since(
        &captured,
        first_baseline,
        &format!("codex-ready-unique:{codex_pid}"),
    );
    send(&mut master, b"codex-initial\r");
    wait_for_screen_since(&captured, first_baseline, "codex-input:codex-initial");
    let root_codex_argv = fs::read_to_string(&codex_argv).unwrap();
    assert!(
        root_codex_argv.contains("--sandbox danger-full-access"),
        "{root_codex_argv}"
    );
    assert!(
        root_codex_argv.contains("--ask-for-approval never"),
        "{root_codex_argv}"
    );
    assert!(
        !root_codex_argv.contains("workspace-write"),
        "{root_codex_argv}"
    );
    assert!(
        !root_codex_argv.contains("--dangerously-bypass-approvals-and-sandbox"),
        "{root_codex_argv}"
    );
    assert!(
        !root_codex_argv.contains("--dangerously-bypass-hook-trust"),
        "{root_codex_argv}"
    );
    for hook in [
        "hooks.SessionStart",
        "hooks.UserPromptSubmit",
        "hooks.PreToolUse",
        "hooks.PostToolUse",
        "hooks.Stop",
        "hooks.SessionEnd",
    ] {
        assert!(root_codex_argv.contains(hook), "{hook}: {root_codex_argv}");
    }
    for hook in ["hooks.PermissionRequest", "hooks.Notification"] {
        assert!(!root_codex_argv.contains(hook), "{hook}: {root_codex_argv}");
    }
    assert!(
        !root_codex_argv.contains("agent-phase waiting"),
        "{root_codex_argv}"
    );
    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, first_baseline, "[switch]");
    let status = quit_from_switch(&mut master, &mut first, &captured, first_baseline);
    assert!(
        status.success(),
        "first TUI {status}: {}",
        String::from_utf8_lossy(&captured.lock().unwrap())
    );
    assert_eq!(daemon_pid(home.path()), first_pid);
    assert_eq!(daemon_generation(home.path()), first_generation);
    assert_eq!(agent_processes(home.path(), 1), initial_processes);
    let root_claude_terminal = launch_agent(home.path(), workspace_id, None, "claude");
    let session_claude_terminal =
        launch_agent(home.path(), workspace_id, Some(session_id), "claude");
    wait_for_file_lines(&claude_count, 2);
    // live 配線: 両 scope の Claude は `usagi claude-sandbox … -- claude` 経由で起動し、
    // `--settings` のフック JSON と scope 別 system prompt を受け取る。`guard-workspace` は両 scope
    // に配線され、root は OS sandbox と二重に repository mutation を拒否する。
    let launched_argv = fs::read_to_string(&claude_argv).unwrap();
    let launched: Vec<&str> = launched_argv.lines().collect();
    assert_eq!(launched.len(), 2, "{launched_argv}");
    assert!(
        launched.iter().all(|argv| {
            argv.contains("--settings")
                && argv.contains(r#""args":["agent-phase","running"]"#)
                && argv.matches("--append-system-prompt").count() == 1
        }),
        "{launched_argv}"
    );
    assert_eq!(
        launched
            .iter()
            .filter(|argv| argv.contains("root ディレクトリ（統括環境）"))
            .count(),
        1,
        "{launched_argv}"
    );
    assert_eq!(
        launched
            .iter()
            .filter(|argv| argv.contains("セッション専用の worktree"))
            .count(),
        1,
        "{launched_argv}"
    );
    assert_eq!(
        launched
            .iter()
            .filter(|argv| argv.contains("guard-workspace"))
            .count(),
        2,
        "{launched_argv}"
    );
    let first_processes = agent_processes(home.path(), 3);
    assert!(
        initial_processes
            .iter()
            .all(|process| first_processes.contains(process))
    );
    let process_pid = |terminal: &TerminalRef| {
        first_processes
            .iter()
            .find(|(candidate, _)| candidate == terminal)
            .map(|(_, pid)| *pid)
            .expect("Agent TerminalRef has a persisted child PID")
    };
    let root_claude_ready = format!("claude-ready-unique:{}", process_pid(&root_claude_terminal));
    let session_claude_ready = format!(
        "claude-ready-unique:{}",
        process_pid(&session_claude_terminal)
    );

    // Fresh open #1 restores saved Codex first, then appends both inventory-only
    // Claude runtimes. All order and selection mutations below go
    // through shipping TUI key handling; the fixture never mutates intent files.
    let reopened_baseline = capture_len(&captured);
    let mut reopened = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, reopened_baseline);
    wait_for_screen_since(&captured, reopened_baseline, &session_claude_ready);
    toggle_director_with_key(&mut master);
    wait_for_organization_conversations(&captured, reopened_baseline, 2);
    let observed = wait_for_agent_tabs(home.path(), 3);
    send(&mut master, b"\r");
    wait_for_screen_since(
        &captured,
        reopened_baseline,
        "Director / Organization / Console",
    );
    wait_for_screen_since(&captured, reopened_baseline, "codex-input:codex-initial");
    let codex = continuation_for(&observed, &codex_terminal);
    let root_claude = continuation_for(&observed, &root_claude_terminal);
    let session_claude = continuation_for(&observed, &session_claude_terminal);
    let target_state = |intent: &AgentTabIntent, target_session| {
        let target = intent
            .targets
            .iter()
            .find(|target| target.session_id == target_session)
            .expect("Agent target remains present");
        (
            target
                .tabs
                .iter()
                .map(|slot| slot.continuation)
                .collect::<Vec<_>>(),
            target.selected,
        )
    };
    let first_refs = observed
        .targets
        .iter()
        .flat_map(|target| &target.tabs)
        .map(|slot| (slot.continuation, slot.terminal.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(first_refs.len(), 3);

    send(&mut master, b"codex-one\r");
    wait_for_screen_since(&captured, reopened_baseline, "codex-input:codex-one");

    // Ctrl-O } moves the selected Codex after root Claude; Ctrl-O [ then
    // selects root Claude. The new foreground alone attaches and receives input.
    send(&mut master, b"\x0f}");
    send(&mut master, b"\x0f[");
    wait_for_screen_since(&captured, reopened_baseline, &root_claude_ready);
    send(&mut master, b"claude-root-one\r");
    wait_for_screen_since(&captured, reopened_baseline, "claude-input:claude-root-one");
    // With a live root Agent selected, the production classifier and frame-loop
    // make the picker the exclusive foreground owner. Ordinary bytes, bracketed
    // paste, and pane-control chords cannot reach or mutate the root Agent behind
    // it. Escape cancels only the picker; the next ordinary input reaches the PTY.
    // Director mode gives New both `Ctrl-O n` and `Ctrl-O Ctrl-N`; conversation
    // cycling uses `Ctrl-O [` / `Ctrl-O ]`.
    send(&mut master, b"\x0f\x0e");
    wait_for_screen_since(&captured, reopened_baseline, "↑↓: select");
    send(&mut master, b"picker-leak");
    send(&mut master, b"\x1b[200~paste-leak\nsecond-line\x1b[201~");
    send(&mut master, b"\x0fx\x0f]\x0fn\x0fv");
    send(&mut master, b"\x1b");
    wait_for_screen_absent_since(&captured, reopened_baseline, "↑↓: select");
    send(&mut master, b"after-picker\r");
    wait_for_screen_since(&captured, reopened_baseline, "claude-input:after-picker");
    let picker_screen = screen_since(&captured, reopened_baseline).unwrap_or_default();
    assert!(!picker_screen.contains("picker-leak"), "{picker_screen}");
    assert!(!picker_screen.contains("paste-leak"), "{picker_screen}");
    let ordered = wait_for_agent_intent(home.path(), |intent| {
        intent.targets.iter().any(|target| {
            target.session_id.is_none()
                && target.selected == Some(root_claude)
                && target
                    .tabs
                    .iter()
                    .map(|slot| slot.continuation)
                    .collect::<Vec<_>>()
                    == [root_claude, codex]
        })
    });
    assert!(ordered.dismissed.is_empty());
    // Leave Codex selected in the second slot. A fresh UI must therefore
    // restore durable selection rather than falling back to the first slot.
    send(&mut master, b"\x0f]");
    wait_for_screen_since(&captured, reopened_baseline, "codex-input:codex-one");
    let _ = wait_for_agent_intent(home.path(), |intent| {
        intent.targets.iter().any(|target| {
            target.session_id.is_none()
                && target.selected == Some(codex)
                && target
                    .tabs
                    .iter()
                    .map(|slot| slot.continuation)
                    .collect::<Vec<_>>()
                    == [root_claude, codex]
        })
    });

    // Close the drawer to restore Switch, then enter the managed session. Only
    // its selected Claude attaches. The dedicated close-chord E2E below owns
    // Agent termination; this lifecycle test keeps all three runtimes alive so
    // its later reopen and process-identity assertions remain independent.
    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, reopened_baseline, "[switch]");
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, reopened_baseline, "[closeup]");
    wait_for_screen_since(&captured, reopened_baseline, &session_claude_ready);
    send(&mut master, b"claude-session-one\r");
    wait_for_screen_since(
        &captured,
        reopened_baseline,
        "claude-input:claude-session-one",
    );

    assert!(read_agent_intent(home.path()).dismissed.is_empty());
    send(&mut master, b"claude-session-still-visible\r");
    wait_for_screen_since(
        &captured,
        reopened_baseline,
        // Director narrows this PTY to the left-hand band while both surfaces
        // coexist, so retained output may keep a hard wrap after the drawer
        // closes. The prefix still proves the complete command reached Claude.
        "claude-input:claude-session-still-visibl",
    );
    let status = quit_workspace(&mut master, &mut reopened, &captured, reopened_baseline);
    assert!(
        status.success(),
        "normal reopen quit {status}: {}",
        String::from_utf8_lossy(&captured.lock().unwrap())
    );

    // Fresh open #2 proves persisted root order/selection by replaying Codex
    // from the second slot. The managed-session Agent remains directly visible
    // without a reopen command, launch, or resume request.
    let reopened_for_kill_baseline = capture_len(&captured);
    let mut reopened_for_kill =
        spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, reopened_for_kill_baseline);
    wait_for_screen_since(&captured, reopened_for_kill_baseline, &session_claude_ready);
    toggle_director_with_key(&mut master);
    wait_for_organization_conversations(&captured, reopened_for_kill_baseline, 2);
    send(&mut master, b"\r");
    wait_for_screen_since(
        &captured,
        reopened_for_kill_baseline,
        "Director / Organization / Console",
    );
    wait_for_screen_since(
        &captured,
        reopened_for_kill_baseline,
        "codex-input:codex-one",
    );
    // Reorder the restored selected tab once in each direction. The first
    // persisted result is possible only if the fresh UI projected the saved
    // [root Claude, Codex] order; the second restores that durable order.
    send(&mut master, b"\x0f{");
    let _ = wait_for_agent_intent(home.path(), |intent| {
        intent.targets.iter().any(|target| {
            target.session_id.is_none()
                && target
                    .tabs
                    .iter()
                    .map(|slot| slot.continuation)
                    .collect::<Vec<_>>()
                    == [codex, root_claude]
                && target.selected == Some(codex)
        })
    });
    send(&mut master, b"\x0f}");
    let _ = wait_for_agent_intent(home.path(), |intent| {
        intent.targets.iter().any(|target| {
            target.session_id.is_none()
                && target.selected == Some(codex)
                && target
                    .tabs
                    .iter()
                    .map(|slot| slot.continuation)
                    .collect::<Vec<_>>()
                    == [root_claude, codex]
        })
    });
    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, reopened_for_kill_baseline, "[switch]");
    send(&mut master, b"\r");
    wait_for_screen_since(
        &captured,
        reopened_for_kill_baseline,
        "claude-input:claude-session-still-visibl",
    );
    send(&mut master, b"claude-session-reopened\r");
    wait_for_screen_since(
        &captured,
        reopened_for_kill_baseline,
        "claude-input:claude-session-reopened",
    );
    let reopened_intent = wait_for_agent_intent(home.path(), |intent| intent.dismissed.is_empty());
    assert_eq!(
        target_state(&reopened_intent, None),
        (vec![root_claude, codex], Some(codex))
    );
    assert_eq!(
        target_state(&reopened_intent, Some(session_id)),
        (vec![session_claude], None)
    );
    let reopened_refs = reopened_intent
        .targets
        .iter()
        .flat_map(|target| &target.tabs)
        .map(|slot| (slot.continuation, slot.terminal.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(reopened_refs, first_refs);

    // Kill only the shipping TUI while its session Agent is foreground. The
    // daemon and every provider process must survive the abrupt client loss.
    reopened_for_kill.kill().unwrap();
    let killed = reopened_for_kill.wait().unwrap();
    assert_eq!(killed.signal(), Some(libc::SIGKILL));
    assert_eq!(daemon_pid(home.path()), first_pid);
    assert_eq!(daemon_generation(home.path()), first_generation);
    assert_eq!(agent_processes(home.path(), 3), first_processes);

    // Fresh open after SIGKILL waits for the root replay (the async restore
    // completion fence) before interacting, then switches to the session and
    // proves retained output plus new input on the same PTY.
    let after_kill_baseline = capture_len(&captured);
    let mut after_kill = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, after_kill_baseline);
    wait_for_screen_since(
        &captured,
        after_kill_baseline,
        "claude-input:claude-session-reopened",
    );
    toggle_director_with_key(&mut master);
    wait_for_organization_conversations(&captured, after_kill_baseline, 2);
    send(&mut master, b"\r");
    wait_for_screen_since(
        &captured,
        after_kill_baseline,
        "Director / Organization / Console",
    );
    wait_for_screen_since(&captured, after_kill_baseline, "codex-input:codex-one");
    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, after_kill_baseline, "[switch]");
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, after_kill_baseline, "[closeup]");
    wait_for_screen_since(
        &captured,
        after_kill_baseline,
        "claude-input:claude-session-reopened",
    );
    send(&mut master, b"claude-session-after-kill\r");
    wait_for_screen_since(
        &captured,
        after_kill_baseline,
        "claude-input:claude-session-after-kill",
    );
    assert!(
        quit_workspace(&mut master, &mut after_kill, &captured, after_kill_baseline,).success()
    );

    // A second fresh reopen retains the post-kill output and still addresses
    // the same daemon-owned terminal rather than replaying a launch intent.
    let second_reopen_baseline = capture_len(&captured);
    let mut second_reopen = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, second_reopen_baseline);
    wait_for_screen_since(
        &captured,
        second_reopen_baseline,
        "claude-input:claude-session-after-kill",
    );
    toggle_director_with_key(&mut master);
    wait_for_organization_conversations(&captured, second_reopen_baseline, 2);
    send(&mut master, b"\r");
    wait_for_screen_since(
        &captured,
        second_reopen_baseline,
        "Director / Organization / Console",
    );
    wait_for_screen_since(&captured, second_reopen_baseline, "codex-input:codex-one");
    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, second_reopen_baseline, "[switch]");
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, second_reopen_baseline, "[closeup]");
    wait_for_screen_since(
        &captured,
        second_reopen_baseline,
        "claude-input:claude-session-after-kill",
    );
    send(&mut master, b"claude-session-second-reopen\r");
    wait_for_screen_since(
        &captured,
        second_reopen_baseline,
        "claude-input:claude-session-second-reopen",
    );
    assert!(
        quit_workspace(
            &mut master,
            &mut second_reopen,
            &captured,
            second_reopen_baseline,
        )
        .success()
    );

    let final_intent = read_agent_intent(home.path());
    assert!(final_intent.dismissed.is_empty());
    assert_eq!(
        target_state(&final_intent, None),
        (vec![root_claude, codex], Some(codex))
    );
    assert_eq!(
        target_state(&final_intent, Some(session_id)),
        (vec![session_claude], None)
    );
    let final_refs = final_intent
        .targets
        .iter()
        .flat_map(|target| &target.tabs)
        .map(|slot| (slot.continuation, slot.terminal.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(final_refs, first_refs, "TerminalRef changed");
    assert_eq!(daemon_pid(home.path()), first_pid, "daemon PID changed");
    assert_eq!(
        daemon_generation(home.path()),
        first_generation,
        "daemon generation changed"
    );
    assert_eq!(
        agent_processes(home.path(), 3),
        first_processes,
        "Agent process PID changed"
    );
    assert_eq!(fs::read_to_string(&codex_count).unwrap().lines().count(), 1);
    assert_eq!(
        fs::read_to_string(&claude_count).unwrap().lines().count(),
        2
    );

    drop(slave);
    drop(master);
    reader.join().unwrap();
}

/// The shipping TUI maps the documented leader + Ctrl-X chord to the same EOT
/// as Ctrl-D for a live Agent. The daemon-owned tab remains until that process
/// really exits, then the ordinary exit observation removes it without writing
/// client-side dismissal intent.
#[test]
fn real_pty_close_chord_exits_the_focused_live_agent() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture_root = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("agent-close-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());
    let fixtures = AgentFixtures::new(fixture_root.path());
    fixtures.write();
    let fixture_path = fixtures.path_env();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .env(SANDBOX_PASSTHROUGH, "1")
        .output()
        .expect("workspace registers");
    assert!(registered.status.success());
    let (workspace_id, session_id) = create_session(home.path(), "agent-close");
    let terminal = launch_agent(home.path(), workspace_id, Some(session_id), "claude");
    wait_for_file_lines(&fixtures.claude_count, 1);
    let process = agent_process_for(&agent_processes(home.path(), 1), &terminal);

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut tui = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);
    // Plain `?` is the discoverable shortcut on Switch, and the same key
    // dismisses Help without leaking through to the workspace underneath it.
    send(&mut master, b"?");
    wait_for_screen_since(&captured, baseline, "Keyboard help · Workspace switch");
    send(&mut master, b"?");
    wait_for_screen_absent_since(&captured, baseline, "Keyboard help · Workspace switch");
    let intent = wait_for_agent_tabs(home.path(), 1);
    assert!(intent.dismissed.is_empty());
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "[closeup]");
    wait_for_screen_since(
        &captured,
        baseline,
        &format!("claude-ready-unique:{process}"),
    );
    send(&mut master, b"before-agent-close\r");
    wait_for_screen_since(&captured, baseline, "claude-input:before-agent-close");

    // The documented Ctrl-O ? chord opens keyboard shortcuts over a live Agent
    // and exclusively owns input; text typed behind it never reaches the PTY.
    send(&mut master, b"\x0f?");
    wait_for_screen_since(&captured, baseline, "Keyboard help · Live terminal");
    wait_for_screen_since(&captured, baseline, "Ctrl-O [ / ]");
    send(&mut master, b"help-leak");
    send(&mut master, b"\x0f?");
    wait_for_screen_absent_since(&captured, baseline, "Keyboard help · Live terminal");
    send(&mut master, b"after-help\r");
    wait_for_screen_since(&captured, baseline, "claude-input:after-help");
    let help_screen = screen_since(&captured, baseline).unwrap_or_default();
    assert!(!help_screen.contains("help-leak"), "{help_screen}");

    // Ctrl-O followed by the raw Ctrl-X byte is the exact chord users press.
    send(&mut master, b"\x0f\x18");
    wait_for_dead_processes(&[process]);
    assert_eq!(
        agent_processes(home.path(), 0),
        [] as [(TerminalRef, u64); 0]
    );
    assert!(read_agent_intent(home.path()).dismissed.is_empty());
    assert_eq!(
        fixtures.claude_spawns(),
        1,
        "close must not respawn the Agent"
    );

    // Tab cleanup can trail the observed process exit, leaving either the
    // Closeup action modal or the exited pane in front. The explicit navigation
    // chord returns both Closeup surfaces to Switch before the ordinary quit.
    assert!(quit_workspace(&mut master, &mut tui, &captured, baseline).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
}

/// One live Agent process identity for `terminal`, or a panic naming the snapshot.
fn agent_process_for(processes: &[(TerminalRef, u64)], terminal: &TerminalRef) -> u64 {
    processes
        .iter()
        .find(|(candidate, _)| candidate == terminal)
        .map(|(_, pid)| *pid)
        .expect("Agent TerminalRef has a live child PID")
}

/// #544: cold restart 後の interrupted tab を、実 PTY 上の shipping TUI と実キー入力だけで
/// resume する product E2E。
///
/// `tests/agent_ipc_e2e.rs` の cold-restart flow は shipping TUI の reducer を直接呼ぶ。ここは
/// TUI binary を実 PTY で起動し、tab 選択 / `Ctrl-O r` / `Ctrl-O Ctrl-X` の実キー入力だけで操作して、
/// 次を process 境界で押さえる。
///
/// * root と managed session の history が distinct な tab として描画され、label は closed
///   vocabulary（`Claude (interrupted)` / `Codex (interrupted)` / `Agent (interrupted)`）だけである。
/// * fresh start・TUI open・inventory・interrupted tab close・reconnect は provider を 1 度も起動しない。
///   provider を起動するのは interrupted tab の明示選択または `Ctrl-O r` の retry だけである。
/// * interrupted tab close は exact lineage を永続化し、inventory refresh と TUI reopen でも復活しない。
/// * `Ctrl-O r` の 2 連打が daemon operation 1 件・child spawn 1 件・live tab 1 枚へ
///   収束し、resume argv が exact な provider session ID を運ぶ。選ばなかった lineage は変わらない。
/// * provider が使えない間の選択 resume は tab を interrupted のまま残し、`Ctrl-O r` の retry が成功する。
/// * provider ID・argv・cwd・transcript は描画 frame と log（同じ PTY へ落ちる stderr）に出ない。
#[test]
#[allow(clippy::too_many_lines)] // 1 本の cold-restart product flow を時系列のまま検証する。
fn real_pty_cold_restart_resumes_or_dismisses_only_the_selected_interrupted_tab_from_real_keys() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture_root = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("agent-resume-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());

    let fixtures = AgentFixtures::new(fixture_root.path());
    fixtures.write();
    let fixture_path = fixtures.path_env();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .env(SANDBOX_PASSTHROUGH, "1")
        .output()
        .expect("workspace registers");
    assert!(registered.status.success());
    let (workspace_id, session_id) = create_session(home.path(), "resume-scope");

    // Three conversation lineages: two histories in the workspace-root scope (one
    // per provider) and one in a managed session. Mixed provider and several
    // histories inside one scope must stay separate tabs.
    let codex_terminal = launch_agent(home.path(), workspace_id, None, "codex");
    let root_claude_terminal = launch_agent(home.path(), workspace_id, None, "claude");
    let session_claude_terminal =
        launch_agent(home.path(), workspace_id, Some(session_id), "claude");
    wait_for_file_lines(&fixtures.codex_count, 1);
    wait_for_file_lines(&fixtures.claude_count, 2);

    // Claude's provider-native ID comes from SessionStart and therefore does not
    // enter initial argv. An exact resume later reuses that ID with `--resume`.
    let launch_argv = fixtures.claude_launch_argv();
    assert_eq!(launch_argv.len(), 2, "{launch_argv:?}");
    assert!(
        launch_argv
            .iter()
            .all(|argv| !argv.contains("--session-id"))
    );
    let root_claude_id = CLAUDE_ROOT_LINEAGE;
    let session_claude_id = CLAUDE_SESSION_LINEAGE;
    let secrets = [
        CODEX_LINEAGE,
        CODEX_TRANSCRIPT,
        CODEX_CAPTURED_CWD,
        root_claude_id,
        session_claude_id,
        "--session-id",
        "--resume",
        "hook_event_name",
        "--dangerously-bypass-hook-trust",
        "guard-workspace",
        "claude-sandbox",
    ];

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    // ── 1. The shipping TUI observes all three runtimes and persists #506 tab
    // intent, so the cold restart has durable display intent to restore from.
    let seed_baseline = capture_len(&captured);
    let mut seed = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, seed_baseline);
    let intent = wait_for_agent_tabs(home.path(), 3);
    assert_eq!(intent.workspace_id, workspace_id);
    assert!(intent.dismissed.is_empty());
    let codex = continuation_for(&intent, &codex_terminal);
    let root_claude = continuation_for(&intent, &root_claude_terminal);
    let session_claude = continuation_for(&intent, &session_claude_terminal);
    assert_eq!(
        std::collections::BTreeSet::from([codex, root_claude, session_claude]).len(),
        3,
        "each conversation keeps its own lineage"
    );
    let seeded = agent_processes(home.path(), 3);
    let doomed = [
        agent_process_for(&seeded, &codex_terminal),
        agent_process_for(&seeded, &root_claude_terminal),
        agent_process_for(&seeded, &session_claude_terminal),
    ];
    assert!(
        quit_from_switch(&mut master, &mut seed, &captured, seed_baseline).success(),
        "seeding TUI quits normally"
    );

    // ── 2. A cold failure: SIGKILL, not a `daemon stop` that retires live
    // resources. Every old PTY is genuinely gone before anything restarts.
    let (killed_daemon, killed_generation) = sigkill_daemon(home.path());
    wait_for_dead_processes(&doomed);

    // ── 3. A fresh daemon (ordinary client bootstrap) plus a fresh TUI on the real
    // PTY. Both histories of the root scope are distinct interrupted tabs, and no
    // provider ran: not for the restart, not for the open, not for the inventory.
    let cold_baseline = capture_len(&captured);
    let mut cold = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, cold_baseline);
    toggle_director_with_key(&mut master);
    // Wait for the fresh daemon inventory to replace stale live intent with
    // provider-safe interrupted history before selecting an Organization row.
    wait_for_screen_since(&captured, cold_baseline, "Codex (interrupted)");
    select_organization_conversation_by_label(
        &mut master,
        &captured,
        cold_baseline,
        "Codex (interrupted)",
    );
    select_organization_conversation_by_label(
        &mut master,
        &captured,
        cold_baseline,
        "Claude (interrupted)",
    );
    let fresh_daemon = daemon_pid(home.path());
    let fresh_generation = daemon_generation(home.path());
    assert_ne!(
        fresh_daemon, killed_daemon,
        "the daemon must be a new process"
    );
    assert_ne!(fresh_generation, killed_generation);
    assert!(
        agent_processes(home.path(), 0).is_empty(),
        "no old PTY may be restored as a live Agent"
    );
    assert_eq!(fixtures.codex_spawns(), 1);
    assert_eq!(fixtures.claude_spawns(), 2);
    let cold_screen = screen_since(&captured, cold_baseline).unwrap_or_default();
    // Every rendered `(interrupted)` belongs to the closed provider vocabulary.
    let safe_labels = [
        "Claude (interrupted)",
        "Codex (interrupted)",
        "Agent (interrupted)",
    ]
    .iter()
    .map(|label| cold_screen.matches(label).count())
    .sum::<usize>();
    assert_eq!(cold_screen.matches("(interrupted)").count(), safe_labels);
    assert_no_sensitive_output(&captured, cold_baseline, &secrets);

    // ── 4. The root drawer is already open. Select the Codex history with real
    // keys and press `Ctrl-O r` twice. The double activation must converge onto
    // one operation, one child, and one live tab for that lineage alone.
    open_conversation_console_by_label(
        &mut master,
        &captured,
        cold_baseline,
        "Codex (interrupted)",
    );
    wait_for_screen_since(
        &captured,
        cold_baseline,
        "This conversation was interrupted",
    );
    send(&mut master, b"\x0fr");
    send(&mut master, b"\x0fr");
    assert_spawns_settle(&fixtures.codex_count, 2);
    let resumed_codex = agent_processes(home.path(), 1);
    let (resumed_codex_terminal, resumed_codex_pid) = resumed_codex[0].clone();
    assert!(
        !resumed_codex_terminal.fences(&codex_terminal),
        "an explicit resume must create a new terminal incarnation"
    );
    assert_eq!(
        resumed_codex_terminal.session_id, None,
        "the root lineage resumes in the root scope"
    );
    assert!(!doomed.contains(&resumed_codex_pid));
    wait_for_screen_since(
        &captured,
        cold_baseline,
        &format!("codex-resumed-unique:{resumed_codex_pid}"),
    );
    // The resume argv carries the exact provider session ID the production
    // structured capture retained — in the fixture's file, never on the screen.
    let codex_argv = fixtures.codex_launch_argv();
    assert_eq!(codex_argv.len(), 2, "{codex_argv:?}");
    assert!(!codex_argv[0].contains(CODEX_LINEAGE), "{codex_argv:?}");
    assert!(
        codex_argv[1].contains(&format!("resume {CODEX_LINEAGE}")),
        "{codex_argv:?}"
    );
    // The retained conversation accepts live input on its replacement PTY.
    send(&mut master, b"codex-after-resume\r");
    wait_for_screen_since(&captured, cold_baseline, "codex-input:codex-after-resume");
    // The lineages that were not selected are untouched.
    assert_eq!(fixtures.claude_spawns(), 2);
    let after_codex = screen_since(&captured, cold_baseline).unwrap_or_default();
    assert!(
        !after_codex.contains("Codex (interrupted)"),
        "{after_codex}"
    );
    // Console の親である Organization に戻り、別の Director を選ぶ。
    send(&mut master, b"\x0f\x02");
    wait_for_screen_absent_since(
        &captured,
        cold_baseline,
        "Director / Organization / Console",
    );
    open_conversation_console_by_label(
        &mut master,
        &captured,
        cold_baseline,
        "Claude (interrupted)",
    );
    // ── 5. A resume that the daemon refuses (the provider CLI is unavailable)
    // leaves the tab interrupted with the daemon's actionable reason and spawns nothing; the
    // explicit retry then succeeds against the same lineage.
    let hidden = fixtures.bin.join("claude.unavailable");
    fs::rename(fixtures.bin.join("claude"), &hidden).unwrap();
    send(&mut master, b"\x0fr");
    wait_for_screen_since(&captured, cold_baseline, "agent CLI is not installed");
    assert_eq!(
        fixtures.claude_spawns(),
        2,
        "a refused resume must not spawn a provider"
    );
    let refused = screen_since(&captured, cold_baseline).unwrap_or_default();
    assert!(
        refused.contains("Director / Organization / Console"),
        "{refused}"
    );

    fs::rename(&hidden, fixtures.bin.join("claude")).unwrap();
    send(&mut master, b"\x0fr");
    assert_spawns_settle(&fixtures.claude_count, 3);
    let resumed_root = agent_processes(home.path(), 2);
    let (resumed_root_claude_terminal, resumed_root_claude_pid) = resumed_root
        .iter()
        .find(|(terminal, _)| terminal != &resumed_codex_terminal)
        .cloned()
        .expect("the retried resume produced a second live Agent");
    assert!(!resumed_root_claude_terminal.fences(&root_claude_terminal));
    assert_eq!(resumed_root_claude_terminal.session_id, None);
    wait_for_screen_since(
        &captured,
        cold_baseline,
        &format!("claude-resumed-unique:{resumed_root_claude_pid}"),
    );
    let root_resume_argv = fixtures.claude_launch_argv();
    assert!(
        root_resume_argv[2].contains(&format!("--resume {root_claude_id}")),
        "{root_resume_argv:?}"
    );
    assert_eq!(
        root_resume_argv[2]
            .matches("--append-system-prompt")
            .count(),
        1,
        "{root_resume_argv:?}"
    );
    assert!(
        root_resume_argv[2].contains("root ディレクトリ（統括環境）"),
        "{root_resume_argv:?}"
    );
    send(&mut master, b"claude-root-after-resume\r");
    wait_for_screen_since(
        &captured,
        cold_baseline,
        "claude-input:claude-root-after-resume",
    );

    // ── 6. Remove the managed-session history with the semantic Ctrl-O Ctrl-X
    // chord. There is no live PTY to terminate, so this persists the exact
    // lineage dismissal and closes only that tab without starting a provider.
    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, cold_baseline, "[switch]");
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, cold_baseline, "[closeup]");
    select_tab_by_label(
        &mut master,
        &captured,
        cold_baseline,
        "Claude (interrupted) [Manual]",
    );
    send(&mut master, b"\x0f\x18");
    let dismissed = wait_for_agent_intent(home.path(), |intent| {
        intent.dismissed.contains(&session_claude)
    });
    assert_eq!(dismissed.dismissed, [session_claude].into());
    wait_for_screen_absent_since(&captured, cold_baseline, "Claude (interrupted)");
    assert_eq!(
        fixtures.claude_spawns(),
        3,
        "closing a history tab must not spawn a provider"
    );

    // ── 7. Reconnect: both resumed root conversations stay live, while the
    // dismissed managed history remains absent and no provider is added.
    assert!(
        quit_workspace(&mut master, &mut cold, &captured, cold_baseline).success(),
        "the resumed TUI quits normally"
    );
    let reconnect_baseline = capture_len(&captured);
    let mut reconnected = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, reconnect_baseline);
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, reconnect_baseline, "[closeup]");
    wait_for_screen_absent_since(&captured, reconnect_baseline, "Claude (interrupted)");
    let reconnected_screen = screen_since(&captured, reconnect_baseline).unwrap_or_default();
    assert!(
        !reconnected_screen.contains("(interrupted)"),
        "every lineage converged onto its live replacement: {reconnected_screen}"
    );
    assert_eq!(fixtures.codex_spawns(), 2);
    assert_eq!(fixtures.claude_spawns(), 3);
    assert_eq!(daemon_pid(home.path()), fresh_daemon, "daemon PID changed");
    assert_eq!(
        daemon_generation(home.path()),
        fresh_generation,
        "daemon generation changed"
    );
    assert_eq!(
        agent_processes(home.path(), 2),
        resumed_root,
        "reconnect must not replace any Agent process"
    );
    assert!(
        quit_workspace(&mut master, &mut reconnected, &captured, reconnect_baseline,).success()
    );

    // Nothing in the whole cold-restart flow put a provider-native ID, argv,
    // captured cwd, or transcript path on the terminal — frame or log.
    assert_no_sensitive_output(&captured, cold_baseline, &secrets);

    // The replacement daemon was bootstrapped by a client running on this PTY, so
    // retire it explicitly before the pair closes: a daemon that outlived the test
    // while holding an inherited descriptor would leave the reader without EOF.
    stop_daemon(&home);
    drop(slave);
    drop(master);
    reader.join().unwrap();
}

#[test]
fn real_pty_empty_workspace_drawer_is_safe_without_agent_clis_at_narrow_width() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let empty_bin = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("empty-drawer-workspace");
    fs::create_dir(&workspace).unwrap();
    let fixture_path = format!("{}:/usr/bin:/bin", empty_bin.path().display());

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .output()
        .expect("empty workspace registers");
    assert!(registered.status.success());

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));
    let baseline = capture_len(&captured);
    let mut tui = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);

    toggle_director_with_key(&mut master);
    wait_for_screen_since(&captured, baseline, "No conversations yet");
    // New is a route-local picker rather than a bottom input bar. With no
    // installed providers it owns the empty state and remains non-launchable.
    send(&mut master, b"\x0fn");
    wait_for_screen_since(&captured, baseline, "No Agent CLI installed");
    assert_eq!(
        agent_processes(home.path(), 0),
        [] as [(TerminalRef, u64); 0]
    );

    // The drawer falls back to full width below its normal minimum and keeps
    // ownership of global input. Ctrl-Q therefore cannot leak through and open
    // the workspace-leave confirmation behind it.
    resize_pty(&master, 70, 16).unwrap();
    // Replaying the captured stream into the resized grid makes the new header
    // position observable and avoids racing the click against the resize frame.
    wait_for_screen_since_at_size(&captured, baseline, 16, 70, "[ ♛ Director ]");
    send(&mut master, b"x");
    wait_for_screen_since_at_size(&captured, baseline, 16, 70, "No Agent CLI installed");
    send(&mut master, b"\x11");
    thread::sleep(Duration::from_millis(200));
    let narrow = screen_since_at_size(&captured, baseline, 16, 70).unwrap_or_default();
    assert!(narrow.contains("♛ Director"), "{narrow}");
    assert!(!narrow.contains("Leave this workspace?"), "{narrow}");

    // The workspace header remains above the full-width drawer, and its
    // Director button closes even while the empty picker owns all other input.
    click_visible_label_at_size(&mut master, &captured, baseline, 16, 70, "[ ♛ Director ]");
    wait_for_screen_absent_since_at_size(&captured, baseline, 16, 70, "No Agent CLI installed");
    send(&mut master, b"\x11");
    wait_for_screen_since(&captured, baseline, "Leave this workspace?");
    send(&mut master, b"\r");
    assert!(
        wait_with_timeout(&mut tui, Duration::from_secs(10))
            .unwrap()
            .success()
    );

    drop(slave);
    drop(master);
    reader.join().unwrap();
}

/// The production records every retained owner shard holds.
///
/// The durable runtime state is one document per owner generation now, and each
/// record travels as the opaque payload of its shard resource (#562). Reading them
/// back gives the tests the same record list the whole-snapshot stores used to
/// hold.
fn durable_records(data_dir: &Path) -> Vec<serde_json::Value> {
    let shards = data_dir.join("daemon").join("shards");
    let Ok(entries) = fs::read_dir(&shards) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(resources) = document["resources"].as_array() else {
            continue;
        };
        records.extend(resources.iter().filter_map(|resource| {
            serde_json::from_str::<serde_json::Value>(resource["payload"].as_str()?).ok()
        }));
    }
    records
}

/// 指示モードで root Agent の出力を遡る。
///
/// scroll offset は live bottom からの行数で保持するため、遡っている間に Agent が
/// 出力すると窓が前へ滑り、読んでいた行が消えていた（live Agent は常に出力するので
/// 「指示モードでスクロールできない」ように見える）。scroll 中は追記行を offset へ
/// 足し戻して同じ行を保持し、`Ctrl-O End` で live bottom へ戻すと追従を再開することを
/// 実 PTY で固定する。
#[test]
fn real_pty_director_drawer_holds_scrolled_rows_while_the_root_agent_writes() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture_root = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("drawer-scroll-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());
    let fixtures = AgentFixtures::new(fixture_root.path());
    fixtures.write();
    let fixture_path = fixtures.path_env();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .env(SANDBOX_PASSTHROUGH, "1")
        .output()
        .expect("workspace registers");
    assert!(registered.status.success());
    let (workspace_id, _session) = create_session(home.path(), "drawer-scroll");
    let _root = launch_agent(home.path(), workspace_id, None, "claude");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));
    let baseline = capture_len(&captured);
    let mut tui = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);

    // The root conversation is restored into Organization. Enter moves to its
    // Console, which then owns ordinary PTY input.
    toggle_director_with_key(&mut master);
    wait_for_organization_conversations(&captured, baseline, 1);
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "Director / Organization / Console");
    wait_for_screen_since(&captured, baseline, "claude-ready-unique:");

    // Fill the 16-row drawer viewport well past its retained window.
    for line in 1..=30 {
        send(&mut master, format!("mark-{line:02}\r").as_bytes());
    }
    wait_for_screen_since(&captured, baseline, "claude-input:mark-30");

    // Scroll back with the mouse wheel over the drawer, then with the key chord.
    for _ in 0..6 {
        let before = capture_len(&captured);
        send(&mut master, b"\x1b[<64;70;13M");
        wait_for_capture_advance(&captured, before, Duration::from_millis(60));
    }
    send(&mut master, b"\x0f\x1b[A");
    send(&mut master, b"\x0f\x1b[A");
    wait_for_screen_absent_since(&captured, baseline, "claude-input:mark-30");
    let scrolled = screen_since(&captured, baseline).unwrap_or_default();
    // The topmost echoed mark now on screen is the row the appended output below
    // would push off the top if the offset kept measuring from the live bottom.
    // Reading it from the frame keeps the assertion independent of how many
    // wheel events the PTY coalesced.
    let top_mark = scrolled
        .lines()
        .find_map(|line| line.split("claude-input:").nth(1))
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the scrolled drawer shows an echoed mark")
        .to_owned();
    assert!(top_mark.as_str() < "mark-27", "{top_mark}: {scrolled}");

    // The Agent keeps writing while the reader is scrolled back. The rows on
    // screen must not slide away underneath them.
    for line in 31..=34 {
        send(&mut master, format!("mark-{line:02}\r").as_bytes());
    }
    wait_for_file_lines(&fixtures.claude_inputs, 34);
    // Give the daemon->TUI output path a full frame window after the fixture
    // recorded `mark-34` so we observe whether the viewport erroneously jumps.
    thread::sleep(Duration::from_millis(150));
    let held = screen_since(&captured, baseline).unwrap_or_default();
    assert!(held.contains(&format!("claude-input:{top_mark}")), "{held}");
    assert!(!held.contains("claude-input:mark-34"), "{held}");

    // `Ctrl-O End` returns to the live bottom in one step and follows again.
    send(&mut master, b"\x0f\x1b[F");
    wait_for_screen_since(&captured, baseline, "claude-input:mark-34");

    send(&mut master, b"\x0f\x07");
    wait_for_screen_since(&captured, baseline, "[switch]");
    let status = quit_from_switch(&mut master, &mut tui, &captured, baseline);
    assert!(
        status.success(),
        "{status}: {}",
        String::from_utf8_lossy(&captured.lock().unwrap())
    );
    stop_daemon(&home);
    drop(slave);
    drop(master);
    reader.join().unwrap();
}

#[test]
fn real_pty_git_diff_modal_opens_switches_mode_and_closes() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = roots.path().join("diff-modal-workspace");
    fs::create_dir(&workspace).unwrap();

    git(&workspace, &["init", "-b", "main"]);
    git(&workspace, &["config", "user.name", "Test"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    fs::write(workspace.join("tracked.txt"), "base-line\n").unwrap();
    git(&workspace, &["add", "tracked.txt"]);
    git(&workspace, &["commit", "-m", "initial"]);

    git(&workspace, &["checkout", "-b", "feature"]);
    fs::write(workspace.join("tracked.txt"), "base-line\nbranch-line\n").unwrap();
    git(&workspace, &["commit", "-am", "feature commit"]);

    fs::write(
        workspace.join("tracked.txt"),
        "base-line\nbranch-line\nworking-line\n",
    )
    .unwrap();
    fs::write(workspace.join("fresh.txt"), "untracked-line\n").unwrap();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .output()
        .expect("workspace registers before the TUI opens it");
    assert!(registered.status.success());

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut child = spawn_hop(&home, &workspace, &slave).expect("TUI starts on the PTY");
    open_registered_workspace(&mut master, &captured, baseline);

    // Open Git diff modal via Ctrl-O u and verify Working tree file list + untracked file.
    send(&mut master, b"\x0fu");
    wait_for_screen_since(&captured, baseline, "Git diff");
    wait_for_screen_since(&captured, baseline, "tracked.txt");
    wait_for_screen_since(&captured, baseline, "fresh.txt");

    // Focus the patch pane via Tab and inspect the working-tree hunk.
    send(&mut master, b"\t");
    wait_for_screen_since(&captured, baseline, "+working-line");

    // Toggle to vs base and verify merge-base diff against refs/heads/main.
    send(&mut master, b"b");
    wait_for_screen_since(&captured, baseline, "[vs refs/heads/main]");
    wait_for_screen_since(&captured, baseline, "+branch-line");

    // Close modal cleanly and quit.
    send(&mut master, b"q");
    wait_for_screen_absent_since(&captured, baseline, "Tab focus");
    assert!(quit_from_switch(&mut master, &mut child, &captured, baseline).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
    stop_daemon(&home);
}

#[test]
fn real_pty_session_overview_shows_the_shared_change_and_closes() {
    let _serial = serial();
    let home = short_home();
    let workspace = home.workspace();
    git(workspace, &["config", "user.name", "Test"]);
    git(workspace, &["config", "user.email", "test@example.com"]);
    fs::write(workspace.join("tracked.txt"), "base\n").unwrap();
    git(workspace, &["add", "tracked.txt"]);
    git(workspace, &["commit", "-qm", "initial"]);
    let registered = home.run(&["open".as_ref(), workspace.as_os_str()]);
    assert!(registered.status.success());
    for name in ["alpha", "beta"] {
        create_session_in(home.path(), workspace, name);
        let checkout = workspace.join(STATE_DIR).join(SESSIONS_DIR).join(name);
        fs::write(checkout.join("tracked.txt"), name).unwrap();
    }

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));
    let mut child = spawn_hop(&home, workspace, &slave).expect("TUI starts on the PTY");
    open_registered_workspace(&mut master, &captured, 0);
    wait_for_screen_since(&captured, 0, "peak RSS");
    send(&mut master, b":");
    wait_for_screen_since(&captured, 0, "Overview");
    send(&mut master, b"session overview\r");
    wait_for_screen_since(&captured, 0, "Overlapping paths (scanned) 1");
    wait_for_screen_since(&captured, 0, "tracked.txt  ·  alpha, beta");
    send(&mut master, b"\x1b");
    wait_for_screen_absent_since(&captured, 0, "Session overview");
    assert!(quit_from_switch(&mut master, &mut child, &captured, 0).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
    stop_daemon(&home);
}

#[test]
fn real_pty_switch_keep_alive_badge_and_workspace_cache_cleanup_config() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let workspace = roots.path().join("keepalive-tui-workspace");
    fs::create_dir(&workspace).unwrap();

    git(&workspace, &["init", "-b", "main"]);
    git(&workspace, &["config", "user.name", "Test"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    fs::write(workspace.join("tracked.txt"), "hello\n").unwrap();
    git(&workspace, &["add", "tracked.txt"]);
    git(&workspace, &["commit", "-m", "initial"]);

    let home = short_home();
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .output()
        .expect("workspace registers before TUI opens");
    assert!(registered.status.success());
    let _session_id = create_session_in(home.path(), &workspace, "alpha");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut child = spawn_hop(&home, &workspace, &slave).expect("TUI starts on the PTY");
    open_registered_workspace(&mut master, &captured, baseline);
    wait_for_screen_since(&captured, baseline, "alpha");

    // Toggle keep-alive on alpha with `k` in Switch mode and verify the ∞ badge and notice.
    send(&mut master, b"k");
    wait_for_screen_since(&captured, baseline, "∞ alpha");
    wait_for_screen_since(&captured, baseline, "Keep-alive enabled for alpha");

    // Toggle keep-alive back off with `k`.
    send(&mut master, b"k");
    wait_for_screen_since(&captured, baseline, "Keep-alive disabled for alpha");
    wait_for_screen_absent_since(&captured, baseline, "∞ alpha");

    // Run `session cache --status` from Overview and observe the idle notice.
    send(&mut master, b":");
    wait_for_screen_since(&captured, baseline, "Overview");
    send(&mut master, b"session cache --status\r");
    wait_for_screen_since(&captured, baseline, "Session cache: idle");

    // Open Workspace Config via Overview `config`, edit Cache cleanup, and verify `.usagi/config.toml`.
    send(&mut master, b":");
    wait_for_screen_since(&captured, baseline, "Overview");
    send(&mut master, b"config\r");
    wait_for_screen_since(&captured, baseline, "Cache cleanup");
    wait_for_screen_since(&captured, baseline, "[ off    ]");

    // Workspace Config starts on Agent when any CLI is installed, otherwise Env.
    let cfg_screen = screen_since(&captured, baseline).unwrap_or_default();
    let has_any_agent = !cfg_screen
        .lines()
        .any(|line| line.contains("Agent") && line.contains("none"));
    let steps = if has_any_agent { 4 } else { 3 };
    for _ in 0..steps {
        send(&mut master, b"j");
    }
    send(&mut master, b"\r");
    wait_for_screen_since(
        &captured,
        baseline,
        "workspace session cache cleanup policy",
    );
    send(&mut master, b"paths = target\rmax_age_hours = 24");
    send(&mut master, b"\t\r");
    wait_for_screen_since(&captured, baseline, "Cache cleanup saved");
    wait_for_screen_since(&captured, baseline, "[ 1 path ]");

    let saved_toml = fs::read_to_string(workspace.join(".usagi/config.toml")).unwrap();
    assert!(saved_toml.contains("target"), "{saved_toml}");
    assert!(saved_toml.contains("max_age_hours = 24"), "{saved_toml}");

    // Close Config overlay and quit cleanly.
    send(&mut master, b"\x1b");
    wait_for_screen_absent_since(&captured, baseline, "Cache cleanup");
    assert!(quit_from_switch(&mut master, &mut child, &captured, baseline).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
    stop_daemon(&home);
}

#[test]
fn real_pty_memory_create_edit_and_delete() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = roots.path().join("memory-editor-workspace");
    fs::create_dir(&workspace).unwrap();

    git(&workspace, &["init", "-b", "main"]);
    git(&workspace, &["config", "user.name", "Test"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    fs::write(workspace.join("README.md"), "memory fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-m", "initial"]);

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .output()
        .expect("workspace registers before the TUI opens it");
    assert!(registered.status.success());

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut child = spawn_hop(&home, &workspace, &slave).expect("TUI starts on the PTY");
    open_registered_workspace(&mut master, &captured, baseline);

    // Open Memory modal via Ctrl-O m.
    send(&mut master, b"\x0fm");
    wait_for_screen_since(&captured, baseline, "Search Memory");
    wait_for_screen_since(&captured, baseline, "Ctrl-N new");

    // Create a new memory via Ctrl-N, fill Name / Title / Type / Body, and save with Ctrl-S.
    send(&mut master, b"\x0e");
    wait_for_screen_since(&captured, baseline, "New Memory");
    send(
        &mut master,
        b"Deploy Note\tDeploy checklist\t \tRun smoke tests\x13",
    );
    wait_for_screen_since(&captured, baseline, "Saved memory 'deploy-note'");
    wait_for_screen_since(&captured, baseline, "deploy-note · Deploy checklist");

    let memory_root = daemon_fixture::agent_memory_root(&home.data_dir(), &workspace);
    let note_path = memory_root.join(".usagi/memory/deploy-note.md");
    assert!(
        !workspace.join(".usagi/memory/deploy-note.md").exists(),
        "TUI memory CRUD must persist under daemon agent-memory, not workspace checkout"
    );
    let created_disk = fs::read_to_string(&note_path).expect("memory file created on disk");
    assert!(created_disk.contains("name: deploy-note"), "{created_disk}");
    assert!(
        created_disk.contains("title: Deploy checklist"),
        "{created_disk}"
    );
    assert!(created_disk.contains("type: user"), "{created_disk}");
    assert!(created_disk.contains("Run smoke tests"), "{created_disk}");

    // Open reader via Enter, scroll down to reveal line 10, then press 'e' to edit.
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "10 lines · current file");
    send(&mut master, b"\x1b[B");
    wait_for_screen_since(&captured, baseline, "10: Run smoke tests");
    send(&mut master, b"e");
    wait_for_screen_since(&captured, baseline, "Edit Memory");
    wait_for_screen_since(&captured, baseline, "Name: deploy-note (read-only)");
    send(&mut master, b" v2\t\t\rVerify rollback\x13");
    wait_for_screen_since(&captured, baseline, "deploy-note · Deploy checklist v2");

    let edited_disk = fs::read_to_string(&note_path).expect("edited memory file on disk");
    assert!(
        edited_disk.contains("title: Deploy checklist v2"),
        "{edited_disk}"
    );
    assert!(edited_disk.contains("Verify rollback"), "{edited_disk}");

    // Delete the highlighted memory via Ctrl-X and confirm with 'y'.
    send(&mut master, b"\x18");
    wait_for_screen_since(&captured, baseline, "Delete Memory");
    send(&mut master, b"y");
    wait_for_screen_since(&captured, baseline, "Deleted .usagi/memory/deploy-note.md");
    wait_for_screen_since(&captured, baseline, "No matching memories");
    assert!(!note_path.exists(), "deleted memory file should be removed");

    // Close modal cleanly via Esc and quit.
    send(&mut master, b"\x1b");
    wait_for_screen_absent_since(&captured, baseline, "Ctrl-N new");
    assert!(quit_from_switch(&mut master, &mut child, &captured, baseline).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
    stop_daemon(&home);
}

#[test]
fn real_pty_prompt_snippets_create_insert_into_terminal_and_delete() {
    let _serial = serial();
    let roots = tempfile::tempdir().unwrap();
    let workspace = roots.path().join("snippets-tui-workspace");
    fs::create_dir(&workspace).unwrap();

    git(&workspace, &["init", "-b", "main"]);
    git(&workspace, &["config", "user.name", "Test"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    fs::write(workspace.join("tracked.txt"), "hello\n").unwrap();
    git(&workspace, &["add", "tracked.txt"]);
    git(&workspace, &["commit", "-m", "initial"]);

    let fixture = tempfile::tempdir().unwrap();
    let home = short_home();
    let shell = fixture.path().join("fixture-shell");
    let spawn_count = fixture.path().join("shell-spawn-count");
    write_terminal_fixture(&shell, &spawn_count);
    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("SHELL", &shell)
        .output()
        .expect("workspace registers before TUI opens");
    assert!(registered.status.success());
    let _session_id = create_session_in(home.path(), &workspace, "alpha");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));

    let baseline = capture_len(&captured);
    let mut child = spawn_hop(&home, &workspace, &slave).expect("TUI starts on the PTY");
    open_registered_workspace(&mut master, &captured, baseline);
    wait_for_screen_since(&captured, baseline, "alpha");

    // Enter Closeup and open a live shell terminal, then prove the shell is reading stdin.
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "t: terminal");
    send(&mut master, b"t");
    wait_for_screen_since(&captured, baseline, "generic-ready-unique:");
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "snippet-ready-probe",
        "generic-input:snippet-ready-probe",
    );

    // Open Prompt Snippets with Ctrl-O e, create a workspace snippet, and verify snippets.toml.
    send(&mut master, b"\x0fe");
    wait_for_screen_since(&captured, baseline, "Prompt Snippets");
    wait_for_screen_since(&captured, baseline, "No snippets yet");

    send(&mut master, b"\x0e");
    wait_for_screen_since(&captured, baseline, "New Snippet");
    send(&mut master, b"\tgreet-hello\tGreet\tSNIPPET_BODY_77\x13");
    wait_for_screen_since(&captured, baseline, "Saved snippet 'greet-hello'");
    wait_for_screen_since(&captured, baseline, "greet-hello · Greet [workspace]");

    let snippets_toml = fs::read_to_string(workspace.join(".usagi/snippets.toml")).unwrap();
    assert!(snippets_toml.contains("greet-hello"), "{snippets_toml}");
    assert!(snippets_toml.contains("SNIPPET_BODY_77"), "{snippets_toml}");

    // Press Enter to paste into the focused shell terminal, wait for paste echo, then submit and observe fixture stdout.
    send(&mut master, b"\r");
    wait_for_screen_absent_since(&captured, baseline, "Prompt Snippets");
    wait_for_screen_since(&captured, baseline, "SNIPPET_BODY_77");
    send_line_until_delivered(
        &mut master,
        &captured,
        baseline,
        "",
        "generic-input:SNIPPET_BODY_77",
    );

    // Reopen Prompt Snippets and delete the created snippet via Ctrl-X + y.
    send(&mut master, b"\x0fe");
    wait_for_screen_since(&captured, baseline, "Prompt Snippets");
    wait_for_screen_since(&captured, baseline, "greet-hello · Greet [workspace]");
    send(&mut master, b"\x18");
    wait_for_screen_since(&captured, baseline, "Delete Snippet");
    send(&mut master, b"y");
    wait_for_screen_since(
        &captured,
        baseline,
        "Deleted workspace snippet 'greet-hello'",
    );
    wait_for_screen_since(&captured, baseline, "No snippets yet");

    send(&mut master, b"\x1b");
    wait_for_screen_absent_since(&captured, baseline, "Prompt Snippets");
    assert!(quit_workspace(&mut master, &mut child, &captured, baseline).success());
    drop(slave);
    drop(master);
    reader.join().unwrap();
    stop_daemon(&home);
}

#[test]
fn real_pty_director_narrow_shell_protection_new_launch_and_tab_switch() {
    let _serial = serial();
    let workspace_root = tempfile::tempdir().unwrap();
    let fixture_root = tempfile::tempdir().unwrap();
    let home = short_home();
    let workspace = workspace_root.path().join("director-e2e-workspace");
    fs::create_dir(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(
        &workspace,
        &["config", "user.email", "tui-e2e@example.test"],
    );
    git(&workspace, &["config", "user.name", "TUI E2E"]);
    fs::write(workspace.join("README.md"), "fixture\n").unwrap();
    git(&workspace, &["add", "README.md"]);
    git(&workspace, &["commit", "-qm", "fixture"]);

    write_prompt_settings(home.path());
    let fixtures = AgentFixtures::new(fixture_root.path());
    fixtures.write();
    let shell = fixture_root.path().join("fixture-shell");
    let spawn_count = fixture_root.path().join("shell-spawn-count");
    write_terminal_fixture(&shell, &spawn_count);
    let fixture_path = fixtures.path_env();

    let registered = home
        .command_at(
            Channel::Local,
            &workspace,
            &["open".as_ref(), workspace.as_os_str()],
        )
        .env("PATH", &fixture_path)
        .env("SHELL", &shell)
        .env(SANDBOX_PASSTHROUGH, "1")
        .output()
        .expect("workspace registers");
    assert!(registered.status.success());
    let (workspace_id, _session) = create_session(home.path(), "worker-one");
    let _root = launch_agent(home.path(), workspace_id, None, "claude");

    let (mut master, slave) = open_pty().unwrap();
    let reader_master = master.try_clone().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader_capture = Arc::clone(&captured);
    let reader = thread::spawn(move || read_pty_shared(reader_master, &reader_capture));
    let baseline = capture_len(&captured);
    let mut tui = spawn_hop_with_path(&home, &workspace, &fixture_path, &slave).unwrap();
    open_registered_workspace(&mut master, &captured, baseline);

    // 1. Open Director drawer, verify Organization renders with cursor marker (`›`),
    // and open a second conversation via `Ctrl-O n` -> Enter.
    toggle_director_with_key(&mut master);
    wait_for_organization_conversations(&captured, baseline, 1);
    let org_screen = screen_since(&captured, baseline).unwrap_or_default();
    assert!(
        org_screen.contains("Director / Organization"),
        "{org_screen}"
    );
    assert!(org_screen.contains("› Agent "), "{org_screen}");
    assert!(
        org_screen.contains("  ♛ Director") && !org_screen.contains("› ♛ Director"),
        "Organization must not render a duplicate › cursor on the Director root row:\n{org_screen}"
    );

    send(&mut master, b"\x0fn");
    wait_for_screen_since(&captured, baseline, "New Conversation");
    send(&mut master, b"\r");
    wait_for_screen_since(&captured, baseline, "Director / Organization / Console");
    // Return to Organization and verify 2 conversations now exist.
    send(&mut master, b"\x0fb");
    wait_for_organization_conversations(&captured, baseline, 2);

    // 2. Open Shell drawer (`Ctrl-O t`), maximize Shell (`Ctrl-O z`) so it covers
    // `[switch]` on row 1, then click inside the side-by-side Director drawer so
    // Director takes focus (`Director · FOCUS`, un-zooming Shell back to side-by-side
    // drawer height while keeping Shell open behind it). Resizing to narrow width
    // (75x24) must skip the hidden Shell render (`generic-ready-unique:` disappears)
    // and preserve `[ ⌂ Shell ]` and `[ ♛ Director ]` on row 1.
    send(&mut master, b"\x0ft");
    wait_for_screen_since(&captured, baseline, "generic-ready-unique:");
    wait_for_screen_since(&captured, baseline, "Director · click to focus");
    send(&mut master, b"\x0fz");
    wait_for_screen_absent_since(&captured, baseline, "[switch]");

    click_visible_label(&mut master, &captured, baseline, "Director / Organization");
    wait_for_screen_since(&captured, baseline, "Director · FOCUS");
    wait_for_screen_since(&captured, baseline, "generic-ready-unique:");

    resize_pty(&master, 75, 24).unwrap();
    wait_for_screen_absent_since_at_size(&captured, baseline, 24, 75, "generic-ready-unique:");
    let narrow = screen_since_at_size(&captured, baseline, 24, 75).unwrap_or_default();
    let header_row = narrow.lines().nth(1).unwrap_or_default();
    assert!(
        header_row.contains("Director") && header_row.contains("Shell"),
        "narrow focused Director must preserve Home header row over hidden Shell: {header_row}\n{narrow}"
    );
    assert!(
        narrow.contains("Director · FOCUS"),
        "narrow focused Director should keep focus indicator:\n{narrow}"
    );

    // Resize back to 100x24 and confirm Shell reappears side-by-side behind Director,
    // then close Director & Shell cleanly and exit.
    resize_pty(&master, 100, 24).unwrap();
    wait_for_screen_since(&captured, baseline, "generic-ready-unique:");
    send(&mut master, b"\x0fg");
    wait_for_screen_absent_since(&captured, baseline, "Director / Organization");
    send(&mut master, b"\x0ft");
    wait_for_screen_absent_since(&captured, baseline, "generic-ready-unique:");
    wait_for_screen_since(&captured, baseline, "[switch]");
    let status = quit_from_switch(&mut master, &mut tui, &captured, baseline);
    assert!(
        status.success(),
        "{status}: {}",
        String::from_utf8_lossy(&captured.lock().unwrap())
    );
    stop_daemon(&home);
    drop(slave);
    drop(master);
    reader.join().unwrap();
}
