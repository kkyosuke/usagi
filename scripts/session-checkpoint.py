#!/usr/bin/env python3
"""Save managed Git state locally, or restore it into a newly created session."""
import argparse
import base64
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from uuid import UUID, uuid4


class Stop(Exception):
    pass


def require(ok, reason):
    if not ok:
        raise Stop(reason)


def label(name):
    require(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,47}", name), "invalid name")
    return name


def run(cwd, *args, data=b"", index=None):
    # Verify the actual environment passed to both git and usagi before adding
    # our own per-command index. Never inherit repository selectors from a hook.
    env = os.environ.copy()
    overrides = {key for key in env if key.startswith("GIT_")}
    require(overrides <= {"GIT_PAGER", "GIT_TERMINAL_PROMPT"}, "unset Git environment overrides")
    env.update(GIT_OPTIONAL_LOCKS="0", GIT_LITERAL_PATHSPECS="1")
    if index:
        env["GIT_INDEX_FILE"] = str(index)
    return subprocess.run(args, cwd=cwd, input=data, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          check=True, timeout=120, env=env).stdout


def git(cwd, *args, **kwargs):
    return run(cwd, "git", "--no-replace-objects", "-c", "core.fsmonitor=false", *args, **kwargs)


def value(cwd, *args):
    return git(cwd, *args).decode().removesuffix("\n")


def session(*args):
    return json.loads(run(Path.cwd(), "usagi", "session", "--json", *args))


def identity(snapshot, name):
    matches = [row for row in snapshot["sessions"] if row["name"] == name]
    require(len(matches) == 1 and matches[0]["lifecycle"] == "available", "session unavailable")
    row = matches[0]
    return tuple(str(UUID(item)) for item in
                 (snapshot["workspace_id"], row["session_id"], row["worktree_id"]))


def managed(name, expected, *, empty=False):
    snapshot = session("list")
    require(identity(snapshot, name) == expected, "session identity changed")
    if empty:
        row = next(r for r in snapshot["sessions"] if r["name"] == name)
        require(row.get("agent_phase") == "none", "target has Agent activity")
    root = Path.cwd()
    path = root / ".usagi" / "sessions" / label(name)
    require(path.resolve(strict=True) == path and value(path, "rev-parse", "--show-toplevel") == str(path),
            "unexpected session path")
    require(value(root, "rev-parse", "--path-format=absolute", "--git-common-dir") ==
            value(path, "rev-parse", "--path-format=absolute", "--git-common-dir"),
            "foreign repository")
    require(value(path, "symbolic-ref", "HEAD") == "refs/heads/usagi/" + name,
            "unexpected session branch")
    return path


def check_index(path, index=None):
    # Git status can report a clean checkout after setup hides tracked edits
    # with assume-unchanged (lowercase tag) or skip-worktree (S).
    entries = git(path, "ls-files", "-v", "--stage", "-z", index=index).split(b"\0")
    require(all(entry.startswith(b"H ") and not entry.startswith(b"H 160000 ")
                for entry in entries if entry), "unsupported index flags, conflict or submodule")


def capture(path, extra):
    head = value(path, "rev-parse", "--verify", "HEAD^{commit}")
    original = Path(value(path, "rev-parse", "--path-format=absolute", "--git-path", "index"))
    options = ("diff", "--binary", "--full-index", "--no-ext-diff", "--no-textconv",
               "--no-renames", "--no-color", "--src-prefix=a/", "--dst-prefix=b/")
    with tempfile.TemporaryDirectory() as temp:
        # Even diff and intent-to-add only see a disposable copy of the index.
        index = Path(temp) / "index"
        shutil.copyfile(original, index)
        check_index(path, index)
        staged = git(path, *options, "--cached", "--ita-visible-in-index", head, "--", index=index)
        require(staged == git(path, *options, "--cached", "--ita-invisible-in-index", head, "--",
                              index=index), "intent-to-add is unsupported")
        if extra:
            allowed = git(path, "ls-files", "--others", "--exclude-standard", "-z",
                          index=index).split(b"\0")
            for item in extra:
                file = path / item
                require(os.fsencode(item) in allowed and file.is_file() and file.resolve() == file,
                        "expected a non-ignored, untracked regular file")
            git(path, "add", "--intent-to-add", "--", *extra, index=index)
        working = git(path, *options, head, "--", index=index)
    return head, staged, working


# Exact files seeded by the daemon in a fresh session. Other ignored files may
# be user work or setup output, even when they share one of these directories.
SEEDS = {
    b".work/.gitignore": b"*\n",
    b"artifacts/.gitignore": b"# Generated artifacts are retained separately from Git.\n*\n",
    b"artifacts/.index.json": b"[]\n",
}


def clean_target(target):
    check_index(target)
    status = git(target, "status", "--porcelain=v1", "-z", "--no-renames",
                 "--untracked-files=all", "--ignored")
    for entry in status.split(b"\0"):
        if not entry:
            continue
        key = entry[3:]
        if not entry.startswith(b"!! ") or key not in SEEDS:
            return False
        path = target / os.fsdecode(key)
        if path.resolve() != path or not path.is_file() or path.stat().st_nlink != 1:
            return False
        with path.open("rb") as stream:
            if stream.read(len(SEEDS[key]) + 1) != SEEDS[key]:
                return False
    return True


def check_patches(*patches):
    for patch in patches:
        if patch:
            items = git(Path.cwd(), "apply", "--numstat", "-z", "-", data=patch)
            for item in items.rstrip(b"\0").split(b"\0"):
                path = item.split(b"\t", 2)[2]
                require(path.split(b"/", 1)[0].lower() not in {b".work", b"artifacts"},
                        "patch touches daemon-managed paths")


def ref_for(workspace, content):
    return f"refs/usagi/checkpoints/{workspace}/{hashlib.sha256(content).hexdigest()}"


def save(args, snapshot, file):
    require(not os.path.lexists(file), "checkpoint already exists")
    ids = identity(snapshot, args.session)
    source = managed(args.session, ids)
    head, staged, working = capture(source, args.include)
    require(capture(managed(args.session, ids), args.include) == (head, staged, working),
            "source changed during capture")
    check_patches(staged, working)
    content = json.dumps(dict(label=args.name, source=args.session, ids=ids, head=head,
                              patches=[base64.b64encode(p).decode() for p in (staged, working)])).encode()
    ref = ref_for(ids[0], content)
    with tempfile.NamedTemporaryFile(dir=file.parent) as temp:
        temp.write(content)
        temp.flush()
        os.fsync(temp.fileno())
        # Only the original commit is pinned. Private patches never become Git commits.
        git(Path.cwd(), "update-ref", "--no-deref", ref, head, "0" * len(head))
        os.link(temp.name, file)
    print("saved", args.name, head)


def read(file, workspace):
    require(file.is_file() and not file.is_symlink(), "checkpoint missing or unsafe")
    content = file.read_bytes()
    record = json.loads(content)
    head = value(Path.cwd(), "rev-parse", "--verify", ref_for(workspace, content) + "^{commit}")
    require(record["ids"][0] == workspace and record["label"] == file.stem and record["head"] == head,
            "checkpoint mismatch")
    return record


def restore(args, snapshot, record):
    root = Path.cwd()
    head = record["head"]
    staged, working = [base64.b64decode(p, validate=True) for p in record["patches"]]
    check_patches(staged, working)
    name = label(args.into)
    path = root / ".usagi" / "sessions" / name
    require(name != record["source"] and all(row["name"] != name for row in snapshot["sessions"])
            and not os.path.lexists(path) and path.parent.resolve() == path.parent
            and not git(root, "branch", "--list", "usagi/" + name), "target must be new")
    ref = "refs/heads/checkpoint-" + uuid4().hex
    git(root, "update-ref", "--no-deref", ref, head, "0" * len(head))
    try:
        created = session("create", name, "--base", ref)
    finally:
        git(root, "update-ref", "--no-deref", "-d", ref, head)
    ids = identity(created, name)
    require(created["created_session"] == name and ids[0] == snapshot["workspace_id"]
            and ids[1] != record["ids"][1] and ids[2] != record["ids"][2], "unexpected created session")
    # Both patches are relative to HEAD. The cached one never writes worktree files.
    for check in [("--check",), ()]:
        target = managed(name, ids, empty=True)
        require(value(target, "rev-parse", "HEAD") == head and
                clean_target(target),
                "target HEAD changed or setup left files")
        for mode, patch in [(("--cached",), staged), ((), working)]:
            if patch:
                git(target, "apply", "--whitespace=nowarn", *check, *mode, "-", data=patch)
    print("restored", args.name, "into", name, head)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    commands = parser.add_subparsers(dest="action", required=True)
    create = commands.add_parser("save", allow_abbrev=False)
    create.add_argument("session")
    create.add_argument("name")
    create.add_argument("--include", action="append", default=[], metavar="UNTRACKED_FILE")
    commands.add_parser("list", allow_abbrev=False)
    recover = commands.add_parser("restore", allow_abbrev=False)
    recover.add_argument("name")
    recover.add_argument("--into", required=True, metavar="NEW_SESSION")
    args = parser.parse_args()
    require(value(Path.cwd(), "rev-parse", "--show-toplevel") == str(Path.cwd()), "run at workspace root")
    snapshot = session("list")
    workspace = str(UUID(snapshot["workspace_id"]))
    store = Path.home() / ".usagi-checkpoints" / workspace
    for directory in (store.parent, store):
        directory.mkdir(mode=0o700, exist_ok=True)
        info = directory.lstat()
        require(directory.resolve() == directory and info.st_uid == os.getuid()
                and not info.st_mode & 0o077, "expected private checkpoint directory")
    lock = os.open(store, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args.action == "list":
            for path in sorted(store.glob("*.json")):
                item = read(path, workspace)
                print(item["label"], item["source"], item["head"])
        else:
            path = store / (label(args.name) + ".json")
            if args.action == "save":
                save(args, snapshot, path)
            else:
                restore(args, snapshot, read(path, workspace))
    finally:
        os.close(lock)


if __name__ == "__main__":
    try:
        main()
    except Stop as error:
        sys.exit(str(error))
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError, AttributeError):
        sys.exit("checkpoint stopped; inspect the session and Git state before retrying")
