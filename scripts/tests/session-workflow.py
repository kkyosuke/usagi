#!/usr/bin/env python3
"""Exercise the workflow against disposable Git branches and a fake usagi only."""
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from uuid import uuid4

SCRIPT = Path(__file__).resolve().parents[1] / "session-workflow.py"

FAKE = """#!/usr/bin/env python3
import json
from pathlib import Path
import sys

assert sys.argv[1:3] == ["session", "--json"]
data = json.loads(Path("agents.json").read_text())
if sys.argv[3:] == ["agents"]:
    print(json.dumps(data))
else:
    assert sys.argv[3:7] == ["prompt", "--mode", "live", "--"]
    name, message = sys.argv[7:]
    with open("calls", "a") as output:
        print(json.dumps([name, message]), file=output)
    if data.get("fail") == name:
        sys.exit("hidden secret")
    print(json.dumps(dict(name=name, delivered_to="live", queued=data.get("queued", False))))
"""


class Workflow(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.env = dict(os.environ, HOME=directory.name, PATH=directory.name + os.pathsep + os.environ["PATH"])
        cli = self.root / "usagi"
        cli.write_text(FAKE)
        cli.chmod(0o700)
        self.git("init", "-q")
        self.git("commit", "--allow-empty", "-qm", "base")
        base = self.git("rev-parse", "HEAD")
        self.git("branch", "usagi/dev")
        self.git("branch", "usagi/docs")
        (self.root / "file.txt").write_text("sample")
        self.git("add", "file.txt")
        self.git("commit", "-qm", "work")
        self.head = self.git("rev-parse", "HEAD")
        self.tasks = {}
        self.agents = {"workspace_id": str(uuid4()), "runtimes": []}
        for name in ("dev", "docs", "check"):
            task = {"session_id": str(uuid4()), "agent_id": str(uuid4()),
                    "needs": [] if name == "dev" else ["dev"]}
            if name == "check":
                task["review"] = "dev"
            else:
                task["brief"] = "hidden secret $(touch injected)"
            self.tasks[name] = task
            self.agents["runtimes"].append({
                "state": "live", "reported_phase": "ready", "session_name": name,
                "agent_id": task["agent_id"], "runtime": {"session_id": task["session_id"]}
            })
        self.plan = dict(workspace_id=self.agents["workspace_id"], base=base, tasks=self.tasks, flow="demo")

    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=Test", "-c", "user.email=test@example.org",
                                        *args], cwd=self.root, env=self.env, text=True).strip()

    def invoke(self, *args, ok=True):
        (self.root / "plan").write_text(json.dumps(self.plan))
        (self.root / "agents.json").write_text(json.dumps(self.agents))
        result = subprocess.run([sys.executable, "-I", SCRIPT, "plan", *args], cwd=self.root,
                                env=self.env, capture_output=True, text=True)
        self.assertNotIn("hidden secret", result.stdout + result.stderr)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result.stdout

    def calls(self):
        log = self.root / "calls"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def test_abbreviated_apply_never_sends_or_creates_ledger(self):
        for flag in ("--a", "--appl"):
            self.invoke(flag, ok=False)
        self.assertFalse(self.calls())
        self.assertFalse((self.root / ".usagi-workflows").exists())

    def test_live_agent_with_interrupted_peer_is_ambiguous(self):
        rows = self.agents["runtimes"]
        rows.append(dict(rows[0], agent_id=str(uuid4()), state="interrupted"))
        self.invoke("--apply", ok=False)
        self.assertFalse(self.calls())

    def test_fan_out_after_explicit_completion_only(self):
        self.assertIn("blocked check", self.invoke())
        self.assertFalse((self.root / ".usagi-workflows").exists())
        self.invoke("--apply")
        self.invoke("--apply")
        self.assertEqual(len(self.calls()), 1)
        self.assertFalse((self.root / "injected").exists())
        complete = ["--apply", "--complete", "dev=" + self.head]
        self.invoke(*complete, ok=False)
        self.git("branch", "-f", "usagi/dev", self.head)
        self.agents["runtimes"][0]["reported_phase"] = "ended"
        self.invoke("--apply")
        self.assertEqual(len(self.calls()), 1)
        self.invoke("--apply", "--complete", "dev=" + self.plan["base"], ok=False)
        self.invoke(*complete)
        self.assertEqual(len(self.calls()), 1)
        # A local replacement would otherwise hide the entire approved diff.
        self.git("replace", self.head, self.plan["base"])
        self.assertFalse(self.git("diff", self.plan["base"], self.head, "--"))
        self.invoke("--apply")
        self.invoke("--apply")
        calls = dict(self.calls())
        self.assertEqual(len(self.calls()), 3)
        review = ["--no-replace-objects", "--no-pager", "diff", "--no-ext-diff", "--no-textconv",
                  self.plan["base"], self.head, "--"]
        self.assertIn("git " + " ".join(review), calls["check"])
        self.assertIn("file.txt", self.git(*review))
        self.assertIn("dev=" + self.head, calls["docs"])
        self.agents["runtimes"][2]["reported_phase"] = "ended"
        self.invoke("--apply", "--complete", "check=" + self.plan["base"], ok=False)
        self.invoke("--apply", "--complete", "check=" + self.head)

    def test_dag_and_plan_binding(self):
        for needs in [["missing"], ["check"], ["dev"]]:
            self.tasks["dev"]["needs"] = needs
            self.invoke("--apply", ok=False)
        self.tasks["dev"]["needs"] = []
        self.invoke("--apply")
        self.tasks["docs"]["brief"] = "changed"
        self.invoke("--apply", ok=False)
        self.assertEqual(len(self.calls()), 1)

    def test_uncertain_delivery_stops_even_after_restart(self):
        self.agents["fail"] = "dev"
        self.invoke("--apply", ok=False)
        del self.agents["fail"]
        self.invoke("--apply", ok=False)
        self.invoke("--apply", "--confirm-delivered", "check", ok=False)
        self.invoke("--apply", "--confirm-delivered", "dev")
        self.invoke("--apply")
        self.assertEqual(len(self.calls()), 1)

    def test_wrong_workspace_ambiguous_or_replaced_target(self):
        rows = self.agents["runtimes"]
        rows.append(rows[0])
        self.invoke("--apply", ok=False)
        rows.pop()
        rows[0]["agent_id"] = str(uuid4())
        self.invoke("--apply", ok=False)
        rows[0]["agent_id"] = self.tasks["dev"]["agent_id"]
        self.agents["workspace_id"] = str(uuid4())
        self.invoke("--apply", ok=False)
        self.assertFalse(self.calls())

    def test_locked_ledger_and_symlink_prevent_dispatch(self):
        ledger = self.root / ".usagi-workflows"
        ledger.mkdir(mode=0o700)
        lock = os.open(ledger, os.O_RDONLY)
        try:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.invoke("--apply", ok=False)
        finally:
            os.close(lock)
        (ledger / "demo.json").symlink_to(self.root / "other")
        self.invoke("--apply", ok=False)
        self.assertFalse(self.calls())

    def test_existing_work_is_not_completion(self):
        self.git("branch", "-f", "usagi/dev", self.head)
        self.invoke("--apply")
        self.agents["runtimes"][0]["reported_phase"] = "ended"
        self.invoke("--apply", "--complete", "dev=" + self.head, ok=False)
        self.assertEqual(len(self.calls()), 1)

    def test_queued_response_is_uncertain(self):
        self.agents["queued"] = True
        self.invoke("--apply", ok=False)
        self.invoke("--apply", ok=False)
        self.assertEqual(len(self.calls()), 1)

    def test_changed_source_prevents_review(self):
        self.invoke("--apply")
        self.git("branch", "-f", "usagi/dev", self.head)
        self.agents["runtimes"][0]["reported_phase"] = "ended"
        self.invoke("--apply", "--complete", "dev=" + self.head)
        self.git("branch", "-f", "usagi/dev", self.plan["base"])
        self.invoke("--apply", ok=False)
        self.assertEqual(len(self.calls()), 1)


if __name__ == "__main__":
    unittest.main()
