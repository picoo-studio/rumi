import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { Script } from "node:vm";

const pricing = readFileSync(new URL("./web/pricing.js", import.meta.url), "utf8");
const context = {};
new Script(`${pricing}\nglobalThis.costs = TokenCosts;`).runInNewContext(context);
const costs = context.costs;
const plain = (value) => JSON.parse(JSON.stringify(value));
const count = (value, source = "reported", partial = false) => ({ value, source, partial });
const price = { preset: "custom", currency: "USD", input: 2, cached: .5, write: 2.5, output: 8, reference: false };
const round = (id = 1, model = "fixture", tokens = {}) => ({
  id, model, message_count: 1, context_chars: 20, tool_count: 0,
  tool_calls: [], compaction_tools: [], preview: "response",
  tokens: { input: count(1000000), output: count(100000), cached_input: 400000, cache_write_input: 100000, reasoning: 20000, warnings: [], ...tokens },
});
const near = (actual, expected) => assert.ok(Math.abs(actual - expected) < 1e-10, `${actual} != ${expected}`);

test("per-million pricing deducts cached reads and writes and never adds reasoning twice", () => {
  const cost = costs.quote(round(), price);
  near(cost.inputAmount, 1.45);
  near(cost.outputAmount, .8);
  near(cost.amount, 2.25);
  assert.equal(cost.partial, false);
  assert.equal(cost.cacheAssumed, false);
});

test("unreported cache does not invent a discount and blank cache prices use the input rate", () => {
  const unknown = costs.quote(round(1, "fixture", { cached_input: null, cache_write_input: null }), price);
  near(unknown.amount, 2.8);
  assert.equal(unknown.cacheAssumed, true);
  const blank = costs.quote(round(), { ...price, cached: null, write: null });
  near(blank.amount, 2.8);
  assert.equal(blank.cacheAssumed, true);
});

test("intentional free rates and zero cache are distinct from unknown usage", () => {
  const free = costs.quote(round(), { ...price, input: 0, cached: 0, write: 0, output: 0 });
  assert.equal(free.amount, 0);
  assert.equal(free.partial, false);
  const unknown = costs.quote(round(1, "fixture", { input: null, output: null, cached_input: null, cache_write_input: null }), price);
  assert.equal(unknown.amount, null);
  assert.equal(unknown.partial, true);
  const zeroCache = costs.quote(round(1, "fixture", { cached_input: 0, cache_write_input: 0 }), price);
  assert.equal(zeroCache.cacheAssumed, false);
});

test("missing and partial components remain explicit partial subtotals", () => {
  const missing = costs.quote(round(1, "fixture", { input: null, cached_input: null, cache_write_input: null }), price);
  near(missing.amount, .8);
  assert.equal(missing.inputAmount, null);
  assert.equal(missing.partial, true);
  const partial = costs.quote(round(1, "fixture", { input: count(1000000, "estimated", true), cached_input: null, cache_write_input: null }), price);
  near(partial.amount, 2.8);
  assert.equal(partial.partial, true);
  assert.equal(partial.estimated, true);
});

test("reported multimodal totals are not billed at ordinary text rates", () => {
  const outputOnly = costs.quote(round(1, "fixture", { unpriced_input: true }), price);
  near(outputOnly.amount, .8);
  assert.equal(outputOnly.inputAmount, null);
  assert.equal(outputOnly.partial, true);
  assert.match(outputOnly.reason, /多模态/);
  const neither = costs.quote(round(1, "fixture", { unpriced_input: true, unpriced_output: true }), price);
  assert.equal(neither.amount, null);
});

test("default presets have sourced snapshots and do not claim a private alias has official pricing", () => {
  for (const [model, preset] of [
    ["qwen3.8-flash", "qwen3.8-flash"],
    ["private-Qwen-next-fp8", "qwen3.8-flash"],
    ["gpt-4o-mini", "gpt-4o-mini"],
    ["gpt-4o-mini-2024-07-18", "gpt-4o-mini"],
    ["gpt-4.1-mini-2025-04-14", "gpt-4.1-mini"],
    ["gpt-4o-mini-audio-preview", "gpt-4o-mini"],
    ["private-alias", "gpt-4o-mini"],
    ["", "gpt-4o-mini"],
  ]) {
    const config = costs.defaultPrice(model);
    assert.equal(config.preset, preset);
    assert.equal(config.reference, true);
    assert.doesNotThrow(() => costs.validatePrice(config));
  }
  const qwen = costs.defaultPrice("qwen3.8-flash");
  assert.deepEqual([qwen.input, qwen.output, qwen.currency, qwen.cached], [.15, .47, "USD", null]);
  const openai = costs.defaultPrice("gpt-4o-mini");
  assert.deepEqual([openai.input, openai.cached, openai.output], [.15, .075, .6]);
  for (const preset of costs.presets) assert.match(preset.source, /^https:\/\/(www\.alibabacloud\.com|developers\.openai\.com)\//);
});

test("default price applicability is enforced instead of pricing unsupported token tiers", () => {
  const cost = costs.quote(round(1, "qwen3.8-flash", { input: count(1000001), cached_input: null, cache_write_input: null }), costs.defaultPrice("qwen3.8-flash"));
  assert.equal(cost.amount, null);
  assert.match(cost.reason, /范围/);
});

test("different model prices and currencies are aggregated separately without deduplicating calls", () => {
  const rounds = [
    round(1, "usd"), round(2, "usd"),
    round(3, "cny", { input: count(1000000, "estimated"), output: count(100000, "estimated"), cached_input: null, cache_write_input: null }),
    round(4, "unknown", { input: null, output: null, cached_input: null, cache_write_input: null }),
  ];
  const configs = new Map([["usd", price], ["cny", { ...price, currency: "CNY" }]]);
  const summary = costs.summarize(rounds, configs);
  assert.equal(summary.reportedRounds, 2);
  assert.equal(summary.estimatedRounds, 1);
  assert.equal(summary.referenceRounds, 1);
  assert.equal(summary.unpricedRounds, 1);
  assert.equal(summary.input.reported, 2000000);
  assert.equal(summary.input.estimated, 1000000);
  assert.equal(summary.input.missing, 1);
  near(summary.currencies.get("USD").amount, 4.5);
  near(summary.currencies.get("CNY").amount, 2.8);
  assert.equal(summary.models.get("usd").rounds, 2);
  assert.equal(summary.models.get("unknown").priced, 0);
});

test("estimated zero is still marked estimated and does not change a reported input source", () => {
  const summary = costs.summarize([round(1, "fixture", { output: count(0, "estimated") })], new Map([["fixture", price]]));
  assert.equal(summary.input.estimatedRounds, 0);
  assert.equal(summary.output.estimatedRounds, 1);
  assert.equal(summary.output.estimated, 0);
  const partial = costs.summarize([round(1, "fixture", { input: count(1000000, "reported", true), unpriced_input: true })], new Map([["fixture", price]]));
  assert.equal(partial.reportedRounds, 0);
  assert.equal(partial.partialRounds, 1);
});

test("invalid prices, unsafe counts and impossible caches fail explicitly", () => {
  for (const bad of [
    { ...price, input: -1 }, { ...price, output: Infinity }, { ...price, cached: NaN },
    { ...price, input: null }, { ...price, currency: "invalid" }, { ...price, reference: "false" },
    { ...price, preset: "missing" },
  ]) assert.throws(() => costs.validatePrice(bad), /单价/);
  for (const tokens of [
    { input: count(-1) }, { input: count(1.5) }, { input: count(9007199254740992) },
    { cached_input: -1 }, { cached_input: 1000001 }, { cached_input: .5 },
    { input: count(1000000, "estimated") },
  ]) assert.throws(() => costs.quote(round(1, "fixture", tokens), price), /token|缓存/);
  assert.throws(() => costs.summarize([
    round(1, "fixture", { input: count(Number.MAX_SAFE_INTEGER), cached_input: null, cache_write_input: null }),
    round(2, "fixture", { input: count(1), cached_input: null, cache_write_input: null }),
  ], new Map([["fixture", price]])), /安全整数/);
});

test("configuration round trips by exact model key without prototype collisions", () => {
  const config = new Map([["model-a", price], ["__proto__", { ...price, currency: "CNY" }]]);
  const restored = costs.parseConfigurations(costs.serializeConfigurations(config));
  assert.deepEqual(plain([...restored]), plain([...config]));
  assert.equal(costs.parseConfigurations(null).size, 0);
  for (const raw of ["{", "null", "[]", '{"version":0,"models":[]}', '{"version":1,"models":[null]}',
    JSON.stringify({ version: 1, models: [{ model: "same", price }, { model: "same", price }] })]) {
    assert.throws(() => costs.parseConfigurations(raw));
  }
});

const app = readFileSync(new URL("./web/app.js", import.meta.url), "utf8");
const pageScript = new Script(`${pricing}\n${app}\nglobalThis.api = {
  state, renderOverview, renderUsage, renderRoundList, renderContextVolume, renderChart, setChartReadout,
  money, tokenText, tokenSource, loadPricing, renderPricingControls,
  time, rtText, renderRoundHeader, renderCallOverview, renderMemory, renderHistory,
  openRound, loadSession, refresh, renderDetail, selectTab, renderRequest, renderResponse, renderDiff,
  setSessionDialogsAvailable, setSessionStatus, fail,
};`);

function createPage({ saved = null, readError, writeError, response } = {}) {
  const nodes = new Map(), storage = new Map(), events = new Map(), warnings = [], errors = [], scrolls = [];
  if (saved !== null) storage.set(costs.storageKey, saved);
  function node(selector) {
    if (!nodes.has(selector)) {
      let value = "";
      const classes = new Set();
      nodes.set(selector, {
        get value() { return value; }, set value(next) { value = String(next); },
        textContent: "", innerHTML: "", disabled: false, checked: false, scrollTop: 0, listeners: {}, attributes: {},
        open: false,
        showModal() { this.open = true; },
        close() { this.open = false; },
        scrollIntoView(options) { this.scrollOptions = options; },
        getBoundingClientRect() { return { top: this.top ?? 0 }; },
        focus(options) { this.focusOptions = options; },
        addEventListener(name, listener, options) { this.listeners[name] = listener; this.attributes[`${name}Options`] = options; },
        setAttribute(name, value) { this.attributes[name] = String(value); }, querySelectorAll: () => [],
        classList: {
          add: (name) => classes.add(name), remove: (name) => classes.delete(name),
          toggle: (name, active) => active ? classes.add(name) : classes.delete(name),
        },
      });
    }
    return nodes.get(selector);
  }
  const context = {
    URLSearchParams, AbortController,
    console: { warn: (...args) => warnings.push(args), error: (error) => errors.push(error) },
    location: { search: "", pathname: "/", href: "http://localhost/" },
    history: { replaceState() {} },
    document: { querySelector: node, querySelectorAll: () => [], addEventListener() {}, body: node("body") },
    window: { addEventListener: (name, listener) => events.set(name, listener), scrollBy: (options) => scrolls.push(options) },
    getComputedStyle: () => ({ lineHeight: "22.4px" }),
    localStorage: {
      getItem(key) { if (readError) throw readError; return storage.get(key) ?? null; },
      setItem(key, value) { if (writeError) throw writeError; storage.set(key, value); },
    },
    setInterval() {}, setTimeout() {}, clearTimeout() {},
    fetch: (path) => path === "./api/sessions" || !response ? new Promise(() => {})
      : Promise.resolve({ ok: true, json: () => response(path) }),
  };
  pageScript.runInNewContext(context);
  const api = context.api;
  api.state.overview = {
    session: { id: "fixture" }, rounds: [round()],
    stats: { rounds: 1, tool_calls: 0, errored_rounds: 0, compactions: 0, removed_messages: 0, peak_messages: 1 },
    warnings: [], history: { available: false, roles: [] }, memories: [],
  };
  return { ...api, node, storage, events, warnings, errors, scrolls };
}

test("session settings open independently and preserve selected request, filters and pricing drafts", () => {
  const page = createPage();
  page.renderOverview();
  Object.assign(page.state, { round: 1, tab: "request", roundQuery: "active", messageRole: "tool", pricingDirty: true });
  page.node("#pricing-input").value = "12.5";
  assert.equal(page.node("#open-session-settings").disabled, false);
  assert.equal(page.node("#open-session-statistics").disabled, false);
  page.node("#open-session-settings").listeners.click();
  assert.equal(page.node("#session-settings").open, true);
  page.renderOverview();
  assert.equal(page.node("#session-settings").open, true);
  assert.equal(page.node("#pricing-input").value, "12.5");
  assert.equal(page.state.pricingDirty, true);
  page.node("#close-session-settings").listeners.click();
  assert.equal(page.node("#session-settings").open, false);
  assert.deepEqual([page.state.round, page.state.tab, page.state.roundQuery, page.state.messageRole], [1, "request", "active", "tool"]);
  page.node("#open-session-settings").listeners.click();
  assert.equal(page.node("#pricing-input").value, "12.5");
  page.node("#open-session-statistics").listeners.click();
  assert.equal(page.node("#session-settings").open, false);
  assert.equal(page.node("#session-statistics").open, true);
  assert.equal(page.node("#pricing-input").value, "12.5");
  page.node("#close-session-statistics").listeners.click();
  assert.equal(page.node("#session-statistics").open, false);
  page.node("#open-session-statistics").listeners.click();
  page.setSessionDialogsAvailable(false);
  assert.equal(page.node("#session-settings").open, false);
  assert.equal(page.node("#session-statistics").open, false);
  assert.equal(page.node("#open-session-settings").disabled, true);
  assert.equal(page.node("#open-session-statistics").disabled, true);
});

test("successful session metadata stays in statistics rather than the workspace header", () => {
  const page = createPage();
  page.state.session = "fixture";
  page.state.overview.session.name = "Fixture session";
  page.node("#error").hidden = true;
  page.setSessionStatus();
  assert.equal(page.node("#status").hidden, true);
  assert.equal(page.node("#status").textContent, "");
  assert.match(page.node("#session-summary").textContent, /Fixture session \/ fixture · 1 次请求 · 读取于/);
  page.loadSession("fixture");
  assert.equal(page.node("#status").hidden, false);
  assert.match(page.node("#status").textContent, /正在分析/);
});

test("refresh failures remain visible inside settings and in the workspace", () => {
  const page = createPage();
  page.node("#status").hidden = true;
  page.node("#open-session-settings").listeners.click();
  page.fail(new Error("fixture refresh failure"));
  assert.equal(page.node("#status").hidden, false);
  assert.match(page.node("#status").textContent, /读取失败/);
  page.setSessionStatus();
  assert.equal(page.node("#status").hidden, false);
  assert.match(page.node("#status").textContent, /读取失败/);
  assert.equal(page.node("#session-settings-error").hidden, false);
  assert.equal(page.node("#session-settings-error-text").textContent, "fixture refresh failure");
  assert.equal(page.node("#session-statistics-error").hidden, false);
  assert.equal(page.node("#session-statistics-error-text").textContent, "fixture refresh failure");
  assert.equal(page.node("#session-settings").open, true);
  assert.equal(page.errors.length, 1);
});

test("saving model prices recalculates the entire overview without resetting filters", () => {
  const page = createPage();
  page.renderOverview();
  Object.assign(page.state, { roundQuery: "active", roundMatches: new Set([1]), messageRole: "tool" });
  page.node("#pricing-input").value = "2";
  page.node("#pricing-cached").value = ".5";
  page.node("#pricing-write").value = "2.5";
  page.node("#pricing-output").value = "8";
  page.node("#pricing-reference").checked = false;
  page.node("#pricing-preset").value = "custom";
  page.node("#pricing-form").listeners.submit({ preventDefault() {} });
  const saved = costs.parseConfigurations(page.storage.get(costs.storageKey));
  assert.deepEqual(plain(saved.get("fixture")), price);
  assert.match(page.node("#stats").innerHTML, /2\.25/);
  assert.match(page.node("#pricing-notice").textContent, /已保存/);
  assert.deepEqual([page.state.roundQuery, page.state.messageRole], ["active", "tool"]);
});

test("saved prices load before first render and message filters do not reload pricing", () => {
  const saved = costs.serializeConfigurations(new Map([["fixture", price]]));
  const page = createPage({ saved });
  assert.deepEqual(plain(page.state.prices.get("fixture")), price);
  page.renderOverview();
  assert.match(page.node("#stats").innerHTML, /2\.25/);
  page.state.prices.set("fixture", { ...price, input: 99 });
  page.node("#message-role").listeners.change({ target: { value: "tool" } });
  assert.equal(page.state.prices.get("fixture").input, 99);
});

test("invalid form rates do not overwrite previously saved configuration", () => {
  const saved = costs.serializeConfigurations(new Map([["fixture", price]]));
  const page = createPage({ saved });
  page.renderOverview();
  for (const value of ["", "-1", "Infinity"]) {
    page.node("#pricing-input").value = value;
    page.node("#pricing-form").listeners.submit({ preventDefault() {} });
    assert.equal(page.storage.get(costs.storageKey), saved);
    assert.match(page.node("#pricing-notice").textContent, /单价|留空/);
  }
});

test("storage failures and corrupt configurations are visible, not silent success", () => {
  for (const options of [
    { saved: "{" }, { saved: '{"version":1,"models":[null]}' },
    { readError: new DOMException("blocked", "SecurityError") },
  ]) {
    const page = createPage(options);
    page.renderOverview();
    assert.match(page.node("#accounting-note").textContent, /读取失败/);
    assert.equal(page.warnings.length, 1);
    if (options.saved) assert.equal(page.storage.get(costs.storageKey), options.saved);
  }
  const page = createPage({ writeError: new DOMException("full", "QuotaExceededError") });
  page.renderOverview();
  page.node("#pricing-form").listeners.submit({ preventDefault() {} });
  assert.match(page.node("#pricing-notice").textContent, /保存失败.*临时生效/);
  assert.equal(page.storage.has(costs.storageKey), false);
  assert.equal(page.warnings.length, 1);
});

test("refresh preserves unsaved prices and cross-tab updates recalculate without overwriting drafts", () => {
  const page = createPage();
  page.renderOverview();
  page.node("#pricing-input").value = "123";
  page.node("#pricing-form").listeners.input({ target: { id: "pricing-input" } });
  page.renderOverview();
  assert.equal(page.node("#pricing-input").value, "123");
  page.storage.set(costs.storageKey, costs.serializeConfigurations(new Map([["fixture", price]])));
  page.events.get("storage")({ key: costs.storageKey });
  assert.equal(page.node("#pricing-input").value, "123");
  assert.match(page.node("#stats").innerHTML, /2\.25/);
  page.node("#pricing-reset").listeners.click();
  assert.equal(page.state.prices.has("fixture"), false);
  assert.equal(page.node("#pricing-input").value, ".15".replace(/^\./, "0."));
});

test("usage details keep raw usage, sources, warnings and per-model cost visible", () => {
  const page = createPage();
  const item = round(1, "fixture", { input: count(10), output: count(1, "estimated"), cached_input: null, cache_write_input: null,
    estimate: { encoding: "o200k_base", proxy: true, messages: 0, tools: 0, roles: {} }, warnings: ["<script>unsafe</script>"] });
  page.state.detail = { round: item };
  const html = page.renderUsage({ usage: { prompt_tokens: 10, vendor_tokens: 99 } });
  assert.match(html, /日志上报/);
  assert.match(html, /本地估算|可见文本估算/);
  assert.match(html, /输入采用日志上报值/);
  assert.match(html, /vendor_tokens/);
  assert.match(html, /&lt;script&gt;unsafe&lt;\/script&gt;/);
  assert.doesNotMatch(html, /<script>/);
  assert.equal(page.tokenText(null), "未知");
  assert.equal(page.tokenText(count(0, "estimated")), "≈0");
});

test("tiny positive costs never format as a free zero charge", () => {
  const page = createPage();
  assert.match(page.money(.00000015, "USD"), /^</);
  assert.doesNotMatch(page.money(0, "USD"), /^</);
  assert.match(page.money(2.25, "CNY"), /2\.25/);
});

test("RT distinguishes unknown, zero, fractional milliseconds and seconds", () => {
  const page = createPage();
  for (const [value, expected] of [
    [null, "未记录"], [undefined, "未记录"], [0, "0 ms"], [.000001, "<0.001 ms"],
    [.125, "0.125 ms"], [999.125, "999.125 ms"], [1000, "1 s"], [1234.56789, "1.235 s"], [60000, "60 s"],
  ]) assert.equal(page.rtText(value), expected);
});

test("the sequence shows RT and request start without changing ID order or filters", () => {
  const page = createPage();
  const timed = {
    ...round(1), request_time: "2026-11-02T07:00:00.123456789Z",
    response_time: "2026-11-02T07:00:01.358024679Z", timestamp: "2026-11-02T07:00:02Z", rt_ms: 1234.56789,
  };
  page.state.overview.rounds = [timed, { ...round(2), rt_ms: 0 }, { ...round(3), rt_ms: null }];
  Object.assign(page.state, { roundQuery: "active", roundMatches: new Set([1, 2, 3]) });
  page.renderRoundList();
  const html = page.node("#round-list").innerHTML;
  assert.ok(html.indexOf('data-round="3"') < html.indexOf('data-round="2"'));
  assert.ok(html.indexOf('data-round="2"') < html.indexOf('data-round="1"'));
  const first = html.split('data-round="1"')[1].split("</button>")[0];
  assert.match(first, /RT 1\.235 s/);
  assert.ok(first.includes(page.time(timed.request_time, true)));
  assert.ok(!first.includes(page.time(timed.timestamp, true)));
  assert.match(html.split('data-round="2"')[1].split("</button>")[0], /RT 0 ms/);
  assert.match(html.split('data-round="3"')[1].split("</button>")[0], /RT 未记录/);
  assert.equal(page.state.roundQuery, "active");
});

test("call details preserve precise timing, nullable fields and current source descriptions", () => {
  const page = createPage();
  const timed = {
    ...round(1), request_time: "2026-11-02T07:00:00.123456789Z",
    response_time: "2026-11-02T07:00:01.358024679Z", rt_ms: 1234.56789,
  };
  page.state.detail = {
    round: timed, source: { storage: "sqlite-json", database: "/logs/session/model_logs.db" },
    request: '{"model":"fixture","messages":[]}', response: '{"choices":[]}',
    choices: [], executions: [], messages: [],
  };
  page.renderRoundHeader(timed);
  assert.doesNotMatch(page.node("#round-header").innerHTML, /RT 1\.235 s/);
  const html = page.renderCallOverview();
  for (const value of ["请求时间与 RT", timed.request_time, timed.response_time, "1234.56789", "model_logs.db"]) {
    assert.ok(html.includes(value), `missing timing or source: ${value}`);
  }
  assert.match(html, /不等于首 token 延迟/);
  assert.doesNotMatch(html, /耗时、HTTP/);
  Object.assign(timed, { request_time: "", response_time: null, rt_ms: null });
  const missing = page.renderCallOverview();
  assert.match(missing, /data-field="rt_ms"/);
  assert.match(missing, /空字符串/);
  assert.match(missing, /null/);
  page.renderOverview();
  const notes = page.node("#source-notes").innerHTML;
  assert.match(notes, /model_logs\.db、context\.db 与 memory\.db/);
  assert.doesNotMatch(notes, /context\.sqlite/);
});

test("empty, history and memory views consistently name the current database paths", () => {
  assert.doesNotMatch(app, /context\.sqlite|model\/model_logs\.db/);
  assert.match(app, /请选择包含 model_logs\.db 的会话目录/);
  const page = createPage();
  assert.match(page.renderHistory(), /未读取到有效 context\.db/);
  assert.match(page.renderMemory(), /这是 memory\.db/);
  Object.assign(page.state.overview.history, { available: true, active: 1, removed: 2 });
  page.state.historyPage = { entries: [], total: 0, offset: 0, limit: 100 };
  assert.match(page.renderHistory(), /这是 context\.db/);
  assert.doesNotMatch(page.renderMemory(), /上下文持久化标记|history-table/);
});

test("the sequence shows input context volume separately from output and cost", () => {
  const page = createPage();
  page.state.overview.rounds = [round(1, "fixture", {
    input: count(1000000, "estimated"), output: count(20),
    cached_input: null, cache_write_input: null,
  })];
  page.renderRoundList();
  const html = page.node("#round-list").innerHTML;
  const input = html.split('<span class="sequence-context">')[1].split('<span class="sequence-tools">')[0];
  const output = html.split('<span class="sequence-usage">')[1].split('<span class="sequence-status">')[0];
  assert.match(input, /入 ≈1,000,000/);
  assert.match(input, /token/);
  assert.match(input, /估算 · 1 条消息/);
  assert.match(input, /20 字符/);
  assert.match(output, /出 20/);
  assert.match(output, /上报/);
  assert.match(output, /sequence-cost/);
  assert.doesNotMatch(output, /1,000,000|入 /);
  for (const [value, expected] of [
    [count(1), "上报"], [count(1, "reported", true), "部分上报"],
    [count(1, "estimated"), "估算"], [count(1, "estimated", true), "部分估算"], [null, "未知"],
  ]) assert.equal(page.tokenSource(value), expected);
});

test("sequence order switches without mutating chronology, matches, or chart metric", () => {
  const page = createPage();
  const rounds = [round(1), round(7), round(10)];
  page.state.overview.rounds = rounds;
  Object.assign(page.state, { roundQuery: "active", roundMatches: new Set([1, 10]), metric: "tokens" });
  page.renderRoundList();
  const ids = () => [...page.node("#round-list").innerHTML.matchAll(/data-round="(\d+)"/g)].map((m) => Number(m[1]));
  assert.deepEqual(ids(), [10, 1]);
  page.node("#sequence-body").scrollTop = 500;
  page.node("#round-order").listeners.change({ target: { value: "asc" } });
  assert.deepEqual(ids(), [1, 10]);
  assert.equal(page.node("#sequence-body").scrollTop, 0);
  assert.equal(page.node(".sequence-panel").scrollOptions, undefined);
  page.renderOverview();
  assert.deepEqual(ids(), [1, 10]);
  assert.deepEqual(rounds.map((r) => r.id), [1, 7, 10]);
  assert.equal(page.state.metric, "tokens");
  assert.equal(page.state.roundQuery, "active");
  assert.match(page.node("#sequence-order-note").textContent, /正序/);
});

function wheel(page, panel = "sequence", overrides = {}) {
  const event = {
    target: { closest: () => ({ id: panel === "sequence" ? "" : "request-inspector" }) },
    cancelable: true, deltaX: 0, deltaY: 100, deltaMode: 0,
    preventDefault() { this.defaultPrevented = true; },
    ...overrides,
  };
  page.node("#request-workspace").listeners.wheel(event);
  return event;
}

test("wheel gestures scroll the page first without also moving either panel", () => {
  const page = createPage();
  const workspace = page.node("#request-workspace");
  workspace.top = 200;
  workspace.clientHeight = 900;
  page.node("#sequence-body").scrollTop = 300;
  page.node("#inspector-body").scrollTop = 400;
  assert.equal(workspace.attributes.wheelOptions.passive, false);
  assert.equal(wheel(page).defaultPrevented, true);
  wheel(page, "detail", { deltaY: 500 });
  wheel(page, "sequence", { deltaY: -120 });
  wheel(page, "detail", { deltaY: 2, deltaMode: 1 });
  workspace.top = 1800;
  wheel(page, "sequence", { deltaY: 1, deltaMode: 2 });
  assert.deepEqual(page.scrolls.map(s => s.top), [100, 200, -120, 44.8, 900]);
  assert.ok(page.scrolls.every(s => s.behavior === "instant"));
  assert.equal(page.node("#sequence-body").scrollTop, 300);
  assert.equal(page.node("#inspector-body").scrollTop, 400);
});

test("pinned workspace wheels stay in their own panel including at scroll boundaries", () => {
  const page = createPage();
  page.node("#request-workspace").top = .5;
  for (const id of ["#sequence-body", "#inspector-body"]) {
    const body = page.node(id);
    let position = 0;
    body.clientHeight = 600;
    Object.defineProperty(body, "scrollTop", {
      get: () => position,
      set: value => { position = Math.max(0, Math.min(1200, value)); },
    });
  }
  assert.equal(wheel(page).defaultPrevented, true);
  assert.equal(page.node("#sequence-body").scrollTop, 100);
  assert.equal(page.node("#inspector-body").scrollTop, 0);
  wheel(page, "detail", { deltaY: 1, deltaMode: 2 });
  assert.equal(page.node("#inspector-body").scrollTop, 600);
  for (const panel of ["sequence", "detail"]) {
    assert.equal(wheel(page, panel, { deltaY: 5000 }).defaultPrevented, true);
    assert.equal(wheel(page, panel).defaultPrevented, true);
    assert.equal(wheel(page, panel, { deltaY: -5000 }).defaultPrevented, true);
    assert.equal(wheel(page, panel, { deltaY: -100 }).defaultPrevented, true);
  }
  assert.equal(page.node("#sequence-body").scrollTop, 0);
  assert.equal(page.node("#inspector-body").scrollTop, 0);
  assert.equal(page.scrolls.length, 0);
});

test("workspace wheel routing preserves zoom, horizontal and already handled gestures", () => {
  const page = createPage();
  for (const overrides of [
    { ctrlKey: true }, { shiftKey: true }, { deltaX: 200 }, { deltaY: 0 },
    { cancelable: false }, { defaultPrevented: true },
    { target: { closest: () => null } },
  ]) {
    const event = wheel(page, "sequence", overrides);
    assert.equal(!!event.defaultPrevented, !!overrides.defaultPrevented);
  }
  assert.equal(page.scrolls.length, 0);
  assert.equal(page.node("#sequence-body").scrollTop, 0);
  page.node("#return-to-timeline").listeners.click();
  assert.equal(page.node("#timeline").scrollOptions.block, "start");
  assert.equal(page.node("#timeline > summary").focusOptions.preventScroll, true);
});

test("the sidebar describes a shared model once and keeps selected requests linked to inline details", () => {
  const page = createPage();
  page.state.overview.rounds = [round(1, "shared"), round(2, "shared")];
  page.state.round = 2;
  page.renderRoundList();
  assert.equal(page.node("#sequence-model").textContent, "shared");
  assert.match(page.node("#round-list").innerHTML, /aria-controls="request-inspector" aria-current="true"/);
  assert.doesNotMatch(page.node("#round-list").innerHTML, /aria-haspopup="dialog"/);
  page.state.overview.rounds.push(round(3, "other"));
  page.renderRoundList();
  assert.equal(page.node("#sequence-model").textContent, "2 个模型");
  assert.doesNotMatch(app, /modalOpen|request-dialog/);
});

test("loading a session selects latest inline, while refresh preserves a selected round and tab", async () => {
  const rounds = [round(1), round(7)];
  let overview;
  const page = createPage({ response: (path) => {
    if (path === "./api/sessions/fixture/rounds") return overview;
    const selected = rounds.find((r) => path.endsWith(`/${r.id}`));
    assert.ok(selected, `unexpected API ${path}`);
    return {
      round: selected, request: '{"messages":[]}', response: '{"choices":[]}',
      messages: [], choices: [], executions: [], responses: [], source: {},
    };
  } });
  overview = { ...page.state.overview, rounds };
  await page.loadSession("fixture");
  assert.equal(page.state.round, 7);
  assert.equal(page.state.detail.round.id, 7);
  assert.equal(page.state.detailOpen, true);
  assert.match(page.node("#detail").innerHTML, /请求时间与 RT/);
  page.node("#inspector-body").scrollTop = 420;
  page.node("#sequence-body").scrollTop = 260;
  await page.loadSession("fixture");
  assert.equal(page.node("#inspector-body").scrollTop, 420);
  assert.equal(page.node("#sequence-body").scrollTop, 260);
  await page.openRound(1, "raw");
  assert.equal(page.node("#inspector-body").scrollTop, 0);
  assert.equal(page.state.detail.round.id, 1);
  assert.match(page.node("#detail").innerHTML, /REQUEST \/ 完整请求/);
  page.node("#inspector-body").scrollTop = 333;
  await page.loadSession("fixture");
  assert.equal(page.state.round, 1);
  assert.equal(page.state.tab, "raw");
  assert.equal(page.state.detail.round.id, 1);
  assert.equal(page.node("#inspector-body").scrollTop, 333);
  page.selectTab("request");
  assert.equal(page.node("#inspector-body").scrollTop, 0);
  page.node("#inspector-body").scrollTop = 222;
  await page.openRound(7, "request");
  assert.equal(page.node("#inspector-body").scrollTop, 0);
});

test("detail panels own their data without repeating previews, parameters, usage or persisted context", () => {
  const page = createPage();
  page.state.detail = {
    round: round(), source: { database: "/logs/model_logs.db" },
    request: '{"messages":[],"vendor":false}', response: '{"choices":[],"metadata":null,"usage":{"prompt_tokens":10,"vendor_tokens":3}}',
    messages: [], choices: [], executions: [],
  };
  const html = page.renderCallOverview();
  assert.match(html, /请求时间与 RT/);
  assert.match(html, /数据来源与日志大小/);
  assert.doesNotMatch(html, /最近用户输入|原始 Usage|data-field="vendor"|data-field="metadata"|预计费用/);
  const request = page.renderRequest();
  assert.match(request, /data-field="vendor"/);
  assert.match(request, /输入角色分布/);
  assert.doesNotMatch(request, /输入 token|预计费用|RT/);
  const response = page.renderResponse();
  assert.match(response, /data-field="metadata"/);
  assert.doesNotMatch(response, /Token 开销|原始 Usage|vendor_tokens/);
  Object.assign(page.state, { detailOpen: true, tab: "usage" });
  page.renderDetail();
  assert.match(page.node("#detail").innerHTML, /Token 开销与预计费用/);
  assert.match(page.node("#detail").innerHTML, /vendor_tokens/);
  assert.equal(page.node("#expand-all").hidden, true);
  assert.equal(page.node(".message-role-control").hidden, true);
  page.state.tab = "raw";
  page.renderDetail();
  assert.equal(page.node(".detail-toolbar").hidden, true);
  assert.match(page.node("#detail").innerHTML, /REQUEST \/ 完整请求/);
});

test("returning from session memory loads the selected request even when its detail was not loaded", async () => {
  let requests = 0;
  const page = createPage({ response: () => {
    requests++;
    return { round: round(), messages: [], choices: [], executions: [], request: "{}", response: "{}" };
  } });
  page.state.session = "fixture";
  page.state.round = 1;
  await page.openRound(1, "memory");
  assert.equal(requests, 0);
  assert.equal(page.state.detail, null);
  assert.equal(page.node(".tabs").hidden, true);
  page.node("#return-to-request").listeners.click();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(requests, 1);
  assert.equal(page.state.detail.round.id, 1);
  assert.equal(page.state.tab, "overview");
  assert.equal(page.node(".tabs").hidden, false);
  assert.equal(page.node("#dialog-title").textContent, "请求详情");
  assert.deepEqual(page.errors, []);
});

test("context summaries show the full session range and peak, not a selected or filtered request", () => {
  const page = createPage();
  page.state.overview.rounds = [
    round(1, "fixture", { input: count(100) }),
    round(7, "fixture", { input: count(400) }),
    round(10, "fixture", { input: count(50, "estimated") }),
  ];
  Object.assign(page.state, { round: 1, roundQuery: "active", roundMatches: new Set([1]) });
  page.renderContextVolume();
  const html = page.node("#context-volume").innerHTML;
  assert.match(html, /全会话请求范围/);
  assert.match(html, /<strong>3 <small/);
  assert.match(html, /#1 → #10/);
  assert.match(html, /全会话已知输入峰值 · #7/);
  assert.match(html, /<strong>400 /);
  assert.doesNotMatch(html, /550|最近请求输入上下文/);
  assert.equal(page.state.roundQuery, "active");
});

test("usage fields support search and preserve unknown vendor values without repeating them in responses", () => {
  const page = createPage();
  page.state.detail = {
    round: round(), choices: [],
    response: '{"metadata":{"enabled":false},"choices":[],"usage":{"prompt_tokens":0,"vendor_extra":null}}',
  };
  page.state.messageQuery = "vendor";
  const html = page.renderUsage(JSON.parse(page.state.detail.response));
  assert.match(html, /data-field="vendor_extra"/);
  assert.match(html, /null/);
  assert.doesNotMatch(html, /data-field="prompt_tokens"/);
  page.state.messageQuery = "enabled";
  const response = page.renderResponse();
  assert.match(response, /data-field="enabled"/);
  assert.match(response, /false/);
  assert.doesNotMatch(response, /vendor_extra|prompt_tokens/);
});

test("a missing context comparison never substitutes a duplicate request message list", () => {
  const page = createPage();
  page.state.round = 1;
  page.state.overview.rounds = [round()];
  page.state.detail = {
    round: round(), change: null, messages: [{ role: "user", content: "body-only-in-request" }],
  };
  const html = page.renderDiff();
  assert.match(html, /没有上一轮可供比较/);
  assert.doesNotMatch(html, /body-only-in-request|class="message /);
});

test("global context coverage distinguishes unknown values from a real zero peak", () => {
  const page = createPage();
  page.state.overview.rounds = [
    round(1, "fixture", { input: count(100) }),
    round(2, "fixture", { input: null }),
  ];
  page.renderContextVolume();
  const html = page.node("#context-volume").innerHTML;
  assert.match(html, /#1 → #2/);
  assert.match(html, /1 \/ 2 轮有可用输入 token/);
  assert.match(html, /全会话已知输入峰值 · #1/);
  assert.match(html, /<strong>100 /);
  page.state.overview.rounds = [round(1, "fixture", { input: null })];
  page.renderContextVolume();
  assert.match(page.node("#context-volume").innerHTML, /<strong>未知 /);
  assert.match(page.node("#context-volume").innerHTML, /0 \/ 1 轮有可用输入 token/);
  page.state.overview.rounds = [round(1, "fixture", { input: count(0) })];
  page.renderContextVolume();
  assert.equal([...page.node("#context-volume").innerHTML.matchAll(/<strong>0 /g)].length, 1);
});

test("input token charts use per-request values and expose source in captions and readouts", () => {
  const page = createPage();
  page.state.overview.rounds = [
    { ...round(1, "fixture", { input: count(100, "estimated") }), message_count: 50, context_chars: 9999 },
    { ...round(2, "fixture", { input: count(300) }), message_count: 1, context_chars: 2 },
  ];
  Object.assign(page.state, { round: 2, metric: "tokens" });
  page.renderChart();
  assert.match(page.node("#context-chart").innerHTML, /class="chart-selected" cx="970" cy="18"/);
  assert.match(page.node("#chart-caption").textContent, /单轮输入 token.*非累计开销.*1 轮估算/);
  assert.match(page.node("#context-chart").attributes["aria-label"], /输入 token.*上报、估算和未知/);
  page.setChartReadout(page.state.overview.rounds[0]);
  assert.match(page.node("#chart-readout").textContent, /输入 ≈100 token（估算）/);
  page.state.metric = "messages";
  page.renderChart();
  assert.match(page.node("#context-chart").innerHTML, /class="chart-selected" cx="970" cy="137\.56"/);
  page.state.metric = "chars";
  page.renderChart();
  assert.match(page.node("#context-chart").attributes["aria-label"], /JSON 字符/);
  assert.doesNotMatch(page.node("#chart-caption").textContent, /非累计开销/);
});

test("unknown token samples break paths while real zero, isolated samples and trim evidence remain", () => {
  const page = createPage();
  page.state.overview.rounds = [
    round(1, "fixture", { input: count(10) }),
    { ...round(2, "fixture", { input: null }), change: { removed: 4 }, compaction_requested: true, compaction_tools: ["context.maintain"] },
    round(3, "fixture", { input: count(25, "estimated", true) }),
    round(4, "fixture", { input: count(0) }),
    round(5, "fixture", { input: null }),
  ];
  Object.assign(page.state, { round: 5, metric: "tokens" });
  page.renderChart();
  const chart = page.node("#context-chart").innerHTML;
  assert.equal([...chart.matchAll(/class="chart-line"/g)].length, 2);
  assert.equal([...chart.matchAll(/class="chart-label chart-unknown/g)].length, 2);
  assert.match(chart, /class="chart-single" data-chart-round="1"/);
  assert.match(chart, /points="509,18 739\.5,140"/);
  assert.match(chart, /class="chart-trim-line"/);
  assert.match(chart, /输入|未知/);
  assert.match(chart, /context\.maintain/);
  assert.doesNotMatch(chart, /class="chart-selected"|NaN|undefined|278\.5,140/);
  page.setChartReadout(page.state.overview.rounds[2]);
  assert.match(page.node("#chart-readout").textContent, /部分 ≈25 token（部分估算）/);
  page.setChartReadout(page.state.overview.rounds[1]);
  assert.match(page.node("#chart-readout").textContent, /未知.*移除 4 条/);
});

test("all-unknown and empty token charts do not invent zero-valued data", () => {
  const page = createPage();
  page.state.overview.rounds = [round(1, "fixture", { input: null }), round(2, "fixture", { input: null })];
  Object.assign(page.state, { round: 2, metric: "tokens" });
  page.renderChart();
  let chart = page.node("#context-chart").innerHTML;
  assert.match(chart, /暂无可用输入 token/);
  assert.doesNotMatch(chart, /class="chart-line"|class="chart-selected"|class="chart-single"|NaN/);
  assert.match(page.node("#chart-caption").textContent, /2 轮未知/);
  page.state.overview.rounds = [];
  page.renderChart();
  chart = page.node("#context-chart").innerHTML;
  assert.match(chart, /无请求/);
  assert.match(page.node("#context-volume").innerHTML, /暂无请求/);
  assert.doesNotMatch(chart, /class="chart-line"|NaN|undefined/);
  assert.doesNotMatch(page.node("#context-volume").innerHTML, /<strong>0 /);
});

test("the chart metric survives recalculation and mouseleave restores the global summary", () => {
  const page = createPage();
  page.state.overview.rounds = [round(1), round(2)];
  page.node("#chart-metrics").listeners.click({ target: { closest: () => ({ dataset: { metric: "tokens" } }) } });
  assert.equal(page.state.metric, "tokens");
  page.renderOverview();
  assert.equal(page.state.metric, "tokens");
  page.setChartReadout(page.state.overview.rounds[0]);
  assert.match(page.node("#chart-readout").textContent, /^#1 · 输入/);
  page.node("#context-chart").listeners.mouseleave();
  assert.match(page.node("#chart-readout").textContent, /^全会话 · #1 → #2 · 2 次请求/);
});

test("changing selection and list search never changes global chart data, coverage or trim totals", () => {
  const page = createPage();
  page.state.overview.rounds = [
    round(1),
    { ...round(7), change: { removed: 5 } },
    { ...round(10), change: { removed: 8 } },
  ];
  Object.assign(page.state, { round: 1, metric: "tokens" });
  page.renderChart();
  const lines = page.node("#context-chart").innerHTML.match(/<polyline[^>]+>/g);
  const volume = page.node("#context-volume").innerHTML;
  const summary = page.node("#chart-readout").textContent;
  assert.match(summary, /#1 → #10 · 3 次请求 · 2 次裁剪 · 移除 13 条消息/);
  Object.assign(page.state, { round: 7, roundQuery: "active", roundMatches: new Set([7]) });
  page.renderChart();
  assert.deepEqual(page.node("#context-chart").innerHTML.match(/<polyline[^>]+>/g), lines);
  assert.equal(page.node("#context-volume").innerHTML, volume);
  assert.equal(page.node("#chart-readout").textContent, summary);
});
