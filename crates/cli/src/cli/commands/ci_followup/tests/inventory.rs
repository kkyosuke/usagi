use super::*;

#[test]
fn wrong_or_replaced_pull_request_is_refused() {
    let f = Fixture::new();
    let plan = f.plan();
    let original = f.get("pr");
    for (key, value) in [
        ("ref", json!("other")),
        ("sha", json!("0".repeat(40))),
        ("repo", json!({"full_name":"fork/project"})),
    ] {
        let mut pr = original.clone();
        pr["head"][key] = value;
        f.put("pr", &pr);
        assert!(plan.verify_pr(&f.tools, &f.head).is_err());
    }
    f.put("pr", &original);
    fs::remove_file(f.file("pr.read")).unwrap();
    let mut changed = original;
    changed["head"]["sha"] = json!("a".repeat(40));
    f.put("pr.changed", &changed);
    assert!(f.invoke(true).is_err());
    f.unsent();
}

#[test]
fn only_latest_matching_completed_failure_is_eligible() {
    let f = Fixture::new();
    let plan = f.plan();
    let failure = || plan.failure(&f.tools, &f.head);
    let jobs = f.get("jobs");
    for (key, value) in [("name", "other"), ("conclusion", "cancelled")] {
        let mut data = jobs.clone();
        data["jobs"][0][key] = json!(value);
        f.put("jobs", &data);
        assert_eq!(failure().unwrap(), None);
    }
    let mut data = jobs.clone();
    data["total_count"] = json!(101);
    f.put("jobs", &data);
    assert!(failure().is_err());
    let mut wrong = jobs.clone();
    wrong["jobs"][0]["head_sha"] = json!("a".repeat(40));
    f.put("jobs", &wrong);
    assert!(failure().is_err());
    f.put("jobs", &jobs);
    let run = &f.get("runs")["workflow_runs"][0];
    let mut newer = run.clone();
    newer["run_number"] = json!(16);
    newer["conclusion"] = json!("success");
    f.put(
        "runs",
        &json!({"total_count":2,"workflow_runs":[newer,run]}),
    );
    assert_eq!(failure().unwrap(), None);
    let mut data = json!({"total_count":101,"workflow_runs":[run]});
    f.put("runs", &data);
    assert!(failure().is_err());
    data["total_count"] = json!(1);
    data["workflow_runs"][0]["workflow_id"] = json!(8);
    f.put("runs", &data);
    assert!(failure().is_err());
    data["workflow_runs"][0]["pull_requests"][0]["number"] = json!(99);
    f.put("runs", &data);
    assert_eq!(f.invoke(true).unwrap(), "no eligible failure\n");
    f.unsent();
}

#[test]
fn wrong_agent_active_or_interrupted_source_or_peer_blocks_resume() {
    let f = Fixture::new();
    let plan = f.plan();
    let original = f.get("agents");
    for (field, value) in [
        ("state", "live"),
        ("state", "interrupted"),
        ("agent_id", "other"),
        ("session_name", "wrong"),
    ] {
        let mut agents = original.clone();
        agents["runtimes"][0][field] = json!(value);
        f.put("agents", &agents);
        assert!(plan.target(&f.tools).is_err());
    }
    let mut agents = original;
    let mut peer = agents["runtimes"][0].clone();
    peer["state"] = json!("interrupted");
    peer["runtime"]["agent_runtime_id"] = json!(Uuid::new_v4().to_string());
    agents["runtimes"].as_array_mut().unwrap().push(peer);
    f.put("agents", &agents);
    assert!(plan.target(&f.tools).is_err());
    agents["runtimes"][1]["state"] = json!("reclaimed");
    f.put("agents", &agents);
    assert_eq!(plan.target(&f.tools).unwrap(), f.target);
    agents["runtimes"][1]["runtime"]["session_id"] = Value::Null;
    f.put("agents", &agents);
    assert_eq!(plan.target(&f.tools).unwrap(), f.target);
    f.unsent();
}

#[test]
fn unavailable_ambiguous_or_malformed_targets_are_refused() {
    let f = Fixture::new();
    let plan = f.plan();
    let original = f.get("inventory");
    for (key, value) in [
        ("/available", json!(false)),
        ("/provider", json!("other")),
        ("/target/source", json!("invalid")),
        ("/target/adapter_revision", json!(0)),
    ] {
        let mut bad = original.clone();
        *bad["resumable"][0].pointer_mut(key).unwrap() = value;
        f.put("inventory", &bad);
        assert!(plan.target(&f.tools).is_err());
    }
    let mut ambiguous = original.clone();
    ambiguous["resumable"]
        .as_array_mut()
        .unwrap()
        .push(original["resumable"][0].clone());
    f.put("inventory", &ambiguous);
    assert!(plan.target(&f.tools).is_err());
    let mut extra = original;
    extra["resumable"][0]["target"]["extra"] = json!("sensitive payload");
    f.put("inventory", &extra);
    assert!(plan.target(&f.tools).is_err());
    f.unsent();
}

#[test]
fn recheck_refuses_a_late_peer_changed_source_or_replaced_job() {
    for change in ["peer", "source", "job"] {
        let f = Fixture::new();
        if change == "job" {
            let mut jobs = f.get("jobs");
            jobs["jobs"][0]["id"] = json!(790);
            f.put("jobs.changed", &jobs);
        } else {
            let mut inventory = f.get("inventory");
            if change == "source" {
                inventory["resumable"][0]["target"]["source"] = json!(Uuid::new_v4().to_string());
            } else {
                let mut peer = inventory["runtimes"][0].clone();
                peer["state"] = json!("live");
                peer["runtime"]["agent_runtime_id"] = json!(Uuid::new_v4().to_string());
                inventory["runtimes"].as_array_mut().unwrap().push(peer);
            }
            f.put("inventory.changed", &inventory);
        }
        assert!(f.invoke(true).is_err());
        f.unsent();
    }
}
