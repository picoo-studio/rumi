"use strict";

const $ = (selector) => document.querySelector(selector);
const fmt = (value) => new Intl.NumberFormat("zh-CN").format(value);
const esc = (value) => String(value ?? "").replace(/[&<>"']/g, (char) => ({
  "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
}[char]));
const initial = new URLSearchParams(location.search);
const tabs = ["overview", "request", "response", "tools", "diff", "usage", "history", "raw"];
const views = [...tabs, "memory"];
const messageRoles = ["developer", "system", "user", "assistant", "tool"];
const state = {
  sessions: [], overview: null, detail: null,
  session: initial.get("session") || "",
  round: Number(initial.get("round")) || null,
  tab: views.includes(initial.get("tab")) ? initial.get("tab") : "overview",
  detailOpen: false,
  roundOrder: "desc", roundQuery: "", messageQuery: "", messageRole: "all", metric: "messages",
  roundMatches: null, roundSearchError: "", roundSearchVersion: 0,
  sessionVersion: 0, detailVersion: 0, refreshPromise: null,
  historyPage: null, historyLoading: false, historyError: "", historyOffset: 0,
  historyFilter: "all", historyVersion: 0,
  prices: new Map(), pricingModel: "", pricingDirty: false, pricingNotice: "", pricingStorageError: "",
};
let detailController;
let historyController;
let historySearchTimer;
let roundSearchController;
let roundSearchTimer;
let toastTimer;
let fieldNodeID = 0;
const fieldNodes = new Map();
const labels = {
  temperature: "温度", top_p: "采样概率", max_tokens: "最大 token",
  max_completion_tokens: "最大输出 token", tool_choice: "工具选择", parallel_tool_calls: "并行工具调用",
  response_format: "输出格式", stream: "流式开关", stream_options: "流式选项",
  stop: "停止条件", seed: "随机种子", n: "候选数量", user: "用户标识",
  prompt_tokens: "输入 token", completion_tokens: "输出 token", total_tokens: "总 token",
  prompt_tokens_details: "输入明细", completion_tokens_details: "输出明细",
  cached_tokens: "缓存命中", cache_write_tokens: "缓存写入", reasoning_tokens: "推理 token",
  audio_tokens: "音频 token", image_tokens: "图片 token", text_tokens: "文本 token",
  reasoning_content: "推理内容", reasoning: "推理字段", refusal: "拒绝信息",
  annotations: "注释 / 引用", audio: "音频信息", logprobs: "token 概率",
  system_fingerprint: "系统指纹", service_tier: "服务等级", metadata: "元数据",
  moderation: "内容审核", created: "模型创建时间（Unix 秒）", id: "标识",
  encoding: "本地 BPE 编码", proxy: "代理编码（非该模型原生分词器）",
  messages: "消息内容与角色 token", tools: "工具定义 JSON token", framing: "估算的消息封装 token",
  roles: "输入角色 token（不含封装）", input_cost: "输入费用", output_cost: "输出费用",
  currency: "币种", cached_input_tokens: "已上报缓存命中输入", cache_write_input_tokens: "已上报缓存写入输入",
  reasoning_tokens_in_output: "已包含在输出内的推理 token",
  request_time: "请求开始时间", response_time: "流式读取结束时间", rt_ms: "RT（毫秒）",
};

function pretty(raw) {
  try {
    return JSON.stringify(JSON.parse(raw), null, 2);
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    return raw;
  }
}

function payload(raw) {
  try {
    return JSON.parse(raw);
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    return null;
  }
}

function record(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function omit(value, names) {
  return record(value) ? Object.fromEntries(Object.entries(value).filter(([key]) => !names.includes(key))) : {};
}

function searchWords(query) {
  return query.toLowerCase().split(/\p{White_Space}+/u).filter(Boolean);
}

function fuzzyMatches(value, words) {
  const text = String(value).toLowerCase();
  return words.every((word) => {
    let offset = 0;
    for (const character of word) {
      const index = text.indexOf(character, offset);
      if (index < 0) return false;
      offset = index + character.length;
    }
    return true;
  });
}

function matches(value, key = "") {
  return fuzzyMatches(`${key} ${JSON.stringify(value)}`, searchWords(state.messageQuery));
}

function fieldChildren(value, depth, all) {
  return Object.entries(value).map(([key, child]) => field(key, child, depth, all)).join("");
}

function field(key, value, depth = 0, all = false) {
  if (!all && !matches(value, `${key} ${labels[key] || ""}`)) return "";
  const words = searchWords(state.messageQuery);
  const keyMatch = words.length > 0 && fuzzyMatches(`${key} ${labels[key] || ""}`, words);
  const title = `${esc(labels[key] || key)}${labels[key] ? `<code>${esc(key)}</code>` : ""}`;
  const type = value === null ? "null" : Array.isArray(value) ? "array" : typeof value;
  if (type !== "object" && type !== "array") {
    const text = value === "" ? "（空字符串）" : value === null ? "null" : String(value);
    return `<div class="field-leaf" data-field="${esc(key)}"><div class="field-label">${title}<span class="field-type">${type}</span></div><pre class="field-value field-${type}">${esc(text)}</pre></div>`;
  }
  const count = Object.keys(value).length;
  const id = ++fieldNodeID;
  const includeAll = all || Boolean(keyMatch);
  const opened = count > 0 && (depth > 0 || words.length > 0);
  let children = opened ? fieldChildren(value, depth - 1, includeAll) : "";
  if (opened && !children && words.length > 0) children = fieldChildren(value, depth - 1, true);
  fieldNodes.set(String(id), { value, all: includeAll });
  return `<details class="json-node" data-field="${esc(key)}" data-node="${id}" data-loaded="${opened}" ${opened ? "open" : ""}>
    <summary><span class="field-label">${title}</span><span class="field-type">${type} · ${count} 项</span></summary>
    <div class="json-children">${children}</div>
  </details>`;
}

function fields(value, depth = 0) {
  const html = fieldChildren(record(value) || Array.isArray(value) ? value : {}, depth, false);
  return html || `<p class="help">${state.messageQuery ? "没有匹配的字段。" : "日志未记录这部分字段；不填充 SDK 或服务端默认值。"}</p>`;
}

function dataSection(title, value, depth = 0) {
  return `<section class="detail-section"><h3>${esc(title)}</h3><div class="field-list">${fields(value, depth)}</div></section>`;
}

function priceForRound(round) {
  return state.prices.get(round.model) || TokenCosts.defaultPrice(round.model || "");
}

function tokenText(count) {
  if (!count) return "未知";
  return `${count.partial ? "部分 ≈" : count.source === "estimated" ? "≈" : ""}${fmt(count.value)}`;
}

function tokenSource(count) {
  if (!count) return "未知";
  return `${count.partial ? "部分" : ""}${count.source === "reported" ? "上报" : "估算"}`;
}

function money(amount, currency) {
  const format = new Intl.NumberFormat("zh-CN", { style: "currency", currency, minimumFractionDigits: 2, maximumFractionDigits: 6 });
  return amount > 0 && amount < .000001 ? `<${format.format(.000001)}` : format.format(amount);
}

function costText(cost) {
  return cost.amount === null ? "无法计价" : `${cost.partial ? "部分 " : ""}≈${money(cost.amount, cost.currency)}`;
}

function storageFailure(error) {
  return error?.name === "SecurityError" || error?.name === "QuotaExceededError";
}

function loadPricing() {
  try {
    state.prices = TokenCosts.parseConfigurations(localStorage.getItem(TokenCosts.storageKey));
    state.pricingStorageError = "";
  } catch (error) {
    if (!storageFailure(error) && !(error instanceof SyntaxError) && !(error instanceof TypeError)) throw error;
    console.warn("无法读取 token 单价配置。", error);
    state.prices = new Map();
    state.pricingStorageError = `单价配置读取失败：${error.message}。当前使用默认参考配置，未覆盖原存储。`;
  }
}

function savePricingStorage() {
  try {
    localStorage.setItem(TokenCosts.storageKey, TokenCosts.serializeConfigurations(state.prices));
    state.pricingStorageError = "";
    state.pricingNotice = "已保存到本机浏览器，并重新计算全部轮次。";
  } catch (error) {
    if (!storageFailure(error)) throw error;
    console.warn("无法保存 token 单价配置。", error);
    state.pricingStorageError = `单价保存失败：${error.message}。仅本页面临时生效，重载后会丢失。`;
    state.pricingNotice = "";
  }
}

function renderPricingSource(price) {
  const preset = TokenCosts.presets.find((entry) => entry.id === price.preset);
  $("#pricing-source").innerHTML = preset
    ? `${price.reference ? "参考模板，不代表当前模型报价。 " : ""}<a href="${esc(preset.source)}" target="_blank" rel="noreferrer">默认价格来源 ↗</a> · 核对日期 ${TokenCosts.checkedAt} · ${esc(preset.note)}`
    : "自定义单价；请确认币种、供应商计费规则及参考价标记。缓存读写单价留空时按普通输入价，不假设折扣。";
}

function renderPricingControls() {
  const models = [...new Set(state.overview.rounds.map((round) => round.model || ""))];
  if (!models.includes(state.pricingModel)) state.pricingModel = models[0] ?? "";
  $("#pricing-model").innerHTML = models.map((model) => `<option value="${esc(model)}">${esc(model || "模型未记录")}</option>`).join("");
  $("#pricing-model").value = state.pricingModel;
  $("#pricing-preset").innerHTML = TokenCosts.presets.map((preset) => `<option value="${esc(preset.id)}">${esc(preset.label)}</option>`).join("") + '<option value="custom">自定义单价</option>';
  const price = state.prices.get(state.pricingModel) || TokenCosts.defaultPrice(state.pricingModel);
  $("#pricing-preset").value = price.preset;
  $("#pricing-currency").value = price.currency;
  for (const key of ["input", "cached", "write", "output"]) $("#pricing-" + key).value = price[key] ?? "";
  $("#pricing-reference").checked = price.reference;
  $("#pricing-form").querySelectorAll("input, select, button").forEach((node) => { node.disabled = !models.length; });
  renderPricingSource(price);
}

function refreshPricingViews() {
  if (state.overview) renderOverview();
  if (state.detailOpen) renderDetail();
}

function readPricingForm() {
  const number = (key, optional = false) => {
    const text = $("#pricing-" + key).value.trim();
    if (!text && optional) return null;
    if (!text) throw new TypeError("输入和输出单价不可留空；真实免费时请明确填写 0。");
    return Number(text);
  };
  return TokenCosts.validatePrice({
    preset: $("#pricing-preset").value, currency: $("#pricing-currency").value,
    input: number("input"), cached: number("cached", true), write: number("write", true), output: number("output"),
    reference: $("#pricing-reference").checked,
  });
}

function embedded(value, title) {
  const decoded = typeof value === "string" ? payload(value) : value;
  if (decoded !== null && typeof decoded === "object") {
    return `<div class="embedded-json">${field(title, decoded, 1, true)}</div><details class="raw-message"><summary>原始文本</summary><pre>${esc(typeof value === "string" ? value : JSON.stringify(value))}</pre></details>`;
  }
  return `<pre>${esc(typeof value === "string" ? value : JSON.stringify(value))}</pre>`;
}

document.addEventListener("toggle", (event) => {
  const node = event.target;
  if (!node.matches("details.json-node") || !node.open || node.dataset.loaded === "true") return;
  const entry = fieldNodes.get(node.dataset.node);
  if (!entry) return;
  node.dataset.loaded = "true";
  node.querySelector(":scope > .json-children").innerHTML = fieldChildren(entry.value, 0, entry.all);
}, true);

function time(value, full = false) {
  if (!value) return "时间未记录";
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return full ? date.toLocaleString("zh-CN", { hour12: false }) : date.toLocaleTimeString("zh-CN", { hour12: false });
}

function rtText(value) {
  if (value == null) return "未记录";
  if (value > 0 && value < .001) return "<0.001 ms";
  return value >= 1000 ? `${fmt(value / 1000)} s` : `${fmt(value)} ms`;
}

function fail(error) {
  if (error.name === "AbortError") return;
  console.error(error);
  $("#error-text").textContent = error.message;
  $("#error").hidden = false;
  $("#dialog-error-text").textContent = error.message;
  $("#dialog-error").hidden = false;
  for (const kind of ["statistics", "settings"]) {
    $(`#session-${kind}-error-text`).textContent = error.message;
    $(`#session-${kind}-error`).hidden = false;
  }
  $("#status").textContent = "读取失败；已显示的数据可能不是最新状态。";
  $("#status").hidden = false;
}

function setSessionDialogsAvailable(available) {
  for (const kind of ["statistics", "settings"]) {
    $(`#open-session-${kind}`).disabled = !available;
    const dialog = $(`#session-${kind}`);
    if (!available && dialog.open) dialog.close();
  }
}

function run(action) {
  return Promise.resolve().then(action).catch(fail);
}

async function fetchJSON(path, signal) {
  const response = await fetch(path, { signal, cache: "no-store" });
  const data = await response.json();
  if (!response.ok) throw new Error(data.error || `HTTP ${response.status}`);
  return data;
}

function sessionURL(suffix = "") {
  return `./api/sessions/${encodeURIComponent(state.session)}/rounds${suffix}`;
}

function syncURL() {
  const params = new URLSearchParams();
  if (state.session) params.set("session", state.session);
  if (state.detailOpen) {
    if (state.round) params.set("round", String(state.round));
    params.set("tab", state.tab);
  }
  history.replaceState(null, "", `${location.pathname}${params.size ? `?${params}` : ""}`);
}

async function refresh() {
  if (state.refreshPromise) return state.refreshPromise;
  state.refreshPromise = (async () => {
    $("#refresh").disabled = true;
    $("#error").hidden = true;
    $("#dialog-error").hidden = true;
    $("#session-settings-error").hidden = true;
    $("#session-statistics-error").hidden = true;
    const catalog = await fetchJSON("./api/sessions");
    state.sessions = catalog.sessions;
    $("#session-select").innerHTML = catalog.sessions.map((session) =>
      `<option value="${esc(session.id)}">${esc(session.name)}${session.name === session.id ? "" : ` · ${esc(session.id)}`}</option>`).join("");
    $("#session-select").disabled = !catalog.sessions.length;
    if (!catalog.sessions.length) {
      resetRoundSearch();
      state.sessionVersion++;
      state.detailVersion++;
      detailController?.abort();
      historyController?.abort();
      state.historyVersion++;
      clearTimeout(historySearchTimer);
      state.session = "";
      state.round = null;
      state.detailOpen = false;
      state.overview = null;
      setSessionDialogsAvailable(false);
      state.detail = null;
      $("#detail").innerHTML = "";
      syncURL();
      $("#viewer").hidden = true;
      $("#empty").hidden = false;
      $("#empty").innerHTML = `<h2>还没有可读取的模型日志</h2><p>当前根目录：${esc(catalog.root)}</p><p>请选择包含 model_logs.db 的会话目录，或其上一级会话管理目录。</p>`;
      $("#status").textContent = "没有发现会话；刷新可重新扫描。";
      $("#status").hidden = false;
      $("#round-list").innerHTML = "";
      $("#round-count").textContent = "0";
      $("#session-path").textContent = catalog.root;
      return;
    }
    if (!catalog.sessions.some((session) => session.id === state.session)) {
      state.session = catalog.sessions[0].id;
      state.round = null;
    }
    $("#session-select").value = state.session;
    await loadSession(state.session);
  })();
  try {
    await state.refreshPromise;
  } finally {
    state.refreshPromise = null;
    $("#refresh").disabled = false;
  }
}

async function loadSession(id) {
  resetRoundSearch();
  clearTimeout(historySearchTimer);
  const changing = state.overview?.session.id !== id;
  const version = ++state.sessionVersion;
  state.detailVersion++;
  detailController?.abort();
  historyController?.abort();
  state.historyVersion++;
  state.historyPage = null;
  state.historyLoading = false;
  state.historyError = "";
  if (changing) state.historyOffset = 0;
  if (changing) {
    state.pricingDirty = false;
    state.pricingModel = "";
    state.pricingNotice = "";
  }
  state.session = id;
  if (changing) {
    state.overview = null;
    setSessionDialogsAvailable(false);
    $("#inspector-body").scrollTop = 0;
    $("#sequence-body").scrollTop = 0;
    state.detail = null;
    $("#viewer").hidden = true;
    $("#empty").hidden = true;
    $("#round-list").innerHTML = '<div class="loading">正在读取会话…</div>';
  }
  $("#status").textContent = "正在分析请求序列与上下文差异…";
  $("#status").hidden = false;
  const overview = await fetchJSON(sessionURL());
  if (version !== state.sessionVersion) return;
  state.overview = overview;
  state.detail = null;
  $("#session-path").textContent = overview.session.path;
  $("#session-path").title = overview.session.path;
  $("#viewer").hidden = false;
  $("#empty").hidden = true;
  if (!overview.rounds.some((round) => round.id === state.round)) {
    state.round = overview.rounds.at(-1)?.id ?? null;
  }
  renderOverview();
  setSessionStatus();
  syncURL();
  if (searchWords(state.roundQuery).length) await loadRoundSearch();
  if (version !== state.sessionVersion) return;
  await openRound(state.round);
}

function resetRoundSearch() {
  clearTimeout(roundSearchTimer);
  roundSearchController?.abort();
  state.roundSearchVersion++;
  state.roundMatches = null;
  state.roundSearchError = "";
}

async function loadRoundSearch() {
  resetRoundSearch();
  if (!state.overview || !searchWords(state.roundQuery).length) {
    renderRoundList();
    return;
  }
  const version = state.roundSearchVersion;
  const session = state.session;
  roundSearchController = new AbortController();
  renderRoundList();
  try {
    const query = new URLSearchParams({ q: state.roundQuery });
    const data = await fetchJSON(sessionURL(`/search?${query}`), roundSearchController.signal);
    if (version !== state.roundSearchVersion || session !== state.session) return;
    if (!Array.isArray(data.ids) || data.ids.some((id) => !Number.isSafeInteger(id) || id < 1)) {
      throw new Error("搜索接口未返回有效请求 ID 数组。");
    }
    state.roundMatches = new Set(data.ids);
  } catch (error) {
    if (error.name === "AbortError" || version !== state.roundSearchVersion || session !== state.session) return;
    state.roundSearchError = error.message;
    throw error;
  } finally {
    if (version === state.roundSearchVersion && session === state.session) renderRoundList();
  }
}

function setSessionStatus() {
  const { session, stats, updated_at } = state.overview;
  $("#session-summary").textContent = `${session.name} / ${state.session} · ${fmt(stats.rounds)} 次请求 · 读取于 ${time(updated_at, true)}${stats.errored_rounds ? " · 存在异常日志，见轮次标记" : ""}`;
  if ($("#error").hidden) {
    $("#status").textContent = "";
    $("#status").hidden = true;
  }
}

function renderOverview() {
  setSessionDialogsAvailable(true);
  const { stats, warnings } = state.overview;
  const accounting = TokenCosts.summarize(state.overview.rounds, state.prices);
  const tokenStat = (side, title) => {
    const counts = accounting[side], total = counts.reported + counts.estimated;
    const available = state.overview.rounds.length > counts.missing;
    return `<div class="stat"><div class="stat-label">${title}${counts.partial || counts.missing ? " · 部分" : ""}</div><div class="stat-value ${available ? "" : "unreported"}">${available ? `${counts.estimatedRounds ? "≈" : ""}${fmt(total)}` : "未知"}</div><div class="stat-sub">上报 ${fmt(counts.reported)}（${fmt(counts.reportedRounds)} 轮）· 估算 ${fmt(counts.estimated)}（${fmt(counts.estimatedRounds)} 轮）${counts.missing ? ` · ${fmt(counts.missing)} 轮未知` : ""}</div></div>`;
  };
  const totalCost = [...accounting.currencies.values()].map((entry) => `<span>${esc(money(entry.amount, entry.currency))}</span>`).join("");
  $("#stats").innerHTML = `
    <div class="stat"><div class="stat-label">模型请求</div><div class="stat-value">${fmt(stats.rounds)}</div><div class="stat-sub">按日志 ID 排序 · ${fmt(stats.errored_rounds)} 条异常</div></div>
    <div class="stat"><div class="stat-label">响应中的工具调用</div><div class="stat-value teal">${fmt(stats.tool_calls)}</div><div class="stat-sub">点击请求查看参数、定义与返回关联</div></div>
    ${tokenStat("input", "累计输入 token")}${tokenStat("output", "累计输出 token")}
    <div class="stat"><div class="stat-label">预计费用${accounting.partialRounds || accounting.unpricedRounds ? " · 部分小计" : ""}</div><div class="stat-value cost-total ${totalCost ? "teal" : "unreported"}">${totalCost || "无法计价"}</div><div class="stat-sub">逐轮累计 · ${fmt(accounting.estimatedRounds)} 轮含估算${accounting.referenceRounds ? ` · ${fmt(accounting.referenceRounds)} 轮用参考价` : ""}</div></div>
    <div class="stat"><div class="stat-label">观察到上下文裁剪</div><div class="stat-value amber">${fmt(stats.compactions)}<span class="subtle">次</span></div><div class="stat-sub">移除 ${fmt(stats.removed_messages)} 条 · 输入峰值 ${fmt(stats.peak_messages)} 条</div></div>`;
  $("#accounting-note").textContent = `${fmt(accounting.reportedRounds)} 轮完整上报 · ${fmt(accounting.estimatedRounds)} 轮含本地 BPE 估算 · 缓存命中 ${fmt(accounting.cached)} token。历史消息、常驻提示和工具定义按每次实际请求重复计入，不按唯一消息去重。${accounting.referenceRounds ? ` ${fmt(accounting.referenceRounds)} 轮使用参考单价，非当前模型的已确认报价。` : ""}${accounting.cacheAssumedRounds ? " 未上报缓存命中或未设置缓存单价时，按普通输入参考计价。" : ""}${accounting.partialRounds || accounting.unpricedRounds ? ` ${fmt(accounting.partialRounds)} 轮不完整，${fmt(accounting.unpricedRounds)} 轮无法计价；未知消耗不填 0。` : ""}${state.pricingStorageError ? ` ${state.pricingStorageError}` : ""}`;
  $("#pricing-summary").textContent = `${accounting.models.size} 个模型 · 每百万 token · 本机保存`;
  $("#pricing-notice").textContent = state.pricingStorageError || state.pricingNotice;
  $("#pricing-notice").classList.toggle("warning", Boolean(state.pricingStorageError));
  $("#model-costs").innerHTML = [...accounting.models.values()].map((entry) => `<div class="model-cost"><strong>${esc(entry.model || "模型未记录")}</strong><span>${fmt(entry.rounds)} 轮 · ${entry.priced ? `${entry.partial || entry.priced < entry.rounds ? "部分 " : ""}≈${esc(money(entry.amount, entry.currency))}` : "无法计价"}</span></div>`).join("");
  if (!state.pricingDirty) renderPricingControls();
  $("#source-notes").innerHTML = `<ul>
    <li>模型请求与响应来自本地日志，所有数据库以只读模式打开。</li>
    <li>裁剪对比相邻日志 ID 的完整请求消息序列，按 JSON 内容匹配，保留顺序与重复消息。不单凭消息总数下降判定。</li>
    <li>context.maintain 批量维护工作记录并裁剪；actions 省略、null 或空数组时仅裁剪。context.readAllMemory 只读取，不触发裁剪；不探测工具定义或日志版本。</li>
    <li>“已确认裁剪”需要匹配上一轮首个 choice 的唯一调用 ID、合法的非空白 continuation 与当前唯一新增字符串返回，并观察到消息移除。参数无效、校验拒绝或关联不唯一时不确认。</li>
    <li>当前裁剪保留首条消息、发起调用前最近一条 user 消息和发起调用的 assistant 消息，更早的 user 消息仍参与裁剪。</li>
    <li>字符数是规范化消息 JSON 的 Unicode 字符数之和，包含工具调用参数，不包含工具定义；不是 token 数。</li>
    <li>轨迹固定展示全会话请求，所选轮次和列表搜索不改变范围。各点为该次输入上下文体积，包含常驻提示、历史和工具定义；全会话已知输入峰值不是累计 token 开销，也不是模型窗口上限。未知 token 在轨迹中断线，不当成 0；未记录可靠的窗口上限时不推算占用百分比。</li>
    <li>Token 优先采用有效 usage，缺失 / 全零时按实际请求与所有 choice 的可见文本做离线 BPE 估算。未匹配的模型使用 o200k_base 代理编码；多模态、未记录推理、隐藏模板及供应商扩展可能无法计入。详情明确区分上报、估算、部分和未知。</li>
    <li>费用按每轮输入 / 输出与该模型的每百万 token 单价累加；缓存命中 / 写入是输入的子集，推理是输出的子集，不重复收费。默认价格是 ${TokenCosts.checkedAt} 的参考快照；不同币种分别汇总，不换算汇率，不代表历史账单。</li>
    <li>model_logs.db、context.db 与 memory.db 均从当前会话根目录读取。context.db 的 removed 标记和 memory.db 仅表示当前持久化状态，不能反推某轮历史状态。</li>
    <li>序列时间优先使用 request_time；timestamp 是日志入库时间。带时区的时间按实际偏移解析，SQLite 无时区时间按 UTC 解析，界面显示本地时间。RT = response_time − request_time，覆盖创建流到读取流结束；不等于首 token 延迟，也不能证明调用成功。时间缺失或异常时不伪造耗时。</li>
    <li>模型日志保存 SDK 请求参数和累计响应，不是 HTTP 抓包。未记录的参数、首 token 时间、HTTP 头、流式分片与 stream.Err 不做推测；未知字段、null、false 和 0 不会从结构化详情中删除。</li>
    ${warnings.map((warning) => `<li class="warning">${esc(warning)}</li>`).join("")}
  </ul>`;
  $("#warnings > summary").textContent = `数据来源与判定说明${warnings.length ? ` · ${warnings.length} 条数据源提示` : ""}`;
  renderRoundList();
  renderChart();
}

function renderRoundList() {
  if (!state.overview) return;
  const models = new Set(state.overview.rounds.map((round) => round.model));
  $("#sequence-model").textContent = models.size === 1 ? [...models][0] || "模型未记录" : `${models.size} 个模型`;
  $("#round-list").classList.toggle("single-model", models.size === 1);
  $("#sequence-order-note").textContent = `${state.roundOrder === "asc" ? "最早在前 · 日志 ID 正序" : "最新在前 · 日志 ID 倒序"} · 选择查看详情`;
  const searching = searchWords(state.roundQuery).length > 0;
  if (searching && state.roundMatches === null) {
    $("#round-count").textContent = state.roundSearchError ? "搜索失败" : `搜索中 / ${fmt(state.overview.rounds.length)}`;
    $("#round-list").innerHTML = state.roundSearchError
      ? `<div class="inline-error">${esc(state.roundSearchError)}</div>`
      : '<div class="loading" role="status">正在搜索完整请求与响应…</div>';
    return;
  }
  const rounds = state.overview.rounds.filter((round) => !searching || state.roundMatches.has(round.id));
  $("#round-count").textContent = `${fmt(rounds.length)} / ${fmt(state.overview.rounds.length)}`;
  $("#round-list").innerHTML = rounds.length ? (state.roundOrder === "asc" ? rounds : rounds.toReversed()).map((round) => {
    const trimmed = round.change?.removed > 0;
    const cost = TokenCosts.quote(round, priceForRound(round));
    const badges = `${round.error ? '<span class="badge badge-red">日志异常</span>' : ""}
      ${trimmed ? `<span class="badge badge-amber">裁剪 −${fmt(round.change.removed)}</span>` : ""}
      ${round.compaction_requested ? `<span class="badge badge-amber" title="${esc(round.compaction_tools.join(" · "))}">发起裁剪</span>` : ""}`;
    const special = round.error || trimmed || round.compaction_requested;
    return `<button type="button" class="round-item sequence-grid ${round.id === state.round ? "selected" : ""} ${trimmed ? "has-trim" : ""}" data-round="${round.id}" aria-controls="request-inspector" aria-current="${round.id === state.round ? "true" : "false"}">
      <span class="sequence-identity"><span class="round-number">#${round.id}</span><span class="round-time">${esc(time(round.request_time || round.timestamp, true))}</span><span class="round-rt" title="请求开始至流式读取结束；不等于首 token 延迟">RT ${esc(rtText(round.rt_ms))}</span></span>
      <span class="sequence-summary"><span class="round-model" title="${esc(round.model)}">${esc(round.model || "模型未记录")}</span><span class="round-preview">${esc(round.preview || (round.error ? "无法完整解析日志" : "无文本响应"))}</span></span>
      <span class="sequence-context"><span class="cell-value">入 ${tokenText(round.tokens?.input)} <small class="token-unit">token</small></span><span class="cell-detail">${tokenSource(round.tokens?.input)} · ${fmt(round.message_count)} 条消息</span><span class="cell-detail">${fmt(round.context_chars)} 字符</span>${trimmed ? `<span class="sequence-changes">移除 ${fmt(round.change.removed)} · 新增 ${fmt(round.change.added)}</span>` : ""}</span>
      <span class="sequence-tools"><span class="cell-value">${fmt(round.tool_calls.length)} 次调用</span><span class="cell-detail" title="${esc(round.tool_calls.join(" · "))}">${esc(round.tool_calls.join(" · ") || `${round.tool_count} 个工具定义`)}</span></span>
      <span class="sequence-usage"><span class="cell-value">出 ${tokenText(round.tokens?.output)}</span><span class="cell-detail">${tokenSource(round.tokens?.output)}</span><span class="cell-detail sequence-cost" title="${esc(cost.reason || (cost.reference ? "使用参考单价，非该模型的已确认报价" : "按配置单价计算，不等于账单"))}">${esc(costText(cost))}${cost.reference ? " · 参考" : ""}</span></span>
      <span class="sequence-status"><span class="sequence-badges">${special ? badges : `<span class="badge badge-neutral">${esc(round.finish_reason || "finish 未记录")}</span>`}</span>${special ? `<span class="cell-detail">finish: ${esc(round.finish_reason || "未记录")}</span>` : ""}</span>
    </button>`;
  }).join("") : `<div class="empty-message">${state.overview.rounds.length ? "没有匹配的轮次" : "索引中还没有模型请求。持久上下文与工作记忆仍可独立查看。"}</div>`;
}

function renderContextVolume() {
  const rounds = state.overview.rounds;
  const available = rounds.filter((round) => round.tokens?.input != null);
  const peak = available.reduce((best, round) => !best || round.tokens.input.value > best.tokens.input.value ? round : best, null);
  $("#context-volume").innerHTML = `<div class="context-volume-item">
    <span class="help">全会话请求范围</span>
    <strong>${rounds.length ? `${fmt(rounds.length)} <small class="token-unit">次请求</small>` : "暂无请求"}</strong>
    <span class="help">${rounds.length ? `#${rounds[0].id} → #${rounds.at(-1).id} · 从早到晚 · ` : ""}${fmt(available.length)} / ${fmt(rounds.length)} 轮有可用输入 token</span>
  </div><div class="context-volume-item">
    <span class="help">全会话已知输入峰值${peak ? ` · #${peak.id}` : ""}</span>
    <strong>${rounds.length ? tokenText(peak?.tokens?.input) : "暂无请求"} <small class="token-unit">token</small></strong>
    <span class="help">${peak ? `${tokenSource(peak.tokens.input)} · ${fmt(peak.message_count)} 条消息 · ${fmt(peak.context_chars)} 字符` : "没有可用输入 token，不将未知值当作 0"}</span>
  </div>`;
}

function renderChart() {
  if (!state.overview) return;
  const rounds = state.overview.rounds;
  renderContextVolume();
  const tokenMetric = state.metric === "tokens";
  const unit = tokenMetric ? "输入 token" : state.metric === "messages" ? "消息数" : "JSON 字符";
  const value = (round) => tokenMetric ? round.tokens?.input?.value ?? null : state.metric === "messages" ? round.message_count : round.context_chars;
  const known = rounds.filter((round) => value(round) !== null);
  const maximum = known.reduce((maximum, round) => Math.max(maximum, value(round)), 1);
  const estimated = rounds.filter((round) => round.tokens?.input?.source === "estimated").length;
  $("#chart-caption").textContent = tokenMetric
    ? `全会话单轮输入 token（含常驻提示和工具定义），非累计开销。${fmt(estimated)} 轮估算；${fmt(rounds.length - known.length)} 轮未知以 ? 标记并断线，不填 0。橙色代表实际消息移除。`
    : "全会话从早到晚展示，每个点是一次请求；搜索和所选轮次不改变范围。橙色标记代表实际观察到消息移除。";
  $("#context-chart").setAttribute("aria-label", `全会话各轮请求上下文${unit}变化趋势${tokenMetric ? "，区分上报、估算和未知" : ""}`);
  const x = (index) => 48 + (rounds.length < 2 ? 0 : index / (rounds.length - 1) * 922);
  const y = (round) => 140 - value(round) / maximum * 122;
  const segments = [];
  let segment = [];
  rounds.forEach((round, index) => {
    if (value(round) === null) {
      if (segment.length) segments.push(segment);
      segment = [];
    } else {
      segment.push(index);
    }
  });
  if (segment.length) segments.push(segment);
  const paths = segments.map((indices) => {
    const points = indices.map((index) => `${x(index)},${y(rounds[index])}`).join(" ");
    const isolated = indices.length === 1 ? `<circle class="chart-single" data-chart-round="${rounds[indices[0]].id}" cx="${x(indices[0])}" cy="${y(rounds[indices[0]])}" r="2.5"/>` : "";
    return `<polygon class="chart-area" points="${x(indices[0])},140 ${points} ${x(indices.at(-1))},140"/><polyline class="chart-line" points="${points}"/>${isolated}`;
  }).join("");
  const grid = known.length ? [0, .5, 1].map((part) => {
    const height = 140 - part * 122;
    return `<line class="chart-grid" x1="48" x2="970" y1="${height}" y2="${height}"/><text class="chart-label" x="1" y="${height + 3}">${esc(fmt(Math.round(part * maximum)))}</text>`;
  }).join("") : "";
  const markers = rounds.map((round, index) => {
    const cx = x(index);
    const requested = round.compaction_requested ? `响应发起裁剪：${esc(round.compaction_tools.join(" · "))}` : "";
    const trimmed = round.change?.removed > 0;
    const line = trimmed ? `<line class="chart-trim-line" x1="${cx}" x2="${cx}" y1="10" y2="140"/>` : "";
    const title = `#${round.id} · ${tokenMetric ? `${tokenText(round.tokens?.input)} token（${tokenSource(round.tokens?.input)}）` : `${fmt(value(round))} ${unit}`}${trimmed ? ` · 移除 ${round.change.removed} 条消息` : ""}${requested ? `；${requested}` : ""}`;
    if (value(round) === null) return `${line}<text class="chart-label chart-unknown${round.id === state.round ? " chart-unknown-selected" : ""}" data-chart-round="${round.id}" x="${cx}" y="154" text-anchor="middle"><title>${title}</title>?</text>`;
    if (trimmed) return `${line}<circle class="chart-trim" cx="${cx}" cy="${y(round)}" r="4"><title>${title}</title></circle>`;
    if (round.compaction_requested) return `<circle class="chart-requested" cx="${cx}" cy="${y(round)}" r="3.5"><title>${title}</title></circle>`;
    return "";
  }).join("");
  const selected = rounds.findIndex((round) => round.id === state.round);
  $("#context-chart").innerHTML = `${grid}
    ${paths}
    ${markers}
    ${selected < 0 || value(rounds[selected]) === null ? "" : `<circle class="chart-selected" cx="${x(selected)}" cy="${y(rounds[selected])}" r="4"/>`}
    ${!known.length && rounds.length ? '<text class="chart-label" x="500" y="80" text-anchor="middle">暂无可用输入 token，未知值不按 0 绘图</text>' : ""}
    <text class="chart-label" x="48" y="10">${unit}</text>
    <text class="chart-label" x="48" y="168">${rounds.length ? `#${rounds[0].id}` : "无请求"}</text>
    <text class="chart-label" x="970" y="168" text-anchor="end">${rounds.length ? `#${rounds.at(-1).id}` : ""}</text>`;
  setChartReadout();
}

function setChartReadout(round) {
  if (round) {
    $("#chart-readout").textContent = `#${round.id} · 输入 ${tokenText(round.tokens?.input)} token（${tokenSource(round.tokens?.input)}）· ${fmt(round.message_count)} 消息 · ${fmt(round.context_chars)} 字符${round.change?.removed ? ` · 移除 ${fmt(round.change.removed)} 条` : ""}`;
    return;
  }
  const rounds = state.overview?.rounds || [];
  const trimmed = rounds.filter((item) => item.change?.removed > 0);
  $("#chart-readout").textContent = rounds.length
    ? `全会话 · #${rounds[0].id} → #${rounds.at(-1).id} · ${fmt(rounds.length)} 次请求 · ${fmt(trimmed.length)} 次裁剪 · 移除 ${fmt(trimmed.reduce((sum, item) => sum + item.change.removed, 0))} 条消息`
    : "暂无请求数据";
}

function chartRound(event) {
  const rounds = state.overview?.rounds;
  if (!rounds?.length) return null;
  const chart = $("#context-chart");
  const transform = chart.getScreenCTM();
  if (!transform) {
    fail(new Error("无法读取图表坐标，请刷新页面后重试。"));
    return null;
  }
  const point = chart.createSVGPoint();
  point.x = event.clientX;
  point.y = event.clientY;
  const position = (point.matrixTransform(transform.inverse()).x - 48) / 922;
  return rounds[Math.max(0, Math.min(rounds.length - 1, Math.round(position * (rounds.length - 1))))];
}

async function openRound(id, tab = state.tab, reveal = false) {
  if (!state.overview) return;
  if (id !== null && !state.overview.rounds.some((round) => round.id === id)) {
    throw new Error(`当前会话中没有请求 #${id}，请刷新请求序列。`);
  }
  state.detailOpen = true;
  if (state.round !== id || state.tab !== tab) $("#inspector-body").scrollTop = 0;
  state.tab = tab;
  $("#dialog-error").hidden = true;
  $("#toast").hidden = true;
  if (tab === "memory") {
    renderDetail();
    if (reveal) $("#request-inspector").scrollIntoView({ block: "start" });
    return;
  }
  if (id !== null) {
    await loadRound(id);
    if (reveal && state.round === id) $("#request-inspector").scrollIntoView({ block: "start" });
    return;
  }
  state.round = null;
  state.detail = null;
  renderRoundHeader(null);
  renderDetail();
  if (state.tab === "history" && !state.historyPage && state.overview.history.available) {
    await loadHistory(0);
  }
}

async function loadRound(id) {
  const scrollTop = $("#inspector-body").scrollTop;
  const version = ++state.detailVersion;
  const session = state.session;
  state.round = id;
  state.detail = null;
  detailController?.abort();
  detailController = new AbortController();
  $("#error").hidden = true;
  $("#dialog-error").hidden = true;
  $("#detail").innerHTML = '<div class="loading">正在读取本轮完整请求与响应…</div>';
  renderRoundHeader(state.overview.rounds.find((round) => round.id === id));
  renderRoundList();
  renderChart();
  renderDetail();
  const detail = await fetchJSON(sessionURL(`/${id}`), detailController.signal);
  if (version !== state.detailVersion || session !== state.session) return;
  state.detail = detail;
  renderRoundHeader(detail.round);
  renderDetail();
  setSessionStatus();
  $("#inspector-body").scrollTop = scrollTop;
  if (state.tab === "history" && !state.historyPage && !state.historyLoading && state.overview.history.available) {
    await loadHistory(state.historyOffset);
  }
}

function renderRoundHeader(round) {
  if (!state.overview) return;
  $("#dialog-title").textContent = round ? "请求详情" : "会话持久状态";
  if (!round) {
    $("#round-header").innerHTML = '<div><div class="round-heading"><h3>尚无模型请求</h3></div><p class="round-caption">当前持久上下文与工作记忆可独立查看。</p></div>';
    $("#diff-count").textContent = "";
    return;
  }
  const index = state.overview.rounds.findIndex((item) => item.id === round.id);
  const previous = state.overview.rounds[index - 1];
  const next = state.overview.rounds[index + 1];
  const badge = round.change?.removed > 0 ? '<span class="badge badge-amber">裁剪生效轮次</span>'
    : round.compaction_requested ? '<span class="badge badge-amber">本轮发起裁剪</span>' : '<span class="badge badge-neutral">常规请求</span>';
  $("#round-header").innerHTML = `<div>
    <div class="round-heading"><h3>REQUEST #${round.id}</h3>${badge}<span class="model-name">${esc(round.model || "模型未记录")}</span></div>
  </div><div class="round-nav">
    <button type="button" class="button" data-jump="${previous?.id || ""}" ${previous ? "" : "disabled"} aria-label="上一轮（更早）" title="更早的请求">← 更早</button>
    <button type="button" class="button" data-jump="${next?.id || ""}" ${next ? "" : "disabled"} aria-label="下一轮（更新）" title="更新的请求">更新 →</button>
    <button type="button" class="text-button" data-copy="link" aria-label="复制当前轮次链接">分享定位</button>
  </div>`;
  $("#diff-count").textContent = round.change?.removed > 0 ? `−${fmt(round.change.removed)}` : "";
}

function messageRoleMatches(role) {
  if (state.messageRole === "all") return true;
  return state.messageRole === "other" ? !messageRoles.includes(role) : role === state.messageRole;
}

function messageMatches(message) {
  return messageRoleMatches(message.role) && matches(message.raw, String(message.index));
}

function messageCard(message, open = false) {
  const statuses = { added: ["新增", "teal"], retained: ["保留", "neutral"], removed: ["移除", "red"] };
  const status = statuses[message.status];
  const roleClass = messageRoles.includes(message.role) ? message.role : "unknown";
  const raw = message.raw;
  const extra = omit(raw, ["role", "content", "tool_calls", "tool_call_id"]);
  const preview = message.content.trim() || message.tool_calls.map((call) => call.name).join(" · ")
    || (typeof raw.refusal === "string" && raw.refusal) || (typeof raw.reasoning_content === "string" && raw.reasoning_content) || "（无正文，展开查看其他消息字段）";
  let content = "";
  if (Array.isArray(raw.content)) {
    content = `<div class="content-parts">${raw.content.map((part, index) =>
      `<section class="content-part"><h3>内容块 #${index + 1} · ${esc(part?.type || typeof part)}</h3>${record(part) ? fields(part) : field("content", part, 0, true)}</section>`).join("") || '<p class="help">content 是空数组。</p>'}</div>`;
  } else if (typeof raw.content === "string") {
    content = message.role === "tool" ? embedded(raw.content, "工具返回结构") : `<pre>${esc(raw.content || "（content 为空字符串）")}</pre>`;
  } else if (Object.hasOwn(raw, "content")) {
    content = field("content", raw.content, 0, true);
  }
  const special = ["reasoning_content", "reasoning", "refusal"].filter((key) => Object.hasOwn(extra, key));
  const other = omit(extra, special);
  return `<details class="message ${status ? `status-${message.status}` : ""}" ${open ? "open" : ""}>
    <summary><span class="message-index">#${message.index}</span><span class="role role-${roleClass}">${esc(message.role)}</span><span class="message-preview">${esc(preview.slice(0, 160))}</span>${status ? `<span class="badge badge-${status[1]}">${status[0]}</span>` : ""}<span class="message-chars">${fmt(message.characters)} ch</span></summary>
    <div class="message-body">
      ${message.tool_call_id ? `<div class="call-ref">TOOL RESULT ↳ ${esc(message.tool_call_id)}</div>` : ""}
      ${content}
      ${special.map((key) => `<section class="message-extra">${field(key, extra[key], 1, true)}</section>`).join("")}
      ${message.tool_calls.map((call, index) => `<div class="tool-call"><div class="tool-name">${esc(call.name || "未命名工具")}<small>${esc(call.id)}</small></div>${embedded(call.arguments, "调用参数")}<details class="raw-message"><summary>工具调用全部字段</summary>${fields(raw.tool_calls?.[index])}</details></div>`).join("")}
      ${Object.keys(other).length ? `<details class="message-extra"><summary>其他消息字段 · ${Object.keys(other).length} 项（含 name / annotations / audio / function_call 等）</summary><div class="field-list">${fields(other)}</div></details>` : ""}
      <details class="raw-message"><summary>完整消息 JSON</summary><pre>${esc(JSON.stringify(message.raw, null, 2))}</pre></details>
    </div>
  </details>`;
}

function renderCallOverview() {
  const { round, source } = state.detail;
  return `${dataSection("请求时间与 RT", {
    request_time: round.request_time ?? null, response_time: round.response_time ?? null, rt_ms: round.rt_ms ?? null,
  })}
    <p class="help">RT 为请求开始至流式读取结束的耗时，不等于首 token 延迟，也不能证明调用成功。日志不包含 HTTP 状态、原始流分片和流错误。</p>
    ${dataSection("数据来源与日志大小", {
      ...source, log_timestamp: round.timestamp, request_bytes: round.request_bytes, response_bytes: round.response_bytes,
      previous_round: state.detail.previous_id, next_round: state.detail.next_id,
    })}`;
}

function renderUsage(response) {
  const available = record(response) && Object.hasOwn(response, "usage");
  const { round } = state.detail;
  const tokens = round.tokens;
  const price = priceForRound(round);
  const cost = TokenCosts.quote(round, price);
  return `<section class="detail-section token-accounting"><h3>Token 开销与预计费用</h3>
    <div class="response-meta"><span class="mini-stat">输入<strong>${tokenText(tokens?.input)}</strong><small>${tokens?.input?.source === "reported" ? "日志上报" : tokens?.input ? "本地估算" : "未知，不填 0"}</small></span><span class="mini-stat">输出 · 全部 choice<strong>${tokenText(tokens?.output)}</strong><small>${tokens?.output?.source === "reported" ? "日志上报（含已上报推理）" : tokens?.output ? "可见文本估算，不含未记录推理" : "未知，不填 0"}</small></span><span class="mini-stat">本轮预计费用<strong>${esc(costText(cost))}</strong><small>${price.reference ? "使用参考价，非当前模型的已确认报价" : "按本机配置的模型单价计算"}</small></span></div>
    ${cost.reason ? `<p class="notice">${esc(cost.reason)}</p>` : ""}
    ${tokens?.warnings?.length ? `<ul class="token-warnings">${tokens.warnings.map((warning) => `<li>${esc(warning)}</li>`).join("")}</ul>` : ""}
    <p class="help">币种 ${esc(price.currency)} · 每百万 token：普通输入 ${price.input} / 缓存命中 ${price.cached ?? `${price.input}（普通输入价）`} / 缓存写入 ${price.write ?? `${price.input}（普通输入价）`} / 输出 ${price.output}。${cost.cacheAssumed ? "缓存明细缺失或缓存单价未配置，按普通输入参考计价。" : ""}费用不等于账单；可在主页面“Token 费用设置”按模型修改。</p>
    ${tokens ? dataSection("计价拆分 · 缓存与推理不重复累加", {
      input_cost: cost.inputAmount ?? null, output_cost: cost.outputAmount ?? null,
      currency: price.currency, cached_input_tokens: tokens.cached_input, cache_write_input_tokens: tokens.cache_write_input,
      reasoning_tokens_in_output: tokens.reasoning,
    }) : ""}
    ${tokens?.estimate ? dataSection(tokens.input?.source === "estimated" ? "本地输入估算组成 · 消息含工具参数，角色小计不含封装" : "本地输出估算 · 编码信息（输入采用日志上报值）", tokens.input?.source === "estimated" ? tokens.estimate : { encoding: tokens.estimate.encoding, proxy: tokens.estimate.proxy }, 1) : ""}
    </section><section class="detail-section"><h3>原始 Usage · 包含缓存、推理、音视频及供应商扩展字段</h3>
    <p class="help">${available ? state.detail.round.usage ? "下方为日志 usage 原值；未给出的细分不做推算。" : "日志 usage 缺失有效非零总量，不能确认真实消耗；全零、null 与嵌套明细仍完整保留。" : "响应未记录 usage。"}</p>
    ${available ? field("usage", response.usage, 2) : ""}</section>`;
}

function renderRequest() {
  const { messages } = state.detail;
  const newestFirst = messages.toReversed();
  const request = payload(state.detail.request);
  const roles = {};
  for (const message of messages) roles[message.role] = (roles[message.role] || 0) + 1;
  return `${dataSection("完整请求参数", omit(request, ["messages", "tools"]))}
    ${dataSection("输入角色分布", roles)}
    <div class="column-heading"><h3>实际输入 · ${fmt(messages.length)} 条消息</h3></div>
    <p class="help">按发送顺序倒序展示，最新消息在前，编号保留原始位置。多模态内容块、推理 / 拒绝字段和其他消息字段分别可展开；新增 / 保留标记相对上一轮请求。</p>${mapMessages(newestFirst)}${messageList(newestFirst, false, true)}`;
}

function renderResponse() {
  const response = payload(state.detail.response);
  const choices = state.detail.choices.filter((choice) => messageRoleMatches(choice.message?.role) && matches(choice.raw));
  return `${dataSection("响应元数据", omit(response, ["choices", "usage"]))}
    <div class="column-heading"><h3>响应 choice · ${fmt(choices.length)} / ${fmt(state.detail.choices.length)} 个</h3><span class="help">数组首项供 Agent 执行；不把备选项当成已执行</span></div>
    ${choices.map((choice) => `<section class="choice-card"><div class="column-heading"><h3>Choice index ${choice.index === null ? "未记录" : choice.index} <span class="subtle">数组位置 ${choice.position}</span></h3><span class="badge badge-neutral">${esc(choice.finish_reason || "finish_reason 未记录")}</span></div>
      ${choice.error ? `<div class="inline-error">${esc(choice.error)}</div>${field("choice", choice.raw, 1, true)}` : `${messageCard(choice.message, true)}${dataSection("Choice 其他字段（含 index / finish_reason / logprobs / 扩展字段）", omit(choice.raw, ["message"]))}`}
    </section>`).join("") || '<div class="empty-message">没有可展示或匹配的 choice；原始响应始终保留。</div>'}`;
}

function toolDefinition(tool, index) {
  if (!record(tool)) {
    return `<div class="inline-error">工具定义 #${index + 1} 不是对象；原值保留。${field("tool", tool, 1, true)}</div>`;
  }
  const definition = record(tool.function) ? tool.function : record(tool.custom) ? tool.custom : tool;
  const name = definition.name || `未命名工具 #${index + 1}`;
  const schema = record(definition.parameters) ? definition.parameters : {};
  const properties = record(schema.properties) ? Object.entries(schema.properties) : [];
  const required = Array.isArray(schema.required) ? schema.required : [];
  return `<details class="tool-definition entry-card"><summary><span class="tool-name">${esc(name)}</span><span class="badge badge-neutral">${esc(tool.type || "type 未记录")}</span><span class="badge badge-neutral">${Object.hasOwn(definition, "strict") ? `strict: ${esc(JSON.stringify(definition.strict))}` : "strict 未记录"}</span></summary>
    <div class="entry-body">${typeof definition.description === "string" ? `<pre class="tool-description">${esc(definition.description)}</pre>` : ""}
      ${properties.length ? `<div class="table-scroll"><table class="schema-table"><thead><tr><th>参数</th><th>类型</th><th>必填</th><th>说明</th></tr></thead><tbody>${properties.map(([key, value]) => {
        const type = record(value) ? Array.isArray(value.type) ? value.type.join(" | ") : value.type || (value.anyOf ? "anyOf" : value.oneOf ? "oneOf" : value.$ref ? "$ref" : "未记录") : JSON.stringify(value);
        return `<tr><td>${esc(key)}</td><td>${esc(type)}</td><td>${required.includes(key) ? "是" : "否"}</td><td>${esc(record(value) ? value.description || "" : "")}</td></tr>`;
      }).join("")}</tbody></table></div>` : ""}
      <h3>全部工具字段与 schema（含 required / enum / default / additionalProperties / 扩展字段）</h3><div class="field-list">${fields(tool, 1)}</div>
    </div></details>`;
}

function renderTools() {
  const request = payload(state.detail.request);
  const definitions = Array.isArray(request?.tools) ? request.tools : [];
  const executions = state.detail.executions.filter((item) => matches(item));
  const statuses = { returned: ["已观测到返回", "teal"], error: ["错误或拒绝执行", "red"], pending: ["尚无后继请求", "neutral"], unobserved: ["未观察到返回", "neutral"], alternative: ["备选 choice · 不推断执行", "neutral"], ambiguous: ["关联不唯一", "amber"] };
  return `<div class="notice">按调用 ID 关联本轮响应与紧邻后继请求中的<strong>新增</strong>工具返回。返回内容不会被当作通用成功标志；没有记录的耗时不推算。context.maintain 统一提交有序 actions 和 continuation，也可不修改工作记录、仅裁剪；任一操作校验失败时整批不执行。实际裁剪效果见后继请求的“上下文裁剪”。</div>
    <div class="column-heading"><h3>本轮响应的工具调用 · ${fmt(state.detail.executions.length)} 个</h3></div>
    ${executions.map((item) => {
      const status = statuses[item.status];
      return `<article class="execution-card"><div class="column-heading"><h3>${esc(item.call.name || "未命名工具")}</h3><span class="badge badge-${status[1]}">${status[0]}</span></div>
        <div class="call-ref">ID ${esc(item.call.id || "未记录")} · choice 数组位置 ${item.choice_position}</div>
        <h3>调用参数 / 自定义输入</h3>${embedded(item.call.arguments, "arguments")}
        ${item.note ? `<p class="help">${esc(item.note)}</p>` : ""}
        ${item.result_round_id ? `<button type="button" class="text-button" data-jump="${item.result_round_id}" data-jump-tab="request">返回记录于请求 #${item.result_round_id} →</button>` : ""}
        ${item.results.map((message) => messageCard(message, true)).join("")}
      </article>`;
    }).join("") || '<p class="help">本轮响应没有匹配的工具调用。</p>'}
    <div class="column-heading"><h3>本轮请求提供的完整工具定义 · ${fmt(definitions.length)} 个</h3></div>
    ${definitions.filter((tool) => matches(tool)).map(toolDefinition).join("") || '<p class="help">没有可展示或匹配的工具定义。</p>'}`;
}

function messageList(messages, openSmall = false, openFirst = false) {
  const visible = messages.filter(messageMatches);
  const count = `<p class="help message-count" role="status">显示 ${fmt(visible.length)} / ${fmt(messages.length)} 条消息 · 消息编号保持原始位置</p>`;
  if (!visible.length) return `${count}<div class="empty-message">${messages.length ? "没有同时匹配搜索和消息类型的消息" : "没有消息"}</div>`;
  return count + visible.map((message, index) => messageCard(message,
    openSmall && visible.length <= 6 ? message.status !== "retained" : !openSmall && (openFirst ? index === 0 : index >= visible.length - 1))).join("");
}

function mapMessages(messages, status) {
  return `<div class="message-map" aria-hidden="true">${messages.filter(messageMatches).map((message) =>
    `<span class="${esc(status || message.status || "")}" title="#${message.index} ${esc(message.role)}"></span>`).join("")}</div>`;
}

function compactionNotice() {
  if (!state.detail.round.compaction_requested) return "";
  const rounds = state.overview.rounds;
  const index = rounds.findIndex((round) => round.id === state.round);
  const next = rounds[index + 1];
  return `<div class="notice">本轮响应发出了裁剪触发调用：<strong>${esc(state.detail.round.compaction_tools.join(" · "))}</strong>；本轮请求本身尚未包含它的执行效果。
    ${next ? `<button type="button" class="text-button" data-jump="${next.id}" data-jump-tab="diff">查看下一轮 #${next.id} 的裁剪证据 →</button>` : "尚无下一轮请求，不能确认是否执行成功。"}</div>`;
}

function maintenanceActions(item) {
  if (item.arguments_error) {
    return `<div class="inline-error">维护参数无效，不能据此确认执行：${esc(item.arguments_error)}。完整原值见调用参数。</div>`;
  }
  if (item.actions.length === 0) {
    return '<p class="help">本次仅请求上下文裁剪，不修改工作记录（actions 省略、null 或空数组）。</p>';
  }
  const names = { append: "追加工作记录", update: "替换工作记录", delete: "删除工作记录" };
  return `<h3>请求的批量工作记录操作 · ${fmt(item.actions.length)} 项</h3>
    <p class="help">按 actions 顺序展示调用意图，不等同于已执行成功；全部操作先校验，任一项不合法时整批不执行。不以当前持久记忆反推当时 ID 是否有效。</p>
    ${item.actions.map((action, index) => `<details class="tool-definition entry-card"><summary><span class="tool-name">#${index + 1} ${esc(names[action.op])}</span><span class="badge badge-neutral">${action.op === "append" ? "新 ID 未返回" : `ID ${esc(action.id)}`}</span></summary><div class="entry-body"><div class="field-list">${fields(action, 1)}</div></div></details>`).join("")}`;
}

function renderDiff() {
  const { change, messages } = state.detail;
  if (!change) {
    const first = state.overview.rounds[0]?.id === state.round;
    return `${compactionNotice()}<div class="empty-message">${first ? "这是首轮请求，没有上一轮可供比较。" : "当前或上一轮请求无法解析，不能可靠推断上下文变化；请检查日志异常与原始 JSON。"}</div>`;
  }
  const trimmed = change.removed > 0;
  const addedMessages = messages.filter((message) => message.status === "added");
  const explanation = change.confirmed ? "已匹配裁剪触发调用、continuation 返回与消息移除"
    : trimmed ? "仅由相邻请求差异确认移除，未归因于特定工具" : "没有观察到历史消息移除";
  const evidence = change.compactions.map((item) => {
    const status = { confirmed: "已确认裁剪", failed: "维护失败或被拒绝", returned: "已返回，未确认裁剪", unobserved: "未观察到对应新增工具返回", ambiguous: "调用或返回关联不唯一，未确认裁剪" }[item.status];
    return `<div class="evidence"><h3>${esc(status)} <span class="badge badge-${item.status === "confirmed" ? "teal" : item.status === "failed" ? "red" : item.status === "ambiguous" ? "amber" : "neutral"}">${esc(item.tool_name)}</span></h3>
      <div class="call-ref">上一轮 #${change.previous_id} 的调用 · ${esc(item.call_id)}</div>
      ${item.note ? `<p class="help">${esc(item.note)}</p>` : ""}
      ${maintenanceActions(item)}
      <h3>continuation</h3>${item.continuation === "" ? '<p class="help">缺失、null 或空字符串不是有效交接说明；详见维护参数错误和完整原值。</p>' : `<pre>${esc(item.continuation)}</pre>`}
      <details><summary>完整调用参数（有序 actions / continuation）</summary>${embedded(item.arguments, "arguments")}</details>
      <details><summary>实际工具返回 · ${fmt(item.results.length)} 条可关联的新增消息</summary>${item.results.length ? messageList(item.results) : '<p class="help">没有可关联的新增工具返回，原因见上方提示。</p>'}</details>
      <button type="button" class="text-button" data-jump="${change.previous_id}" data-jump-tab="tools">查看触发轮次 #${change.previous_id} 的工具调用 →</button>
    </div>`;
  }).join("");
  return `${compactionNotice()}<div class="change-hero ${trimmed ? "" : "no-trim"}">
    <div class="change-title"><h3>${trimmed ? "上下文裁剪已体现在请求中" : "上下文正常延续"}</h3><span class="badge badge-${change.confirmed ? "teal" : "neutral"}">${esc(explanation)}</span></div>
    <div class="boundary"><div><div class="boundary-number">${fmt(change.previous_messages)}</div><div class="boundary-label">上一轮请求 #${change.previous_id}</div></div><span class="boundary-arrow">→</span><div><div class="boundary-number">${fmt(change.current_messages)}</div><div class="boundary-label">当前请求 #${state.round}</div></div></div>
    <div class="change-metrics"><span class="removed"><strong>−${fmt(change.removed)}</strong>移除</span><span><strong>${fmt(change.retained)}</strong>保留</span><span class="added"><strong>+${fmt(change.added)}</strong>新增</span><span>JSON 字符 ${fmt(change.before_chars)} → ${fmt(change.after_chars)}</span></div>
    <p class="help">比较的是两轮请求，不是裁剪执行瞬间的快照。当前实现保留首条消息、发起调用前最近一条 user 消息和发起调用的 assistant 消息，移除其余中间历史（包括更早的 user 消息）；continuation 原样作为工具返回进入新上下文，工作记录变更保留在 actions 调用参数中。移除消息数与净减少数不同：保留 + 新增 = 当前消息数。这里只列移除与新增消息，保留消息的完整正文在“请求上下文”查看。被移除消息下方编号来自上一轮请求。</p>
  </div>${evidence}<div class="diff-columns">
    <section><div class="column-heading"><h3 class="removed-title">从上一轮消失的消息</h3><span class="badge badge-red">${fmt(change.removed)} 条 · ${fmt(change.removed_chars)} 字符</span></div>${mapMessages(change.removed_messages, "removed")}${messageList(change.removed_messages, true)}</section>
    <section><div class="column-heading"><h3 class="added-title">本轮新增的消息</h3><span class="badge badge-teal">${fmt(change.added)} 条新增</span></div>${mapMessages(addedMessages)}${messageList(addedMessages, true)}</section>
  </div>`;
}

function renderMemory() {
  const { memories } = state.overview;
  const visible = memories.filter((item) => matches(item));
  return `<div class="notice">这是 memory.db 的<strong>当前工作记忆</strong>，不是某个模型轮次的历史快照。持久消息在“持久上下文”查看，历史裁剪证据在“上下文裁剪”查看。</div>
    <div class="column-heading"><h3>持久工作记忆</h3><span class="badge badge-neutral">${fmt(memories.filter((item) => !item.removed).length)} 条有效 · ${fmt(memories.filter((item) => item.removed).length)} 条删除</span></div>
    ${visible.map((item) => `<details class="memory-card"><summary><span class="message-index">#${item.id}</span><span class="memory-preview">${esc(item.content.slice(0, 150))}</span><span class="badge badge-${item.removed ? "red" : "teal"}">${item.removed ? "已删除" : "有效"}</span></summary><div class="entry-body"><pre>${esc(item.content)}</pre>${dataSection("记忆元数据", omit(item, ["content"]))}</div></details>`).join("") || '<div class="empty-message">没有匹配的工作记忆；数据源缺失或读取错误见页面底部提示。</div>'}`;
}

async function loadHistory(offset = 0) {
  clearTimeout(historySearchTimer);
  if (!state.overview?.history.available) return;
  const version = ++state.historyVersion;
  const session = state.session;
  historyController?.abort();
  historyController = new AbortController();
  state.historyLoading = true;
  state.historyError = "";
  state.historyOffset = offset;
  renderDetail();
  const query = new URLSearchParams({ offset: String(offset), limit: "100", state: state.historyFilter, role: state.messageRole, q: state.messageQuery });
  try {
    const data = await fetchJSON(`./api/sessions/${encodeURIComponent(session)}/history?${query}`, historyController.signal);
    if (version !== state.historyVersion || session !== state.session) return;
    state.historyPage = data;
  } catch (error) {
    if (error.name === "AbortError" || version !== state.historyVersion) return;
    state.historyError = error.message;
    throw error;
  } finally {
    if (version === state.historyVersion) {
      state.historyLoading = false;
      if (state.tab === "history") renderDetail();
    }
  }
}

function renderHistory() {
  if (!state.overview.history.available) return '<div class="empty-message">未读取到有效 context.db，原因见页面底部数据源提示。</div>';
  const page = state.historyPage;
  const controls = `<div class="history-controls"><label>持久化状态 <select id="history-state" aria-label="筛选持久上下文状态"><option value="all" ${state.historyFilter === "all" ? "selected" : ""}>全部</option><option value="active" ${state.historyFilter === "active" ? "selected" : ""}>未移除</option><option value="removed" ${state.historyFilter === "removed" ? "selected" : ""}>已移除</option></select></label><span class="help">最新 ID 在前 · 每页 100 条 · 搜索覆盖数据库中的全部记录</span></div>`;
  const notice = '<div class="notice">这是 context.db <strong>当前保存</strong>的完整消息（含 removed = true），不是所选模型轮次的历史快照。展示真实 history ID、时间、角色、移除标记及全部消息字段。</div>';
  if (state.historyLoading) return `${notice}${controls}<div class="loading">正在读取持久上下文…</div>`;
  if (state.historyError) return `${notice}${controls}<div class="inline-error">${esc(state.historyError)}</div>`;
  if (!page) return `${notice}${controls}<p class="help">正在准备上下文记录。</p>`;
  const pager = `<div class="history-pager"><span class="help">${fmt(page.total)} 条匹配 · ${page.total ? fmt(page.offset + 1) : 0}–${fmt(page.offset + page.entries.length)}</span><button type="button" class="button" data-history-offset="${Math.max(0, page.offset - page.limit)}" ${page.offset === 0 ? "disabled" : ""}>上一页</button><button type="button" class="button" data-history-offset="${page.offset + page.limit}" ${page.offset + page.limit >= page.total ? "disabled" : ""}>下一页</button></div>`;
  return `${notice}${controls}${pager}${page.entries.map((entry) =>
    `<article class="history-entry"><div class="column-heading"><h3>History #${entry.id} · ${esc(entry.role)}</h3><span class="help">${esc(time(new Date(entry.timestamp * 1000).toISOString(), true))} · Unix ${entry.timestamp}</span></div>
      ${entry.error ? `<div class="inline-error">${esc(entry.error)}</div><pre>${esc(entry.raw)}</pre>` : messageCard({ ...entry.message, index: entry.id }, false)}
    </article>`).join("") || ""}${page.entries.length ? pager : '<div class="empty-message">没有匹配记录。</div>'}`;
}

function selectTab(tab) {
  if (tab !== "history") clearTimeout(historySearchTimer);
  state.tab = tab;
  renderDetail();
  $("#inspector-body").scrollTop = 0;
  if (tab === "history" && !state.historyPage && !state.historyLoading && state.overview?.history.available) {
    run(() => loadHistory(0));
  }
}

function renderDetail() {
  if (!state.detailOpen) return;
  const memoryView = state.tab === "memory";
  $(".tabs").hidden = memoryView;
  $("#round-header").hidden = memoryView;
  $("#return-to-request").hidden = !memoryView;
  $("#dialog-title").textContent = memoryView ? "会话工作记忆" : state.round === null ? "会话持久状态" : "请求详情";
  document.querySelectorAll("[data-tab]").forEach((button) => {
    const selected = button.dataset.tab === state.tab;
    button.classList.toggle("active", selected);
    button.setAttribute("aria-selected", String(selected));
    button.tabIndex = selected ? 0 : -1;
  });
  $("#detail").setAttribute("role", memoryView ? "region" : "tabpanel");
  $("#detail").setAttribute("aria-labelledby", memoryView ? "dialog-title" : `tab-${state.tab}`);
  const rawTab = state.tab === "raw";
  $(".detail-toolbar").hidden = rawTab;
  $("#message-search").disabled = rawTab;
  $("#message-role").disabled = !["request", "response", "diff", "history"].includes(state.tab);
  $(".message-role-control").hidden = $("#message-role").disabled;
  const expandable = ["request", "response", "tools", "diff", "history", "memory"].includes(state.tab);
  $("#expand-all").disabled = !expandable;
  $("#collapse-all").disabled = !expandable;
  $("#expand-all").hidden = !expandable;
  $("#collapse-all").hidden = !expandable;
  syncURL();
  if (state.overview && (state.tab === "memory" || state.tab === "history")) {
    fieldNodes.clear();
    $("#detail").innerHTML = state.tab === "memory" ? renderMemory() : renderHistory();
    return;
  }
  if (!state.detail) {
    if (state.overview && state.round === null) {
      fieldNodes.clear();
      $("#detail").innerHTML = '<div class="empty-message">当前会话尚无模型请求。仍可独立查看持久上下文与记忆。</div>';
    }
    return;
  }
  fieldNodes.clear();
  const { round, request, response } = state.detail;
  let html = round.error ? `<div class="inline-error"><strong>日志不完整或无法解析</strong><pre>${esc(round.error)}</pre></div>` : "";
  if (state.tab === "overview") html += renderCallOverview();
  if (state.tab === "diff") html += renderDiff();
  if (state.tab === "request") html += renderRequest();
  if (state.tab === "response") html += renderResponse();
  if (state.tab === "tools") html += renderTools();
  if (state.tab === "usage") html += renderUsage(payload(response));
  if (rawTab) {
    html += `<div class="raw-panel"><div class="raw-heading"><h3>REQUEST / 完整请求</h3><button type="button" class="text-button" data-copy="request">复制 JSON</button></div><pre>${esc(pretty(request))}</pre></div>
      <div class="raw-panel"><div class="raw-heading"><h3>RESPONSE / 完整响应</h3><button type="button" class="text-button" data-copy="response">复制 JSON</button></div><pre>${esc(pretty(response))}</pre></div>`;
  }
  $("#detail").innerHTML = html;
}

async function copy(kind) {
  const value = kind === "link" ? location.href : state.detail?.[kind];
  if (value === undefined) throw new Error("日志尚未加载，暂时无法复制。");
  if (!navigator.clipboard) throw new Error("当前浏览器不支持剪贴板，请手动选择并复制原始日志。");
  await navigator.clipboard.writeText(value);
  $("#toast").textContent = kind === "link" ? "已复制当前会话、轮次和视图链接" : "已复制完整原始 JSON";
  $("#toast").hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { $("#toast").hidden = true; }, 2500);
}

$("#session-select").addEventListener("change", (event) => run(async () => {
  state.round = null;
  state.messageQuery = "";
  state.messageRole = "all";
  $("#message-search").value = "";
  $("#message-role").value = "all";
  await loadSession(event.target.value);
}));
$("#pricing-model").addEventListener("change", (event) => {
  state.pricingModel = event.target.value;
  state.pricingDirty = false;
  renderPricingControls();
});
$("#pricing-preset").addEventListener("change", (event) => {
  state.pricingDirty = true;
  if (event.target.value === "custom") {
    renderPricingSource({ preset: "custom" });
    return;
  }
  const price = TokenCosts.fromPreset(event.target.value, true);
  $("#pricing-currency").value = price.currency;
  for (const key of ["input", "cached", "write", "output"]) $("#pricing-" + key).value = price[key] ?? "";
  $("#pricing-reference").checked = true;
  renderPricingSource(price);
});
$("#pricing-form").addEventListener("input", (event) => {
  state.pricingDirty = true;
  if (["pricing-input", "pricing-cached", "pricing-write", "pricing-output", "pricing-currency"].includes(event.target.id)) {
    $("#pricing-preset").value = "custom";
    renderPricingSource({ preset: "custom" });
  }
});
$("#pricing-form").addEventListener("submit", (event) => {
  event.preventDefault();
  try {
    const price = readPricingForm();
    state.prices.set(state.pricingModel, price);
    savePricingStorage();
    state.pricingDirty = false;
    refreshPricingViews();
  } catch (error) {
    if (!(error instanceof TypeError)) throw error;
    $("#pricing-notice").textContent = error.message;
    $("#pricing-notice").classList.add("warning");
  }
});
$("#pricing-reset").addEventListener("click", () => {
  state.prices.delete(state.pricingModel);
  savePricingStorage();
  state.pricingDirty = false;
  refreshPricingViews();
});
window.addEventListener("storage", (event) => {
  if (event.key !== TokenCosts.storageKey && event.key !== null) return;
  loadPricing();
  state.pricingNotice = "单价已与其他标签页同步。";
  refreshPricingViews();
});
$("#refresh").addEventListener("click", () => run(refresh));
$("#retry").addEventListener("click", () => run(refresh));
$("#dialog-retry").addEventListener("click", () => run(refresh));
function handleWorkspaceWheel(event) {
  if (event.defaultPrevented || !event.cancelable || event.ctrlKey || event.shiftKey || Math.abs(event.deltaY) <= Math.abs(event.deltaX)) return;
  const panel = event.target.closest(".sequence-panel, .request-inspector");
  if (!panel) return;
  const workspace = $("#request-workspace");
  const body = $(panel.id === "request-inspector" ? "#inspector-body" : "#sequence-body");
  const top = workspace.getBoundingClientRect().top;
  const pageFirst = top > 1;
  const unit = event.deltaMode === 1 ? Number.parseFloat(getComputedStyle(body).lineHeight)
    : event.deltaMode === 2 ? (pageFirst ? workspace.clientHeight : body.clientHeight) : 1;
  const delta = event.deltaY * unit;
  event.preventDefault();
  if (pageFirst) {
    window.scrollBy({ top: delta > 0 ? Math.min(delta, top) : delta, behavior: "instant" });
  } else {
    body.scrollTop += delta;
  }
}
$("#request-workspace").addEventListener("wheel", handleWorkspaceWheel, { passive: false });
$("#return-to-timeline").addEventListener("click", () => {
  $("#timeline").scrollIntoView({ block: "start" });
  $("#timeline > summary").focus({ preventScroll: true });
});
for (const kind of ["statistics", "settings"]) {
  $(`#open-session-${kind}`).addEventListener("click", () => {
    const other = $(`#session-${kind === "statistics" ? "settings" : "statistics"}`);
    if (other.open) other.close();
    const dialog = $(`#session-${kind}`);
    if (!dialog.open) dialog.showModal();
  });
  $(`#close-session-${kind}`).addEventListener("click", () => $(`#session-${kind}`).close());
}
$("#return-to-list").addEventListener("click", () => {
  const row = $(`#round-list [data-round="${state.round}"]`);
  (row || $("#round-search")).focus();
});
$("#round-search").addEventListener("input", (event) => {
  state.roundQuery = event.target.value;
  resetRoundSearch();
  renderRoundList();
  if (searchWords(state.roundQuery).length) {
    roundSearchTimer = setTimeout(() => run(loadRoundSearch), 250);
  }
});
function updateMessageFilters(debounce = false) {
  clearTimeout(historySearchTimer);
  historyController?.abort();
  state.historyVersion++;
  state.historyPage = null;
  state.historyLoading = false;
  state.historyError = "";
  state.historyOffset = 0;
  renderDetail();
  if (state.tab === "history" && state.overview?.history.available) {
    if (debounce) historySearchTimer = setTimeout(() => run(() => loadHistory(0)), 250);
    else run(() => loadHistory(0));
  }
}

$("#message-search").addEventListener("input", (event) => {
  state.messageQuery = event.target.value;
  updateMessageFilters(true);
});
$("#message-role").addEventListener("change", (event) => {
  state.messageRole = event.target.value;
  updateMessageFilters();
});
$("#return-to-request").addEventListener("click", () => run(() => openRound(state.round, "overview")));
$("#round-order").addEventListener("change", (event) => {
  state.roundOrder = event.target.value;
  renderRoundList();
  $("#sequence-body").scrollTop = 0;
});
document.querySelectorAll("[data-list-edge]").forEach((button) => button.addEventListener("click", () => {
  const row = $(`#round-list [data-round]:${button.dataset.listEdge === "start" ? "first-child" : "last-child"}`);
  const target = row || $("#round-search");
  target.scrollIntoView({ block: "start" });
  target.focus({ preventScroll: true });
}));
$("#chart-metrics").addEventListener("click", (event) => {
  const button = event.target.closest("[data-metric]");
  if (!button) return;
  state.metric = button.dataset.metric;
  $("#chart-metrics").querySelectorAll("button").forEach((item) => {
    item.classList.toggle("active", item === button);
    item.setAttribute("aria-pressed", String(item === button));
  });
  renderChart();
});
$("#context-chart").addEventListener("mousemove", (event) => setChartReadout(chartRound(event)));
$("#context-chart").addEventListener("mouseleave", () => setChartReadout());
$("#context-chart").addEventListener("click", (event) => {
  const round = chartRound(event);
  if (round) run(() => openRound(round.id, "diff", true));
});
$("#expand-all").addEventListener("click", () => {
  $("#detail").querySelectorAll("details.message, details.memory-card, details.tool-definition").forEach((item) => { item.open = true; });
});
$("#collapse-all").addEventListener("click", () => {
  $("#detail").querySelectorAll("details.message, details.memory-card, details.tool-definition").forEach((item) => { item.open = false; });
});
document.addEventListener("click", (event) => {
  const round = event.target.closest("[data-round]");
  const jump = event.target.closest("[data-jump]");
  const tab = event.target.closest("[data-tab]");
  const copyButton = event.target.closest("[data-copy]");
  const openTab = event.target.closest("[data-open-tab]");
  const historyPage = event.target.closest("[data-history-offset]");
  const persistent = event.target.closest("[data-persistent-tab]");
  if (round) run(() => openRound(Number(round.dataset.round), "overview", true));
  if (jump && !jump.disabled && jump.dataset.jump) {
    run(() => openRound(Number(jump.dataset.jump), jump.dataset.jumpTab || state.tab, true));
  }
  if (persistent) run(() => openRound(state.round, persistent.dataset.persistentTab, true));
  if (tab) {
    selectTab(tab.dataset.tab);
  }
  if (openTab) selectTab(openTab.dataset.openTab);
  if (historyPage && !historyPage.disabled) run(() => loadHistory(Number(historyPage.dataset.historyOffset)));
  if (copyButton) run(() => copy(copyButton.dataset.copy));
});
document.addEventListener("change", (event) => {
  if (event.target.id === "history-state") {
    state.historyFilter = event.target.value;
    run(() => loadHistory(0));
  }
});
$(".tabs").addEventListener("keydown", (event) => {
  if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
  event.preventDefault();
  const index = tabs.indexOf(state.tab);
  state.tab = event.key === "Home" ? tabs[0] : event.key === "End" ? tabs.at(-1)
    : tabs[(index + (event.key === "ArrowRight" ? 1 : -1) + tabs.length) % tabs.length];
  selectTab(state.tab);
  $(`#tab-${state.tab}`).focus();
});
setInterval(() => {
  if ($("#auto-refresh").checked && !document.hidden) run(refresh);
}, 5000);
loadPricing();
renderDetail();
run(refresh);
