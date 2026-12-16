#!/usr/bin/env python3
"""Offline provider checks. Supply the captured Rust compatibility fixture output."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

OLD = "ROLE_OLD_REMOVED_TOOL"
NEW = "ROLE_NEW"


class Mock(BaseHTTPRequestHandler):
    """Record marker counts only, including retries, never prompts or credentials."""

    def log_message(self, *args):
        pass

    def send(self, body, content_type="application/json"):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.send(b"{}")

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))) or "{}")
        if not self.path.startswith("/v1/messages") or "count_tokens" in self.path:
            self.send(b'{"input_tokens":5}')
            return
        messages = json.dumps(req.get("messages"))
        if "LOCAL_TEST_" in messages:
            system = json.dumps(req.get("system"))
            self.server.seen.append((system.count(OLD), system.count(NEW),
                                     messages.count("LOCAL_TEST_0"), messages.count("LOCAL_TEST_1")))
        message = dict(id="msg_" + uuid.uuid4().hex, type="message", role="assistant",
                       model=req.get("model", "test"), content=[], stop_reason=None,
                       stop_sequence=None, usage=dict(input_tokens=5, output_tokens=0))
        if not req.get("stream"):
            message.update(content=[dict(type="text", text="OK")], stop_reason="end_turn")
            self.send(json.dumps(message).encode())
            return
        events = [
            dict(type="message_start", message=message),
            dict(type="content_block_start", index=0, content_block=dict(type="text", text="")),
            dict(type="content_block_delta", index=0, delta=dict(type="text_delta", text="OK")),
            dict(type="content_block_stop", index=0),
            dict(type="message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None),
                 usage=dict(output_tokens=1)),
            dict(type="message_stop"),
        ]
        self.send("".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n"
                          for e in events).encode(), "text/event-stream")


def verify(root, server, overrides):
    for name in ("home", "claude", "codex", "tmp", "work"):
        (root / name).mkdir()
    env = dict(PATH=os.environ["PATH"], HOME=root / "home", TMPDIR=root / "tmp",
               CLAUDE_CONFIG_DIR=root / "claude", CODEX_HOME=root / "codex",
               ANTHROPIC_API_KEY="local-placeholder-key", GIT_CEILING_DIRECTORIES=root,
               ANTHROPIC_BASE_URL=f"http://127.0.0.1:{server.server_port}",
               CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
               AGY_CLI_DISABLE_AUTO_UPDATE="1", DISABLE_TELEMETRY="1",
               NO_PROXY="localhost,127.0.0.1", HTTPS_PROXY="http://127.0.0.1:1",
               HTTP_PROXY="http://127.0.0.1:1")

    def run(tool, *args):
        return subprocess.run([shutil.which(tool), *args], input=b"", cwd=root / "work",
                              env=env, timeout=40, capture_output=True)

    for tool, options in {
        "claude": ["--resume", "--settings", "--append-system-prompt", "--system-prompt-snapshot", "--effort"],
        "codex": ["--config", "--sandbox", "exec", "resume"],
        "agy": ["--print", "--conversation", "--disable-slash-commands", "--effort"],
    }.items():
        version = run(tool, "--version")
        version.check_returncode()
        print(tool, (version.stdout or version.stderr).decode().splitlines()[0])
        help_text = run(tool, "--help")
        help_text.check_returncode()
        words = (help_text.stdout or help_text.stderr).decode().split()
        for option in options:
            if option not in words:
                raise RuntimeError(f"{tool} no longer advertises {option}")
    check = run("codex", *overrides, "features", "list")
    if check.returncode:
        for index in range(0, len(overrides), 2):
            if run("codex", *overrides[:index + 2], "features", "list").returncode:
                raise RuntimeError("Codex rejected configuration through " +
                                   overrides[index + 1].split("=")[0].strip())
        raise RuntimeError("Codex configuration check failed")
    sid = str(uuid.uuid4())
    for index, marker in enumerate((OLD, NEW)):
        server.seen = []
        conversation = ["--session-id", sid] if not index else [
            "--resume", sid, "--system-prompt-snapshot", "off"]
        result = run("claude", "--print", "--setting-sources", "", "--strict-mcp-config",
                     "--tools", "", "--disable-slash-commands", *conversation,
                     "--append-system-prompt", marker, "--", f"LOCAL_TEST_{index}")
        result.check_returncode()
        # A silent fallback to a fresh session would have the correct system
        # marker but lose the first user turn.
        if not server.seen or set(server.seen) != {(1 - index, index, 1, index)}:
            raise RuntimeError(f"Unexpected Claude instruction or history counts on turn {index + 1}")
    print("Launch options, Codex overrides and Claude resumed instructions passed")


if __name__ == "__main__":
    prefix = "USAGI_OVERRIDES="
    lines = Path(sys.argv[1]).read_text().splitlines()
    args = json.loads(next(line[len(prefix):] for line in lines if line.startswith(prefix)))
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Mock) as mock:
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        try:
            verify(Path(directory), mock, args)
        finally:
            mock.shutdown()
