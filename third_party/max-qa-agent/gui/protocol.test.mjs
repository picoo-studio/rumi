import assert from "node:assert/strict";
import test from "node:test";
import { escapeHTML, markdown, contentText, normalizeHistory, splitContext, createStream, addChunk, fileKind, previewURL, prepareUploads, apiResponse, renamedPath, fetchHistory, configuredModel, modelFilter } from "./protocol.mjs";

test("model requests retain configured choices and legacy queues use the original default", () => {
  const models = ["default-model", "alternate-model"];
  assert.equal(configuredModel(models), "default-model");
  assert.equal(configuredModel(models, "alternate-model"), "alternate-model");
  const queued = { model: configuredModel(models, "alternate-model") };
  const nextSelection = configuredModel(models, "default-model");
  assert.equal(queued.model, "alternate-model");
  assert.equal(nextSelection.model ?? nextSelection, "default-model");
  assert.equal(configuredModel(models, {}.model), "default-model");
  for (const invalid of ["removed-model", null, 42, {}]) {
    assert.throws(() => configuredModel(models, invalid), /模型未配置/);
  }
  for (const invalid of [null, [], [" "], ["valid", 42]]) {
    assert.throws(() => configuredModel(invalid), /有效的模型列表/);
  }
});

test("model search filters and ranks without hiding unmatched default selection", () => {
  const models = ["sh-Qwen3.8-27B-FP8", "sh-Qwen3.8-Flash-Next-FP8", "gpt-6.1-sol", "gpt-6.1-terra"];
  assert.deepEqual(modelFilter(models), models);
  assert.deepEqual(modelFilter(models, "qwen flash"), ["sh-Qwen3.8-Flash-Next-FP8"]);
  assert.deepEqual(modelFilter(models, "  sol  "), ["gpt-6.1-sol"]);
  assert.deepEqual(modelFilter(models, "GPT"), ["gpt-6.1-sol", "gpt-6.1-terra"]);
  assert.deepEqual(modelFilter(models, "missing"), []);
  assert.equal(modelFilter(null, "x").length, 0);
  const ranked = modelFilter(["very-long-model-name-with-many-details", "sol"], "sol");
  assert.equal(ranked[0], "sol");
});

test("conditional history requests skip unchanged bodies and retain explicit errors", async t => {
  const requests = [];
  const responses = [
    new Response("[]", { headers: { ETag: '"v1"' } }),
    new Response(null, { status: 304 }),
    new Response('[{"ID":1}]', { headers: { ETag: '"v2"' } }),
    new Response('{"error":"unavailable"}', { status: 503 }),
    new Response(null, { status: 304 }),
  ];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    requests.push({ path, ...options });
    return responses.shift();
  });
  assert.deepEqual(await fetchHistory("/messages"), { entries: [], etag: '"v1"' });
  assert.deepEqual(await fetchHistory("/messages", '"v1"'), { entries: null, etag: '"v1"' });
  assert.deepEqual(await fetchHistory("/messages", '"v1"'), { entries: [{ ID: 1 }], etag: '"v2"' });
  assert.equal(requests[1].headers["If-None-Match"], '"v1"');
  assert.equal(requests[1].cache, "no-store");
  await assert.rejects(fetchHistory("/messages", '"v2"'), error => error.status === 503 && error.message.includes("unavailable"));
  await assert.rejects(fetchHistory("/messages"), /没有历史缓存/);
});

test("renaming remaps a path and descendants without changing prefix neighbors", () => {
  assert.equal(renamedPath("项目 #1", "项目 #1", "renamed"), "renamed");
  assert.equal(renamedPath("项目 #1/", "项目 #1", "renamed"), "renamed/");
  assert.equal(renamedPath("项目 #1/src/a.txt", "项目 #1", "renamed"), "renamed/src/a.txt");
  assert.equal(renamedPath("项目 #1-neighbor/a.txt", "项目 #1", "renamed"), "项目 #1-neighbor/a.txt");
  assert.equal(renamedPath("parent/项目 #1/a.txt", "项目 #1", "renamed"), "parent/项目 #1/a.txt");
  assert.equal(renamedPath("a.txt", "a.txt", "a.md"), "a.md");
});

test("raw file requests preserve response headers and exact bytes regardless of JSON contents", async t => {
  for (const body of ['{\n  "key": "中文", "html": "<script>literal</script>"\n}\n', "null", "[1, 2]", '"text"', '{"invalid":', "plain text"]) {
    const bytes = new TextEncoder().encode(body);
    const response = new Response(bytes, { headers: {
      "Content-Type": body === "plain text" ? "text/plain" : "application/json",
      "Content-Length": String(bytes.length),
    } });
    t.mock.method(globalThis, "fetch", async (path, options) => {
      assert.equal(path, "/file?path=data.json");
      assert.equal(options.cache, "no-store");
      return response;
    });
    const result = await apiResponse("/file?path=data.json");
    assert.equal(result, response);
    assert.equal(result.bodyUsed, false);
    assert.equal(result.headers.get("content-length"), String(bytes.length));
    assert.deepEqual(new Uint8Array(await result.arrayBuffer()), bytes);
    t.mock.restoreAll();
  }
});

test("raw requests retain fetch options and surface HTTP errors with status", async t => {
  const options = { method: "PUT", headers: { "If-None-Match": "*" }, body: "bytes" };
  for (const [status, body, message] of [
    [404, '{"error":"missing file"}', "missing file"],
    [409, '{"error":"session is running"}', "session is running"],
    [500, "storage failure", "storage failure"],
  ]) {
    t.mock.method(globalThis, "fetch", async (path, actual) => {
      assert.deepEqual(actual, { cache: "no-store", ...options });
      return new Response(body, { status });
    });
    await assert.rejects(apiResponse("/file", options), error => {
      assert.equal(error.status, status);
      assert.equal(error.message, `${status} · ${message}`);
      return true;
    });
    t.mock.restoreAll();
  }
});

test("raw requests propagate network failures without substituting a response", async t => {
  const failure = new TypeError("network disconnected");
  t.mock.method(globalThis, "fetch", async () => { throw failure; });
  await assert.rejects(apiResponse("/file"), error => error === failure);
});

test("history unwraps core message unions and retains trimmed conversation", () => {
  const history = normalizeHistory([
    { ID: 0, Role: "developer", Message: { OfDeveloper: { content: "private developer prompt" } } },
    { ID: 1, Role: "user", Timestamp: 123, Removed: true, Message: { OfUser: { content: "question" } } },
    { ID: 2, Role: "assistant", Message: { OfAssistant: { content: [{ text: "answer" }], tool_calls: [{ id: "call", function: { name: "file.read", arguments: "{}" } }] } } },
    { ID: 3, Role: "tool", Message: { OfTool: { content: "result", tool_call_id: "call" } } },
  ]);
  assert.equal(history.length, 3);
  assert.equal(history[0].text, "question");
  assert.equal(history[0].timestamp, 123);
  assert.equal(history[1].text, "answer");
  assert.equal(history[1].tools[0].function.name, "file.read");
  assert.equal(history[2].toolCallID, "call");
  assert.equal(contentText(null), "");
});

test("workspace context is displayed separately without losing ordinary user text", () => {
  const context = { currentFile: "${SESSION_USER_DIR}/src/a.go", attachments: ["attachments/a.txt"] };
  const input = `question\n\n<workspace-context>\n${JSON.stringify(context)}\n</workspace-context>`;
  assert.deepEqual(splitContext(input), { text: "question", context });
  const malformed = "question\n\n<workspace-context>\nnot json\n</workspace-context>";
  assert.equal(splitContext(malformed).text, malformed);
});

test("environment references stay outside message text in parsed and restored history", () => {
  const context = {
    attachments: ["${SESSION_USER_DIR}/notes.txt", "${SESSION_USER_DIR}/src/"],
    environment: ["${LOCAL}", "${账户}", "${__proto__}"],
  };
  const input = `unchanged draft\n\n\n<workspace-context>\n${JSON.stringify(context)}\n</workspace-context>`;
  assert.deepEqual(splitContext(input), { text: "unchanged draft\n", context });
  const history = normalizeHistory([{ role: "user", message: { content: input }, timestamp: 123 }]);
  assert.equal(history[0].text, "unchanged draft\n");
  assert.deepEqual(history[0].context, context);
  assert.deepEqual(splitContext("draft ${LOCAL}"), { text: "draft ${LOCAL}", context: null });
});

test("stream accumulates fragmented tool calls and separates model iterations", () => {
  const stream = createStream();
  addChunk(stream, { id: "first", choices: [{ index: 0, delta: { content: "Checking ", tool_calls: [{ index: 0, id: "call", function: { name: "file.", arguments: '{"pa' } }] } }] });
  addChunk(stream, { id: "first", choices: [{ index: 0, delta: { content: "files", tool_calls: [{ index: 0, function: { name: "read", arguments: 'th":"a"}' } }] } }] });
  addChunk(stream, { id: "second", choices: [{ index: 0, delta: { content: "Done" } }] });
  addChunk(stream, { id: "second", choices: [] });
  assert.equal(stream.segments.length, 2);
  assert.equal(stream.segments[0].text, "Checking files");
  assert.deepEqual(stream.segments[0].tools[0], { id: "call", function: { name: "file.read", arguments: '{"path":"a"}' } });
  assert.equal(stream.segments[1].text, "Done");
});

test("stream retry discards only the incomplete model attempt", () => {
  const stream = createStream();
  const start = () => addChunk(stream, { id: "host-model-attempt-start" });
  const text = value => addChunk(stream, { id: "reused-id", choices: [{ index: 0, delta: { content: value } }] });
  start();
  text("previous completed turn");
  start();
  text("partial uncommitted response");
  addChunk(stream, { id: "host-model-attempt-retry", choices: [{ index: 0, delta: { content: "retrying" } }] });
  start();
  text("complete response");
  assert.deepEqual(stream.segments.map(s => s.text), ["previous completed turn", "retrying", "complete response"]);
});

test("rendered markdown never treats raw HTML or code as active markup", () => {
  assert.equal(escapeHTML(`<&"'>`), "&lt;&amp;&quot;&#39;&gt;");
  const result = markdown('# Title\n**bold**\n<img src=x onerror=alert(1)>\n```html\n<script>x</script>\n```\n`<svg>`\n[bad](javascript:alert(1))');
  assert.match(result, /<h1>Title<\/h1>/);
  assert.match(result, /<strong>bold<\/strong>/);
  assert.doesNotMatch(result, /<img|<script|<svg|href="javascript:/);
  assert.match(markdown("[link](https://example.com)"), /rel="noopener noreferrer"/);
  assert.match(markdown('```js\n**not bold**'), /<pre><code class="language-js">\*\*not bold\*\*\n<\/code><\/pre>/);
});

test("markdown renders semantic blocks and nested inline formatting", () => {
  const result = markdown([
    "# Title", "", "#### Small title", "", "**bold *emphasis*** and ~~removed~~", "",
    "1. first", "2. second", "   - child", "     - grandchild", "",
    "- [x] done", "- [ ] pending", "",
    "> quoted", ">", "> **bold quote**", "",
    "| Name | Value |", "| :--- | ---: |", "| file | `a.txt` |", "",
    "---", "", "line one", "line two", "",
    "~~~json", '{"value":"<literal>"}', "~~~",
  ].join("\n"));
  for (const tag of ["h1", "h4", "strong", "em", "del", "ol", "ul", "li", "blockquote", "table", "thead", "tbody", "th", "td", "hr", "br"]) {
    assert.match(result, new RegExp(`<${tag}(?:>|\\s)`));
  }
  assert.match(result, /<ul>[\s\S]*<ul>[\s\S]*grandchild/);
  assert.match(result, /checked[^>]*type="checkbox"|type="checkbox"[^>]*checked/);
  assert.match(result, /<code class="language-json">\{&quot;value&quot;:&quot;&lt;literal&gt;&quot;\}\n<\/code>/);
  assert.doesNotMatch(result, /<p>•/);
  assert.equal((result.match(/<input/g) ?? []).length, 2);
});

test("markdown handles incomplete streaming blocks without changing code literals", () => {
  assert.match(markdown("```js\nconst x = '<img>'"), /&lt;img&gt;/);
  assert.match(markdown("```js\nconst x = '<img>'\n```"), /&lt;img&gt;/);
  assert.match(markdown("**partial"), /\*\*partial/);
  assert.match(markdown("**partial**"), /<strong>partial<\/strong>/);
  assert.match(markdown("`**literal**`"), /<code>\*\*literal\*\*<\/code>/);
});

test("markdown rejects active content and unsafe URLs in all link forms", () => {
  for (const href of ["javascript:alert(1)", "JaVaScRiPt:alert(1)", "data:text/html,test", "vbscript:test", "file:///etc/passwd", "java&#x73;cript:alert(1)"]) {
    const result = markdown(`[click](<${href}>)\n\n[ref][id]\n\n[id]: <${href}>\n\n![image](<${href}>)`);
    assert.doesNotMatch(result, /<a |<img/);
  }
  const raw = markdown('<script>alert(1)</script>\n\n<iframe src="https://example.com"></iframe>\n\n<img src=x onerror=alert(1)>');
  assert.doesNotMatch(raw, /<script|<iframe|<img/);
  assert.match(raw, /&lt;script&gt;/);
  const image = markdown('![image](https://example.com/image.png)');
  assert.match(image, /<a href="https:\/\/example.com\/image.png"/);
  assert.doesNotMatch(image, /<img/);
  assert.match(markdown("[link](https://example.com \"a\\\" onclick=\\\"bad\")"), /title="a&quot; onclick=&quot;bad"/);
  assert.match(markdown("https://example.com"), /<a href=/);
  assert.match(markdown("[mail](mailto:a@example.com)"), /href="mailto:a@example.com"/);
});

test("preview routing preserves nested paths and encodes URL metacharacters", () => {
  assert.equal(fileKind("src/Page.TSX"), "source");
  assert.equal(fileKind("README.md"), "markdown");
  assert.equal(fileKind("index.html"), "html");
  assert.equal(fileKind("image.svg"), "image");
  assert.equal(previewURL("session", "a b/中文#?.html"), "/api/sessions/session/preview/a%20b/%E4%B8%AD%E6%96%87%23%3F.html");
});

test("folder uploads preserve relative paths without an attachment-count limit", () => {
  const files = Array.from({ length: 25 }, (_, index) => ({
    name: `file ${index}.txt`, size: index, webkitRelativePath: `项目 #1/src/file ${index}.txt`,
  }));
  const entries = prepareUploads(files, true);
  assert.equal(entries.length, 25);
  assert.equal(entries[0].file, files[0]);
  assert.equal(entries[24].path, "项目 #1/src/file 24.txt");
  assert.deepEqual(prepareUploads([{ name: "notes.txt", size: 0 }]), [
    { file: { name: "notes.txt", size: 0 }, path: "notes.txt" },
  ]);
});

test("upload preflight accepts any file size and validates paths and duplicates", () => {
  const file = (path, size = 1) => ({ name: path.split("/").at(-1), size, webkitRelativePath: path });
  for (const size of [0, 64 * 1024 * 1024, 64 * 1024 * 1024 + 1, 8 * 1024 ** 3]) {
    assert.equal(prepareUploads([file("project/large.bin", size)], true).length, 1);
    assert.equal(prepareUploads([{ name: "large.bin", size }]).length, 1);
  }
  for (const path of ["file.txt", "/project/a.txt", "project/../a.txt", "project/./a.txt", "project//a.txt", "project/a\\b.txt", "project/a\0.txt"]) {
    assert.throws(() => prepareUploads([file(path)], true), /上传路径/);
  }
  assert.throws(() => prepareUploads([file("project/a.txt"), file("project/a.txt")], true), /重复路径/);
  assert.throws(() => prepareUploads([{ name: "same.txt" }, { name: "same.txt" }]), /重复路径/);
  assert.throws(() => prepareUploads([file("first/a.txt"), file("second/b.txt")], true), /同一个文件夹/);
  assert.throws(() => prepareUploads([{ name: "a.txt", size: 0 }], true), /上传路径/);
  assert.throws(() => prepareUploads([{ name: "project/a.txt", size: 0 }]), /上传路径/);
});
