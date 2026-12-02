// Regression tests for AI copy workflows in resources/assets/toolbar.js:
// compact bottom-bar Copy AI icon + Alt+Shift+C shortcut, upgraded buildAiReport,
// diagnostic-only Queries Copy AI (slow, N+1/Dup, EXPLAIN), Exceptions crash copy,
// Timeline bottleneck copy, Request Copy cURL & Redirect Chain copy, Session Validation copy,
// and automatic Before/After Diff vs previous same-route request.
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

function createAiHarness({
  summaries = [],
  details = {},
  meta = null,
  explainHandler = null,
  initialOpen = true,
  initialTab = "queries",
  clipboardShouldFail = false,
} = {}) {
  const storageMap = new Map([
    ["laravel_rs_toolbar_open", String(initialOpen)],
    ["laravel_rs_toolbar_tab", initialTab],
    ["laravel_rs_toolbar_minimized", "false"],
  ]);

  const copied = [];
  const fetchCalls = [];
  const pendingTimers = [];
  const windowListeners = new Map();
  let nextTimerId = 1;
  let shouldFailCopy = clipboardShouldFail;

  const doc = createMiniDocument();
  const scriptEl = new MiniElement("script", doc);
  scriptEl.setAttribute("data-endpoint", "/_toolbar");
  doc.currentScript = scriptEl;

  const mockFetch = async (url, init = {}) => {
    const method = (init.method || "GET").toUpperCase();
    fetchCalls.push({ url, method, headers: init.headers || {}, body: init.body });

    if (method === "POST" && url === "/_toolbar/explain") {
      if (explainHandler) return explainHandler(url, init);
      return {
        ok: true,
        status: 200,
        async json() {
          return {
            driver: "sqlite",
            columns: ["id", "detail"],
            rows: [
              [1, "SCAN orders"],
              [2, "USE TEMP B-TREE | ORDER BY"],
            ],
            warnings: ["Full table scan detected on orders"],
            note: "Bound values replaced with NULL",
          };
        },
      };
    }

    if (url.startsWith("/_toolbar/requests/")) {
      const id = decodeURIComponent(url.slice("/_toolbar/requests/".length));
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

    if (url.startsWith("/_toolbar/requests")) {
      return {
        ok: true,
        status: 200,
        async json() {
          return meta ? { requests: summaries, meta } : { requests: summaries };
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
    location: { href: "http://localhost:8000/orders", origin: "http://localhost:8000" },
    Node: MiniNode,
    URL,
    TextEncoder,
    CSSStyleSheet: MockCSSStyleSheet,
    MutationObserver: MockMutationObserver,
    innerHeight: 900,
    innerWidth: 1280,
    addEventListener(type, fn) {
      if (!windowListeners.has(type)) windowListeners.set(type, []);
      windowListeners.get(type).push(fn);
    },
    removeEventListener(type, fn) {
      const list = windowListeners.get(type);
      if (!list) return;
      const idx = list.indexOf(fn);
      if (idx !== -1) list.splice(idx, 1);
    },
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
  const shadow = host.shadowRoot;
  const panel = shadow.getElementById("panel");

  return {
    doc,
    host,
    shadow,
    panel,
    copied,
    fetchCalls,
    pendingTimers,
    setClipboardFail(v) {
      shouldFailCopy = v;
    },
    dispatchWindowKeydown(eventInit) {
      const ev = {
        preventDefault() {
          this.defaultPrevented = true;
        },
        defaultPrevented: false,
        ...eventInit,
      };
      for (const fn of windowListeners.get("keydown") || []) {
        fn(ev);
      }
      return ev;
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

function makeSummary(id, collectors, overrides = {}) {
  return {
    id,
    timestamp_ms: 1700000000000,
    method: "GET",
    path: "/orders",
    query_string: "",
    status: 200,
    duration_ms: 120,
    query_count: 0,
    total_query_ms: 0,
    collectors,
    ...overrides,
  };
}

test("Bottom-bar Copy AI icon button and Alt+Shift+C shortcut copy upgraded report with icon feedback", async () => {
  const detail = {
    id: "req-full",
    method: "POST",
    path: "/orders",
    query_string: "tab=active",
    status: 422,
    duration_ms: 180,
    inertia_component: "Orders/Create",
    collectors: [
      {
        id: "route",
        label: "Route",
        data: { uri: "/orders", handler: "OrdersController::store", middleware: ["web", "auth"] },
      },
      {
        id: "request",
        label: "Request",
        data: {
          query_params: { tab: "active" },
          input: { customer: "Ada", note: "has ```triple``` backticks" },
          response_bytes: 2048,
        },
      },
      {
        id: "session",
        label: "Session",
        data: {
          id: "sess-1",
          has_session: true,
          errors: { amount: ["Must be positive."] },
          flash: { status: "Fix validation errors" },
        },
      },
      {
        id: "views",
        label: "Views",
        data: {
          is_inertia_xhr: true,
          inertia: {
            component: "Orders/Create",
            props: {
              orders: [
                { id: 1, total: 99, customer: { name: "Ada" } },
                { id: 2, total: 42, customer: { name: "Grace" } },
              ],
              canEdit: true,
            },
          },
          templates: [{ name: "emails/order.html", engine: "minijinja", duration_ms: 2.5 }],
        },
      },
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 4,
          total_ms: 95,
          statements: [
            {
              sql: "SELECT * FROM orders WHERE tenant_id = ?",
              bindings: [{ type_name: "i64", value: "7" }],
              elapsed_ms: 65,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/orders.rs:21",
            },
            {
              sql: "SELECT * FROM items WHERE order_id = ?",
              bindings: [{ type_name: "i64", value: "1" }],
              elapsed_ms: 10,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/orders.rs:34",
            },
            {
              sql: "SELECT * FROM items WHERE order_id = ?",
              bindings: [{ type_name: "i64", value: "2" }],
              elapsed_ms: 10,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/orders.rs:34",
            },
            {
              sql: "SELECT * FROM items WHERE order_id = ?",
              bindings: [{ type_name: "i64", value: "3" }],
              elapsed_ms: 10,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/orders.rs:34",
            },
          ],
        },
      },
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 180,
          app_ms: 85,
          sql_ms: 95,
          sql_wall_ms: 95,
          events: [
            {
              kind: "span",
              order: 1,
              span_index: 0,
              label: "validate_order",
              start_ms: 5,
              duration_ms: 40,
              end_ms: 45,
              depth: 0,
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
              level: "warn",
              target: "app::orders",
              message: "Order validation failed",
              location: "src/orders.rs:50",
              fields: { tenant_id: "7", retry: "false" },
            },
          ],
        },
      },
    ],
  };

  const h = createAiHarness({
    summaries: [
      makeSummary(
        "req-full",
        [
          { id: "queries", label: "Queries", badge: { count: 4, tone: "warning" } },
          { id: "timeline", label: "Timeline" },
          { id: "views", label: "Views", badge: { count: 2, tone: "default" } },
          { id: "session", label: "Session", badge: { count: 2, tone: "warning" } },
          { id: "messages", label: "Messages", badge: { count: 1, tone: "default" } },
        ],
        {
          method: "POST",
          path: "/orders",
          query_string: "tab=active",
          status: 422,
          duration_ms: 180,
        },
      ),
    ],
    details: { "req-full": detail },
    meta: { slow_query_ms: 50, explain_enabled: true },
    initialTab: "queries",
  });
  await flushMicrotasks();

  // Run EXPLAIN on query 0 first so the upgraded report embeds the cached EXPLAIN plan
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="0"]').click();
  await flushMicrotasks();

  const barBtn = h.shadow.getElementById("bar-copy-ai-btn");
  assert.ok(barBtn);
  assert.equal(barBtn.hidden, false);

  barBtn.click();
  await flushMicrotasks();

  assert.equal(barBtn.classList.contains("copy-ok"), true);
  assert.equal(barBtn.getAttribute("aria-label"), "Copied AI report");
  assert.equal(h.copied.length, 1);

  const md = h.copied[0];
  assert.match(md, /## Request Input/);
  assert.match(md, /`tab`=`active`/);
  // Dynamic 4-backtick fence because JSON input contains triple backticks
  assert.match(md, /````json/);
  assert.match(md, /## Validation Errors & Flash/);
  assert.match(md, /Must be positive\./);
  assert.match(md, /Fix validation errors/);
  assert.match(md, /## Views/);
  assert.match(md, /`Orders\/Create` \(XHR\)/);
  // Shape-only schema summary for Inertia props (no raw Ada/Grace values dumped in Props Shape)
  assert.match(
    md,
    /\*\*Props Shape:\*\* `\{ orders: Array\(2\) \[\{ id: number, total: number, customer: \{… 1 keys\} \}\], canEdit: boolean \}`/,
  );
  assert.match(md, /`emails\/order\.html`/);
  // N+1 call site + slow query bindings + embedded EXPLAIN
  assert.match(
    md,
    /3× \(30\.00ms total\): `SELECT \* FROM items WHERE order_id = \?` \(src\/orders\.rs:34\)/,
  );
  assert.match(md, /bindings: `\[7\]`/);
  assert.match(md, /### EXPLAIN Plan \(sqlite\)/);
  assert.match(md, /Full table scan detected on orders/);
  assert.match(md, /USE TEMP B-TREE \\\| ORDER BY/);
  // Timeline breakdown + top spans
  assert.match(md, /## Timeline \(180\.00ms\)/);
  assert.match(md, /`validate_order`: 40\.00ms/);
  // Structured fields on warn/error log
  assert.match(md, /Fields: `tenant_id`=`7`, `retry`=`false`/);

  h.runTimers();
  assert.equal(barBtn.classList.contains("copy-ok"), false);
  assert.equal(barBtn.getAttribute("aria-label"), "Copy AI diagnostic report");

  // Alt+Shift+C shortcut triggers Copy AI
  const ev = h.dispatchWindowKeydown({ altKey: true, shiftKey: true, code: "KeyC", repeat: false });
  await flushMicrotasks();
  assert.equal(ev.defaultPrevented, true);
  assert.equal(h.copied.length, 2);
  assert.equal(barBtn.classList.contains("copy-ok"), true);

  // Alt+Shift+C ignored when focus is inside an input element
  const input = h.doc.createElement("input");
  h.doc.activeElement = input;
  const ignoredEv = h.dispatchWindowKeydown({
    altKey: true,
    shiftKey: true,
    code: "KeyC",
    repeat: false,
  });
  await flushMicrotasks();
  assert.equal(ignoredEv.defaultPrevented, false);
  assert.equal(h.copied.length, 2);
  h.doc.activeElement = null;

  // Clipboard failure toggles .copy-err on icon button and resets after timer
  h.setClipboardFail(true);
  barBtn.click();
  await flushMicrotasks();
  assert.equal(barBtn.classList.contains("copy-err"), true);
  assert.equal(barBtn.getAttribute("aria-label"), "Failed to copy AI report");
  h.runTimers();
  assert.equal(barBtn.classList.contains("copy-err"), false);
});

test("Queries tab shows Copy AI only on slow queries, expanded N+1/Dup groups, and EXPLAIN boxes", async () => {
  const detail = {
    id: "req-q",
    method: "GET",
    path: "/catalog",
    status: 200,
    duration_ms: 140,
    collectors: [
      {
        id: "route",
        label: "Route",
        data: { uri: "/catalog", handler: "CatalogController::index" },
      },
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 5,
          total_ms: 110,
          statements: [
            // Fast single query -> NO Copy AI button
            {
              sql: "SELECT 1",
              bindings: [],
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
            },
            // Slow single query -> HAS Copy AI button
            {
              sql: "SELECT * FROM products WHERE category_id = ?",
              bindings: [{ type_name: "i64", value: "9" }],
              elapsed_ms: 80,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/catalog.rs:14",
            },
            // 3x N+1 group -> HAS Copy AI in group footer
            {
              sql: "SELECT * FROM reviews WHERE product_id = ?",
              bindings: [{ type_name: "i64", value: "101" }],
              elapsed_ms: 9,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/catalog.rs:28",
            },
            {
              sql: "SELECT * FROM reviews WHERE product_id = ?",
              bindings: [{ type_name: "i64", value: "102" }],
              elapsed_ms: 10,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/catalog.rs:28",
            },
            {
              sql: "SELECT * FROM reviews WHERE product_id = ?",
              bindings: [{ type_name: "i64", value: "103" }],
              elapsed_ms: 10,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/catalog.rs:28",
            },
          ],
        },
      },
    ],
  };

  const h = createAiHarness({
    summaries: [
      makeSummary("req-q", [
        { id: "queries", label: "Queries", badge: { count: 5, tone: "warning" } },
      ]),
    ],
    details: { "req-q": detail },
    meta: { slow_query_ms: 50, explain_enabled: true },
    initialTab: "queries",
  });
  await flushMicrotasks();

  // Fast query row (idx 0) has NO Copy AI button; slow query row (idx 1) has 1
  const queryAiBtns = h.panel.querySelectorAll('[data-action="copy-query-ai"]');
  assert.equal(queryAiBtns.length, 1);
  assert.equal(queryAiBtns[0].getAttribute("data-q-idx"), "1");

  // Click slow query Copy AI
  queryAiBtns[0].click();
  await flushMicrotasks();
  assert.match(h.copied[0], /# Slow Query Report: GET \/catalog/);
  assert.match(h.copied[0], /`src\/catalog\.rs:14`/);
  assert.match(h.copied[0], /SELECT \* FROM products WHERE category_id = 9/);

  // Click N+1 group Copy AI
  const groupAiBtn = h.panel.querySelector('[data-action="copy-group-ai"]');
  assert.ok(groupAiBtn);
  assert.equal(groupAiBtn.getAttribute("data-group-kind"), "n1");
  groupAiBtn.click();
  await flushMicrotasks();
  assert.match(h.copied[1], /# N\+1 Query Report: GET \/catalog/);
  assert.match(h.copied[1], /3× \(29\.00ms total\)/);
  assert.match(h.copied[1], /### Sample Bindings \(3 of 3 runs\)/);
  assert.match(h.copied[1], /\[101\]/);

  // Run EXPLAIN on the slow query and click EXPLAIN box Copy AI
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="1"]').click();
  await flushMicrotasks();
  const explainAiBtn = h.panel.querySelector('[data-action="copy-explain-ai"]');
  assert.ok(explainAiBtn);
  explainAiBtn.click();
  await flushMicrotasks();
  assert.match(h.copied[2], /# SQL Query & EXPLAIN Report: GET \/catalog/);
  assert.match(h.copied[2], /### EXPLAIN Plan \(sqlite\)/);
  assert.match(h.copied[2], /SCAN orders/);
});

test("Exceptions, Timeline, Request (cURL & Redirect Chain), Session Validation, and Auto Diff copy targeted AI bundles", async () => {
  const prevDetail = {
    id: "req-prev",
    method: "GET",
    path: "/orders",
    status: 200,
    duration_ms: 340,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 4,
          total_ms: 280,
          duplicate_count: 1,
          statements: [
            {
              sql: "SELECT * FROM users WHERE id = ?",
              bindings: [{ type_name: "i64", value: "1" }],
              elapsed_ms: 90,
            },
            {
              sql: "SELECT * FROM users WHERE id = ?",
              bindings: [{ type_name: "i64", value: "2" }],
              elapsed_ms: 95,
            },
            {
              sql: "SELECT * FROM users WHERE id = ?",
              bindings: [{ type_name: "i64", value: "3" }],
              elapsed_ms: 90,
            },
            { sql: "SELECT 1", bindings: [], elapsed_ms: 5 },
          ],
        },
      },
      {
        id: "exceptions",
        label: "Exceptions",
        data: { count: 1, items: [{ error_type: "OldErr", message: "boom", status: 500 }] },
      },
    ],
  };

  const redirectPostDetail = {
    id: "req-post",
    method: "POST",
    path: "/orders",
    status: 302,
    duration_ms: 45,
    redirect_to: "/orders",
    collectors: [
      {
        id: "request",
        label: "Request",
        data: {
          input: { item: "widget", qty: 2 },
          redirect_to: "/orders",
          request_headers: {
            host: "localhost:8000",
            accept: "application/json",
            "x-custom": "foo'bar\r\ninjected",
            "sec-fetch-site": "same-origin",
          },
        },
      },
    ],
  };

  const currDetail = {
    id: "req-curr",
    method: "GET",
    path: "/orders",
    query_string: "page=1",
    status: 200,
    duration_ms: 82,
    redirect_from: "req-post",
    redirect_from_label: "POST /orders (302)",
    collectors: [
      {
        id: "route",
        label: "Route",
        data: { uri: "/orders", handler: "OrdersController::index", parameters: { org: "acme" } },
      },
      {
        id: "request",
        label: "Request",
        data: {
          redirect_from: "req-post",
          redirect_from_label: "POST /orders (302)",
          query_params: { page: "1" },
          input: { filter: "open" },
          response_bytes: 1024,
          response_content_type: "application/json",
          request_headers: {
            accept: "application/json",
            "x-inertia": "true",
            "sec-ch-ua": "ignored",
          },
        },
      },
      {
        id: "exceptions",
        label: "Exceptions",
        data: {
          count: 1,
          items: [
            {
              error_type: "app::OrderError",
              message: "Failed to sync invoice",
              status: 500,
              location: "src/orders.rs:88",
              offset_ms: 30,
              chain: ["stripe timeout", "connection reset"],
            },
          ],
        },
      },
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 2,
          total_ms: 20,
          statements: [
            {
              sql: "SELECT * FROM orders LIMIT 20",
              bindings: [],
              elapsed_ms: 12,
              offset_ms: 10,
              location: "src/orders.rs:40",
            },
            {
              sql: "SELECT * FROM audit_logs",
              bindings: [],
              elapsed_ms: 8,
              offset_ms: 50,
              location: "src/orders.rs:99",
            },
          ],
        },
      },
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 82,
          app_ms: 62,
          sql_ms: 20,
          sql_wall_ms: 20,
          events: [
            {
              kind: "http",
              order: 1,
              method: "POST",
              url: "https://api.stripe.test/v1/charges",
              status: 502,
              start_ms: 12,
              duration_ms: 48,
              end_ms: 60,
              depth: 0,
            },
            {
              kind: "query",
              order: 2,
              query_index: 0,
              op: "SELECT",
              label: "SELECT orders",
              sql: "SELECT * FROM orders LIMIT 20",
              start_ms: 10,
              duration_ms: 12,
              end_ms: 22,
              depth: 0,
            },
          ],
        },
      },
      {
        id: "session",
        label: "Session",
        data: {
          id: "sess-99",
          has_session: true,
          errors: { email: ["Invalid email"] },
          old_input: { email: "bad@" },
          flash: { notice: "Try again" },
          attributes: { email: "bad@" },
        },
      },
      {
        id: "messages",
        label: "Messages",
        data: {
          items: [{ level: "error", message: "Stripe gateway 502", location: "src/orders.rs:85" }],
        },
      },
    ],
  };

  const summaries = [
    makeSummary(
      "req-curr",
      [
        { id: "queries", label: "Queries", badge: { count: 2, tone: "default" } },
        { id: "timeline", label: "Timeline" },
        { id: "exceptions", label: "Exceptions", badge: { count: 1, tone: "danger" } },
        { id: "request", label: "Request" },
        { id: "session", label: "Session", badge: { count: 1, tone: "warning" } },
      ],
      {
        method: "GET",
        path: "/orders",
        query_string: "page=1",
        status: 200,
        duration_ms: 82,
        query_count: 2,
        total_query_ms: 20,
        redirect_from: "req-post",
        redirect_from_label: "POST /orders (302)",
      },
    ),
    makeSummary("req-post", [{ id: "request", label: "Request" }], {
      method: "POST",
      path: "/orders",
      status: 302,
      duration_ms: 45,
      redirect_to: "/orders",
    }),
    makeSummary("req-prev", [{ id: "queries", label: "Queries" }], {
      method: "GET",
      path: "/orders",
      status: 200,
      duration_ms: 340,
      query_count: 4,
      total_query_ms: 280,
    }),
  ];

  const h = createAiHarness({
    summaries,
    details: {
      "req-curr": currDetail,
      "req-post": redirectPostDetail,
      "req-prev": prevDetail,
    },
    initialTab: "exceptions",
  });
  await flushMicrotasks();

  // 1) Exceptions Copy AI (only includes queries up to exception offset 30ms -> orders, not audit_logs at 50ms)
  const excBtn = h.panel.querySelector('[data-action="copy-exception-ai"]');
  assert.ok(excBtn);
  excBtn.click();
  await flushMicrotasks();
  assert.match(h.copied[0], /# Exception Report: app::OrderError \(GET \/orders\?page=1\)/);
  assert.match(h.copied[0], /stripe timeout/);
  assert.match(h.copied[0], /`org`=`acme`/);
  assert.match(h.copied[0], /SELECT \* FROM orders LIMIT 20/);
  assert.doesNotMatch(h.copied[0], /audit_logs/);
  assert.match(h.copied[0], /Stripe gateway 502/);

  // 2) Timeline Copy AI + strict CSP check (no inline style=)
  h.shadow.getElementById("tab-timeline").click();
  await flushMicrotasks();
  assert.equal(/\sstyle\s*=/i.test(h.panel.innerHTML), false);
  const tlBtn = h.panel.querySelector('[data-action="copy-timeline-ai"]');
  assert.ok(tlBtn);
  tlBtn.click();
  await flushMicrotasks();
  assert.match(h.copied[1], /# Timeline Bottleneck Report: GET \/orders\?page=1/);
  assert.match(h.copied[1], /\*\*Outbound HTTP:\*\* 1 calls — 48\.00ms/);
  assert.match(h.copied[1], /## Slowest Events \(Top 2\)/);
  assert.match(h.copied[1], /POST https:\/\/api\.stripe\.test\/v1\/charges \[502\]/);

  // 3) Request tab Copy cURL + Copy Chain AI
  h.shadow.getElementById("tab-request").click();
  await flushMicrotasks();
  const curlBtn = h.panel.querySelector('[data-action="copy-curl"]');
  assert.ok(curlBtn);
  curlBtn.click();
  await flushMicrotasks();
  assert.match(h.copied[2], /^curl \\\n {2}'http:\/\/localhost:8000\/orders\?page=1'/);
  assert.match(h.copied[2], /-H 'x-inertia: true'/);
  assert.doesNotMatch(h.copied[2], /sec-ch-ua/);

  const chainBtn = h.panel.querySelector('[data-action="copy-chain-ai"]');
  assert.ok(chainBtn);
  chainBtn.click();
  await flushMicrotasks();
  assert.match(h.copied[3], /# Redirect Chain Report \(2 requests\)/);
  assert.match(h.copied[3], /1\. \*\*POST \/orders\*\* \[302\]/);
  assert.match(h.copied[3], /2\. \*\*GET \/orders\?page=1\*\* \[200\]/);
  assert.match(h.copied[3], /## Step 1: Toolbar Request Report: POST \/orders/);
  assert.match(h.copied[3], /## Step 2: Toolbar Request Report: GET \/orders\?page=1/);

  // 4) Session tab Validation Errors Copy AI
  h.shadow.getElementById("tab-session").click();
  await flushMicrotasks();
  const valBtn = h.panel.querySelector('[data-action="copy-validation-ai"]');
  assert.ok(valBtn);
  valBtn.click();
  await flushMicrotasks();
  assert.match(h.copied[4], /# Validation Error Report: GET \/orders\?page=1/);
  assert.match(h.copied[4], /Invalid email/);
  assert.match(h.copied[4], /bad@/);
  assert.match(h.copied[4], /Try again/);

  // 5) Actions menu shows Copy Redirect Chain and Copy Diff vs prev automatically
  const menuChainBtn = h.shadow.getElementById("copy-chain-ai-btn");
  const menuDiffBtn = h.shadow.getElementById("copy-diff-ai-btn");
  assert.equal(menuChainBtn.hidden, false);
  assert.equal(menuDiffBtn.hidden, false);

  menuDiffBtn.click();
  await flushMicrotasks();
  assert.equal(menuDiffBtn.textContent, "Copied");
  assert.match(h.copied[5], /# Request Diff Report: GET \/orders\?page=1/);
  assert.match(h.copied[5], /\| Duration \| 340\.00ms \| 82\.00ms \| -258\.00ms \(-75\.9%\) \|/);
  assert.match(h.copied[5], /\| SQL Queries \| 4 \| 2 \| -2 \(-50\.0%\) \|/);
  assert.match(h.copied[5], /## N\+1 Changes/);
  assert.match(h.copied[5], /\*\*Resolved:\*\* 3×/);
  h.runTimers();
  assert.equal(menuDiffBtn.textContent, "Copy Diff vs prev");

  // 6) Verify shell escaping on POST cURL with single quotes & CRLF in header
  h.shadow.getElementById("req-select").value = "req-post";
  h.shadow.getElementById("req-select").dispatchEvent({ type: "change" });
  await flushMicrotasks();
  // POST /orders has no earlier POST /orders and no redirect_from -> both menu items hide
  assert.equal(menuChainBtn.hidden, true);
  assert.equal(menuDiffBtn.hidden, true);

  h.shadow.getElementById("tab-request").click();
  await flushMicrotasks();
  h.panel.querySelector('[data-action="copy-curl"]').click();
  await flushMicrotasks();
  assert.match(h.copied[6], /-X 'POST'/);
  assert.match(h.copied[6], /'x-custom: foo'\\''bar injected'/);
  assert.match(h.copied[6], /-H 'Content-Type: application\/json'/);
  assert.match(h.copied[6], /--data-raw '\{"item":"widget","qty":2\}'/);
});
