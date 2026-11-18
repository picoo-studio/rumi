import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdtemp, writeFile, symlink, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { outcome, wait } from './max-aide-wait.mjs';

const request = {
  session_id: 'fictional-session', server: 'fictional-bridge',
  since: 0, timeout_ms: 2000, intervals_ms: [10, 20, 40],
};

test('IDLE + empty message + completed tool is not completion', () => {
  for (const message of [null, '', ' \n', '工具调用执行已完成']) {
    assert.equal(outcome({
      effective_state: 'IDLE', last_ai_message: message, tool_status: 'COMPLETED',
    }), 'waiting');
  }
  assert.equal(outcome({ status: 'IDLE', last_ai_message: 'fictional result' }), 'waiting');
  assert.equal(outcome({
    effective_state: 'IDLE', history_pending: true, last_ai_message: 'fictional result',
  }), 'waiting');
});

test('backoff repeats final interval, advances cursor and returns only a real reply', async () => {
  const calls = [];
  const result = await wait(request, {
    connect: async () => async since => {
      calls.push({ since, time: performance.now() });
      return {
        effective_state: 'IDLE', last_seq: since + 1,
        last_ai_message: calls.length === 5 ? 'fictional result' : '',
      };
    },
  });
  assert.equal(result.decision, 'ready');
  assert.equal(result.aide_wait.polls, 5);
  assert.deepEqual(calls.map(call => call.since), [0, 1, 2, 3, 4]);
  for (let index = 1; index < calls.length; index++) {
    assert.ok(calls[index].time - calls[index - 1].time >= [10, 20, 40, 40][index - 1] - 2);
  }
});

test('total deadline covers initialization, stalled reads and sleep', async () => {
  for (const stage of ['connect', 'read', 'sleep']) {
    let signal;
    const started = performance.now();
    const result = await wait({ ...request, timeout_ms: 35, intervals_ms: [5000] }, {
      connect: async (_, abort) => {
        signal = abort;
        if (stage === 'connect') return new Promise(() => {});
        return async () => stage === 'read' ? new Promise(() => {})
          : { effective_state: 'IDLE', last_ai_message: '' };
      },
    });
    assert.equal(result.decision, 'blocked');
    assert.equal(result.aide_wait.outcome, 'timeout');
    assert.match(result.reason, /35ms/);
    assert.ok(performance.now() - started < 1500);
    assert.ok(signal.aborted);
  }
});

test('questions and terminal failure never become success', async () => {
  for (const value of [
    { pending_question: { id: 'fictional-question' } }, { effective_state: 'ERROR' },
  ]) {
    const result = await wait(request, { connect: async () => async () => value });
    assert.equal(result.decision, 'blocked');
    if (value.pending_question) assert.deepEqual(result.pending_question, value.pending_question);
  }
  await assert.rejects(wait(request, {
    connect: async () => async () => ({ last_seq: -1 }),
  }), /游标/);
  for (const invalid of [
    { timeout_ms: 0 }, { intervals_ms: [] }, { intervals_ms: [20, 10] }, { since: -1 },
  ]) {
    await assert.rejects(wait({ ...request, ...invalid }));
  }
});

test('CLI resolves config dynamically, handles open SSE and propagates business errors', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'fictional-aide-'));
  const cursors = [];
  let businessError = false;
  let stall = false;
  const server = createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    const rpc = JSON.parse(body);
    if (stall) return;
    if (rpc.method === 'notifications/initialized') {
      res.writeHead(202).end();
      return;
    }
    let result = { protocolVersion: '2024-11-05', capabilities: {} };
    if (rpc.method === 'tools/call') {
      assert.equal(rpc.params.name, 'get_aide_session');
      assert.equal(rpc.params.arguments.session_id, request.session_id);
      cursors.push(rpc.params.arguments.since);
      result = businessError ? { isError: true } : {
        content: [{ type: 'text', text: JSON.stringify({
          effective_state: 'IDLE', last_seq: cursors.length,
          last_ai_message: cursors.length < 2 ? '' : 'fictional result',
        }) }],
      };
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write(`data: ${JSON.stringify({ jsonrpc: '2.0', id: rpc.id, result })}\n\n`);
  });
  t.after(async () => {
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
    await rm(directory, { recursive: true });
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const configPath = join(directory, 'fictional-config.json');
  await writeFile(configPath, JSON.stringify({
    mcpServers: { [request.server]: { url: `http://127.0.0.1:${server.address().port}` } },
  }));
  const script = fileURLToPath(new URL('./max-aide-wait.mjs', import.meta.url));
  const entry = join(directory, 'fictional-entry.mjs');
  await symlink(script, entry);
  async function run(value) {
    const child = spawn(process.execPath, [entry, JSON.stringify(value)], {
      env: { ...process.env, COPILOT_MCP_CONFIG: configPath },
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', chunk => { stdout += chunk; });
    child.stderr.on('data', chunk => { stderr += chunk; });
    const code = await new Promise((resolve, reject) => {
      child.once('error', reject);
      child.once('close', resolve);
    });
    return { code, stdout, stderr };
  }
  const ready = await run(request);
  assert.equal(ready.code, 0, ready.stderr);
  assert.equal(JSON.parse(ready.stdout).decision, 'ready');
  assert.deepEqual(cursors, [0, 1]);
  businessError = true;
  const failed = await run(request);
  assert.notEqual(failed.code, 0);
  assert.equal(failed.stdout, '');
  stall = true;
  const timedOut = await run({ ...request, timeout_ms: 35 });
  assert.notEqual(timedOut.code, 0);
  assert.equal(JSON.parse(timedOut.stdout).decision, 'blocked');
});
