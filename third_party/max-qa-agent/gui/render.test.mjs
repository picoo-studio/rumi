import assert from "node:assert/strict";
import test from "node:test";
import { createChatRenderer, syncChildren } from "./render.mjs";

class Element {
  constructor(tag = "div") {
    this.tag = tag;
    this.children = [];
    this.dataset = {};
    this.open = false;
    this.scrollTop = 0;
    this.clientHeight = 100;
    this.writes = 0;
    this.layoutReads = 0;
  }
  get firstChild() { return this.children[0] ?? null; }
  get nextSibling() { return this.parent?.children[this.parent.children.indexOf(this) + 1] ?? null; }
  get scrollHeight() { this.layoutReads++; return this.children.length * 100; }
  insertBefore(child, next) {
    child.parent?.removeChild(child);
    this.children.splice(next ? this.children.indexOf(next) : this.children.length, 0, child);
    child.parent = this;
    this.writes++;
  }
  removeChild(child) {
    this.children.splice(this.children.indexOf(child), 1);
    child.parent = null;
    this.writes++;
  }
  append(...children) { for (const child of children) this.insertBefore(child, null); }
  replaceChildren(...children) {
    for (const child of [...this.children]) this.removeChild(child);
    this.append(...children);
  }
  set innerHTML(value) {
    this.html = value;
    this.writes++;
    // Only the renderer's fixed article shell needs selectors in these state tests.
    if (this.tag === "article") {
      const content = new Element(), tools = new Element(), time = new Element("time");
      content.className = "message-content";
      tools.className = "message-tools";
      this.replaceChildren(content, tools, time);
    }
  }
  get innerHTML() { return this.html; }
  set textContent(value) { this.text = value; this.writes++; }
  get textContent() { return this.text; }
  querySelector(selector) {
    return this.children.find(child => selector.startsWith(".") ? child.className === selector.slice(1) : child.tag === selector);
  }
}

test("keyed children retain unchanged nodes and only move or remove what changed", () => {
  const parent = new Element(), a = new Element(), b = new Element(), c = new Element(), d = new Element();
  parent.append(a, b, c);
  const writes = parent.writes;
  assert.equal(syncChildren(parent, [a, b, c]), false);
  assert.equal(parent.writes, writes);
  assert.equal(syncChildren(parent, [b, a, d]), true);
  assert.deepEqual(parent.children, [b, a, d]);
  assert.equal(c.parent, null);
  const beforeRemoval = parent.writes;
  assert.equal(syncChildren(parent, [b, d]), true);
  assert.deepEqual(parent.children, [b, d]);
  assert.equal(parent.writes - beforeRemoval, 1);
});

test("processing indicator stays connected without rebuilding during streaming and history replacement", t => {
  globalThis.document = { createElement: tag => new Element(tag) };
  t.after(() => { delete globalThis.document; });
  const container = new Element(), renderer = createChatRenderer(container), results = new Map();
  const message = (id, text) => ({ id, role: "assistant", text });
  renderer.render([message("stream", "first")], results, "local");
  const pending = container.children.at(-1), writes = pending.writes;
  let detachments = 0;
  const removeChild = container.removeChild.bind(container);
  container.removeChild = child => {
    if (child === pending) detachments++;
    removeChild(child);
  };
  for (let index = 0; index < 60; index++) {
    renderer.render([message("stream", `part ${index}`)], results, "local");
  }
  renderer.render([message("stream", "complete"), message("next", "next segment")], results, "local");
  renderer.render([message("saved", "saved history")], new Map(), "local");
  renderer.render([], results, "local");
  assert.equal(container.firstChild, pending);
  assert.equal(pending.writes, writes);
  assert.equal(detachments, 0);
  renderer.render([], results, "remote");
  const remoteWrites = pending.writes;
  renderer.render([message("remote", "updated history")], results, "remote");
  renderer.render([], results, "remote");
  assert.equal(container.firstChild, pending);
  assert.equal(pending.writes, remoteWrites);
  assert.equal(detachments, 0);
  renderer.render([], results);
  assert.equal(container.children.length, 0);
  assert.equal(detachments, 1);
});

test("processing border follows local and recovered execution and clears on idle or reset", t => {
  globalThis.document = { createElement: tag => new Element(tag) };
  t.after(() => { delete globalThis.document; });
  const container = new Element(), renderer = createChatRenderer(container), results = new Map();
  renderer.render([], results);
  assert.equal(container.dataset.processing, undefined);
  renderer.render([], results, "remote");
  assert.equal(container.dataset.processing, "true");
  assert.equal(renderer.render([], results, "remote"), false);
  assert.equal(container.dataset.processing, "true");
  renderer.render([], results, "local");
  assert.equal(container.dataset.processing, "true");
  renderer.render([{ id: "stream", role: "assistant", text: "chunk" }], results, "local");
  assert.equal(container.dataset.processing, "true");
  renderer.render([], results);
  assert.equal(container.dataset.processing, undefined);
  renderer.render([], results, "remote");
  renderer.reset();
  assert.equal(container.dataset.processing, undefined);
  renderer.render([], results);
  assert.equal(container.dataset.processing, undefined);
});

test("successful host preparation is compact, inspectable and keeps failures visible", t => {
  globalThis.document = { createElement: tag => new Element(tag) };
  t.after(() => { delete globalThis.document; });
  const container = new Element(), renderer = createChatRenderer(container);
  const host = (id, name, description) => ({
    id, role: "assistant", text: description,
    tools: [{ id: `host-${id}`, function: { name, arguments: "{}" } }],
  });
  const knowledge = host("knowledge-12", "knowledge_search", "宿主自动检索只读项目知识");
  const ledger = host("qa-13", "qa_status", "宿主读取持久化执行台账");
  const user = { id: "user", role: "user", text: "question" };
  const answer = { id: "answer", role: "assistant", text: "answer" };
  const modelCall = { ...host("knowledge-20", "knowledge_search", "model call"), tools: [
    { id: "model-call", function: { name: "knowledge_search", arguments: "{}" } },
  ] };
  const messages = [user, knowledge, ledger, answer, modelCall];
  const results = new Map([["host-knowledge-12", "knowledge result"], ["host-qa-13", "ledger result"], ["model-call", "model result"]]);
  renderer.render(messages, results);
  assert.equal(container.children.length, 4);
  const group = container.children[1];
  assert.equal(group.tag, "details");
  assert.equal(group.open, false);
  assert.equal(group.children[0].textContent, "自动准备：项目知识、执行台账（点击查看详情）");
  const body = group.children[1];
  assert.equal(body.children.length, 2);
  assert.equal(body.children[0].querySelector(".message-tools").children[0].children[1].textContent, "{}\n\nknowledge result");
  assert.equal(body.children[1].querySelector(".message-tools").children[0].children[1].textContent, "{}\n\nledger result");
  assert.equal(container.children[3].tag, "article", "model tool calls must remain normal messages");
  group.open = true;
  body.children[0].querySelector(".message-tools").children[0].open = true;
  renderer.render(messages.map(message => ({ ...message })), new Map(results));
  assert.equal(container.children[1], group);
  assert.equal(group.open, true);
  assert.equal(body.children[0].querySelector(".message-tools").children[0].open, true);
  renderer.render(messages, new Map([["host-knowledge-12", "error: unavailable"], ["host-qa-13", "ledger result"]]));
  assert.equal(container.children[1].tag, "article", "failed preload must not be hidden");
  assert.equal(container.children[1].querySelector(".message-tools").children[0].children[1].textContent, "{}\n\nerror: unavailable");
  renderer.render([knowledge], new Map());
  assert.equal(container.firstChild.tag, "article", "missing result must not be hidden");
  renderer.reset();
  renderer.render([knowledge], results);
  assert.equal(container.firstChild.open, false, "session reset clears expanded preparation state");
});

test("chat renderer preserves interaction state while updating only changed content", async t => {
  globalThis.document = { createElement: tag => new Element(tag) };
  t.after(() => { delete globalThis.document; });
  const container = new Element(), renderer = createChatRenderer(container), results = new Map();
  const call = (id, args = "{}") => ({ id, function: { name: "trace.events", arguments: args } });
  const first = { id: "1", role: "assistant", text: "Hello **world**", tools: [call("a"), call("b")] };
  const toolNodes = () => container.children[0].querySelector(".message-tools").children;
  renderer.render([first], results);
  const article = container.firstChild, [a, b] = toolNodes();
  a.open = true;
  await t.test("unchanged history performs no DOM writes or layout reads", () => {
    const writes = container.writes, reads = container.layoutReads;
    assert.equal(renderer.render([first], results), false);
    assert.equal(container.writes, writes);
    assert.equal(container.layoutReads, reads);
    assert.equal(container.firstChild, article);
    assert.equal(toolNodes()[0], a);
  });
  await t.test("new history objects and new stream text reuse articles and native details", () => {
    renderer.render([{ ...first, text: "More text" }], results);
    assert.equal(container.firstChild, article);
    assert.equal(toolNodes()[0], a);
    assert.equal(toolNodes()[1], b);
    assert.equal(a.open, true);
    assert.equal(b.open, false);
  });
  await t.test("result updates preserve independent manual collapse and details identity", () => {
    a.open = false;
    b.open = true;
    renderer.render([{ ...first }], new Map([["a", "new tool result"]]));
    assert.equal(toolNodes()[0], a);
    assert.equal(a.children[1].textContent, "{}\n\nnew tool result");
    assert.equal(a.open, false);
    assert.equal(toolNodes()[1], b);
    assert.equal(b.open, true);
  });
  await t.test("live-to-history and temporarily absent history retain open and closed states", () => {
    renderer.render([], results);
    renderer.render([{ ...first, id: "saved" }], results);
    assert.equal(toolNodes()[0].open, false);
    assert.equal(toolNodes()[1].open, true);
  });
  await t.test("late tool IDs and sparse stream indexes keep the same open element", () => {
    const tools = [];
    tools[1] = call("", '{"part":');
    renderer.render([{ id: "stream", role: "assistant", text: "", tools }], results);
    const partial = toolNodes()[0];
    partial.open = true;
    renderer.render([{ id: "stream", role: "assistant", text: "", tools: [call("new"), call("late", '{"part":1}')] }], results);
    assert.equal(toolNodes()[1], partial);
    assert.equal(partial.open, true);
    assert.equal(partial.dataset.toolId, "tool:late");
    assert.equal(toolNodes()[0].open, false);
  });
  await t.test("text truncation, escaping, scroll position and session reset stay intact", () => {
    renderer.render([1, 2, 3].map(id => ({ id: `scroll:${id}`, role: "user", text: "earlier message" })), results);
    container.scrollTop = 0;
    renderer.render([{ id: "large", role: "assistant", text: "<img src=x>", tools: [call("large", "a".repeat(15000))] }], results, "local");
    assert.equal(toolNodes()[0].children[1].textContent.length, 12000);
    assert.match(container.firstChild.querySelector(".message-content").innerHTML, /&lt;img/);
    assert.equal(container.scrollTop, 0);
    renderer.reset();
    assert.equal(container.children.length, 0);
    renderer.render([{ ...first }], results);
    assert.equal(toolNodes()[0].open, false);
    assert.equal(toolNodes()[1].open, false);
  });
});
