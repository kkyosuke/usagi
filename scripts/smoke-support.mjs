// Offline provider tests run in an empty home against a loopback-only HTTP stub.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Capture both pipes, but never include their contents in test diagnostics.
// AGY can spawn MCP servers and hooks. Stop the whole probe group on timeout.
export async function run(command, args, cwd, env, timeout = 40_000) {
  const child = spawn(command, args, {
    cwd, env, detached: true, stdio: ['ignore', 'pipe', 'pipe'],
  });
  const stdout = [];
  const stderr = [];
  child.stdout.on('data', chunk => stdout.push(chunk));
  child.stderr.on('data', chunk => stderr.push(chunk));
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    // A child ignoring TERM can outlive the leader without holding either
    // pipe open. Kill the group before 'close' can end the timeout handling.
    try {
      process.kill(-child.pid, 'SIGKILL');
    } catch (error) {
      if (error.code !== 'ESRCH') throw error;
    }
  }, timeout);
  try {
    const [code] = await once(child, 'close');
    return { code, timedOut, stdout: Buffer.concat(stdout), stderr: Buffer.concat(stderr) };
  } finally {
    clearTimeout(timer);
  }
}

export function stream(events) {
  return events.map(event => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join('');
}

export async function offline(handle, verify) {
  let invalid = false;
  const server = createServer(async (req, res) => {
    try {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const payload = JSON.parse(Buffer.concat(chunks).toString() || '{}');
      const result = handle(req.method, req.url, payload);
      const sse = typeof result === 'string';
      const body = sse ? result : JSON.stringify(result ?? {});
      res.writeHead(result == null ? 404 : 200, {
        'Content-Type': sse ? 'text/event-stream' : 'application/json',
        'Content-Length': Buffer.byteLength(body),
      });
      res.end(body);
    } catch {
      invalid = true;
      res.writeHead(400).end();
    }
  });
  const root = mkdtempSync(join(tmpdir(), 'usagi-smoke-'));
  try {
    for (const dir of ['home', 'claude', 'codex', 'tmp', 'work']) mkdirSync(join(root, dir));
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const env = {
      PATH: process.env.PATH, HOME: join(root, 'home'), TMPDIR: join(root, 'tmp'),
      CODEX_HOME: join(root, 'codex'), GIT_CEILING_DIRECTORIES: root,
      NO_PROXY: 'localhost,127.0.0.1', HTTPS_PROXY: 'http://127.0.0.1:1', HTTP_PROXY: 'http://127.0.0.1:1',
    };
    await verify(env, `http://127.0.0.1:${server.address().port}`, (tool, ...args) =>
      run(tool, args, join(root, 'work'), env));
    if (invalid) throw new Error('Invalid request to the local provider stub');
  } finally {
    server.close();
    server.closeAllConnections();
    rmSync(root, { recursive: true, force: true });
  }
}
