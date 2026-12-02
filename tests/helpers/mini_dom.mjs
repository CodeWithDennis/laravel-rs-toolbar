// Shared lightweight DOM, CSS selector, and HTML parser helpers for Toolbar frontend tests.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

export const TOOLBAR_JS_PATH = fileURLToPath(
  new URL("../../resources/assets/toolbar.js", import.meta.url),
);
export const TOOLBAR_JS_SOURCE = readFileSync(TOOLBAR_JS_PATH, "utf8");

export function decodeHtmlEntities(str) {
  return str
    .replaceAll("&quot;", '"')
    .replaceAll("&#39;", "'")
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">")
    .replaceAll("&amp;", "&");
}

export function parseAttributes(raw) {
  const attrs = new Map();
  const re = /([a-zA-Z0-9_-]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
  for (const m of raw.matchAll(re)) {
    const name = m[1].toLowerCase();
    const val = m[2] ?? m[3] ?? m[4] ?? "";
    attrs.set(name, decodeHtmlEntities(val));
  }
  return attrs;
}

function splitSelectorList(selector) {
  const parts = [];
  let cur = "";
  let inBracket = 0;
  let quote = "";
  for (let i = 0; i < selector.length; i++) {
    const ch = selector[i];
    if (quote) {
      cur += ch;
      if (ch === quote && selector[i - 1] !== "\\") quote = "";
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      cur += ch;
    } else if (ch === "[") {
      inBracket++;
      cur += ch;
    } else if (ch === "]") {
      inBracket--;
      cur += ch;
    } else if (ch === "," && inBracket === 0) {
      parts.push(cur.trim());
      cur = "";
    } else {
      cur += ch;
    }
  }
  if (cur.trim()) parts.push(cur.trim());
  return parts;
}

function splitDescendantTokens(selector) {
  const tokens = [];
  let cur = "";
  let inBracket = 0;
  let quote = "";
  for (let i = 0; i < selector.length; i++) {
    const ch = selector[i];
    if (quote) {
      cur += ch;
      if (ch === quote && selector[i - 1] !== "\\") quote = "";
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      cur += ch;
    } else if (ch === "[") {
      inBracket++;
      cur += ch;
    } else if (ch === "]") {
      inBracket--;
      cur += ch;
    } else if (/\s/.test(ch) && inBracket === 0) {
      if (cur) {
        tokens.push(cur);
        cur = "";
      }
    } else {
      cur += ch;
    }
  }
  if (cur) tokens.push(cur);
  return tokens;
}

function matchesSimpleSelector(el, simple) {
  if (el?.nodeType !== 1) return false;
  let rest = simple;
  const tagMatch = rest.match(/^[a-zA-Z0-9_-]+/);
  if (tagMatch) {
    if (el.tagName !== tagMatch[0].toUpperCase()) return false;
    rest = rest.slice(tagMatch[0].length);
  }
  while (rest.length > 0) {
    if (rest[0] === "#") {
      const m = rest.match(/^#([a-zA-Z0-9_-]+)/);
      if (!m || el.id !== m[1]) return false;
      rest = rest.slice(m[0].length);
    } else if (rest[0] === ".") {
      const m = rest.match(/^\.([a-zA-Z0-9_-]+)/);
      if (!m || !el.classList.contains(m[1])) return false;
      rest = rest.slice(m[0].length);
    } else if (rest[0] === "[") {
      const end = rest.indexOf("]");
      if (end === -1) return false;
      const body = rest.slice(1, end);
      const eq = body.indexOf("=");
      if (eq === -1) {
        if (!el.hasAttribute(body.trim())) return false;
      } else {
        const attrName = body.slice(0, eq).trim();
        let expected = body.slice(eq + 1).trim();
        if (
          (expected.startsWith('"') && expected.endsWith('"')) ||
          (expected.startsWith("'") && expected.endsWith("'"))
        ) {
          expected = expected.slice(1, -1).replace(/\\(.)/g, "$1");
        }
        if (el.getAttribute(attrName) !== expected) return false;
      }
      rest = rest.slice(end + 1);
    } else {
      return false;
    }
  }
  return true;
}

function matchesSingleSelector(el, selector) {
  const tokens = splitDescendantTokens(selector);
  if (!tokens.length) return false;
  if (!matchesSimpleSelector(el, tokens[tokens.length - 1])) return false;
  let cur = el.parentNode;
  for (let i = tokens.length - 2; i >= 0; i--) {
    while (cur && !matchesSimpleSelector(cur, tokens[i])) {
      cur = cur.parentNode;
    }
    if (!cur) return false;
    cur = cur.parentNode;
  }
  return true;
}

export function matchesSelector(el, selector) {
  return splitSelectorList(selector).some((part) => matchesSingleSelector(el, part));
}

export class MiniStyle {
  constructor() {
    this._props = new Map();
    this.cssText = "";
    this.left = "";
    this.width = "";
  }
  setProperty(name, value) {
    this._props.set(name, String(value));
  }
  getPropertyValue(name) {
    return this._props.get(name) ?? "";
  }
}

export class MiniClassList {
  constructor(el) {
    this.el = el;
  }
  _set() {
    const raw = this.el.attrs.get("class") || "";
    return new Set(raw.split(/\s+/).filter(Boolean));
  }
  _write(set) {
    this.el.attrs.set("class", [...set].join(" "));
  }
  contains(cls) {
    return this._set().has(cls);
  }
  add(...classes) {
    const set = this._set();
    for (const c of classes) if (c) set.add(c);
    this._write(set);
  }
  remove(...classes) {
    const set = this._set();
    for (const c of classes) set.delete(c);
    this._write(set);
  }
  toggle(cls, force) {
    const set = this._set();
    const shouldAdd = typeof force === "boolean" ? force : !set.has(cls);
    if (shouldAdd) set.add(cls);
    else set.delete(cls);
    this._write(set);
    return shouldAdd;
  }
}

const VOID_TAGS = new Set(["input", "br", "hr", "img", "meta", "link"]);

export class MiniNode {
  constructor(nodeType) {
    this.nodeType = nodeType;
    this.parentNode = null;
    this.childNodes = [];
    this._listeners = new Map();
  }
  addEventListener(type, fn) {
    if (!this._listeners.has(type)) this._listeners.set(type, []);
    this._listeners.get(type).push(fn);
  }
  removeEventListener(type, fn) {
    const list = this._listeners.get(type);
    if (!list) return;
    const idx = list.indexOf(fn);
    if (idx !== -1) list.splice(idx, 1);
  }
  dispatchEvent(event) {
    const ev = {
      target: this,
      currentTarget: this,
      bubbles: true,
      defaultPrevented: false,
      _stopped: false,
      preventDefault() {
        this.defaultPrevented = true;
      },
      stopPropagation() {
        this._stopped = true;
      },
      ...event,
    };
    let node = this;
    while (node) {
      ev.currentTarget = node;
      const list = node._listeners.get(ev.type) || [];
      for (const fn of list) fn(ev);
      if (ev._stopped || !ev.bubbles) break;
      node = node.parentNode;
    }
    return !ev.defaultPrevented;
  }
  appendChild(child) {
    if (child.parentNode) child.remove();
    child.parentNode = this;
    this.childNodes.push(child);
    return child;
  }
  append(...nodes) {
    for (const n of nodes) this.appendChild(n);
  }
  replaceChildren(...nodes) {
    for (const c of this.childNodes) c.parentNode = null;
    this.childNodes = [];
    for (const n of nodes) this.appendChild(n);
  }
  remove() {
    if (!this.parentNode) return;
    const idx = this.parentNode.childNodes.indexOf(this);
    if (idx !== -1) this.parentNode.childNodes.splice(idx, 1);
    this.parentNode = null;
  }
  get children() {
    return this.childNodes.filter((n) => n.nodeType === 1);
  }
  get firstElementChild() {
    return this.children[0] ?? null;
  }
  get textContent() {
    if (this.nodeType === 3) return this.data;
    return this.childNodes.map((c) => c.textContent).join("");
  }
  set textContent(val) {
    this.replaceChildren(new MiniText(String(val ?? "")));
  }
  querySelectorAll(selector) {
    const out = [];
    const walk = (node) => {
      for (const child of node.childNodes) {
        if (child.nodeType === 1) {
          if (matchesSelector(child, selector)) out.push(child);
          walk(child);
        }
      }
    };
    walk(this);
    return out;
  }
  querySelector(selector) {
    return this.querySelectorAll(selector)[0] ?? null;
  }
  getElementById(id) {
    return this.querySelector(`#${id}`);
  }
}

export class MiniText extends MiniNode {
  constructor(data) {
    super(3);
    this.data = data;
  }
}

export class MiniElement extends MiniNode {
  constructor(tagName, ownerDocument) {
    super(1);
    this.tagName = tagName.toUpperCase();
    this.ownerDocument = ownerDocument;
    this.attrs = new Map();
    this.style = new MiniStyle();
    this.classList = new MiniClassList(this);
    this.scrollTop = 0;
    this.value = "";
    this.href = "";
    this.download = "";
    this.clickCount = 0;
    this.scrollCalls = 0;
    this.shadowRoot = null;
  }
  get id() {
    return this.attrs.get("id") || "";
  }
  set id(v) {
    this.attrs.set("id", String(v));
  }
  get hidden() {
    return this.attrs.has("hidden");
  }
  set hidden(v) {
    if (v) this.attrs.set("hidden", "");
    else this.attrs.delete("hidden");
  }
  get disabled() {
    return this.attrs.has("disabled");
  }
  set disabled(v) {
    if (v) this.attrs.set("disabled", "");
    else this.attrs.delete("disabled");
  }
  getAttribute(name) {
    const key = name.toLowerCase();
    return this.attrs.has(key) ? this.attrs.get(key) : null;
  }
  setAttribute(name, value) {
    this.attrs.set(name.toLowerCase(), String(value));
  }
  removeAttribute(name) {
    this.attrs.delete(name.toLowerCase());
  }
  hasAttribute(name) {
    return this.attrs.has(name.toLowerCase());
  }
  toggleAttribute(name, force) {
    const key = name.toLowerCase();
    const shouldAdd = typeof force === "boolean" ? force : !this.attrs.has(key);
    if (shouldAdd) this.attrs.set(key, "");
    else this.attrs.delete(key);
    return shouldAdd;
  }
  closest(selector) {
    let cur = this;
    while (cur && cur.nodeType === 1) {
      if (matchesSelector(cur, selector)) return cur;
      cur = cur.parentNode;
    }
    return null;
  }
  focus() {
    let root = this;
    while (root.parentNode) root = root.parentNode;
    root.activeElement = this;
    if (this.ownerDocument) this.ownerDocument.activeElement = this;
  }
  scrollIntoView() {
    this.scrollCalls += 1;
  }
  click() {
    this.clickCount += 1;
    if (this.tagName === "A" && this.ownerDocument?._onAnchorClick) {
      this.ownerDocument._onAnchorClick(this);
    }
    return this.dispatchEvent({ type: "click" });
  }
  attachShadow() {
    const sr = new MiniShadowRoot(this, this.ownerDocument);
    this.shadowRoot = sr;
    return sr;
  }
  get innerHTML() {
    return this._rawInnerHTML ?? "";
  }
  set innerHTML(html) {
    const str = String(html ?? "");
    this._rawInnerHTML = str;
    this.replaceChildren();
    parseHtmlInto(this, str, this.ownerDocument);
  }
}

export class MiniShadowRoot extends MiniNode {
  constructor(host, ownerDocument) {
    super(11);
    this.host = host;
    this.ownerDocument = ownerDocument;
    this.adoptedStyleSheets = [];
    this.activeElement = null;
  }
}

export function parseHtmlInto(parent, html, ownerDocument) {
  const stack = [parent];
  const tokenRe =
    /<!--[\s\S]*?-->|<\/([a-zA-Z0-9_-]+)\s*>|<([a-zA-Z0-9_-]+)([^>]*?)(\/?)>|([^<]+)/g;
  for (const m of html.matchAll(tokenRe)) {
    const current = stack[stack.length - 1];
    if (m[1]) {
      const closeTag = m[1].toUpperCase();
      for (let i = stack.length - 1; i > 0; i--) {
        if (stack[i].tagName === closeTag) {
          stack.length = i;
          break;
        }
      }
    } else if (m[2]) {
      const tag = m[2].toLowerCase();
      const el = new MiniElement(tag, ownerDocument);
      const attrs = parseAttributes(m[3] || "");
      for (const [k, v] of attrs) el.attrs.set(k, v);
      if (attrs.has("value")) el.value = attrs.get("value");
      current.appendChild(el);
      if (!m[4] && !VOID_TAGS.has(tag)) {
        stack.push(el);
      }
    } else if (m[5]) {
      current.appendChild(new MiniText(decodeHtmlEntities(m[5])));
    }
  }
}

export function createMiniDocument({ onAnchorClick } = {}) {
  const doc = {
    documentElement: null,
    body: null,
    activeElement: null,
    currentScript: null,
    _onAnchorClick: onAnchorClick || null,
    createElement(tag) {
      return new MiniElement(tag, doc);
    },
    querySelector(selector) {
      return doc.documentElement?.querySelector(selector) ?? null;
    },
    addEventListener() {},
  };
  doc.documentElement = new MiniElement("html", doc);
  doc.body = new MiniElement("body", doc);
  doc.documentElement.appendChild(doc.body);
  return doc;
}

export async function flushMicrotasks(rounds = 16) {
  for (let i = 0; i < rounds; i++) {
    await Promise.resolve();
  }
}

export function createDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}
