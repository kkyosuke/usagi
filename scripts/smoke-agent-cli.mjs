#!/usr/bin/env node
// Offline provider checks with the captured Rust compatibility fixture.
import { randomUUID } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { offline, stream } from './smoke-support.mjs';

const markers = ['ROLE_OLD_REMOVED_TOOL', 'ROLE_NEW'];
const seen = [];

function messages(method, url, payload) {
  if (method !== 'POST') return {};
  if (!url.startsWith('/v1/messages') || url.includes('count_tokens')) return { input_tokens: 5 };
  // Capture only marker counts, including retries. Never log requests.
  const turns = JSON.stringify(payload.messages ?? []);
  if (turns.includes('LOCAL_TEST_')) {
    const system = JSON.stringify(payload.system ?? []);
    seen.push([
      ...markers.map(marker => system.split(marker).length - 1),
      ...markers.map((_, i) => turns.split(`LOCAL_TEST_${i}`).length - 1),
    ]);
  }
  const message = {
    id: 'msg_' + randomUUID().replaceAll('-', ''), type: 'message', role: 'assistant',
    model: payload.model ?? 'test', content: [], stop_reason: null, stop_sequence: null,
    usage: { input_tokens: 5, output_tokens: 0 },
  };
  if (!payload.stream) {
    return { ...message, content: [{ type: 'text', text: 'OK' }], stop_reason: 'end_turn' };
  }
  return stream([
    { type: 'message_start', message },
    { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
    { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'OK' } },
    { type: 'content_block_stop', index: 0 },
    { type: 'message_delta', delta: { stop_reason: 'end_turn', stop_sequence: null }, usage: { output_tokens: 1 } },
    { type: 'message_stop' },
  ]);
}

const prefix = 'USAGI_OVERRIDES=';
const fixture = readFileSync(process.argv[2], 'utf8').split(/\r?\n/).find(line => line.startsWith(prefix));
if (!fixture) throw new Error('Missing Rust configuration fixture');
const overrides = JSON.parse(fixture.slice(prefix.length));

await offline(messages, async (env, url, run) => {
  Object.assign(env, {
    CLAUDE_CONFIG_DIR: join(env.HOME, '..', 'claude'), ANTHROPIC_API_KEY: 'local-placeholder-key',
    ANTHROPIC_BASE_URL: url, CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1', DISABLE_AUTOUPDATER: '1',
    AGY_CLI_DISABLE_AUTO_UPDATE: '1', DISABLE_TELEMETRY: '1',
  });
  async function checked(tool, ...args) {
    const { code, timedOut, stdout, stderr } = await run(tool, ...args);
    if (code !== 0 || timedOut) throw new Error(`${tool} ${args[0]} failed`);
    return (stdout.length ? stdout : stderr).toString();
  }

  for (const [tool, options] of Object.entries({
    claude: ['--resume', '--settings', '--append-system-prompt', '--system-prompt-snapshot', '--effort'],
    codex: ['--config', '--sandbox', 'exec', 'resume'],
    agy: ['--print', '--conversation', '--disable-slash-commands', '--effort'],
  })) {
    console.log(tool, (await checked(tool, '--version')).split(/\r?\n/)[0]);
    const words = (await checked(tool, '--help')).split(/\s+/);
    for (const option of options) {
      if (!words.includes(option)) throw new Error(`${tool} no longer advertises ${option}`);
    }
  }
  async function accepted(args) {
    const { code, timedOut } = await run('codex', ...args, 'features', 'list');
    return code === 0 && !timedOut;
  }
  if (!await accepted(overrides)) {
    for (let i = 0; i < overrides.length; i += 2) {
      if (!await accepted(overrides.slice(0, i + 2))) {
        throw new Error('Codex rejected configuration through ' + overrides[i + 1].split('=')[0].trim());
      }
    }
    throw new Error('Codex configuration check failed');
  }

  const id = randomUUID();
  for (const [index, marker] of markers.entries()) {
    seen.length = 0;
    const conversation = index ? ['--resume', id, '--system-prompt-snapshot', 'off'] : ['--session-id', id];
    await checked('claude', '--print', '--setting-sources', '', '--strict-mcp-config', '--tools', '',
      '--disable-slash-commands', ...conversation, '--append-system-prompt', marker, '--', `LOCAL_TEST_${index}`);
    // A fresh session would have the right system marker but lose the first turn.
    if (!seen.length || !seen.every(row => isDeepStrictEqual(row, [1 - index, index, 1, index]))) {
      throw new Error(`Unexpected Claude instruction or history counts on turn ${index + 1}`);
    }
  }
});
console.log('Launch options, Codex overrides and Claude resumed instructions passed');
