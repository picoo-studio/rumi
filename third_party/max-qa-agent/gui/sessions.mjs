import { escapeHTML } from "./protocol.mjs";
import { $, api, icon, report, savePreference, toast } from "./shared.mjs";

let sessions = [], creatingSession = false, listVersion = 0;
let deleteTarget, deletingSession = false;
let setupState = null, savingSetup = false, probingModels = false, testingMind = false, testingTodhorn = false;
let probedModels = [], autoOpenedSetup = false, sessionNameTouched = false;

function parseModelList(raw) {
  return [...new Set(raw.split(/[\n,]+/).map(item => item.trim()).filter(Boolean))];
}

function renderProbedChips() {
  const box = $("probedModelsBox");
  box.replaceChildren();
  if (!probedModels.length) {
    box.hidden = true;
    return;
  }
  box.hidden = false;
  const selected = new Set(parseModelList($("setupModels").value));
  for (const model of probedModels) {
    const chip = document.createElement("button");
    chip.type = "button";
    chip.className = `setup-chip${selected.has(model) ? " selected" : ""}`;
    chip.textContent = model;
    chip.addEventListener("click", () => {
      const current = parseModelList($("setupModels").value);
      const next = current.includes(model)
        ? current.filter(item => item !== model)
        : [...current, model];
      $("setupModels").value = next.join("\n");
      renderProbedChips();
    });
    box.append(chip);
  }
}

function applySetupStateToUI(state) {
  setupState = state;
  const needsSetup = Boolean(state?.needsSetup);
  $("setupBadge").hidden = !needsSetup;
  $("setupBanner").hidden = !needsSetup;

  const osLabel = { darwin: "macOS", windows: "Windows", linux: "Linux" }[state.platform?.os] ?? state.platform?.os ?? "未知";
  const adbText = state.checks?.adbInstalled ? "ADB 已就绪" : "未检测到 ADB";
  const npxText = state.checks?.npxInstalled ? "Node npx 已就绪" : "未检测到 Node npx";
  $("setupPlatformSummary").textContent = `当前主机：${osLabel} (${state.platform?.arch ?? "-"}) · ${adbText} · ${npxText}`;

  const baseUrl = state.module?.baseUrl ?? "";
  $("setupBaseUrl").value = (needsSetup && baseUrl === "https://api.openai.com/v1" && !state.module?.hasApiKey)
    ? ""
    : baseUrl;
  $("setupApiKey").value = "";
  $("setupApiKey").placeholder = state.module?.hasApiKey ? "已保存密钥（留空保持不变，输入新值可覆盖）" : "填入模型网关密钥（本地免密网关可留空）";
  $("setupApiKeyState").textContent = state.module?.hasApiKey ? "· 已配置" : "";
  $("setupModels").value = (state.module?.models ?? []).join("\n");

  const androidPill = $("checkAndroidBadge");
  if (state.checks?.androidBinaryReady && state.checks?.adbInstalled) {
    androidPill.textContent = "环境就绪";
    androidPill.className = "setup-status-pill ok";
  } else if (state.checks?.androidBinaryReady) {
    androidPill.textContent = "缺 ADB";
    androidPill.className = "setup-status-pill warn";
  } else {
    androidPill.textContent = "缺少二进制";
    androidPill.className = "setup-status-pill warn";
  }

  const playwrightPill = $("checkPlaywrightBadge");
  playwrightPill.textContent = state.checks?.npxInstalled ? "Node 就绪" : "需装 Node.js";
  playwrightPill.className = `setup-status-pill ${state.checks?.npxInstalled ? "ok" : "warn"}`;

  $("setupAppTraceRow").hidden = !state.checks?.appTraceSupported;
  $("setupAndroidMcp").checked = Boolean(state.tools?.androidMcp);
  $("setupPlaywright").checked = Boolean(state.tools?.playwright);
  $("setupAppTraceMcp").checked = Boolean(state.tools?.appTraceMcp && state.checks?.appTraceSupported);
  $("setupAutoReview").checked = Boolean(state.autoReviewKnowledge);

  $("setupMindEnabled").checked = Boolean(state.mind?.enabled);
  $("setupMindUrl").value = state.mind?.url || state.mind?.defaultUrl || "";
  $("setupMindToken").value = "";
  $("setupMindToken").placeholder = state.mind?.hasToken ? "已保存令牌（留空保持不变，输入新令牌可覆盖）" : "直接粘贴 ut_...（自动补全 Bearer 前缀）";
  $("setupMindTokenState").textContent = state.mind?.hasToken ? "· 已配置" : "";
  const mindPill = $("checkMindBadge");
  mindPill.textContent = state.mind?.hasToken ? "已接入" : "可选配置";
  mindPill.className = `setup-status-pill ${state.mind?.hasToken ? "ok" : ""}`;
  $("setupMindFields").hidden = !$("setupMindEnabled").checked;
  $("setupMindStatus").hidden = true;
  $("setupFormError").hidden = true;

  const devices = state.devices ?? [];
  $("setupConnectedDevicesText").textContent = devices.length
    ? `当前已连接 ${devices.length} 台真机：${devices.map(d => `${d.serial}${d.model ? ` (${d.model})` : ""}`).join("、")}`
    : "按本机系统与芯片架构自动路由预编译二进制（当前未检测到在线 USB/无线真机）";

  $("setupTodhornToken").value = "";
  $("setupTodhornToken").placeholder = state.todhorn?.hasToken
    ? "已保存腾黄 Token（留空保持不变，输入新值可覆盖）"
    : "粘贴刚才提取的 X-Token（查重与提报 Issue 自动使用）";
  $("setupTodhornTokenState").textContent = state.todhorn?.hasToken ? "· 已配置" : "";
  const todhornPill = $("checkTodhornBadge");
  todhornPill.textContent = state.todhorn?.hasToken ? "已配置" : "可选配置";
  todhornPill.className = `setup-status-pill ${state.todhorn?.hasToken ? "ok" : ""}`;
  $("setupTodhornStatus").hidden = true;

  const cards = $("setupProjectCards");
  cards.replaceChildren();
  for (const proj of state.projects ?? []) {
    const card = document.createElement("div");
    card.className = "setup-project-card";
    card.innerHTML = `
      <div class="setup-project-card-head">
        <strong>${escapeHTML(proj.name)}</strong>
        <span class="setup-status-pill ${proj.hasWebPass ? "ok" : ""}">${proj.hasWebPass ? "密码已保存" : `单号 ${escapeHTML(proj.issuePrefix)}`}</span>
      </div>
      <div class="setup-project-meta">
        租户：<code>${escapeHTML(proj.tenantName)}</code> · 单号：<code>${escapeHTML(proj.issuePrefix)}</code><br>
        门店：<code>${escapeHTML(proj.storeName)}</code><br>
        默认账号：<code>${escapeHTML(proj.defaultUser)}</code>
      </div>
      <div class="setup-field">
        <label>测试后台登录密码（变量 <code>\${${escapeHTML(proj.passEnvKey)}}</code>）</label>
        <input type="password" data-project-pass="${escapeHTML(proj.id)}" autocomplete="off"
          placeholder="${proj.hasWebPass ? "已保存密码（留空保持不变）" : "选填：新建该项目会话时自动隔离带入"}">
      </div>`;
    cards.append(card);
  }

  const checklist = $("setupChecklist");
  checklist.replaceChildren();
  for (const [label, done] of [
    ["① 模型服务", !needsSetup],
    ["② 测试工具", Boolean(state.tools?.androidMcp || state.tools?.playwright)],
    ["③ Mind 文档", Boolean(state.mind?.hasToken)],
    ["④ 腾黄提单", Boolean(state.todhorn?.hasToken)],
  ]) {
    const pill = document.createElement("span");
    pill.className = `setup-step-pill${done ? " done" : ""}`;
    pill.textContent = `${done ? "✓" : "○"} ${label}`;
    checklist.append(pill);
  }

  populateNewSessionSelectors(state);
  renderProbedChips();
}

function populateNewSessionSelectors(state) {
  const projSelect = $("sessionProject");
  const prevProj = projSelect.value;
  projSelect.replaceChildren();
  const noneOpt = document.createElement("option");
  noneOpt.value = "";
  noneOpt.textContent = "通用会话（不预绑特定项目）";
  projSelect.append(noneOpt);
  for (const proj of state?.projects ?? []) {
    const opt = document.createElement("option");
    opt.value = proj.id;
    opt.textContent = `${proj.name}（自动匹配 ${proj.storeName.split(" ")[0]} / ${proj.issuePrefix}）`;
    projSelect.append(opt);
  }
  if ([...projSelect.options].some(o => o.value === prevProj)) {
    projSelect.value = prevProj;
  } else if ((state?.projects ?? []).length > 0) {
    projSelect.value = state.projects[0].id;
  }

  const devSelect = $("sessionDevice");
  const prevDev = devSelect.value;
  devSelect.replaceChildren();
  const noDev = document.createElement("option");
  noDev.value = "";
  noDev.textContent = "暂不指定设备（纯 Web 测试或进入后填写）";
  devSelect.append(noDev);
  for (const d of state?.devices ?? []) {
    const opt = document.createElement("option");
    opt.value = d.serial;
    opt.textContent = `${d.serial}${d.model ? ` (${d.model})` : ""}`;
    devSelect.append(opt);
  }
  if ([...devSelect.options].some(o => o.value === prevDev)) {
    devSelect.value = prevDev;
  } else if ((state?.devices ?? []).length === 1) {
    devSelect.value = state.devices[0].serial;
  }
}

function suggestSessionName() {
  if (sessionNameTouched) return;
  const projId = $("sessionProject").value;
  const tpl = $("sessionTemplate").value;
  const proj = (setupState?.projects ?? []).find(p => p.id === projId);
  const tplLabels = {
    "": "测试会话",
    cases: "用例执行",
    prd: "需求验收",
    design: "设计走查",
    defect: "缺陷提报",
  };
  const now = new Date();
  const stamp = `${String(now.getMonth() + 1).padStart(2, "0")}-${String(now.getDate()).padStart(2, "0")} ${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}`;
  const prefix = proj ? proj.name.replace(/\s*·\s*/, "-") : "通用";
  $("sessionName").value = `${prefix} · ${tplLabels[tpl] || "测试"} ${stamp}`;
}

function buildStarterDraft(projectId, templateKey, deviceSerial) {
  if (!templateKey) return "";
  const proj = (setupState?.projects ?? []).find(p => p.id === projectId);
  const projHeader = proj
    ? `项目：${proj.name}\n- Web 沙箱：${proj.webUrl}（测试门店：${proj.storeName}，测试账号：${proj.defaultUser}${proj.hasWebPass ? `，登录密码：\${${proj.passEnvKey}}` : ""}）`
    : "项目：<请填写被测项目，如 餐饮全球主线 或 GPOS>";
  const devLine = deviceSerial
    ? `- Android 目标真机 SN：${deviceSerial}（请先 list_devices → occupy_device 独占设备并核对实装包 versionName/versionCode）`
    : "- Android 目标真机 SN：<如涉及安卓端请填 SN，纯 Web 测试可忽略>";

  switch (templateKey) {
    case "cases":
      return `${projHeader}\n${devLine}\n\n任务：请加载 qa-case-execution、mind-docs（如涉及安卓加载 android-mcp，涉及 Web 加载 webapp-testing），读取以下测试用例并逐条执行核验：\n- 用例来源：<在此粘贴 Mind 测试用例链接，或上传用例文件后用 @ 引用>\n- 授权边界：涉及真实支付、删除共用模板或清数据前先停下向我确认。\n\n要求：先将 Mind 用例保存会话副本并用 qa_plan 登记全部用例，再逐条领取执行、绑定真实观察回执，最后汇总通过/失败/阻塞/未执行清单。`;
    case "prd":
      return `${projHeader}\n${devLine}\n\n任务：请加载 mind-docs，读取以下 PRD / 需求文档开展需求验收与边界探索测试：\n- Mind 需求文档链接：<在此粘贴 Mind 需求文档链接>\n\n要求：\n1. 先读取完整文档并在会话目录留存副本，结合项目知识库拆解可验证的验收检查点（如涉及支付/删改公共配置先找我确认）；\n2. Web 保存配置后必须 reload 页面验证真实落库，端侧配置需冷启动（核对 pidof 变化）后验证生效；\n3. 输出需求验收汇总表（区分版本未实装与产品缺陷）及证据路径。`;
    case "design":
      return `${projHeader}\n${devLine}\n\n任务：对比我上传并添加到会话的 UI 设计稿图片，对【<填写目标页面/模块名称>】开展视觉还原与交互走查。\n\n要求：Web 端先将视口调至 1440×1100，Android 端结合 observe_ui 控件树与截图比对模块顺序、文案、校验提示与遮挡情况，按【高 / 中 / 低 / 待同步设计】输出差异清单。`;
    case "defect":
      return `${projHeader}\n- 腾黄项目预设：${proj ? `--project ${proj.id}（单号前缀 ${proj.issuePrefix}，租户与方案已内置）` : "<请指定 restaurant 或 gpos>"}\n\n任务：请加载 max-defect-submit，把以下测试发现的问题完成查重并生成腾黄 Issue 预览表：\n- 问题现象与复现步骤：<在此粘贴问题现象，或引用测试报告/截图>\n\n要求：严格先用 todhorn_issue.py search 多关键词查重 → 体检三段式标题 → 生成单行无换行 HTML 描述 → 先把预览清单发给我确认，我确认后再建单并上传原图附件回读核验。`;
    default:
      return "";
  }
}

async function refreshSetupState(openIfNeeded = false) {
  try {
    const state = await api("/api/setup");
    applySetupStateToUI(state);
    if (openIfNeeded && state.needsSetup && !autoOpenedSetup && !$("setupDialog").open) {
      autoOpenedSetup = true;
      $("setupDialog").showModal();
    }
  } catch (error) {
    console.warn("读取初始化配置状态失败", error);
  }
}

async function openSetupDialog() {
  await refreshSetupState(false);
  $("setupFormError").hidden = true;
  $("setupDialog").showModal();
}

async function probeModels() {
  if (probingModels || savingSetup) return;
  const baseUrl = $("setupBaseUrl").value.trim();
  if (!baseUrl) {
    $("setupBaseUrl").focus();
    $("setupFormError").textContent = "请先填写模型网关地址（Base URL）";
    $("setupFormError").hidden = false;
    return;
  }
  probingModels = true;
  $("setupFormError").hidden = true;
  $("probeModelsButton").disabled = true;
  $("probeModelsButton").textContent = "探测中…";
  try {
    const result = await api("/api/setup/probe-models", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ baseUrl, apiKey: $("setupApiKey").value.trim() }),
    });
    probedModels = result.models ?? [];
    if (!parseModelList($("setupModels").value).length && probedModels.length) {
      $("setupModels").value = probedModels.slice(0, 3).join("\n");
    }
    renderProbedChips();
    toast(`已探测到 ${probedModels.length} 个可用模型`);
  } catch (error) {
    $("setupFormError").textContent = error.message || String(error);
    $("setupFormError").hidden = false;
  } finally {
    probingModels = false;
    $("probeModelsButton").disabled = false;
    $("probeModelsButton").textContent = "探测可用模型";
  }
}

async function testMindConnection() {
  if (testingMind || savingSetup) return;
  testingMind = true;
  $("setupMindStatus").hidden = true;
  $("testMindButton").disabled = true;
  $("testMindButton").textContent = "连接中…";
  try {
    const result = await api("/api/setup/test-mind", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        url: $("setupMindUrl").value.trim(),
        token: $("setupMindToken").value.trim(),
      }),
    });
    $("setupMindStatus").textContent = result.message || "Mind MCP 连接成功";
    $("setupMindStatus").className = "setup-feedback";
    $("setupMindStatus").hidden = false;
  } catch (error) {
    $("setupMindStatus").textContent = error.message || String(error);
    $("setupMindStatus").className = "setup-feedback error";
    $("setupMindStatus").hidden = false;
  } finally {
    testingMind = false;
    $("testMindButton").disabled = false;
    $("testMindButton").textContent = "测试连接";
  }
}

async function copyTodhornExtractor() {
  const extractor = `(() => { for (const s of [localStorage, sessionStorage]) { for (let i = 0; i < s.length; i++) { const k = s.key(i), v = s.getItem(k) || ""; try { const o = JSON.parse(v); const t = o?.["x-token"] || o?.xToken || o?.token; if (typeof t === "string" && t.length > 40) { copy(t); console.log("✅ 已复制腾黄 X-Token，请回到 MAX QA Agent 粘贴！"); return; } } catch {} if (k.toLowerCase().includes("token") && v.length > 40 && !v.startsWith("{")) { copy(v.replace(/^"|"$/g, "")); console.log("✅ 已复制 Token，请回到 MAX QA Agent 粘贴！"); return; } } } console.log("⚠️ 未在本地存储找到 token，请切到 Network 面板点任意接口，在 Request Headers 复制 X-Token"); })()`;
  try {
    await navigator.clipboard.writeText(extractor);
    toast("已复制提取代码！去已登录的 MaxIDE/腾黄页面按 F12 → Console 粘贴回车即可");
  } catch {
    $("setupTodhornStatus").textContent = "无法自动写入剪贴板，请在 MaxIDE 按 F12 → Network → 任意请求头复制 X-Token";
    $("setupTodhornStatus").className = "setup-feedback error";
    $("setupTodhornStatus").hidden = false;
  }
}

async function testTodhornConnection() {
  if (testingTodhorn || savingSetup) return;
  testingTodhorn = true;
  $("setupTodhornStatus").hidden = true;
  $("testTodhornButton").disabled = true;
  $("testTodhornButton").textContent = "验证中…";
  try {
    const result = await api("/api/setup/test-todhorn", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ token: $("setupTodhornToken").value.trim() }),
    });
    $("setupTodhornStatus").textContent = result.message || "腾黄 Token 验证通过";
    $("setupTodhornStatus").className = "setup-feedback";
    $("setupTodhornStatus").hidden = false;
  } catch (error) {
    $("setupTodhornStatus").textContent = error.message || String(error);
    $("setupTodhornStatus").className = "setup-feedback error";
    $("setupTodhornStatus").hidden = false;
  } finally {
    testingTodhorn = false;
    $("testTodhornButton").disabled = false;
    $("testTodhornButton").textContent = "验证腾黄连接";
  }
}

async function saveSetup(event) {
  event.preventDefault();
  if (savingSetup) return;
  const models = parseModelList($("setupModels").value);
  if (!models.length) {
    $("setupFormError").textContent = "请至少填写或选择一个模型 ID";
    $("setupFormError").hidden = false;
    $("setupModels").focus();
    return;
  }
  const projectPasswords = {};
  for (const input of document.querySelectorAll("input[data-project-pass]")) {
    const val = input.value.trim();
    if (val) projectPasswords[input.dataset.projectPass] = val;
  }
  savingSetup = true;
  $("setupFormError").hidden = true;
  $("setupForm").setAttribute("aria-busy", "true");
  $("saveSetupButton").disabled = true;
  $("cancelSetupButton").disabled = true;
  $("saveSetupButton").textContent = "正在保存…";
  try {
    const updated = await api("/api/setup", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        module: {
          baseUrl: $("setupBaseUrl").value.trim(),
          apiKey: $("setupApiKey").value.trim(),
          models,
          isChatModel: setupState?.module?.isChatModel ?? true,
        },
        tools: {
          androidMcp: $("setupAndroidMcp").checked,
          playwright: $("setupPlaywright").checked,
          appTraceMcp: $("setupAppTraceMcp").checked,
        },
        mind: {
          enabled: $("setupMindEnabled").checked,
          url: $("setupMindUrl").value.trim(),
          token: $("setupMindToken").value.trim(),
        },
        todhorn: {
          token: $("setupTodhornToken").value.trim(),
        },
        projectPasswords,
        autoReviewKnowledge: $("setupAutoReview").checked,
      }),
    });
    applySetupStateToUI(updated);
    $("setupDialog").close();
    toast("配置已保存并立即生效，现在可以直接新建会话开测！");
  } catch (error) {
    $("setupFormError").textContent = error.message || String(error);
    $("setupFormError").hidden = false;
  } finally {
    savingSetup = false;
    $("setupForm").setAttribute("aria-busy", "false");
    $("saveSetupButton").disabled = false;
    $("cancelSetupButton").disabled = false;
    $("saveSetupButton").innerHTML = "一键保存并启用 <span>✓</span>";
  }
}

async function copyExternalMcpConfig() {
  const root = (setupState?.repoRoot || ".").replace(/\/+$/, "");
  const isWin = setupState?.platform?.os === "windows";
  const androidCmd = isWin ? `${root}/tools/android-mcp/android-mcp.cmd` : `${root}/tools/android-mcp/android-mcp`;
  const npxCmd = isWin ? "npx.cmd" : "npx";
  const servers = {
    "android-mcp": {
      command: androidCmd,
      args: ["-output-dir", `${root}/temp/android-mcp`],
    },
    playwright: {
      command: npxCmd,
      args: ["--yes", "@playwright/mcp@0.0.86", "--browser", "chrome", "--isolated", "--image-responses", "omit", "--output-dir", `${root}/temp/playwright`],
    },
    mind: {
      type: "streamable-http",
      url: $("setupMindUrl").value.trim() || setupState?.mind?.defaultUrl || "https://mind.maxiot-inc.com/api/mind/tenants/455785b1-1358-45ce-89c0-5a66e56d7826/mcp",
      headers: {
        Authorization: "Bearer <填入你的 ut_ 个人访问令牌>",
      },
    },
  };
  if (setupState?.checks?.appTraceSupported) {
    servers["app-trace-mcp"] = {
      command: `${root}/tools/app-trace-mcp/app-trace-mcp`,
      args: [`${root}/temp/trace`],
    };
  }
  const snippet = JSON.stringify({ mcpServers: servers }, null, 2);
  try {
    await navigator.clipboard.writeText(snippet);
    toast("已复制外部 IDE MCP 配置 JSON（填入 ut_ 令牌即可使用）");
  } catch {
    $("setupFormError").textContent = "浏览器不支持直接写入剪贴板，请检查页面权限";
    $("setupFormError").hidden = false;
  }
}

function renderSessions() {
  const query = $("sessionSearch").value.trim().toLocaleLowerCase();
  const visible = sessions.filter(session => `${session.name} ${session.id}`.toLocaleLowerCase().includes(query));
  $("sessionCount").textContent = `${sessions.length} 个会话`;
  $("sessionList").replaceChildren();
  if (!visible.length) {
    const empty = document.createElement("div");
    empty.className = "session-empty";
    empty.innerHTML = sessions.length
      ? "<strong>没有找到匹配的会话</strong>换个关键词试试。"
      : "点击右上角「新建」，开始创作。";
    $("sessionList").append(empty);
    return;
  }
  const labels = { active: "就绪", running: "执行中", closed: "待恢复" };
  for (const session of visible) {
    const row = document.createElement("div");
    row.className = "session-row";
    const card = document.createElement("button");
    card.type = "button";
    card.className = "session-card";
    card.dataset.sessionId = session.id;
    card.setAttribute("aria-label", `打开会话 ${session.name}`);
    const date = new Date(session.createdAt).toLocaleString("zh-CN", {
      year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit",
    });
    card.innerHTML = `<span class="session-card-icon">${icon("folder")}</span><span class="session-card-main"><strong>${escapeHTML(session.name)}</strong><small>${escapeHTML(date)} · ${escapeHTML(session.id.slice(0, 8))}</small></span><span class="session-card-side"><span class="session-state"></span></span>`;
    const badge = card.querySelector(".session-state");
    badge.textContent = labels[session.state] ?? session.state;
    if (session.state === "active" || session.state === "running") badge.classList.add(session.state);
    card.addEventListener("click", () => { if (!creatingSession) location.assign(`/workspace?session=${encodeURIComponent(session.id)}`); });
    card.disabled = creatingSession;
    const deleteButton = document.createElement("button");
    deleteButton.type = "button";
    deleteButton.className = "delete-session-button";
    deleteButton.innerHTML = icon("trash");
    deleteButton.setAttribute("aria-label", `删除会话 ${session.name}`);
    deleteButton.disabled = creatingSession || deletingSession || session.state === "running";
    deleteButton.title = session.state === "running" ? "会话执行中，暂不能删除" : "删除此会话及其全部数据";
    deleteButton.addEventListener("click", () => {
      deleteTarget = session;
      $("deleteSessionName").textContent = session.name;
      $("deleteSessionError").hidden = true;
      $("deleteSessionDialog").showModal();
    });
    row.append(card, deleteButton);
    $("sessionList").append(row);
  }
}

async function deleteSession() {
  if (deletingSession || !deleteTarget) return;
  const id = deleteTarget.id;
  deletingSession = true;
  $("deleteSessionError").hidden = true;
  $("deleteSessionDialog").setAttribute("aria-busy", "true");
  $("cancelDeleteButton").disabled = true;
  $("confirmDeleteButton").disabled = true;
  $("confirmDeleteButton").textContent = "正在删除…";
  try {
    await api(`/api/sessions/${encodeURIComponent(id)}`, { method: "DELETE" });
    ++listVersion;
    sessions = sessions.filter(session => session.id !== id);
    $("deleteSessionDialog").close();
    toast("会话已删除");
    try {
      for (const key of ["draft", "tabs", "file", "expanded"]) localStorage.removeItem(`max-harness:${key}:${id}`);
      sessionStorage.removeItem(`max-harness:pending:${id}`);
    } catch (error) {
      console.warn("无法清理已删除会话的浏览器缓存", error);
      toast("会话已删除，但浏览器缓存清理失败");
    }
  } catch (error) {
    console.error(error);
    $("deleteSessionError").textContent = error.message || String(error);
    $("deleteSessionError").hidden = false;
  } finally {
    deletingSession = false;
    $("deleteSessionDialog").setAttribute("aria-busy", "false");
    $("cancelDeleteButton").disabled = false;
    $("confirmDeleteButton").disabled = false;
    $("confirmDeleteButton").textContent = "确认删除";
    renderSessions();
  }
}

async function refreshSessions() {
  const version = ++listVersion;
  $("sessionList").setAttribute("aria-busy", "true");
  try {
    const result = await api("/api/sessions");
    if (version !== listVersion) return;
    sessions = result.sort((a, b) => Date.parse(b.createdAt) - Date.parse(a.createdAt) || a.id.localeCompare(b.id));
    renderSessions();
  } catch (error) {
    $("sessionList").textContent = "无法加载会话列表，请点击上方「重试」。";
    throw error;
  } finally {
    if (version === listVersion) {
      $("sessionList").setAttribute("aria-busy", "false");
    }
  }
}

async function createSession(event) {
  event.preventDefault();
  if (creatingSession) return;
  const name = $("sessionName").value.trim();
  if (!name) {
    $("sessionName").setCustomValidity("请输入会话名称");
    $("sessionName").reportValidity();
    return;
  }
  const project = $("sessionProject").value;
  const templateKey = $("sessionTemplate").value;
  const deviceSerial = $("sessionDevice").value;

  creatingSession = true;
  $("createSessionError").hidden = true;
  $("newSessionForm").setAttribute("aria-busy", "true");
  $("cancelSessionButton").disabled = true;
  $("createSessionButton").disabled = true;
  $("createSessionButton").textContent = "正在创建会话…";
  $("sessionName").disabled = true;
  $("sessionProject").disabled = true;
  $("sessionTemplate").disabled = true;
  $("sessionDevice").disabled = true;
  renderSessions();
  try {
    const session = await api("/api/sessions", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ name, project: project || undefined }),
    });
    const draft = buildStarterDraft(project, templateKey, deviceSerial);
    if (draft) {
      savePreference(`draft:${session.id}`, draft);
    }
    location.assign(`/workspace?session=${encodeURIComponent(session.id)}`);
  } catch (error) {
    console.error(error);
    $("createSessionError").textContent = error.message || String(error);
    $("createSessionError").hidden = false;
    creatingSession = false;
    $("newSessionForm").setAttribute("aria-busy", "false");
    $("cancelSessionButton").disabled = false;
    $("createSessionButton").disabled = false;
    $("createSessionButton").textContent = "创建并进入工作台 ↗";
    $("sessionName").disabled = false;
    $("sessionProject").disabled = false;
    $("sessionTemplate").disabled = false;
    $("sessionDevice").disabled = false;
    renderSessions();
    $("sessionName").focus();
  }
}

$("newSessionButton").addEventListener("click", async () => {
  await refreshSetupState(false);
  sessionNameTouched = false;
  $("sessionTemplate").value = "";
  $("sessionName").setCustomValidity("");
  $("createSessionError").hidden = true;
  suggestSessionName();
  $("newSessionDialog").showModal();
});
function bindDialog(dialogID, cancelID, busy) {
  const dialog = $(dialogID);
  $(cancelID).addEventListener("click", () => dialog.close());
  dialog.addEventListener("cancel", event => {
    if (busy()) event.preventDefault();
  });
  dialog.addEventListener("keydown", event => {
    if (event.key === "Escape") {
      event.preventDefault();
      if (!busy()) dialog.close();
    }
  });
  dialog.addEventListener("click", event => {
    if (busy() || event.target !== dialog) return;
    const bounds = dialog.getBoundingClientRect();
    if (event.clientX < bounds.left || event.clientX > bounds.right || event.clientY < bounds.top || event.clientY > bounds.bottom) dialog.close();
  });
}
bindDialog("newSessionDialog", "cancelSessionButton", () => creatingSession);
bindDialog("deleteSessionDialog", "cancelDeleteButton", () => deletingSession);
bindDialog("setupDialog", "cancelSetupButton", () => savingSetup);
$("setupButton").addEventListener("click", report(openSetupDialog));
$("openSetupFromBanner").addEventListener("click", report(openSetupDialog));
$("fillLocalGatewayButton").addEventListener("click", () => {
  $("setupBaseUrl").value = "http://127.0.0.1:3425/v1";
  $("setupApiKey").focus();
});
$("probeModelsButton").addEventListener("click", report(probeModels));
$("setupModels").addEventListener("input", renderProbedChips);
$("setupMindEnabled").addEventListener("change", () => {
  $("setupMindFields").hidden = !$("setupMindEnabled").checked;
});
$("testMindButton").addEventListener("click", report(testMindConnection));
$("copyTodhornExtractorButton").addEventListener("click", report(copyTodhornExtractor));
$("testTodhornButton").addEventListener("click", report(testTodhornConnection));
$("copyExternalMcpButton").addEventListener("click", report(copyExternalMcpConfig));
$("setupForm").addEventListener("submit", event => {
  event.preventDefault();
  report(saveSetup)(event);
});
$("sessionProject").addEventListener("change", suggestSessionName);
$("sessionTemplate").addEventListener("change", suggestSessionName);
$("sessionName").addEventListener("input", () => {
  sessionNameTouched = $("sessionName").value.trim() !== "";
  $("sessionName").setCustomValidity("");
});
$("deleteSessionDialog").addEventListener("close", () => {
  const target = [...$("sessionList").querySelectorAll(".session-card")].find(card => card.dataset.sessionId === deleteTarget?.id);
  (target ?? $("newSessionButton")).focus();
});
$("confirmDeleteButton").addEventListener("click", report(deleteSession));
$("newSessionForm").addEventListener("submit", event => {
  event.preventDefault();
  report(createSession)(event);
});
$("sessionSearch").addEventListener("input", renderSessions);
$("retryButton").addEventListener("click", report(async () => {
  $("errorBanner").hidden = true;
  await refreshSessions();
}));
document.addEventListener("keydown", event => {
  if (!$("newSessionDialog").open && !$("deleteSessionDialog").open && !$("setupDialog").open && (event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    $("sessionSearch").focus();
  }
});
report(refreshSessions)();
report(() => refreshSetupState(true))();
