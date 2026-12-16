#!/usr/bin/env python3
"""Offline Codex 0.178+ check for exact continuation and literal prompt delivery."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROMPTS = ("FIRST_TOKEN", "--SECOND_TOKEN", "THIRD_TOKEN")


class Responses(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        inputs = json.dumps(payload["input"])
        self.server.observations.append((payload["model"], [inputs.count(p) for p in PROMPTS]))
        self.server.effort = payload.get("reasoning", {}).get("effort")
        item = dict(type="message", role="assistant", id="m1", status="completed",
                    content=[dict(type="output_text", text="OK", annotations=[])])
        events = [
            dict(type="response.created", response=dict(id="r1", status="in_progress", output=[])),
            dict(type="response.output_item.added", output_index=0, item=dict(item, content=[])),
            dict(type="response.output_text.delta", item_id="m1", output_index=0, content_index=0, delta="OK"),
            dict(type="response.output_item.done", output_index=0, item=item),
            dict(type="response.completed", response=dict(id="r1", output=[item], status="completed")),
        ]
        stream = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(stream)))
        self.end_headers()
        self.wfile.write(stream)


def verify(root, mock):
    home = root / "codex"
    home.mkdir()
    work = root / "work"
    work.mkdir()
    (home / "config.toml").write_text(f"""
model = "gpt-5.4"
model_provider = "localmock"
[model_providers.localmock]
name = "mock"
base_url = "http://127.0.0.1:{mock.server_port}/v1"
wire_api = "responses"
""")
    env = dict(PATH=os.environ["PATH"], HOME=root, CODEX_HOME=home, TMPDIR=root,
               GIT_CEILING_DIRECTORIES=root, NO_PROXY="127.0.0.1,localhost",
               HTTPS_PROXY="http://127.0.0.1:1", HTTP_PROXY="http://127.0.0.1:1")

    def turn(thread, prompt):
        args = ["codex", "-c", 'approval_policy="never"', "exec", "--skip-git-repo-check",
                "--json", "--sandbox", "read-only"]
        # The second turn inherits both. On the third, specifying effort
        # alone would reset the model to gpt-5.4 on Codex 0.178.
        if prompt == PROMPTS[0]:
            args[1:1] = ["-c", 'model_reasoning_effort="low"']
        elif prompt == PROMPTS[2]:
            args[1:1] = ["-c", 'model_reasoning_effort="high"', "-m", "gpt-5.5"]
        args += ["resume", thread] if thread else ["-m", "gpt-5.5"]
        return subprocess.run(args + ["--", prompt], cwd=work, env=env,
                              capture_output=True, input=b"", timeout=40)

    mock.observations = []
    if not turn(str(uuid.uuid4()), "MISSING").returncode or mock.observations:
        raise RuntimeError("A missing ID must fail before reaching the model")
    thread = None
    for index, prompt in enumerate(PROMPTS):
        result = turn(thread, prompt)
        if result.returncode:
            raise RuntimeError(f"Codex command failed on turn {index + 1}")
        events = map(json.loads, result.stdout.splitlines())
        ids = [event["thread_id"] for event in events if event["type"] == "thread.started"]
        if len(ids) != 1 or (thread and thread != ids[0]):
            raise RuntimeError("Codex changed the thread during resume")
        thread = ids[0]
        expected = [int(i <= index) for i in range(len(PROMPTS))]
        if mock.observations != [("gpt-5.5", expected)]:
            raise RuntimeError(f"Model or prompt history mismatch on turn {index + 1}")
        if mock.effort != ("high" if index == 2 else "low"):
            raise RuntimeError(f"Reasoning effort mismatch on turn {index + 1}")
        mock.observations.clear()
    print("Codex exact resume preserved thread, model, effort and one copy of each prompt")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Responses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            verify(Path(directory), server)
        finally:
            server.shutdown()
