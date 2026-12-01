// Regression tests for N+1 highlighting in the Queries panel of resources/assets/lens.js.
// Run with `node --test tests/` (no dependencies). lens.js is a browser IIFE, so it is booted
// unmodified inside a `vm` context with just enough DOM stubs to render the panel.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const SOURCE = readFileSync(new URL("../resources/assets/lens.js", import.meta.url), "utf8");

function stubElement(id = "") {
  const listeners = {};
  const attrs = {};
  const classes = new Set();
  return {
    id,
    innerHTML: "",
    textContent: "",
    value: "",
    hidden: false,
    style: {},
    classList: {
      toggle(name, force) {
        const on = force ?? !classes.has(name);
        if (on) classes.add(name);
        else classes.delete(name);
        return on;
      },
      contains: (name) => classes.has(name),
    },
    listeners,
    attrs,
    setAttribute: (k, v) => {
      attrs[k] = String(v);
    },
    getAttribute: (k) => attrs[k] ?? null,
    removeAttribute: (k) => delete attrs[k],
    addEventListener: (evt, fn) => {
      listeners[evt] = fn;
    },
    appendChild() {},
    append() {},
    querySelector: () => null,
    querySelectorAll: () => [],
  };
}

// Boots lens.js with the Queries tab open and the given captured requests ({ id, statements, truncated_count? }).
async function boot(requests) {
  const elements = {};
  const shadow = stubElement();
  shadow.getElementById = (id) => {
    elements[id] ??= stubElement(id);
    return elements[id];
  };
  const qList = stubElement("q-list");
  const host = stubElement("host");
  host.attachShadow = () => shadow;

  const json = (body) => ({
    ok: true,
    status: 200,
    json: async () => body,
    headers: { get: () => null },
  });
  const fetch = async (url) => {
    if (url === "/_lens/requests") {
      return json({
        requests: requests.map((r) => ({
          id: r.id,
          method: "GET",
          path: `/${r.id}`,
          status: 200,
          collectors: [{ id: "queries", label: "Queries" }],
        })),
      });
    }
    const r = requests.find((req) => url === `/_lens/requests/${req.id}`);
    return json({ id: r.id, collectors: [{ id: "queries", data: r }] });
  };

  const win = {
    innerHeight: 1000,
    fetch,
    localStorage: {
      getItem: (k) =>
        ({ laravel_rust_lens_open: "true", laravel_rust_lens_tab: "queries" })[k] ?? null,
      setItem() {},
    },
    document: {
      currentScript: null,
      querySelector: () => null,
      createElement: (tag) => (tag === "div" ? host : stubElement(tag)),
      documentElement: stubElement("html"),
    },
    XMLHttpRequest: class {},
    MutationObserver: class {
      observe() {}
    },
    CustomEvent: class {},
    Node: class {},
    addEventListener() {},
    dispatchEvent() {},
  };
  win.window = win.self = win.top = win;
  vm.runInNewContext(SOURCE, win);
  await settle();

  const panel = elements.panel;
  // Rows are re-rendered into #q-list when a filter toggles.
  panel.querySelector = (sel) => (sel === "#q-list" ? qList : null);
  return {
    panel,
    qList,
    async click(action, attrs = {}) {
      const button = stubElement();
      button.setAttribute("data-action", action);
      for (const [name, value] of Object.entries(attrs)) button.setAttribute(name, value);
      button.closest = () => button;
      await shadow.listeners.click({ target: button });
      return button;
    },
    async select(id) {
      shadow.listeners.change({ target: { id: "req-select", value: id } });
      await settle();
    },
  };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

const sql = (s, ms = 1) => ({ sql: s, elapsed_ms: ms, connection: "sqlite", driver: "sqlite" });
const N1_SQL = 'select * from "posts" where "user_id" = ?';
const nPlusOneRequest = {
  id: "a",
  statements: [
    sql('select * from "users"'),
    sql(N1_SQL, 1.5),
    sql(N1_SQL, 1.5),
    sql(N1_SQL, 1.5),
    sql('select * from "tags"'),
    sql('select * from "tags"'),
  ],
};

const count = (html, re) => (html.match(re) || []).length;
// An N+1 group is one `q-group` card whose `q-run`s show only while expanded; other queries are `q-row`s.
const n1Runs = (html) => count(html, /class="q-run"/g);
const n1Groups = (html) => count(html, /class="q-group( open)?"/g);
const allRows = (html) => count(html, /class="q-row"|class="q-group( dup)?( open)?"/g);
const dupGroups = (html) => count(html, /class="q-group dup( open)?"/g);

test("flags SQL repeated >= 3 times as N+1, but not pairs", async () => {
  const { panel } = await boot([nPlusOneRequest]);
  assert.equal(allRows(panel.innerHTML), 3);
  assert.equal(n1Groups(panel.innerHTML), 1);
  assert.equal(dupGroups(panel.innerHTML), 1, "the repeated pair is an exact-duplicate group");
  assert.doesNotMatch(panel.innerHTML, /class="q-group open"/, "a group starts collapsed");
  assert.match(panel.innerHTML, /<b>3×<\/b><i>N\+1<\/i>/);
  assert.match(panel.innerHTML, /title="This query ran 3 times, 4\.50ms in total"/);
  assert.match(panel.innerHTML, /data-action="toggle-n1" aria-pressed="false">3 N\+1 queries</);
});

test("a group expands in place and stays expanded across re-renders", async () => {
  const lens = await boot([nPlusOneRequest]);
  const group = { "data-group": `n1:${N1_SQL}` };
  assert.equal(
    n1Runs(lens.panel.innerHTML),
    5,
    "runs are always in the DOM so CSS can animate them",
  );
  assert.doesNotMatch(lens.panel.innerHTML, /class="q-group open"/);

  const head = await lens.click("toggle-group", group);
  assert.ok(head.classList.contains("open"), "the card gets the open class in place");
  assert.equal(head.getAttribute("aria-expanded"), "true");

  await lens.click("toggle-n1"); // any re-render keeps the group open
  assert.match(lens.qList.innerHTML, /class="q-group open"/);

  const closed = await lens.click("toggle-group", group);
  assert.ok(!closed.classList.contains("open"));
  assert.equal(closed.getAttribute("aria-expanded"), "false");
});
test("exact duplicates stack into an expandable orange card, different bindings do not", async () => {
  const bound = (query, value) => ({ ...sql(query), bindings: [{ value }] });
  const users = "select * from users where id = ?";
  const lens = await boot([
    {
      id: "a",
      statements: [
        bound(users, "1"),
        bound(users, "1"),
        bound("select * from tags where id = ?", "1"),
      ],
    },
  ]);
  assert.equal(dupGroups(lens.panel.innerHTML), 1);
  assert.match(lens.panel.innerHTML, /<b>2×<\/b><i>Dup<\/i>/);
  assert.equal(allRows(lens.panel.innerHTML), 2, "one duplicate card plus the distinct query");
  assert.equal(n1Groups(lens.panel.innerHTML), 0);

  const head = await lens.click("toggle-group", {
    "data-group": "dup:select * from users where id = ?\x011",
  });
  assert.ok(head.classList.contains("open"));
  assert.equal(n1Runs(lens.panel.innerHTML), 2);
});

test("no N+1 badge or summary button below the threshold", async () => {
  const { panel } = await boot([{ id: "a", statements: nPlusOneRequest.statements.slice(0, 3) }]);
  assert.equal(n1Groups(panel.innerHTML), 0);
  assert.doesNotMatch(panel.innerHTML, /toggle-n1|N\+1/);
});

test("truncated requests show the count as a lower bound (≥)", async () => {
  const { panel } = await boot([{ ...nPlusOneRequest, truncated_count: 5 }]);
  assert.match(panel.innerHTML, /<b>≥3×<\/b>/);
  assert.match(panel.innerHTML, /title="This query ran at least 3 times/);
});

test("missing, null or empty SQL is never grouped as N+1", async () => {
  const statements = [
    {},
    {},
    {},
    { sql: null },
    { sql: null },
    { sql: null },
    sql(""),
    sql(""),
    sql(""),
  ];
  const { panel } = await boot([{ id: "a", statements }]);
  assert.equal(allRows(panel.innerHTML), 9);
  assert.equal(n1Groups(panel.innerHTML), 0);
  assert.doesNotMatch(panel.innerHTML, /toggle-n1/);
});

test("toggle-n1 filters rows to N+1 queries and back", async () => {
  const lens = await boot([nPlusOneRequest]);
  const on = await lens.click("toggle-n1");
  assert.equal(on.getAttribute("aria-pressed"), "true");
  assert.equal(allRows(lens.qList.innerHTML), 1);
  assert.equal(n1Groups(lens.qList.innerHTML), 1);

  const off = await lens.click("toggle-n1");
  assert.equal(off.getAttribute("aria-pressed"), "false");
  assert.equal(allRows(lens.qList.innerHTML), 3);
});

test("an active N+1 filter does not hide everything on a request without N+1", async () => {
  const clean = {
    id: "b",
    statements: [sql('select * from "users"'), sql('select * from "tags"')],
  };
  const lens = await boot([nPlusOneRequest, clean]);
  await lens.click("toggle-n1");
  await lens.select("b");
  assert.equal(allRows(lens.panel.innerHTML), 2);
  assert.doesNotMatch(lens.panel.innerHTML, /toggle-n1/);
});
