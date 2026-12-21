//! Local worktrees and deterministic, offline replacements for gh and usagi.
use super::*;
use clap::Parser as _;
use serde_json::json;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

const FAKE: &str = r#"#!/bin/sh
set -eu
test "$GH_PROMPT_DISABLED" = 1
if test "$1" = api; then
  test "$2 $3 $4 $5" = '--hostname github.com --method GET'
  case "$6" in
    repos/owner/project/pulls/42) name=pr ;;
    "repos/owner/project/actions/workflows/7/runs?event=pull_request&head_sha=$(cat head)&per_page=100") name=runs ;;
    'repos/owner/project/actions/runs/123/attempts/2/jobs?per_page=100') name=jobs ;;
    *) exit 1 ;;
  esac
else
  test "$1 $2" = 'session --json'
  case "$3" in
    agents) name=agents ;;
    resume-inventory) name=inventory ;;
    resume-exact)
      test "$5" = --headless-prompt
      printf '%s\n%s\n' "$4" "$6" >> sent
      if test -e fail; then echo 'sensitive payload' >&2; exit 1; fi
      name=reply ;;
    *) exit 1 ;;
  esac
fi
if test "$name" = pr && test -f pr.read && test -f hide-on-recheck; then
  git -C .usagi/sessions/dev update-index --skip-worktree tracked
  echo hidden > .usagi/sessions/dev/tracked
fi
if test -f "$name.read" && test -f "$name.changed"; then
  cat "$name.changed"
else
  touch "$name.read"
  cat "$name"
fi
"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = confined_git_command(dir);
    cmd.args([
        "-c",
        "user.email=test@example.org",
        "-c",
        "user.name=Test",
        "-c",
        "commit.gpgSign=false",
    ]);
    cmd.args(args);
    String::from_utf8(run(cmd, 30).unwrap())
        .unwrap()
        .trim()
        .to_owned()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    tools: Tools,
    session: PathBuf,
    head: String,
    target: Value,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        git(
            &root,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/project.git",
            ],
        );
        fs::write(root.join("tracked"), "base\n").unwrap();
        git(&root, &["add", "tracked"]);
        git(&root, &["commit", "-qm", "base"]);
        let session = root.join(".usagi/sessions/dev");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "usagi/dev",
                session.to_str().unwrap(),
            ],
        );
        let head = git(&root, &["rev-parse", "HEAD"]);
        fs::write(root.join("head"), &head).unwrap();
        let binary = root.join("fake");
        fs::write(&binary, FAKE).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let tools = Tools {
            root: root.clone(),
            home: root,
            gh: binary.clone(),
            usagi: binary,
        };
        let workspace = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let agent = Uuid::new_v4().to_string();
        let runtime = Uuid::new_v4().to_string();
        let continuation = Uuid::new_v4().to_string();
        let source = Uuid::new_v4().to_string();
        let target = json!({"continuation":continuation,"source":source,"workspace_id":workspace,
            "session_id":session_id,"runtime_id":runtime,"worktree_id":Uuid::new_v4().to_string(),"adapter_revision":8});
        let row = json!({"state":"sleeping","session_name":"dev","agent_id":agent,"continuation":continuation,
            "runtime":{"session_id":session_id,"agent_runtime_id":runtime}});
        let item =
            json!({"available":true,"provider":"codex","runtime_id":runtime,"target":target});
        let data = Self {
            _tmp: tmp,
            tools,
            session,
            head,
            target,
        };
        data.put(
            "plan",
            &json!({"repo":"owner/project","pr":42,"workflow_id":7,"jobs":["Rust lint"],
            "max_attempts":1,"session":"dev","workspace_id":workspace,"session_id":session_id,
            "agent_id":agent,"continuation":continuation}),
        );
        data.put(
            "agents",
            &json!({"workspace_id":workspace, "runtimes":[row]}),
        );
        data.put(
            "inventory",
            &json!({"workspace_id":workspace,"resumable":[item],"runtimes":[row]}),
        );
        data.put(
            "reply",
            &json!({"continuation":continuation,"resume_relation":{"source":source}}),
        );
        let repo = json!({"full_name":"owner/project"});
        data.put(
            "pr",
            &json!({"number":42,"state":"open","base":{"repo":repo},
            "head":{"ref":"usagi/dev","sha":data.head,"repo":repo},"body":"sensitive payload"}),
        );
        data.put("runs", &json!({"total_count":1,"workflow_runs":[{"id":123,"run_number":15,"workflow_id":7,
            "run_attempt":2,"pull_requests":[{"number":42}],"event":"pull_request","head_sha":data.head,
            "head_repository":repo,"head_branch":"usagi/dev","status":"completed","conclusion":"failure"}]}));
        data.put("jobs", &json!({"total_count":1,"jobs":[{"id":789,"run_id":123,"head_sha":data.head,
            "name":"Rust lint","status":"completed","conclusion":"failure","steps":["sensitive payload"]}]}));
        data
    }

    fn file(&self, key: &str) -> PathBuf {
        self.tools.root.join(key)
    }

    fn put(&self, key: &str, data: &Value) {
        fs::write(self.file(key), data.to_string()).unwrap();
    }

    fn get(&self, key: &str) -> Value {
        decode(&fs::read(self.file(key)).unwrap()).unwrap()
    }

    fn plan(&self) -> Plan {
        Plan::read(&self.file("plan")).unwrap()
    }

    fn invoke(&self, apply: bool) -> Result<String> {
        let cmd = CiFollowup {
            plan: self.file("plan"),
            apply,
        };
        let mut output = Vec::new();
        let outcome = cmd.execute(&self.tools, &mut output)?;
        assert_eq!(outcome, RunOutcome::Exit(0));
        Ok(String::from_utf8(output)?)
    }

    fn unsent(&self) {
        assert!(!self.file("sent").exists());
        assert!(!self.file(".usagi-ci-followup").exists());
    }
}

#[test]
fn exact_prompt_and_private_reservation_only_once_per_head() {
    let f = Fixture::new();
    let mut plan = f.get("plan");
    plan["max_attempts"] = json!(3);
    f.put("plan", &plan);
    let info = format!("{} run 123 job 789\n", f.head);
    assert_eq!(f.invoke(false).unwrap(), format!("eligible {info}"));
    f.unsent();
    assert_eq!(f.invoke(true).unwrap(), format!("accepted {info}"));
    assert_eq!(f.invoke(true).unwrap(), format!("{SPENT}\n"));
    let sent = fs::read_to_string(f.file("sent")).unwrap();
    assert_eq!(sent.lines().count(), 2);
    let (target, prompt) = sent.split_once('\n').unwrap();
    assert_eq!(decode(target.as_bytes()).unwrap(), f.target);
    assert!(prompt.contains(&f.head));
    assert!(prompt.contains("123 job 789"));
    assert!(!prompt.contains("sensitive payload"));
    assert!(!prompt.contains("Rust lint"));
    assert!(prompt.contains("Do not push"));
}

#[test]
fn invalid_plans_and_abbreviated_apply_are_rejected() {
    for arg in ["--a", "--app"] {
        assert!(crate::cli::Cli::try_parse_from(["usagi", "ci-followup", "plan", arg]).is_err());
    }
    let f = Fixture::new();
    let valid = f.get("plan");
    for name in ["-dev", "_dev", &"x".repeat(64)] {
        let mut plan = valid.clone();
        plan["session"] = json!(name);
        f.put("plan", &plan);
        assert_eq!(f.plan().session, name);
    }
    for (field, value) in [
        ("jobs", json!(["same", "same"])),
        ("jobs", json!(["   "])),
        ("jobs", json!(["a\nb"])),
        ("jobs", json!([])),
        ("repo", json!("owner/../x")),
        ("session", json!("../bad")),
        ("session", json!("x".repeat(65))),
        ("max_attempts", json!(4)),
        ("pr", json!(true)),
        ("pr", json!(0)),
        ("workspace_id", json!("bad")),
        ("extra", json!("sensitive payload")),
    ] {
        let mut bad = valid.clone();
        bad[field] = value;
        f.put("plan", &bad);
        assert!(Plan::read(&f.file("plan")).is_err());
    }
    let args = vec![
        "usagi".into(),
        "ci-followup".into(),
        f.file("plan").into_os_string(),
    ];
    let err = crate::cli::run(args, "test", &mut Vec::new(), &mut Vec::new()).unwrap_err();
    assert!(!err.to_string().contains("sensitive payload"));
    fs::write(f.file("plan"), r#"{"pr":1,"pr":2}"#).unwrap();
    assert!(Plan::read(&f.file("plan")).is_err());
    f.put("plan", &json!([]));
    assert!(Plan::read(&f.file("plan")).is_err());
    fs::write(f.file("plan"), vec![b' '; 1024 * 1024 + 1]).unwrap();
    assert!(Plan::read(&f.file("plan")).is_err());
    let mut valid = valid;
    valid["jobs"] = json!(["日本語 e\u{301} 🐇 ☑️"]);
    f.put("plan", &valid);
    assert_eq!(f.plan().jobs, ["日本語 e\u{301} 🐇 ☑️"]);
    f.unsent();
}

#[test]
fn uncertain_delivery_spends_the_attempt_across_commits() {
    let f = Fixture::new();
    fs::write(f.file("fail"), "").unwrap();
    let err = f.invoke(true).unwrap_err();
    assert!(!err.to_string().contains("sensitive payload"));
    git(&f.session, &["commit", "--allow-empty", "-qm", "next"]);
    let next = git(&f.session, &["rev-parse", "HEAD"]);
    assert_ne!(f.head, next);
    fs::write(f.file("head"), &next).unwrap();
    for (key, pointer) in [
        ("pr", "/head/sha"),
        ("runs", "/workflow_runs/0/head_sha"),
        ("jobs", "/jobs/0/head_sha"),
    ] {
        let mut updated = f.get(key);
        *updated.pointer_mut(pointer).unwrap() = json!(next);
        f.put(key, &updated);
    }
    assert_eq!(f.invoke(true).unwrap(), format!("{SPENT}\n"));
    assert_eq!(
        fs::read_to_string(f.file("sent")).unwrap().lines().count(),
        2
    );
}

#[test]
fn unexpected_reply_spends_the_attempt() {
    let f = Fixture::new();
    let mut reply = f.get("reply");
    reply["resume_relation"]["source"] = json!(Uuid::new_v4().to_string());
    f.put("reply", &reply);
    assert!(f.invoke(true).is_err());
    assert_eq!(f.invoke(true).unwrap(), format!("{SPENT}\n"));
    assert_eq!(
        fs::read_to_string(f.file("sent")).unwrap().lines().count(),
        2
    );
}

#[test]
fn legacy_ledger_name_privacy_and_locking_are_preserved() {
    let f = Fixture::new();
    let plan = f.plan();
    let parent = f.file(".usagi-ci-followup");
    let ledger = parent.join("3e0132af918cffbba715283e7ed4632d84cc52a2f1734020c1a5b0c0a0e7b6ee");
    let reserve = |apply| plan.reserve(&f.tools.home, &f.head, apply);
    symlink(&f.tools.home, &parent).unwrap();
    assert!(reserve(false).is_err());
    fs::remove_file(&parent).unwrap();
    drop(lock_private(&parent).unwrap());
    assert!(reserve(false).unwrap());
    assert!(!ledger.exists());
    symlink(&parent, &ledger).unwrap();
    assert!(reserve(true).is_err());
    fs::remove_file(&ledger).unwrap();
    let held = lock_private(&ledger).unwrap();
    assert!(reserve(true).is_err());
    drop(held);
    fs::write(ledger.join("invalid"), "").unwrap();
    assert!(reserve(true).is_err());
    fs::remove_file(ledger.join("invalid")).unwrap();
    assert!(reserve(false).unwrap());
    assert!(!ledger.join(&f.head).exists());
    assert!(reserve(true).unwrap());
    let meta = fs::metadata(ledger.join(&f.head)).unwrap();
    assert_eq!(meta.len(), 0);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert!(!reserve(true).unwrap());
}

#[test]
fn index_flags_cannot_hide_edits_from_ci_followup() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let f = Fixture::new();
        git(&f.session, &["update-index", flag, "tracked"]);
        fs::write(f.session.join("tracked"), "hidden edit\n").unwrap();
        assert_eq!(git(&f.session, &["status", "--porcelain"]), "");
        for apply in [false, true] {
            let error = f.invoke(apply).unwrap_err();
            assert!(error.to_string().contains("index flags"), "{flag}: {error}");
        }
        f.unsent();
        assert!(!f.file("pr.read").exists());
    }
}

#[test]
fn index_flags_are_rechecked_before_reserving_an_attempt() {
    let f = Fixture::new();
    fs::write(f.file("hide-on-recheck"), "").unwrap();
    let error = f.invoke(true).unwrap_err();
    assert!(error.to_string().contains("index flags"), "{error}");
    assert!(f.file("inventory.read").exists());
    f.unsent();
}

#[test]
fn wrong_checkout_and_dirty_session_are_refused() {
    let f = Fixture::new();
    let plan = f.plan();
    let root = &f.tools.root;
    assert!(plan.checkout(&root.join(".usagi")).is_err());
    let dirty = f.session.join("untracked");
    fs::write(&dirty, "change").unwrap();
    assert!(plan.checkout(root).is_err());
    fs::remove_file(dirty).unwrap();
    git(&f.session, &["switch", "-qc", "other"]);
    assert!(plan.checkout(root).is_err());
    git(&f.session, &["switch", "-q", "usagi/dev"]);
    git(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:OWNER/project",
        ],
    );
    assert_eq!(plan.checkout(root).unwrap(), f.head);
    git(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/fork/project",
        ],
    );
    assert!(plan.checkout(root).is_err());
    f.unsent();
}

mod inventory;
