//! 結合テストが起動する usagi プロセスの唯一の入口。
//!
//! daemon の workspace root は**起動時 cwd** で決まる（`current_dir()` を repo root として
//! `SessionRuntime` に渡す）。したがって cwd を指定せずに `usagi` を起動したテストは、開発者の
//! チェックアウト（`CARGO_MANIFEST_DIR`＝セッション worktree）を権威として掴んだ daemon を作って
//! しまい、その worktree の削除まで巻き込む。ここを唯一の choke point にして、
//!
//! - すべての起動で fixture workspace を `.current_dir()` に強制し、
//! - cwd がチェックアウトの内側でないことを起動ごとに assert し、
//! - fixture の teardown で daemon を record の exact incarnation で reap する
//!
//! ことを「忘れられない形」にする。直接 `Command::new(env!("CARGO_BIN_EXE_usagi"))` を書くと
//! この保証が抜けるので、テストは必ずこの module 経由で起動する。
//!
//! `daemon serve` を直接起動する経路だけでなく、`daemon start` / `daemon restart` や client
//! bootstrap（`session ...` / `mcp` / TUI）による間接起動も同じ経路に載る。

#![cfg(unix)]
// 各 test crate はこの helper の一部だけを使う（cli_tui は production 経路、pty は hop 経路など）。
#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use fs2::FileExt;
use serde::Deserialize;
use usagi_core::domain::daemon::DaemonRecord;
use usagi_core::infrastructure::ipc::ClientWorkspace;
use usagi_core::infrastructure::workspace_state;

/// daemon の graceful stop を待つ上限。
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// SIGTERM / SIGKILL 後に終了を待つ上限。
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
struct BootstrapBrokerRecord {
    pid: u32,
    process_start_identity: String,
}

/// 重い E2E がロックを取れるまで待つ上限。
///
/// 直列列の前に別 process の重い E2E binary がまるごと 1 本入りうるので、単一 test の
/// deadline よりずっと長い。上限を持つのは「先行 process が hang したまま」を無期限の停止では
/// なく、lock file を名指しした失敗として出すためである。
const HEAVY_E2E_LOCK_TIMEOUT: Duration = Duration::from_mins(15);
/// ロック取得の再試行間隔。
const HEAVY_E2E_LOCK_POLL: Duration = Duration::from_millis(50);

/// 同じ test binary の中だけを直列化する内側のロック。
///
/// 外側の file lock だけでも thread 間は排他できるが（`flock` は open file description 単位）、
/// process 内の直列性を言語の型で保証しておくほうが、platform ごとの `flock` 差異に依存しない。
static HEAVY_E2E_PROCESS_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// 重い E2E（shipping binary・実 daemon・fixture provider・実 PTY）の直列実行権。
///
/// drop でチェックアウト内の直列列を次へ譲る。
pub struct HeavyE2eLock {
    // 宣言順＝取得順。drop は逆順なので、file lock を先に手放してから process lock を返す。
    file: std::fs::File,
    _process: MutexGuard<'static, ()>,
}

impl Drop for HeavyE2eLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// このチェックアウトの重い E2E lock file。
///
/// `target/` の下に置かない。`cargo test` と `cargo llvm-cov` は別の target directory を使うため、
/// target 配下だと**同じ tree の 2 つの実行が別のロックを取ってしまい**、直列化したい当の組み合わせ
/// だけが漏れる。チェックアウト path の digest を temp directory 上のファイル名にすることで、
/// target directory が違っても同じ tree なら同じ 1 本になる。
///
/// digest が衝突しても起きるのは「無関係な tree と直列化する」だけで、取り違えて並行させることは
/// ないため、暗号学的 hash は要らない（FNV-1a で十分）。
///
/// digest には**実 UID も混ぜる**。共有マシン（self-hosted runner など）の temp directory は
/// 複数ユーザーが書き込むので、名前が UID を含まないと他ユーザーが先に作った同名ファイルを開けず、
/// 「flake を直すはずの lock」が suite 全体を落とす原因になる。
fn heavy_e2e_lock_path() -> PathBuf {
    let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
    // SAFETY: `getuid` は引数を取らず、失敗せず、呼び出し元へ何も書き込まない。
    let uid = unsafe { libc::getuid() };
    for byte in env!("CARGO_MANIFEST_DIR").bytes().chain(uid.to_le_bytes()) {
        digest ^= u64::from(byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
    }
    std::env::temp_dir().join(format!("usagi-heavy-e2e-{digest:016x}.lock"))
}

/// 重い E2E を**プロセスを跨いで**直列化する。
///
/// test binary 内の `Mutex` は同じ process の thread しか直列化しない。`cargo test --workspace` は
/// test binary を直列に実行するが、nextest は複数 binary を並行実行し、同じチェックアウトで
/// `cargo test` と `cargo llvm-cov` が同時に走る場合も process は分かれる。process-local lock だけでは
/// 重い E2E が同時に実 daemon と実 PTY を掴み、frame 待ちや readiness 待ちが product の失敗ではない
/// CPU 競合 timeout として落ちるため、file lock で偽陽性を防ぐ。
///
/// このロックは同じチェックアウトから走ったすべての重い E2E を 1 本の直列列に載せる
/// （正本は [重い E2E の直列化](../../document/06-conventions.md#重い-e2e-の直列化)）。
/// 別チェックアウト・別マシン利用者の負荷までは覆えないため、それは環境側の条件として残る。
#[must_use]
pub fn heavy_e2e_lock() -> HeavyE2eLock {
    let process = HEAVY_E2E_PROCESS_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let path = heavy_e2e_lock_path();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .unwrap_or_else(|error| {
            panic!("heavy E2E lock file {} is usable: {error}", path.display())
        });
    let deadline = Instant::now() + HEAVY_E2E_LOCK_TIMEOUT;
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                return HeavyE2eLock {
                    file,
                    _process: process,
                };
            }
            Err(error) => assert!(
                Instant::now() < deadline,
                "another process still holds the heavy E2E lock {} after {}s: {error}",
                path.display(),
                HEAVY_E2E_LOCK_TIMEOUT.as_secs()
            ),
        }
        std::thread::sleep(HEAVY_E2E_LOCK_POLL);
    }
}

/// テストが使う runtime channel。data directory の割り付けは
/// `usagi_core::infrastructure::paths` の mode 別レイアウトに従う。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Channel {
    /// `USAGI_RUNTIME_MODE=local`。`<home>/local` を使う。
    Local,
    /// `USAGI_RUNTIME_MODE=production`。`<home>` を直接使う。
    Production,
}

impl Channel {
    /// この channel の daemon が選ぶ data directory。
    #[must_use]
    pub fn data_dir(self, home: &Path) -> PathBuf {
        match self {
            // 親プロセスの runtime mode はテストの channel 選択に影響させない。
            Self::Local => home.join("local"),
            Self::Production => home.to_path_buf(),
        }
    }

    fn apply(self, command: &mut Command) {
        match self {
            Self::Local => {
                command.env("USAGI_RUNTIME_MODE", "local");
            }
            Self::Production => {
                command.env("USAGI_RUNTIME_MODE", "production");
            }
        }
    }
}

/// 1 テスト分の隔離環境: `$USAGI_HOME` と、起動する usagi の cwd になる fixture workspace。
///
/// drop で両 channel の daemon を reap し、起動していた daemon の workspace root が fixture
/// だったこと（開発者の worktree に束縛されていないこと）を assert する。
pub struct DaemonHome {
    home: tempfile::TempDir,
    workspace: tempfile::TempDir,
}

impl DaemonHome {
    /// Unix domain socket の sockaddr 長に収まる短い `/tmp` 配下へ home と workspace を作る。
    #[must_use]
    pub fn new() -> Self {
        let home = short_dir("usagi-");
        std::fs::set_permissions(home.path(), private_dir_mode())
            .expect("private daemon data directory");
        let workspace = short_dir("usagi-workspace-");
        let initialized = Command::new("git")
            .args(["init", "-q"])
            .arg(workspace.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .expect("fixture repository initialization runs");
        assert!(initialized.success(), "fixture repository initialization");
        Self { home, workspace }
    }

    /// `$USAGI_HOME`。
    #[must_use]
    pub fn path(&self) -> &Path {
        self.home.path()
    }

    /// 起動する usagi プロセスの既定 cwd。daemon の workspace root になる。
    #[must_use]
    pub fn workspace(&self) -> &Path {
        self.workspace.path()
    }

    /// 既定 channel（local）の data directory。
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        Channel::Local.data_dir(self.path())
    }

    /// production channel の data directory。
    #[must_use]
    pub fn production_data_dir(&self) -> PathBuf {
        Channel::Production.data_dir(self.path())
    }

    /// fixture workspace を cwd とする `usagi` command（local channel）。
    pub fn command(&self, args: &[&OsStr]) -> Command {
        self.command_at(Channel::Local, self.workspace(), args)
    }

    /// production channel の `usagi` command。
    pub fn production_command(&self, args: &[&OsStr]) -> Command {
        self.command_at(Channel::Production, self.workspace(), args)
    }

    /// cwd を明示する `usagi` command。`cwd` は fixture（チェックアウトの外）でなければならない。
    pub fn command_at(&self, channel: Channel, cwd: &Path, args: &[&OsStr]) -> Command {
        usagi_command(self.path(), channel, cwd, args)
    }

    /// local channel で `usagi` を実行して出力を返す。
    pub fn run(&self, args: &[&OsStr]) -> Output {
        self.command(args)
            .output()
            .expect("usagi バイナリを起動できる")
    }

    /// cwd を明示して `usagi` を実行する。
    pub fn run_at(&self, cwd: &Path, args: &[&OsStr]) -> Output {
        self.command_at(Channel::Local, cwd, args)
            .output()
            .expect("usagi バイナリを起動できる")
    }

    /// production channel で `usagi` を実行する。
    pub fn run_in_production(&self, args: &[&OsStr]) -> Output {
        self.production_command(args)
            .output()
            .expect("production runtime の usagi バイナリを起動できる")
    }

    /// production channel の `daemon serve` を、この fixture が所有する子プロセスとして起動する。
    pub fn spawn_serve(&self) -> OwnedDaemon {
        self.spawn_serve_in(Channel::Production)
    }

    /// 指定 channel の `daemon serve` を、この fixture が所有する子プロセスとして起動する。
    pub fn spawn_serve_in(&self, channel: Channel) -> OwnedDaemon {
        self.spawn_role(channel, Role::Active)
    }

    /// 指定 channel・cwd・追加環境変数で `daemon serve` を、この fixture が所有する子プロセスとして起動する。
    pub fn spawn_serve_in_at_with_env(
        &self,
        channel: Channel,
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> OwnedDaemon {
        self.spawn_role_at_with_env(channel, Role::Active, cwd, envs)
    }

    /// production channel の `daemon serve --standby` を、この fixture が所有する子プロセスと
    /// して起動する。
    ///
    /// standby は `daemon.json` に載らないため `daemon stop` の対象にならない。teardown は
    /// この子プロセスを直接落とす（[`OwnedDaemon::drop`]）。
    pub fn spawn_standby(&self) -> OwnedDaemon {
        self.spawn_role(Channel::Production, Role::Standby)
    }

    fn spawn_role(&self, channel: Channel, role: Role) -> OwnedDaemon {
        self.spawn_role_at_with_env(channel, role, self.workspace(), &[])
    }

    fn spawn_role_at_with_env(
        &self,
        channel: Channel,
        role: Role,
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> OwnedDaemon {
        let mut args = vec![OsStr::new("daemon"), OsStr::new("serve")];
        if role == Role::Standby {
            args.push(OsStr::new("--standby"));
        }
        let mut command = self.command_at(channel, cwd, &args);
        for (key, value) in envs {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        OwnedDaemon {
            home: self.path().to_path_buf(),
            channel,
            role,
            child: command.spawn().expect("daemon serve を起動できる"),
        }
    }

    /// この fixture が起動した daemon の workspace root が fixture であることを確認する。
    ///
    /// daemon は adopt した workspace ごとに state subtree を作り、その `root.json` に
    /// canonical root を durable に記録するため、「開発者の worktree に束縛されていない」ことを
    /// プロセス外から観測できる。
    pub fn assert_fixture_workspace_root(&self) {
        for channel in [Channel::Local, Channel::Production] {
            let daemon_dir = channel.data_dir(self.path()).join("daemon");
            for state in workspace_state::adopted(&daemon_dir).unwrap_or_default() {
                assert_outside_checkout(state.root(), "daemon の workspace root");
            }
        }
    }

    /// この home の daemon を（起動経路に依らず）停止して reap する。
    pub fn reap(&self) {
        reap(self.path());
    }
}

impl Default for DaemonHome {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DaemonHome {
    fn drop(&mut self) {
        // 先に reap する。assert が失敗して drop が中断されても daemon を残さない。
        self.reap();
        if !std::thread::panicking() {
            self.assert_fixture_workspace_root();
        }
    }
}

/// この fixture が直接 spawn した `daemon serve` プロセス。
///
/// `Child` は起動した exact incarnation を指すので、cleanup が pid 再利用や置き換わった
/// daemon を撃つことはない。
/// 起動した `serve` の role。teardown の経路が role で異なる。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// data directory の authority を取る通常の daemon。
    Active,
    /// authority を取らない standby generation。
    Standby,
}

pub struct OwnedDaemon {
    home: PathBuf,
    channel: Channel,
    role: Role,
    child: Child,
}

impl OwnedDaemon {
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// `timeout` 以内にこのプロセスが終了したか。
    pub fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// SIGKILL して reap する（abnormal exit の回復経路を検証するテスト用）。
    pub fn kill_and_reap(&mut self) {
        self.child.kill().expect("SIGKILL the owned daemon");
        self.child.wait().expect("reap the killed daemon");
    }
}

impl OwnedDaemon {
    /// SIGTERM を送って graceful shutdown を待つ。standby は `daemon stop` の対象では
    /// ないため、standby を落とす唯一の協調的な経路である。
    pub fn terminate_and_wait(&mut self) -> bool {
        signal_child(self.child.id(), libc::SIGTERM);
        self.wait_for_exit(SIGNAL_TIMEOUT)
    }
}

/// 起動した exact child へ signal を送る（pid 再利用は `Child` が持つ handle が防ぐ）。
fn signal_child(pid: u32, signal: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: `pid` はこの fixture が spawn した未 reap の子プロセスである。
        unsafe { libc::kill(pid, signal) };
    }
}

impl Drop for OwnedDaemon {
    fn drop(&mut self) {
        if self.role == Role::Standby {
            // standby は record を持たないので stop client が見つけられない。
            self.terminate_and_wait();
        } else {
            let _ = stop_command(&self.home, self.channel)
                .spawn()
                .map(|mut child| wait_with_timeout(&mut child, STOP_TIMEOUT));
        }
        if !self.wait_for_exit(SIGNAL_TIMEOUT) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// テスト client が handshake で申告する workspace（#548）。
///
/// daemon は起動時に確定した workspace root しか serve できず、handshake はそこから外れた
/// client を typed error で拒否する。fixture は `sessions.json` に記録された root をそのまま
/// 申告することで、「その workspace で動く実 client」と同じ経路で admit される。
///
/// socket は lifecycle state の書き込みより先に connectable になり得るため、記録が現れるまで
/// 有界に待つ。空 root を申告して拒否されると、テストの失敗理由が fence の誤りに見えてしまう。
pub fn client_workspace(data_dir: &Path) -> ClientWorkspace {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(root) = recorded_workspace_root(data_dir) {
            return ClientWorkspace::Bound { root };
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not record its workspace root in {}",
            data_dir.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// この data directory の daemon が adopt した workspace の lifecycle document。
///
/// document は workspace ごとの state subtree（`daemon/w/<digest>/sessions.json`）にあり、
/// fixture の daemon が adopt するのは fixture workspace だけなので最初の 1 件を返す。
/// まだ adopt されていない場合は legacy 位置を返し、読み手にそのまま「無い」と観測させる。
pub fn lifecycle_state_path(data_dir: &Path) -> PathBuf {
    let daemon_dir = data_dir.join("daemon");
    workspace_state::adopted(&daemon_dir)
        .ok()
        .and_then(|adopted| {
            adopted
                .first()
                .map(|state| state.dir().join("sessions.json"))
        })
        .unwrap_or_else(|| daemon_dir.join("sessions.json"))
}

/// この data directory の daemon が adopt した `workspace` の canonical agent-memory root
/// (`<data_dir>/agent-memory/<workspace-id>`) を返す。
pub fn agent_memory_root(data_dir: &Path, workspace: &Path) -> PathBuf {
    let canonical = usagi_core::infrastructure::paths::canonical_workspace_root(workspace)
        .expect("fixture workspace resolves");
    let daemon_dir = data_dir.join("daemon");
    let state = workspace_state::adopted(&daemon_dir)
        .expect("adopted workspace states read")
        .into_iter()
        .find(|state| state.root() == canonical.as_path())
        .unwrap_or_else(|| {
            panic!(
                "workspace {} not adopted in {}",
                canonical.display(),
                daemon_dir.display()
            )
        });
    let lifecycle =
        usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore::new(state.dir())
            .load()
            .expect("lifecycle state reads")
            .expect("lifecycle state exists");
    data_dir
        .join("agent-memory")
        .join(lifecycle.workspace_id.to_string())
}

fn recorded_workspace_root(data_dir: &Path) -> Option<String> {
    // daemon は adopt した workspace ごとに state subtree を持つ。fixture の daemon が
    // adopt するのは fixture workspace だけなので、最初の 1 件がその root である。
    let adopted = workspace_state::adopted(&data_dir.join("daemon")).ok()?;
    let state = adopted.first()?;
    // subtree は root を記録した直後に作られ、lifecycle document はそのあとに書かれる。
    // document が現れるまでは daemon がまだその workspace を開いていないので、申告しない。
    if !state.dir().join("sessions.json").exists() {
        return None;
    }
    let root = usagi_core::infrastructure::paths::wire_workspace_root(state.root());
    (!root.is_empty()).then_some(root)
}

/// テストが `usagi` を起動する唯一の command builder。
///
/// 自前の一時ディレクトリを管理するテスト（`tests/support/mcp.rs` や agent E2E）は
/// [`DaemonHome`] を使わずにこれを直接呼ぶ。どちらの経路でも cwd の検証は同じ 1 か所で効く。
pub fn usagi_command(home: &Path, channel: Channel, cwd: &Path, args: &[&OsStr]) -> Command {
    assert_outside_checkout(cwd, "テストが起動する usagi の cwd");
    let mut command = Command::new(env!("CARGO_BIN_EXE_usagi"));
    command
        .args(args)
        .current_dir(cwd)
        .env("USAGI_HOME", home)
        // hook が export する git 環境は fixture repository へ持ち込まない。
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        // A fixture process is an independent root client, not a daemon-owned
        // MCP child. The outer usagi session may inject its own trusted root;
        // carrying that value into the fixture would override `current_dir`
        // and make the fixture daemon reject its restart client.
        .env_remove(usagi_core::infrastructure::paths::WORKSPACE_ROOT_ENV);
    channel.apply(&mut command);
    command
}

/// 両 channel の daemon を停止し、残っていれば record の exact incarnation を段階的に落とす。
///
/// `daemon start` / `daemon restart` / client bootstrap が間接起動した daemon は誰の `Child`
/// でもないため、`daemon.json` の pid + process-start identity を唯一の権威として reap する。
pub fn reap(home: &Path) {
    for channel in [Channel::Local, Channel::Production] {
        reap_channel(home, channel);
    }
}

fn reap_channel(home: &Path, channel: Channel) {
    let data_dir = channel.data_dir(home);
    // stop は record を消してから終了するので、識別子は先に読む。
    let record = read_record(&data_dir);
    // fake daemon を自プロセス上で立てるテストは、自分の pid と identity を record に書く。
    // その record を stop client や signal の対象にすると**テストプロセス自身**を殺すため、
    // 自分を名指す record の channel は reap しない（reap すべき別プロセスは存在しない）。
    let record_is_self = record
        .as_ref()
        .is_some_and(|record| record.pid == std::process::id());
    if !record_is_self {
        if let Ok(mut child) = stop_command(home, channel).spawn() {
            wait_with_timeout(&mut child, STOP_TIMEOUT);
        }
        if let Some(record) = record
            && exact_process_alive(&record)
        {
            signal_exact(&record, libc::SIGTERM);
            if !wait_for_exit(&record, SIGNAL_TIMEOUT) {
                signal_exact(&record, libc::SIGKILL);
                wait_for_exit(&record, SIGNAL_TIMEOUT);
            }
        }
    }
    reap_bootstrap_brokers(&data_dir);
}

/// Stop every digest-scoped bootstrap broker in this fixture, then fall back to
/// its exact PID + process-start identity if the endpoint does not retire.
fn reap_bootstrap_brokers(data_dir: &Path) {
    let daemon_dir = data_dir.join("daemon");
    let Ok(entries) = std::fs::read_dir(&daemon_dir) else {
        return;
    };
    let mut records = Vec::new();
    let mut sockets = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let extension = path.extension().and_then(OsStr::to_str);
        if name.starts_with("bootstrap-broker-")
            && extension.is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        {
            records.push(path);
        } else if name.starts_with("bootstrap-broker-")
            && extension.is_some_and(|extension| extension.eq_ignore_ascii_case("sock"))
        {
            sockets.push(path);
        }
    }

    // The normal path owns no PID signal: ask each private endpoint to retire.
    for socket in sockets {
        request_broker_stop(&socket);
    }

    for path in records {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<BootstrapBrokerRecord>(&bytes) else {
            continue;
        };
        if record.pid == std::process::id()
            || !usagi_core::domain::daemon::is_record_pid(record.pid)
            || record.process_start_identity.is_empty()
        {
            continue;
        }
        if wait_for_broker_exit(&record, SIGNAL_TIMEOUT) {
            continue;
        }
        signal_exact_broker(&record, libc::SIGTERM);
        if !wait_for_broker_exit(&record, SIGNAL_TIMEOUT) {
            signal_exact_broker(&record, libc::SIGKILL);
            wait_for_broker_exit(&record, SIGNAL_TIMEOUT);
        }
        if !exact_broker_alive(&record) {
            let _ = std::fs::remove_file(path.with_extension("sock"));
            let _ = std::fs::remove_file(path);
        }
    }
}

fn request_broker_stop(socket: &Path) {
    use std::os::unix::net::UnixStream;

    let Ok(mut broker) = UnixStream::connect(socket) else {
        return;
    };
    let _ = broker.set_read_timeout(Some(SIGNAL_TIMEOUT));
    let _ = broker.set_write_timeout(Some(SIGNAL_TIMEOUT));
    if broker.write_all(b"X").is_err() {
        return;
    }
    let mut reply = [0_u8; 1];
    let _ = broker.read_exact(&mut reply);
}

fn exact_broker_alive(record: &BootstrapBrokerRecord) -> bool {
    observed_process_start_identity(record.pid)
        .is_some_and(|observed| observed == record.process_start_identity)
}

fn signal_exact_broker(record: &BootstrapBrokerRecord, signal: libc::c_int) {
    if !exact_broker_alive(record) {
        return;
    }
    if let Ok(pid) = libc::pid_t::try_from(record.pid) {
        // SAFETY: the fixture-private record's process-start identity was
        // re-observed immediately above, fencing stale records and PID reuse.
        unsafe { libc::kill(pid, signal) };
    }
}

fn wait_for_broker_exit(record: &BootstrapBrokerRecord, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while exact_broker_alive(record) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn stop_command(home: &Path, channel: Channel) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_usagi"));
    command
        // Teardown gives up whatever the fixture daemon still owns: a planned
        // stop refuses while a runtime is live (#507), which would leak the
        // process into the next test.
        .args(["daemon", "stop", "--force"])
        .env("USAGI_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    channel.apply(&mut command);
    command
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_record(data_dir: &Path) -> Option<DaemonRecord> {
    let bytes = std::fs::read(data_dir.join("daemon/daemon.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// record の pid が今もその record の incarnation か。pid 再利用を identity で弾く。
fn exact_process_alive(record: &DaemonRecord) -> bool {
    observed_process_start_identity(record.pid)
        .is_some_and(|observed| Some(observed) == record.process_start_identity)
}

pub(crate) fn signal_exact(record: &DaemonRecord, signal: libc::c_int) {
    if !exact_process_alive(record) {
        return;
    }
    if let Ok(pid) = libc::pid_t::try_from(record.pid) {
        // SAFETY: identity を直前に再確認した、このテストの home が記録した daemon のみを撃つ。
        unsafe { libc::kill(pid, signal) };
    }
}

fn wait_for_exit(record: &DaemonRecord, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while exact_process_alive(record) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// `data_dir` の `daemon.json` に記録された exact daemon incarnation へ signal を送り、終了まで待つ。
pub fn signal_exact_daemon(data_dir: &Path, signal: libc::c_int) -> bool {
    let mut record = None;
    for _ in 0..200 {
        if let Some(found) = read_record(data_dir) {
            record = Some(found);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let Some(record) = record else {
        return false;
    };
    signal_exact(&record, signal);
    for _ in 0..100 {
        if !exact_process_alive(&record) && !data_dir.join("daemon/daemon.json").exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// `pid` の OS process-start identity。fixture が daemon record を組み立てるときに使う。
///
/// # Panics
///
/// 観測できない場合（プロセスが既に消えている場合を含む）panic する。
#[must_use]
pub fn process_start_identity(pid: u32) -> String {
    observed_process_start_identity(pid).expect("process-start identity を観測できる")
}

#[cfg(target_os = "linux")]
fn observed_process_start_identity(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let mut fields = stat[close + 1..].split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    let start_ticks = fields.nth(18)?;
    start_ticks.parse::<u64>().ok()?;
    Some(format!("linux:{start_ticks}"))
}

#[cfg(target_os = "macos")]
fn observed_process_start_identity(pid: u32) -> Option<String> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: `info` は初期化済みで、渡す長さは proc_bsdinfo の実サイズと一致する。
    let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: 上と同じ初期化済みバッファを渡す。
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (read == size).then(|| format!("macos:{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// Unix domain socket の sockaddr 長に収まる短い一時ディレクトリ。
#[must_use]
pub fn short_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("short paths keep Unix sockets below platform limits")
}

fn private_dir_mode() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;

    std::fs::Permissions::from_mode(0o700)
}

/// `path` が開発者のチェックアウト（`CARGO_MANIFEST_DIR`）の内側でないことを確認する。
///
/// daemon はここを権威として git worktree と branch を所有するため、内側を指した瞬間に
/// 「テストが開発者の worktree を掴む」回帰になる。
fn assert_outside_checkout(path: &Path, what: &str) {
    let checkout = canonical(Path::new(env!("CARGO_MANIFEST_DIR")));
    let observed = canonical(path);
    assert!(
        !observed.starts_with(&checkout),
        "{what} は fixture でなければならない（開発者のチェックアウト {} の内側だった: {}）",
        checkout.display(),
        observed.display()
    );
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
