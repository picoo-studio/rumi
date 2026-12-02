import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { Script } from "node:vm";

const source = readFileSync(new URL("./web/app.js", import.meta.url), "utf8");
const pricing = readFileSync(new URL("./web/pricing.js", import.meta.url), "utf8");
const script = new Script(`${pricing}\n${source}
globalThis.testAPI = {
  state, searchWords, fuzzyMatches, matches, field, messageMatches, messageList, mapMessages,
  renderRoundList, renderDetail, selectTab, openRound, loadHistory, loadRoundSearch, resetRoundSearch, tabs,
};`);

function createPage(historyResponse = (path) => Promise.resolve(path.includes("/rounds/search?")
  ? { ids: [] } : { entries: [], total: 0, offset: 0, limit: 100 })) {
  const nodes = new Map(), timers = new Map(), requests = [], errors = [];
  let timerID = 0;
  function node(selector) {
    if (!nodes.has(selector)) {
      const classes = new Set();
      nodes.set(selector, {
        value: "", innerHTML: "", textContent: "", disabled: false, scrollTop: 0,
        listeners: {}, attributes: {},
        addEventListener(name, listener) { this.listeners[name] = listener; },
        setAttribute(name, value) { this.attributes[name] = value; },
        querySelectorAll: () => [],
        classList: {
          add: (name) => classes.add(name),
          remove: (name) => classes.delete(name),
          toggle: (name, active) => active ? classes.add(name) : classes.delete(name),
        },
      });
    }
    return nodes.get(selector);
  }
  const context = {
    URLSearchParams, AbortController,
    console: { error: (error) => errors.push(error) },
    location: { search: "", pathname: "/", href: "http://localhost/" },
    history: { replaceState() {} },
    localStorage: { getItem: () => null, setItem() {} },
    window: { addEventListener() {} },
    document: {
      querySelector: node,
      querySelectorAll: () => [],
      addEventListener() {},
      body: node("body"),
    },
    setInterval() {},
    setTimeout(callback) {
      const id = ++timerID;
      timers.set(id, callback);
      return id;
    },
    clearTimeout: (id) => timers.delete(id),
    fetch: async (path, options) => {
      if (path === "./api/sessions") return new Promise(() => {});
      requests.push({ path, ...options });
      return { ok: true, json: () => historyResponse(path, options) };
    },
  };
  script.runInNewContext(context);
  return { ...context.testAPI, node, timers, requests, errors };
}

function message(role, content, index, status = "retained", extra = {}) {
  return { role, content, index, status, characters: content.length, tool_calls: [], raw: { role, content, ...extra } };
}

function prepareDetail(page, messages = []) {
  Object.assign(page.state, {
    detailOpen: true, session: "fixture", round: 2, tab: "request",
    overview: { rounds: [{ id: 1 }, { id: 2 }], history: { available: true, roles: [] }, memories: [] },
    detail: {
      round: { id: 2, tool_count: 0, usage: null },
      messages, choices: [], executions: [], change: null,
      request: JSON.stringify({ model: "fixture", messages: messages.map((entry) => entry.raw), tools: [] }),
      response: JSON.stringify({ id: "fixture", choices: [] }),
    },
  });
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

test("viewer API paths resolve beneath both standalone and mounted page URLs", async () => {
  const page = createPage();
  prepareDetail(page);
  page.state.session = "项目 #1";
  page.state.tab = "history";
  await page.loadHistory();
  page.node("#round-search").listeners.input({ target: { value: "query" } });
  [...page.timers.values()][0]();
  await flush();
  assert.equal(page.requests.length, 2);
  for (const base of ["http://localhost/", "http://localhost/dev/"]) {
    const prefix = new URL(base).pathname;
    for (const request of page.requests) {
      const url = new URL(request.path, base);
      assert.equal(url.origin, new URL(base).origin);
      assert.ok(url.pathname.startsWith(`${prefix}api/sessions/`));
      assert.match(url.pathname, /%E9%A1%B9%E7%9B%AE%20%231\//);
    }
  }
  assert.equal(page.errors.length, 0);
});

test("fuzzy matching uses ordered characters and all whitespace-separated words", () => {
  const page = createPage();
  for (const [value, query, expected] of [
    ["context.maintain", "CTXMNT", true],
    ["context.maintain", "maintaincontext", false],
    ["MCP read_file retry", "retry MCP", true],
    ["MCP read_file retry", "retry missing", false],
    ["abc", "ac", true],
    ["abc", "ca", false],
    ["abc", "aa", false],
    ["anything", " \t\n\u0085\u3000", true],
    ["context.maintain 42", "\u00a0CTXMNT\u300042", true],
    ["a.b", "a.b", true],
    ["axb", "a.b", false],
    ["100%", "%", true],
    ["100", "%", false],
    ["\u4e0a\u4e0b\u6587\u88c1\u526a", "\u4e0a\u4e0b\u88c1\u526a", true],
    ["\u4e0a\u4e0b\u6587\u88c1\u526a", "\u526a\u88c1", false],
    ["x\u{1f680}y\u{1f680}", "\u{1f680}\u{1f680}", true],
    ["x\u{1f680}y", "\u{1f680}\u{1f680}", false],
    ["\ufeffvalue", "\ufeff", true],
    ["value", "\ufeff", false],
  ]) {
    assert.equal(page.fuzzyMatches(value, page.searchWords(query)), expected, `${JSON.stringify(query)} in ${JSON.stringify(value)}`);
  }
});

test("full-payload sequence search preserves ordering and shows all request kinds", async () => {
  const page = createPage((path) => Promise.resolve({
    ids: new URL(path, "http://localhost").searchParams.get("q") === "missing" ? [] : [2],
  }));
  page.state.session = "fixture";
  page.state.overview = { rounds: [
    { id: 1, model: "model-one", preview: "initial", tool_calls: [], compaction_tools: [] },
    { id: 2, model: "model-two", preview: "maintenance", tool_calls: ["context.maintain"], compaction_tools: [], change: { removed: 2 } },
    { id: 3, model: "model-three", preview: "alpha omega", tool_calls: ["files.read"], compaction_tools: [] },
  ] };
  const ids = () => [...page.node("#round-list").innerHTML.matchAll(/data-round="(\d+)"/g)].map((match) => Number(match[1]));
  page.renderRoundList();
  assert.deepEqual(ids(), [3, 2, 1]);
  assert.equal("filter" in page.state, false);
  page.state.roundOrder = "asc";
  page.renderRoundList();
  assert.deepEqual(ids(), [1, 2, 3]);
  page.state.roundOrder = "desc";
  page.state.roundQuery = "CTXMNT MODEL-TWO";
  await page.loadRoundSearch();
  assert.deepEqual(ids(), [2]);
  assert.equal(page.node("#round-count").textContent, "1 / 3");
  page.state.roundQuery = "missing";
  await page.loadRoundSearch();
  assert.deepEqual(ids(), []);
});

test("request context reverses only its display, keeps indices and opens the newest match", () => {
  const page = createPage();
  const messages = [
    message("user", "shared first", 4),
    message("assistant", "other", 9),
    message("user", "shared latest", 12),
  ];
  prepareDetail(page, messages);
  page.renderDetail();
  const indices = () => [...page.node("#detail").innerHTML.matchAll(/title="#(\d+) /g)].map((match) => Number(match[1]));
  assert.deepEqual(indices(), [12, 9, 4]);
  assert.deepEqual(messages.map((entry) => entry.index), [4, 9, 12]);
  const firstMessage = page.node("#detail").innerHTML.match(/<details class="message [^>]+>/)?.[0];
  assert.match(firstMessage, / open/);
  page.state.messageQuery = "shared";
  page.state.messageRole = "user";
  page.renderDetail();
  assert.deepEqual(indices(), [12, 4]);
  assert.deepEqual(messages.map((entry) => entry.index), [4, 9, 12]);
  assert.match(page.node("#detail").innerHTML, /2 \/ 3 条消息/);
});

test("session memory is separate from request tabs and can return to request details", async () => {
  const page = createPage();
  prepareDetail(page);
  const detail = page.state.detail;
  const request = detail.request;
  assert.equal(page.tabs.includes("memory"), false);
  assert.equal(page.tabs.includes("history"), true);
  await page.openRound(2, "memory");
  assert.equal(page.requests.length, 0);
  assert.equal(page.node(".tabs").hidden, true);
  assert.equal(page.node("#round-header").hidden, true);
  assert.equal(page.node("#dialog-title").textContent, "会话工作记忆");
  assert.equal(page.node("#return-to-request").hidden, false);
  assert.equal(page.node("#detail").attributes["aria-labelledby"], "dialog-title");
  page.state.detail = null;
  await page.openRound(2, "memory");
  assert.equal(page.requests.length, 0);
  page.state.detail = detail;
  page.selectTab("overview");
  assert.equal(page.state.tab, "overview");
  assert.equal(page.node(".tabs").hidden, false);
  assert.equal(page.node("#round-header").hidden, false);
  assert.equal(page.node("#return-to-request").hidden, true);
  assert.equal(page.node("#dialog-title").textContent, "请求详情");
  assert.equal(page.state.round, 2);
  assert.equal(page.state.detail.request, request);
});

test("the reported Chinese query finds a server result absent from its truncated preview", async () => {
  const query = "\u8c03\u7814\u8fb9\u754c";
  const page = createPage((path) => {
    const url = new URL(path, "http://localhost");
    assert.equal(url.pathname, "/api/sessions/fixture/rounds/search");
    assert.equal(url.searchParams.get("q"), query);
    return Promise.resolve({ ids: [535] });
  });
  page.state.session = "fixture";
  page.state.overview = { rounds: [
    { id: 535, model: "model", preview: "report details", tool_calls: [], compaction_tools: [] },
  ] };
  page.node("#round-search").listeners.input({ target: { value: query } });
  assert.match(page.node("#round-list").innerHTML, /class="loading"/);
  assert.equal(page.timers.size, 1);
  [...page.timers.values()][0]();
  await flush();
  assert.match(page.node("#round-list").innerHTML, /data-round="535"/);
  assert.equal(page.node("#round-count").textContent, "1 / 1");
  assert.equal(page.state.overview.rounds[0].preview.includes(query), false);
  assert.equal(page.errors.length, 0);
});

test("new sequence queries cancel old requests and clearing the input restores the list", async () => {
  let finishOld;
  const page = createPage((path) => new URL(path, "http://localhost").searchParams.get("q") === "old"
    ? new Promise((resolve) => { finishOld = resolve; })
    : Promise.resolve({ ids: [2] }));
  page.state.session = "fixture";
  page.state.overview = { rounds: [1, 2].map((id) => ({
    id, model: "model", preview: "report", tool_calls: [], compaction_tools: [],
  })) };
  page.state.roundQuery = "old";
  const old = page.loadRoundSearch();
  await flush();
  page.state.roundQuery = "new";
  await page.loadRoundSearch();
  assert.equal(page.requests[0].signal.aborted, true);
  finishOld({ ids: [1] });
  await old;
  assert.match(page.node("#round-list").innerHTML, /data-round="2"/);
  assert.doesNotMatch(page.node("#round-list").innerHTML, /data-round="1"/);
  page.node("#round-search").listeners.input({ target: { value: "" } });
  assert.match(page.node("#round-list").innerHTML, /data-round="1"/);
  assert.match(page.node("#round-list").innerHTML, /data-round="2"/);
  assert.equal(page.timers.size, 0);
});

test("failed or invalid full-payload search cannot look like successful empty results", async () => {
  for (const response of [
    () => Promise.resolve({ ids: null }),
    () => Promise.resolve({ ids: [0] }),
    () => Promise.reject(new Error("search unavailable")),
  ]) {
    const page = createPage(response);
    page.state.session = "fixture";
    page.state.overview = { rounds: [] };
    page.state.roundQuery = "needle";
    await assert.rejects(page.loadRoundSearch());
    assert.match(page.node("#round-list").innerHTML, /class="inline-error"/);
    assert.doesNotMatch(page.node("#round-list").innerHTML, /class="empty-message"/);
  }
});

test("changing sessions invalidates pending sequence results", async () => {
  let finish;
  const page = createPage(() => new Promise((resolve) => { finish = resolve; }));
  page.state.session = "first";
  page.state.overview = { rounds: [] };
  page.state.roundQuery = "needle";
  const pending = page.loadRoundSearch();
  await flush();
  page.resetRoundSearch();
  page.state.session = "second";
  finish({ ids: [535] });
  await pending;
  assert.equal(page.state.roundMatches, null);
});

test("message role and fuzzy content filters intersect without renumbering or changing maps", () => {
  const page = createPage();
  const messages = [
    message("user", "needle tool", 8),
    message("tool", "needle result", 12, "added"),
    message("tool", "other output", 14),
  ];
  page.state.messageQuery = "NDL";
  page.state.messageRole = "tool";
  const html = page.messageList(messages);
  assert.match(html, /1 \/ 3/);
  assert.match(html, /message-index">#12</);
  assert.doesNotMatch(html, /message-index">#8</);
  assert.doesNotMatch(html, /message-index">#14</);
  assert.equal((page.mapMessages(messages).match(/<span /g) || []).length, 1);
  assert.equal(messages[1].index, 12);
  page.state.messageRole = "system";
  assert.match(page.messageList(messages), /empty-message/);
  assert.match(page.messageList(messages), /0 \/ 3/);
});

test("all standard and nonstandard roles are selected by metadata, not body text", () => {
  const page = createPage();
  const roles = ["system", "developer", "user", "assistant", "tool", "function", ""];
  const messages = roles.map((role, index) => message(role, "system developer user assistant tool", index + 1));
  for (const role of roles.slice(0, 5)) {
    page.state.messageRole = role;
    assert.deepEqual(messages.filter(page.messageMatches).map((entry) => entry.role), [role]);
  }
  page.state.messageRole = "other";
  assert.deepEqual(messages.filter(page.messageMatches).map((entry) => entry.role), ["function", ""]);
  page.state.messageRole = "all";
  assert.equal(messages.filter(page.messageMatches).length, messages.length);
});

test("fuzzy field searches keep cross-field matches visible and escape HTML", () => {
  const page = createPage();
  page.state.messageQuery = "ALPHA BETA";
  const html = page.field("container", { first: "alpha", second: "beta <img src=x>" });
  assert.match(html, /alpha/);
  assert.match(html, /beta &lt;img src=x&gt;/);
  assert.doesNotMatch(html, /<img/);
  page.state.messageQuery = "\u3000";
  assert.doesNotMatch(page.field("container", { first: "alpha" }), /data-loaded="true"/);
});

test("role filtering covers responses and both diff sides but preserves evidence totals", () => {
  const page = createPage();
  const user = message("user", "goal", 4), tool = message("tool", "result", 9, "added");
  prepareDetail(page, [user, tool]);
  const assistant = message("assistant", "answer", 1);
  page.state.detail.choices = [{ position: 0, index: 0, raw: { message: assistant.raw }, message: assistant }];
  page.state.tab = "response";
  page.state.messageRole = "user";
  page.renderDetail();
  assert.doesNotMatch(page.node("#detail").innerHTML, /class="message /);
  assert.match(page.node("#detail").innerHTML, /0 \/ 1/);
  page.state.messageRole = "assistant";
  page.renderDetail();
  assert.match(page.node("#detail").innerHTML, /role-assistant/);
  page.state.tab = "diff";
  page.state.messageRole = "user";
  page.state.detail.change = {
    previous_id: 1, removed: 2, retained: 1, added: 1, previous_messages: 3, current_messages: 2,
    before_chars: 30, after_chars: 20, removed_chars: 10,
    removed_messages: [message("user", "old goal", 2, "removed"), message("tool", "old result", 3, "removed")],
    compactions: [{
      status: "confirmed", tool_name: "context.maintain", call_id: "call", actions: [],
      continuation: "result", arguments: '{"continuation":"result"}', results: [tool],
    }],
  };
  page.renderDetail();
  const html = page.node("#detail").innerHTML;
  assert.equal((html.match(/class="role role-user"/g) || []).length, 1);
  assert.match(html, /本轮新增的消息/);
  assert.doesNotMatch(html, /当前实际发送的上下文|>goal<\/pre>/);
  assert.doesNotMatch(html, /class="role role-tool"/);
  assert.match(html, /class="removed"><strong>\u22122<\/strong>/);
  assert.equal(page.state.detail.change.removed, 2);
  assert.equal(page.state.detail.change.compactions[0].results.length, 1);
  page.state.messageRole = "all";
  page.renderDetail();
  assert.match(page.node("#detail").innerHTML, /class="role role-tool"/);
  assert.doesNotMatch(page.node("#detail").innerHTML, />goal<\/pre>/);
});

test("role controls are disabled on non-message tabs without losing the selection", () => {
  const page = createPage();
  prepareDetail(page);
  page.state.messageRole = "user";
  for (const tab of ["overview", "request", "response", "tools", "diff", "usage", "history", "memory", "raw"]) {
    page.state.tab = tab;
    page.renderDetail();
    assert.equal(page.node("#message-role").disabled, !["request", "response", "diff", "history"].includes(tab), tab);
    assert.equal(page.node("#message-search").disabled, tab === "raw", tab);
    assert.equal(page.node(".message-role-control").hidden, !["request", "response", "diff", "history"].includes(tab), tab);
    assert.equal(page.node("#expand-all").hidden, ["overview", "usage", "raw"].includes(tab), tab);
    assert.equal(page.node(".detail-toolbar").hidden, tab === "raw", tab);
    assert.equal(page.state.messageRole, "user");
  }
});

test("history role changes cancel pending debounce and send all filters before pagination", async () => {
  const page = createPage();
  prepareDetail(page);
  page.state.tab = "history";
  page.state.historyFilter = "removed";
  page.state.historyOffset = 100;
  page.node("#message-search").listeners.input({ target: { value: "CTXMNT" } });
  assert.equal(page.timers.size, 1);
  page.node("#message-role").listeners.change({ target: { value: "tool" } });
  await flush();
  assert.equal(page.timers.size, 0);
  assert.equal(page.requests.length, 1);
  const url = new URL(page.requests[0].path, "http://localhost");
  assert.equal(url.searchParams.get("role"), "tool");
  assert.equal(url.searchParams.get("q"), "CTXMNT");
  assert.equal(url.searchParams.get("state"), "removed");
  assert.equal(url.searchParams.get("offset"), "0");
  assert.equal(page.state.historyOffset, 0);
  assert.equal(page.errors.length, 0);
});

test("a stale history response cannot replace a new role-filtered page", async () => {
  let finishOld;
  let calls = 0;
  const page = createPage(() => ++calls === 1
    ? new Promise((resolve) => { finishOld = resolve; })
    : Promise.resolve({ entries: [], total: 7, offset: 0, limit: 100 }));
  prepareDetail(page);
  page.state.tab = "history";
  const old = page.loadHistory(100);
  await flush();
  page.node("#message-role").listeners.change({ target: { value: "tool" } });
  await flush();
  assert.equal(page.requests[0].signal.aborted, true);
  assert.equal(page.state.historyPage.total, 7);
  finishOld({ entries: [], total: 999, offset: 100, limit: 100 });
  await old;
  assert.equal(page.state.historyPage.total, 7);
  assert.equal(page.state.historyPage.offset, 0);
  assert.equal(page.errors.length, 0);
});
