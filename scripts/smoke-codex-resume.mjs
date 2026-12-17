#!/usr/bin/env node
// Offline Codex 0.178+ check for exact continuation and literal prompt delivery.
import { randomUUID } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { offline, stream } from './smoke-support.mjs';

const prompts = ['FIRST_TOKEN', '--SECOND_TOKEN', 'THIRD_TOKEN'];
const observations = [];

function responses(method, _url, payload) {
  if (method !== 'POST') return null;
  const inputs = JSON.stringify(payload.input);
  observations.push({
    model: payload.model, effort: payload.reasoning?.effort,
    counts: prompts.map(p => inputs.split(p).length - 1),
  });
  const item = {
    type: 'message', role: 'assistant', id: 'm1', status: 'completed',
    content: [{ type: 'output_text', text: 'OK', annotations: [] }],
  };
  return stream([
    { type: 'response.created', response: { id: 'r1', status: 'in_progress', output: [] } },
    { type: 'response.output_item.added', output_index: 0, item: { ...item, content: [] } },
    { type: 'response.output_text.delta', item_id: 'm1', output_index: 0, content_index: 0, delta: 'OK' },
    { type: 'response.output_item.done', output_index: 0, item },
    { type: 'response.completed', response: { id: 'r1', output: [item], status: 'completed' } },
  ]);
}

await offline(responses, async (env, url, run) => {
  writeFileSync(join(env.CODEX_HOME, 'config.toml'), `
model = "gpt-5.4"
model_provider = "localmock"
[model_providers.localmock]
name = "mock"
base_url = "${url}/v1"
wire_api = "responses"
`);
  function turn(thread, prompt) {
    // The second turn inherits both. On the third, specifying effort
    // alone would reset the model to gpt-5.4 on Codex 0.178.
    const overrides = [];
    if (prompt === prompts[0]) overrides.push('-c', 'model_reasoning_effort="low"');
    if (prompt === prompts[2]) overrides.push('-c', 'model_reasoning_effort="high"', '-m', 'gpt-5.5');
    return run('codex', ...overrides, '-c', 'approval_policy="never"', 'exec', '--skip-git-repo-check',
      '--json', '--sandbox', 'read-only', ...(thread ? ['resume', thread] : ['-m', 'gpt-5.5']), '--', prompt);
  }

  const missing = await turn(randomUUID(), 'MISSING');
  if (!missing.code || missing.timedOut || observations.length) {
    throw new Error('A missing ID must fail before reaching the model');
  }
  let thread;
  for (const [index, prompt] of prompts.entries()) {
    const result = await turn(thread, prompt);
    if (result.code !== 0 || result.timedOut) throw new Error(`Codex command failed on turn ${index + 1}`);
    const events = result.stdout.toString().trim().split(/\r?\n/).map(row => JSON.parse(row));
    const ids = events.filter(e => e.type === 'thread.started').map(e => e.thread_id);
    if (ids.length !== 1 || !ids[0] || (thread && thread !== ids[0])) {
      throw new Error('Codex changed the thread during resume');
    }
    thread = ids[0];
    const counts = prompts.map((_, i) => Number(i <= index));
    const effort = index === 2 ? 'high' : 'low';
    if (!isDeepStrictEqual(observations, [{ model: 'gpt-5.5', counts, effort }])) {
      throw new Error(`Model, reasoning effort or prompt history mismatch on turn ${index + 1}`);
    }
    observations.length = 0;
  }
});
console.log('Codex exact resume preserved thread, model, effort and one copy of each prompt');
