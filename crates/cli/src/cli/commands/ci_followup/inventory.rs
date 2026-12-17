//! Bind a workflow attempt to an open, same-repository PR and the exact
//! continuation returned by two independent daemon inventories.
use super::{Plan, Tools, canonical_id, check};
use anyhow::{Context, Result};
use serde_json::Value;

fn rows<'a>(value: &'a Value, key: &str) -> Result<&'a [Value]> {
    Ok(value[key].as_array().context("missing inventory")?)
}

fn positive(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .filter(|id| *id > 0)
        .context("invalid CI identifier")
}

impl Plan {
    fn same_repo(&self, repo: &Value) -> bool {
        repo["full_name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(&self.repo))
    }

    pub(super) fn verify_pr(&self, tools: &Tools, head: &str) -> Result<()> {
        let pr = tools.api(self, &format!("pulls/{}", self.pr))?;
        let matches = pr["number"] == self.pr
            && pr["state"] == "open"
            && self.same_repo(&pr["base"]["repo"])
            && self.same_repo(&pr["head"]["repo"])
            && pr["head"]["ref"] == format!("usagi/{}", self.session)
            && pr["head"]["sha"] == head;
        check(matches, "expected an open same-repo PR at session HEAD")
    }

    pub(super) fn failure(&self, tools: &Tools, head: &str) -> Result<Option<(u64, u64, u64)>> {
        let path = format!(
            "actions/workflows/{}/runs?event=pull_request&head_sha={head}&per_page=100",
            self.workflow_id
        );
        let data = tools.api(self, &path)?;
        let runs = rows(&data, "workflow_runs")?;
        check(
            data["total_count"] == runs.len(),
            "incomplete workflow inventory",
        )?;
        let mut latest = None;
        let mut number = 0;
        for run in runs {
            let prs = rows(run, "pull_requests")?;
            let mut belongs = false;
            for pr in prs {
                belongs |= positive(&pr["number"])? == self.pr;
            }
            if belongs {
                let current = positive(&run["run_number"])?;
                if current > number {
                    latest = Some(run);
                    number = current;
                }
            }
        }
        let Some(run) = latest else {
            return Ok(None);
        };
        let matches = run["workflow_id"] == self.workflow_id
            && run["event"] == "pull_request"
            && self.same_repo(&run["head_repository"])
            && run["head_branch"] == format!("usagi/{}", self.session)
            && run["head_sha"] == head;
        check(matches, "workflow identity mismatch")?;
        if run["status"] != "completed" || run["conclusion"] != "failure" {
            return Ok(None);
        }
        let id = positive(&run["id"])?;
        let attempt = positive(&run["run_attempt"])?;
        let path = format!("actions/runs/{id}/attempts/{attempt}/jobs?per_page=100");
        let data = tools.api(self, &path)?;
        let jobs = rows(&data, "jobs")?;
        check(
            data["total_count"] == jobs.len(),
            "incomplete job inventory",
        )?;
        let mut failure = None;
        for job in jobs {
            let matches =
                job["run_id"] == id && job["head_sha"] == head && job["status"] == "completed";
            check(matches, "job identity or status mismatch")?;
            if failure.is_none()
                && self.jobs.iter().any(|name| job["name"] == *name)
                && job["conclusion"] == "failure"
            {
                failure = Some((id, attempt, positive(&job["id"])?));
            }
        }
        Ok(failure)
    }

    pub(super) fn target(&self, tools: &Tools) -> Result<Value> {
        let agents = tools.session(&["agents"])?;
        let inventory = tools.session(&["resume-inventory"])?;
        let same = agents["workspace_id"] == self.workspace_id
            && inventory["workspace_id"] == self.workspace_id;
        check(same, "unexpected workspace")?;
        let available: Vec<_> = rows(&inventory, "resumable")?
            .iter()
            .filter(|item| {
                item["available"] == true && item["target"]["continuation"] == self.continuation
            })
            .collect();
        let [item] = available.as_slice() else {
            anyhow::bail!("expected one available conversation");
        };
        let target = &item["target"];
        check(
            target.as_object().is_some_and(|fields| fields.len() == 7),
            "invalid resume target",
        )?;
        for key in ["source", "worktree_id", "runtime_id"] {
            let valid = target[key].as_str().is_some_and(canonical_id);
            check(valid, "invalid resume target ID")?;
        }
        positive(&target["adapter_revision"])?;
        let matches = matches!(item["provider"].as_str(), Some("codex" | "agy"))
            && target["workspace_id"] == self.workspace_id
            && target["session_id"] == self.session_id
            && target["runtime_id"] == item["runtime_id"];
        check(matches, "resume target mismatch")?;
        // "interrupted" may mean identity_unknown. A newly active peer in
        // either snapshot blocks delivery even if the source still sleeps.
        self.check_runtimes(&agents, &target["runtime_id"], true)?;
        self.check_runtimes(&inventory, &target["runtime_id"], false)?;
        Ok(target.clone())
    }

    fn check_runtimes(&self, snapshot: &Value, runtime: &Value, named: bool) -> Result<()> {
        let mut count = 0;
        for row in rows(snapshot, "runtimes")? {
            let id = row["runtime"]
                .get("session_id")
                .context("missing runtime session")?;
            if *id != self.session_id {
                continue;
            }
            let stopped = matches!(
                row["state"].as_str(),
                Some("exited" | "reclaimed" | "sleeping")
            );
            check(stopped, "session already active or unavailable")?;
            let source = row["runtime"]
                .get("agent_runtime_id")
                .context("missing runtime identity")?;
            if source == runtime {
                count += 1;
                let same =
                    row["continuation"] == self.continuation && row["agent_id"] == self.agent_id;
                check(same, "wrong source Agent")?;
                check(
                    !named || row["session_name"] == self.session,
                    "wrong session",
                )?;
            }
        }
        check(count == 1, "wrong source Agent")
    }
}
