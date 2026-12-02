import { Marked } from "./vendor/marked.mjs";

export function configuredModel(models, model = "") {
  if (!Array.isArray(models) || !models.length ||
      models.some(name => typeof name !== "string" || !name.trim())) {
    throw new Error("服务没有配置有效的模型列表");
  }
  if (model === "") return models[0];
  if (!models.includes(model)) throw new Error(`模型未配置：${String(model)}`);
  return model;
}

export function modelFilter(models, query = "") {
  if (!Array.isArray(models)) return [];
  const needle = String(query).trim().toLowerCase();
  if (!needle) return models.filter(name => typeof name === "string");
  const terms = needle.split(/\s+/).filter(Boolean);
  const scored = [];
  for (const name of models) {
    if (typeof name !== "string") continue;
    const lower = name.toLowerCase();
    if (!terms.every(term => lower.includes(term))) continue;
    let score = 0;
    if (lower === needle) score = 3;
    else if (lower.startsWith(needle)) score = 2;
    else if (lower.includes(needle)) score = 1;
    scored.push({ name, score: score + (name.length <= 32 ? 0.5 : 0) });
  }
  return scored.sort((a, b) => b.score - a.score || a.name.localeCompare(b.name)).map(item => item.name);
}

export async function apiResponse(path, options = {}) {
  const response = await fetch(path, { cache: "no-store", ...options });
  return checkedResponse(response);
}

async function checkedResponse(response) {
  if (!response.ok) {
    const text = await response.text();
    let message = text;
    try { message = JSON.parse(text).error ?? text; } catch { /* Non-JSON HTTP errors retain their response text. */ }
    const error = new Error(`${response.status} · ${message}`);
    error.status = response.status;
    throw error;
  }
  return response;
}

export async function fetchHistory(path, etag = "") {
  const response = await fetch(path, { cache: "no-store", headers: etag ? { "If-None-Match": etag } : {} });
  if (response.status === 304) {
    if (!etag) throw new Error("历史接口返回未修改状态，但当前没有历史缓存");
    return { entries: null, etag };
  }
  await checkedResponse(response);
  return { entries: await response.json(), etag: response.headers.get("ETag") ?? "" };
}

export function renamedPath(path, oldPath, newPath) {
  return path === oldPath || path.startsWith(`${oldPath}/`) ? newPath + path.slice(oldPath.length) : path;
}

export function prepareUploads(files, folder = false) {
  const paths = new Set();
  let root;
  return files.map(file => {
    const path = folder ? file.webkitRelativePath : file.name;
    if (!path || /[\\\0]/.test(path)) throw new Error(`无效的上传路径：${file.name}`);
    const parts = path.split("/");
    if (parts.some(part => !part || part === "." || part === "..") ||
      parts.at(-1) !== file.name || (folder ? parts.length < 2 : parts.length !== 1)) {
      throw new Error(`无效的上传路径：${path}`);
    }
    if (folder) {
      root ??= parts[0];
      if (root !== parts[0]) throw new Error("请选择同一个文件夹中的文件");
    }
    if (paths.has(path)) throw new Error(`上传内容中存在重复路径：${path}`);
    paths.add(path);
    return { file, path };
  });
}

export function escapeHTML(value) {
  return String(value).replace(/[&<>"']/g, char => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  })[char]);
}

function markdownLink(href, title, label) {
  const allowed = href.startsWith("#") || (URL.canParse(href) &&
    ["http:", "https:", "mailto:"].includes(new URL(href).protocol));
  if (!allowed) return label;
  const tooltip = title ? ` title="${escapeHTML(title)}"` : "";
  return `<a href="${escapeHTML(href)}"${tooltip} target="_blank" rel="noopener noreferrer">${label}</a>`;
}

const markdownParser = new Marked({
  gfm: true,
  breaks: true,
  renderer: {
    html({ text }) { return escapeHTML(text); },
    link({ href, title, tokens }) {
      return markdownLink(href, title, this.parser.parseInline(tokens));
    },
    image({ href, title, text }) {
      // Do not fetch remote images automatically when rendering model output.
      return markdownLink(href, title, escapeHTML(text || "图片"));
    },
  },
});

export function markdown(text) {
  return markdownParser.parse(String(text));
}

export function contentText(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content.map(part => part?.text ?? "").join("\n");
}

export function splitContext(input) {
  const marker = "\n\n<workspace-context>\n";
  const index = input.lastIndexOf(marker);
  if (index < 0 || !input.endsWith("\n</workspace-context>")) return { text: input, context: null };
  const raw = input.slice(index + marker.length, -"\n</workspace-context>".length);
  try {
    const context = JSON.parse(raw);
    if (!context || typeof context !== "object") return { text: input, context: null };
    return { text: input.slice(0, index), context };
  } catch {
    // User-authored lookalike tags are still ordinary message text.
    return { text: input, context: null };
  }
}

export function normalizeHistory(entries) {
  const messages = [];
  for (const entry of entries) {
    const role = entry.Role ?? entry.role;
    if (!["user", "assistant", "tool"].includes(role)) continue;
    const union = entry.Message ?? entry.message ?? {};
    const value = union[`Of${role[0].toUpperCase()}${role.slice(1)}`] ?? union;
    const parsed = role === "user" ? splitContext(contentText(value.content)) : { text: contentText(value.content) };
    messages.push({
      id: String(entry.ID ?? entry.id), role, text: parsed.text, context: parsed.context,
      timestamp: entry.Timestamp ?? entry.timestamp, tools: value.tool_calls ?? [],
      toolCallID: value.tool_call_id,
    });
  }
  return messages;
}

export function createStream() {
  return { segments: [] };
}

export function addChunk(stream, chunk) {
  if (chunk.id === "host-model-attempt-start") {
    stream.attemptStart = stream.segments.length;
    stream.attemptFresh = true;
    return stream;
  }
  if (chunk.id === "host-model-attempt-retry") {
    if (stream.attemptStart !== undefined) stream.segments.splice(stream.attemptStart);
    stream.attemptStart = undefined;
  }
  let segment = stream.segments.at(-1);
  if (!segment || segment.key !== chunk.id || stream.attemptFresh) {
    segment = { key: chunk.id, text: "", tools: [] };
    stream.segments.push(segment);
  }
  stream.attemptFresh = false;
  for (const choice of chunk.choices ?? []) {
    if (choice.index !== 0) continue;
    const delta = choice.delta ?? {};
    segment.text += delta.content ?? "";
    for (const call of delta.tool_calls ?? []) {
      const index = call.index ?? 0;
      const tool = segment.tools[index] ??= { id: "", function: { name: "", arguments: "" } };
      tool.id ||= call.id ?? "";
      tool.function.name += call.function?.name ?? "";
      tool.function.arguments += call.function?.arguments ?? "";
    }
  }
  return stream;
}

export function fileKind(path) {
  const extension = path.split(".").at(-1).toLowerCase();
  if (["png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "ico", "bmp"].includes(extension)) return "image";
  if (["html", "htm"].includes(extension)) return "html";
  if (["md", "markdown"].includes(extension)) return "markdown";
  return "source";
}

export function previewURL(sessionID, path) {
  return `/api/sessions/${encodeURIComponent(sessionID)}/preview/${path.split("/").map(encodeURIComponent).join("/")}`;
}
