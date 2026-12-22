//! Local checkpoints. Only HEAD is retained in Git. The two private patches
//! preserve separate staged and working versions, including binary changes.
use super::automation::{decode, lock_private, private_home, run};
use crate::cli::{Run, RunOutcome};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;
use usagi_core::domain::session_lifecycle::validate_session_name;
use uuid::Uuid;

#[derive(Debug, clap::Args)]
pub struct Checkpoint {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Save tracked changes and explicitly named untracked files locally
    Save {
        session: String,
        name: String,
        #[arg(long, value_name = "UNTRACKED_FILE")]
        include: Vec<String>,
    },
    /// Print checkpoint name, source session and HEAD
    List,
    /// Create a fresh session (including its setup commands) and apply a checkpoint
    Restore {
        name: String,
        #[arg(long, value_name = "NEW_SESSION")]
        into: String,
    },
}

impl Run for Checkpoint {
    fn run(&self, out: &mut dyn Write) -> io::Result<RunOutcome> {
        let context = Workspace {
            root: std::env::current_dir()?,
            home: private_home()?,
            executable: std::env::current_exe()?,
        };
        context.execute(&self.action, out).map_err(diagnostic)
    }
}

fn diagnostic(error: anyhow::Error) -> io::Error {
    // Only fixed application messages can be shown. Decoder and OS errors
    // can contain untrusted or private values from the checkpoint.
    io::Error::other(
        error
            .downcast::<&'static str>()
            .unwrap_or("checkpoint stopped; inspect session and Git state before retrying"),
    )
}

fn check_variable(key: &[u8]) -> Result<()> {
    ensure!(
        !key.starts_with(b"GIT_") || matches!(key, b"GIT_PAGER" | b"GIT_TERMINAL_PROMPT"),
        "unset Git environment overrides"
    );
    Ok(())
}

struct Workspace {
    root: PathBuf,
    home: PathBuf,
    executable: PathBuf,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Record {
    label: String,
    source: String,
    ids: [String; 3],
    head: String,
    patches: [String; 2],
}

fn checkpoint_label(name: &str) -> Result<&str> {
    ensure!(
        (1..=48).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid name"
    );
    Ok(name)
}

fn session_name(name: &str) -> Result<&str> {
    validate_session_name(name).context("invalid session name")?;
    Ok(name)
}

fn uuid(value: &Value) -> Result<String> {
    Ok(Uuid::parse_str(value.as_str().context("missing ID")?)?.to_string())
}

fn sessions(snapshot: &Value) -> Result<&[Value]> {
    Ok(snapshot["sessions"]
        .as_array()
        .context("missing sessions")?)
}

fn identity(snapshot: &Value, name: &str, empty: bool) -> Result<[String; 3]> {
    let mut matches = sessions(snapshot)?.iter().filter(|row| row["name"] == name);
    let row = matches.next().context("unknown session")?;
    ensure!(
        matches.next().is_none()
            && row["lifecycle"] == "available"
            && (!empty || row["agent_phase"] == "none"),
        "unavailable session"
    );
    Ok([
        uuid(&snapshot["workspace_id"])?,
        uuid(&row["session_id"])?,
        uuid(&row["worktree_id"])?,
    ])
}

fn command(path: &Path, program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1");
    cmd
}

fn git(path: &Path, index: Option<&Path>, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = command(path, Path::new("git"));
    if let Some(file) = index {
        cmd.env("GIT_INDEX_FILE", file);
    }
    cmd.args(["--no-replace-objects", "-c", "core.fsmonitor=false"])
        .args(args);
    run(cmd, 120)
}

fn value(path: &Path, args: &[&str]) -> Result<String> {
    let mut s = String::from_utf8(git(path, None, args)?)?;
    if s.ends_with('\n') {
        s.pop();
    }
    Ok(s)
}

fn check_index(path: &Path, index: Option<&Path>) -> Result<()> {
    let entries = git(path, index, &["ls-files", "-v", "--stage", "-z"])?;
    for entry in entries.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        ensure!(
            entry.starts_with(b"H ") && !entry.starts_with(b"H 160000 "),
            "unsupported index flags, conflict or submodule"
        );
    }
    Ok(())
}

fn private_index_dir() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

fn copy_index(original: &Path, copy: &Path) -> io::Result<()> {
    // Git rechecks same-size files whose timestamps match the index. Giving
    // the private copy a newer timestamp can hide an edit made at checkout.
    let mut source = fs::File::open(original)?;
    let modified = source.metadata()?.modified()?;
    let mut target = fs::File::create_new(copy)?;
    io::copy(&mut source, &mut target)?;
    target.set_modified(modified)
}

fn capture(path: &Path, extra: &[String]) -> Result<(String, [Vec<u8>; 2])> {
    let head = value(path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let original = value(
        path,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?;
    let temp = private_index_dir()?;
    let copy = temp.path().join("index");
    copy_index(Path::new(&original), &copy)?;
    let index = Some(copy.as_path());
    check_index(path, index)?;
    let diff = |mode: &[&str]| {
        let mut args = vec![
            "diff",
            "--binary",
            "--full-index",
            "--unified=3",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        args.extend_from_slice(mode);
        args.extend([head.as_str(), "--"]);
        git(path, index, &args)
    };
    let staged = diff(&["--cached", "--ita-visible-in-index"])?;
    ensure!(
        staged == diff(&["--cached", "--ita-invisible-in-index"])?,
        "intent-to-add unsupported"
    );
    if !extra.is_empty() {
        let allowed = git(
            path,
            index,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        for item in extra {
            // Match the session-relative spelling emitted by git ls-files.
            let item = item.trim_start_matches("./");
            let file = path.join(item);
            ensure!(
                allowed.split(|b| *b == 0).any(|p| p == item.as_bytes())
                    && file.is_file()
                    && file.canonicalize()? == file,
                "unsafe untracked input"
            );
            git(path, index, &["add", "--intent-to-add", "--", item])?;
        }
    }
    let working = diff(&[])?;
    Ok((head, [staged, working]))
}

fn clean_target(path: &Path) -> Result<()> {
    check_index(path, None)?;
    let status = git(
        path,
        None,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored",
        ],
    )?;
    for row in status.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let key = std::str::from_utf8(row)?
            .strip_prefix("!! ")
            .context("setup left changes")?;
        let seed = match key {
            ".work/.gitignore" => "*\n",
            "artifacts/.gitignore" => {
                "# Generated artifacts are retained separately from Git.\n*\n"
            }
            "artifacts/.index.json" => "[]\n",
            _ => anyhow::bail!("unexpected ignored file"),
        };
        let file = path.join(key);
        let info = file.symlink_metadata()?;
        ensure!(
            file.canonicalize()? == file
                && info.is_file()
                && info.nlink() == 1
                && info.len() == seed.len() as u64
                && fs::read(&file)? == seed.as_bytes(),
            "modified management file"
        );
    }
    Ok(())
}

fn checked_patches(
    root: &Path,
    head: &str,
    data: &[Vec<u8>; 2],
) -> Result<Vec<(bool, NamedTempFile)>> {
    // Both patches start at the saved HEAD, which can differ from the root
    // checkout. --check leaves this index unchanged for the second patch.
    let dir = private_index_dir()?;
    let index = dir.path().join("index");
    git(root, Some(&index), &["read-tree", head])?;
    let mut files = Vec::new();
    for (cached, bytes) in [true, false].into_iter().zip(data) {
        if bytes.is_empty() {
            continue;
        }
        let mut temp = NamedTempFile::new()?;
        temp.write_all(bytes)?;
        let file = temp.path().to_str().context("invalid temporary path")?;
        let items = git(
            root,
            Some(&index),
            &["apply", "--numstat", "-z", "--", file],
        )
        .context("cannot parse checkpoint patch")?;
        for item in items.split(|b| *b == 0).filter(|i| !i.is_empty()) {
            let path = item
                .splitn(3, |b| *b == b'\t')
                .nth(2)
                .context("bad patch")?;
            let first = path.split(|b| *b == b'/').next().context("missing path")?;
            ensure!(
                !first.eq_ignore_ascii_case(b".work") && !first.eq_ignore_ascii_case(b"artifacts"),
                "patch touches managed paths"
            );
        }
        git(
            root,
            Some(&index),
            &[
                "apply",
                "--cached",
                "--check",
                "--whitespace=nowarn",
                "--",
                file,
            ],
        )
        .context("checkpoint patch does not apply to the saved HEAD")?;
        files.push((cached, temp));
    }
    Ok(files)
}

fn reference(workspace: &str, bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut key = format!("refs/usagi/checkpoints/{workspace}/");
    for byte in Sha256::digest(bytes) {
        write!(&mut key, "{byte:02x}").expect("writing to String");
    }
    key
}

fn pin(root: &Path, key: &str, head: &str) -> Result<()> {
    git(
        root,
        None,
        &[
            "update-ref",
            "--no-deref",
            key,
            head,
            &"0".repeat(head.len()),
        ],
    )?;
    Ok(())
}

impl Workspace {
    fn session(&self, args: &[&str]) -> Result<Value> {
        let mut cmd = command(&self.root, &self.executable);
        cmd.args(["session", "--json"]).args(args);
        decode(&run(cmd, 120)?)
    }

    fn managed(&self, name: &str, ids: &[String; 3], empty: bool) -> Result<PathBuf> {
        ensure!(
            identity(&self.session(&["list"])?, name, empty)? == *ids,
            "session identity changed"
        );
        let path = self.root.join(".usagi/sessions").join(session_name(name)?);
        let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        ensure!(
            path.canonicalize()? == path
                && Path::new(&value(&path, &["rev-parse", "--show-toplevel"])?) == path
                && value(&self.root, &common)? == value(&path, &common)?
                && value(&path, &["symbolic-ref", "HEAD"])? == format!("refs/heads/usagi/{name}"),
            "unexpected worktree"
        );
        Ok(path)
    }

    fn save(
        &self,
        snapshot: &Value,
        store: &Path,
        name: &str,
        source: &str,
        extra: &[String],
    ) -> Result<String> {
        let file = store.join(format!("{}.json", checkpoint_label(name)?));
        ensure!(!file.try_exists()?, "existing checkpoint");
        let ids = identity(snapshot, source, false)?;
        let first = capture(&self.managed(source, &ids, false)?, extra)?;
        ensure!(
            first == capture(&self.managed(source, &ids, false)?, extra)?,
            "source changed"
        );
        let (head, data) = first;
        checked_patches(&self.root, &head, &data)?;
        let record = Record {
            label: name.to_owned(),
            source: source.to_owned(),
            ids,
            head,
            patches: data.map(|p| STANDARD.encode(p)),
        };
        let bytes = serde_json::to_vec(&record)?;
        let mut temp = NamedTempFile::new_in(store)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        pin(&self.root, &reference(&record.ids[0], &bytes), &record.head)?;
        temp.persist_noclobber(file)?;
        Ok(record.head)
    }

    fn read(&self, file: &Path, workspace: &str) -> Result<Record> {
        ensure!(file.symlink_metadata()?.is_file(), "unsafe checkpoint");
        let bytes = fs::read(file)?;
        let key = reference(workspace, &bytes);
        let head = value(
            &self.root,
            &["rev-parse", "--verify", &format!("{key}^{{commit}}")],
        )?;
        let record: Record = serde_json::from_value(decode(&bytes)?)?;
        ensure!(
            record.ids[0] == workspace
                && file.file_stem() == Some(checkpoint_label(&record.label)?.as_ref())
                && validate_session_name(&record.source).is_ok()
                && record.head == head,
            "checkpoint mismatch"
        );
        Ok(record)
    }

    fn restore(&self, snapshot: &Value, record: &Record, name: &str) -> Result<()> {
        let head = &record.head;
        let files = checked_patches(
            &self.root,
            head,
            &[
                STANDARD.decode(&record.patches[0])?,
                STANDARD.decode(&record.patches[1])?,
            ],
        )?;
        let parent = self.root.join(".usagi/sessions");
        let target = parent.join(session_name(name)?);
        ensure!(
            record.source != name
                && sessions(snapshot)?.iter().all(|r| r["name"] != name)
                && !target.try_exists()?
                && !target.is_symlink()
                && !parent.is_symlink()
                && !self.root.join(".usagi").is_symlink()
                && git(
                    &self.root,
                    None,
                    &["branch", "--list", &format!("usagi/{name}")]
                )?
                .is_empty(),
            "target must be new"
        );
        let branch = format!("refs/heads/checkpoint-{}", Uuid::new_v4().simple());
        pin(&self.root, &branch, head)?;
        // A valid session name can start with '-' and even look like a CLI option.
        let response = self.session(&["create", "--base", &branch, "--", name]);
        git(
            &self.root,
            None,
            &["update-ref", "--no-deref", "-d", &branch, head],
        )?;
        let created = response?;
        let ids = identity(&created, name, false)?;
        ensure!(
            created["created_session"] == name
                && ids[0] == record.ids[0]
                && ids[1] != record.ids[1]
                && ids[2] != record.ids[2],
            "unexpected created session"
        );
        // Recheck identity and setup activity between preflight and application.
        for check in [true, false] {
            let path = self.managed(name, &ids, true)?;
            ensure!(
                value(&path, &["rev-parse", "HEAD"])? == *head,
                "target moved"
            );
            clean_target(&path)?;
            for (cached, temp) in &files {
                let mut args = vec!["apply", "--whitespace=nowarn"];
                if check {
                    args.push("--check");
                }
                if *cached {
                    args.push("--cached");
                }
                args.extend([
                    "--",
                    temp.path().to_str().context("invalid temporary path")?,
                ]);
                git(&path, None, &args)?;
            }
        }
        Ok(())
    }

    fn execute(&self, action: &Action, out: &mut dyn Write) -> Result<RunOutcome> {
        for (key, _) in std::env::vars_os() {
            check_variable(key.as_encoded_bytes())?;
        }
        ensure!(
            Path::new(&value(&self.root, &["rev-parse", "--show-toplevel"])?) == self.root,
            "run at workspace root"
        );
        if let Action::Save { name, session, .. }
        | Action::Restore {
            name,
            into: session,
        } = action
        {
            checkpoint_label(name)?;
            session_name(session)?;
        }
        let snapshot = self.session(&["list"])?;
        let workspace = uuid(&snapshot["workspace_id"])?;
        let base = self.home.join(".usagi-checkpoints");
        let _guard = lock_private(&base)?;
        let store = base.join(&workspace);
        let _lock = lock_private(&store)?;
        match action {
            Action::Save {
                session,
                name,
                include,
            } => {
                let head = self.save(&snapshot, &store, name, session, include)?;
                writeln!(out, "saved {name} {head}")?;
            }
            Action::List => {
                let mut files = Vec::new();
                for item in fs::read_dir(store)? {
                    files.push(item?.path());
                }
                files.sort();
                for path in files {
                    if path.extension() == Some("json".as_ref()) {
                        let item = self.read(&path, &workspace)?;
                        writeln!(out, "{} {} {}", item.label, item.source, item.head)?;
                    }
                }
            }
            Action::Restore { name, into } => {
                let item = self.read(
                    &store.join(format!("{}.json", checkpoint_label(name)?)),
                    &workspace,
                )?;
                self.restore(&snapshot, &item, into)?;
                writeln!(out, "restored {name} into {into} {}", item.head)?;
            }
        }
        Ok(RunOutcome::Exit(0))
    }
}

#[cfg(test)]
mod tests;
