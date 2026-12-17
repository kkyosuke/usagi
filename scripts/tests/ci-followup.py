#!/usr/bin/env python3
"""No external requests. Use a temporary Git worktree and fake gh and usagi binaries."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from uuid import uuid4

SCRIPT = Path(__file__).resolve().parents[1] / "ci-followup.py"

FAKE = """#!/usr/bin/env python3
import json
from pathlib import Path
import sys

data = json.loads(Path("data").read_text())
args = sys.argv[1:]
if Path(sys.argv[0]).name == "gh":
    assert args[:-1] == ["api", "--hostname", "github.com", "--method", "GET"]
    prefix = "repos/owner/project/"
    assert args[-1].startswith(prefix)
    endpoint = args[-1][len(prefix):]
    if endpoint == "pulls/42":
        reply = data["pr"]
        if data.get("change") and Path("pr-read").exists():
            reply["head"]["sha"] = "a" * 40
        Path("pr-read").touch()
    elif endpoint.startswith("actions/workflows/7/runs?event=pull_request&head_sha="):
        reply = data["runs"]
    else:
        assert endpoint == "actions/runs/123/attempts/2/jobs?per_page=100"
        reply = data["jobs"]
else:
    assert args[:2] == ["session", "--json"]
    if args[2:] == ["agents"]:
        reply = data["agents"]
    elif args[2:] == ["resume-inventory"]:
        reply = data["inventory"]
        if Path("inventory-read").exists():
            if data.get("late_peer"):
                reply["runtimes"].append(data["late_peer"])
            if data.get("changed_source"):
                reply["resumable"][0]["target"]["source"] = data["changed_source"]
        Path("inventory-read").touch()
    else:
        assert args[2] == "resume-exact" and args[4] == "--headless-prompt"
        with open("sent", "a") as output:
            print(json.dumps([json.loads(args[3]), args[5]]), file=output)
        if data.get("fail"):
            sys.exit("sensitive payload")
        reply = data["reply"]
print(json.dumps(reply))
"""


class Followup(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env.update(HOME=str(self.root), PATH=str(self.root) + os.pathsep + os.environ["PATH"])
        for command in ("gh", "usagi"):
            binary = self.root / command
            binary.write_text(FAKE)
            binary.chmod(0o700)
        self.git("init", "-q")
        self.git("remote", "add", "origin", "https://github.com/owner/project.git")
        self.git("commit", "--allow-empty", "-qm", "base")
        self.worktree = self.root / ".usagi" / "sessions" / "dev"
        self.git("worktree", "add", "-q", "-b", "usagi/dev", str(self.worktree))
        self.head = self.git("rev-parse", "HEAD")
        workspace, agent, session, runtime, continuation = (str(uuid4()) for _ in range(5))
        self.plan = dict(repo="owner/project", pr=42, workflow_id=7, session="dev", jobs=["Rust lint"],
                         max_attempts=1, workspace_id=workspace, session_id=session,
                         agent_id=agent, continuation=continuation)
        self.target = dict(continuation=continuation, runtime_id=runtime, session_id=session,
                           workspace_id=workspace, source=str(uuid4()), worktree_id=str(uuid4()),
                           adapter_revision=8)
        self.agent = dict(agent_id=agent, session_name="dev", state="sleeping", continuation=continuation,
                          runtime=dict(session_id=session, agent_runtime_id=runtime))
        self.item = dict(available=True, target=self.target, provider="codex", runtime_id=runtime)
        self.pr = dict(state="open", number=42, base=dict(repo=dict(full_name="owner/project")),
                       head=dict(repo=dict(full_name="owner/project"), ref="usagi/dev", sha=self.head),
                       body="sensitive payload")
        self.run_data = dict(id=123, run_number=15, workflow_id=7, run_attempt=2,
                             pull_requests=[dict(number=42)], event="pull_request", head_sha=self.head,
                             head_repository=dict(full_name="owner/project"), head_branch="usagi/dev",
                             status="completed", conclusion="failure")
        self.job = dict(id=789, run_id=123, name="Rust lint", status="completed", conclusion="failure",
                        head_sha=self.head, steps=["sensitive payload"])
        self.data = dict(pr=self.pr, runs=dict(total_count=1, workflow_runs=[self.run_data]),
                         jobs=dict(total_count=1, jobs=[self.job]),
                         agents=dict(workspace_id=workspace, runtimes=[self.agent]),
                         inventory=dict(workspace_id=workspace, runtimes=[self.agent], resumable=[self.item]),
                         reply=dict(continuation=continuation, resume_relation=dict(source=self.target["source"])))

    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=Test", "-c", "user.email=test@example.org",
                                        *args], cwd=self.root, env=self.env, text=True).strip()

    def invoke(self, *args, ok=True):
        (self.root / "data").write_text(json.dumps(self.data))
        (self.root / "plan").write_text(json.dumps(self.plan))
        result = subprocess.run([sys.executable, "-I", SCRIPT, "plan", *args], cwd=self.root,
                                env=self.env, capture_output=True, text=True)
        self.assertNotIn("sensitive payload", result.stdout + result.stderr)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result.stdout

    def calls(self):
        log = self.root / "sent"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def test_exact_target_and_fixed_prompt_only_once_per_head(self):
        self.plan["max_attempts"] = 3
        self.assertIn("eligible", self.invoke())
        self.assertFalse((self.root / ".usagi-ci-followup").exists())
        self.assertEqual(self.calls(), [])
        self.assertIn("accepted", self.invoke("--apply"))
        self.assertIn("already reserved", self.invoke("--apply"))
        (target, prompt), = self.calls()
        self.assertEqual(target, self.target)
        self.assertIn(self.head, prompt)
        self.assertIn("123 job 789", prompt)
        self.assertNotIn("sensitive payload", prompt)
        self.assertNotIn("Rust lint", prompt)

    def test_uncertain_send_spends_attempt_even_for_next_commit(self):
        self.data["fail"] = True
        self.invoke("--apply", ok=False)
        self.git("-C", str(self.worktree), "commit", "--allow-empty", "-qm", "next")
        new = self.git("-C", str(self.worktree), "rev-parse", "HEAD")
        self.pr["head"]["sha"] = self.job["head_sha"] = self.run_data["head_sha"] = new
        self.assertIn("attempt limit", self.invoke("--apply"))
        self.assertEqual(len(self.calls()), 1)

    def test_wrong_repo_pr_or_changed_head(self):
        for key, value in [("ref", "other"), ("repo", {"full_name": "fork/project"}), ("sha", "0" * 40)]:
            original = self.pr["head"][key]
            self.pr["head"][key] = value
            self.invoke("--apply", ok=False)
            self.pr["head"][key] = original
        self.data["change"] = True
        self.invoke("--apply", ok=False)
        self.assertEqual(self.calls(), [])

    def test_only_latest_completed_matching_failure(self):
        self.job["name"] = "other"
        self.assertIn("no eligible", self.invoke("--apply"))
        self.job["name"] = "Rust lint"
        self.job["conclusion"] = "cancelled"
        self.assertIn("no eligible", self.invoke("--apply"))
        self.job["conclusion"] = "failure"
        self.data["runs"] = dict(total_count=2, workflow_runs=[
            self.run_data, dict(self.run_data, run_number=16, conclusion="success")])
        self.assertIn("no eligible", self.invoke("--apply"))
        self.data["runs"]["total_count"] = 101
        self.invoke("--apply", ok=False)
        self.assertEqual(self.calls(), [])

    def test_refuses_wrong_agent_live_session_and_unavailable_source(self):
        self.item["available"] = False
        self.invoke("--apply", ok=False)
        self.item["available"] = True
        self.agent["state"] = "live"
        self.invoke("--apply", ok=False)
        self.agent["state"] = "exited"
        self.agent["agent_id"] = str(uuid4())
        self.invoke("--apply", ok=False)
        self.assertEqual(self.calls(), [])

    def test_interrupt_blocks_both_source_and_peer(self):
        self.agent["state"] = "interrupted"
        self.invoke("--apply", ok=False)
        self.agent["state"] = "sleeping"
        self.data["agents"]["runtimes"].append(dict(self.agent, state="interrupted", runtime={
            "session_id": self.plan["session_id"], "agent_runtime_id": str(uuid4())}))
        self.invoke("--apply", ok=False)
        self.assertEqual(self.calls(), [])
        self.assertFalse((self.root / ".usagi-ci-followup").exists())

    def test_recheck_refuses_late_peer_in_resume_inventory(self):
        self.data["late_peer"] = dict(self.agent, state="live", runtime={
            "session_id": self.plan["session_id"], "agent_runtime_id": str(uuid4())})
        self.invoke("--apply", ok=False)
        self.assertEqual(self.calls(), [])
        self.assertFalse((self.root / ".usagi-ci-followup").exists())

    def test_recheck_refuses_replacement_source(self):
        self.data["changed_source"] = str(uuid4())
        self.invoke("--apply", ok=False)
        self.assertEqual(self.calls(), [])
        self.assertFalse((self.root / ".usagi-ci-followup").exists())

    def test_wrong_job_or_workflow_identity(self):
        self.job["head_sha"] = "0" * 40
        self.invoke("--apply", ok=False)
        self.job["head_sha"] = self.head
        self.run_data["workflow_id"] = 8
        self.invoke("--apply", ok=False)
        self.run_data["workflow_id"] = 7
        self.run_data["pull_requests"] = [dict(number=99)]
        self.assertIn("no eligible", self.invoke("--apply"))
        self.assertEqual(self.calls(), [])

    def test_symlink_ledger_ambiguous_target_and_wrong_reply(self):
        path = self.root / ".usagi-ci-followup"
        path.symlink_to(self.root)
        self.invoke("--apply", ok=False)
        path.unlink()
        self.data["inventory"]["resumable"].append(self.item)
        self.invoke("--apply", ok=False)
        self.data["inventory"]["resumable"].pop()
        self.assertEqual(self.calls(), [])
        self.data["reply"]["resume_relation"]["source"] = str(uuid4())
        self.invoke("--apply", ok=False)
        self.assertIn("already reserved", self.invoke("--apply"))
        self.assertEqual(len(self.calls()), 1)

    def test_bad_plan_dirty_worktree_and_unexpected_branch(self):
        self.plan["max_attempts"] = 4
        self.invoke("--apply", ok=False)
        self.plan["max_attempts"] = 1
        self.invoke("--a", ok=False)
        self.invoke("--app", ok=False)
        change = self.worktree / "untracked"
        change.write_text("edit")
        self.invoke("--apply", ok=False)
        change.unlink()
        self.git("-C", str(self.worktree), "switch", "-qc", "other")
        self.invoke("--apply", ok=False)
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
