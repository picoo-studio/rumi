import { escapeHTML, markdown, normalizeHistory, createStream, addChunk, fileKind, previewURL, prepareUploads, apiResponse, renamedPath, fetchHistory, configuredModel, modelFilter } from "./protocol.mjs";
import { createChatRenderer, syncChildren } from "./render.mjs";
import { $, api, icon, loadPreference, savePreference, toast, showError, report } from "./shared.mjs";
import { createQAPanel, qaDiscoveryRequest } from "./qa.mjs";

const state = {
  session: null, history: [], live: null, queue: [], remoteBusy: false, sending: false, stopping: false, uploading: false, deleting: false, renaming: false,
  connected: false, ready: false, stopped: false, generation: 0, socket: null, events: null,
  directories: new Map(), expanded: new Set(["."]), changed: new Set(), tabs: [], current: null,
  attachments: [], environmentReferences: [], filesVersion: 0, viewVersion: 0,
  pending: null, uploadProgress: "",
  environmentLoading: false, environmentLoaded: false, environmentSaving: false,
  models: [], model: "", queueBlocked: false,
};
let reconnectTimer, watchTimer, pollTimer, refreshTimer;
let historyLoading = false, pollLoading = false, searchVersion = 0;
let deleteFileTarget, renameFileTarget, fileMenuTarget;
let environment = new Map(), editingEnvironmentKey = null, environmentVersion = 0;
const chatRenderer = createChatRenderer($("chatScroll"));
let historyETag = "", historyResults = new Map(), chatRenderTimer;
const treeRows = new Map(), directoryLoads = new Map(), sortedDirectories = new WeakMap();
const fileCollator = new Intl.Collator("zh-CN");
const selectedSessionID = new URLSearchParams(location.search).get("session");
const qaPanel = createQAPanel({
  $, api, report, toast, sessionURL,
  isBusy: () => !state.ready || state.remoteBusy || state.live !== null || state.sending,
  requestRecovery: (plan, id) => {
    addChatDraft(`继续计划 ${plan} 的用例 ${id}：先 qa_case 读取原始预期和检查点，核对当前状态及未知副作用，采集新观察证据后 qa_reconcile。不要重建计划或自动重放未知结果操作；无法确认时记录阻塞并处理独立项。`);
  },
  requestDiscovery: candidate => addChatDraft(qaDiscoveryRequest(candidate)),
});

function addChatDraft(text) {
  const input = $("chatInput");
  input.value += `${input.value ? "\n" : ""}${text}`;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.focus();
}

function sessionURL(suffix) {
  return `/api/sessions/${encodeURIComponent(state.session.id)}${suffix}`;
}

function attachmentPath(file) {
  return file.path + (file.isDir ? "/" : "");
}

function referenceCount() {
  return state.attachments.length + state.environmentReferences.length;
}

function hasImageAttachment() {
  return state.attachments.some(path => /\.(?:jpe?g|png|gif|webp)$/i.test(path));
}

function updateControls() {
  const busy = state.remoteBusy || state.live !== null || state.sending;
  const changing = state.uploading || state.deleting || state.renaming || state.environmentSaving || state.stopping;
  $("qaButton").disabled = !state.ready;
  qaPanel.controls();
  $("connection").classList.toggle("online", state.connected);
  $("connectionLabel").textContent = state.connected ? "已连接" : "连接中断 · 正在重连";
  $("chatState").textContent = busy ? `正在执行${state.live ? ` · ${state.live.model}` : ""}${state.queue.length ? ` · 已排队 ${state.queue.length} 条` : " · 文件可继续浏览"}` : state.queueBlocked ? "队列已暂停 · 请核对模型配置" : state.connected ? "MAX QA Agent · 智能测试助手" : "正在恢复连接与历史";
  $("fileOperationStatus").textContent = state.uploading ? state.uploadProgress : state.renaming ? "正在重命名…" : state.deleting ? "正在删除文件…" : "";
  $("fileOperationStatus").hidden = !$("fileOperationStatus").textContent;
  $("chatInput").disabled = !state.ready;
  $("sendButton").disabled = !state.connected || !state.ready || changing ||
    (!$("chatInput").value.trim() && !hasImageAttachment());
  $("modelButton").disabled = !state.ready || !state.model;
  if ($("modelButton").disabled) closeModelMenu();
  $("stopButton").hidden = !busy && !state.queue.length;
  $("stopButton").disabled = !state.connected || !state.ready || state.stopping;
  $("uploadButton").disabled = !state.ready || busy || changing;
  $("chatUploadButton").disabled = !state.ready || busy || changing;
  $("uploadFilesButton").disabled = $("uploadFolderButton").disabled = $("uploadButton").disabled;
  $("fileMenuDeleteButton").disabled = $("uploadButton").disabled || !fileMenuTarget;
  $("fileMenuRenameButton").disabled = $("fileMenuDeleteButton").disabled;
  const contextPath = fileMenuTarget ? attachmentPath(fileMenuTarget) : null;
  $("fileMenuAddButton").disabled = $("uploadButton").disabled || !fileMenuTarget ||
    state.attachments.includes(contextPath) || referenceCount() >= 20;
  $("fileMenuAddButton").title = state.attachments.includes(contextPath) ? "已添加到会话"
    : referenceCount() >= 20 ? "每轮最多附带 20 个引用" : "";
  $("confirmDeleteFileButton").disabled = $("uploadButton").disabled;
  $("cancelDeleteFileButton").disabled = state.deleting;
  $("confirmDeleteFileButton").textContent = state.deleting ? "正在删除…" : "确认删除";
  $("deleteFileDialog").setAttribute("aria-busy", String(state.deleting));
  $("confirmRenameFileButton").disabled = $("uploadButton").disabled;
  $("cancelRenameFileButton").disabled = $("renameFileName").disabled = state.renaming;
  $("confirmRenameFileButton").textContent = state.renaming ? "正在重命名…" : "保存";
  $("renameFileDialog").setAttribute("aria-busy", String(state.renaming));
  $("environmentButton").disabled = !state.ready || state.environmentSaving;
  const environmentPending = state.environmentLoading || state.environmentSaving;
  $("environmentDialog").setAttribute("aria-busy", String(environmentPending));
  $("environmentEditDialog").setAttribute("aria-busy", String(state.environmentSaving));
  $("saveEnvironmentButton").disabled = $("uploadButton").disabled || !state.environmentLoaded || environmentPending;
  $("saveEnvironmentButton").textContent = state.environmentSaving ? "正在保存…" : editingEnvironmentKey === null ? "添加" : "保存修改";
  $("newEnvironmentButton").disabled = $("saveEnvironmentButton").disabled;
  $("environmentName").disabled = $("environmentValue").disabled = environmentPending || !state.environmentLoaded;
  $("closeEnvironmentButton").disabled = $("cancelEnvironmentEditButton").disabled = state.environmentSaving;
  $("environmentStatus").textContent = state.environmentLoading ? "正在读取…" : busy ? "本轮完成后可修改或带入聊天" : state.environmentLoaded && !environment.size ? "还没有环境变量，点击右上角新增。" : "";
  $("environmentStatus").hidden = !$("environmentStatus").textContent;
  for (const button of $("environmentList").querySelectorAll("button")) {
    const added = state.environmentReferences.includes(button.dataset.key);
    const reference = button.dataset.action === "reference";
    button.disabled = $("saveEnvironmentButton").disabled || (reference && (added || referenceCount() >= 20));
    if (reference) {
      button.textContent = added ? "已添加" : "带入聊天";
      button.title = added ? "已添加到会话" : referenceCount() >= 20 ? "每轮最多附带 20 个引用" : `添加 \${${button.dataset.key}} 引用，不包含真实值`;
    }
  }
  if ($("uploadButton").disabled) { closeUploadMenu(); closeFileMenu(); }
  $("sendHint").textContent = state.queueBlocked ? "队列模型已移除 · 停止可清空队列" : busy
    ? `Enter 加入队列${state.queue.length ? ` · 已排队 ${state.queue.length} 条` : ""} · 停止会清空队列`
    : "Enter 发送 · Shift + Enter 换行";
}

function closeModelMenu(focus = false) {
  $("modelMenu").hidden = true;
  $("modelButton").setAttribute("aria-expanded", "false");
  if (focus) $("modelButton").focus();
}

function filteredModels() {
  return modelFilter(state.models, $("modelSearch").value);
}

function renderModels() {
  $("modelLabel").textContent = state.model;
  $("modelButton").setAttribute("aria-label", `切换模型，当前 ${state.model}`);
  $("modelButton").title = `${state.model} · 仅影响新发送或新入队的消息，不改变当前任务和已排队消息`;
  const menu = $("modelMenu");
  for (const option of menu.querySelectorAll(".model-option")) option.remove();
  const anchor = $("modelSearchEmpty");
  const models = filteredModels();
  anchor.hidden = models.length > 0;
  for (const model of models) {
    const option = document.createElement("button");
    option.type = "button";
    option.className = "model-option";
    option.dataset.model = model;
    option.setAttribute("role", "option");
    option.setAttribute("aria-label", model);
    option.setAttribute("aria-selected", String(model === state.model));
    const name = document.createElement("span");
    name.className = "model-option-name";
    name.textContent = model;
    option.append(name);
    if (model === state.models[0]) {
      const tag = document.createElement("small");
      tag.textContent = "默认";
      tag.setAttribute("aria-hidden", "true");
      option.append(tag);
    }
    if (model === state.model) option.insertAdjacentHTML("beforeend", icon("check"));
    menu.insertBefore(option, anchor);
  }
}

// 网关（magpie）的模型清单是实时的：每次打开菜单都同步一次，
// 这样供应商侧新增/删除模型不用改配置、不用重启。
async function syncGatewayModels() {
  try {
    const result = await api("/api/models");
    const models = [...new Set(Array.isArray(result?.models) ? result.models : [])];
    if (!models.length) return false;
    state.models = models;
    return true;
  } catch (error) {
    console.warn("刷新模型清单失败，继续使用本地清单", error);
    return false;
  }
}

async function refreshModels() {
  if (!(await syncGatewayModels())) return;
  if (!state.models.includes(state.model)) {
    state.model = state.models[0];
    if (state.session) savePreference(`model:${state.session.id}`, state.model);
    toast("模型清单已更新，原模型已不可用，已切换为当前默认模型。");
  }
  renderModels();
}

function openModelMenu() {
  if ($("modelButton").disabled) return;
  if (!$("modelMenu").hidden) { closeModelMenu(true); return; }
  const menu = $("modelMenu");
  renderModels();
  refreshModels();
  menu.hidden = false;
  const button = $("modelButton").getBoundingClientRect();
  const bounds = menu.getBoundingClientRect();
  menu.style.left = `${Math.max(8, Math.min(innerWidth - bounds.width - 8, button.right - bounds.width))}px`;
  menu.style.top = `${Math.max(8, button.top - bounds.height - 8)}px`;
  $("modelButton").setAttribute("aria-expanded", "true");
  $("modelSearch").focus();
}

function renderEnvironment() {
  const list = $("environmentList");
  list.replaceChildren();
  for (const key of [...environment.keys()].sort((a, b) => a.localeCompare(b))) {
    const row = document.createElement("div");
    row.className = "environment-row";
    const name = document.createElement("span");
    name.className = "environment-key";
    name.textContent = key;
    const actions = document.createElement("div");
    actions.className = "environment-row-actions";
    for (const action of ["reference", "edit"]) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "cancel-session-button";
      button.dataset.key = key;
      button.dataset.action = action;
      button.textContent = action === "reference" ? "带入聊天" : "编辑";
      button.setAttribute("aria-label", `${button.textContent} ${key}`);
      button.addEventListener("click", report(() => action === "reference" ? addEnvironmentReference(key) : openEnvironmentEditor(key)));
      actions.append(button);
    }
    row.append(name, actions);
    list.append(row);
  }
}

function openEnvironmentEditor(key = null) {
  if ($("newEnvironmentButton").disabled) throw new Error("请等待当前操作完成后修改环境变量");
  if (key !== null && !environment.has(key)) throw new Error("环境变量不存在");
  editingEnvironmentKey = key;
  $("environmentEditTitle").textContent = key === null ? "新增环境变量" : "编辑环境变量";
  $("environmentName").value = key ?? "";
  $("environmentName").readOnly = key !== null;
  $("environmentValue").value = key === null ? "" : environment.get(key);
  $("environmentName").setCustomValidity("");
  $("environmentValue").setCustomValidity("");
  $("environmentEditError").hidden = true;
  $("environmentEditDialog").showModal();
  updateControls();
  $(key === null ? "environmentName" : "environmentValue").focus();
}

function closeEnvironmentEditor() {
  if (state.environmentSaving) return;
  const key = editingEnvironmentKey;
  const wasOpen = $("environmentEditDialog").open;
  $("environmentEditDialog").close();
  editingEnvironmentKey = null;
  $("environmentForm").reset();
  $("environmentName").readOnly = false;
  $("environmentName").setCustomValidity("");
  $("environmentValue").setCustomValidity("");
  $("environmentEditError").textContent = "";
  $("environmentEditError").hidden = true;
  updateControls();
  if (wasOpen && $("environmentDialog").open) {
    const edit = [...$("environmentList").querySelectorAll('[data-action="edit"]')].find(button => button.dataset.key === key);
    (edit ?? $("newEnvironmentButton")).focus();
  }
}

function showEnvironmentError(error, id = "environmentError") {
  console.error(error);
  $(id).textContent = error.message || String(error);
  $(id).hidden = false;
}

async function openEnvironment() {
  const version = ++environmentVersion;
  environment.clear();
  editingEnvironmentKey = null;
  state.environmentLoading = true;
  state.environmentLoaded = false;
  $("environmentForm").reset();
  $("environmentName").readOnly = false;
  $("environmentName").setCustomValidity("");
  $("environmentValue").setCustomValidity("");
  $("environmentError").hidden = true;
  renderEnvironment();
  $("environmentDialog").showModal();
  updateControls();
  try {
    const values = await api(sessionURL("/env"));
    if (version !== environmentVersion || !$("environmentDialog").open) return;
    environment = new Map(Object.entries(values));
    state.environmentLoaded = true;
    renderEnvironment();
  } catch (error) {
    if (version === environmentVersion && $("environmentDialog").open) showEnvironmentError(error);
  } finally {
    if (version === environmentVersion) {
      state.environmentLoading = false;
      updateControls();
      if (state.environmentLoaded && $("environmentDialog").open) $("closeEnvironmentButton").focus();
    }
  }
}

function closeEnvironment() {
  if (state.environmentSaving) return;
  closeEnvironmentEditor();
  $("environmentDialog").close();
  ++environmentVersion;
  environment.clear();
  editingEnvironmentKey = null;
  state.environmentLoaded = state.environmentLoading = false;
  $("environmentForm").reset();
  $("environmentList").replaceChildren();
  $("environmentError").textContent = "";
  $("environmentError").hidden = true;
  updateControls();
}

function addEnvironmentReference(key) {
  if ($("saveEnvironmentButton").disabled || !environment.has(key)) throw new Error("请等待当前操作完成后添加环境变量引用");
  if (state.environmentReferences.includes(key)) return;
  if (referenceCount() >= 20) throw new Error("每轮最多附带 20 个引用");
  state.environmentReferences.push(key);
  renderAttachments();
  updateControls();
}

async function saveEnvironment() {
  if (state.environmentSaving) return;
  if ($("saveEnvironmentButton").disabled) throw new Error("请等待当前操作完成后保存环境变量");
  const editing = editingEnvironmentKey !== null;
  const name = editing ? editingEnvironmentKey : $("environmentName").value.trim();
  const value = $("environmentValue").value;
  if (!name || /[${}=\0]/.test(name) || name === "SESSION_DIR" || name === "SESSION_USER_DIR") {
    $("environmentName").setCustomValidity("请输入有效变量名，不能使用保留名称或包含 $、{、}、=、空字符");
    $("environmentName").reportValidity();
    return;
  }
  if (!editing && environment.has(name)) {
    $("environmentName").setCustomValidity("变量名已存在，请选择该变量进行编辑");
    $("environmentName").reportValidity();
    return;
  }
  if (!value || value.includes("\0")) {
    $("environmentValue").setCustomValidity("变量值不能为空或包含空字符");
    $("environmentValue").reportValidity();
    return;
  }
  state.environmentSaving = true;
  $("environmentEditError").hidden = true;
  updateControls();
  let saved = false;
  try {
    const values = await api(sessionURL("/env"), {
      method: "PATCH", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ [name]: value }),
    });
    environment = new Map(Object.entries(values));
    renderEnvironment();
    saved = true;
    toast(editing ? "环境变量已更新" : "环境变量已添加");
  } catch (error) {
    showEnvironmentError(error, "environmentEditError");
  } finally {
    state.environmentSaving = false;
    if (saved) closeEnvironmentEditor();
    updateControls();
  }
}

function renderChat() {
  clearTimeout(chatRenderTimer);
  chatRenderTimer = undefined;
  const messages = state.history.filter(message => message.role !== "tool");
  if (state.live) {
    messages.push({ id: `live:${state.live.id}:user`, role: "user", text: state.live.input, context: state.live.context });
    for (const [index, segment] of state.live.stream.segments.entries()) {
      if (segment.text || segment.tools.length) messages.push({ id: `stream:${state.live.id}:${index}`, role: "assistant", text: segment.text, tools: segment.tools });
    }
  }
  chatRenderer.render(messages, historyResults, state.live ? "local" : state.remoteBusy ? "remote" : "");
}

function scheduleChatRender() {
  if (chatRenderTimer !== undefined) return;
  chatRenderTimer = setTimeout(renderChat, 16);
}

function savePending(request) {
  state.pending = request;
  try {
    const key = `max-harness:pending:${state.session.id}`;
    if (request) sessionStorage.setItem(key, JSON.stringify(request));
    else sessionStorage.removeItem(key);
  } catch (error) { console.warn("无法保存待确认提交", error); }
}

function saveQueue() {
  try {
    const key = `max-harness:queue:${state.session.id}`;
    if (state.queue.length) sessionStorage.setItem(key, JSON.stringify(state.queue));
    else sessionStorage.removeItem(key);
  } catch (error) {
    console.warn("无法保存排队消息", error);
    toast("排队消息无法保存到当前标签页");
  }
}

function restoreQueue() {
  state.queueBlocked = false;
  try {
    const raw = sessionStorage.getItem(`max-harness:queue:${state.session.id}`);
    const queue = raw ? JSON.parse(raw) : [];
    state.queue = Array.isArray(queue) ? queue.filter(request =>
      request && typeof request.id === "string" && typeof request.input === "string" &&
      Array.isArray(request.attachments) && Array.isArray(request.environment)
    ) : [];
  } catch (error) {
    console.warn("无法恢复排队消息", error);
    state.queue = [];
    toast("排队消息记录无法读取，已清空");
  }
}

function restorePending() {
  try {
    const raw = sessionStorage.getItem(`max-harness:pending:${state.session.id}`);
    const pending = raw ? JSON.parse(raw) : null;
    state.pending = pending && typeof pending.input === "string" && Number.isFinite(pending.submittedAt) ? pending : null;
  } catch (error) { console.warn("无法恢复待确认提交", error); toast("待确认提交记录无法读取，请核对聊天历史后发送"); }
}

function reconcilePending() {
  if (!state.pending) return;
  const saved = state.history.some(message => message.role === "user" &&
    message.text === state.pending.input && message.timestamp >= state.pending.submittedAt);
  if (!saved) return;
  if ($("chatInput").value === state.pending.input) {
    $("chatInput").value = "";
    savePreference(`draft:${state.session.id}`, "");
  }
  savePending(null);
}

async function refreshHistory() {
  if (!state.session || historyLoading) return;
  historyLoading = true;
  const generation = state.generation;
  try {
    const { entries, etag } = await fetchHistory(sessionURL("/messages"), historyETag);
    if (generation !== state.generation) return;
    // A local stream is rendered separately until its final history is loaded.
    if (!state.live) {
      if (entries !== null) {
        state.history = normalizeHistory(entries);
        historyResults = new Map(state.history.filter(message => message.role === "tool").map(message => [message.toolCallID, message.text]));
        historyETag = etag;
      }
      reconcilePending();
      renderChat();
    }
  } finally { historyLoading = false; }
}

async function pollState() {
  if (!state.session || pollLoading || state.stopped) return;
  pollLoading = true;
  try {
    const sessions = await api("/api/sessions");
    const session = sessions.find(item => item.id === state.session.id);
    if (!session) throw new Error("当前会话不存在，请重新打开工作台");
    if (session.state === "closed") {
      state.ready = false;
      updateControls();
      await openWorkspace();
      return;
    }
    state.remoteBusy = session.state === "running";
    if (!state.live && !state.sending) await refreshHistory();
    updateControls();
    await qaPanel.refresh();
    drainQueue();
  } finally { pollLoading = false; }
}

function socketAddress(endpoint) {
  return `${location.protocol === "https:" ? "wss:" : "ws:"}//${location.host}${sessionURL(endpoint)}`;
}

function connectChat(generation) {
  if (state.stopped || generation !== state.generation) return;
  const socket = new WebSocket(socketAddress("/ws"));
  state.socket = socket;
  socket.addEventListener("open", report(async () => {
    if (generation !== state.generation) return;
    await pollState();
    state.connected = true;
    updateControls();
    drainQueue();
  }));
  socket.addEventListener("message", report(async event => {
    if (generation !== state.generation) return;
    const data = JSON.parse(event.data);
    if (data.type === "started" && state.live?.id === data.id) {
      state.sending = false;
      state.remoteBusy = true;
      if ($("chatInput").value === state.live.input) {
        $("chatInput").value = "";
        savePreference(`draft:${state.session.id}`, "");
      }
      savePending(null);
      state.attachments = [];
      state.environmentReferences = [];
      renderAttachments();
    } else if (data.type === "chunk" && state.live?.id === data.id) {
      addChunk(state.live.stream, data.chunk);
      scheduleChatRender();
      return;
    } else if (data.type === "done" || data.type === "error" || data.type === "stopped") {
      if (data.id && state.live && state.live.id !== data.id) return;
      clearTimeout(chatRenderTimer);
      chatRenderTimer = undefined;
      state.live = null;
      state.sending = false;
      state.stopping = false;
      state.remoteBusy = data.status === 409;
      savePending(null);
      if (data.type === "error") showError(new Error(data.error || "会话执行失败"));
      if (data.type === "stopped") toast("当前任务已停止");
      await refreshHistory();
      await refreshFiles();
      await pollState();
      drainQueue();
    }
    updateControls();
  }));
  socket.addEventListener("close", () => {
    if (generation !== state.generation || state.stopped) return;
    state.connected = false;
    clearTimeout(chatRenderTimer);
    chatRenderTimer = undefined;
    state.live = null;
    state.sending = false;
    state.stopping = false;
    updateControls();
    toast("连接已断开，正在从历史恢复；不会自动重复提交");
    clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(() => connectChat(generation), 1500);
  });
  socket.addEventListener("error", () => {
    if (generation === state.generation) $("connectionLabel").textContent = "连接失败 · 正在重连";
  });
}

function connectFiles(generation) {
  if (state.stopped || generation !== state.generation) return;
  const socket = new WebSocket(socketAddress("/events"));
  state.events = socket;
  socket.addEventListener("message", report(async event => {
    if (generation !== state.generation) return;
    const data = JSON.parse(event.data);
    if (data.type === "ready") {
      $("watchDot").classList.add("online");
      $("watchState").textContent = "文件变更实时同步";
      await refreshFiles();
    } else if (data.type === "files_changed") {
      state.changed.add(data.path);
      clearTimeout(refreshTimer);
      refreshTimer = setTimeout(report(refreshFiles), 180);
    } else if (data.type === "error") {
      showError(new Error(`文件监听：${data.error}`));
      socket.close();
    }
  }));
  socket.addEventListener("close", () => {
    if (generation !== state.generation || state.stopped) return;
    $("watchDot").classList.remove("online");
    $("watchState").textContent = "文件监听重连中";
    clearTimeout(watchTimer);
    watchTimer = setTimeout(() => connectFiles(generation), 2000);
  });
}

async function directory(path) {
  return api(sessionURL(`/files?path=${encodeURIComponent(path)}`));
}

async function refreshFiles() {
  if (!state.session || state.renaming) return;
  const version = ++state.filesVersion;
  const generation = state.generation;
  for (const path of state.directories.keys()) {
    if (!state.expanded.has(path)) state.directories.delete(path);
  }
  const paths = [".", ...[...state.expanded].filter(path => path !== ".")];
  const [entries, { count }] = await Promise.all([Promise.all(paths.map(async path => {
    try { return [path, await directory(path)]; }
    catch (error) {
      if (error.status === 404 && path !== ".") return [path, null];
      throw error;
    }
  })), api(sessionURL("/files/count"))]);
  if (version !== state.filesVersion || generation !== state.generation) return;
  $("fileCount").textContent = `共 ${count} 个文件`;
  for (const [path, files] of entries) {
    if (files === null) { state.expanded.delete(path); state.directories.delete(path); }
    else state.directories.set(path, files);
  }
  if ($("fileSearch").value.trim()) await searchFiles();
  else renderTree();
  if (state.current) await openFile(state.current, true);
}

function sortedFiles(files) {
  let sorted = sortedDirectories.get(files);
  if (!sorted) {
    sorted = [...files].sort((a, b) => Number(b.isDir) - Number(a.isDir) || fileCollator.compare(a.name, b.name));
    sortedDirectories.set(files, sorted);
  }
  return sorted;
}

function loadDirectory(path) {
  const generation = state.generation, version = state.filesVersion;
  const pending = directoryLoads.get(path);
  if (pending?.generation === generation && pending.version === version) return pending.promise;
  const record = { generation, version };
  const request = directory(path).then(files => {
    if (generation === state.generation && version === state.filesVersion && !state.renaming) {
      state.directories.set(path, files);
      if (state.expanded.has(path) && !$("fileSearch").value.trim()) renderTree();
    }
    return files;
  }).finally(() => {
    if (directoryLoads.get(path) === record) directoryLoads.delete(path);
  });
  record.promise = request;
  directoryLoads.set(path, record);
  return request;
}

function treeButton(file, depth, searching = false) {
  let row = treeRows.get(file.path);
  if (!row) {
    const button = document.createElement("button");
    row = { button, file };
    treeRows.set(file.path, row);
    button.type = "button";
    button.dataset.path = file.path;
    button.setAttribute("aria-haspopup", "menu");
    button.addEventListener("click", report(async () => {
      const current = row.file;
      if (!current.isDir) return openFile(current.path);
      const generation = state.generation;
      const opening = !state.expanded.has(current.path);
      if (opening) state.expanded.add(current.path);
      else state.expanded.delete(current.path);
      renderTree();
      savePreference(`expanded:${state.session.id}`, JSON.stringify([...state.expanded]));
      if (!opening || state.directories.has(current.path)) return;
      const version = state.filesVersion;
      try { await loadDirectory(current.path); }
      catch (error) {
        if (generation !== state.generation || version !== state.filesVersion) return;
        if (!state.directories.has(current.path)) state.expanded.delete(current.path);
        renderTree();
        savePreference(`expanded:${state.session.id}`, JSON.stringify([...state.expanded]));
        throw error;
      }
    }));
    button.addEventListener("contextmenu", event => {
      event.preventDefault();
      openFileMenu(row.file, event.clientX, event.clientY);
    });
    button.addEventListener("keydown", event => {
      if (event.key === "ContextMenu" || (event.shiftKey && event.key === "F10")) {
        event.preventDefault();
        const bounds = button.getBoundingClientRect();
        openFileMenu(row.file, Math.max(8, bounds.left), bounds.bottom);
      }
    });
  }
  row.file = file;
  const { button } = row;
  const signature = JSON.stringify([file.name, file.isDir, depth, searching, state.current === file.path, state.expanded.has(file.path), state.changed.has(file.path), state.directories.has(file.path)]);
  if (row.signature !== signature) {
    button.className = `tree-row${state.current === file.path ? " active" : ""}`;
    button.style.paddingLeft = `${8 + depth * 14}px`;
    button.title = file.path;
    const chevron = file.isDir ? (state.expanded.has(file.path) ? "⌄" : "›") : "";
    button.innerHTML = `<span class="chevron">${chevron}</span>${icon(file.isDir ? "folder" : "file")}<span class="tree-name">${escapeHTML(searching ? file.path : file.name)}</span>${state.changed.has(file.path) ? '<i class="changed-dot"></i>' : ""}`;
    if (file.isDir) {
      button.setAttribute("aria-expanded", String(state.expanded.has(file.path)));
      button.setAttribute("aria-busy", String(state.expanded.has(file.path) && !state.directories.has(file.path)));
    } else {
      button.removeAttribute("aria-expanded");
      button.removeAttribute("aria-busy");
    }
    row.signature = signature;
  }
  return button;
}

function setTreeRows(buttons) {
  syncChildren($("fileTree"), buttons);
  const paths = new Set(buttons.map(button => button.dataset.path));
  for (const path of treeRows.keys()) if (!paths.has(path)) treeRows.delete(path);
}

function renderTree() {
  const buttons = [];
  function append(path, depth) {
    for (const file of sortedFiles(state.directories.get(path) ?? [])) {
      buttons.push(treeButton(file, depth));
      if (file.isDir && state.expanded.has(file.path)) append(file.path, depth + 1);
    }
  }
  append(".", 0);
  setTreeRows(buttons);
}

async function searchFiles() {
  const version = ++searchVersion;
  const query = $("fileSearch").value.trim().toLocaleLowerCase();
  if (!query) { renderTree(); return; }
  const matches = [];
  const queue = ["."];
  let examined = 0;
  while (queue.length) {
    const path = queue.shift();
    let files;
    try { files = await directory(path); }
    catch (error) {
      if (version !== searchVersion) return;
      throw error;
    }
    if (version !== searchVersion) return;
    for (const file of files) {
      if (++examined > 10000) throw new Error("文件过多，请展开目标目录后浏览；搜索上限为 10000 项");
      if (file.path.toLocaleLowerCase().includes(query)) matches.push(file);
      if (file.isDir) queue.push(file.path);
    }
  }
  setTreeRows(matches.map(file => treeButton(file, 0, true)));
  if (!matches.length) $("fileTree").textContent = "没有匹配的文件";
}

function renderTabs() {
  $("editorTabs").replaceChildren();
  for (const path of state.tabs) {
    const tab = document.createElement("div");
    tab.className = `editor-tab${path === state.current ? " active" : ""}`;
    tab.innerHTML = `${icon("code")}<span></span>`;
    tab.title = path;
    const select = tab.querySelector("span");
    select.textContent = path.split("/").at(-1);
    select.tabIndex = 0;
    select.setAttribute("role", "button");
    select.addEventListener("click", report(() => openFile(path)));
    select.addEventListener("keydown", report(event => { if (event.key === "Enter") return openFile(path); }));
    const close = document.createElement("button");
    close.className = "tab-close";
    close.textContent = "×";
    close.setAttribute("aria-label", `关闭 ${path}`);
    close.addEventListener("click", report(async () => {
      const index = state.tabs.indexOf(path);
      state.tabs.splice(index, 1);
      try {
        if (state.current === path) {
          state.current = null;
          if (state.tabs.length) await openFile(state.tabs[Math.min(index, state.tabs.length - 1)]);
        }
      } finally {
        if (!state.current) clearCurrentFile();
        saveTabs();
        renderTabs();
        renderTree();
        updateControls();
      }
    }));
    tab.append(close);
    $("editorTabs").append(tab);
  }
}

function saveTabs() {
  savePreference(`tabs:${state.session.id}`, JSON.stringify(state.tabs));
  savePreference(`file:${state.session.id}`, state.current ?? "");
}

function clearCurrentFile() {
  state.current = null;
  $("fileView").hidden = true;
  $("fileView").replaceChildren();
  closePreview(false);
}

async function deleteFile() {
  if (!deleteFileTarget || state.deleting) return;
  if ($("uploadButton").disabled) throw new Error("请等待当前操作完成后删除");
  const target = deleteFileTarget;
  let deleted = false;
  state.deleting = true;
  $("deleteFileError").hidden = true;
  updateControls();
  try {
    await api(sessionURL(`/files?path=${encodeURIComponent(target.path)}`), { method: "DELETE" });
    deleted = true;
    ++state.viewVersion;
    ++state.filesVersion;
    ++searchVersion;
    const removed = path => path === target.path || path.startsWith(`${target.path}/`);
    const currentRemoved = state.current && removed(state.current);
    state.tabs = state.tabs.filter(path => !removed(path));
    state.attachments = state.attachments.filter(path => !removed(path));
    for (const paths of [state.expanded, state.changed]) {
      for (const path of paths) if (removed(path)) paths.delete(path);
    }
    for (const [path, files] of state.directories) {
      if (removed(path)) state.directories.delete(path);
      else state.directories.set(path, files.filter(file => !removed(file.path)));
    }
    if (currentRemoved) clearCurrentFile();
    saveTabs();
    savePreference(`expanded:${state.session.id}`, JSON.stringify([...state.expanded]));
    renderTabs();
    renderAttachments();
    if (!$("fileSearch").value.trim()) renderTree();
    else {
      for (const row of $("fileTree").querySelectorAll(".tree-row")) {
        if (removed(row.dataset.path)) row.remove();
      }
    }
    $("deleteFileDialog").close();
    toast(target.isDir ? "文件夹已删除" : "文件已删除");
    await refreshFiles();
  } catch (error) {
    if (deleted) {
      $("deleteFileDialog").close();
      showError(new Error(`已删除，但刷新文件列表失败：${error.message}`, { cause: error }));
    } else {
      console.error(error);
      $("deleteFileError").textContent = error.message || String(error);
      $("deleteFileError").hidden = false;
    }
  } finally {
    state.deleting = false;
    updateControls();
  }
}

async function renameFile() {
  if (!renameFileTarget || state.renaming) return;
  if ($("uploadButton").disabled) throw new Error("请等待当前操作完成后重命名");
  const target = renameFileTarget;
  const name = $("renameFileName").value.trim();
  if (!name || name === "." || name === ".." || /[/\\\0]/.test(name)) {
    $("renameFileName").setCustomValidity("请输入有效名称，不能包含路径分隔符");
    $("renameFileName").reportValidity();
    return;
  }
  const path = target.path.slice(0, target.path.lastIndexOf("/") + 1) + name;
  const rename = value => renamedPath(value, target.path, path);
  let renamed = false;
  state.renaming = true;
  ++state.filesVersion;
  ++state.viewVersion;
  ++searchVersion;
  clearTimeout(refreshTimer);
  $("renameFileError").hidden = true;
  updateControls();
  try {
    await api(sessionURL(`/files?path=${encodeURIComponent(target.path)}`), {
      method: "PATCH", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name }),
    });
    renamed = true;
    state.tabs = state.tabs.map(rename);
    state.attachments = state.attachments.map(rename);
    state.expanded = new Set([...state.expanded].map(rename));
    state.changed = new Set([...state.changed].map(rename));
    state.current = state.current ? rename(state.current) : null;
    state.directories = new Map([...state.directories].map(([directoryPath, files]) => [
      rename(directoryPath), files.map(file => {
        const newPath = rename(file.path);
        return newPath === file.path ? file : { ...file, path: newPath, name: file.path === target.path ? name : file.name };
      }),
    ]));
    saveTabs();
    savePreference(`expanded:${state.session.id}`, JSON.stringify([...state.expanded]));
    renderTabs();
    renderAttachments();
    if (!$("fileSearch").value.trim()) renderTree();
    $("renameFileDialog").close();
    toast("已重命名");
  } catch (error) {
    if (renamed) {
      $("renameFileDialog").close();
      showError(new Error(`已重命名，但更新界面失败：${error.message}`, { cause: error }));
    } else {
      console.error(error);
      $("renameFileError").textContent = error.message || String(error);
      $("renameFileError").hidden = false;
    }
  } finally {
    state.renaming = false;
    updateControls();
  }
  try { await refreshFiles(); }
  catch (error) {
    showError(new Error(`${renamed ? "已重命名，但" : ""}刷新文件列表失败：${error.message}`, { cause: error }));
  }
}

function renderFile(data) {
  const view = $("fileView");
  view.replaceChildren();
  const kind = fileKind(data.path);
  if (data.binary) {
    view.innerHTML = '<div class="unsupported">此文件为二进制文件或超过 2 MiB，不在界面中展开。<br><a>下载文件</a></div>';
    view.querySelector("a").href = sessionURL(`/file?path=${encodeURIComponent(data.path)}`);
    return;
  }
  if (kind === "image") {
    const image = document.createElement("img");
    image.alt = data.path;
    image.src = previewURL(state.session.id, data.path) + `?v=${Date.now()}`;
    image.addEventListener("error", () => {
      if (!state.renaming && state.current === data.path && image.isConnected) showError(new Error(`无法预览图片：${data.path}`));
    });
    const container = document.createElement("div");
    container.className = "media-view";
    container.append(image);
    view.append(container);
  } else if (kind === "html") {
    const frame = document.createElement("iframe");
    frame.className = "html-preview";
    frame.title = `HTML 只读预览：${data.path}`;
    frame.setAttribute("sandbox", "");
    frame.src = previewURL(state.session.id, data.path) + `?v=${Date.now()}`;
    view.append(frame);
  } else if (kind === "markdown") {
    const article = document.createElement("article");
    article.className = "markdown";
    article.innerHTML = markdown(data.text);
    view.append(article);
  } else {
    const source = document.createElement("div");
    source.className = "source-view";
    const lines = data.text.split("\n");
    for (const line of lines.slice(0, 10000)) {
      const row = document.createElement("div");
      row.className = "source-line";
      const code = document.createElement("code");
      code.textContent = line;
      row.append(code);
      source.append(row);
    }
    view.append(source);
    if (lines.length > 10000) {
      const notice = document.createElement("p");
      notice.className = "preview-notice";
      notice.textContent = "仅显示前 10000 行，请下载文件查看完整内容。";
      view.append(notice);
    }
  }
}

async function openFile(path, refresh = false) {
  const version = ++state.viewVersion;
  const kind = fileKind(path);
  let data;
  try {
    if (kind === "image") {
      data = { path, text: "" };
    } else {
      const response = await apiResponse(sessionURL(`/file?path=${encodeURIComponent(path)}`), { cache: "no-store" });
      if (Number(response.headers.get("content-length")) > 2 * 1024 * 1024) {
        await response.body?.cancel();
        data = { path, binary: true };
      }
      else {
        const bytes = new Uint8Array(await response.arrayBuffer());
        data = bytes.includes(0) ? { path, binary: true } : { path, text: new TextDecoder().decode(bytes) };
      }
    }
  } catch (error) {
    if (version !== state.viewVersion) return;
    if (error.status === 404) {
      state.tabs = state.tabs.filter(item => item !== path);
      if (!state.current || state.current === path) clearCurrentFile();
      saveTabs();
      renderTabs();
      if (!$("fileSearch").value.trim()) renderTree();
      updateControls();
      if (refresh) {
        toast("文件已被删除或移动，请重新选择");
        return;
      }
    }
    throw error;
  }
  if (version !== state.viewVersion) return;
  if (!refresh) $("workarea").classList.remove("preview-closed");
  state.current = path;
  if (!state.tabs.includes(path)) state.tabs.push(path);
  state.changed.delete(path);
  $("fileView").hidden = false;
  renderFile(data);
  renderTabs();
  if (!$("fileSearch").value.trim()) renderTree();
  saveTabs();
  updateControls();
}

function renderAttachments() {
  $("attachments").replaceChildren();
  const references = [
    ...state.attachments.map(path => ({ label: path, remove: () => { state.attachments = state.attachments.filter(item => item !== path); } })),
    ...state.environmentReferences.map(key => ({ label: `\${${key}}`, remove: () => { state.environmentReferences = state.environmentReferences.filter(item => item !== key); } })),
  ];
  for (const reference of references) {
    const chip = document.createElement("span");
    chip.className = "attachment";
    chip.textContent = reference.label + " ";
    const remove = document.createElement("button");
    remove.type = "button";
    remove.textContent = "×";
    remove.setAttribute("aria-label", `移除引用 ${reference.label}`);
    remove.addEventListener("click", () => { reference.remove(); renderAttachments(); updateControls(); });
    chip.append(remove);
    $("attachments").append(chip);
  }
}

function confirmUploadOverwrite(name, folder) {
  const dialog = $("overwriteFolderDialog");
  $("overwriteFolderTitle").textContent = `覆盖同名${folder ? "文件夹" : "文件"}？`;
  $("overwriteFolderName").textContent = name;
  $("overwriteFolderDescription").textContent = folder
    ? "工作区中已存在同名文件夹。继续上传将合并目录并覆盖同路径文件，其他已有文件保留。覆盖无法撤销。"
    : "工作区中已存在同名文件。继续上传将替换该文件内容，覆盖无法撤销。";
  dialog.returnValue = "cancel";
  dialog.showModal();
  return new Promise(resolve => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "overwrite"), { once: true });
  });
}

async function uploadFiles(files, folder = false, attachToChat = false) {
  const input = $(folder ? "folderUpload" : attachToChat ? "chatFileUpload" : "fileUpload");
  if (!files.length) {
    if (folder) toast("文件夹中没有可上传的文件");
    return;
  }
  let completed = 0;
  const label = folder ? "文件夹" : "文件";
  let started = false;
  try {
    if (!state.ready || state.uploading || state.deleting || state.renaming || state.environmentSaving) throw new Error("请等待当前操作完成后上传");
    if (state.remoteBusy || state.live || state.sending) throw new Error("请等待本轮执行完成后上传");
    const entries = prepareUploads(files, folder);
    const newReferences = attachToChat ? entries.map(({ path }) => path).filter(path => !state.attachments.includes(path)) : [];
    if (referenceCount() + newReferences.length > 20) throw new Error("每轮最多附带 20 个文件或环境变量引用");
    const folderRoot = folder ? entries[0].path.split("/")[0] : null;
    const progress = () => {
      state.uploadProgress = `正在上传${label} · ${completed}/${entries.length}`;
      updateControls();
    };
    started = true;
    state.uploading = true;
    progress();
    if (folder) {
      try {
        await api(sessionURL(`/files?path=${encodeURIComponent(folderRoot)}&directory=true`), {
          method: "PUT", headers: { "If-None-Match": "*" },
        });
      } catch (error) {
        if (error.status !== 412) throw error;
        await api(sessionURL(`/files?path=${encodeURIComponent(folderRoot)}`));
        state.uploadProgress = "等待确认覆盖文件夹";
        updateControls();
        if (!await confirmUploadOverwrite(folderRoot, true)) {
          toast("已取消上传");
          return;
        }
        progress();
      }
    }
    for (const { file, path } of entries) {
      const url = sessionURL(`/files?path=${encodeURIComponent(path)}`);
      try {
        await api(url, { method: "PUT", body: file, headers: folder ? {} : { "If-None-Match": "*" } });
      } catch (error) {
        if (folder || error.status !== 412) throw error;
        const existing = (await directory(".")).find(entry => entry.path === path);
        if (existing?.isDir) throw new Error(`同名路径是文件夹，不能用文件覆盖：${path}`);
        state.uploadProgress = "等待确认覆盖文件";
        updateControls();
        if (!await confirmUploadOverwrite(path, false)) {
          if (completed) await refreshFiles();
          toast(completed ? `已取消后续上传，已上传的 ${completed} 个文件保留` : "已取消上传");
          return;
        }
        progress();
        await api(url, { method: "PUT", body: file });
      }
      completed++;
      if (attachToChat && !state.attachments.includes(path)) {
        state.attachments.push(path);
        renderAttachments();
      }
      progress();
    }
    if (folder) state.expanded.add(folderRoot);
    await refreshFiles();
    toast(folder ? `文件夹已上传，共 ${completed} 个文件` : attachToChat ? `已上传并添加 ${completed} 个文件到本轮消息` : `已上传 ${completed} 个文件`);
  } catch (error) {
    if (!started) throw error;
    throw new Error(`上传${label}失败（已完成 ${completed}/${files.length}，已上传文件保留）：${error.message}`, { cause: error });
  } finally {
    input.value = "";
    if (started) {
      state.uploading = false;
      state.uploadProgress = "";
      updateControls();
    }
  }
}

function startMessage(request, queued = false) {
  state.live = { id: request.id, input: request.input, model: request.model, context: { attachments: request.attachments, environment: request.environment.map(key => `\${${key}}`) }, stream: createStream() };
  state.sending = true;
  savePending({ id: request.id, input: request.input, model: request.model, submittedAt: Math.floor(Date.now() / 1000) });
  renderChat();
  $("chatScroll").scrollTop = $("chatScroll").scrollHeight;
  updateControls();
  try { state.socket.send(JSON.stringify(request)); }
  catch (error) {
    state.live = null;
    state.sending = false;
    savePending(null);
    if (queued) {
      state.queue.unshift(request);
      saveQueue();
    }
    updateControls();
    renderChat();
    throw error;
  }
}

function drainQueue() {
  if (!state.queue.length || state.queueBlocked || state.remoteBusy || state.live || state.sending || !state.connected ||
      !state.ready || state.socket?.readyState !== WebSocket.OPEN) return;
  try { state.queue[0].model = configuredModel(state.models, state.queue[0].model); }
  catch (error) {
    state.queueBlocked = true;
    showError(new Error(`排队消息未发送，已暂停队列。${error.message}；请恢复配置或点击停止清空队列。`, { cause: error }));
    updateControls();
    return;
  }
  const request = state.queue.shift();
  saveQueue();
  startMessage(request, true);
}

async function submitMessage(event) {
  event.preventDefault();
  const input = $("chatInput").value;
  if ((!input.trim() && !hasImageAttachment()) || $("sendButton").disabled) return;
  const request = {
    id: crypto.randomUUID(), input, model: configuredModel(state.models, state.model),
    attachments: [...state.attachments],
    environment: [...state.environmentReferences],
  };
  if (state.remoteBusy || state.live || state.sending || state.queue.length) {
    if (state.queue.length >= 20) throw new Error("最多可排队 20 条消息");
    state.queue.push(request);
    saveQueue();
    $("chatInput").value = "";
    savePreference(`draft:${state.session.id}`, "");
    state.attachments = [];
    state.environmentReferences = [];
    renderAttachments();
    updateControls();
    toast(`已加入队列（${state.queue.length} 条）`);
    return;
  }
  startMessage(request);
}

function restoreArray(key) {
  const raw = loadPreference(key, "[]");
  try {
    const value = JSON.parse(raw);
    return Array.isArray(value) ? value.filter(item => typeof item === "string").slice(0, 100) : [];
  } catch (error) { console.warn("界面记录损坏，重新初始化", error); toast("界面记录已损坏，已重置打开文件列表"); return []; }
}

async function openWorkspace(id = state.session?.id ?? selectedSessionID) {
  if (!id) throw new Error("请先新建或选择会话");
  state.ready = false;
  state.connected = false;
  const generation = ++state.generation;
  clearTimeout(reconnectTimer);
  clearTimeout(watchTimer);
  clearInterval(pollTimer);
  clearTimeout(chatRenderTimer);
  chatRenderTimer = undefined;
  state.socket?.close();
  state.events?.close();
  state.live = null;
  state.sending = false;
  updateControls();
  const workspace = await api("/api/workspace/open", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ id }),
  });
  if (state.session?.id !== workspace.session.id) {
    chatRenderer.reset();
  }
  historyETag = "";
  directoryLoads.clear();
  treeRows.clear();
  state.session = workspace.session;
  state.remoteBusy = workspace.session.state === "running";
  state.models = [...new Set(workspace.models)];
  await syncGatewayModels();
  const defaultModel = configuredModel(state.models);
  const savedModel = loadPreference(`model:${state.session.id}`, defaultModel);
  state.model = state.models.includes(savedModel) ? savedModel : defaultModel;
  if (state.model !== savedModel) {
    toast("之前选择的模型已移除，已恢复为当前默认模型；排队消息不会自动换模型。");
    savePreference(`model:${state.session.id}`, state.model);
  }
  renderModels();
  restoreQueue();
  $("projectName").textContent = state.session.name;
  $("projectPath").textContent = state.session.id.slice(0, 8);
  $("chatInput").value = loadPreference(`draft:${state.session.id}`, "");
  restorePending();
  state.expanded = new Set([".", ...restoreArray(`expanded:${state.session.id}`)]);
  state.tabs = restoreArray(`tabs:${state.session.id}`);
  clearCurrentFile();
  state.directories.clear();
  state.changed.clear();
  state.attachments = [];
  state.environmentReferences = [];
  renderAttachments();
  $("fileSearch").value = "";
  $("fileCount").textContent = "";
  await Promise.all([refreshHistory(), refreshFiles()]);
  const path = loadPreference(`file:${state.session.id}`, "");
  if (path) await openFile(path, true);
  else renderTabs();
  state.ready = true;
  $("workspacePage").hidden = false;
  $("connection").hidden = false;
  if (Number.isFinite(savedWidth)) resizeChat(savedWidth);
  $("chatScroll").scrollTop = $("chatScroll").scrollHeight;
  document.title = `${state.session.name} — MAX QA Agent 工作台`;
  connectChat(generation);
  connectFiles(generation);
  pollTimer = setInterval(report(pollState), 2000);
  updateControls();
}

$("chatForm").addEventListener("submit", event => {
  event.preventDefault();
  report(submitMessage)(event);
});
$("stopButton").addEventListener("click", report(async () => {
  if ($("stopButton").disabled) return;
  const running = state.remoteBusy || state.live !== null || state.sending;
  state.stopping = true;
  state.queue = [];
  state.queueBlocked = false;
  saveQueue();
  updateControls();
  let accepted = false;
  try {
    if (running) await api(sessionURL("/stop"), { method: "POST" });
    accepted = true;
    toast(running ? "已请求停止当前任务，并清空排队消息" : "已清空排队消息");
  } finally {
    if (!accepted || !running) state.stopping = false;
    updateControls();
  }
}));
$("modelButton").addEventListener("click", openModelMenu);
$("modelSearch").addEventListener("input", () => {
  renderModels();
});
$("modelSearch").addEventListener("keydown", event => {
  if (event.isComposing) return;
  if (event.key === "ArrowDown") {
    event.preventDefault();
    $("modelMenu").querySelector(".model-option")?.focus();
  } else if (event.key === "Enter") {
    event.preventDefault();
    $("modelMenu").querySelector(".model-option")?.click();
  }
});
$("modelMenu").addEventListener("click", report(event => {
  const option = event.target.closest(".model-option");
  if (!option) return;
  state.model = configuredModel(state.models, option.dataset.model);
  savePreference(`model:${state.session.id}`, state.model);
  closeModelMenu(true);
  $("modelSearch").value = "";
  renderModels();
}));
$("modelMenu").addEventListener("keydown", event => {
  if (event.isComposing) return;
  if (event.key === "Escape") { event.preventDefault(); closeModelMenu(true); return; }
  if (event.target === $("modelSearch")) return;
  const options = [...$("modelMenu").querySelectorAll(".model-option")];
  const index = options.indexOf(document.activeElement);
  const next = event.key === "ArrowDown" ? (index + 1) % options.length
    : event.key === "ArrowUp" ? (index + options.length - 1) % options.length
    : event.key === "Home" ? 0 : event.key === "End" ? options.length - 1 : -1;
  if (next >= 0) { event.preventDefault(); options[next].focus(); }
});
$("modelMenu").addEventListener("focusout", event => {
  if (!$("modelMenu").contains(event.relatedTarget) && event.relatedTarget !== $("modelButton")) closeModelMenu();
});
document.addEventListener("click", event => {
  if (!event.target.closest("#modelMenu, #modelButton")) closeModelMenu();
});
window.addEventListener("resize", () => closeModelMenu());
window.addEventListener("scroll", event => {
  if (event.target !== $("modelMenu")) closeModelMenu();
}, true);
$("environmentButton").addEventListener("click", report(openEnvironment));
$("newEnvironmentButton").addEventListener("click", report(() => openEnvironmentEditor()));
$("closeEnvironmentButton").addEventListener("click", closeEnvironment);
$("cancelEnvironmentEditButton").addEventListener("click", closeEnvironmentEditor);
$("environmentForm").addEventListener("submit", event => {
  event.preventDefault();
  report(saveEnvironment)();
});
for (const id of ["environmentName", "environmentValue"]) {
  $(id).addEventListener("input", () => {
    $(id).setCustomValidity("");
    updateControls();
  });
}
for (const [id, close] of [["environmentDialog", closeEnvironment], ["environmentEditDialog", closeEnvironmentEditor]]) {
  $(id).addEventListener("cancel", event => {
    event.preventDefault();
    close();
  });
  $(id).addEventListener("keydown", event => {
    if (event.key === "Escape" && !event.isComposing) {
      event.preventDefault();
      close();
    }
  });
  $(id).addEventListener("click", event => {
    const dialog = $(id);
    if (event.target !== dialog) return;
    const bounds = dialog.getBoundingClientRect();
    if (event.clientX < bounds.left || event.clientX > bounds.right || event.clientY < bounds.top || event.clientY > bounds.bottom) close();
  });
}
$("chatInput").addEventListener("input", () => {
  if (state.session) savePreference(`draft:${state.session.id}`, $("chatInput").value);
  updateControls();
});
$("chatInput").addEventListener("keydown", event => {
  if (!event.isComposing && event.keyCode !== 229 && !event.shiftKey && event.key === "Enter") {
    event.preventDefault();
    if (!event.repeat) report(submitMessage)(event);
  }
});
$("retryButton").addEventListener("click", report(async () => {
  $("errorBanner").hidden = true;
  await openWorkspace();
}));
function closeUploadMenu() {
  $("uploadMenu").hidden = true;
  $("uploadButton").setAttribute("aria-expanded", "false");
}
function closeFileMenu(restoreFocus = false) {
  const path = fileMenuTarget?.path;
  $("fileMenu").hidden = true;
  fileMenuTarget = null;
  if (restoreFocus) {
    const button = [...$("fileTree").querySelectorAll(".tree-row")].find(item => item.dataset.path === path);
    (button ?? $("fileTree")).focus();
  }
}
function openFileMenu(file, x, y) {
  closeUploadMenu();
  fileMenuTarget = file;
  updateControls();
  if (!fileMenuTarget) return;
  const menu = $("fileMenu");
  menu.hidden = false;
  menu.style.left = `${Math.max(8, Math.min(x, document.documentElement.clientWidth - menu.offsetWidth - 8))}px`;
  menu.style.top = `${Math.max(8, Math.min(y, document.documentElement.clientHeight - menu.offsetHeight - 8))}px`;
  (menu.querySelector("button:not(:disabled)") ?? menu).focus();
}
$("fileMenuDeleteButton").addEventListener("click", () => {
  const file = fileMenuTarget;
  if (!file || $("fileMenuDeleteButton").disabled) return;
  closeFileMenu(true);
  deleteFileTarget = file;
  $("deleteFileTitle").textContent = `删除${file.isDir ? "文件夹" : "文件"}？`;
  $("deleteFileName").textContent = file.path;
  $("deleteFileDescription").textContent = file.isDir
    ? "将永久删除此文件夹及其全部子文件和子文件夹，无法恢复。"
    : "将永久删除此文件，无法恢复。";
  $("deleteFileError").hidden = true;
  $("deleteFileDialog").showModal();
});
$("fileMenuAddButton").addEventListener("click", report(() => {
  const file = fileMenuTarget;
  if (!file) return;
  if ($("uploadButton").disabled) throw new Error("请等待当前操作完成后添加");
  const path = attachmentPath(file);
  if (state.attachments.includes(path)) { toast("已添加到会话"); return; }
  if (referenceCount() >= 20) throw new Error("每轮最多附带 20 个引用");
  closeFileMenu();
  state.attachments.push(path);
  renderAttachments();
  updateControls();
  toast("已添加到会话");
  $("chatInput").focus();
}));
$("fileMenuRenameButton").addEventListener("click", () => {
  const file = fileMenuTarget;
  if (!file || $("fileMenuRenameButton").disabled) return;
  closeFileMenu(true);
  renameFileTarget = file;
  $("renameFileTitle").textContent = `重命名${file.isDir ? "文件夹" : "文件"}`;
  $("renameFileName").value = file.name;
  $("renameFileName").setCustomValidity("");
  $("renameFileError").hidden = true;
  $("renameFileDialog").showModal();
  $("renameFileName").select();
});
const renameFileDialog = $("renameFileDialog");
$("renameFileForm").addEventListener("submit", event => {
  event.preventDefault();
  report(renameFile)();
});
$("renameFileName").addEventListener("input", () => $("renameFileName").setCustomValidity(""));
$("cancelRenameFileButton").addEventListener("click", () => renameFileDialog.close());
renameFileDialog.addEventListener("cancel", event => {
  if (state.renaming) event.preventDefault();
});
renameFileDialog.addEventListener("keydown", event => {
  if (event.key === "Escape") {
    event.preventDefault();
    if (!state.renaming) renameFileDialog.close();
  }
});
renameFileDialog.addEventListener("click", event => {
  if (state.renaming || event.target !== renameFileDialog) return;
  const bounds = renameFileDialog.getBoundingClientRect();
  if (event.clientX < bounds.left || event.clientX > bounds.right || event.clientY < bounds.top || event.clientY > bounds.bottom) renameFileDialog.close();
});
renameFileDialog.addEventListener("close", () => {
  renameFileTarget = null;
  $("fileSearch").focus();
});
$("fileMenu").addEventListener("keydown", event => {
  if (event.key === "Escape" || event.key === "Tab") {
    if (event.key === "Escape") event.preventDefault();
    closeFileMenu(true);
  } else if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
    event.preventDefault();
    const buttons = [...$("fileMenu").querySelectorAll("button:not(:disabled)")];
    const index = buttons.indexOf(document.activeElement);
    const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1
      : (index + (event.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
    buttons[next]?.focus();
  }
});
$("fileMenu").addEventListener("focusout", event => {
  if (!$("fileMenu").contains(event.relatedTarget)) closeFileMenu();
});
document.addEventListener("click", event => {
  if (!event.target.closest("#fileMenu")) closeFileMenu();
});
document.addEventListener("contextmenu", event => {
  if (!event.target.closest("#fileTree .tree-row, #fileMenu")) closeFileMenu();
});
window.addEventListener("resize", () => closeFileMenu());
window.addEventListener("scroll", () => closeFileMenu(), true);
function openUploadMenu(last = false) {
  if ($("uploadButton").disabled) return;
  closeFileMenu();
  const menu = $("uploadMenu");
  menu.hidden = false;
  const bounds = $("uploadButton").getBoundingClientRect();
  menu.style.top = `${bounds.bottom + 6}px`;
  menu.style.left = `${Math.max(8, Math.min(bounds.right - menu.offsetWidth, document.documentElement.clientWidth - menu.offsetWidth - 8))}px`;
  $("uploadButton").setAttribute("aria-expanded", "true");
  $(last ? "uploadFolderButton" : "uploadFilesButton").focus();
}
$("uploadButton").addEventListener("click", () => {
  if ($("uploadMenu").hidden) openUploadMenu();
  else closeUploadMenu();
});
$("uploadButton").addEventListener("keydown", event => {
  if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    event.preventDefault();
    openUploadMenu(event.key === "ArrowUp");
  }
});
for (const [button, input] of [["uploadFilesButton", "fileUpload"], ["uploadFolderButton", "folderUpload"]]) {
  $(button).addEventListener("click", () => {
    closeUploadMenu();
    $("uploadButton").focus();
    $(input).click();
  });
}
$("uploadMenu").addEventListener("keydown", event => {
  if (event.key === "Escape") {
    event.preventDefault();
    closeUploadMenu();
    $("uploadButton").focus();
  } else if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
    event.preventDefault();
    const buttons = [...$("uploadMenu").querySelectorAll("button")];
    const index = buttons.indexOf(document.activeElement);
    const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1
      : (index + (event.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
    buttons[next].focus();
  }
});
$("uploadMenu").addEventListener("focusout", event => {
  if (!$("uploadMenu").contains(event.relatedTarget) && event.relatedTarget !== $("uploadButton")) closeUploadMenu();
});
document.addEventListener("click", event => {
  if (!event.target.closest("#uploadMenu, #uploadButton")) closeUploadMenu();
});
window.addEventListener("resize", closeUploadMenu);
window.addEventListener("scroll", closeUploadMenu, true);
const overwriteFolderDialog = $("overwriteFolderDialog");
overwriteFolderDialog.addEventListener("keydown", event => {
  if (event.key === "Escape") {
    event.preventDefault();
    overwriteFolderDialog.close("cancel");
  }
});
overwriteFolderDialog.addEventListener("click", event => {
  if (event.target !== overwriteFolderDialog) return;
  const bounds = overwriteFolderDialog.getBoundingClientRect();
  if (event.clientX < bounds.left || event.clientX > bounds.right || event.clientY < bounds.top || event.clientY > bounds.bottom) {
    overwriteFolderDialog.close("cancel");
  }
});
$("fileUpload").addEventListener("change", report(event => uploadFiles([...event.target.files])));
$("chatUploadButton").addEventListener("click", () => {
  if (!$("chatUploadButton").disabled) $("chatFileUpload").click();
});
$("chatFileUpload").addEventListener("change", report(event => uploadFiles([...event.target.files], false, true)));
$("chatInput").addEventListener("paste", event => {
  const clipboard = event.clipboardData;
  if (!clipboard) return;
  const images = [...clipboard.items]
    .filter(item => item.kind === "file" && item.type.startsWith("image/"))
    .map(item => item.getAsFile())
    .filter(Boolean);
  if (!images.length) return;
  event.preventDefault();
  const text = clipboard.getData("text/plain");
  if (text) {
    const input = $("chatInput");
    input.setRangeText(text, input.selectionStart, input.selectionEnd, "end");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  }
  const extensions = { "image/jpeg": "jpg", "image/png": "png", "image/gif": "gif", "image/webp": "webp" };
  let files;
  try {
    files = images.map((image, index) => {
      const extension = extensions[image.type];
      if (!extension) throw new Error(`不支持粘贴 ${image.type || "未知格式"} 图片`);
      return new File([image], `pasted-image-${Date.now()}-${index + 1}.${extension}`, { type: image.type });
    });
  } catch (error) {
    showError(error);
    return;
  }
  report(() => uploadFiles(files, false, true))();
});
$("folderUpload").addEventListener("change", report(event => uploadFiles([...event.target.files], true)));
const deleteFileDialog = $("deleteFileDialog");
$("cancelDeleteFileButton").addEventListener("click", () => deleteFileDialog.close());
$("confirmDeleteFileButton").addEventListener("click", report(deleteFile));
deleteFileDialog.addEventListener("cancel", event => {
  if (state.deleting) event.preventDefault();
});
deleteFileDialog.addEventListener("keydown", event => {
  if (event.key === "Escape") {
    event.preventDefault();
    if (!state.deleting) deleteFileDialog.close();
  }
});
deleteFileDialog.addEventListener("click", event => {
  if (state.deleting || event.target !== deleteFileDialog) return;
  const bounds = deleteFileDialog.getBoundingClientRect();
  if (event.clientX < bounds.left || event.clientX > bounds.right || event.clientY < bounds.top || event.clientY > bounds.bottom) deleteFileDialog.close();
});
deleteFileDialog.addEventListener("close", () => {
  const button = [...$("fileTree").querySelectorAll(".tree-row")].find(item => item.dataset.path === deleteFileTarget?.path);
  (button ?? $("fileSearch")).focus();
  deleteFileTarget = null;
});
$("fileSearch").addEventListener("input", report(searchFiles));
$("expandButton").addEventListener("click", () => {
  const expanded = $("workarea").classList.toggle("expanded");
  $("expandButton").setAttribute("aria-pressed", String(expanded));
  $("expandButton").setAttribute("aria-label", expanded ? "恢复分栏视图" : "放大面板");
  $("expandButton").title = expanded ? "恢复分栏视图" : "放大面板";
});
function closePreview(focus = true) {
  ++state.viewVersion;
  $("workarea").classList.remove("expanded");
  $("workarea").classList.add("preview-closed");
  $("expandButton").setAttribute("aria-pressed", "false");
  $("expandButton").setAttribute("aria-label", "放大面板");
  $("expandButton").title = "放大面板";
  if (focus) $("fileSearch").focus();
}
$("closePreviewButton").addEventListener("click", () => closePreview());
function resizeChat(width) {
  const max = Math.min(650, Math.max(300, $("workarea").clientWidth - 300));
  width = Math.min(max, Math.max(300, width));
  document.documentElement.style.setProperty("--chat-width", `${width}px`);
  $("splitter").setAttribute("aria-valuenow", String(Math.round(width)));
  savePreference("chatWidth", String(width));
}
const savedWidth = Number(loadPreference("chatWidth", "380"));
$("splitter").addEventListener("pointerdown", event => {
  $("splitter").setPointerCapture(event.pointerId);
  $("splitter").classList.add("dragging");
});
$("splitter").addEventListener("pointermove", event => {
  if ($("splitter").hasPointerCapture(event.pointerId)) resizeChat($("workarea").getBoundingClientRect().right - event.clientX);
});
for (const event of ["pointerup", "pointercancel"]) $("splitter").addEventListener(event, () => $("splitter").classList.remove("dragging"));
$("splitter").addEventListener("keydown", event => {
  if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
    event.preventDefault();
    resizeChat($("chatPanel").getBoundingClientRect().width + (event.key === "ArrowLeft" ? 16 : -16));
  }
});
document.addEventListener("keydown", event => {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    $("fileSearch").focus();
  }
});
window.addEventListener("pagehide", () => {
  state.stopped = true;
  clearTimeout(reconnectTimer); clearTimeout(watchTimer); clearInterval(pollTimer);
  state.socket?.close(); state.events?.close();
});
if (selectedSessionID) {
  $("projectName").textContent = "正在打开会话…";
  report(() => openWorkspace(selectedSessionID))();
} else location.replace("/");
