use super::*;
use clap::Parser;
use std::os::unix::fs::{PermissionsExt, symlink};
use tempfile::TempDir;

#[derive(Parser)]
struct Args {
    #[command(flatten)]
    options: Checkpoint,
}

// The fake CLI only supplies identity and creates the new worktree. All
// index operations, diffs, refs and patch application use the installed Git.
const FAKE: &str = r#"#!/bin/sh
set -eu
test "$1 $2" = 'session --json'
if test "$3" = list; then
    if test -f mutate; then echo x >> .usagi/sessions/dev/a; fi
    cat snapshot; exit
fi
test "$3 $4 $6" = 'create --base --'
case "$5" in refs/heads/checkpoint-*) ;; *) exit 1 ;; esac
name=$7
dest=".usagi/sessions/$name"
git worktree add -q -b "usagi/$name" "$dest" "$5"
sed "s/NEW/$name/g" reply > snapshot
mkdir "$dest/.work" "$dest/artifacts"
printf '*\n' > "$dest/.work/.gitignore"
printf '# Generated artifacts are retained separately from Git.\n*\n' > "$dest/artifacts/.gitignore"
printf '[]\n' > "$dest/artifacts/.index.json"
case "$name" in
    dirty) echo setup > "$dest/a" ;;
    mismatch) sed s/33333333/55555555/g snapshot; exit ;;
    wrong) sed 's/"created_session":"wrong"/"created_session":"ambiguous"/' snapshot; exit ;;
    moved) git -C "$dest" -c user.name=Test -c user.email=test@example.org -c commit.gpgsign=false commit -qm moved --allow-empty ;;
    live) sed -i.bak s/none/running/ snapshot ;;
    ignored) echo setup > "$dest/artifacts/extra" ;;
    modified) echo changed > "$dest/artifacts/.index.json" ;;
    assume-unchanged|skip-worktree)
        git -C "$dest" update-index "--$name" a
        echo hidden > "$dest/a" ;;
esac
cat snapshot
"#;

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const TARGET: &str = r#"{"name":"NEW","session_id":"33333333-3333-4333-8333-333333333333","worktree_id":"66666666-6666-4666-8666-666666666666","lifecycle":"available","agent_phase":"none"}"#;
struct Fixture {
    _temp: TempDir,
    ws: Workspace,
    dev: PathBuf,
    store: PathBuf,
}

fn commit(path: &Path) {
    git(
        path,
        None,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qam",
            "base",
        ],
    )
    .unwrap();
}

impl Fixture {
    fn new() -> Self {
        Self::with_source("dev")
    }

    fn with_source(name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let executable = home.join("fake");
        fs::write(&executable, FAKE).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let root = home.join("repo");
        fs::create_dir(&root).unwrap();
        git(&root, None, &["init", "-q"]).unwrap();
        for file in ["a", "b"] {
            fs::write(root.join(file), "old\n").unwrap();
        }
        fs::write(root.join(".gitignore"), "*.secret\n").unwrap();
        git(&root, None, &["add", "."]).unwrap();
        commit(&root);
        git(
            &root,
            None,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("usagi/{name}"),
                &format!(".usagi/sessions/{name}"),
            ],
        )
        .unwrap();
        let source = serde_json::json!({
            "name": name,
            "session_id": "22222222-2222-4222-8222-222222222222",
            "worktree_id": "44444444-4444-4444-8444-444444444444",
            "lifecycle": "available"
        });
        fs::write(
            root.join("snapshot"),
            format!(r#"{{"workspace_id":"{WORKSPACE}","sessions":[{source}]}}"#),
        )
        .unwrap();
        fs::write(
            root.join("reply"),
            format!(r#"{{"workspace_id":"{WORKSPACE}","sessions":[{source},{TARGET}],"created_session":"NEW"}}"#),
        )
        .unwrap();
        let dev = root.join(".usagi/sessions").join(name);
        let store = home.join(".usagi-checkpoints").join(WORKSPACE);
        Self {
            _temp: temp,
            ws: Workspace {
                root,
                home,
                executable,
            },
            dev,
            store,
        }
    }

    fn edit_middle_line(&self) -> (String, String) {
        // The source HEAD differs from the workspace root's HEAD and index.
        let base = format!("{}middle\n{}", "before\n".repeat(14), "after\n".repeat(15));
        let file = self.dev.join("a");
        fs::write(&file, &base).unwrap();
        commit(&self.dev);
        let staged = base.replace("middle", "staged");
        let working = base.replace("middle", "working");
        fs::write(&file, &staged).unwrap();
        git(&self.dev, None, &["add", "a"]).unwrap();
        fs::write(file, &working).unwrap();
        (staged, working)
    }

    fn invoke(&self, args: &[&str]) -> Result<String> {
        let options = Args::try_parse_from(
            std::iter::once("session-checkpoint").chain(args.iter().copied()),
        )?
        .options;
        let mut out = Vec::new();
        self.ws.execute(&options.action, &mut out)?;
        Ok(String::from_utf8(out)?)
    }
}

#[test]
fn checkpoint_roundtrips_full_session_names_independently_of_shorter_labels() {
    let label = "p".repeat(48);
    for (source, target) in [
        ("s".repeat(49), "t".repeat(49)),
        (
            format!("_{}", "s".repeat(63)),
            format!("-{}", "t".repeat(63)),
        ),
        ("-dev".to_owned(), "--help".to_owned()),
    ] {
        let f = Fixture::with_source(&source);
        fs::write(f.dev.join("a"), "working copy\n").unwrap();
        f.invoke(&["save", "--", &source, &label]).unwrap();
        assert!(
            f.invoke(&["list"])
                .unwrap()
                .starts_with(&format!("{label} {source} "))
        );
        f.invoke(&["restore", &label, &format!("--into={target}")])
            .unwrap();
        let copy = f.dev.with_file_name(&target);
        assert_eq!(fs::read(copy.join("a")).unwrap(), b"working copy\n");
        assert_eq!(
            value(&copy, &["symbolic-ref", "HEAD"]).unwrap(),
            format!("refs/heads/usagi/{target}")
        );
    }
}

#[test]
fn checkpoint_keeps_same_size_edits_when_file_and_index_timestamps_match() {
    use std::time::{Duration, UNIX_EPOCH};

    let source = "s".repeat(49);
    let f = Fixture::with_source(&source);
    let file = f.dev.join("a");
    let index = PathBuf::from(
        value(
            &f.dev,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )
        .unwrap(),
    );
    // Reproduce Git's racy-clean window without depending on filesystem
    // timestamp precision or the speed of the test runner.
    let stamp = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let set_stamp = |path: &Path| {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
    };
    git(&f.dev, None, &["config", "core.trustctime", "false"]).unwrap();
    set_stamp(&file);
    git(&f.dev, None, &["add", "--", "a"]).unwrap();
    fs::write(&file, "work").unwrap(); // Same size as "old\n".
    set_stamp(&file);
    set_stamp(&index);

    f.invoke(&["save", &source, "point"]).unwrap();
    assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), stamp);
    f.invoke(&["restore", "point", "--into", "copy"]).unwrap();
    let copy = f.dev.with_file_name("copy");
    assert_eq!(git(&copy, None, &["show", ":a"]).unwrap(), b"old\n");
    assert_eq!(fs::read(copy.join("a")).unwrap(), b"work");
}

#[test]
fn checkpoint_option_shaped_target_is_a_name_and_cannot_reuse_a_branch() {
    let base = "refs/heads/checkpoint-test";
    let cli = crate::cli::Cli::try_parse_from([
        "usagi", "session", "--json", "create", "--base", base, "--", "--help",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(crate::cli::Command::Session {
            command: crate::cli::SessionCommand::Create { name: Some(name), base_ref: Some(branch), .. },
            ..
        }) if name == "--help" && branch == base
    ));

    let f = Fixture::new();
    f.invoke(&["save", "dev", "point"]).unwrap();
    git(&f.ws.root, None, &["branch", "usagi/--help"]).unwrap();
    let error = f
        .invoke(&["restore", "point", "--into=--help"])
        .unwrap_err();
    assert_eq!(diagnostic(error).to_string(), "target must be new");
    assert!(!f.dev.with_file_name("--help").exists());
}

#[test]
fn checkpoint_rejects_unsafe_session_names_and_keeps_label_restrictions() {
    let f = Fixture::new();
    for name in [
        "../outside",
        "nested/path",
        "evil\\name",
        ".",
        &"x".repeat(65),
    ] {
        for args in [
            vec!["save", name, "point"],
            vec!["restore", "point", "--into", name],
        ] {
            let error = f.invoke(&args).unwrap_err();
            assert_eq!(diagnostic(error).to_string(), "invalid session name");
        }
    }
    for label in ["-name", "_name", "../outside", &"x".repeat(49)] {
        assert!(f.invoke(&["save", "--", "dev", label]).is_err());
        assert!(
            f.invoke(&["restore", "--into", "copy", "--", label])
                .is_err()
        );
    }
    assert!(!f.store.exists());
}

#[test]
fn checkpoint_roundtrips_middle_edits_even_with_zero_diff_context() {
    let f = Fixture::new();
    let (staged, working) = f.edit_middle_line();
    let index = f.ws.root.join(".git/index");
    let before = fs::read(&index).unwrap();
    git(&f.dev, None, &["config", "diff.context", "0"]).unwrap();
    f.invoke(&["save", "dev", "point"]).unwrap();
    git(&f.dev, None, &["config", "diff.context", "3"]).unwrap();
    f.invoke(&["restore", "point", "--into", "copy"]).unwrap();
    let copy = f.dev.with_file_name("copy");
    assert_eq!(
        git(&copy, None, &["show", ":a"]).unwrap(),
        staged.as_bytes()
    );
    assert_eq!(fs::read_to_string(copy.join("a")).unwrap(), working);
    assert_eq!(fs::read(index).unwrap(), before);
}

#[test]
fn checkpoint_rejects_old_inapplicable_patches_before_creating_a_session() {
    let f = Fixture::new();
    f.edit_middle_line();
    f.invoke(&["save", "dev", "old"]).unwrap();
    let file = f.store.join("old.json");
    let valid = fs::read(&file).unwrap();
    let zero_context = git(&f.dev, None, &["diff", "-U0", "HEAD", "--"]).unwrap();
    for patch in 0..2 {
        let mut record: Record = serde_json::from_slice(&valid).unwrap();
        record.patches[patch] = STANDARD.encode(&zero_context);
        let bytes = serde_json::to_vec(&record).unwrap();
        pin(&f.ws.root, &reference(WORKSPACE, &bytes), &record.head).unwrap();
        fs::write(&file, bytes).unwrap();
        let refs = value(&f.ws.root, &["show-ref"]).unwrap();
        let error = f.invoke(&["restore", "old", "--into", "copy"]).unwrap_err();
        assert!(!f.dev.with_file_name("copy").exists());
        assert_eq!(value(&f.ws.root, &["show-ref"]).unwrap(), refs);
        assert_eq!(
            diagnostic(error).to_string(),
            "checkpoint patch does not apply to the saved HEAD"
        );
    }
}

#[test]
fn checkpoint_roundtrip_preserves_binary_staging_and_private_files() {
    let f = Fixture::new();
    fs::write(f.dev.join("a"), b"staged\0data").unwrap();
    fs::write(f.dev.join("new"), "added").unwrap();
    git(&f.dev, None, &["add", "a", "new"]).unwrap();
    fs::write(f.dev.join("a"), b"working\0data").unwrap();
    fs::write(f.dev.join("new"), "edited").unwrap();
    fs::remove_file(f.dev.join("b")).unwrap();
    fs::write(f.dev.join("skip"), "private").unwrap();
    fs::write(f.dev.join("include me"), b"\0ok").unwrap();
    let index = value(
        &f.dev,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )
    .unwrap();
    let before = fs::read(&index).unwrap();
    f.invoke(&["save", "dev", "point", "--include", "include me"])
        .unwrap();
    assert!(f.invoke(&["save", "dev", "point"]).is_err());
    assert!(f.invoke(&["list"]).unwrap().starts_with("point dev "));
    f.invoke(&["restore", "point", "--into", "copy"]).unwrap();
    let copy = f.ws.root.join(".usagi/sessions/copy");
    assert_eq!(fs::read(index).unwrap(), before);
    assert_eq!(git(&copy, None, &["show", ":a"]).unwrap(), b"staged\0data");
    assert_eq!(fs::read(copy.join("a")).unwrap(), b"working\0data");
    assert_eq!(value(&copy, &["show", ":new"]).unwrap(), "added");
    assert_eq!(fs::read(copy.join("new")).unwrap(), b"edited");
    assert!(!copy.join("b").exists() && !copy.join("skip").exists());
    assert_eq!(fs::read(copy.join("include me")).unwrap(), b"\0ok");
    assert_eq!(
        fs::read(copy.join("artifacts/.index.json")).unwrap(),
        b"[]\n"
    );
    assert_eq!(
        fs::metadata(f.store.join("point.json")).unwrap().mode() & 0o777,
        0o600
    );
}

#[test]
fn checkpoint_includes_only_literal_paths_after_a_dot_slash_prefix() {
    let f = Fixture::new();
    let (_, working) = f.edit_middle_line();
    let index = git(&f.dev, None, &["ls-files", "--stage"]).unwrap();
    let selected = ["./docs[1].md", "./draft*.txt", "./:name", "./-notes"];
    let skipped = ["docs1.md", "draft1.txt", "name"];
    let mut args = vec!["save", "dev", "point"];
    for item in selected {
        fs::write(f.dev.join(item), item).unwrap();
        args.extend(["--include", item]);
    }
    for item in skipped {
        fs::write(f.dev.join(item), item).unwrap();
    }

    f.invoke(&args).unwrap();
    f.invoke(&["restore", "point", "--into", "copy"]).unwrap();
    let copy = f.dev.with_file_name("copy");
    for item in selected {
        assert_eq!(fs::read_to_string(copy.join(item)).unwrap(), item);
    }
    for item in skipped {
        assert!(!copy.join(item).exists());
        assert_eq!(fs::read_to_string(f.dev.join(item)).unwrap(), item);
    }
    assert_eq!(git(&copy, None, &["ls-files", "--stage"]).unwrap(), index);
    assert_eq!(fs::read_to_string(copy.join("a")).unwrap(), working);
}

#[test]
fn checkpoint_recreated_file_requires_opt_in() {
    let f = Fixture::new();
    git(&f.dev, None, &["rm", "-q", "b"]).unwrap();
    fs::write(f.dev.join("b"), "again").unwrap();
    f.invoke(&["save", "dev", "tracked"]).unwrap();
    f.invoke(&["save", "dev", "extra", "--include", "b"])
        .unwrap();
    for name in ["tracked", "extra"] {
        f.invoke(&["restore", name, "--into", name]).unwrap();
        let path = f.ws.root.join(".usagi/sessions").join(name);
        assert_eq!(git(&path, None, &["ls-files", "b"]).unwrap(), b"");
        assert_eq!(path.join("b").exists(), name == "extra");
    }
}

#[test]
fn checkpoint_setup_cannot_hide_changes_or_replace_session() {
    let f = Fixture::new();
    fs::write(f.dev.join("b"), "staged").unwrap();
    git(&f.dev, None, &["add", "b"]).unwrap();
    fs::write(f.dev.join("b"), "work").unwrap();
    f.invoke(&["save", "dev", "point"]).unwrap();
    assert!(f.invoke(&["restore", "point", "--into", "dev"]).is_err());
    for name in [
        "dirty",
        "mismatch",
        "wrong",
        "moved",
        "live",
        "ignored",
        "modified",
        "assume-unchanged",
        "skip-worktree",
    ] {
        assert!(f.invoke(&["restore", "point", "--into", name]).is_err());
        let path = f.ws.root.join(".usagi/sessions").join(name);
        assert_eq!(fs::read(path.join("b")).unwrap(), b"old\n");
        assert_eq!(value(&path, &["show", ":b"]).unwrap(), "old");
    }
    assert_eq!(
        git(&f.ws.root, None, &["branch", "--list", "checkpoint-*"]).unwrap(),
        b""
    );
}

#[test]
fn checkpoint_refuses_unsafe_paths_and_unsupported_index() {
    let f = Fixture::new();
    fs::write(f.dev.join("file.secret"), "secret").unwrap();
    symlink("a", f.dev.join("link")).unwrap();
    for item in ["file.secret", "link", ".", "../a", "a", ".git"] {
        for path in [item, &format!("./{item}")] {
            assert!(
                f.invoke(&["save", "dev", "bad", "--include", path])
                    .is_err()
            );
        }
    }
    for name in ["artifacts", ".work"] {
        fs::create_dir(f.dev.join(name)).unwrap();
        let item = format!("{name}/data");
        fs::write(f.dev.join(&item), "x").unwrap();
        assert!(
            f.invoke(&["save", "dev", "bad", "--include", &item])
                .is_err()
        );
    }
    git(&f.dev, None, &["add", ".work/data"]).unwrap();
    assert!(f.invoke(&["save", "dev", "bad"]).is_err());
    fs::write(f.dev.join("intent"), "new").unwrap();
    git(&f.dev, None, &["add", "-N", "intent"]).unwrap();
    assert!(capture(&f.dev, &[]).is_err());
    let real = f.dev.with_file_name("real");
    fs::rename(&f.dev, &real).unwrap();
    symlink(real, &f.dev).unwrap();
    assert!(f.invoke(&["save", "dev", "bad"]).is_err());
    fs::remove_file(&f.dev).unwrap();
    fs::create_dir(&f.dev).unwrap();
    git(&f.dev, None, &["init", "-q", "-b", "usagi/dev"]).unwrap();
    assert!(f.invoke(&["save", "dev", "bad"]).is_err());
}

#[test]
fn checkpoint_reads_original_bytes_and_checks_ref_before_creation() {
    let f = Fixture::new();
    let head = value(&f.dev, &["rev-parse", "HEAD"]).unwrap();
    let data = format!(
        r#"{{"label": "old", "source": "dev", "ids": ["{WORKSPACE}", "22222222-2222-4222-8222-222222222222", "44444444-4444-4444-8444-444444444444"], "head": "{head}", "patches": ["", ""]}}"#
    );
    f.invoke(&["list"]).unwrap();
    fs::write(f.store.join("ignored.txt"), "unused").unwrap();
    f.invoke(&["list"]).unwrap();
    let file = f.store.join("old.json");
    let unsafe_source = data.replace("\"dev\"", "\"../outside\"");
    fs::write(&file, &unsafe_source).unwrap();
    pin(
        &f.ws.root,
        &reference(WORKSPACE, unsafe_source.as_bytes()),
        &head,
    )
    .unwrap();
    assert!(f.ws.read(&file, WORKSPACE).is_err());
    fs::write(&file, &data).unwrap();
    pin(&f.ws.root, &reference(WORKSPACE, data.as_bytes()), &head).unwrap();
    let other = f.store.join("other.json");
    fs::copy(&file, &other).unwrap();
    assert!(f.invoke(&["list"]).is_err());
    let mut record = f.ws.read(&file, WORKSPACE).unwrap();
    record.patches[0] = STANDARD.encode("malformed");
    let error = f.ws.restore(&Value::Null, &record, "anything").unwrap_err();
    assert_eq!(
        diagnostic(error).to_string(),
        "cannot parse checkpoint patch"
    );
    git(
        &f.ws.root,
        None,
        &["worktree", "remove", ".usagi/sessions/dev"],
    )
    .unwrap();
    fs::remove_dir(f.dev.parent().unwrap()).unwrap();
    f.invoke(&["restore", "old", "--into", "again"]).unwrap();
    fs::write(file, format!("{data} ")).unwrap();
    assert!(f.invoke(&["restore", "old", "--into", "blocked"]).is_err());
    assert!(!f.dev.with_file_name("blocked").exists());
}

#[test]
fn checkpoint_guards_and_redaction() {
    let f = Fixture::new();
    assert!(f.invoke(&["save", "dev", "name", "--inc", "a"]).is_err());
    assert!(f.invoke(&["restore", "name", "--int", "a"]).is_err());
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_COUNT",
        "GIT_COMMON_DIR",
    ] {
        assert!(check_variable(key.as_bytes()).is_err());
    }
    let command = ["usagi", "session-checkpoint", "save", "dev", "../x"]
        .into_iter()
        .map(Into::into)
        .collect();
    assert!(crate::cli::run(command, "1", &mut Vec::new(), &mut Vec::new()).is_err());
    assert_eq!(
        diagnostic(checkpoint_label("../x").unwrap_err()).to_string(),
        "invalid name"
    );
    let mut nested = Fixture::new();
    nested.ws.root.push(".usagi");
    assert!(nested.invoke(&["list"]).is_err());
    fs::write(f.ws.root.join("mutate"), "").unwrap();
    assert!(f.invoke(&["save", "dev", "race"]).is_err());
    assert!(!f.store.join("race.json").exists());
    assert!(
        !diagnostic(anyhow::anyhow!(String::from("private")))
            .to_string()
            .contains("private")
    );
}
