// Regression tests for N+1 highlighting in the Queries panel of resources/assets/toolbar.js.
// Run with `node --test tests/*.test.mjs` (no dependencies). toolbar.js is a browser IIFE, so it is booted
// unmodified inside a `vm` context with just enough DOM stubs to render the panel.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const SOURCE = readFileSync(new URL("../resources/assets/toolbar.js", import.meta.url), "utf8");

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

// Boots toolbar.js with the Queries tab open and the given captured requests ({ id, statements, truncated_count? }).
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
    if (url === "/_toolbar/requests") {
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
    const r = requests.find((req) => url === `/_toolbar/requests/${encodeURIComponent(req.id)}`);
    return json({ id: r.id, collectors: [{ id: "queries", data: r }] });
  };

  const win = {
    innerHeight: 1000,
    fetch,
    localStorage: {
      getItem: (k) =>
        ({ laravel_rs_toolbar_open: "true", laravel_rs_toolbar_tab: "queries" })[k] ?? null,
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
  panel.getBoundingClientRect = () => ({ top: 280 });
  // Rows are re-rendered into #q-list when a filter toggles.
  panel.querySelector = (sel) => (sel === "#q-list" ? qList : null);
  return {
    panel,
    qList,
    async click(action, attrs = {}, { rectTop = 300 } = {}) {
      const button = stubElement();
      button.setAttribute("data-action", action);
      for (const [name, value] of Object.entries(attrs)) button.setAttribute(name, value);
      // `closest` honours its selector, so the in-place toggle must find the real card.
      const card = stubElement();
      const runsEl = stubElement();
      runsEl.toggleAttribute = (name, on) => {
        if (name === "inert") runsEl.inert = on;
        return on;
      };
      card.querySelector = (selector) => (selector === ".q-runs" ? runsEl : null);
      button.card = card;
      button.runsEl = runsEl;
      button.closest = (selector) => (selector === ".q-group" ? card : button);
      button.focus = () => {
        button.focused = true;
      };
      button.getBoundingClientRect = () => ({ top: rectTop });
      button.scrollIntoView = (options) => {
        button.scrolledTo = options;
      };
      await shadow.listeners.click({ target: button });
      return button;
    },
    setFilter(value) {
      const input = stubElement();
      input.setAttribute("data-action", "filter-queries");
      input.value = value;
      shadow.listeners.input({ target: input });
    },
    async select(id) {
      shadow.listeners.change({ target: { id: "req-select", value: id } });
      await settle();
    },
  };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

// A captured statement; `values` become known bindings, `null` an opaque one.
const q = (sqlText, { ms = 1, values = [], location = "src/app.rs:1" } = {}) => ({
  sql: sqlText,
  elapsed_ms: ms,
  connection: "sqlite",
  driver: "sqlite",
  location,
  bindings: values.map((value) => ({ type_name: "i64", value })),
});
const POSTS = 'select * from "posts" where "user_id" = ?';
const repeat = (sqlText, n, options = (i) => ({ values: [String(i)] })) =>
  Array.from({ length: n }, (_, i) => q(sqlText, options(i)));

const count = (html, re) => (html.match(re) || []).length;
const runs = (html) => count(html, /class="q-run"[ >]/g);
const cards = (html) => count(html, /class="q-group( dup)?( open)?"/g);
const n1Cards = (html) => count(html, /class="q-group( open)?"/g);
const dupCards = (html) => count(html, /class="q-group dup( open)?"/g);
const plainRows = (html) => count(html, /class="q-row( q-dup)?"[ >]/g);
const groupId = (html) => html.match(/data-group="([^"]*)"/)?.[1];

test("SQL repeated >= 3 times with varying bindings is an N+1 card; pairs stay plain rows", async () => {
  const { panel } = await boot([
    {
      id: "a",
      statements: [
        q('select * from "users"'),
        ...repeat(POSTS, 3, (i) => ({ ms: 1.5, values: [i] })),
        ...repeat("select 2", 2),
      ],
    },
  ]);
  const html = panel.innerHTML;
  assert.equal(n1Cards(html), 1);
  assert.equal(plainRows(html), 3, "users + the two-run pair");
  assert.equal(runs(html), 3);
  assert.match(html, /<b>3×<\/b><i>N\+1<\/i>/);
  assert.match(html, /title="This query ran 3 times, 4\.50ms in total"/);
  assert.match(html, /aria-label="3 N\+1 queries, 4\.50ms total: select \* from &quot;posts&quot;/);
  assert.match(html, /data-action="toggle-n1" aria-pressed="false">3 N\+1 queries</);
  assert.doesNotMatch(html, /class="q-group open"/, "cards start collapsed");
  assert.match(html, /<div class="q-runs" inert>/, "collapsed runs are inert");
  assert.doesNotMatch(html, /Showing \d+ of \d+ runs/, "no note when every run is listed");
});

test("the same SQL and bindings every time is an exact-duplicate card, not N+1", async () => {
  const same = (n) => repeat("select * from settings", n, () => ({ ms: 1, values: ["x"] }));
  for (const n of [2, 5]) {
    const { panel } = await boot([{ id: "a", statements: same(n) }]);
    assert.equal(dupCards(panel.innerHTML), 1, `${n} runs`);
    assert.equal(n1Cards(panel.innerHTML), 0, `${n} runs`);
    assert.match(panel.innerHTML, new RegExp(`<b>${n}×</b><i>Dup</i>`));
    assert.match(panel.innerHTML, new RegExp(`ran ${n} times, ${n}\\.00ms in total`));
    assert.doesNotMatch(panel.innerHTML, /toggle-n1/);
  }
  const { panel } = await boot([{ id: "a", statements: repeat("select 1", 3, () => ({})) }]);
  assert.equal(dupCards(panel.innerHTML), 1, "no bindings at all is an exact repeat too");
});

test("opaque bindings can't be compared, so three runs are N+1", async () => {
  const opaque = repeat("select * from t where id = ?", 3, () => ({ values: [null] }));
  const { panel } = await boot([{ id: "a", statements: opaque }]);
  assert.equal(n1Cards(panel.innerHTML), 1);
  assert.equal(dupCards(panel.innerHTML), 0);
});

test("a query that is both N+1 and partly duplicated shows as N+1 and marks the repeats", async () => {
  const statements = ["5", "5", "9"].map((v) => q(POSTS, { values: [v] }));
  const { panel } = await boot([{ id: "a", statements }]);
  assert.equal(n1Cards(panel.innerHTML), 1);
  assert.equal(dupCards(panel.innerHTML), 0);
  assert.equal(count(panel.innerHTML, />Duplicate</g), 2, "only the two identical runs");
});

test("truncated requests show the count as a lower bound (≥)", async () => {
  const { panel } = await boot([{ id: "a", statements: repeat(POSTS, 3), truncated_count: 5 }]);
  assert.match(panel.innerHTML, /<b>≥3×<\/b>/);
  assert.match(panel.innerHTML, /ran at least 3 times/);
  assert.match(panel.innerHTML, /aria-label="≥3 N\+1 queries/);
});

test("duplicate cards are lower bounds too when the request was truncated, and carry no Duplicate badge", async () => {
  const same = repeat("select * from settings", 2, () => ({ values: ["x"] }));
  const { panel } = await boot([{ id: "a", statements: same, truncated_count: 5 }]);
  assert.match(panel.innerHTML, /<b>≥2×<\/b><i>Dup<\/i>/);
  assert.match(panel.innerHTML, /ran at least 2 times/);
  assert.doesNotMatch(panel.innerHTML, />Duplicate</, "the whole card already says Dup");
});

test("bindings that only differ by separators are not mistaken for exact duplicates", async () => {
  const sqlText = "select * from t where a = ? and b = ?";
  const statements = [
    q(sqlText, { values: ["a\0b"] }),
    q(sqlText, { values: ["a", "b"] }),
    q("select 1", { values: [] }),
    q("select 1", { values: [""] }),
  ];
  const { panel } = await boot([{ id: "a", statements }]);
  assert.equal(cards(panel.innerHTML), 0);
  assert.equal(plainRows(panel.innerHTML), 4);
});

test("missing, zero, negative or non-finite timings never leak NaN, Infinity or negative durations", async () => {
  const odd = [undefined, 0, -3, Number.POSITIVE_INFINITY, "oops"].flatMap((ms, i) =>
    repeat(`select ${i}`, 3, (n) => ({ values: [n], ms })),
  );
  const plain = [undefined, -3, Number.POSITIVE_INFINITY].map((ms, i) => q(`plain ${i}`, { ms }));
  const { panel } = await boot([{ id: "a", statements: [...odd, ...plain] }]);
  assert.equal(plainRows(panel.innerHTML), 3, "plain rows are covered too");
  assert.doesNotMatch(panel.innerHTML, /NaN|Infinity/);
  assert.doesNotMatch(panel.innerHTML, />-\d/, "no negative durations");
});

test("statements without SQL are never grouped", async () => {
  const statements = [
    ...Array(3).fill({}),
    ...Array(3).fill({ sql: null }),
    ...repeat("", 3, () => ({})),
    ...repeat("", 3, (i) => ({ values: [i] })),
    // varying bindings, but still no SQL to group on
    ...[1, 2, 3].map((value) => ({ bindings: [{ value }] })),
  ];
  const { panel } = await boot([{ id: "a", statements }]);
  assert.equal(cards(panel.innerHTML), 0);
  assert.equal(plainRows(panel.innerHTML), 15);
  assert.doesNotMatch(panel.innerHTML, /toggle-n1/);
});

test("runs are in the DOM; toggling opens the card in place with a stable id", async () => {
  const toolbar = await boot([{ id: "a", statements: repeat(POSTS, 3) }]);
  const id = groupId(toolbar.panel.innerHTML);
  assert.match(id, /^[\w-]+:\d+$/, "a safe token, never raw SQL");
  assert.equal(runs(toolbar.panel.innerHTML), 3, "always rendered so CSS can animate them");

  const head = await toolbar.click("toggle-group", { "data-group": id });
  assert.ok(head.card.classList.contains("open"), "the card (not the button) gets `open`");
  assert.equal(head.getAttribute("aria-expanded"), "true");

  await toolbar.click("toggle-n1"); // any re-render keeps it open
  assert.match(toolbar.qList.innerHTML, /class="q-group open"/);
  assert.match(toolbar.qList.innerHTML, /aria-expanded="true"/);

  const closed = await toolbar.click("toggle-group", { "data-group": id });
  assert.ok(!closed.card.classList.contains("open"));
  assert.equal(closed.getAttribute("aria-expanded"), "false");
  assert.ok(closed.focused, "focus moves back to the header on collapse");
});

test("group ids survive the HTML attribute round trip for awkward SQL and bindings", async () => {
  const awkward = [
    ...repeat("select \"a\"\r\n from 't' where a = ? and b = ? <&>", 3, (i) => ({
      values: [i, "x\0y"],
    })),
    ...repeat("select 1 where a = ? and b = ?", 2, () => ({ values: ["1", "2"] })),
  ];
  const toolbar = await boot([{ id: "a", statements: awkward }]);
  const ids = [...toolbar.panel.innerHTML.matchAll(/data-group="([^"]*)"/g)].map((m) => m[1]);
  assert.equal(ids.length, 2);
  for (const id of ids) assert.match(id, /^[\w-]+:\d+$/);

  for (const id of ids) await toolbar.click("toggle-group", { "data-group": id });
  toolbar.setFilter(""); // re-render
  assert.equal(count(toolbar.qList.innerHTML, /class="q-group( dup)? open"/g), 2, "both stay open");
});

test("filters shrink the listed runs but the tile and total still describe the whole group", async () => {
  const statements = [
    q(POSTS, { values: ["1"], location: "a.rs:1" }),
    q(POSTS, { values: ["2"], location: "b.rs:2" }),
    q(POSTS, { values: ["3"], location: "b.rs:2" }),
  ];
  const toolbar = await boot([{ id: "a", statements }]);
  toolbar.setFilter("b.rs");
  const html = toolbar.qList.innerHTML;
  assert.equal(runs(html), 2);
  assert.match(html, /<b>3×<\/b>/);
  assert.match(html, /Showing 2 of 3 runs/);
});

test("the render cap counts cards, so one big group never hides distinct queries", async () => {
  const statements = [...repeat(POSTS, 600), q("select distinct_one")];
  const { panel } = await boot([{ id: "a", statements }]);
  assert.equal(n1Cards(panel.innerHTML), 1);
  assert.equal(runs(panel.innerHTML), 600, "all runs live inside the one card");
  assert.match(panel.innerHTML, /select distinct_one/);
  assert.doesNotMatch(panel.innerHTML, /Showing first/);

  const many = Array.from({ length: 600 }, (_, i) => q(`select ${i}`));
  const capped = await boot([{ id: "a", statements: many }]);
  assert.equal(plainRows(capped.panel.innerHTML), 500);
  assert.match(capped.panel.innerHTML, /Showing first 500 of 600 results/);
});

test("the sparkline buckets long groups so it still covers every run", async () => {
  const bars = (html) => count(html, /<rect x=/g);
  const long = await boot([{ id: "a", statements: repeat(POSTS, 30) }]);
  assert.equal(bars(long.panel.innerHTML), 12);
  const short = await boot([{ id: "a", statements: repeat(POSTS, 4) }]);
  assert.equal(bars(short.panel.innerHTML), 4);

  const spike = repeat(POSTS, 30, (i) => ({ ms: i === 29 ? 30 : 1, values: [i] }));
  const html = (await boot([{ id: "a", statements: spike }])).panel.innerHTML;
  const heights = [...html.matchAll(/<rect x="\d+" y="\d+" width="3" height="(\d+)"/g)].map(
    (m) => +m[1],
  );
  assert.equal(heights.at(-1), 18, "the slowest run in the last bucket is full height");
  assert.ok(heights.slice(0, -1).every((h) => h < 18));
});

test("one location is shown once in the header; differing locations are shown per run", async () => {
  const same = await boot([{ id: "a", statements: repeat(POSTS, 3) }]);
  assert.equal(count(same.panel.innerHTML, /src\/app\.rs:1/g), 1);
  const mixed = await boot([
    { id: "a", statements: repeat(POSTS, 3, (i) => ({ values: [i], location: `f${i}.rs:1` })) },
  ]);
  for (const f of ["f0.rs:1", "f1.rs:1", "f2.rs:1"])
    assert.match(mixed.panel.innerHTML, new RegExp(f));
});

test("every user-controlled value is escaped, in headers and in runs", async () => {
  const evil = "<img src=x onerror=alert(1)>";
  const hostile = (location) =>
    repeat(`select '${evil}' as "q"`, 3, (i) => ({ values: [evil + i], location })).map((s) => ({
      ...s,
      connection: evil,
      driver: `"${evil}`,
      bindings: [...s.bindings, { type_name: evil, value: null }],
    }));
  for (const location of [`${evil}:1`, null]) {
    // one shared location shows in the header, varying locations in each run
    const statements = location
      ? hostile(location)
      : hostile("x").map((s, i) => ({ ...s, location: `${evil}:${i}` }));
    const { panel } = await boot([{ id: "a", statements }]);
    assert.doesNotMatch(panel.innerHTML, /<img/);
    assert.doesNotMatch(panel.innerHTML, /onerror=alert\(1\)>/);
    assert.match(panel.innerHTML, /&lt;img src=x onerror=alert\(1\)&gt;/);
  }
});

test("a hostile request id cannot break out of the data-group attribute", async () => {
  const id = 'a"onmouseover="alert(1)';
  const { panel } = await boot([{ id, statements: repeat(POSTS, 3) }]);
  assert.doesNotMatch(panel.innerHTML, /data-group="[^"]*"onmouseover/);
  assert.match(panel.innerHTML, /data-group="a&quot;onmouseover=&quot;alert\(1\):0"/);
});

test("decorative parts are hidden from assistive tech, and there is one Copy button per group", async () => {
  const { panel } = await boot([{ id: "a", statements: repeat(POSTS, 3) }]);
  const html = panel.innerHTML;
  assert.match(html, /class="q-tile"[^>]*aria-hidden="true"/);
  assert.match(html, /class="q-total" aria-hidden="true"/);
  assert.match(html, /class="q-spark"[^>]*aria-hidden="true"/);
  assert.match(html, /class="q-chevron" aria-hidden="true"/);
  assert.equal(count(html, /data-copy-idx=/g), 1, "no copy button per run");
});

test("toggle-n1 filters to N+1 cards and back", async () => {
  const toolbar = await boot([
    {
      id: "a",
      statements: [
        q("select 1"),
        ...repeat(POSTS, 3),
        ...repeat("select 2", 3, () => ({ values: ["z"] })),
      ],
    },
  ]);
  const on = await toolbar.click("toggle-n1");
  assert.equal(on.getAttribute("aria-pressed"), "true");
  assert.equal(n1Cards(toolbar.qList.innerHTML), 1);
  assert.equal(dupCards(toolbar.qList.innerHTML), 0);
  assert.equal(plainRows(toolbar.qList.innerHTML), 0);
  await toolbar.click("toggle-n1");
  assert.equal(cards(toolbar.qList.innerHTML), 2);
  assert.equal(plainRows(toolbar.qList.innerHTML), 1);
});

test("toggle-dups keeps only exact repeats, and combines with the N+1 filter", async () => {
  const statements = [
    q("select 1"),
    ...repeat(POSTS, 3),
    ...repeat("select 2", 3, () => ({ values: ["z"] })),
  ];
  const toolbar = await boot([{ id: "a", statements }]);
  await toolbar.click("toggle-dups");
  assert.equal(dupCards(toolbar.qList.innerHTML), 1);
  assert.equal(n1Cards(toolbar.qList.innerHTML), 0);
  assert.equal(plainRows(toolbar.qList.innerHTML), 0);
  await toolbar.click("toggle-n1");
  assert.match(toolbar.qList.innerHTML, /No queries match/, "no run is both");
});

test("an active N+1 filter does not hide everything on a request without N+1", async () => {
  const clean = { id: "b", statements: [q("select 1"), q("select 2")] };
  const toolbar = await boot([{ id: "a", statements: repeat(POSTS, 3) }, clean]);
  await toolbar.click("toggle-n1");
  await toolbar.select("b");
  assert.equal(plainRows(toolbar.panel.innerHTML), 2);
  assert.doesNotMatch(toolbar.panel.innerHTML, /toggle-n1/);
});

test("the group id stays the same when a filter hides the group's first run", async () => {
  const statements = [
    q(POSTS, { values: ["1"], location: "a.rs:1" }),
    q(POSTS, { values: ["2"], location: "b.rs:2" }),
    q(POSTS, { values: ["3"], location: "b.rs:2" }),
  ];
  const toolbar = await boot([{ id: "a", statements }]);
  const before = groupId(toolbar.panel.innerHTML);
  toolbar.setFilter("b.rs");
  assert.equal(groupId(toolbar.qList.innerHTML), before);
});

test("open state belongs to its request: another request's card starts closed", async () => {
  const toolbar = await boot([
    { id: "a", statements: repeat(POSTS, 3) },
    { id: "b", statements: repeat(POSTS, 3) },
  ]);
  await toolbar.select("a");
  const idA = groupId(toolbar.panel.innerHTML);
  await toolbar.click("toggle-group", { "data-group": idA });
  await toolbar.select("b");
  assert.notEqual(groupId(toolbar.panel.innerHTML), idA);
  assert.doesNotMatch(toolbar.panel.innerHTML, /class="q-group open"/);
  await toolbar.select("a");
  assert.match(
    toolbar.panel.innerHTML,
    /class="q-group open"/,
    "and it is still open when you come back",
  );
});

test("collapsing makes the runs inert at once; opening makes them reachable again", async () => {
  const toolbar = await boot([{ id: "a", statements: repeat(POSTS, 3) }]);
  const id = groupId(toolbar.panel.innerHTML);
  const opened = await toolbar.click("toggle-group", { "data-group": id });
  assert.equal(opened.runsEl.inert, false);
  const closed = await toolbar.click("toggle-group", { "data-group": id });
  assert.equal(closed.runsEl.inert, true);
});

test("filter button state survives a full re-render", async () => {
  const toolbar = await boot([
    { id: "a", statements: repeat(POSTS, 3) },
    { id: "b", statements: repeat(POSTS, 3) },
  ]);
  await toolbar.click("toggle-n1");
  await toolbar.select("b");
  assert.match(toolbar.panel.innerHTML, /data-action="toggle-n1" aria-pressed="true"/);
});

test("the duplicates filter is ignored on a request without duplicates", async () => {
  const toolbar = await boot([
    { id: "a", statements: repeat("select 2", 2, () => ({ values: ["z"] })) },
    { id: "b", statements: [q("select 1"), q("select 3")] },
  ]);
  await toolbar.click("toggle-dups");
  await toolbar.select("b");
  assert.equal(plainRows(toolbar.panel.innerHTML), 2);
});

test("the copy button of a group copies its first run, and the footer says how many are listed", async () => {
  const statements = [
    q("select 1"),
    ...repeat(POSTS, 3, (i) => ({ values: [i], location: `f${i}.rs:1` })),
  ];
  const toolbar = await boot([{ id: "a", statements }]);
  toolbar.setFilter("f2.rs");
  assert.match(toolbar.qList.innerHTML, /Showing 1 of 3 runs/);
  assert.match(toolbar.qList.innerHTML, /data-copy-idx="3"/, "the only listed run");
  toolbar.setFilter("");
  assert.match(
    toolbar.qList.innerHTML,
    /data-copy-idx="1"[^>]*>Copy<\/button><\/div>/,
    "first run",
  );
});

test("runs inside a transaction say so; the truncation marker carries into the 'showing' note", async () => {
  const statements = repeat(POSTS, 3, (i) => ({ values: [i], location: `f${i}.rs:1` })).map(
    (s, i) => ({
      ...s,
      joined_transaction: i === 1,
    }),
  );
  const toolbar = await boot([{ id: "a", statements, truncated_count: 4 }]);
  assert.equal(count(toolbar.panel.innerHTML, />in transaction</g), 1);
  toolbar.setFilter("f0.rs");
  assert.match(toolbar.qList.innerHTML, /Showing 1 of ≥3 runs/);
});

test("the tooltip pluralises", async () => {
  const { panel } = await boot([
    { id: "a", statements: repeat("select 1", 2, () => ({ values: ["x"] })) },
  ]);
  assert.match(panel.innerHTML, /title="Show or hide 2 runs"/);
  const toolbar = await boot([
    { id: "a", statements: repeat(POSTS, 3, (i) => ({ values: [i], location: `f${i}.rs:1` })) },
  ]);
  toolbar.setFilter("f0.rs");
  assert.match(toolbar.qList.innerHTML, /title="Show or hide 1 run"/);
});

test("collapsing a card whose header is pinned to the panel top keeps that header in view", async () => {
  const toolbar = await boot([{ id: "a", statements: repeat(POSTS, 3) }]);
  const id = groupId(toolbar.panel.innerHTML);
  await toolbar.click("toggle-group", { "data-group": id });

  const inView = await toolbar.click("toggle-group", { "data-group": id }, { rectTop: 300 });
  assert.equal(inView.scrolledTo, undefined, "header inside the panel: leave the scroll alone");

  await toolbar.click("toggle-group", { "data-group": id });
  const pinned = await toolbar.click("toggle-group", { "data-group": id }, { rectTop: 280 });
  assert.equal(pinned.scrolledTo?.block, "start", "pinned header is put back at the top at once");

  const opening = await toolbar.click("toggle-group", { "data-group": id }, { rectTop: 280 });
  assert.equal(opening.scrolledTo, undefined, "opening never scrolls");
});
