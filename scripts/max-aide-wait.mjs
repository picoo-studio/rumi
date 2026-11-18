import { readFile } from 'node:fs/promises';
import { realpathSync } from 'node:fs';
import { homedir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

export function outcome(value) {
  if (value.pending_question != null && value.pending_question !== false) return 'question';
  if (['ERROR', 'STOPPED', 'CANCELLED'].includes(value.effective_state)) return 'failed';
  const message = value.last_ai_message;
  return value.effective_state === 'IDLE'
    && (value.history_pending == null || value.history_pending === false)
    && typeof message === 'string' && message.trim() !== ''
    && message.trim() !== '工具调用执行已完成' ? 'ready' : 'waiting';
}

function validate(request) {
  if (typeof request.session_id !== 'string' || !/^[\w.:-]{1,72}$/.test(request.session_id)
    || typeof request.server !== 'string' || !request.server.trim()
    || !Number.isSafeInteger(request.since) || request.since < 0
    || !Number.isSafeInteger(request.timeout_ms) || request.timeout_ms <= 0
    || request.timeout_ms > 2 ** 31 - 1
    || !Array.isArray(request.intervals_ms) || !request.intervals_ms.length
    || request.intervals_ms.some((ms, index) => !Number.isSafeInteger(ms) || ms <= 0
      || (index > 0 && ms < request.intervals_ms[index - 1]))
    || ['env', 'tenant_code'].some(key => request[key] != null && typeof request[key] !== 'string')) {
    throw new Error('须提供合法 session_id、server、since、正数 timeout_ms 和非递减正数 intervals_ms 数组');
  }
}

async function bridge(request, signal, configPath) {
  let config;
  try {
    config = JSON.parse(await readFile(configPath, { signal, encoding: 'utf8' }));
  } catch {
    throw new Error('MCP 配置读取失败或 JSON 不合法');
  }
  const server = (config.mcpServers ?? config.servers)?.[request.server];
  if (!server || typeof server.url !== 'string' || !/^https?:\/\//.test(server.url)) {
    throw new Error('指定 MCP server 缺少 HTTP(S) 地址');
  }
  let id = 0;
  let session;
  async function rpc(method, params, notification = false) {
    const requestId = ++id;
    let response;
    try {
      response = await fetch(server.url, {
        method: 'POST', redirect: 'error', signal,
        headers: {
          ...server.headers, 'content-type': 'application/json',
          accept: 'application/json, text/event-stream',
          ...(session ? { 'mcp-session-id': session } : {}),
        },
        body: JSON.stringify({
          jsonrpc: '2.0', method, params, ...(!notification ? { id: requestId } : {}),
        }),
      });
    } catch {
      throw new Error('MCP 请求失败（连接或传输错误）');
    }
    if (!response.ok) {
      await response.body?.cancel();
      throw new Error(`MCP HTTP ${response.status}`);
    }
    session = response.headers.get('mcp-session-id') ?? session;
    if (notification) {
      await response.body?.cancel();
      return;
    }
    if (!response.body) throw new Error('MCP 响应缺少正文');
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let text = '';
    try {
      while (true) {
        const { value, done } = await reader.read();
        text += decoder.decode(value, { stream: !done });
        for (const candidate of [text, ...text.split(/\r?\n/).flatMap(
          line => line.startsWith('data:') ? [line.slice(5).trim()] : [],
        )]) {
          let reply;
          try { reply = JSON.parse(candidate); } catch { continue; }
          if (reply?.id !== requestId) continue;
          if (reply.error != null || reply.result?.isError === true) {
            throw new Error('MCP 返回业务错误；未重发写操作');
          }
          if (reply.result == null) throw new Error('MCP 响应缺少 result');
          return reply.result;
        }
        if (done) throw new Error('MCP 响应缺少匹配的 JSON-RPC result');
      }
    } finally {
      await reader.cancel();
    }
  }
  await rpc('initialize', {
    protocolVersion: '2024-11-05', capabilities: {},
    clientInfo: { name: 'rumi-aide-wait', version: '1' },
  });
  await rpc('notifications/initialized', {}, true);
  return async since => {
    const args = { session_id: request.session_id, since };
    for (const key of ['env', 'tenant_code']) {
      if (request[key] != null) args[key] = request[key];
    }
    const result = await rpc('tools/call', { name: 'get_aide_session', arguments: args });
    let value;
    try {
      value = JSON.parse(result.content.filter(part => part.type === 'text')
        .map(part => part.text).join('\n'));
    } catch {
      throw new Error('AIDE 响应 JSON 不合法');
    }
    if (value == null || typeof value !== 'object' || Array.isArray(value)
      || value.error != null || value.ok === false) {
      throw new Error('AIDE 返回业务错误；未重发写操作');
    }
    return value;
  };
}

export async function wait(request, {
  connect = bridge,
  configPath = process.env.COPILOT_MCP_CONFIG
    ?? join(process.env.RUMI_DATA ?? join(homedir(), '.rumi'), 'mcp.json'),
} = {}) {
  validate(request);
  const started = performance.now();
  const controller = new AbortController();
  let timer;
  let polls = 0;
  let since = request.since;
  const receipt = state => ({
    session_id: request.session_id, elapsed_ms: Math.floor(performance.now() - started),
    timeout_ms: request.timeout_ms, polls, last_seq: since, outcome: state,
  });
  const blocked = (state, reason, extra = {}) => ({
    decision: 'blocked', reason, aide_wait: receipt(state), ...extra,
  });
  const expired = () => blocked('timeout',
    `AIDE 等待超过配置上限 ${request.timeout_ms}ms；未停止或重发远端会话`);
  const deadline = new Promise(resolveDeadline => {
    timer = setTimeout(() => {
      controller.abort();
      resolveDeadline(expired());
    }, request.timeout_ms);
  });
  const polling = async () => {
    const read = await connect(request, controller.signal, configPath);
    while (!controller.signal.aborted) {
      if (performance.now() - started >= request.timeout_ms) return expired();
      const value = await read(since);
      polls++;
      if (performance.now() - started >= request.timeout_ms) return expired();
      if (value.last_seq != null) {
        if (!Number.isSafeInteger(value.last_seq) || value.last_seq < since) {
          throw new Error('AIDE 游标无效或倒退');
        }
        since = value.last_seq;
      }
      const state = outcome(value);
      if (state === 'ready') return { decision: 'ready', aide_wait: receipt(state), value };
      if (state === 'question') {
        return blocked(state, 'AIDE 需要用户回答；未代答', { pending_question: value.pending_question });
      }
      if (state === 'failed') return blocked(state, 'AIDE 会话错误或已停止，未完成');
      const interval = request.intervals_ms[Math.min(polls - 1, request.intervals_ms.length - 1)];
      await sleep(Math.min(interval, request.timeout_ms - (performance.now() - started)),
        undefined, { signal: controller.signal });
    }
  };
  try {
    return await Promise.race([deadline, polling()]);
  } finally {
    clearTimeout(timer);
    controller.abort();
  }
}

if (process.argv[1]
  && import.meta.url === pathToFileURL(realpathSync(resolve(process.argv[1]))).href) {
  try {
    const result = await wait(JSON.parse(process.argv[2]));
    console.log(JSON.stringify(result));
    if (result.decision !== 'ready') process.exitCode = 1;
  } catch {
    console.error('AIDE 等待失败：参数、配置或桥响应无效；未停止或重发远端会话');
    process.exitCode = 1;
  }
}
