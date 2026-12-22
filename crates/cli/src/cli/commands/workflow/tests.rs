use super::*;
use serde_json::json;
use std::os::unix::fs::{PermissionsExt, symlink};

struct Fixture {
    _temp: tempfile::TempDir,
    tools: Tools,
    directory: PathBuf,
    args: Workflow,
    plan: Value,
    agents: Value,
    head: String,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let tools = Tools {
            usagi: root.join("usagi"),
            root: root.clone(),
        };
        fs::write(
            &tools.usagi,
            r#"#!/bin/sh
set -eu
test -z "${GIT_DIR-}"
test "$1" = session
test "$2" = --json
if test "$3" = agents; then cat agents; exit; fi
test "$3 $4 $5 $6" = "prompt --mode live --"
printf '%s %s\n' "$7" "$8" >> calls
if test -f fail; then echo secret >&2; exit 3; fi
if test -f queue; then echo '{"name":"dev","delivered_to":"queue","queued":true}'; exit; fi
printf '{"name":"%s","delivered_to":"live","queued":false}' "$7"
"#,
        )
        .unwrap();
        fs::set_permissions(&tools.usagi, fs::Permissions::from_mode(0o700)).unwrap();
        let git = |args: &[&str]| tools.git(args).unwrap();
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.org"]);
        git(&["config", "commit.gpgSign", "false"]);
        git(&["commit", "--allow-empty", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["branch", "usagi/dev"]);
        git(&["branch", "usagi/docs"]);
        fs::write(root.join("file"), "updated").unwrap();
        git(&["add", "file"]);
        git(&["commit", "-qm", "change"]);
        let head = git(&["rev-parse", "HEAD"]);
        let mut plan = json!({"flow":"demo", "base":base, "workspace_id":Uuid::new_v4().to_string(),
        "tasks":{
            "dev":{"needs":[],"brief":"secret 日本語 か\u{3099}"},
            "docs":{"needs":["dev","check"],"brief":"write docs"},
            "check":{"needs":["dev"],"review":"dev"}
        }});
        let mut rows = Vec::new();
        for name in ["dev", "check", "docs"] {
            let task = &mut plan["tasks"][name];
            task["agent_id"] = json!(Uuid::new_v4().to_string());
            task["session_id"] = json!(Uuid::new_v4().to_string());
            rows.push(
                json!({"state":"live", "reported_phase":"ready","session_name":name,
                "runtime":{"session_id":task["session_id"]},"agent_id":task["agent_id"]}),
            );
        }
        let agents = json!({"workspace_id": plan["workspace_id"], "runtimes":rows});
        let args = Workflow {
            plan: root.join("plan"),
            apply: true,
            complete: None,
            confirm_delivered: None,
        };
        Self {
            _temp: temp,
            tools,
            directory: root.join("ledger"),
            args,
            plan,
            agents,
            head,
        }
    }

    fn invoke(&self) -> Result<String> {
        self.prepare();
        let mut out = Vec::new();
        self.args.advance(&self.directory, &self.tools, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    fn prepare(&self) {
        fs::write(&self.args.plan, self.plan.to_string()).unwrap();
        fs::write(self.tools.root.join("agents"), self.agents.to_string()).unwrap();
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.tools.root.join("calls")).unwrap()
    }
}

#[test]
fn workflow_dry_run_dispatch_and_legacy_digest() {
    assert_eq!(
        digest(&json!({"t":["日本🦀", "q\",:z", "next"], "a":"a\\b"})),
        "42ebf63cfd45b967665dad8a84601462ecc730aea03f4bcc2cc2ad256bb35ebd"
    );
    let mut f = Fixture::new();
    // Exercise CLI parsing and dispatch before creating the plan. Even an
    // accidentally accepted flag must not read or lock the user's ledger.
    let args = vec![
        "usagi".into(),
        "session-workflow".into(),
        f.args.plan.clone().into_os_string(),
    ];
    for flag in ["--a", "--complete=dev=sha", "--confirm-delivered=dev"] {
        let mut invalid = args.clone();
        invalid.push(flag.into());
        assert_eq!(
            crate::cli::run(invalid, "1", &mut Vec::new(), &mut Vec::new()).unwrap(),
            RunOutcome::Exit(2)
        );
    }
    assert!(crate::cli::run(args, "1", &mut Vec::new(), &mut Vec::new()).is_err());

    f.args.apply = false;
    f.prepare();
    let mut out = Vec::new();
    assert_eq!(
        f.args.run_in(&f.directory, &mut out).unwrap(),
        RunOutcome::Exit(0)
    );
    let status = String::from_utf8(out).unwrap();
    assert!(status.contains("eligible dev"));
    assert!(status.contains("blocked check"));
    assert!(!f.directory.exists());
}

#[test]
fn workflow_task_keys_are_session_names_and_flow_ids_keep_their_own_rules() {
    let mut f = Fixture::new();
    let task = f.plan["tasks"]["dev"].clone();
    f.plan["tasks"] = json!({"--help": task});
    f.agents["runtimes"][0]["session_name"] = json!("--help");
    f.tools.git(&["branch", "usagi/--help"]).unwrap();
    assert!(f.invoke().unwrap().contains("sent --help"));
    assert!(f.calls().starts_with("--help "));

    for (name, accepted) in [
        ("_name", true),
        (&"x".repeat(64), true),
        ("../outside", false),
        (&"x".repeat(65), false),
    ] {
        f.plan["tasks"] = json!({(name): task});
        let plan: Plan = serde_json::from_value(f.plan.clone()).unwrap();
        assert_eq!(plan.order().is_ok(), accepted);
    }
    assert!(!valid_flow_id("--help"));
}

#[test]
fn approve_exact_new_commit_then_review_and_unlock_dependent() {
    let mut f = Fixture::new();
    assert!(f.invoke().unwrap().contains("sent dev"));
    assert!(f.invoke().unwrap().contains("awaiting approval dev"));
    assert_eq!(f.calls().lines().count(), 1);
    f.args.complete = Some(format!("dev={}", f.head));
    assert!(f.invoke().is_err());
    f.agents["runtimes"][0]["reported_phase"] = json!("ended");
    assert!(f.invoke().is_err());
    f.tools
        .git(&["branch", "-f", "usagi/dev", &f.head])
        .unwrap();
    assert!(f.invoke().unwrap().contains("approved dev"));
    f.args.complete = None;
    let base = f.plan["base"].as_str().unwrap();
    f.tools.git(&["branch", "-f", "usagi/dev", base]).unwrap();
    assert!(f.invoke().is_err());
    f.tools
        .git(&["branch", "-f", "usagi/dev", &f.head])
        .unwrap();
    f.tools.git(&["replace", &f.head, base]).unwrap();
    assert!(f.invoke().unwrap().contains("sent check"));
    assert!(f.calls().contains(&format!(
        "git --no-replace-objects --no-pager diff --no-ext-diff --no-textconv {base} {} --",
        f.head
    )));
    f.agents["runtimes"][1]["reported_phase"] = json!("ended");
    f.args.complete = Some(format!("check={base}"));
    assert!(f.invoke().is_err());
    f.args.complete = Some(format!("check={}", f.head));
    assert!(f.invoke().unwrap().contains("approved check"));
    f.args.complete = None;
    assert!(f.invoke().unwrap().contains("sent docs"));
    assert!(
        f.calls()
            .contains(&format!("dev={}, check={}", f.head, f.head))
    );
    assert_eq!(f.calls().lines().count(), 3);
    f.plan["tasks"]["docs"]["brief"] = json!("changed");
    assert!(f.invoke().is_err());
}

#[test]
fn uncertain_and_queued_sends_require_manual_confirmation() {
    for marker in ["fail", "queue"] {
        let mut f = Fixture::new();
        fs::write(f.tools.root.join(marker), "").unwrap();
        assert!(!f.invoke().unwrap_err().to_string().contains("secret"));
        assert!(
            f.invoke()
                .unwrap_err()
                .to_string()
                .contains("uncertain delivery: dev")
        );
        f.args.confirm_delivered = Some("check".into());
        assert!(f.invoke().is_err());
        f.args.confirm_delivered = Some("dev".into());
        assert!(f.invoke().unwrap().contains("confirmed delivery dev"));
        f.args.confirm_delivered = None;
        assert!(f.invoke().unwrap().contains("awaiting approval"));
        assert_eq!(f.calls().lines().count(), 1);
    }
}

#[test]
fn rejects_cycles_bad_fields_stale_agent_and_unsafe_ledgers() {
    let mut f = Fixture::new();
    fs::write(&f.args.plan, "[]").unwrap();
    assert!(
        f.args
            .advance(&f.directory, &f.tools, &mut Vec::new())
            .is_err()
    );
    for needs in [json!(["missing"]), json!(["check"]), json!(["dev"])] {
        f.plan["tasks"]["dev"]["needs"] = needs;
        assert!(f.invoke().is_err());
    }
    f.plan["tasks"]["dev"]["needs"] = json!([]);
    f.plan["tasks"]["dev"]["extra"] = json!(true);
    assert!(f.invoke().is_err());
    f.plan["tasks"]["dev"]
        .as_object_mut()
        .unwrap()
        .remove("extra");
    let mut extra = f.agents["runtimes"][0].clone();
    extra["state"] = json!("interrupted");
    f.agents["runtimes"].as_array_mut().unwrap().push(extra);
    assert!(f.invoke().is_err());
    f.agents["runtimes"].as_array_mut().unwrap().pop();
    f.agents["runtimes"][0]["agent_id"] = json!(Uuid::new_v4().to_string());
    assert!(f.invoke().is_err());
    f.agents["runtimes"][0]["agent_id"] = f.plan["tasks"]["dev"]["agent_id"].clone();
    let lock = lock_private(&f.directory).unwrap();
    assert!(f.invoke().is_err());
    drop(lock);
    symlink(f.tools.root.join("other"), f.directory.join("demo.json")).unwrap();
    assert!(f.invoke().is_err());
    assert!(!f.tools.root.join("calls").exists());
}

#[test]
fn existing_commit_cannot_count_as_new_work() {
    let mut f = Fixture::new();
    f.tools
        .git(&["branch", "-f", "usagi/dev", &f.head])
        .unwrap();
    f.invoke().unwrap();
    f.agents["runtimes"][0]["reported_phase"] = json!("ended");
    f.args.complete = Some(format!("dev={}", f.head));
    assert!(
        f.invoke()
            .unwrap_err()
            .to_string()
            .contains("no new commit")
    );
}

#[test]
fn plan_and_ledger_must_have_consistent_identities_and_approvals() {
    let f = Fixture::new();
    for (pointer, invalid) in [
        ("/flow", json!("../path")),
        ("/tasks/dev/agent_id", f.plan["workspace_id"].clone()),
        ("/tasks/check/review", json!("docs")),
        ("/tasks/dev/brief", json!("control\n")),
        ("/workspace_id", json!("invalid")),
    ] {
        let mut value = f.plan.clone();
        *value.pointer_mut(pointer).unwrap() = invalid;
        let plan: Plan = serde_json::from_value(value).unwrap();
        assert!(plan.order().is_err());
    }

    let plan: Plan = serde_json::from_value(f.plan.clone()).unwrap();
    let mut state = State::default();
    let mut raw = serde_json::to_value(&state).unwrap();
    raw.as_object_mut().unwrap().remove("pending");
    assert!(serde_json::from_value::<State>(raw).is_err());
    state.done.insert("dev".into(), f.head.clone());
    assert!(state.validate(&plan, "").is_err());
    state.sent.push("dev".into());
    assert!(state.validate(&plan, "").is_err());
    state.initial.insert("dev".into(), plan.base.clone());
    state.pending = Some("dev".into());
    assert!(state.validate(&plan, "").is_err());
    state.pending = None;
    state.sent.push("check".into());
    state.done.insert("check".into(), plan.base.clone());
    assert!(state.validate(&plan, "").is_err());
}

#[test]
fn wrong_workspace_empty_diff_and_tag_id_are_rejected() {
    let mut f = Fixture::new();
    f.args.complete = Some(format!("dev={}", f.head));
    assert!(f.invoke().is_err());
    f.args.complete = None;
    f.agents["workspace_id"] = json!(Uuid::new_v4().to_string());
    assert!(
        f.invoke()
            .unwrap_err()
            .to_string()
            .contains("wrong workspace")
    );
    let base = f.plan["base"].as_str().unwrap();
    assert!(
        f.tools
            .verify(base, "dev", base)
            .unwrap_err()
            .to_string()
            .contains("empty diff")
    );
    f.tools
        .git(&["tag", "-a", "-m", "tag", "start", base])
        .unwrap();
    f.plan["base"] = json!(f.tools.git(&["rev-parse", "refs/tags/start"]).unwrap());
    assert!(
        f.invoke()
            .unwrap_err()
            .to_string()
            .contains("expected base commit")
    );
    assert!(!f.tools.root.join("calls").exists());
}

#[test]
fn approval_releases_two_siblings_on_the_next_apply() {
    let mut f = Fixture::new();
    f.plan["tasks"]["docs"]["needs"] = json!(["dev"]);
    f.invoke().unwrap();
    f.tools
        .git(&["branch", "-f", "usagi/dev", &f.head])
        .unwrap();
    f.agents["runtimes"][0]["reported_phase"] = json!("ended");
    f.args.complete = Some(format!("dev={}", f.head));
    f.invoke().unwrap();
    assert_eq!(f.calls().lines().count(), 1);
    f.args.complete = None;
    let status = f.invoke().unwrap();
    assert!(status.ends_with("sent check\nsent docs\n"));
    f.invoke().unwrap();
    assert_eq!(f.calls().lines().count(), 3);
}
