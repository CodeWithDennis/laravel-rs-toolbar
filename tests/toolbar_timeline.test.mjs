import assert from "node:assert/strict";
import test from "node:test";
import vm from "node:vm";
import {
  createMiniDocument,
  flushMicrotasks,
  MiniElement,
  MiniNode,
  TOOLBAR_JS_PATH,
  TOOLBAR_JS_SOURCE,
} from "./helpers/mini_dom.mjs";

function createToolbarHarness({
  summaries = [],
  details = {},
  initialOpen = true,
  initialTab = "timeline",
  clipboardShouldFail = false,
} = {}) {
  const storageMap = new Map([
    ["laravel_rs_toolbar_open", String(initialOpen)],
    ["laravel_rs_toolbar_tab", initialTab],
    ["laravel_rs_toolbar_minimized", "false"],
  ]);

  const copied = [];
  const clearedCalls = [];
  const pendingTimers = [];
  let nextTimerId = 1;
  let shouldFailCopy = clipboardShouldFail;

  const doc = createMiniDocument();

  const scriptEl = new MiniElement("script", doc);
  scriptEl.setAttribute("data-endpoint", "/__toolbar");
  doc.currentScript = scriptEl;

  const mockFetch = async (url, init = {}) => {
    const method = (init.method || "GET").toUpperCase();
    if (method === "DELETE" && url === "/__toolbar/requests") {
      if (init.headers?.["X-Toolbar"] !== "1") {
        return { ok: false, status: 403 };
      }
      clearedCalls.push(url);
      // Matches real src/routes.rs StatusCode::NO_CONTENT (empty body)
      return { ok: true, status: 204 };
    }
    if (url.startsWith("/__toolbar/requests/")) {
      const id = decodeURIComponent(url.slice("/__toolbar/requests/".length));
      const payload = details[id];
      if (!payload) {
        return {
          ok: false,
          status: 404,
          async json() {
            return {};
          },
        };
      }
      return {
        ok: true,
        status: 200,
        async json() {
          return payload;
        },
      };
    }
    if (url.startsWith("/__toolbar/requests")) {
      return {
        ok: true,
        status: 200,
        async json() {
          return { requests: summaries };
        },
      };
    }
    return {
      ok: false,
      status: 404,
      async json() {
        return {};
      },
    };
  };

  class MockCSSStyleSheet {
    replaceSync(css) {
      this.cssText = css;
    }
  }

  class MockMutationObserver {
    observe() {}
    disconnect() {}
  }

  const sandbox = {
    window: null,
    document: doc,
    location: { href: "http://localhost/", origin: "http://localhost" },
    Node: MiniNode,
    CSSStyleSheet: MockCSSStyleSheet,
    MutationObserver: MockMutationObserver,
    innerHeight: 900,
    innerWidth: 1280,
    addEventListener() {},
    removeEventListener() {},
    dispatchEvent() {},
    CustomEvent: class {
      constructor(type, init = {}) {
        this.type = type;
        this.detail = init.detail;
      }
    },
    CSS: {
      escape(v) {
        return String(v).replace(/([^\w-])/g, "\\$1");
      },
    },
    localStorage: {
      getItem: (k) => (storageMap.has(k) ? storageMap.get(k) : null),
      setItem: (k, v) => storageMap.set(k, String(v)),
    },
    navigator: {
      clipboard: {
        async writeText(text) {
          if (shouldFailCopy) throw new Error("Clipboard denied");
          copied.push(text);
        },
      },
    },
    fetch: mockFetch,
    matchMedia: () => ({ matches: true, addEventListener() {} }),
    getComputedStyle: () => ({ backgroundColor: "rgb(15, 15, 16)" }),
    setTimeout(fn, ms) {
      const id = nextTimerId++;
      pendingTimers.push({ id, fn, ms, cleared: false });
      return id;
    },
    clearTimeout(id) {
      const t = pendingTimers.find((item) => item.id === id);
      if (t) t.cleared = true;
    },
    console,
    XMLHttpRequest: class {
      open() {}
      send() {}
      addEventListener() {}
      getResponseHeader() {
        return null;
      }
    },
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;

  vm.runInNewContext(TOOLBAR_JS_SOURCE, sandbox, { filename: TOOLBAR_JS_PATH });

  const host = doc.documentElement.children.find((c) => c.id === "laravel-rs-toolbar");
  assert.ok(host, "Toolbar root host should mount into document.documentElement");
  const shadow = host.shadowRoot;
  const panel = shadow.getElementById("panel");

  return {
    sandbox,
    host,
    shadow,
    panel,
    copied,
    clearedCalls,
    pendingTimers,
    setClipboardFail(v) {
      shouldFailCopy = v;
    },
    runTimers() {
      const active = pendingTimers.filter((t) => !t.cleared);
      for (const t of active) {
        t.cleared = true;
        t.fn();
      }
    },
  };
}

// Mirrors exact Rust RequestSummaryItem & CollectorBadgeSummary JSON schemas
function makeSummary(id, overrides = {}) {
  return {
    id,
    method: "GET",
    path: "/dashboard",
    status: 200,
    duration_ms: 80,
    query_count: 2,
    total_query_ms: 61,
    collectors: [
      { id: "timeline", label: "Timeline", badge: { count: 1, tone: "info" } },
      { id: "queries", label: "Queries", badge: { count: 2, tone: "warning" } },
      { id: "messages", label: "Messages", badge: { count: 1, tone: "default" } },
    ],
    ...overrides,
  };
}

test("renders waterfall timeline from exact Rust schema with CSP compliance, badges, bindings, span breakdown, collapse, and copy dedup", async () => {
  const fullSql =
    "SELECT id, title, body FROM posts WHERE author_id = ? AND status = ? ORDER BY created_at DESC /* full SQL beyond preview */";
  const fullSpanLabel = "load_dashboard_with_full_untruncated_span_label";
  const detail = {
    id: "req-1",
    method: "GET",
    path: "/dashboard",
    status: 200,
    duration_ms: 100,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 100,
          app_ms: 40,
          sql_ms: 70,
          sql_wall_ms: 60,
          query_count: 2,
          truncated_count: 1,
          truncated_queries: 2,
          truncated_messages: 3,
          spans: [{ label: fullSpanLabel, start_ms: 5, duration_ms: 65 }],
          events: [
            {
              kind: "span",
              order: 1,
              span_index: 0,
              label: "load_dashboard_truncated…",
              start_ms: 5,
              duration_ms: 65,
              end_ms: 70,
              depth: 0,
            },
            {
              kind: "query",
              order: 2,
              query_index: 0,
              op: "SELECT",
              label: "SELECT posts",
              sql: "SELECT id, title FROM posts ...",
              start_ms: 10,
              duration_ms: 52,
              end_ms: 62,
              depth: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings_count: 2,
              duplicate: false,
              repeat_count: 1,
              parallel: false,
              location: "src/http/controllers/dashboard_controller.rs:42",
              joined_transaction: false,
              read: true,
            },
            {
              kind: "message",
              order: 3,
              message_index: 0,
              level: "info",
              label: "cache warm",
              start_ms: 63,
              duration_ms: 0,
              end_ms: 63,
              depth: 1,
            },
            {
              kind: "query",
              order: 4,
              query_index: 1,
              op: "SELECT",
              label: "SELECT tags",
              sql: "SELECT * FROM tags WHERE post_id = ?",
              start_ms: 64,
              duration_ms: 9,
              end_ms: 73,
              depth: 0,
              connection: "sqlite",
              driver: "sqlite",
              bindings_count: 1,
              duplicate: true,
              repeat_count: 3,
              parallel: true,
              location: "src/http/controllers/dashboard_controller.rs:58",
              joined_transaction: true,
              read: true,
            },
          ],
        },
      },
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 2,
          statements: [
            {
              sql: fullSql,
              bindings: [
                { type_name: "i64", value: "42" },
                { type_name: "Option<i64>", value: null },
              ],
              elapsed_ms: 52,
              offset_ms: 10,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/http/controllers/dashboard_controller.rs:42",
              joined_transaction: false,
              read: true,
            },
            {
              sql: "SELECT * FROM tags WHERE post_id = ?",
              bindings: [{ type_name: "i64", value: "7" }],
              elapsed_ms: 9,
              offset_ms: 64,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/http/controllers/dashboard_controller.rs:58",
              joined_transaction: true,
              read: true,
            },
          ],
        },
      },
      {
        id: "messages",
        label: "Messages",
        data: {
          items: [
            {
              level: "info",
              message: "cache warm complete for 12 posts",
              offset_ms: 63,
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-1", { duration_ms: 100, query_count: 2, total_query_ms: 61 })],
    details: { "req-1": detail },
  });
  await flushMicrotasks();

  // Toolbar duration pill, tooltip, and tab badges match exact Rust RequestSummaryItem / Badge schema
  const durPill = h.shadow.getElementById("pills").querySelector("[data-duration-pill]");
  assert.match(durPill.textContent, /100\.00ms/);
  assert.match(durPill.getAttribute("title"), /2 SQL \(61\.00ms\)/);
  const tabBadges = h.shadow.querySelectorAll(".tab-count");
  assert.equal(tabBadges.length, 3);
  assert.equal(tabBadges[0].textContent, "1");
  assert.equal(tabBadges[0].classList.contains("info"), true);
  assert.equal(tabBadges[1].classList.contains("warn"), true);

  // Strict CSP: no inline style= attributes anywhere in panel HTML
  assert.equal(
    /\sstyle\s*=/i.test(h.panel.innerHTML),
    false,
    "Rendered timeline HTML must not contain inline style= attributes",
  );

  // Header shows wall · sum, Slowest bottleneck, and summed truncation badge (1 + 2 + 3 = 6)
  assert.match(h.panel.textContent, /60\.00ms wall · 70\.00ms sum/);
  assert.match(h.panel.textContent, /Slowest: posts \(52\.00ms\)/);
  assert.match(h.panel.textContent, /6 truncated/);

  // applyTimelineWidths populated CSSOM left/width on bars, segments, ticks, pins, inline vals
  const bars = h.panel.querySelectorAll(".tl-bar");
  assert.equal(bars[0].style.left, "5%");
  assert.equal(bars[0].style.width, "65%");
  const segs = h.panel.querySelectorAll(".tl-seg");
  assert.ok(segs.length >= 2);
  assert.equal(segs[0].style.left, "5%");
  const midTick = h.panel.querySelector(".tl-tick.q2");
  assert.equal(midTick.style.left, "50%");
  const pin = h.panel.querySelector(".tl-pin");
  assert.equal(pin.style.left, "63%");

  // Inline duration placement: query #2 ends at 62% (<= 72%) -> .after; query #4 starts at 64% (>= 28%) -> .before
  const rowButtons = h.panel.querySelectorAll('button[data-action="tl-toggle"]');
  assert.equal(rowButtons.length, 4);
  assert.ok(rowButtons[1].querySelector(".tl-inline-val.after"));
  assert.ok(rowButtons[3].querySelector(".tl-inline-val.before"));

  // Depth applied via --tl-depth CSS custom property
  const nestedName = rowButtons[1].querySelector(".tl-name");
  assert.equal(nestedName.style.getPropertyValue("--tl-depth"), "1");

  // O(1) in-place expand preserves button identity and focus, hydrates full SQL + real CapturedBinding type_name
  rowButtons[1].focus();
  rowButtons[1].click();
  assert.equal(rowButtons[1].getAttribute("aria-expanded"), "true");
  assert.equal(rowButtons[1].getAttribute("aria-controls"), "tl-detail-2");
  assert.equal(rowButtons[1].querySelector(".tl-chev").textContent, "▾");
  assert.equal(h.shadow.activeElement, rowButtons[1], "Focus must remain on toggled button");

  const detailCard = h.panel.querySelector("#tl-detail-2");
  assert.ok(detailCard);
  assert.equal(detailCard.querySelector(".q-sql").getAttribute("tabindex"), "0");
  assert.match(detailCard.textContent, /full SQL beyond preview/);
  assert.match(detailCard.textContent, /42/);
  assert.match(detailCard.textContent, /<Option<i64>>/);
  assert.match(detailCard.textContent, /Read/);
  assert.match(detailCard.textContent, /Slow/);

  // Rapid double-click on Copy SQL deduplicates timers via clearTimeout
  const copyBtn = detailCard.querySelector('[data-action="tl-copy-sql"]');
  copyBtn.click();
  await flushMicrotasks();
  const firstTimer = h.pendingTimers[h.pendingTimers.length - 1];
  copyBtn.click();
  await flushMicrotasks();
  assert.equal(firstTimer.cleared, true, "Rapid second Copy SQL click must clear previous timer");
  assert.deepEqual(h.copied, [fullSql, fullSql]);
  assert.equal(copyBtn.textContent, "Copied");
  h.runTimers();
  assert.equal(copyBtn.textContent, "Copy SQL");

  // Copy failure shows "Failed"
  h.setClipboardFail(true);
  copyBtn.click();
  await flushMicrotasks();
  assert.equal(copyBtn.textContent, "Failed");
  h.runTimers();
  assert.equal(copyBtn.textContent, "Copy SQL");
  h.setClipboardFail(false);

  // Clicking the same expanded row collapses it in-place and preserves focus
  rowButtons[1].click();
  assert.equal(rowButtons[1].getAttribute("aria-expanded"), "false");
  assert.equal(rowButtons[1].hasAttribute("aria-controls"), false);
  assert.equal(rowButtons[1].querySelector(".tl-chev").textContent, "▸");
  assert.equal(h.panel.querySelector("#tl-detail-2"), null);
  assert.equal(h.shadow.activeElement, rowButtons[1]);

  // Expanding query #4 shows Gap before against query #2 (64 - 62 = 2ms)
  rowButtons[3].click();
  const q4Detail = h.panel.querySelector("#tl-detail-4");
  assert.match(q4Detail.textContent, /Gap before \+2\.00ms/);
  assert.match(q4Detail.textContent, /Duplicate \(3×\)/);
  assert.match(q4Detail.textContent, /Parallel/);
  assert.match(q4Detail.textContent, /In transaction/);

  // Expanding span #1 closes query #4 (accordion), hydrates full span label via span_index, and shows Self
  rowButtons[0].click();
  assert.equal(h.panel.querySelector("#tl-detail-4"), null);
  assert.equal(rowButtons[3].getAttribute("aria-expanded"), "false");
  assert.equal(rowButtons[3].hasAttribute("aria-controls"), false);
  const spanDetail = h.panel.querySelector("#tl-detail-1");
  assert.match(spanDetail.textContent, new RegExp(fullSpanLabel));
  assert.match(spanDetail.textContent, /Duration 65\.00ms/);
  assert.match(spanDetail.textContent, /1 query \(52\.00ms\)/);
  assert.match(spanDetail.textContent, /Self 13\.00ms/);

  // Expanding message #3 hydrates full message from messages collector
  rowButtons[2].click();
  const msgDetail = h.panel.querySelector("#tl-detail-3");
  assert.match(msgDetail.textContent, /cache warm complete for 12 posts/);
});

test("supports filtering/sorting focus restoration, View in Queries past 500 rows, and highlight cleanup", async () => {
  const manyStatements = [];
  for (let i = 0; i < 520; i++) {
    manyStatements.push({
      sql: `SELECT * FROM items WHERE id = ${i}`,
      bindings: [],
      elapsed_ms: i === 515 ? 40 : 0.25,
      offset_ms: i * 0.3,
    });
  }

  const detail = {
    id: "req-big",
    method: "GET",
    path: "/items",
    status: 200,
    duration_ms: 200,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 200,
          app_ms: 60,
          sql_ms: 140,
          sql_wall_ms: 140,
          query_count: 520,
          truncated_count: 0,
          truncated_queries: 0,
          truncated_messages: 0,
          spans: [{ label: "outer", start_ms: 0, duration_ms: 180 }],
          events: [
            {
              kind: "span",
              order: 1,
              span_index: 0,
              label: "outer",
              start_ms: 0,
              duration_ms: 180,
              end_ms: 180,
              depth: 0,
            },
            {
              kind: "query",
              order: 2,
              query_index: 0,
              op: "SELECT",
              label: "SELECT first",
              sql: "SELECT * FROM items WHERE id = 0",
              start_ms: 1,
              duration_ms: 0.25,
              end_ms: 1.25,
              depth: 1,
            },
            {
              kind: "query",
              order: 3,
              query_index: 515,
              op: "SELECT",
              label: "SELECT slow_item",
              sql: "SELECT * FROM items WHERE id = 515",
              start_ms: 120,
              duration_ms: 40,
              end_ms: 160,
              depth: 1,
            },
          ],
        },
      },
      {
        id: "queries",
        label: "Queries",
        data: { count: 520, statements: manyStatements },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-big", { duration_ms: 200, query_count: 520, total_query_ms: 140 }),
    ],
    details: { "req-big": detail },
  });
  await flushMicrotasks();

  // Sub-millisecond formatting: 0.25ms -> 250µs
  assert.match(h.panel.textContent, /250µs/);

  // Filter restores focus and resets scrollTop
  h.panel.scrollTop = 180;
  h.panel.querySelector('[data-action="tl-filter"][data-filter="query"]').click();
  assert.equal(h.panel.scrollTop, 0);
  assert.equal(h.shadow.activeElement?.getAttribute("data-filter"), "query");
  assert.equal(h.panel.querySelectorAll('button[data-action="tl-toggle"]').length, 2);

  // Sort by Slowest restores focus, resets scrollTop, updates ruler heading, and flattens depth
  h.panel.scrollTop = 90;
  h.panel.querySelector('[data-action="tl-sort"][data-sort="duration"]').click();
  assert.equal(h.panel.scrollTop, 0);
  assert.equal(h.shadow.activeElement?.getAttribute("data-sort"), "duration");
  assert.match(h.panel.querySelector(".tl-ruler").textContent, /Slowest First/);

  const sortedRows = h.panel.querySelectorAll('button[data-action="tl-toggle"]');
  assert.equal(sortedRows[0].getAttribute("data-tl-order"), "3");
  assert.equal(sortedRows[0].querySelector(".tl-name").getAttribute("data-depth"), "0");

  // View in Queries jumps to index 515 past 500 cap, focuses, highlights, and clears highlight on timer
  sortedRows[0].click();
  h.panel.querySelector('[data-action="tl-jump-query"]').click();
  const targetRow = h.panel.querySelector('.q-row[data-q-idx="515"]');
  assert.ok(targetRow);
  assert.equal(targetRow.classList.contains("q-highlight"), true);
  assert.equal(targetRow.scrollCalls, 1);
  assert.equal(h.shadow.activeElement, targetRow);
  h.runTimers();
  assert.equal(targetRow.classList.contains("q-highlight"), false);
});

test("handles overshooting siblings and parallel inner queries in span self-time, dominant slow queries, non-SELECT ops, and post-handler app share", async () => {
  const detail = {
    id: "req-complex",
    method: "POST",
    path: "/orders",
    status: 201,
    duration_ms: 10,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 10,
          app_ms: 7,
          sql_ms: 23,
          sql_wall_ms: 23,
          query_count: 5,
          truncated_count: 0,
          truncated_queries: 0,
          truncated_messages: 0,
          spans: [
            { label: "checkout_span", start_ms: 0, duration_ms: 20 },
            { label: "empty_span", start_ms: 21, duration_ms: 2 },
          ],
          events: [
            {
              kind: "span",
              order: 1,
              span_index: 0,
              label: "checkout_span",
              start_ms: 0,
              duration_ms: 20,
              end_ms: 20,
              depth: 0,
            },
            {
              kind: "query",
              order: 2,
              query_index: 0,
              op: "TX",
              label: "BEGIN",
              sql: "BEGIN",
              start_ms: 1,
              duration_ms: 4,
              end_ms: 5,
              depth: 1,
              bindings_count: 2,
            },
            {
              // Overshoots checkout_span [0, 20] -> depth 0, sits between nested query #2 and #4
              kind: "query",
              order: 3,
              query_index: 1,
              op: "INSERT",
              label: "INSERT audit",
              sql: "INSERT INTO audit VALUES (?)",
              start_ms: 4,
              duration_ms: 21,
              end_ms: 25,
              depth: 0,
            },
            {
              // Overlaps with query #2 ([3, 13] inside [0, 20]): wall = 12ms (1..13), sum = 14ms
              kind: "query",
              order: 4,
              query_index: 2,
              op: "SELECT",
              label: "SELECT orders",
              sql: "SELECT COUNT(*) FROM orders",
              start_ms: 3,
              duration_ms: 10,
              end_ms: 13,
              depth: 1,
            },
            {
              kind: "query",
              order: 5,
              query_index: 3,
              op: "UPDATE",
              label: "UPDATE inventory",
              sql: "UPDATE inventory SET qty = qty - 1",
              start_ms: 14,
              duration_ms: 1,
              end_ms: 15,
              depth: 1,
            },
            {
              kind: "query",
              order: 6,
              query_index: 4,
              op: "DELETE",
              label: "DELETE cart",
              sql: "DELETE FROM cart WHERE user_id = 1",
              start_ms: 16,
              duration_ms: 1,
              end_ms: 17,
              depth: 1,
            },
            {
              kind: "span",
              order: 7,
              span_index: 1,
              label: "empty_span",
              start_ms: 21,
              duration_ms: 2,
              end_ms: 23,
              depth: 0,
            },
            {
              kind: "message",
              order: 8,
              message_index: 0,
              level: "error",
              label: "payment gateway timeout",
              start_ms: 22,
              duration_ms: 0,
              end_ms: 22,
              depth: 1,
            },
          ],
        },
      },
      {
        id: "messages",
        label: "Messages",
        data: {
          items: [{ level: "error", message: "payment gateway timeout after 5s", offset_ms: 22 }],
        },
      },
      // Intentionally omit `queries` collector to test bindings_count fallback and hidden "View in Queries"
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-complex", {
        method: "POST",
        path: "/orders",
        status: 201,
        duration_ms: 10,
        query_count: 5,
        total_query_ms: 23,
        collectors: [{ id: "timeline", label: "Timeline", badge: { count: 2, tone: "info" } }],
      }),
    ],
    details: { "req-complex": detail },
  });
  await flushMicrotasks();

  // Post-handler query where sql_wall_ms (23) > total_ms (10): App 7.00ms must show (70%), NOT (0%)!
  assert.match(h.panel.textContent, /App 7\.00ms \(70%\)/);

  // Op tones and SELECT count(*) annotation
  assert.ok(h.panel.querySelector(".tl-kind.tx"));
  assert.ok(h.panel.querySelector(".tl-kind.insert"));
  assert.ok(h.panel.querySelector(".tl-kind.update"));
  assert.ok(h.panel.querySelector(".tl-kind.delete"));
  assert.match(h.panel.textContent, /orders \(count\)/);

  // Dominant-share slow query (< 50ms but >= 35% of total_ms with >= 2 queries) flagged SLOW
  const rows = h.panel.querySelectorAll('button[data-action="tl-toggle"]');
  assert.match(rows[2].textContent, /SLOW/);

  // Span #1 includes nested queries BEFORE and AFTER overshooting query #3:
  // inner queries: #2 [1..5] (4ms), #4 [3..13] (10ms), #5 [14..15] (1ms), #6 [16..17] (1ms)
  // merged wall = (13-1) + 1 + 1 = 14ms, sum = 16ms, self = 20 - 14 = 6ms
  rows[0].click();
  const span1 = h.panel.querySelector("#tl-detail-1");
  assert.match(span1.textContent, /4 queries \(14\.00ms wall · 16\.00ms sum\)/);
  assert.match(span1.textContent, /Self 6\.00ms/);

  // Span #7 has 0 inner queries -> omits query count & Self badges
  rows[6].click();
  const span7 = h.panel.querySelector("#tl-detail-7");
  assert.doesNotMatch(span7.textContent, /Self /);

  // Without `queries` collector, query detail shows bindings_count fallback and hides "View in Queries"
  rows[1].click();
  const q2 = h.panel.querySelector("#tl-detail-2");
  assert.match(q2.textContent, /2 bindings/);
  assert.equal(q2.querySelector('[data-action="tl-jump-query"]'), null);

  // Error-level message renders err pin, overview tick, row badge, and detail err badge
  assert.ok(h.panel.querySelector(".tl-pin.err"));
  assert.ok(h.panel.querySelector(".tl-seg-tick.err"));
  assert.ok(rows[7].querySelector(".tl-kind.err"));
  rows[7].click();
  const errDetail = h.panel.querySelector("#tl-detail-8");
  assert.ok(errDetail.querySelector(".badge.err"));
  assert.match(errDetail.textContent, /payment gateway timeout after 5s/);
});

test("synthesizes fallback events (including legacy array messages) and escapes XSS across rows and expanded cards", async () => {
  const xss = '<img src=x onerror="alert(1)">';
  const detail = {
    id: "req-legacy",
    method: "GET",
    path: "/legacy",
    status: 200,
    duration_ms: 50,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 50,
          sql_ms: 20,
          app_ms: 30,
          spans: [{ label: `span ${xss}`, start_ms: 0, duration_ms: 30 }],
        },
      },
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 2,
          statements: [
            {
              sql: `/* leading comment */ SELECT * FROM "users" WHERE name = '${xss}'`,
              bindings: [{ type_name: `Type${xss}`, value: xss }],
              elapsed_ms: 10,
              offset_ms: 5,
              location: `src/${xss}.rs:10`,
            },
            {
              sql: `/* leading comment */ SELECT * FROM "users" WHERE name = '${xss}'`,
              bindings: [{ type_name: `Type${xss}`, value: xss }],
              elapsed_ms: 10,
              offset_ms: 8,
            },
          ],
        },
      },
      {
        id: "messages",
        label: "Messages",
        // Legacy array data shape (instead of { items: [...] })
        data: [{ level: "warn", message: `msg ${xss}`, offset_ms: 0 }],
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-legacy", { duration_ms: 50, query_count: 2 })],
    details: { "req-legacy": detail },
  });
  await flushMicrotasks();

  const rows = h.panel.querySelectorAll('button[data-action="tl-toggle"]');
  assert.equal(rows.length, 4);
  // Message pin at offset 0 is clamped inset to 1.2% so rotated diamond isn't clipped
  assert.equal(h.panel.querySelector(".tl-pin").style.left, "1.2%");
  // Nested queries inside span get depth 1, duplicate & parallel flags work in fallback too
  assert.equal(rows[2].querySelector(".tl-name").getAttribute("data-depth"), "1");
  assert.match(rows[2].textContent, /SELECT[\s\S]*users/);
  assert.match(rows[2].textContent, /DUP/);
  assert.match(rows[3].textContent, /PAR/);

  // Expand every row (span, message, query) and assert zero injected <img> elements
  for (const btn of rows) {
    btn.click();
    assert.equal(h.panel.querySelectorAll("img").length, 0);
    assert.equal(h.panel.innerHTML.includes("<img"), false);
  }
});

test("handles empty events:[], NaN/zero duration, >500 cap, overview coalescing (spans + queries), and clear state reset", async () => {
  // First verify explicit empty events: [] does NOT synthesize from sibling collectors
  const emptyEventsDetail = {
    id: "req-empty",
    method: "GET",
    path: "/empty",
    status: 200,
    duration_ms: 0,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: Number.NaN,
          app_ms: Number.POSITIVE_INFINITY,
          sql_ms: 0,
          sql_wall_ms: 0,
          query_count: 0,
          truncated_count: 0,
          truncated_queries: 0,
          truncated_messages: 0,
          spans: [{ label: "should_not_synthesize", start_ms: 0, duration_ms: 1 }],
          events: [],
        },
      },
    ],
  };

  const hEmpty = createToolbarHarness({
    summaries: [makeSummary("req-empty", { duration_ms: 0, query_count: 0, total_query_ms: 0 })],
    details: { "req-empty": emptyEventsDetail },
  });
  await flushMicrotasks();
  assert.equal(hEmpty.panel.querySelectorAll('button[data-action="tl-toggle"]').length, 0);
  assert.match(hEmpty.panel.textContent, /No SQL queries, messages, or spans recorded/);
  assert.match(hEmpty.panel.textContent, /Total 0ms/);
  assert.match(hEmpty.panel.textContent, /App 0ms \(0%\)/);

  // Now verify >500 cap + overview segment coalescing for both spans and queries + clear reset
  const manyEvents = [];
  for (let i = 0; i < 130; i++) {
    manyEvents.push({
      kind: "span",
      order: i + 1,
      span_index: i,
      label: `sp${i}`,
      start_ms: 0,
      duration_ms: 0,
      end_ms: 0,
      depth: 0,
    });
  }
  for (let i = 0; i < 400; i++) {
    manyEvents.push({
      kind: "query",
      order: 130 + i + 1,
      query_index: i,
      op: "SELECT",
      label: `SELECT t${i}`,
      sql: `SELECT * FROM t${i}`,
      start_ms: 0,
      duration_ms: 0,
      end_ms: 0,
      depth: 0,
    });
  }

  const zeroDetail = {
    id: "req-zero",
    method: "GET",
    path: "/zero",
    status: 200,
    duration_ms: 0,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 0,
          app_ms: 0,
          sql_ms: 0,
          sql_wall_ms: 0,
          query_count: 400,
          truncated_count: 0,
          truncated_queries: 0,
          truncated_messages: 0,
          spans: [],
          events: manyEvents,
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-zero", { duration_ms: 0, query_count: 400, total_query_ms: 0 })],
    details: { "req-zero": zeroDetail },
  });
  await flushMicrotasks();

  // Single 0ms tick when total_ms === 0
  const ticks = h.panel.querySelectorAll(".tl-tick");
  assert.equal(ticks.length, 1);
  assert.equal(ticks[0].textContent.trim(), "0ms");

  // Overview coalesced 130 spans into "spans" tooltip and 400 queries into "queries" tooltip
  const spanSeg = h.panel.querySelector(".tl-seg.span");
  assert.match(spanSeg.getAttribute("title"), /130 spans/);
  const querySeg = h.panel.querySelector(".tl-seg.select");
  assert.match(querySeg.getAttribute("title"), /400 queries/);

  // Cap limits rendered DOM rows to 500 with notice
  assert.equal(h.panel.querySelectorAll('button[data-action="tl-toggle"]').length, 500);
  assert.match(h.panel.textContent, /Showing first 500 of 530 timeline events/);

  // Clear action sends X-Toolbar: 1, handles 204 No Content, and resets UI state cleanly
  h.shadow.querySelector('[data-action="clear"]').click();
  await flushMicrotasks();
  assert.equal(h.clearedCalls.length, 1);
  assert.match(h.panel.textContent, /No requests captured yet/);
});

test("omits colliding inline duration on wide bars, preserves filter across switches, and updates Pin button", async () => {
  const detailWithSpan = {
    id: "req-a",
    method: "GET",
    path: "/a",
    status: 200,
    duration_ms: 100,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 100,
          app_ms: 20,
          sql_ms: 80,
          sql_wall_ms: 80,
          query_count: 1,
          truncated_count: 0,
          truncated_queries: 0,
          truncated_messages: 0,
          spans: [{ label: "wide_span", start_ms: 10, duration_ms: 80 }],
          events: [
            {
              kind: "span",
              order: 1,
              span_index: 0,
              label: "wide_span",
              start_ms: 10,
              duration_ms: 80,
              end_ms: 90,
              depth: 0,
            },
            {
              kind: "query",
              order: 2,
              query_index: 0,
              op: "SELECT",
              label: "SELECT big",
              sql: "SELECT * FROM big",
              start_ms: 15,
              duration_ms: 70,
              end_ms: 85,
              depth: 1,
            },
          ],
        },
      },
    ],
  };

  const detailNoSpan = {
    id: "req-b",
    method: "GET",
    path: "/b",
    status: 200,
    duration_ms: 20,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 20,
          app_ms: 15,
          sql_ms: 5,
          sql_wall_ms: 5,
          query_count: 1,
          truncated_count: 0,
          truncated_queries: 0,
          truncated_messages: 0,
          spans: [],
          events: [
            {
              kind: "query",
              order: 1,
              query_index: 0,
              op: "SELECT",
              label: "SELECT small",
              sql: "SELECT * FROM small",
              start_ms: 2,
              duration_ms: 5,
              end_ms: 7,
              depth: 0,
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-a", { path: "/a", duration_ms: 100, query_count: 1, total_query_ms: 80 }),
      makeSummary("req-b", { path: "/b", duration_ms: 20, query_count: 1, total_query_ms: 5 }),
    ],
    details: { "req-a": detailWithSpan, "req-b": detailNoSpan },
  });
  await flushMicrotasks();

  // Wide bars spanning [10%, 90%] and [15%, 85%] omit .tl-inline-val
  assert.equal(h.panel.querySelectorAll(".tl-inline-val").length, 0);

  // Select Spans filter on req-a
  h.panel.querySelector('[data-action="tl-filter"][data-filter="span"]').click();
  assert.equal(h.panel.querySelectorAll('button[data-action="tl-toggle"]').length, 1);

  // Switch to non-latest req-b -> Pin becomes Pinned, falls back cleanly without mutating filter
  const select = h.shadow.getElementById("req-select");
  const pinBtn = h.shadow.getElementById("pin-btn");
  assert.equal(pinBtn.textContent, "Pin");
  select.value = "req-b";
  select.dispatchEvent({ type: "change" });
  await flushMicrotasks();
  assert.equal(pinBtn.textContent, "Pinned");
  assert.equal(h.panel.querySelectorAll('button[data-action="tl-toggle"]').length, 1);
  assert.match(h.panel.textContent, /SELECT[\s\S]*small/);
  // Single <50ms query is NOT flagged SLOW
  assert.doesNotMatch(h.panel.textContent, /SLOW/);

  // Switch back to latest req-a -> unpins and restores Spans filter preference
  select.value = "req-a";
  select.dispatchEvent({ type: "change" });
  await flushMicrotasks();
  assert.equal(pinBtn.textContent, "Pin");
  const activeFilterBtn = h.panel.querySelector('[data-action="tl-filter"].active');
  assert.equal(activeFilterBtn.getAttribute("data-filter"), "span");
  assert.equal(h.panel.querySelectorAll('button[data-action="tl-toggle"]').length, 1);
});

test("timeline distinguishes 3+ exact-duplicate queries from 3+ varying-binding N+1 queries", async () => {
  const detail = {
    id: "req-dup-vs-n1",
    method: "GET",
    path: "/dup-vs-n1",
    status: 200,
    duration_ms: 40,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 40,
          app_ms: 20,
          sql_ms: 20,
          sql_wall_ms: 20,
          events: [
            {
              kind: "query",
              order: 1,
              query_index: 0,
              op: "SELECT",
              label: "settings",
              sql: "SELECT * FROM settings WHERE key = ?",
              start_ms: 1,
              duration_ms: 5,
              end_ms: 6,
              depth: 0,
              connection: "sqlite",
              driver: "sqlite",
              bindings_count: 1,
              duplicate: true,
              repeat_count: 3,
              parallel: false,
              joined_transaction: false,
              read: true,
            },
            {
              kind: "query",
              order: 2,
              query_index: 1,
              op: "SELECT",
              label: "posts",
              sql: "SELECT * FROM posts WHERE user_id = ?",
              start_ms: 10,
              duration_ms: 5,
              end_ms: 15,
              depth: 0,
              connection: "sqlite",
              driver: "sqlite",
              bindings_count: 1,
              duplicate: false,
              repeat_count: 4,
              parallel: false,
              joined_transaction: false,
              read: true,
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-dup-vs-n1", { duration_ms: 40, query_count: 2, total_query_ms: 10 }),
    ],
    details: { "req-dup-vs-n1": detail },
  });
  await flushMicrotasks();

  const rows = h.panel.querySelectorAll('button[data-action="tl-toggle"]');
  assert.equal(rows.length, 2);

  // Row 0: exact duplicate repeated 3x -> warn "DUP 3×", NOT err N+1
  assert.match(rows[0].textContent, /DUP 3×/);
  assert.equal(rows[0].querySelector(".tl-mini.warn")?.textContent, "DUP 3×");
  assert.equal(rows[0].querySelector(".tl-mini.err"), null);

  rows[0].click();
  const dupDetail = h.panel.querySelector("#tl-detail-1");
  assert.match(dupDetail.textContent, /Duplicate \(3×\)/);
  assert.doesNotMatch(dupDetail.textContent, /N\+1/);

  // Row 1: varying-binding repeat 4x -> err "4×" and "N+1 (4×)"
  assert.equal(rows[1].querySelector(".tl-mini.err")?.textContent, "4×");
  rows[1].click();
  const n1Detail = h.panel.querySelector("#tl-detail-2");
  assert.match(n1Detail.textContent, /N\+1 \(4×\)/);
});
