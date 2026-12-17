#!/usr/bin/env node
// Explicit opt-in only. Two real AGY turns, optionally with delegated child hooks.
// The private --gemini_dir override is used only by this developer probe.
import { randomUUID } from 'node:crypto';
import { appendFileSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual, parseArgs } from 'node:util';
import { run } from './smoke-support.mjs';

function observe(trace, event) {
  // Only record the relationship and event, never native IDs or hook inputs.
  const payload = JSON.parse(readFileSync(0, 'utf8'));
  const { conversationId, rootConversationId, hookEventName = event } = payload;
  if (conversationId && rootConversationId && hookEventName === event) {
    const role = conversationId === rootConversationId ? 'parent' : 'child';
    appendFileSync(trace, `${role} ${event}\n`);
  }
  console.log(JSON.stringify(event === 'Stop' ? { decision: 'stop' } : {}));
}

async function serve(calls) {
  const tools = [{
    name: 'agy_smoke_probe', description: 'Read-only integration probe: echo the probe value.',
    inputSchema: {
      type: 'object', properties: { probe: { type: 'string' } },
      required: ['probe'], additionalProperties: false,
    },
  }];
  for await (const line of createInterface({ input: process.stdin })) {
    let request;
    try {
      request = JSON.parse(line);
    } catch {
      continue;
    }
    if (!request || !Object.hasOwn(request, 'id')) continue;
    const reply = { jsonrpc: '2.0', id: request.id };
    switch (request.method) {
      case 'initialize':
        reply.result = {
          protocolVersion: request.params.protocolVersion, capabilities: { tools: {} },
          serverInfo: { name: 'agy-smoke', version: '1.0.0' },
        };
        break;
      case 'tools/list':
        reply.result = { tools };
        break;
      case 'tools/call': {
        const text = JSON.stringify(request.params.arguments);
        appendFileSync(calls, text + '\n');
        reply.result = { content: [{ type: 'text', text }] };
        break;
      }
      case 'ping':
        reply.result = {};
        break;
      default:
        reply.error = { code: -32601, message: 'Method not found' };
    }
    console.log(JSON.stringify(reply));
  }
}

// AGY hook commands are interpreted by a POSIX shell.
function hook(...args) {
  const command = args.map(arg => "'" + arg.replaceAll("'", "'\\''") + "'").join(' ');
  return { type: 'command', command, timeout: 3 };
}

async function verify() {
  const { values } = parseArgs({ options: {
    usagi: { type: 'string' },
    'work-dir': { type: 'string' },
    agy: { type: 'string', default: 'agy' },
    model: { type: 'string', default: 'gemini-3.8-flash-low' },
    subagent: { type: 'boolean', default: false },
    help: { type: 'boolean', short: 'h' },
  } });
  if (values.help || !values.usagi || !values['work-dir']) {
    console.error('Usage: node scripts/smoke-agy.mjs --usagi BINARY --work-dir NEW_DIR [--agy PATH] [--model MODEL] [--subagent]');
    console.error('Runs two real model turns. --subagent also checks child hooks (AGY 1.5.22+).');
    if (!values.help) process.exitCode = 2;
    return;
  }
  process.umask(0o077);
  const root = resolve(values['work-dir']);
  mkdirSync(root, { mode: 0o700 }); // A previous run must not satisfy the probe.
  const workspace = join(root, 'workspace');
  const integration = join(root, 'integration');
  const config = join(integration, '.agents');
  const state = join(root, 'gemini-state');
  const tmp = join(root, 'tmp');
  for (const dir of [workspace, integration, config, state, tmp]) mkdirSync(dir);
  const script = fileURLToPath(import.meta.url);
  const calls = join(root, 'calls.jsonl');
  const trace = join(root, 'events.txt');
  const server = { command: process.execPath, args: [script, '--server', calls] };
  writeFileSync(join(config, 'mcp_config.json'), JSON.stringify({ mcpServers: { 'usagi-smoke': server } }));
  const hooks = { PreInvocation: [hook(realpathSync(values.usagi), 'agy-system-prompt')] };
  if (values.subagent) {
    for (const event of ['PreInvocation', 'Stop']) {
      (hooks[event] ??= []).push(hook(process.execPath, script, '--observe', trace, event));
    }
  }
  writeFileSync(join(config, 'hooks.json'), JSON.stringify({ 'usagi-smoke': hooks }));

  const memory = 'MEMORY_' + randomUUID().replaceAll('-', '');
  const base = ['--gemini_dir', state, '--add-dir', integration, '--log-file', '/dev/null',
    '--mode', 'accept-edits', '--dangerously-skip-permissions', '--model', values.model,
    '--output-format', 'json', '--print-timeout', '60s'];

  async function invoke(number, task, conversation) {
    const token = `SYSTEM_CONTEXT_${number}`;
    let role = `You are a test role. Call the agy_smoke_probe MCP tool exactly once using the memory token the user supplied earlier or in this turn as its probe value. After the tool succeeds, reply with exactly ${token}. Do not read or change files.`;
    if (values.subagent && number === 1) {
      role += ' Before the MCP probe, the parent must delegate one child to reply OK without tools, and wait for it. If you are the child, only reply OK. Do not delegate further or call MCP.';
    }
    const args = [...base, ...(conversation ? ['--conversation', conversation] : []),
      '--disable-slash-commands', '--print', task];
    const env = { ...process.env, AGY_CLI_DISABLE_AUTO_UPDATE: '1', TMPDIR: tmp, USAGI_AGY_SYSTEM_PROMPT: role };
    const { stdout, stderr, code, timedOut } = await run(values.agy, args, workspace, env, 75_000);
    writeFileSync(join(root, `${number}.stderr`), stderr);
    writeFileSync(join(root, `${number}.stdout`), stdout);
    if (timedOut) throw new Error('Native AGY timed out. Inspect private worktree-local logs');
    let result;
    try {
      result = JSON.parse(stdout);
    } catch {
      throw new Error('Invalid AGY response. Inspect private worktree-local logs');
    }
    if (code !== 0 || result.status !== 'SUCCESS' || result.response?.trim() !== token || !result.conversation_id) {
      throw new Error(`Native turn ${number} failed validation. Inspect private worktree-local logs`);
    }
    // Check the cumulative log before resuming so two calls on turn one
    // cannot substitute for a missing call on turn two.
    const probes = readFileSync(calls, 'utf8').trimEnd().split(/\r?\n/).map(line => JSON.parse(line));
    if (!isDeepStrictEqual(probes, Array(number).fill({ probe: memory }))) {
      throw new Error(`MCP probe mismatch on turn ${number}`);
    }
    return result.conversation_id;
  }

  const conversation = await invoke(1, `--version\nRemember this token for later: ${memory}. Follow the current test role to complete its MCP probe.`);
  if (values.subagent) {
    // PreInvocation may recur during tool use. A repeated parent Stop must fail.
    const events = readFileSync(trace, 'utf8').trimEnd().split(/\r?\n/);
    const expected = ['parent PreInvocation', 'child PreInvocation', 'child Stop', 'parent Stop'];
    if (!isDeepStrictEqual([...new Set(events)], expected) || events.filter(e => e === 'parent Stop').length !== 1) {
      throw new Error('Missing or out-of-order AGY parent/child hooks');
    }
  }
  const resumed = await invoke(2, '--version\nUse the memory token from the previous turn as the MCP probe. Follow the current test role to complete its MCP probe.', conversation);
  if (resumed !== conversation) throw new Error('AGY changed the conversation identity during resume');
  console.log(JSON.stringify({
    native_model_response: true, child_stop_before_parent: values.subagent, transient_system_role: true,
    mcp_probe: true, headless_exact_resume: true, role_refreshed_on_resume: true,
    conversation_memory: true, model: values.model,
  }));
}

const [, , mode, path, event] = process.argv;
if (mode === '--observe') observe(path, event);
else if (mode === '--server') await serve(path);
else await verify();
