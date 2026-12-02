import { escapeHTML, markdown } from "./protocol.mjs";

export function syncChildren(parent, children) {
  const retained = new Set(children);
  let next = parent.firstChild;
  let changed = false;
  while (next) {
    const following = next.nextSibling;
    if (!retained.has(next)) { parent.removeChild(next); changed = true; }
    next = following;
  }
  next = parent.firstChild;
  for (const child of children) {
    if (child === next) next = next.nextSibling;
    else { parent.insertBefore(child, next); changed = true; }
  }
  return changed;
}

export function createChatRenderer(container) {
  const rows = new Map(), expanded = new Set();
  const preparations = new Map();
  const pending = document.createElement("div");
  let previous = [], previousResults, previousPending;

  function preparationKind(message, results) {
    if (message.role !== "assistant" || message.tools?.length !== 1) return "";
    const tool = message.tools[0];
    if (!tool || typeof tool.id !== "string" || !results.has(tool.id)) return "";
    const result = results.get(tool.id);
    if (typeof result !== "string" || result.startsWith("error: ")) return "";
    const name = tool.function?.name;
    if (/^host-knowledge-\d+$/.test(tool.id) &&
        (name === "knowledge_search" || name === "knowledge_list")) return "项目知识";
    if (/^host-qa-\d+$/.test(tool.id) && name === "qa_status") return "执行台账";
    return "";
  }

  function preparationRow(messages, kinds, results) {
    const id = messages[0].id;
    let group = preparations.get(id);
    if (!group) {
      const node = document.createElement("details");
      node.className = "host-preparation";
      const summary = document.createElement("summary");
      const body = document.createElement("div");
      body.className = "host-preparation-body";
      node.append(summary, body);
      group = { node, summary, body };
      preparations.set(id, group);
    }
    const label = `自动准备：${[...new Set(kinds)].join("、")}（点击查看详情）`;
    if (group.label !== label) {
      group.summary.textContent = label;
      group.label = label;
    }
    syncChildren(group.body, messages.map(message => messageRow(message, results).node));
    return group.node;
  }

  function remember(row) {
    for (const tool of row.tools) {
      if (!tool) continue;
      for (const key of [tool.id, tool.key]) {
        if (tool.node.open) expanded.add(key);
        else expanded.delete(key);
      }
    }
  }

  function messageRow(message, results) {
    let row = rows.get(message.id);
    if (!row) {
      const node = document.createElement("article");
      node.className = `message${message.role === "user" ? " user" : ""}`;
      node.innerHTML = `${message.role === "user" ? "" : '<div class="message-avatar">✦</div>'}<div class="message-body"><div class="message-meta">${message.role === "user" ? "" : "<strong>黄金搭档</strong>"}<time></time></div><div class="bubble"><div class="message-content"></div><div class="message-tools"></div></div></div>`;
      row = { node, content: node.querySelector(".message-content"), toolList: node.querySelector(".message-tools"), time: node.querySelector("time"), tools: [], text: null, context: null, timestamp: null };
      rows.set(message.id, row);
    }
    if (row.message === message && row.results === results) return row;
    remember(row);
    const context = JSON.stringify(message.context ?? null);
    const hasTools = (message.tools ?? []).some(Boolean);
    if (row.text !== message.text || row.context !== context || row.hasTools !== hasTools) {
      const paths = message.context ? [message.context.currentFile, ...(message.context.attachments ?? []), ...(message.context.environment ?? [])].filter(Boolean) : [];
      const note = paths.length ? `<div class="context-note">${paths.map(escapeHTML).join("<br>")}</div>` : "";
      const text = message.role === "user" ? escapeHTML(message.text) : markdown(message.text);
      row.content.innerHTML = (text || (hasTools ? "" : "…")) + note;
      row.text = message.text;
      row.context = context;
      row.hasTools = hasTools;
    }
    if (row.timestamp !== message.timestamp) {
      row.time.textContent = message.timestamp ? new Date(message.timestamp * 1000).toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" }) : "刚刚";
      row.timestamp = message.timestamp;
    }
    const byID = new Map(row.tools.filter(Boolean).map(tool => [tool.id, tool]));
    const tools = (message.tools ?? []).map((tool, index) => {
      if (!tool) return null;
      const key = `position:${JSON.stringify([message.id, index])}`;
      const id = tool.id ? `tool:${tool.id}` : key;
      let item = byID.get(id) ?? (row.tools[index]?.id === key ? row.tools[index] : null);
      if (!item) {
        const node = document.createElement("details");
        node.className = "tool-call";
        const summary = document.createElement("summary");
        const pre = document.createElement("pre");
        node.append(summary, pre);
        node.open = expanded.has(id) || expanded.has(key);
        item = { node, summary, pre };
      }
      item.id = id;
      item.key = key;
      item.node.dataset.toolId = id;
      item.node.dataset.toolKey = key;
      const name = tool.function?.name || "工具调用";
      const args = tool.function?.arguments ?? "";
      const result = results.get(tool.id) ?? "";
      const text = (args.slice(0, 12000) + (args && result ? "\n\n" : "") + result.slice(0, 12000)).slice(0, 12000);
      if (item.name !== name) { item.summary.textContent = name; item.name = name; }
      if (item.text !== text) { item.pre.textContent = text; item.text = text; }
      return item;
    });
    syncChildren(row.toolList, tools.filter(Boolean).map(tool => tool.node));
    row.tools = tools;
    row.message = message;
    row.results = results;
    return row;
  }

  return {
    render(messages, results, pendingMode = "") {
      if (previousResults === results && previousPending === pendingMode && messages.length === previous.length &&
          messages.every((message, index) => message === previous[index])) return false;
      if (Boolean(previousPending) !== Boolean(pendingMode)) {
        if (pendingMode) container.dataset.processing = "true";
        else delete container.dataset.processing;
      }
      const nearBottom = container.scrollHeight - container.scrollTop - container.clientHeight < 100;
      const top = container.scrollTop;
      const ids = new Set(messages.map(message => message.id));
      for (const [id, row] of rows) {
        if (!ids.has(id)) { remember(row); rows.delete(id); }
      }
      const children = [], activePreparations = new Set();
      for (let i = 0; i < messages.length;) {
        const kind = preparationKind(messages[i], results);
        if (!kind) {
          children.push(messageRow(messages[i++], results).node);
          continue;
        }
        const group = [], kinds = [];
        while (i < messages.length) {
          const next = preparationKind(messages[i], results);
          if (!next) break;
          group.push(messages[i++]);
          kinds.push(next);
        }
        activePreparations.add(group[0].id);
        children.push(preparationRow(group, kinds, results));
      }
      for (const id of preparations.keys()) {
        if (!activePreparations.has(id)) preparations.delete(id);
      }
      if (pendingMode) {
        if (previousPending !== pendingMode) {
          pending.className = pendingMode === "local" ? "message" : "thinking";
          pending.innerHTML = pendingMode === "local"
            ? '<div class="message-avatar">✦</div><div class="bubble"><span class="thinking">正在处理 <i></i><i></i><i></i></span></div>'
            : '会话正在执行，已恢复保存的历史 <i></i><i></i><i></i>';
        }
        children.push(pending);
      }
      syncChildren(container, children);
      container.scrollTop = nearBottom ? container.scrollHeight : top;
      previous = messages;
      previousResults = results;
      previousPending = pendingMode;
      return true;
    },
    reset() {
      rows.clear();
      expanded.clear();
      preparations.clear();
      previous = [];
      previousResults = previousPending = undefined;
      delete container.dataset.processing;
      container.replaceChildren();
    },
  };
}
