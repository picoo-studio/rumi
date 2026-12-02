import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { Script } from "node:vm";

const preferenceKey = "context-lens.theme";
const script = new Script(readFileSync(new URL("./web/theme.js", import.meta.url), "utf8"));

class Element {
  constructor() {
    this.label = { textContent: "" };
    this.attributes = {};
  }
  closest() { return this.button; }
  querySelector(selector) {
    assert.equal(selector, "[data-theme-label]");
    return this.label;
  }
  setAttribute(name, value) { this.attributes[name] = value; }
}

function createPage({ preference = null, readError, writeError, storageError } = {}) {
  const root = { dataset: { theme: "dark" } };
  const colorScheme = { content: "dark" };
  const buttons = [new Element(), new Element()];
  for (const button of buttons) button.button = button;
  const documentEvents = new Map(), windowEvents = new Map();
  const reads = [], writes = [], warnings = [];
  let mounted = false;
  const context = {
    DOMException, Element,
    console: { warn: (...args) => warnings.push(args) },
    document: {
      documentElement: root,
      querySelector: (selector) => {
        assert.equal(selector, 'meta[name="color-scheme"]');
        return colorScheme;
      },
      querySelectorAll: (selector) => {
        assert.equal(selector, "[data-theme-toggle]");
        return mounted ? buttons : [];
      },
      addEventListener: (name, listener) => documentEvents.set(name, listener),
    },
    window: {
      addEventListener: (name, listener) => windowEvents.set(name, listener),
      localStorage: {
        getItem: (key) => {
          reads.push(key);
          if (readError) throw readError;
          return preference;
        },
        setItem: (key, value) => {
          writes.push([key, value]);
          if (writeError) throw writeError;
        },
      },
    },
  };
  if (storageError) Object.defineProperty(context.window, "localStorage", { get: () => { throw storageError; } });
  script.runInNewContext(context);
  return {
    root, colorScheme, buttons, reads, writes, warnings,
    mount: () => { mounted = true; },
    ready: () => { mounted = true; documentEvents.get("DOMContentLoaded")(); },
    click: (target = buttons[0]) => documentEvents.get("click")({ target }),
    storage: (key, newValue) => windowEvents.get("storage")({ key, newValue }),
  };
}

function assertControls(page, theme) {
  assert.equal(page.root.dataset.theme, theme);
  assert.equal(page.colorScheme.content, theme);
  const label = theme === "dark" ? "亮色模式" : "暗色模式";
  for (const button of page.buttons) {
    assert.equal(button.label.textContent, label);
    assert.equal(button.attributes["aria-label"], `切换到${label}`);
    assert.equal(button.title, `切换到${label}`);
  }
}

for (const preference of [null, "dark", "light", "", "invalid"]) {
  test(`restoring ${JSON.stringify(preference)} before controls are parsed`, () => {
    const page = createPage({ preference });
    const theme = preference === "light" ? "light" : "dark";
    assert.equal(page.root.dataset.theme, theme);
    assert.equal(page.colorScheme.content, theme);
    assert.deepEqual(page.reads, [preferenceKey]);
    assert.deepEqual(page.writes, []);
    assert.equal(page.warnings.length, preference === "" || preference === "invalid" ? 1 : 0);
    page.ready();
    assertControls(page, theme);
  });
}

test("both controls and nested SVG targets toggle and save the same preference", () => {
  const page = createPage();
  page.mount();
  const icon = new Element();
  icon.button = page.buttons[0];
  page.click(icon);
  assertControls(page, "light");
  page.ready();
  page.click(page.buttons[1]);
  assertControls(page, "dark");
  assert.deepEqual(page.writes, [[preferenceKey, "light"], [preferenceKey, "dark"]]);
  page.click(new Element());
  page.click(null);
  assert.equal(page.writes.length, 2);
});

for (const source of ["readError", "storageError"]) {
  test(`blocked storage ${source} warns without disabling switching`, () => {
    const page = createPage({ [source]: new DOMException("blocked", "SecurityError") });
    page.ready();
    assertControls(page, "dark");
    assert.equal(page.warnings.length, 1);
    page.click();
    assertControls(page, "light");
    assert.equal(page.warnings.length, source === "storageError" ? 2 : 1);
  });
}

for (const name of ["SecurityError", "QuotaExceededError"]) {
  test(`saving with ${name} warns but keeps the selected theme`, () => {
    const page = createPage({ writeError: new DOMException("blocked", name) });
    page.ready();
    page.click();
    assertControls(page, "light");
    assert.equal(page.warnings.length, 1);
    assert.match(page.warnings[0][0], /无法保存/);
  });
}

test("unexpected storage errors are not swallowed", () => {
  const error = new TypeError("unexpected");
  assert.throws(() => createPage({ readError: error }), (actual) => actual === error);
  const page = createPage({ writeError: error });
  page.ready();
  assert.throws(() => page.click(), (actual) => actual === error);
  assert.equal(page.warnings.length, 0);
});

test("other tabs update both controls without writing back", () => {
  const page = createPage();
  page.ready();
  page.storage("other-preference", "light");
  assertControls(page, "dark");
  page.storage(preferenceKey, "light");
  assertControls(page, "light");
  page.storage(null, null);
  assertControls(page, "dark");
  page.storage(preferenceKey, "invalid");
  assertControls(page, "dark");
  assert.equal(page.warnings.length, 1);
  assert.deepEqual(page.writes, []);
});

const stylesheet = readFileSync(new URL("./web/styles.css", import.meta.url), "utf8");
const palettePattern = /:root(?:\[data-theme="light"\])? \{([\s\S]*?)\n\}/g;
const paletteBlocks = [...stylesheet.matchAll(palettePattern)];

test("all component colors use defined theme variables", () => {
  assert.equal(paletteBlocks.length, 2);
  const hardcodedColor = stylesheet.replace(palettePattern, "").match(/#[\da-f]{3,8}\b/i)?.[0];
  assert.equal(hardcodedColor, undefined, "component colors must use theme variables");
  const variables = new Set([...stylesheet.matchAll(/(--[\w-]+):/g)].map((match) => match[1]));
  for (const [, variable] of stylesheet.matchAll(/var\((--[\w-]+)\)/g)) {
    assert.ok(variables.has(variable), `undefined ${variable}`);
  }
  const names = paletteBlocks.map((block) => new Set([...block[1].matchAll(/(--[\w-]+):/g)].map((match) => match[1])));
  for (const name of names[0]) {
    if (name !== "--mono") assert.ok(names[1].has(name), `light theme must define ${name}`);
  }
});

function luminance(hex) {
  const channels = hex.match(/[\da-f]{2}/gi).map((part) => parseInt(part, 16) / 255)
    .map((part) => part <= 0.04045 ? part / 12.92 : ((part + 0.055) / 1.055) ** 2.4);
  return channels[0] * 0.2126 + channels[1] * 0.7152 + channels[2] * 0.0722;
}

for (const [index, block] of paletteBlocks.entries()) {
  test(`${index === 0 ? "dark" : "light"} text colors meet 4.5:1 contrast`, () => {
    const palette = Object.fromEntries([...block[1].matchAll(/(--[\w-]+): (#[\da-f]{6});/gi)].map((match) => [match[1], luminance(match[2])]));
    const pairs = [];
    const backgrounds = ["bg", "surface", "raised", "inset", "hover", "teal-soft", "amber-soft", "red-soft", "blue-soft", "purple-soft", "neutral-soft"];
    for (const foreground of ["text", "secondary", "muted"]) {
      for (const background of backgrounds) pairs.push([foreground, background]);
    }
    for (const accent of ["teal", "amber", "red", "blue", "purple"]) {
      for (const background of ["surface", "raised", `${accent}-soft`]) pairs.push([accent, background]);
    }
    for (const [foreground, background] of pairs) {
      const a = palette[`--${foreground}`], b = palette[`--${background}`];
      const contrast = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
      assert.ok(contrast >= 4.5, `${foreground} on ${background}: ${contrast.toFixed(2)}:1`);
    }
  });
}
