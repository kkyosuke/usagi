#!/usr/bin/env python3
"""Integration fixtures with real worktrees and a private, fake session CLI."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from uuid import uuid4

SCRIPT = Path(__file__).resolve().parents[1] / "session-checkpoint.py"
FAKE = """#!/usr/bin/env python3
import json, os, subprocess, sys, uuid
from pathlib import Path
assert sys.argv[1:3] == ["session", "--json"]
db = Path("snapshot")
data = json.loads(db.read_text())
if sys.argv[3] == "create":
    _, name, flag, ref = sys.argv[3:]
    assert flag == "--base" and ref.startswith("refs/heads/checkpoint-")
    target = Path(".usagi/sessions") / name
    subprocess.run(["git", "worktree", "add", "-q", "-b", "usagi/" + name, target, ref], check=True)
    row = dict(session_id=str(uuid.uuid4()), worktree_id=str(uuid.uuid4()), name=name, lifecycle="available", agent_phase="none")
    data["sessions"].append(row)
    db.write_text(json.dumps(data))
    data["created_session"] = name
    (target / ".work").mkdir()
    (target / "artifacts").mkdir()
    (target / ".work/.gitignore").write_bytes(b"*\\n")
    (target / "artifacts/.gitignore").write_bytes(b"# Generated artifacts are retained separately from Git.\\n*\\n")
    (target / "artifacts/.index.json").write_bytes(b"[]\\n")
    if os.environ.get("SETUP") in ("assume-unchanged", "skip-worktree"):
        subprocess.run(["git", "update-index", "--" + os.environ["SETUP"], "a"], cwd=target, check=True)
        (target / "a").write_text("hidden setup edit")
    if os.environ.get("SETUP") == "ignored":
        (target / "artifacts/extra").write_text("user data")
    if os.environ.get("SETUP") == "modified":
        (target / "artifacts/.index.json").write_text("changed")
    if os.environ.get("SETUP") == "dirty":
        (target / "a").write_text("setup change")
    if os.environ.get("SETUP") == "mismatch":
        row["session_id"] = str(uuid.uuid4())
else:
    assert sys.argv[3:] == ["list"]
print(json.dumps(data))
"""


class Checkpoint(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name).resolve()
        self.repo = self.home / "repo"
        self.repo.mkdir()
        self.env = {"HOME": str(self.home), "PATH": str(self.home) + os.pathsep + os.environ["PATH"]}
        cli = self.home / "usagi"
        cli.write_text(FAKE)
        cli.chmod(0o700)
        self.git("init", "-q")
        (self.repo / "a").write_bytes(b"old\n")
        (self.repo / "b").write_bytes(b"old\n")
        (self.repo / ".gitignore").write_text("*.secret\n")
        self.git("add", ".")
        self.git("-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "-qm", "base")
        self.sessions = self.repo / ".usagi/sessions"
        self.source = self.sessions / "dev"
        self.git("worktree", "add", "-q", "-b", "usagi/dev", self.source)
        self.workspace = str(uuid4())
        self.storage = self.home / ".usagi-checkpoints" / self.workspace
        self.row = dict(session_id=str(uuid4()), worktree_id=str(uuid4()), name="dev", lifecycle="available")
        (self.repo / "snapshot").write_text(json.dumps(dict(workspace_id=self.workspace, sessions=[self.row])))

    def git(self, *args, cwd=None):
        return subprocess.check_output(["git", *args], cwd=cwd or self.repo, env=self.env)

    def invoke(self, *args, ok=True, error=None):
        result = subprocess.run([sys.executable, "-I", SCRIPT, *args], cwd=self.repo, env=self.env,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        self.assertNotIn("private content", result.stdout + result.stderr)
        if error:
            self.assertIn(error, result.stderr)
        return result.stdout

    def test_reject_inherited_git_environment_before_creating_session(self):
        (self.source / "a").write_text("staged")
        self.git("add", "a", cwd=self.source)
        self.invoke("save", "dev", "point")
        index = self.repo / ".git/index"
        before = index.read_bytes()
        for variable, value in [
            ("GIT_INDEX_FILE", index),
            ("GIT_DIR", self.repo / ".git"),
            ("GIT_WORK_TREE", self.source),
            ("GIT_COMMON_DIR", self.repo / ".git"),
            ("GIT_CONFIG_COUNT", "0"),
        ]:
            with self.subTest(variable=variable):
                self.env[variable] = str(value)
                self.invoke("restore", "point", "--into", "other", ok=False,
                            error="unset Git environment overrides")
                self.assertEqual(index.read_bytes(), before)
                self.assertFalse((self.sessions / "other").exists())
                del self.env[variable]

    def test_require_explicit_include_and_into_flags(self):
        (self.source / "private").write_text("private content")
        self.invoke("save", "dev", "short", "--inc", "private", ok=False, error="--inc")
        self.assertFalse(self.storage.exists())
        self.invoke("save", "dev", "point")
        self.invoke("restore", "point", "--int", "other", ok=False, error="--into")
        self.assertFalse((self.sessions / "other").exists())

    def test_roundtrip_mixed_staging_and_binary(self):
        source = self.source
        (source / "a").write_bytes(b"staged\0data")
        (source / "new").write_text("added")
        self.git("add", "a", "new", cwd=source)
        (source / "a").write_bytes(b"working\0data")
        (source / "new").write_text("edited again")
        (source / "b").unlink()
        (source / "skip").write_text("private content")
        (source / "include me").write_bytes(b"\0ok")
        index = Path(self.git("rev-parse", "--path-format=absolute", "--git-path", "index",
                              cwd=source).decode().strip())
        before = index.read_bytes()
        self.invoke("save", "dev", "point", "--include", "include me")
        self.assertIn("point dev ", self.invoke("list"))
        self.assertEqual(index.read_bytes(), before)
        self.invoke("save", "dev", "point", ok=False)
        self.invoke("restore", "point", "--into", "copy")
        copy = self.sessions / "copy"
        self.assertEqual(index.read_bytes(), before)
        self.assertEqual(self.git("show", ":a", cwd=copy), b"staged\0data")
        self.assertEqual((copy / "artifacts/.index.json").read_bytes(), b"[]\n")
        self.assertEqual((copy / ".work/.gitignore").read_bytes(), b"*\n")
        self.assertEqual((copy / "a").read_bytes(), b"working\0data")
        self.assertEqual(self.git("show", ":new", cwd=copy), b"added")
        self.assertEqual((copy / "new").read_text(), "edited again")
        self.assertFalse((copy / "b").exists())
        self.assertFalse((copy / "skip").exists())
        self.assertEqual((copy / "include me").read_bytes(), b"\0ok")
        self.assertFalse(self.git("branch", "--list", "checkpoint-*"))
        self.assertEqual((self.storage / "point.json").stat().st_mode & 0o777, 0o600)

    def test_staged_removal_then_recreated(self):
        self.git("rm", "-q", "b", cwd=self.source)
        (self.source / "b").write_text("recreated")
        for name, extra in [("tracked", []), ("optin", ["--include", "b"])]:
            self.invoke("save", "dev", name, *extra)
            self.invoke("restore", name, "--into", name)
            copy = self.sessions / name
            self.assertFalse(self.git("ls-files", "b", cwd=copy))
            self.assertEqual((copy / "b").exists(), bool(extra))
        self.assertEqual((self.sessions / "optin/b").read_text(), "recreated")

    def test_unsafe_paths_and_wrong_repository(self):
        (self.source / "file.secret").write_text("private content")
        (self.source / "link").symlink_to(self.repo / "a")
        for item in ["file.secret", "link", ".", "../a", "a", ".git"]:
            self.invoke("save", "dev", "point", "--include", item, ok=False)
        self.invoke("save", "dev", "../point", ok=False)
        self.source.rename(self.sessions / "real")
        self.source.symlink_to(self.sessions / "real")
        self.invoke("save", "dev", "point", ok=False)

    def test_nonempty_destination_or_setup_is_never_overwritten(self):
        (self.source / "a").write_text("private content")
        self.invoke("save", "dev", "point")
        self.invoke("restore", "point", "--into", "dev", ok=False)
        for mode in ["dirty", "mismatch", "ignored", "modified"]:
            self.env["SETUP"] = mode
            self.invoke("restore", "point", "--into", mode, ok=False)
        self.assertEqual((self.sessions / "dirty/a").read_text(), "setup change")
        self.assertEqual((self.sessions / "mismatch/a").read_text(), "old\n")
        self.assertFalse(self.git("branch", "--list", "checkpoint-*"))

    def test_hidden_setup_edits_stop_restore_before_applying_either_patch(self):
        (self.source / "b").write_text("staged")
        self.git("add", "b", cwd=self.source)
        (self.source / "b").write_text("working")
        self.invoke("save", "dev", "point")
        for mode in ("assume-unchanged", "skip-worktree"):
            with self.subTest(mode=mode):
                self.env["SETUP"] = mode
                self.invoke("restore", "point", "--into", mode, ok=False, error="unsupported index flags")
                target = self.sessions / mode
                self.assertFalse(self.git("status", "--porcelain", cwd=target))
                self.assertEqual((target / "a").read_text(), "hidden setup edit")
                self.assertEqual(self.git("show", ":b", cwd=target), b"old\n")
                self.assertEqual((target / "b").read_bytes(), b"old\n")

    def test_reject_unrepresented_index_and_replaced_repository(self):
        (self.source / "intent").write_text("private content")
        self.git("add", "-N", "intent", cwd=self.source)
        self.invoke("save", "dev", "intent", ok=False)
        self.source.rename(self.sessions / "real")
        self.source.mkdir()
        self.git("init", "-q", "-b", "usagi/dev", cwd=self.source)
        self.invoke("save", "dev", "foreign", ok=False)

    def test_reject_changes_in_daemon_directories(self):
        (self.source / "artifacts").mkdir()
        (self.source / "artifacts/change").write_text("user data")
        self.invoke("save", "dev", "bad", "--include", "artifacts/change", ok=False)
        (self.source / ".work").mkdir()
        (self.source / ".work/data").write_text("staged")
        self.git("add", ".work/data", cwd=self.source)
        self.invoke("save", "dev", "bad", ok=False)

    def test_checkpoint_integrity_before_session_creation(self):
        self.invoke("save", "dev", "point")
        path = self.storage / "point.json"
        path.write_bytes(path.read_bytes() + b" ")
        self.invoke("restore", "point", "--into", "other", ok=False)
        self.assertFalse((self.sessions / "other").exists())


if __name__ == "__main__":
    unittest.main()
