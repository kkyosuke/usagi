import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { run } from '../smoke-support.mjs';

function workspace(t) {
  const cwd = mkdtempSync(join(tmpdir(), 'smoke-test-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  return cwd;
}

test('timeout kills descendants that ignore TERM and close the output pipes', async t => {
  const cwd = workspace(t);
  const script = `
    /bin/sh -c '
      trap "" TERM
      echo ready
      exec </dev/null >/dev/null 2>&1
      sleep 1
      touch survived
    ' &
    wait
  `;
  const result = await run('/bin/sh', ['-c', script], cwd, { PATH: '/bin:/usr/bin' }, 500);
  assert.equal(result.stdout.toString(), 'ready\n');
  assert.ok(result.timedOut);
  await delay(1000);
  assert.ok(!existsSync(join(cwd, 'survived')));
});

test('AGY rejects two probes on the first turn and none on resume', async t => {
  const cwd = workspace(t);
  const agy = join(cwd, 'agy');
  writeFileSync(agy, `#!/usr/bin/env node
    const fs = require('node:fs');
    const first = !process.argv.includes('--conversation');
    if (first) {
      const probe = process.argv.at(-1).match(/MEMORY_\\w+/)[0];
      fs.writeFileSync('../calls.jsonl', (JSON.stringify({ probe }) + '\\n').repeat(2));
    }
    console.log(JSON.stringify({
      status: 'SUCCESS', response: first ? 'SYSTEM_CONTEXT_1' : 'SYSTEM_CONTEXT_2', conversation_id: 'test',
    }));
  `, { mode: 0o700 });
  const script = fileURLToPath(new URL('../smoke-agy.mjs', import.meta.url));
  const result = await run(process.execPath, [
    script, '--agy', agy, '--work-dir', 'probe', '--usagi', '/bin/true',
  ], cwd, { PATH: process.env.PATH });
  assert.equal(result.code, 1);
  assert.match(result.stderr.toString(), /MCP probe mismatch on turn 1/);
});
