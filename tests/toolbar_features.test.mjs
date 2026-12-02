// Comprehensive frontend regression tests for Toolbar features in resources/assets/toolbar.js:
// SQL highlighting/pretty-print/slow filter/Copy SQL+, inline EXPLAIN drawer, clickable IDE links,
// all 8 new collectors + XSS escaping, upgraded route/request/timeline panels, toolbar pills,
// history filter, Copy AI report, and JSON export.
// Run with `node --test tests/*.test.mjs`.
import assert from "node:assert/strict";
import test from "node:test";
import vm from "node:vm";
import {
  createDeferred,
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
  meta = null,
  routes = [],
  routesHandler = null,
  explainHandler = null,
  detailHandler = null,
  requestsHandler = null,
  clearHandler = null,
  extraFetchHandler = null,
  endpoint = "/_toolbar",
  styleNonce = "",
  disableAdoptedStyleSheets = false,
  initialOpen = true,
  initialTab = "queries",
  initialStorage = {},
  clipboardShouldFail = false,
  enableBlobDownload = false,
} = {}) {
  const storageMap = new Map([
    ["laravel_rs_toolbar_open", String(initialOpen)],
    ["laravel_rs_toolbar_tab", initialTab],
    ["laravel_rs_toolbar_minimized", "false"],
    ...Object.entries(initialStorage),
  ]);

  const copied = [];
  const fetchCalls = [];
  const downloads = [];
  const createdBlobs = [];
  const revokedUrls = [];
  const pendingTimers = [];
  const consoleErrors = [];
  const windowListeners = new Map();
  let nextTimerId = 1;
  let shouldFailCopy = clipboardShouldFail;

  const doc = createMiniDocument({
    onAnchorClick(a) {
      downloads.push({ href: a.href, download: a.download });
    },
  });

  const scriptEl = new MiniElement("script", doc);
  scriptEl.setAttribute("data-endpoint", endpoint);
  if (styleNonce) {
    scriptEl.setAttribute("data-style-nonce", styleNonce);
  }
  doc.currentScript = scriptEl;

  const trimmedEndpoint = String(endpoint || "/_toolbar").replace(/\/+$/, "");
  const apiBase =
    /^\/[A-Za-z0-9._/-]*$/.test(trimmedEndpoint) &&
    !trimmedEndpoint.startsWith("//") &&
    !trimmedEndpoint.includes("/..")
      ? trimmedEndpoint
      : "/_toolbar";

  const mockFetch = async (url, init = {}) => {
    const method = (init.method || "GET").toUpperCase();
    fetchCalls.push({ url, method, headers: init.headers || {}, body: init.body });

    if (method === "POST" && url === `${apiBase}/explain`) {
      if (explainHandler) return explainHandler(url, init);
      return {
        ok: true,
        status: 200,
        async json() {
          return { driver: "sqlite", columns: [], rows: [], warnings: [] };
        },
      };
    }

    if (method === "GET" && url === `${apiBase}/routes`) {
      if (routesHandler) return routesHandler(url, init);
      return {
        ok: true,
        status: 200,
        async json() {
          return { routes };
        },
      };
    }

    if (method === "DELETE" && url === `${apiBase}/requests`) {
      if (clearHandler) return clearHandler(url, init);
      return { ok: true, status: 204 };
    }

    if (url.startsWith(`${apiBase}/requests/`)) {
      const id = decodeURIComponent(url.slice(`${apiBase}/requests/`.length));
      if (detailHandler) return detailHandler(id, url, init);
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

    if (url.startsWith(`${apiBase}/requests`)) {
      if (requestsHandler) return requestsHandler(url, init);
      return {
        ok: true,
        status: 200,
        async json() {
          return meta ? { requests: summaries, meta } : { requests: summaries };
        },
      };
    }

    if (extraFetchHandler) {
      return extraFetchHandler(url, init);
    }

    return {
      ok: false,
      status: 404,
      headers: new Headers(),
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

  class MockBlob {
    constructor(parts, options = {}) {
      this.parts = parts;
      this.type = options.type || "";
      this.textContent = parts.map((p) => String(p)).join("");
    }
  }

  const CustomURL = enableBlobDownload
    ? Object.assign(class extends URL {}, {
        createObjectURL(blob) {
          const url = `blob:toolbar/${createdBlobs.length + 1}`;
          createdBlobs.push({ url, blob });
          return url;
        },
        revokeObjectURL(url) {
          revokedUrls.push(url);
        },
      })
    : class extends URL {};

  const sandbox = {
    window: null,
    document: doc,
    location: { href: "http://localhost/", origin: "http://localhost" },
    Node: MiniNode,
    URL: CustomURL,
    TextEncoder,
    ...(disableAdoptedStyleSheets ? {} : { CSSStyleSheet: MockCSSStyleSheet }),
    MutationObserver: MockMutationObserver,
    innerHeight: 900,
    innerWidth: 1280,
    addEventListener(type, fn) {
      if (!windowListeners.has(type)) windowListeners.set(type, new Set());
      windowListeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      windowListeners.get(type)?.delete(fn);
    },
    dispatchEvent(evt) {
      for (const fn of windowListeners.get(evt?.type) || []) fn(evt);
    },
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
    console: {
      log: (...args) => console.log(...args),
      info: (...args) => console.info(...args),
      warn: (...args) => console.warn(...args),
      debug: (...args) => console.debug(...args),
      error: (...args) => consoleErrors.push(args),
    },
    XMLHttpRequest: class {
      open() {}
      send() {}
      addEventListener() {}
      getResponseHeader() {
        return null;
      }
    },
  };
  if (enableBlobDownload) {
    sandbox.Blob = MockBlob;
  }
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;

  vm.runInNewContext(TOOLBAR_JS_SOURCE, sandbox, { filename: TOOLBAR_JS_PATH });

  const host = doc.documentElement.children.find((c) => c.id === "laravel-rs-toolbar");
  assert.ok(host, "Toolbar root host should mount into document.documentElement");
  const shadow = host.shadowRoot;
  const panel = shadow.getElementById("panel");

  return {
    sandbox,
    scriptEl,
    host,
    shadow,
    panel,
    storageMap,
    copied,
    fetchCalls,
    downloads,
    createdBlobs,
    revokedUrls,
    pendingTimers,
    consoleErrors,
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

function makeSummary(id, collectors, overrides = {}) {
  return {
    id,
    timestamp_ms: 1700000000000,
    method: "GET",
    path: "/dashboard",
    query_string: "",
    status: 200,
    duration_ms: 42,
    query_count: 0,
    total_query_ms: 0,
    collectors,
    ...overrides,
  };
}

function assertNoUnescapedXss(container) {
  assert.equal(
    container.querySelectorAll("script, img").length,
    0,
    "Rendered DOM must not contain injected <script> or <img> nodes",
  );
  assert.equal(
    /<script[\s>]/i.test(container.innerHTML),
    false,
    "Raw HTML must not contain unescaped <script> tags",
  );
  assert.equal(
    /<img[\s>]/i.test(container.innerHTML),
    false,
    "Raw HTML must not contain unescaped <img> tags",
  );
}

// ---------------------------------------------------------------------------
// 1. SQL syntax highlighting, pretty-print toggle, slow query filter, Copy SQL+
// ---------------------------------------------------------------------------

test("SQL syntax highlighting colors keywords, strings, numbers, comments, and params while escaping XSS", async () => {
  const xss = '<script>alert(1)</script><img src=x onerror="boom()">';
  const pgSql = `/* block ${xss} */ SELECT "select", id, 42, 3.14 FROM users WHERE name = 'O''Reilly ${xss}' AND bio = $$tag$$ AND data ? 'key' AND org_id = $1 -- line comment`;
  const sqliteSql = "SELECT id FROM users WHERE id = ? AND status = 'active'";
  const detail = {
    id: "req-hl",
    method: "GET",
    path: "/users",
    status: 200,
    duration_ms: 10,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 2,
          total_ms: 4.0,
          statements: [
            {
              sql: pgSql,
              elapsed_ms: 2.5,
              connection: "postgres",
              driver: "postgres",
              location: "src/users.rs:10",
              bindings: [{ type_name: "i64", value: "9" }],
            },
            {
              sql: sqliteSql,
              elapsed_ms: 1.5,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/users.rs:15",
              bindings: [{ type_name: "i64", value: "1" }],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary(
        "req-hl",
        [{ id: "queries", label: "Queries", badge: { count: 2, tone: "default" } }],
        { query_count: 2 },
      ),
    ],
    details: { "req-hl": detail },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const sqlEls = h.panel.querySelectorAll(".q-sql");
  assert.equal(sqlEls.length, 2);
  const pgSqlEl = sqlEls[0];
  const sqliteSqlEl = sqlEls[1];
  assertNoUnescapedXss(h.panel);

  const kwTexts = pgSqlEl.querySelectorAll(".sql-kw").map((n) => n.textContent);
  assert.ok(kwTexts.includes("SELECT"));
  assert.ok(kwTexts.includes("FROM"));
  assert.ok(kwTexts.includes("WHERE"));
  assert.ok(kwTexts.includes("AND"));
  // Quoted identifier "select" must NOT be colored as a SQL keyword
  assert.equal(kwTexts.includes('"select"'), false);
  assert.equal(kwTexts.includes("select"), false);

  const strTexts = pgSqlEl.querySelectorAll(".sql-str").map((n) => n.textContent);
  assert.equal(strTexts.length, 3);
  assert.match(strTexts[0], /O''Reilly/);
  assert.equal(strTexts[1], "$$tag$$");
  assert.equal(strTexts[2], "'key'");

  const numTexts = pgSqlEl.querySelectorAll(".sql-num").map((n) => n.textContent);
  assert.deepEqual(numTexts, ["42", "3.14"]);

  const cmtTexts = pgSqlEl.querySelectorAll(".sql-cmt").map((n) => n.textContent);
  assert.equal(cmtTexts.length, 2);
  assert.match(cmtTexts[0], /^\/\* block /);
  assert.equal(cmtTexts[1], "-- line comment");

  // Postgres: ? is a JSONB operator (not a placeholder), so only $1 is highlighted as .sql-param
  const pgParamTexts = pgSqlEl.querySelectorAll(".sql-param").map((n) => n.textContent);
  assert.deepEqual(pgParamTexts, ["$1"]);

  // SQLite: ? IS highlighted as .sql-param
  const sqliteParamTexts = sqliteSqlEl.querySelectorAll(".sql-param").map((n) => n.textContent);
  assert.deepEqual(sqliteParamTexts, ["?"]);
});

test("SQL Pretty toggle reformats clauses onto multiple lines and persists preference in localStorage", async () => {
  const sql =
    "SELECT u.id, u.name FROM users u LEFT JOIN posts p ON p.user_id = u.id WHERE u.active = 1 AND (SELECT count(*) FROM comments c WHERE c.user_id = u.id) > 0 ORDER BY u.id DESC LIMIT 20";
  const detail = {
    id: "req-pretty",
    method: "GET",
    path: "/users",
    status: 200,
    duration_ms: 15,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 1,
          total_ms: 3,
          statements: [
            {
              sql,
              elapsed_ms: 3,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/users.rs:20",
              bindings: [],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-pretty", [
        { id: "queries", label: "Queries", badge: { count: 1, tone: "default" } },
      ]),
    ],
    details: { "req-pretty": detail },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const prettyBtn = h.panel.querySelector('[data-action="toggle-sql-pretty"]');
  assert.ok(prettyBtn);
  assert.equal(prettyBtn.getAttribute("aria-pressed"), "false");
  assert.equal(h.panel.querySelector(".q-sql").textContent.includes("\n"), false);

  prettyBtn.click();
  assert.equal(prettyBtn.getAttribute("aria-pressed"), "true");
  assert.equal(prettyBtn.classList.contains("active"), true);
  assert.equal(h.storageMap.get("laravel_rs_toolbar_sql_pretty"), "true");

  const formatted = h.panel.querySelector(".q-sql").textContent;
  assert.match(formatted, /^SELECT u\.id, u\.name\nFROM users u\n {2}LEFT JOIN posts p/);
  assert.match(formatted, /\nWHERE u\.active = 1/);
  // Subquery inside parentheses stays on the WHERE line rather than top-level breaking
  assert.match(formatted, /\(SELECT count\(\*\) FROM comments c WHERE c\.user_id = u\.id\)/);
  assert.match(formatted, /\nORDER BY u\.id DESC\nLIMIT 20$/);

  // Toggling off restores single-line SQL and persists "false"
  prettyBtn.click();
  assert.equal(prettyBtn.getAttribute("aria-pressed"), "false");
  assert.equal(h.storageMap.get("laravel_rs_toolbar_sql_pretty"), "false");
  assert.equal(h.panel.querySelector(".q-sql").textContent.includes("\n"), false);

  // Fresh boot respects persisted pretty-print preference
  const h2 = createToolbarHarness({
    summaries: [
      makeSummary("req-pretty", [
        { id: "queries", label: "Queries", badge: { count: 1, tone: "default" } },
      ]),
    ],
    details: { "req-pretty": detail },
    initialTab: "queries",
    initialStorage: { laravel_rs_toolbar_sql_pretty: "true" },
  });
  await flushMicrotasks();
  assert.equal(
    h2.panel.querySelector('[data-action="toggle-sql-pretty"]').getAttribute("aria-pressed"),
    "true",
  );
  assert.match(h2.panel.querySelector(".q-sql").textContent, /\nFROM users u/);
});

test("Slow query filter uses meta.slow_query_ms threshold and filters #q-list", async () => {
  const detail = {
    id: "req-slow",
    method: "GET",
    path: "/reports",
    status: 200,
    duration_ms: 120,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 3,
          total_ms: 95,
          statements: [
            {
              sql: "SELECT 1",
              elapsed_ms: 5,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [],
            },
            {
              sql: "SELECT * FROM reports WHERE year = 2026",
              elapsed_ms: 25,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [],
            },
            {
              sql: "SELECT * FROM invoices",
              elapsed_ms: 65,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-slow", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "warning" } },
      ]),
    ],
    details: { "req-slow": detail },
    meta: { slow_query_ms: 25 },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const slowBtn = h.panel.querySelector('[data-action="toggle-slow"]');
  assert.ok(slowBtn);
  assert.match(slowBtn.textContent, /2 slow \(≥25ms\)/);
  assert.equal(h.panel.querySelectorAll(".q-row").length, 3);
  assert.equal(h.panel.querySelectorAll(".q-row.q-slow").length, 2);

  slowBtn.click();
  assert.equal(slowBtn.getAttribute("aria-pressed"), "true");
  assert.equal(slowBtn.classList.contains("active"), true);
  assert.equal(h.panel.querySelectorAll(".q-row").length, 2);
  assert.doesNotMatch(h.panel.querySelector("#q-list").textContent, /SELECT 1/);
  assert.match(h.panel.querySelector("#q-list").textContent, /SELECT \* FROM reports/);
  assert.match(h.panel.querySelector("#q-list").textContent, /SELECT \* FROM invoices/);

  slowBtn.click();
  assert.equal(slowBtn.getAttribute("aria-pressed"), "false");
  assert.equal(h.panel.querySelectorAll(".q-row").length, 3);
});

test("Copy SQL+ interpolates ? and $1 bindings with SQL quote escaping, Option/bool/number formatting, and opaque markers", async () => {
  const detail = {
    id: "req-copy-sql",
    method: "POST",
    path: "/search",
    status: 200,
    duration_ms: 20,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 3,
          total_ms: 6,
          statements: [
            {
              sql: "SELECT '?' AS lit, \"col?\" FROM users WHERE name = ? AND age >= ? AND active = ? AND bio = ? AND deleted_at = ? AND secret = ? /* ? */",
              elapsed_ms: 2,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [
                { type_name: "&str", value: `"O'Reilly"` },
                { type_name: "i64", value: "30" },
                { type_name: "bool", value: "true" },
                { type_name: "core::option::Option<&str>", value: `Some("a'b")` },
                { type_name: "Option<String>", value: "None" },
                { type_name: "Secret", value: null },
              ],
            },
            {
              sql: "SELECT * FROM docs WHERE tenant = $2 AND author = $1 AND fallback = $1 AND note = '$1'",
              elapsed_ms: 2,
              connection: "postgres",
              driver: "postgres",
              bindings: [
                { type_name: "String", value: "alice's" },
                { type_name: "u32", value: "7" },
              ],
            },
            {
              sql: "SELECT 1",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-copy-sql", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "default" } },
      ]),
    ],
    details: { "req-copy-sql": detail },
    initialTab: "queries",
  });
  await flushMicrotasks();

  // Only statements with bindings get Copy SQL+
  const runnableBtns = h.panel.querySelectorAll("[data-copy-runnable-idx]");
  assert.equal(runnableBtns.length, 2);
  assert.equal(runnableBtns[0].getAttribute("data-copy-runnable-idx"), "0");
  assert.equal(runnableBtns[1].getAttribute("data-copy-runnable-idx"), "1");

  runnableBtns[0].click();
  await flushMicrotasks();
  assert.equal(
    h.copied[0],
    "SELECT '?' AS lit, \"col?\" FROM users WHERE name = 'O''Reilly' AND age >= 30 AND active = TRUE AND bio = 'a''b' AND deleted_at = NULL AND secret = NULL /* opaque */ /* ? */",
  );
  assert.equal(runnableBtns[0].textContent, "Copied");
  h.runTimers();
  assert.equal(runnableBtns[0].textContent, "Copy SQL+");

  runnableBtns[1].click();
  await flushMicrotasks();
  assert.equal(
    h.copied[1],
    "SELECT * FROM docs WHERE tenant = 7 AND author = 'alice''s' AND fallback = 'alice''s' AND note = '$1'",
  );

  // Clipboard failure shows "Failed"
  h.setClipboardFail(true);
  runnableBtns[0].click();
  await flushMicrotasks();
  assert.equal(runnableBtns[0].textContent, "Failed");
  h.runTimers();
  assert.equal(runnableBtns[0].textContent, "Copy SQL+");
});

// ---------------------------------------------------------------------------
// 2. Inline SQL EXPLAIN drawer
// ---------------------------------------------------------------------------

test("Inline EXPLAIN drawer posts with X-Toolbar header, renders warnings/rows/note, toggles, closes, and handles errors", async () => {
  let resolveExplain;
  const explainResponses = [
    () =>
      new Promise((resolve) => {
        resolveExplain = resolve;
      }),
    async () => ({
      ok: false,
      status: 403,
      async json() {
        return { error: "EXPLAIN denied for this host." };
      },
    }),
  ];
  let callIndex = 0;

  const detail = {
    id: "req-exp",
    method: "GET",
    path: "/posts",
    status: 200,
    duration_ms: 40,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 4,
          total_ms: 12,
          statements: [
            {
              sql: "SELECT * FROM posts WHERE author_id = ?",
              elapsed_ms: 8,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "5" }],
            },
            {
              sql: "/* cte */ WITH active AS (SELECT id FROM users) SELECT * FROM active",
              elapsed_ms: 2,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [],
            },
            {
              sql: "INSERT INTO audit (msg) VALUES ('ok')",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [],
            },
            {
              sql: "UPDATE posts SET views = views + 1 WHERE id = 1",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-exp", [
        { id: "queries", label: "Queries", badge: { count: 4, tone: "default" } },
      ]),
    ],
    details: { "req-exp": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
    explainHandler: () => explainResponses[callIndex++](),
  });
  await flushMicrotasks();

  // Only SELECT and WITH ... SELECT get an Explain button; INSERT and UPDATE do not
  const explainBtns = h.panel.querySelectorAll('[data-action="explain-query"]');
  assert.equal(explainBtns.length, 2);
  assert.equal(explainBtns[0].getAttribute("data-q-idx"), "0");
  assert.equal(explainBtns[1].getAttribute("data-q-idx"), "1");

  // Trigger EXPLAIN on query 0 -> shows loading state while in flight
  explainBtns[0].click();
  assert.match(h.panel.textContent, /Running EXPLAIN…/);

  const explainCall = h.fetchCalls.find((c) => c.url === "/_toolbar/explain");
  assert.ok(explainCall);
  assert.equal(explainCall.method, "POST");
  assert.equal(explainCall.headers["X-Toolbar"], "1");
  assert.deepEqual(JSON.parse(explainCall.body), { request_id: "req-exp", query_index: 0 });

  // Resolve EXPLAIN response with SCAN warning + indexed row + null cell + note + XSS attempt
  resolveExplain({
    ok: true,
    status: 200,
    async json() {
      return {
        driver: "sqlite",
        columns: ["id", "parent", "detail"],
        rows: [
          [2, null, "SCAN posts <img src=x onerror=alert(1)>"],
          [5, 0, "SEARCH users USING INDEX idx_users_id (id=?)"],
        ],
        warnings: ["Full table scan detected on posts"],
        note: "Executed with NULL bindings for safety",
      };
    },
  });
  await flushMicrotasks();

  assertNoUnescapedXss(h.panel);
  const box = h.panel.querySelector(".explain-box");
  assert.ok(box);
  assert.match(box.textContent, /EXPLAIN/);
  assert.match(box.textContent, /sqlite/);
  assert.match(box.textContent, /1 warning/);
  assert.match(box.textContent, /SCAN/);
  assert.match(box.textContent, /Full table scan detected on posts/);
  assert.match(box.textContent, /Executed with NULL bindings for safety/);
  assert.match(box.textContent, /NULL/);

  const bodyRows = box.querySelectorAll("tbody tr");
  assert.equal(bodyRows.length, 2);
  assert.equal(bodyRows[0].classList.contains("explain-row-warn"), true);
  assert.equal(bodyRows[1].classList.contains("explain-row-warn"), false);

  // Clicking Explain again toggles the cached drawer hidden -> visible without another POST
  const postsBefore = h.fetchCalls.filter((c) => c.url === "/_toolbar/explain").length;
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="0"]').click();
  assert.equal(h.panel.querySelector(".explain-box"), null);
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="0"]').click();
  assert.ok(h.panel.querySelector(".explain-box"));
  assert.equal(h.fetchCalls.filter((c) => c.url === "/_toolbar/explain").length, postsBefore);

  // Clicking close-explain removes the drawer
  h.panel.querySelector('[data-action="close-explain"]').click();
  assert.equal(h.panel.querySelector(".explain-box"), null);

  // Query 1 returns 403 error -> renders .explain-err cleanly without throwing
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="1"]').click();
  await flushMicrotasks();
  const errBox = h.panel.querySelector(".explain-box.explain-err");
  assert.ok(errBox);
  assert.match(errBox.textContent, /EXPLAIN failed/);
  assert.match(errBox.textContent, /EXPLAIN denied for this host\./);
});

test("Inline EXPLAIN hides button when meta.explain_enabled === false or for DELETE / WITH ... DELETE", async () => {
  const statements = [
    { sql: "SELECT * FROM users", elapsed_ms: 1, connection: "sqlite", driver: "sqlite" },
    {
      sql: "DELETE FROM sessions WHERE id = 1",
      elapsed_ms: 1,
      connection: "sqlite",
      driver: "sqlite",
    },
    {
      sql: "WITH old AS (SELECT id FROM logs) DELETE FROM logs WHERE id IN (SELECT id FROM old)",
      elapsed_ms: 1,
      connection: "sqlite",
      driver: "sqlite",
    },
  ];
  const detail = {
    id: "req-exp-off",
    method: "DELETE",
    path: "/sessions",
    status: 204,
    duration_ms: 10,
    collectors: [{ id: "queries", label: "Queries", data: { count: 3, statements } }],
  };

  // Enabled: only the plain SELECT gets an Explain button (DELETE and WITH...DELETE do not)
  const hOn = createToolbarHarness({
    summaries: [
      makeSummary("req-exp-off", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "default" } },
      ]),
    ],
    details: { "req-exp-off": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
  });
  await flushMicrotasks();
  assert.equal(hOn.panel.querySelectorAll('[data-action="explain-query"]').length, 1);

  // Disabled: zero Explain buttons
  const hOff = createToolbarHarness({
    summaries: [
      makeSummary("req-exp-off", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "default" } },
      ]),
    ],
    details: { "req-exp-off": detail },
    meta: { explain_enabled: false },
    initialTab: "queries",
  });
  await flushMicrotasks();
  assert.equal(hOff.panel.querySelectorAll('[data-action="explain-query"]').length, 0);
});

// ---------------------------------------------------------------------------
// 3. Clickable IDE links (buildEditorHref / renderLocation) + security
// ---------------------------------------------------------------------------

test("Clickable IDE links build safe hrefs for all editors and custom templates, enforce base path containment, and reject unsafe inputs", async () => {
  async function renderLocWithMeta(meta, location) {
    const detail = {
      id: "req-loc",
      method: "GET",
      path: "/",
      status: 200,
      duration_ms: 5,
      collectors: [
        {
          id: "queries",
          label: "Queries",
          data: {
            count: 1,
            statements: [
              {
                sql: "SELECT 1",
                elapsed_ms: 1,
                connection: "sqlite",
                driver: "sqlite",
                location,
              },
            ],
          },
        },
      ],
    };
    const h = createToolbarHarness({
      summaries: [
        makeSummary("req-loc", [
          { id: "queries", label: "Queries", badge: { count: 1, tone: "default" } },
        ]),
      ],
      details: { "req-loc": detail },
      meta,
      initialTab: "queries",
    });
    await flushMicrotasks();
    return h.panel.querySelector(".q-loc");
  }

  // cursor + editor_base_path with relative file:line:col
  const cursorLoc = await renderLocWithMeta(
    { editor: "cursor", editor_base_path: "/app" },
    "src/main.rs:42:5",
  );
  const cursorLink = cursorLoc.querySelector("a.loc-link");
  assert.ok(cursorLink);
  assert.equal(cursorLink.getAttribute("href"), "cursor://file/app/src/main.rs:42:5");
  assert.equal(cursorLink.textContent, "src/main.rs:42:5");

  // phpstorm query-string encoding
  const phpstormLoc = await renderLocWithMeta(
    { editor: "phpstorm", editor_base_path: "/app" },
    "src/controllers/home.rs:19",
  );
  assert.equal(
    phpstormLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "phpstorm://open?file=%2Fapp%2Fsrc%2Fcontrollers%2Fhome.rs&line=19",
  );

  // vscode with absolute path inside editor_base_path does not double-prepend base path
  const vscodeInsideLoc = await renderLocWithMeta(
    { editor: "vscode", editor_base_path: "/app" },
    "/app/src/lib.rs:8:3",
  );
  assert.equal(
    vscodeInsideLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "vscode://file/app/src/lib.rs:8:3",
  );

  // vscode with absolute path OUTSIDE editor_base_path is rejected (plain text, no <a>)
  const vscodeOutsideLoc = await renderLocWithMeta(
    { editor: "vscode", editor_base_path: "/app" },
    "/srv/project/src/lib.rs:8:3",
  );
  assert.equal(vscodeOutsideLoc.querySelector("a"), null);
  assert.equal(vscodeOutsideLoc.textContent, "/srv/project/src/lib.rs:8:3");

  // Built-in editor presets: sublime, rustrover, idea, windsurf, vscode-insiders, zed
  const sublimeLoc = await renderLocWithMeta(
    { editor: "sublime", editor_base_path: "/app" },
    "src/main.rs:10",
  );
  assert.equal(
    sublimeLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "subl://open?url=file:///app/src/main.rs&line=10",
  );

  const rustroverLoc = await renderLocWithMeta(
    { editor: "rustrover", editor_base_path: "/app" },
    "src/main.rs:21",
  );
  assert.equal(
    rustroverLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "rustrover://open?file=%2Fapp%2Fsrc%2Fmain.rs&line=21",
  );

  const ideaLoc = await renderLocWithMeta(
    { editor: "idea", editor_base_path: "/app" },
    "src/main.rs:22",
  );
  assert.equal(
    ideaLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "idea://open?file=%2Fapp%2Fsrc%2Fmain.rs&line=22",
  );

  const windsurfLoc = await renderLocWithMeta(
    { editor: "windsurf", editor_base_path: "/app" },
    "src/main.rs:23:4",
  );
  assert.equal(
    windsurfLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "windsurf://file/app/src/main.rs:23:4",
  );

  const insidersLoc = await renderLocWithMeta(
    { editor: "vscode-insiders", editor_base_path: "/app" },
    "src/main.rs:24:2",
  );
  assert.equal(
    insidersLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "vscode-insiders://file/app/src/main.rs:24:2",
  );

  const zedLoc = await renderLocWithMeta(
    { editor: "zed", editor_base_path: "/app" },
    "src/main.rs:25:9",
  );
  assert.equal(
    zedLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "zed://file/app/src/main.rs:25:9",
  );

  // Custom safe templates including jetbrains://
  const customLoc = await renderLocWithMeta(
    { editor: "zed://file/{file}:{line}:{col}", editor_base_path: "/app" },
    "src/main.rs:42:5",
  );
  assert.equal(
    customLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "zed://file/app/src/main.rs:42:5",
  );

  const jetbrainsLoc = await renderLocWithMeta(
    { editor: "jetbrains://rustrover/open?file={file}&line={line}", editor_base_path: "/app" },
    "src/main.rs:33",
  );
  assert.equal(
    jetbrainsLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "jetbrains://rustrover/open?file=%2Fapp%2Fsrc%2Fmain.rs&line=33",
  );

  // Windows paths and spaces in paths
  const winLoc = await renderLocWithMeta(
    { editor: "vscode", editor_base_path: "C:\\Projects\\app" },
    "src\\main.rs:12:4",
  );
  assert.equal(
    winLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "vscode://file/C:/Projects/app/src/main.rs:12:4",
  );

  const spaceLoc = await renderLocWithMeta(
    { editor: "cursor", editor_base_path: "/my app" },
    "src/my file.rs:7:2",
  );
  assert.equal(
    spaceLoc.querySelector("a.loc-link")?.getAttribute("href"),
    "cursor://file/my%20app/src/my%20file.rs:7:2",
  );

  // Security: unsafe schemes, traversal, leading-dash segments, unsafe custom templates, and control chars
  const unsafeCases = [
    [{ editor: "javascript:alert(1)//{file}", editor_base_path: "/app" }, "src/main.rs:1"],
    [{ editor: "data:text/html,{file}", editor_base_path: "/app" }, "src/main.rs:1"],
    [{ editor: "http://evil.test/{file}:{line}", editor_base_path: "/app" }, "src/main.rs:1"],
    [{ editor: "cursor://file/{file}\n:1", editor_base_path: "/app" }, "src/main.rs:1"],
    [{ editor: "cursor", editor_base_path: "/app" }, "src/main.rs\x00:1"],
    [{ editor: "cursor", editor_base_path: "/app" }, "../../etc/passwd:1"],
    [{ editor: "cursor", editor_base_path: "/app" }, "-rf/main.rs:1"],
    [{ editor: "vscode://vscode.git/clone?url={file}", editor_base_path: "/app" }, "src/main.rs:1"],
    [{ editor: "jetbrains://evil/clone?url={file}", editor_base_path: "/app" }, "src/main.rs:1"],
  ];

  for (const [meta, loc] of unsafeCases) {
    const locEl = await renderLocWithMeta(meta, loc);
    assert.equal(
      locEl.querySelector("a"),
      null,
      `Unsafe editor config (${meta.editor} / ${loc}) must not render an anchor`,
    );
    assert.equal(locEl.textContent, loc);
  }
});

// ---------------------------------------------------------------------------
// 4. All 8 new collector renderers + XSS escaping
// ---------------------------------------------------------------------------

test("Exceptions collector renders status, type, message, IDE link, and cause chain", async () => {
  const detail = {
    id: "req-exc",
    method: "POST",
    path: "/checkout",
    status: 500,
    duration_ms: 30,
    collectors: [
      {
        id: "exceptions",
        label: "Exceptions",
        data: {
          truncated_count: 1,
          items: [
            {
              status: 500,
              error_type: "AppError::PaymentFailed",
              message: "Stripe declined card",
              location: "src/payments.rs:88:12",
              offset_ms: 14.5,
              chain: ["card_declined", "insufficient_funds"],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-exc", [
        { id: "exceptions", label: "Exceptions", badge: { count: 1, tone: "danger" } },
      ]),
    ],
    details: { "req-exc": detail },
    meta: { editor: "cursor", editor_base_path: "/app" },
    initialTab: "exceptions",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /1 exception/);
  assert.match(h.panel.textContent, /1 truncated/);
  assert.ok(h.panel.querySelector(".exc-card .badge.err"));
  assert.match(h.panel.querySelector(".exc-type").textContent, /AppError::PaymentFailed/);
  assert.match(h.panel.querySelector(".exc-msg").textContent, /Stripe declined card/);
  assert.equal(
    h.panel.querySelector("a.loc-link")?.getAttribute("href"),
    "cursor://file/app/src/payments.rs:88:12",
  );
  const chainItems = h.panel.querySelectorAll(".exc-chain li").map((li) => li.textContent);
  assert.deepEqual(chainItems, ["card_declined", "insufficient_funds"]);
});

test("Views collector renders Inertia page sections (XHR vs Initial HTML) and MiniJinja templates table", async () => {
  const detail = {
    id: "req-views",
    method: "GET",
    path: "/posts",
    status: 200,
    duration_ms: 25,
    collectors: [
      {
        id: "views",
        label: "Views",
        data: {
          is_inertia_xhr: true,
          truncated_count: 2,
          inertia: {
            component: "Posts/Index",
            url: "/posts?page=1",
            version: "abc1234567890",
            props: {
              posts: [{ id: 1, title: "Hello" }],
              auth: { user: "Dennis" },
            },
            errors: { title: "Title is required" },
            flash: { success: "Post saved" },
            deferredProps: { default: ["comments"] },
          },
          templates: [
            { name: "layouts/app.html", engine: "minijinja", duration_ms: 1.4, offset_ms: 3.2 },
            { name: "posts/index.html", engine: "minijinja", duration_ms: 0.5, offset_ms: 4.8 },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-views", [
        { id: "views", label: "Views", badge: { count: 2, tone: "info" } },
      ]),
    ],
    details: { "req-views": detail },
    initialTab: "views",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /Posts\/Index/);
  assert.match(h.panel.textContent, /XHR/);
  assert.match(h.panel.textContent, /Errors/);
  assert.match(h.panel.textContent, /Title is required/);
  assert.match(h.panel.textContent, /Flash/);
  assert.match(h.panel.textContent, /Post saved/);
  assert.match(h.panel.textContent, /Props/);
  assert.match(h.panel.textContent, /Deferred Props/);
  assert.match(h.panel.textContent, /Templates \(2\)/);
  assert.match(h.panel.textContent, /2 truncated/);

  const templateRows = h.panel.querySelectorAll(".data-table tbody tr");
  assert.equal(templateRows.length, 2);
  assert.match(templateRows[0].textContent, /layouts\/app\.html/);
  assert.match(templateRows[0].textContent, /minijinja/);

  // Verify Initial HTML badge when is_inertia_xhr is false
  const initialDetail = structuredClone(detail);
  initialDetail.id = "req-views-html";
  initialDetail.collectors[0].data.is_inertia_xhr = false;
  const hHtml = createToolbarHarness({
    summaries: [makeSummary("req-views-html", [{ id: "views", label: "Views" }])],
    details: { "req-views-html": initialDetail },
    initialTab: "views",
  });
  await flushMicrotasks();
  assert.match(hHtml.panel.textContent, /Initial HTML/);
});

test("Cache collector renders hit rate, operation summary, and live filter-cache input", async () => {
  const detail = {
    id: "req-cache",
    method: "GET",
    path: "/catalog",
    status: 200,
    duration_ms: 18,
    collectors: [
      {
        id: "cache",
        label: "Cache",
        data: {
          count: 4,
          hits: 2,
          misses: 1,
          writes: 1,
          forgets: 0,
          flushes: 0,
          hit_rate_pct: 66.7,
          total_ms: 4.5,
          events: [
            {
              operation: "hit",
              store: "redis",
              key: "products:featured",
              duration_ms: 1.1,
              offset_ms: 2,
            },
            { operation: "miss", store: "redis", key: "cart:42", duration_ms: 1.2, offset_ms: 4 },
            {
              operation: "write",
              store: "redis",
              key: "cart:42",
              ttl_seconds: 300,
              duration_ms: 1.5,
              offset_ms: 6,
            },
            {
              operation: "hit",
              store: "memory",
              key: "config:flags",
              duration_ms: 0.7,
              offset_ms: 8,
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-cache", [
        { id: "cache", label: "Cache", badge: { count: 4, tone: "info" } },
      ]),
    ],
    details: { "req-cache": detail },
    initialTab: "cache",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /66\.7% hit rate/);
  assert.match(h.panel.textContent, /2 hits/);
  assert.match(h.panel.textContent, /1 misses/);
  assert.match(h.panel.textContent, /1 writes/);
  assert.match(h.panel.textContent, /TTL 300s/);
  assert.equal(h.panel.querySelectorAll("#cache-list .q-row").length, 4);

  const filterInput = h.panel.querySelector('[data-action="filter-cache"]');
  filterInput.value = "miss";
  filterInput.dispatchEvent({ type: "input" });
  assert.equal(h.panel.querySelectorAll("#cache-list .q-row").length, 1);
  assert.match(h.panel.querySelector("#cache-list").textContent, /cart:42/);

  filterInput.value = "memory";
  filterInput.dispatchEvent({ type: "input" });
  assert.equal(h.panel.querySelectorAll("#cache-list .q-row").length, 1);
  assert.match(h.panel.querySelector("#cache-list").textContent, /config:flags/);

  filterInput.value = "does-not-exist";
  filterInput.dispatchEvent({ type: "input" });
  assert.match(h.panel.querySelector("#cache-list").textContent, /No cache operations match/);
});

test("HTTP Client collector renders method, status/ERR badge, URL, duration, and error box", async () => {
  const detail = {
    id: "req-http",
    method: "POST",
    path: "/webhooks",
    status: 200,
    duration_ms: 180,
    collectors: [
      {
        id: "http_client",
        label: "HTTP",
        data: {
          count: 2,
          failed_count: 1,
          total_ms: 145,
          requests: [
            {
              method: "POST",
              url: "https://api.stripe.com/v1/charges",
              status: 200,
              duration_ms: 45,
              offset_ms: 10,
            },
            {
              method: "GET",
              url: "https://hooks.slack.com/services/T00/B00",
              status: null,
              duration_ms: 100,
              offset_ms: 60,
              error: "connection timed out after 100ms",
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-http", [
        { id: "http_client", label: "HTTP", badge: { count: 2, tone: "danger" } },
      ]),
    ],
    details: { "req-http": detail },
    initialTab: "http_client",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /2 requests/);
  assert.match(h.panel.textContent, /1 failed/);
  const rows = h.panel.querySelectorAll(".q-list .q-row");
  assert.equal(rows.length, 2);
  assert.match(rows[0].textContent, /POST/);
  assert.match(rows[0].textContent, /200/);
  assert.match(rows[0].textContent, /https:\/\/api\.stripe\.com\/v1\/charges/);
  assert.equal(rows[0].classList.contains("msg-row-err"), false);

  assert.equal(rows[1].classList.contains("msg-row-err"), true);
  assert.match(rows[1].textContent, /ERR/);
  assert.match(rows[1].querySelector(".http-err").textContent, /connection timed out after 100ms/);
});

test("Session collector renders session ID, Validation Errors, Flash Data, Old Input, and Attributes", async () => {
  const detail = {
    id: "req-sess",
    method: "GET",
    path: "/settings",
    status: 200,
    duration_ms: 12,
    collectors: [
      {
        id: "session",
        label: "Session",
        data: {
          has_session: true,
          id: "sess_9f8e7d",
          errors: { email: "Must be a valid email" },
          flash: { status: "Profile updated" },
          old_input: { email: "bad@" },
          attributes: { locale: "en", prefs: { theme: "dark" } },
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-sess", [{ id: "session", label: "Session" }])],
    details: { "req-sess": detail },
    initialTab: "session",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /Session ID:\s*sess_9f8e7d/);
  assert.match(h.panel.textContent, /2 attributes/);
  assert.ok(h.panel.querySelector(".session-card.session-err"));
  assert.match(h.panel.querySelector(".session-card.session-err").textContent, /Validation Errors/);
  assert.match(
    h.panel.querySelector(".session-card.session-err").textContent,
    /Must be a valid email/,
  );
  assert.ok(h.panel.querySelector(".session-card.session-info"));
  assert.match(h.panel.querySelector(".session-card.session-info").textContent, /Flash Data/);
  assert.match(h.panel.querySelector(".session-card.session-info").textContent, /Profile updated/);
  assert.match(h.panel.textContent, /Old Input/);
  assert.match(h.panel.textContent, /bad@/);
  assert.match(h.panel.textContent, /Attributes/);
  assert.match(h.panel.textContent, /"theme": "dark"/);
});

test("Auth collector renders Authenticated user attributes and Guest state", async () => {
  const authDetail = {
    id: "req-auth",
    method: "GET",
    path: "/me",
    status: 200,
    duration_ms: 8,
    collectors: [
      {
        id: "auth",
        label: "Auth",
        data: {
          authenticated: true,
          user_label: "dennis@example.com",
          user: { id: 7, role: "admin", verified: true },
        },
      },
    ],
  };

  const hAuth = createToolbarHarness({
    summaries: [makeSummary("req-auth", [{ id: "auth", label: "Auth" }])],
    details: { "req-auth": authDetail },
    initialTab: "auth",
  });
  await flushMicrotasks();

  assert.match(hAuth.panel.querySelector(".badge.ok").textContent, /Authenticated/);
  assert.match(hAuth.panel.textContent, /dennis@example\.com/);
  assert.match(hAuth.panel.querySelector(".kv-table").textContent, /admin/);

  const guestDetail = {
    id: "req-guest",
    method: "GET",
    path: "/login",
    status: 200,
    duration_ms: 5,
    collectors: [
      {
        id: "auth",
        label: "Auth",
        data: { authenticated: false, user_label: null, user: null },
      },
    ],
  };

  const hGuest = createToolbarHarness({
    summaries: [makeSummary("req-guest", [{ id: "auth", label: "Auth" }])],
    details: { "req-guest": guestDetail },
    initialTab: "auth",
  });
  await flushMicrotasks();

  assert.match(hGuest.panel.textContent, /Guest/);
  assert.match(hGuest.panel.textContent, /No authenticated user on this request/);
});

test("Mail collector renders MAIL vs SMS badges, addresses, attachments, and escaped text/HTML previews", async () => {
  const detail = {
    id: "req-mail",
    method: "POST",
    path: "/invite",
    status: 200,
    duration_ms: 25,
    collectors: [
      {
        id: "mail",
        label: "Mail",
        data: {
          mail_count: 1,
          sms_count: 1,
          items: [
            {
              kind: "mail",
              subject: "Welcome aboard",
              from: "noreply@app.test",
              to: "user@app.test",
              cc: "team@app.test",
              attachments: 2,
              offset_ms: 10,
              text_preview: "Plain welcome body",
              html_preview: '<h1>Hi</h1><script>alert("xss")</script><img src=x onerror=alert(1)>',
            },
            {
              kind: "sms",
              subject: "OTP Code",
              to: "+15550001111",
              attachments: 0,
              offset_ms: 15,
              text_preview: "Your code is 123456",
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-mail", [{ id: "mail", label: "Mail", badge: { count: 2, tone: "info" } }]),
    ],
    details: { "req-mail": detail },
    initialTab: "mail",
  });
  await flushMicrotasks();

  assertNoUnescapedXss(h.panel);
  assert.match(h.panel.textContent, /1 email/);
  assert.match(h.panel.textContent, /1 SMS/);

  const rows = h.panel.querySelectorAll(".q-list .q-row");
  assert.equal(rows.length, 2);
  assert.match(rows[0].querySelector(".badge.info").textContent, /^MAIL$/);
  assert.match(rows[0].textContent, /Welcome aboard/);
  assert.match(rows[0].textContent, /noreply@app\.test/);
  assert.match(rows[0].textContent, /user@app\.test/);
  assert.match(rows[0].textContent, /2 attachments/);
  assert.match(rows[0].textContent, /Plain welcome body/);
  assert.match(rows[0].textContent, /HTML Source Preview/);
  // Raw HTML source is escaped inside <pre>, never injected as live <h1>/<script>/<img>
  assert.equal(rows[0].querySelectorAll("h1, script, img").length, 0);
  assert.match(h.panel.innerHTML, /&lt;h1&gt;Hi&lt;\/h1&gt;&lt;script&gt;/);

  assert.match(rows[1].querySelector(".badge.warn").textContent, /^SMS$/);
  assert.match(rows[1].textContent, /OTP Code/);
  assert.match(rows[1].textContent, /\+15550001111/);
  assert.match(rows[1].textContent, /Your code is 123456/);
});

test("Context collector renders key/value table including nested JSON values", async () => {
  const detail = {
    id: "req-ctx",
    method: "GET",
    path: "/orders",
    status: 200,
    duration_ms: 9,
    collectors: [
      {
        id: "context",
        label: "Context",
        data: {
          values: {
            trace_id: "trc_abc",
            tenant: { id: 42, plan: "pro" },
            empty_key: null,
          },
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-ctx", [
        { id: "context", label: "Context", badge: { count: 3, tone: "default" } },
      ]),
    ],
    details: { "req-ctx": detail },
    initialTab: "context",
  });
  await flushMicrotasks();

  const tableText = h.panel.querySelector(".kv-table").textContent;
  assert.match(tableText, /trace_id/);
  assert.match(tableText, /trc_abc/);
  assert.match(tableText, /"plan": "pro"/);
  assert.match(tableText, /empty_key/);
  assert.match(tableText, /null/);
});

test("All 8 new collector renderers HTML-escape <script> and <img onerror> payloads", async () => {
  const evil = '<script>window.__xss=1</script><img src=x onerror="alert(1)">';
  const collectorFixtures = [
    [
      "exceptions",
      {
        items: [
          {
            status: 500,
            error_type: evil,
            message: evil,
            location: `${evil}:1`,
            chain: [evil],
          },
        ],
      },
    ],
    [
      "views",
      {
        is_inertia_xhr: false,
        inertia: {
          component: evil,
          url: evil,
          version: evil,
          props: { [evil]: evil },
          errors: { [evil]: evil },
          flash: { [evil]: evil },
          deferredProps: { [evil]: [evil] },
        },
        templates: [{ name: evil, engine: evil, duration_ms: 1, offset_ms: 1 }],
      },
    ],
    [
      "cache",
      {
        count: 1,
        hits: 1,
        misses: 0,
        writes: 0,
        hit_rate_pct: 100,
        total_ms: 1,
        events: [{ operation: evil, store: evil, key: evil, duration_ms: 1, offset_ms: 1 }],
      },
    ],
    [
      "http_client",
      {
        count: 1,
        failed_count: 1,
        total_ms: 10,
        requests: [{ method: evil, url: evil, status: null, duration_ms: 10, error: evil }],
      },
    ],
    [
      "session",
      {
        has_session: true,
        id: evil,
        errors: { [evil]: evil },
        flash: { [evil]: evil },
        old_input: { [evil]: evil },
        attributes: { [evil]: evil },
      },
    ],
    [
      "auth",
      {
        authenticated: true,
        user_label: evil,
        user: { [evil]: evil },
      },
    ],
    [
      "mail",
      {
        mail_count: 1,
        sms_count: 0,
        items: [
          {
            kind: "mail",
            subject: evil,
            from: evil,
            to: evil,
            cc: evil,
            bcc: evil,
            text_preview: evil,
            html_preview: evil,
          },
        ],
      },
    ],
    [
      "context",
      {
        values: { [evil]: evil },
      },
    ],
  ];

  for (const [id, data] of collectorFixtures) {
    const detail = {
      id: `req-xss-${id}`,
      method: "GET",
      path: "/",
      status: 200,
      duration_ms: 5,
      collectors: [{ id, label: id, data }],
    };
    const h = createToolbarHarness({
      summaries: [
        makeSummary(detail.id, [{ id, label: id, badge: { count: 1, tone: "default" } }]),
      ],
      details: { [detail.id]: detail },
      initialTab: id,
    });
    await flushMicrotasks();

    assertNoUnescapedXss(h.panel);
    assert.match(
      h.panel.innerHTML,
      /&lt;script&gt;/,
      `Collector "${id}" should render escaped payload text`,
    );
  }
});

// ---------------------------------------------------------------------------
// 5. Upgraded route, request, and timeline renderers
// ---------------------------------------------------------------------------

test("Route renderer shows domain, middleware badges, and Browse All Routes with live filtering", async () => {
  const detail = {
    id: "req-route",
    method: "GET",
    path: "/admin/users/7",
    query_string: "tab=roles",
    status: 200,
    duration_ms: 10,
    collectors: [
      {
        id: "route",
        label: "Route",
        data: {
          method: "GET",
          path: "/admin/users/7",
          query_string: "tab=roles",
          status: 200,
          uri: "/admin/users/{id}",
          domain: "admin.example.test",
          handler: "AdminUsersController::show",
          middleware: ["auth", "can:manage-users"],
          params: [["id", "7"]],
          is_inertia: true,
          inertia_component: "Admin/Users/Show",
        },
      },
    ],
  };

  const registeredRoutes = [
    {
      methods: ["GET", "HEAD"],
      uri: "/admin/users/{id}",
      domain: "admin.example.test",
      handler: "AdminUsersController::show",
      middleware: ["auth", "can:manage-users"],
    },
    {
      methods: ["POST"],
      uri: "/api/webhooks/stripe",
      domain: "api.example.test",
      handler: "StripeWebhookController::handle",
      middleware: ["throttle:60,1"],
    },
  ];

  const h = createToolbarHarness({
    summaries: [makeSummary("req-route", [{ id: "route", label: "Route" }])],
    details: { "req-route": detail },
    routes: registeredRoutes,
    initialTab: "route",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /admin\.example\.test/);
  assert.match(h.panel.textContent, /AdminUsersController::show/);
  const mwBadges = h.panel.querySelectorAll(".chip-list .badge").map((b) => b.textContent);
  assert.deepEqual(mwBadges, ["auth", "can:manage-users"]);

  // Click Browse All Routes -> fetches GET /_toolbar/routes and renders table
  h.panel.querySelector('[data-action="toggle-all-routes"]').click();
  await flushMicrotasks();

  assert.ok(h.fetchCalls.some((c) => c.method === "GET" && c.url === "/_toolbar/routes"));
  assert.match(h.panel.textContent, /Registered Routes \(2\)/);
  assert.equal(h.panel.querySelectorAll("#routes-list tbody tr").length, 2);
  assert.equal(
    h.panel.querySelectorAll("#routes-list tbody tr.route-current").length,
    1,
    "Current route should be highlighted",
  );

  // Filter routes live via filter-routes input
  const filterInput = h.panel.querySelector('[data-action="filter-routes"]');
  filterInput.value = "stripe";
  filterInput.dispatchEvent({ type: "input" });
  assert.equal(h.panel.querySelectorAll("#routes-list tbody tr").length, 1);
  assert.match(
    h.panel.querySelector("#routes-list").textContent,
    /StripeWebhookController::handle/,
  );

  filterInput.value = "nonexistent-route";
  filterInput.dispatchEvent({ type: "input" });
  assert.match(h.panel.querySelector("#routes-list").textContent, /No routes match/);
});

test("Request renderer shows redirect banner with Inspect redirect switching, query_params, input, and response_preview", async () => {
  const redirectDetail = {
    id: "req-login",
    method: "POST",
    path: "/login",
    status: 302,
    duration_ms: 18,
    collectors: [
      {
        id: "request",
        label: "Request",
        data: {
          redirect_to: "/dashboard",
          request_headers: { host: ["localhost"] },
          response_headers: { location: ["/dashboard"] },
        },
      },
    ],
  };

  const dashDetail = {
    id: "req-dash",
    method: "GET",
    path: "/dashboard",
    status: 200,
    duration_ms: 22,
    collectors: [
      {
        id: "request",
        label: "Request",
        data: {
          redirect_from: "req-login",
          redirect_from_label: "POST /login (302)",
          response_bytes: 2048,
          response_content_type: "application/json",
          query_params: [
            ["page", "2"],
            ["sort", "recent"],
          ],
          input: { search: "rust", tags: ["toolbar", "axum"] },
          response_preview: JSON.stringify({ ok: true, total: 15 }, null, 2),
          request_headers: { accept: ["application/json"] },
          response_headers: { "content-type": ["application/json"] },
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-dash", [{ id: "request", label: "Request" }], {
        path: "/dashboard",
        redirect_from: "req-login",
        redirect_from_label: "POST /login (302)",
      }),
      makeSummary("req-login", [{ id: "request", label: "Request" }], {
        method: "POST",
        path: "/login",
        status: 302,
      }),
    ],
    details: { "req-dash": dashDetail, "req-login": redirectDetail },
    initialTab: "request",
  });
  await flushMicrotasks();

  assert.match(h.panel.querySelector(".redirect-banner").textContent, /POST \/login \(302\)/);
  assert.match(h.panel.textContent, /2\.0 KB/);
  assert.match(h.panel.textContent, /Query Parameters/);
  assert.match(h.panel.textContent, /recent/);
  assert.match(h.panel.textContent, /Request Input/);
  assert.match(h.panel.textContent, /"axum"/);
  assert.match(h.panel.textContent, /Response Preview/);
  assert.match(h.panel.textContent, /"total": 15/);
  assert.match(h.panel.textContent, /application\/json/);

  // Clicking "Inspect redirect" switches selected request to req-login and renders its details
  const inspectBtn = h.panel.querySelector('[data-action="select-request"][data-id="req-login"]');
  assert.ok(inspectBtn);
  inspectBtn.click();
  await flushMicrotasks();

  assert.equal(h.shadow.getElementById("req-select").value, "req-login");
  assert.equal(h.shadow.getElementById("pin-btn").textContent, "Pinned");
  assert.match(h.panel.querySelector(".redirect-banner.redirect-out").textContent, /\/dashboard/);

  // Legacy plain-object query_params fallback still renders
  const legacyDetail = {
    id: "req-legacy",
    method: "GET",
    path: "/legacy",
    status: 200,
    duration_ms: 8,
    collectors: [
      {
        id: "request",
        label: "Request",
        data: {
          query_params: { legacy_key: "legacy_val" },
          request_headers: { accept: ["text/html"] },
          response_headers: { "content-type": ["text/html"] },
        },
      },
    ],
  };
  const hLegacy = createToolbarHarness({
    summaries: [makeSummary("req-legacy", [{ id: "request", label: "Request" }])],
    details: { "req-legacy": legacyDetail },
    initialTab: "request",
  });
  await flushMicrotasks();
  assert.match(hLegacy.panel.textContent, /Query Parameters/);
  assert.match(hLegacy.panel.textContent, /legacy_key/);
  assert.match(hLegacy.panel.textContent, /legacy_val/);
});

test("Timeline renderer displays tracing_span, cache, http, view, and exception events and expands detail cards cleanly", async () => {
  const detail = {
    id: "req-tl-new",
    method: "POST",
    path: "/checkout",
    status: 500,
    duration_ms: 100,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 100,
          app_ms: 90,
          sql_ms: 0,
          sql_wall_ms: 0,
          truncated_tracing_spans: 2,
          events: [
            {
              kind: "span",
              source: "tracing",
              target: "app::checkout",
              order: 1,
              label: "process_checkout",
              start_ms: 2,
              duration_ms: 85,
              end_ms: 87,
              depth: 0,
            },
            {
              kind: "cache",
              order: 2,
              cache_index: 0,
              operation: "miss",
              store: "redis",
              label: "MISS pricing:tier",
              start_ms: 5,
              duration_ms: 4,
              end_ms: 9,
              depth: 1,
            },
            {
              kind: "http",
              order: 3,
              http_index: 0,
              method: "POST",
              status: null,
              error: "timeout",
              label: "POST https://pay.example.test/charge",
              start_ms: 12,
              duration_ms: 50,
              end_ms: 62,
              depth: 1,
            },
            {
              kind: "view",
              order: 4,
              view_index: 0,
              engine: "minijinja",
              label: "errors/500.html",
              start_ms: 65,
              duration_ms: 8,
              end_ms: 73,
              depth: 1,
            },
            {
              kind: "exception",
              order: 5,
              exception_index: 0,
              error_type: "PaymentTimeout",
              status: 504,
              label: "Gateway timed out",
              start_ms: 62,
              duration_ms: 0,
              end_ms: 62,
              depth: 1,
            },
          ],
        },
      },
      {
        id: "cache",
        label: "Cache",
        data: {
          events: [{ operation: "miss", store: "redis", key: "pricing:tier:pro", ttl_seconds: 60 }],
        },
      },
      {
        id: "http_client",
        label: "HTTP",
        data: {
          requests: [
            {
              method: "POST",
              url: "https://pay.example.test/charge",
              status: null,
              error: "upstream gateway timeout",
            },
          ],
        },
      },
      {
        id: "views",
        label: "Views",
        data: {
          templates: [{ name: "errors/500.html", engine: "minijinja", duration_ms: 8 }],
        },
      },
      {
        id: "exceptions",
        label: "Exceptions",
        data: {
          items: [
            {
              error_type: "PaymentTimeout",
              message: "Gateway timed out after 50ms",
              status: 504,
              location: "src/pay.rs:55",
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary(
        "req-tl-new",
        [{ id: "timeline", label: "Timeline", badge: { count: 5, tone: "info" } }],
        {
          method: "POST",
          path: "/checkout",
          status: 500,
          duration_ms: 100,
        },
      ),
    ],
    details: { "req-tl-new": detail },
    meta: { editor: "cursor", editor_base_path: "/app" },
    initialTab: "timeline",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /2 truncated/);
  const rows = h.panel.querySelectorAll('button[data-action="tl-toggle"]');
  assert.equal(rows.length, 5);
  assert.match(rows[0].textContent, /TRACE/);
  assert.match(rows[1].textContent, /CACHE/);
  assert.match(rows[2].textContent, /HTTP/);
  assert.match(rows[3].textContent, /VIEW/);
  assert.match(rows[4].textContent, /ERR/);
  assert.ok(rows[4].querySelector(".tl-pin.err"));

  // Expand tracing span
  rows[0].click();
  const d1 = h.panel.querySelector("#tl-detail-1");
  assert.match(d1.textContent, /process_checkout/);
  assert.match(d1.textContent, /tracing/);
  assert.match(d1.textContent, /app::checkout/);

  // Expand cache event -> hydrates key & TTL from cache collector
  rows[1].click();
  const d2 = h.panel.querySelector("#tl-detail-2");
  assert.match(d2.textContent, /pricing:tier:pro/);
  assert.match(d2.textContent, /MISS/);
  assert.match(d2.textContent, /TTL 60s/);

  // Expand http event -> hydrates full URL & error box from http_client collector
  rows[2].click();
  const d3 = h.panel.querySelector("#tl-detail-3");
  assert.match(d3.textContent, /https:\/\/pay\.example\.test\/charge/);
  assert.match(d3.textContent, /ERR/);
  assert.match(d3.querySelector(".http-err").textContent, /upstream gateway timeout/);

  // Expand view event -> hydrates template name & engine
  rows[3].click();
  const d4 = h.panel.querySelector("#tl-detail-4");
  assert.match(d4.textContent, /errors\/500\.html/);
  assert.match(d4.textContent, /minijinja/);

  // Expand exception event -> hydrates message, status, type, and clickable location link
  rows[4].click();
  const d5 = h.panel.querySelector("#tl-detail-5");
  assert.match(d5.textContent, /Gateway timed out after 50ms/);
  assert.match(d5.textContent, /504/);
  assert.match(d5.textContent, /PaymentTimeout/);
  assert.equal(
    d5.querySelector("a.loc-link")?.getAttribute("href"),
    "cursor://file/app/src/pay.rs:55",
  );

  // Filter timeline to HTTP only
  h.panel.querySelector('[data-action="tl-filter"][data-filter="http"]').click();
  assert.equal(h.panel.querySelectorAll('button[data-action="tl-toggle"]').length, 1);
  assert.match(h.panel.querySelector('button[data-action="tl-toggle"]').textContent, /HTTP/);
});

// ---------------------------------------------------------------------------
// 6. Toolbar pills, history filter, Copy for AI, and Export JSON
// ---------------------------------------------------------------------------

test("Toolbar renders compact pills, duration tooltip, collapsed empty tabs (+N), and actions menu (⋯)", async () => {
  const summaries = [
    makeSummary(
      "req-2",
      [
        { id: "queries", label: "Queries", badge: { count: 2, tone: "default" } },
        { id: "exceptions", label: "Exceptions", badge: { count: 0, tone: "default" } },
        { id: "cache", label: "Cache", badge: { count: 3, tone: "info" } },
        { id: "auth", label: "Auth" },
        { id: "mail", label: "Mail" },
      ],
      {
        path: "/dashboard",
        duration_ms: 55,
        query_count: 2,
        total_query_ms: 12,
        response_bytes: 12800,
        user_label: "alice@example.com",
        redirect_from: "req-1",
        redirect_from_label: "POST /login (302)",
      },
    ),
    makeSummary(
      "req-1",
      [{ id: "queries", label: "Queries", badge: { count: 0, tone: "default" } }],
      {
        method: "POST",
        path: "/login",
        status: 302,
      },
    ),
  ];

  const h = createToolbarHarness({
    summaries,
    details: {
      "req-2": {
        id: "req-2",
        collectors: [
          { id: "queries", data: { statements: [] } },
          { id: "exceptions", data: { exceptions: [] } },
        ],
      },
      "req-1": { id: "req-1", collectors: [{ id: "queries", data: { statements: [] } }] },
    },
    meta: {
      app_env: "local",
      app_debug: true,
      laravel_version: "0.4.0",
      toolbar_version: "0.3.0",
      active_requests: 1,
      memory_rss_bytes: 52428800,
      uptime_secs: 3725,
    },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const pills = h.shadow.getElementById("pills");
  assert.match(pills.textContent, /POST \/login \(302\)/);
  assert.match(pills.textContent, /55\.00ms/);

  const durationPill = pills.querySelector("[data-duration-pill]");
  assert.ok(durationPill);
  const tooltip = durationPill.getAttribute("title");
  assert.match(tooltip, /2 SQL \(12\.00ms\)/);
  assert.match(tooltip, /12\.5 KB/);
  assert.match(tooltip, /alice@example\.com/);
  assert.match(tooltip, /local/);
  assert.match(tooltip, /Laravel 0\.4\.0/);
  assert.match(tooltip, /Toolbar 0\.3\.0/);
  assert.match(tooltip, /debug: on/);
  assert.match(tooltip, /RSS: 50\.00 MB/);
  assert.match(tooltip, /up: 1h 2m/);

  // Populated optional tabs (cache with badge, auth with user_label) stay inline in #tabs;
  // empty optional tabs (exceptions, mail) collapse into #more-tabs-menu (+2)
  const tabsEl = h.shadow.getElementById("tabs");
  const moreBtn = h.shadow.getElementById("more-tabs-btn");
  const moreMenu = h.shadow.getElementById("more-tabs-menu");
  assert.ok(tabsEl.querySelector("#tab-cache"));
  assert.ok(tabsEl.querySelector("#tab-auth"));
  assert.equal(tabsEl.querySelector("#tab-exceptions"), null);
  assert.equal(tabsEl.querySelector("#tab-mail"), null);
  assert.equal(moreBtn.textContent, "+2");
  assert.equal(moreMenu.hidden, true);

  // Opening +2 shows empty tabs; clicking Exceptions promotes it into #tabs and closes menu
  moreBtn.click();
  assert.equal(moreMenu.hidden, false);
  const excItem = moreMenu.querySelector("#tab-exceptions");
  assert.ok(excItem);
  assert.equal(excItem.classList.contains("tab-empty"), true);
  excItem.click();
  await flushMicrotasks();
  assert.equal(moreMenu.hidden, true);
  assert.ok(tabsEl.querySelector("#tab-exceptions"));
  assert.equal(moreBtn.textContent, "+1");

  // Actions menu (⋯) toggles open/closed and shows Pinned pill when pinned
  const actionsBtn = h.shadow.getElementById("actions-menu-btn");
  const actionsMenu = h.shadow.getElementById("actions-menu");
  assert.equal(actionsMenu.hidden, true);
  actionsBtn.click();
  assert.equal(actionsMenu.hidden, false);
  h.shadow.getElementById("pin-btn").click();
  assert.equal(actionsMenu.hidden, true);
  assert.ok(pills.querySelector(".pill-pin"));
  assert.equal(actionsBtn.classList.contains("active"), true);

  // Clicking redirect pill switches selected request to req-1
  pills.querySelector('[data-action="select-request"][data-id="req-1"]').click();
  await flushMicrotasks();
  assert.equal(h.shadow.getElementById("req-select").value, "req-1");
});

test("History filter toggles input and filters request dropdown by method, path, status, and Inertia component", async () => {
  const summaries = [
    makeSummary("r1", [{ id: "queries", label: "Queries" }], {
      method: "GET",
      path: "/dashboard",
      status: 200,
      inertia_component: "Dashboard/Home",
    }),
    makeSummary("r2", [{ id: "queries", label: "Queries" }], {
      method: "POST",
      path: "/orders",
      query_string: "priority=high",
      status: 500,
    }),
    makeSummary("r3", [{ id: "queries", label: "Queries" }], {
      method: "DELETE",
      path: "/items/99",
      status: 404,
    }),
  ];

  const h = createToolbarHarness({
    summaries,
    details: {
      r1: { id: "r1", collectors: [{ id: "queries", data: { statements: [] } }] },
      r2: { id: "r2", collectors: [{ id: "queries", data: { statements: [] } }] },
      r3: { id: "r3", collectors: [{ id: "queries", data: { statements: [] } }] },
    },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const toggleBtn = h.shadow.getElementById("history-filter-btn");
  const filterInput = h.shadow.getElementById("history-filter-input");
  const select = h.shadow.getElementById("req-select");
  assert.equal(filterInput.hidden, true);
  assert.equal(select.querySelectorAll("option").length, 3);

  // Open filter input
  toggleBtn.click();
  assert.equal(filterInput.hidden, false);
  assert.equal(toggleBtn.getAttribute("aria-expanded"), "true");
  assert.equal(toggleBtn.getAttribute("aria-pressed"), null);
  assert.equal(h.shadow.activeElement, filterInput);

  // Filter by method + status class (excludes currently selected r1 -> prepends disabled placeholder)
  filterInput.value = "POST 5xx";
  filterInput.dispatchEvent({ type: "input" });
  let opts = select.querySelectorAll("option");
  assert.equal(opts.length, 2);
  assert.equal(opts[0].hasAttribute("disabled"), true);
  assert.equal(opts[0].hasAttribute("selected"), true);
  assert.equal(opts[0].textContent, "1 matching…");
  assert.equal(opts[1].getAttribute("value"), "r2");

  // Selecting r2 via change switches the active request to r2
  select.value = "r2";
  select.dispatchEvent({ type: "change" });
  await flushMicrotasks();
  assert.equal(select.value, "r2");
  assert.equal(h.shadow.getElementById("pin-btn").textContent, "Pinned");
  opts = select.querySelectorAll("option");
  assert.equal(opts.length, 1);
  assert.equal(opts[0].getAttribute("value"), "r2");

  // Filter by exact 3-digit status (excludes currently selected r2 -> prepends placeholder)
  filterInput.value = "404";
  filterInput.dispatchEvent({ type: "input" });
  opts = select.querySelectorAll("option");
  assert.equal(opts.length, 2);
  assert.equal(opts[0].hasAttribute("disabled"), true);
  assert.equal(opts[0].textContent, "1 matching…");
  assert.equal(opts[1].getAttribute("value"), "r3");

  // Filter by path / Inertia component (excludes currently selected r2 -> prepends placeholder)
  filterInput.value = "Dashboard/Home";
  filterInput.dispatchEvent({ type: "input" });
  opts = select.querySelectorAll("option");
  assert.equal(opts.length, 2);
  assert.equal(opts[0].hasAttribute("disabled"), true);
  assert.equal(opts[0].textContent, "1 matching…");
  assert.equal(opts[1].getAttribute("value"), "r1");

  // No match renders disabled placeholder option
  filterInput.value = "not-found-anywhere";
  filterInput.dispatchEvent({ type: "input" });
  opts = select.querySelectorAll("option");
  assert.equal(opts.length, 1);
  assert.equal(opts[0].hasAttribute("disabled"), true);
  assert.match(opts[0].textContent, /No matching requests/);

  // Closing history filter clears filter and restores all 3 options
  toggleBtn.click();
  assert.equal(filterInput.hidden, true);
  assert.equal(toggleBtn.getAttribute("aria-expanded"), "false");
  assert.equal(toggleBtn.getAttribute("aria-pressed"), null);
  assert.equal(select.querySelectorAll("option").length, 3);
});

test("Copy AI copies structured Markdown diagnostic report with status, exceptions, SQL, cache, HTTP, and messages", async () => {
  const collectors = [
    {
      id: "route",
      label: "Route",
      data: {
        uri: "/checkout",
        handler: "CheckoutController::store",
        middleware: ["web", "auth"],
      },
    },
    {
      id: "exceptions",
      label: "Exceptions",
      badge: { count: 1, tone: "danger" },
      data: {
        items: [
          {
            status: 500,
            error_type: "CheckoutError",
            message: "Inventory lock failed",
            location: "src/checkout.rs:42",
            chain: ["deadlock detected"],
          },
        ],
      },
    },
    {
      id: "queries",
      label: "Queries",
      badge: { count: 4, tone: "warning" },
      data: {
        count: 4,
        total_ms: 90,
        duplicate_count: 1,
        statements: [
          {
            sql: "SELECT * FROM items WHERE order_id = ?",
            elapsed_ms: 60,
            location: "src/checkout.rs:18",
            bindings: [{ type_name: "i64", value: "1" }],
          },
          {
            sql: "SELECT * FROM items WHERE order_id = ?",
            elapsed_ms: 10,
            location: "src/checkout.rs:18",
            bindings: [{ type_name: "i64", value: "2" }],
          },
          {
            sql: "SELECT * FROM items WHERE order_id = ?",
            elapsed_ms: 10,
            location: "src/checkout.rs:18",
            bindings: [{ type_name: "i64", value: "3" }],
          },
          {
            sql: "SELECT * FROM settings",
            elapsed_ms: 10,
            location: "src/checkout.rs:25",
            bindings: [],
          },
        ],
      },
    },
    {
      id: "cache",
      label: "Cache",
      badge: { count: 3, tone: "info" },
      data: { count: 3, hits: 2, misses: 1, writes: 0, hit_rate_pct: 66.7, total_ms: 2.5 },
    },
    {
      id: "http_client",
      label: "HTTP",
      badge: { count: 1, tone: "danger" },
      data: {
        failed_count: 1,
        total_ms: 40,
        requests: [
          {
            method: "POST",
            url: "https://pay.test/charge",
            status: 502,
            duration_ms: 40,
            error: "bad gateway",
          },
        ],
      },
    },
    {
      id: "messages",
      label: "Messages",
      badge: { count: 2, tone: "warning" },
      data: {
        items: [
          { level: "info", message: "routine info log" },
          {
            level: "warn",
            target: "app::stock",
            message: "Low stock warning",
            location: "src/stock.rs:9",
          },
        ],
      },
    },
  ];

  const summary = {
    id: "req-ai",
    timestamp_ms: 1700000000000,
    method: "POST",
    path: "/checkout",
    query_string: "step=2",
    status: 500,
    duration_ms: 145,
    response_bytes: 1536,
    user_label: "bob@example.com",
    inertia_component: "Checkout/Review",
    redirect_from_label: "GET /cart (302)",
    query_count: 4,
    total_query_ms: 90,
    collectors: collectors.map(({ id, label, badge }) => ({ id, label, badge })),
  };

  const detail = {
    ...summary,
    collectors,
  };

  const h = createToolbarHarness({
    summaries: [summary],
    details: { "req-ai": detail },
    meta: {
      app_env: "local",
      laravel_version: "0.4.0",
      toolbar_version: "0.2.0",
      slow_query_ms: 50,
    },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const copyAiBtn = h.shadow.getElementById("copy-ai-btn");
  copyAiBtn.click();
  await flushMicrotasks();

  assert.equal(copyAiBtn.textContent, "Copied");
  assert.equal(h.copied.length, 1);
  const md = h.copied[0];

  assert.match(md, /# Toolbar Request Report: POST \/checkout\?step=2/);
  assert.match(md, /## Overview/);
  assert.match(md, /\*\*Status:\*\* 500/);
  assert.match(md, /\*\*User:\*\* bob@example\.com/);
  assert.match(md, /\*\*Route:\*\* `\/checkout` -> `CheckoutController::store`/);
  assert.match(md, /## Exceptions \(1\)/);
  assert.match(md, /`CheckoutError`.*Inventory lock failed/);
  assert.match(md, /Cause chain: deadlock detected/);
  assert.match(md, /## SQL Queries \(4 statements/);
  assert.match(md, /\*\*Slow Queries \(≥50ms\):\*\* 1/);
  assert.match(md, /\*\*N\+1 Suspects:\*\*/);
  assert.match(md, /3× \(80\.00ms total\)/);
  assert.match(md, /## Cache \(3 ops, 66\.7% hit rate/);
  assert.match(md, /## Outbound HTTP \(1 calls, 1 failed/);
  assert.match(md, /`POST https:\/\/pay\.test\/charge` \[502\]/);
  assert.match(md, /## Warnings & Errors \(1\)/);
  assert.match(md, /\*\*WARN\*\* \[app::stock\]: Low stock warning/);
  assert.doesNotMatch(md, /routine info log/);

  h.runTimers();
  assert.equal(copyAiBtn.textContent, "Copy AI");
});

test("Export JSON supports both clipboard fallback and Blob download with valid serialized request profile", async () => {
  const detail = {
    id: "req/export:1",
    method: "GET",
    path: "/export",
    status: 200,
    duration_ms: 11,
    collectors: [{ id: "context", label: "Context", data: { values: { env: "test" } } }],
  };
  const summary = makeSummary(detail.id, [
    { id: "context", label: "Context", badge: { count: 1, tone: "default" } },
  ]);

  // 1) Clipboard fallback when Blob / URL.createObjectURL are absent
  const hClip = createToolbarHarness({
    summaries: [summary],
    details: { [detail.id]: detail },
    initialTab: "context",
    enableBlobDownload: false,
  });
  await flushMicrotasks();

  const clipBtn = hClip.shadow.getElementById("export-json-btn");
  clipBtn.click();
  await flushMicrotasks();

  assert.equal(clipBtn.textContent, "Copied");
  assert.equal(hClip.copied.length, 1);
  assert.deepEqual(JSON.parse(hClip.copied[0]), detail);
  hClip.runTimers();
  assert.equal(clipBtn.textContent, "JSON");

  // 2) Blob download path when Blob + URL.createObjectURL are available
  const hBlob = createToolbarHarness({
    summaries: [summary],
    details: { [detail.id]: detail },
    initialTab: "context",
    enableBlobDownload: true,
  });
  await flushMicrotasks();

  const blobBtn = hBlob.shadow.getElementById("export-json-btn");
  blobBtn.click();
  await flushMicrotasks();

  assert.equal(blobBtn.textContent, "Saved");
  assert.equal(hBlob.downloads.length, 1);
  assert.equal(hBlob.downloads[0].download, "toolbar-req_export_1.json");
  assert.equal(hBlob.createdBlobs.length, 1);
  assert.equal(hBlob.createdBlobs[0].blob.type, "application/json");
  assert.deepEqual(JSON.parse(hBlob.createdBlobs[0].blob.textContent), detail);

  hBlob.runTimers();
  assert.equal(blobBtn.textContent, "JSON");
  assert.deepEqual(hBlob.revokedUrls, [hBlob.createdBlobs[0].url]);
});

// ---------------------------------------------------------------------------
// 7. Wave 1 frontend & security regression tests
// ---------------------------------------------------------------------------

test("formatSqlPretty preserves newlines after -- and MySQL # comments and does not treat # as a comment on Postgres", async () => {
  const detail = {
    id: "req-sql-cmt",
    method: "GET",
    path: "/sql-cmt",
    status: 200,
    duration_ms: 12,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 3,
          total_ms: 6,
          statements: [
            {
              sql: "SELECT 1 -- keep newline\nFROM users WHERE id = 1",
              elapsed_ms: 2,
              connection: "default",
              driver: "sqlite",
            },
            {
              sql: "SELECT 2 # mysql comment\nFROM accounts WHERE active = 1",
              elapsed_ms: 2,
              connection: "mysql",
              driver: "mysql",
            },
            {
              sql: "SELECT 5 # 3 FROM t WHERE id = 1",
              elapsed_ms: 2,
              connection: "pg",
              driver: "postgres",
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-sql-cmt", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "default" } },
      ]),
    ],
    details: { "req-sql-cmt": detail },
    initialTab: "queries",
    initialStorage: { laravel_rs_toolbar_sql_pretty: "true" },
  });
  await flushMicrotasks();

  const codes = h.panel.querySelectorAll(".q-row .q-sql");
  assert.equal(codes.length, 3);

  // 1) -- comment preserves newline so FROM users is NOT swallowed into the comment
  assert.match(codes[0].textContent, /-- keep newline\nFROM users/);
  const cmt0 = codes[0].querySelector(".sql-cmt");
  assert.ok(cmt0);
  assert.equal(cmt0.textContent, "-- keep newline");

  // 2) MySQL # comment preserves newline and highlights as .sql-cmt
  assert.match(codes[1].textContent, /# mysql comment\nFROM accounts/);
  const cmt1 = codes[1].querySelector(".sql-cmt");
  assert.ok(cmt1);
  assert.equal(cmt1.textContent, "# mysql comment");

  // 3) Postgres # is bitwise XOR operator, NOT a line comment
  assert.equal(codes[2].querySelector(".sql-cmt"), null);
  assert.match(codes[2].textContent, /SELECT 5 # 3\nFROM t\nWHERE id = 1/);
});

test("interpolateSql handles MySQL/MariaDB escaping, Postgres JSONB & dollar-quotes, nested comments, boundaries, debug escapes, and grouped N+1 Copy SQL+", async () => {
  const tenBindings = Array.from({ length: 10 }, (_, idx) => ({
    type_name: "i64",
    value: String((idx + 1) * 10),
  }));

  const detail = {
    id: "req-interp",
    method: "POST",
    path: "/interp",
    status: 200,
    duration_ms: 25,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 10,
          total_ms: 15,
          statements: [
            // 0: MySQL backslash/quote/NUL/CR/LF escaping blocks \' breakout SQL injection
            {
              sql: "SELECT * FROM users WHERE name = ?",
              elapsed_ms: 1,
              connection: "mysql",
              driver: "mysql",
              bindings: [{ type_name: "String", value: '"foo\\\\\' OR 1=1--\\0\\r\\n"' }],
            },
            // 1: MariaDB shares MySQL escaping rules
            {
              sql: "SELECT * FROM users WHERE bio = ?",
              elapsed_ms: 1,
              connection: "mariadb",
              driver: "mariadb",
              bindings: [{ type_name: "String", value: '"a\\\\\'b"' }],
            },
            // 2: Postgres JSONB ?, ?|, ?& + $1 non-collision
            {
              sql: "SELECT data ? 'a', data ?| ARRAY['x'], data ?& ARRAY['y'] FROM t WHERE id = $1",
              elapsed_ms: 1,
              connection: "pg",
              driver: "postgres",
              bindings: [{ type_name: "i64", value: "42" }],
            },
            // 3: $10 vs $1 + foo$1 boundary + out-of-range $99
            {
              sql: "SELECT foo$1, $10, $1, $99 FROM t",
              elapsed_ms: 1,
              connection: "pg",
              driver: "postgres",
              bindings: tenBindings,
            },
            // 4: Extra ? beyond bindings length stays untouched
            {
              sql: "SELECT ?, ?, ?",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "7" }],
            },
            // 5: Postgres E'it\'s ?', $tag$ ? $1 $tag$, nested /* /* ? $1 */ */ untouched
            {
              sql: "SELECT E'it\\'s ? $1', $tag$ ? $1 $tag$, /* outer /* ? $1 */ still comment */ $1 FROM t",
              elapsed_ms: 1,
              connection: "pg",
              driver: "postgres",
              bindings: [{ type_name: "i64", value: "99" }],
            },
            // 6: Scientific notation f64 + Rust \x41 and \u{1f600} debug string escapes
            {
              sql: "SELECT ?, ?",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [
                { type_name: "f64", value: "1.5e-4" },
                { type_name: "String", value: '"\\x41 \\u{1f600}"' },
              ],
            },
            // 7..9: Grouped N+1 card (3 runs with varying bindings)
            {
              sql: "SELECT * FROM posts WHERE author_id = ?",
              elapsed_ms: 2,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/posts.rs:14",
              bindings: [{ type_name: "i64", value: "101" }],
            },
            {
              sql: "SELECT * FROM posts WHERE author_id = ?",
              elapsed_ms: 2,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/posts.rs:14",
              bindings: [{ type_name: "i64", value: "102" }],
            },
            {
              sql: "SELECT * FROM posts WHERE author_id = ?",
              elapsed_ms: 2,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/posts.rs:14",
              bindings: [{ type_name: "i64", value: "103" }],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-interp", [
        { id: "queries", label: "Queries", badge: { count: 10, tone: "warning" } },
      ]),
    ],
    details: { "req-interp": detail },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const clickCopyRunnable = async (idx) => {
    const btn = h.panel.querySelector(`[data-copy-runnable-idx="${idx}"]`);
    assert.ok(btn, `Expected Copy SQL+ button for query index ${idx}`);
    btn.click();
    await flushMicrotasks();
    return h.copied[h.copied.length - 1];
  };

  // 0: MySQL escaping
  assert.equal(
    await clickCopyRunnable(0),
    "SELECT * FROM users WHERE name = 'foo\\\\'' OR 1=1--\\0\\r\\n'",
  );

  // 1: MariaDB escaping
  assert.equal(await clickCopyRunnable(1), "SELECT * FROM users WHERE bio = 'a\\\\''b'");

  // 2: Postgres JSONB ?, ?|, ?& untouched while $1 is replaced
  assert.equal(
    await clickCopyRunnable(2),
    "SELECT data ? 'a', data ?| ARRAY['x'], data ?& ARRAY['y'] FROM t WHERE id = 42",
  );

  // 3: $10 vs $1, foo$1 boundary, and out-of-range $99
  assert.equal(await clickCopyRunnable(3), "SELECT foo$1, 100, 10, $99 FROM t");

  // 4: Extra ? left intact
  assert.equal(await clickCopyRunnable(4), "SELECT 7, ?, ?");

  // 5: Postgres E'...', $tag$...$tag$, and nested /* /* ... */ */ comments untouched
  assert.equal(
    await clickCopyRunnable(5),
    "SELECT E'it\\'s ? $1', $tag$ ? $1 $tag$, /* outer /* ? $1 */ still comment */ 99 FROM t",
  );

  // 6: Scientific notation & Rust \x41 / \u{1f600} escapes
  assert.equal(await clickCopyRunnable(6), "SELECT 1.5e-4, 'A 😀'");

  // 7: Copy SQL+ inside grouped N+1 card copies interpolated first run
  const groupCard = h.panel.querySelector(".q-group");
  assert.ok(groupCard, "Expected grouped N+1 card");
  const groupCopyRunnable = groupCard.querySelector('[data-copy-runnable-idx="7"]');
  assert.ok(groupCopyRunnable, "Expected Copy SQL+ button inside grouped N+1 card footer");
  groupCopyRunnable.click();
  await flushMicrotasks();
  assert.equal(h.copied[h.copied.length - 1], "SELECT * FROM posts WHERE author_id = 101");
});

test("isExplainableSelect rejects commented CTE DELETE and accepts dollar-quoted CTE SELECT", async () => {
  const detail = {
    id: "req-cte",
    method: "GET",
    path: "/cte",
    status: 200,
    duration_ms: 8,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 2,
          statements: [
            {
              sql: "WITH a AS (SELECT 1) /* SELECT */ DELETE FROM b",
              elapsed_ms: 2,
              connection: "pg",
              driver: "postgres",
            },
            {
              sql: "WITH a AS (SELECT $$ ) DELETE $$) SELECT * FROM a",
              elapsed_ms: 2,
              connection: "pg",
              driver: "postgres",
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-cte", [
        { id: "queries", label: "Queries", badge: { count: 2, tone: "default" } },
      ]),
    ],
    details: { "req-cte": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
  });
  await flushMicrotasks();

  assert.equal(h.panel.querySelector('[data-action="explain-query"][data-q-idx="0"]'), null);
  assert.ok(h.panel.querySelector('[data-action="explain-query"][data-q-idx="1"]'));
});

test("runExplain deduplicates double-clicks, ignores close-explain zombies, handles network errors, object cells, and empty states", async () => {
  const explainDeferreds = [];
  let explainCallCount = 0;

  const detail = {
    id: "req-exp-edge",
    method: "GET",
    path: "/exp-edge",
    status: 200,
    duration_ms: 15,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 5,
          statements: [
            { sql: "SELECT 0", elapsed_ms: 1, connection: "pg", driver: "postgres" },
            { sql: "SELECT 1", elapsed_ms: 1, connection: "pg", driver: "postgres" },
            { sql: "SELECT 2", elapsed_ms: 1, connection: "pg", driver: "postgres" },
            { sql: "SELECT 3", elapsed_ms: 1, connection: "pg", driver: "postgres" },
            { sql: "SELECT 4", elapsed_ms: 1, connection: "pg", driver: "postgres" },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-exp-edge", [
        { id: "queries", label: "Queries", badge: { count: 5, tone: "default" } },
      ]),
    ],
    details: { "req-exp-edge": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
    explainHandler(_url, init) {
      explainCallCount += 1;
      const { query_index } = JSON.parse(init.body);
      if (query_index === 0) {
        const d = createDeferred();
        explainDeferreds.push(d);
        return d.promise;
      }
      if (query_index === 1) {
        const d = createDeferred();
        explainDeferreds.push(d);
        return d.promise;
      }
      if (query_index === 2) {
        return Promise.reject(new Error("ECONNRESET"));
      }
      if (query_index === 3) {
        return Promise.resolve({
          ok: true,
          status: 200,
          async json() {
            return {
              driver: "postgres",
              columns: ["plan", "rows"],
              rows: [],
              warnings: [],
            };
          },
        });
      }
      return Promise.resolve({
        ok: true,
        status: 200,
        async json() {
          return {
            driver: "postgres",
            columns: [],
            rows: [],
            warnings: [],
          };
        },
      });
    },
  });
  await flushMicrotasks();

  // 1) Rapid double-click deduplication + object cell JSON formatting + No full scan warnings
  const btn0 = h.panel.querySelector('[data-action="explain-query"][data-q-idx="0"]');
  btn0.click();
  btn0.click();
  assert.equal(
    explainCallCount,
    1,
    "Rapid double-click must only trigger 1 POST /_toolbar/explain",
  );
  assert.match(
    h.panel.querySelector('.q-row[data-q-idx="0"] .explain-box').textContent,
    /Running EXPLAIN/,
  );

  explainDeferreds[0].resolve({
    ok: true,
    status: 200,
    async json() {
      return {
        driver: "postgres",
        columns: ["plan", "meta"],
        rows: [[{ node: "Index Scan", cost: 0.42 }, null]],
        warnings: [],
      };
    },
  });
  await flushMicrotasks();

  const row0Box = h.panel.querySelector('.q-row[data-q-idx="0"] .explain-box');
  assert.ok(row0Box);
  assert.match(row0Box.textContent, /No full scan warnings/);
  assert.match(row0Box.textContent, /\{"node":"Index Scan","cost":0\.42\}/);
  assert.doesNotMatch(row0Box.textContent, /\[object Object\]/);
  assert.match(row0Box.textContent, /NULL/);

  // 2) close-explain during in-flight fetch must prevent zombie resurrection
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="1"]').click();
  const closeBtn1 = h.panel.querySelector('.q-row[data-q-idx="1"] [data-action="close-explain"]');
  assert.ok(closeBtn1);
  closeBtn1.click();
  assert.equal(h.panel.querySelector('.q-row[data-q-idx="1"] .explain-box'), null);

  explainDeferreds[1].resolve({
    ok: true,
    status: 200,
    async json() {
      return {
        driver: "postgres",
        columns: ["plan"],
        rows: [["Seq Scan"]],
        warnings: ["Full scan"],
      };
    },
  });
  await flushMicrotasks();
  assert.equal(
    h.panel.querySelector('.q-row[data-q-idx="1"] .explain-box'),
    null,
    "Resolving an in-flight EXPLAIN after close-explain must not resurrect the drawer",
  );

  // 3) Network error renders error box
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="2"]').click();
  await flushMicrotasks();
  const row2Err = h.panel.querySelector('.q-row[data-q-idx="2"] .explain-err');
  assert.ok(row2Err);
  assert.match(row2Err.textContent, /Network error while running EXPLAIN\./);

  // 4) Empty rows renders (no rows) + No full scan warnings
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="3"]').click();
  await flushMicrotasks();
  const row3Box = h.panel.querySelector('.q-row[data-q-idx="3"] .explain-box');
  assert.match(row3Box.textContent, /\(no rows\)/);
  assert.match(row3Box.textContent, /No full scan warnings/);

  // 5) Empty columns renders EXPLAIN returned no columns. + No full scan warnings
  h.panel.querySelector('[data-action="explain-query"][data-q-idx="4"]').click();
  await flushMicrotasks();
  const row4Box = h.panel.querySelector('.q-row[data-q-idx="4"] .explain-box');
  assert.match(row4Box.textContent, /EXPLAIN returned no columns\./);
  assert.match(row4Box.textContent, /No full scan warnings/);
});

test("Protocol-relative data-endpoint falls back to /_toolbar and data-style-nonce applies to <style> fallback", async () => {
  const h = createToolbarHarness({
    endpoint: "//evil.com",
    styleNonce: "nonce-csp-789",
    disableAdoptedStyleSheets: true,
    summaries: [
      makeSummary("req-sec", [
        { id: "queries", label: "Queries", badge: { count: 0, tone: "default" } },
      ]),
    ],
    details: {
      "req-sec": { id: "req-sec", collectors: [{ id: "queries", data: { statements: [] } }] },
    },
    initialTab: "queries",
  });
  await flushMicrotasks();

  // L-2: Never fetches //evil.com; falls back to /_toolbar
  assert.ok(h.fetchCalls.length > 0);
  for (const call of h.fetchCalls) {
    assert.ok(
      call.url.startsWith("/_toolbar/"),
      `Expected safe /_toolbar endpoint, got ${call.url}`,
    );
  }

  // L-3: Fallback <style> elements carry the data-style-nonce attribute
  const styles = h.shadow.querySelectorAll("style");
  assert.equal(styles.length, 2);
  for (const styleEl of styles) {
    assert.equal(styleEl.getAttribute("nonce"), "nonce-csp-789");
  }
});

test("loadAllRoutes handles error + retry-routes recovery, .route-current matches HTTP method, and clear resets allRoutes", async () => {
  let routeFetches = 0;
  const routeDetail = {
    id: "req-route-err",
    method: "POST",
    path: "/users",
    status: 201,
    duration_ms: 10,
    collectors: [
      {
        id: "route",
        label: "Route",
        data: {
          method: "POST",
          path: "/users",
          status: 201,
          uri: "/users",
          handler: "UsersController::handle",
          middleware: ["web"],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-route-err", [{ id: "route", label: "Route" }], {
        method: "POST",
        path: "/users",
        status: 201,
      }),
    ],
    details: { "req-route-err": routeDetail },
    initialTab: "route",
    routesHandler() {
      routeFetches += 1;
      if (routeFetches === 1) {
        return Promise.resolve({
          ok: false,
          status: 500,
          async json() {
            return {};
          },
        });
      }
      return Promise.resolve({
        ok: true,
        status: 200,
        async json() {
          return {
            routes: [
              {
                methods: ["GET"],
                uri: "/users",
                handler: "UsersController::handle",
                middleware: ["web"],
              },
              {
                methods: ["POST"],
                uri: "/users",
                handler: "UsersController::handle",
                middleware: ["web"],
              },
            ],
          };
        },
      });
    },
    extraFetchHandler(url) {
      if (url === "/ping") {
        return Promise.resolve({
          ok: true,
          status: 200,
          headers: new Headers({ "x-toolbar-id": "req-route-err" }),
          async json() {
            return {};
          },
        });
      }
      return Promise.resolve({ ok: false, status: 404, headers: new Headers() });
    },
  });
  await flushMicrotasks();

  // First click fails with HTTP 500 and displays Retry button
  h.panel.querySelector('[data-action="toggle-all-routes"]').click();
  await flushMicrotasks();
  assert.equal(routeFetches, 1);
  assert.match(h.panel.querySelector("#routes-list").textContent, /HTTP 500/);

  const retryBtn = h.panel.querySelector('[data-action="retry-routes"]');
  assert.ok(retryBtn);
  retryBtn.click();
  await flushMicrotasks();
  assert.equal(routeFetches, 2);

  // Only POST /users gets .route-current (GET /users with same URI + handler does not)
  const currentRows = h.panel.querySelectorAll("#routes-list tr.route-current");
  assert.equal(currentRows.length, 1);
  assert.match(currentRows[0].textContent, /POST/);
  assert.doesNotMatch(currentRows[0].textContent, /\bGET\b/);

  // Clear resets both allRoutes and showAllRoutes so Routes browser does not wedge on
  // "Loading registered routes…" and re-opening triggers a fresh GET /_toolbar/routes
  h.shadow.querySelector('[data-action="clear"]').click();
  await flushMicrotasks();
  await h.sandbox.fetch("/ping");
  await flushMicrotasks();

  const toggleAfterClear = h.panel.querySelector('[data-action="toggle-all-routes"]');
  assert.ok(toggleAfterClear);
  assert.equal(toggleAfterClear.getAttribute("aria-pressed"), "false");
  assert.equal(h.panel.querySelector("#routes-list"), null);
  assert.doesNotMatch(h.panel.textContent, /Loading registered routes…/);

  // Single click opens the Routes browser again and reloads routes
  toggleAfterClear.click();
  await flushMicrotasks();
  assert.equal(routeFetches, 3, "clear must reset state.allRoutes so routes reload on next open");
  assert.ok(h.panel.querySelector("#routes-list"));
});

test("copy-ai and export-json join in-flight loadDetail, flash Failed on detail.__error or clipboard errors, and use dynamic backtick fences", async () => {
  // 1) Joining in-flight loadDetail without duplicate fetches + dynamic backtick fencing
  const detailDeferred = createDeferred();
  let detailFetchCount = 0;

  const backtickDetail = {
    id: "req-bt",
    method: "POST",
    path: "/bt",
    status: 500,
    duration_ms: 19,
    collectors: [
      {
        id: "route",
        label: "Route",
        data: { uri: "/`bt`", handler: "Ctrl::``run``" },
      },
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 1,
          total_ms: 4,
          statements: [
            {
              sql: "SELECT `id`, ``col`` FROM `users`",
              elapsed_ms: 4,
              connection: "mysql",
              driver: "mysql",
            },
          ],
        },
      },
    ],
  };

  const hJoin = createToolbarHarness({
    summaries: [
      makeSummary("req-bt", [
        { id: "queries", label: "Queries", badge: { count: 1, tone: "default" } },
      ]),
    ],
    initialTab: "queries",
    detailHandler() {
      detailFetchCount += 1;
      return detailDeferred.promise;
    },
  });
  await flushMicrotasks();
  assert.equal(detailFetchCount, 1);

  const copyAiBtn = hJoin.shadow.getElementById("copy-ai-btn");
  const exportBtn = hJoin.shadow.getElementById("export-json-btn");
  copyAiBtn.click();
  exportBtn.click();
  assert.equal(detailFetchCount, 1, "copy-ai and export-json must join in-flight loadDetail");

  detailDeferred.resolve({
    ok: true,
    status: 200,
    async json() {
      return backtickDetail;
    },
  });
  await flushMicrotasks();

  assert.equal(detailFetchCount, 1);
  assert.equal(copyAiBtn.textContent, "Copied");
  assert.equal(exportBtn.textContent, "Copied");
  assert.equal(hJoin.copied.length, 2);

  // Verify dynamic backtick fencing (triple backticks + space padding when ending with `)
  const md = hJoin.copied[0];
  assert.match(md, /``` SELECT `id`, ``col`` FROM `users` ```/);
  assert.match(md, /``` Ctrl::``run`` ```/);
  assert.match(md, /`` \/`bt` ``/);

  // 2) Clipboard failure flashes "Failed" on both copy-ai and export-json
  hJoin.setClipboardFail(true);
  copyAiBtn.click();
  exportBtn.click();
  await flushMicrotasks();
  assert.equal(copyAiBtn.textContent, "Failed");
  assert.equal(exportBtn.textContent, "Failed");
  hJoin.runTimers();
  assert.equal(copyAiBtn.textContent, "Copy AI");
  assert.equal(exportBtn.textContent, "JSON");

  // 3) detail.__error flashes "Failed" on both copy-ai and export-json
  const hErr = createToolbarHarness({
    summaries: [
      makeSummary("req-missing", [
        { id: "queries", label: "Queries", badge: { count: 1, tone: "default" } },
      ]),
    ],
    details: {},
    initialTab: "queries",
  });
  await flushMicrotasks();

  const errCopyAi = hErr.shadow.getElementById("copy-ai-btn");
  const errExport = hErr.shadow.getElementById("export-json-btn");
  errCopyAi.click();
  errExport.click();
  await flushMicrotasks();

  assert.equal(errCopyAi.textContent, "Failed");
  assert.equal(errExport.textContent, "Failed");
  assert.equal(hErr.copied.length, 0);
  hErr.runTimers();
  assert.equal(errCopyAi.textContent, "Copy AI");
  assert.equal(errExport.textContent, "JSON");
});

test("tl-jump-query into a grouped N+1 card syncs state.expandedGroups so first click collapses it", async () => {
  const detail = {
    id: "req-jump-n1",
    method: "GET",
    path: "/posts",
    status: 200,
    duration_ms: 40,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 3,
          total_ms: 15,
          statements: [
            {
              sql: "SELECT * FROM comments WHERE post_id = ?",
              elapsed_ms: 5,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "1" }],
            },
            {
              sql: "SELECT * FROM comments WHERE post_id = ?",
              elapsed_ms: 5,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "2" }],
            },
            {
              sql: "SELECT * FROM comments WHERE post_id = ?",
              elapsed_ms: 5,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "3" }],
            },
          ],
        },
      },
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 40,
          app_ms: 25,
          sql_ms: 15,
          sql_wall_ms: 15,
          events: [
            {
              kind: "query",
              order: 1,
              depth: 0,
              query_index: 1,
              op: "SELECT",
              label: "SELECT comments",
              sql: "SELECT * FROM comments WHERE post_id = ?",
              start_ms: 10,
              duration_ms: 5,
              end_ms: 15,
              connection: "sqlite",
              driver: "sqlite",
              bindings_count: 1,
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-jump-n1", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "warning" } },
        { id: "timeline", label: "Timeline", badge: { count: 1, tone: "info" } },
      ]),
    ],
    details: { "req-jump-n1": detail },
    initialTab: "timeline",
  });
  await flushMicrotasks();

  // Expand timeline event and click "View in Queries" for query index 1 inside the N+1 group
  h.panel.querySelector('[data-action="tl-toggle"]').click();
  const jumpBtn = h.panel.querySelector('[data-action="tl-jump-query"][data-q-idx="1"]');
  assert.ok(jumpBtn);
  jumpBtn.click();

  const groupCard = h.panel.querySelector(".q-group");
  const groupHead = groupCard?.querySelector('[data-action="toggle-group"]');
  const runsEl = groupCard?.querySelector(".q-runs");
  const targetRun = groupCard?.querySelector('.q-run[data-q-idx="1"]');

  assert.ok(groupCard && groupHead && runsEl && targetRun);
  assert.equal(groupCard.classList.contains("open"), true);
  assert.equal(groupHead.getAttribute("aria-expanded"), "true");
  assert.equal(runsEl.hasAttribute("inert"), false);
  assert.equal(targetRun.classList.contains("q-highlight"), true);
  assert.ok(targetRun.scrollCalls >= 1);

  // First click on group header MUST collapse it immediately (state.expandedGroups was synced)
  groupHead.click();
  assert.equal(groupCard.classList.contains("open"), false);
  assert.equal(groupHead.getAttribute("aria-expanded"), "false");
  assert.equal(runsEl.hasAttribute("inert"), true);
});

test("Failed DELETE /_toolbar/requests flashes Failed on Clear and does not abort in-flight detail fetches", async () => {
  const detailDeferred = createDeferred();
  let clearAttempt = 0;

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-keep", [
        { id: "queries", label: "Queries", badge: { count: 1, tone: "default" } },
      ]),
    ],
    initialTab: "queries",
    detailHandler() {
      return detailDeferred.promise;
    },
    clearHandler() {
      clearAttempt += 1;
      if (clearAttempt === 1) {
        return Promise.resolve({ ok: false, status: 500 });
      }
      return Promise.reject(new Error("offline"));
    },
  });
  await flushMicrotasks();

  const clearBtn = h.shadow.querySelector('[data-action="clear"]');
  clearBtn.click();
  await flushMicrotasks();

  assert.equal(clearBtn.textContent, "Failed");
  assert.equal(h.shadow.getElementById("req-select").value, "req-keep");

  // Resolving in-flight detail still commits because clearSeq was NOT incremented
  detailDeferred.resolve({
    ok: true,
    status: 200,
    async json() {
      return {
        id: "req-keep",
        collectors: [
          {
            id: "queries",
            label: "Queries",
            data: {
              count: 1,
              statements: [
                { sql: "SELECT 42", elapsed_ms: 1, connection: "sqlite", driver: "sqlite" },
              ],
            },
          },
        ],
      };
    },
  });
  await flushMicrotasks();
  assert.match(h.panel.textContent, /SELECT 42/);

  h.runTimers();
  assert.equal(clearBtn.textContent, "Clear");

  // Network throw during DELETE also flashes Failed without clearing state
  clearBtn.click();
  await flushMicrotasks();
  assert.equal(clearBtn.textContent, "Failed");
  assert.match(h.panel.textContent, /SELECT 42/);
  assert.ok(
    h.consoleErrors.length >= 1,
    "Expected failed Clear network error to be captured by console.error",
  );
});

test("slowThresholdMs honors data.slow_threshold_ms (including 0) over meta.slow_query_ms", async () => {
  // 1) Positive data.slow_threshold_ms overrides higher meta.slow_query_ms
  const h10 = createToolbarHarness({
    summaries: [
      makeSummary("req-st10", [
        { id: "queries", label: "Queries", badge: { count: 2, tone: "warning" } },
      ]),
    ],
    details: {
      "req-st10": {
        id: "req-st10",
        collectors: [
          {
            id: "queries",
            label: "Queries",
            data: {
              count: 2,
              slow_threshold_ms: 10,
              statements: [
                { sql: "SELECT 1", elapsed_ms: 5, connection: "sqlite", driver: "sqlite" },
                { sql: "SELECT 2", elapsed_ms: 15, connection: "sqlite", driver: "sqlite" },
              ],
            },
          },
        ],
      },
    },
    meta: { slow_query_ms: 100 },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const slowBtn10 = h10.panel.querySelector('[data-action="toggle-slow"]');
  assert.ok(slowBtn10);
  assert.match(slowBtn10.textContent, /1 slow \(≥10ms\)/);

  // 2) data.slow_threshold_ms === 0 is honored (not treated as falsy)
  const h0 = createToolbarHarness({
    summaries: [
      makeSummary("req-st0", [
        { id: "queries", label: "Queries", badge: { count: 2, tone: "warning" } },
      ]),
    ],
    details: {
      "req-st0": {
        id: "req-st0",
        collectors: [
          {
            id: "queries",
            label: "Queries",
            data: {
              count: 2,
              slow_threshold_ms: 0,
              statements: [
                { sql: "SELECT 0", elapsed_ms: 0, connection: "sqlite", driver: "sqlite" },
                { sql: "SELECT 1", elapsed_ms: 0.2, connection: "sqlite", driver: "sqlite" },
              ],
            },
          },
        ],
      },
    },
    meta: { slow_query_ms: 100 },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const slowBtn0 = h0.panel.querySelector('[data-action="toggle-slow"]');
  assert.ok(slowBtn0);
  assert.match(slowBtn0.textContent, /2 slow \(≥0ms\)/);
  assert.equal(h0.panel.querySelectorAll(".q-row.q-slow").length, 2);
});

test("Evicted redirect_from renders disabled buttons and never corrupts selectedId", async () => {
  const detail = {
    id: "req-after",
    method: "GET",
    path: "/dashboard",
    status: 200,
    duration_ms: 14,
    collectors: [
      {
        id: "request",
        label: "Request",
        data: {
          redirect_from: "req-evicted",
          redirect_from_label: "POST /login (302)",
          request_headers: { host: ["localhost"] },
          response_headers: { "content-type": ["text/html"] },
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-after", [{ id: "request", label: "Request" }], {
        path: "/dashboard",
        redirect_from: "req-evicted",
        redirect_from_label: "POST /login (302)",
      }),
    ],
    details: { "req-after": detail },
    initialTab: "request",
  });
  await flushMicrotasks();

  const pillBtn = h.shadow.getElementById("pills").querySelector("button.pill-btn");
  assert.ok(pillBtn);
  assert.equal(pillBtn.hasAttribute("disabled"), true);
  assert.equal(pillBtn.getAttribute("data-action"), null);

  const bannerBtn = h.panel.querySelector(".redirect-banner button");
  assert.ok(bannerBtn);
  assert.equal(bannerBtn.hasAttribute("disabled"), true);
  assert.equal(bannerBtn.getAttribute("data-action"), null);

  // Clicking disabled buttons or dispatching a select-request for an evicted id leaves selectedId intact
  pillBtn.click();
  bannerBtn.click();
  const fakeBtn = h.shadow.ownerDocument.createElement("button");
  fakeBtn.setAttribute("data-action", "select-request");
  fakeBtn.setAttribute("data-id", "req-evicted");
  h.panel.appendChild(fakeBtn);
  fakeBtn.click();
  await flushMicrotasks();

  assert.equal(h.shadow.getElementById("req-select").value, "req-after");
  assert.match(h.panel.querySelector(".redirect-banner").textContent, /POST \/login \(302\)/);
});

test("Attribute-breakout XSS payloads are neutralized across request, route, messages, and other collectors", async () => {
  const attrXss = '" onclick="alert(1)" onmouseover="evil()';

  const collectorFixtures = [
    [
      "request",
      {
        redirect_from: attrXss,
        redirect_from_label: attrXss,
        redirect_to: attrXss,
        response_bytes: 512,
        response_content_type: attrXss,
        query_params: [[attrXss, attrXss]],
        input: { [attrXss]: attrXss },
        response_preview: attrXss,
        request_headers: { [attrXss]: [attrXss] },
        response_headers: { [attrXss]: [attrXss] },
      },
    ],
    [
      "route",
      {
        method: attrXss,
        path: attrXss,
        query_string: attrXss,
        status: 200,
        uri: attrXss,
        domain: attrXss,
        handler: attrXss,
        middleware: [attrXss],
        params: [[attrXss, attrXss]],
        inertia_component: attrXss,
        is_inertia: true,
      },
    ],
    [
      "messages",
      {
        items: [
          {
            level: "warn",
            target: attrXss,
            message: attrXss,
            location: `${attrXss}:12`,
            fields: { [attrXss]: attrXss },
          },
        ],
      },
    ],
    [
      "queries",
      {
        count: 1,
        statements: [
          {
            sql: `SELECT '${attrXss}'`,
            elapsed_ms: 2,
            connection: attrXss,
            driver: attrXss,
            location: `${attrXss}:10`,
            bindings: [{ type_name: attrXss, value: attrXss }],
          },
        ],
      },
    ],
    [
      "exceptions",
      {
        items: [
          {
            status: 500,
            error_type: attrXss,
            message: attrXss,
            location: `${attrXss}:1`,
            chain: [attrXss],
          },
        ],
      },
    ],
  ];

  for (const [id, data] of collectorFixtures) {
    const detail = {
      id: `req-attr-${id}`,
      method: "GET",
      path: `/${attrXss}`,
      status: 200,
      duration_ms: 5,
      collectors: [{ id, label: id, data }],
    };
    const h = createToolbarHarness({
      summaries: [
        makeSummary(detail.id, [{ id, label: id, badge: { count: 1, tone: "default" } }], {
          path: `/${attrXss}`,
          user_label: attrXss,
          inertia_component: attrXss,
          redirect_from: attrXss,
          redirect_from_label: attrXss,
        }),
      ],
      details: { [detail.id]: detail },
      routes: [
        {
          methods: [attrXss],
          uri: attrXss,
          domain: attrXss,
          handler: attrXss,
          middleware: [attrXss],
        },
      ],
      meta: { app_env: attrXss, editor: "cursor", editor_base_path: "/app" },
      initialTab: id,
    });
    await flushMicrotasks();

    if (id === "route") {
      h.panel.querySelector('[data-action="toggle-all-routes"]')?.click();
      await flushMicrotasks();
    }

    assertNoUnescapedXss(h.panel);
    assert.equal(
      h.shadow.querySelectorAll("[onclick], [onmouseover]").length,
      0,
      `Collector "${id}" must not allow attribute-breakout event handlers`,
    );
  }
});

// ---------------------------------------------------------------------------
// 11. Round 2 frontend & security regression tests
// ---------------------------------------------------------------------------

test("formatSqlPretty handles dot-qualified columns, bare CR after -- comments, and FULL/NATURAL LEFT JOIN", async () => {
  const detail = {
    id: "req-pretty-r2",
    method: "GET",
    path: "/pretty-r2",
    status: 200,
    duration_ms: 10,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 3,
          total_ms: 3,
          statements: [
            {
              sql: "SELECT messages.from, items.set FROM messages",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
            },
            {
              sql: "SELECT 1 -- bare cr comment\rFROM users",
              elapsed_ms: 1,
              connection: "postgres",
              driver: "postgres",
            },
            {
              sql: "SELECT * FROM a FULL JOIN b ON a.id = b.id NATURAL LEFT JOIN c",
              elapsed_ms: 1,
              connection: "postgres",
              driver: "postgres",
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-pretty-r2", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "default" } },
      ]),
    ],
    details: { "req-pretty-r2": detail },
    initialTab: "queries",
    initialStorage: { laravel_rs_toolbar_sql_pretty: "true" },
  });
  await flushMicrotasks();

  const sqlBlocks = h.panel.querySelectorAll(".q-sql").map((el) => el.textContent);
  assert.equal(sqlBlocks.length, 3);

  // Dot-qualified `.from` and `.set` must stay on SELECT line; top-level FROM starts new line
  assert.equal(sqlBlocks[0], "SELECT messages.from, items.set\nFROM messages");

  // Bare \r after -- comment converts to \n so FROM users is not commented out
  assert.equal(sqlBlocks[1], "SELECT 1 -- bare cr comment\nFROM users");

  // FULL JOIN and NATURAL LEFT JOIN both break onto indented lines
  assert.equal(
    sqlBlocks[2],
    "SELECT *\nFROM a\n  FULL JOIN b ON a.id = b.id\n  NATURAL LEFT JOIN c",
  );
});

test("interpolateSql & readSqlToken handle SQLite brackets, Postgres non-ASCII dollar tags, negative bindings, MySQL \\x1a/--1, and non-nested block comments", async () => {
  const detail = {
    id: "req-interp-r2",
    method: "GET",
    path: "/interp-r2",
    status: 200,
    duration_ms: 12,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 8,
          total_ms: 8,
          statements: [
            // 0: SQLite bracket identifier [col?name] must never interpolate ? inside brackets
            {
              sql: "SELECT [col?name], ? FROM items",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "42" }],
            },
            // 1: Postgres non-ASCII dollar-quote tag $é$...$é$
            {
              sql: "SELECT $é$ $1 $é$, $1 FROM items",
              elapsed_ms: 1,
              connection: "pg",
              driver: "postgres",
              bindings: [{ type_name: "i64", value: "7" }],
            },
            // 2: Negative numeric binding after '-' inserts space to avoid forming '--' comment
            {
              sql: "SELECT price-? FROM items",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "-5" }],
            },
            // 3: MySQL Ctrl-Z (\x1a) escapes to \Z
            {
              sql: "SELECT ?",
              elapsed_ms: 1,
              connection: "mysql",
              driver: "mysql",
              bindings: [{ type_name: "String", value: '"a\\x1ab"' }],
            },
            // 4: MySQL --1 is double unary minus (NOT a line comment), so trailing ? is interpolated
            {
              sql: "SELECT --1, ? FROM t",
              elapsed_ms: 1,
              connection: "mysql",
              driver: "mysql",
              bindings: [{ type_name: "i64", value: "5" }],
            },
            // 5: MySQL -- followed by space IS a line comment, so ? inside it is skipped
            {
              sql: "SELECT 1 -- ?\n, ? FROM t",
              elapsed_ms: 1,
              connection: "mysql",
              driver: "mysql",
              bindings: [{ type_name: "i64", value: "5" }],
            },
            // 6: SQLite block comments do NOT nest: /* /* */ closes at the first */
            {
              sql: "SELECT /* /* */ ? FROM t_sqlite",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
              bindings: [{ type_name: "i64", value: "9" }],
            },
            // 7: MySQL block comments do NOT nest: /* /* */ closes at the first */
            {
              sql: "SELECT /* /* */ ? FROM t_mysql",
              elapsed_ms: 1,
              connection: "mysql",
              driver: "mysql",
              bindings: [{ type_name: "i64", value: "9" }],
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-interp-r2", [
        { id: "queries", label: "Queries", badge: { count: 8, tone: "default" } },
      ]),
    ],
    details: { "req-interp-r2": detail },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const copyRunnable = async (idx) => {
    const btn = h.panel.querySelector(`[data-copy-runnable-idx="${idx}"]`);
    assert.ok(btn, `Expected Copy SQL+ button for index ${idx}`);
    btn.click();
    await flushMicrotasks();
    return h.copied[h.copied.length - 1];
  };

  assert.equal(await copyRunnable(0), "SELECT [col?name], 42 FROM items");
  assert.equal(await copyRunnable(1), "SELECT $é$ $1 $é$, 7 FROM items");
  assert.equal(await copyRunnable(2), "SELECT price- -5 FROM items");
  assert.equal(await copyRunnable(3), "SELECT 'a\\Zb'");
  assert.equal(await copyRunnable(4), "SELECT --1, 5 FROM t");
  assert.equal(await copyRunnable(5), "SELECT 1 -- ?\n, 5 FROM t");
  assert.equal(await copyRunnable(6), "SELECT /* /* */ 9 FROM t_sqlite");
  assert.equal(await copyRunnable(7), "SELECT /* /* */ 9 FROM t_mysql");
});

test("isExplainableSelect accepts parenthesized CTE SELECT and rejects FOR UPDATE, multi-statement, and truncated SQL", async () => {
  const detail = {
    id: "req-explain-r2",
    method: "GET",
    path: "/explain-r2",
    status: 200,
    duration_ms: 10,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 4,
          total_ms: 4,
          statements: [
            {
              sql: "WITH cte AS (SELECT 1) (SELECT * FROM cte)",
              elapsed_ms: 1,
              connection: "pg",
              driver: "postgres",
            },
            {
              sql: "SELECT * FROM users FOR UPDATE",
              elapsed_ms: 1,
              connection: "pg",
              driver: "postgres",
            },
            {
              sql: "SELECT 1; SELECT 2",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
            },
            {
              sql: "SELECT 1… [truncated]",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
            },
          ],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-explain-r2", [
        { id: "queries", label: "Queries", badge: { count: 4, tone: "default" } },
      ]),
    ],
    details: { "req-explain-r2": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
  });
  await flushMicrotasks();

  assert.ok(
    h.panel.querySelector('[data-action="explain-query"][data-q-idx="0"]'),
    "WITH cte AS (SELECT 1) (SELECT * FROM cte) must be explainable",
  );
  assert.equal(
    h.panel.querySelector('[data-action="explain-query"][data-q-idx="1"]'),
    null,
    "SELECT ... FOR UPDATE must not be explainable",
  );
  assert.equal(
    h.panel.querySelector('[data-action="explain-query"][data-q-idx="2"]'),
    null,
    "Multi-statement SQL must not be explainable",
  );
  assert.equal(
    h.panel.querySelector('[data-action="explain-query"][data-q-idx="3"]'),
    null,
    "Truncated SQL must not be explainable",
  );
});

test("isWarnExplainRow highlights ALL only on MySQL type column (not non-type columns or Postgres/SQLite)", async () => {
  const explainResponses = [
    // 0: MySQL — row 0 has type=ALL (warn), row 1 has type=ref and extra=ALL (no warn)
    {
      driver: "mysql",
      columns: ["id", "table", "type", "extra"],
      rows: [
        [1, "users", "ALL", "Using where"],
        [2, "posts", "ref", "ALL"],
      ],
      warnings: [],
    },
    // 1: Postgres — contains "ALL" without Seq Scan (no warn)
    {
      driver: "postgres",
      columns: ["QUERY PLAN"],
      rows: [["Index Scan using ALL on users"]],
      warnings: [],
    },
    // 2: SQLite — detail contains "ALL" without SCAN (no warn)
    {
      driver: "sqlite",
      columns: ["id", "parent", "notused", "detail"],
      rows: [[1, 0, 0, "SEARCH users USING INDEX ALL (id=?)"]],
      warnings: [],
    },
  ];

  const detail = {
    id: "req-warn-r2",
    method: "GET",
    path: "/warn-r2",
    status: 200,
    duration_ms: 10,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 3,
          total_ms: 3,
          statements: [
            {
              sql: "SELECT * FROM users_mysql",
              elapsed_ms: 1,
              connection: "mysql",
              driver: "mysql",
            },
            {
              sql: "SELECT * FROM users_pg",
              elapsed_ms: 1,
              connection: "pg",
              driver: "postgres",
            },
            {
              sql: "SELECT * FROM users_sqlite",
              elapsed_ms: 1,
              connection: "sqlite",
              driver: "sqlite",
            },
          ],
        },
      },
    ],
  };

  let callIdx = 0;
  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-warn-r2", [
        { id: "queries", label: "Queries", badge: { count: 3, tone: "default" } },
      ]),
    ],
    details: { "req-warn-r2": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
    explainHandler() {
      const payload = explainResponses[callIdx++];
      return Promise.resolve({
        ok: true,
        status: 200,
        async json() {
          return payload;
        },
      });
    },
  });
  await flushMicrotasks();

  for (let i = 0; i < 3; i += 1) {
    h.panel.querySelector(`[data-action="explain-query"][data-q-idx="${i}"]`).click();
    await flushMicrotasks();
  }

  // MySQL: only row 0 (type=ALL) warns; row 1 (type=ref, extra=ALL) does not
  const mysqlRows = h.panel.querySelectorAll('.q-row[data-q-idx="0"] .explain-box tbody tr');
  assert.equal(mysqlRows.length, 2);
  assert.equal(mysqlRows[0].classList.contains("explain-row-warn"), true);
  assert.equal(mysqlRows[1].classList.contains("explain-row-warn"), false);

  // Postgres: "ALL" without Seq Scan does not warn
  const pgRows = h.panel.querySelectorAll('.q-row[data-q-idx="1"] .explain-box tbody tr');
  assert.equal(pgRows.length, 1);
  assert.equal(pgRows[0].classList.contains("explain-row-warn"), false);

  // SQLite: "ALL" without SCAN does not warn
  const sqliteRows = h.panel.querySelectorAll('.q-row[data-q-idx="2"] .explain-box tbody tr');
  assert.equal(sqliteRows.length, 1);
  assert.equal(sqliteRows[0].classList.contains("explain-row-warn"), false);
});

test("Security L-2/L-3/L-4/M-4: backslash endpoint fallback, data-style-nonce cleanup, Copy AI Markdown escaping, and custom editor template hardening", async () => {
  const detail = {
    id: "req-sec-r2",
    method: "GET",
    path: "/items",
    status: 500,
    duration_ms: 14,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: {
          count: 1,
          total_ms: 2,
          statements: [
            {
              sql: "SELECT 1",
              elapsed_ms: 2,
              connection: "sqlite",
              driver: "sqlite",
              location: "src/app.rs:42",
            },
          ],
        },
      },
      {
        id: "exceptions",
        label: "Exceptions",
        data: {
          items: [
            {
              status: 500,
              error_type: "RuntimeError",
              message: "Track ![x](https://evil.test) and [click](https://evil.test)",
              location: "src/app.rs:42",
            },
          ],
        },
      },
    ],
  };

  // L-2 + L-3 + M-4: backslash endpoint, nonce removed from <script>, vscode://{file} rejected
  const h = createToolbarHarness({
    endpoint: "/\\evil.com",
    styleNonce: "nonce-r2-secret",
    disableAdoptedStyleSheets: true,
    summaries: [
      makeSummary(
        "req-sec-r2",
        [
          { id: "queries", label: "Queries", badge: { count: 1, tone: "default" } },
          { id: "exceptions", label: "Exceptions", badge: { count: 1, tone: "danger" } },
        ],
        { user_label: "![avatar](https://evil.test)" },
      ),
    ],
    details: { "req-sec-r2": detail },
    meta: { editor: "vscode://{file}", editor_base_path: "/workspace/app" },
    initialTab: "queries",
  });
  await flushMicrotasks();

  // L-2: /\\evil.com falls back to /_toolbar
  assert.ok(h.fetchCalls.length > 0);
  for (const call of h.fetchCalls) {
    assert.ok(call.url.startsWith("/_toolbar/"), `Expected /_toolbar fallback, got ${call.url}`);
  }

  // L-3: data-style-nonce is removed from <script> after boot while <style> receives nonce
  assert.equal(h.scriptEl.getAttribute("data-style-nonce"), null);
  const styleEls = h.shadow.querySelectorAll("style");
  assert.equal(styleEls.length, 2);
  for (const styleEl of styleEls) {
    assert.equal(styleEl.getAttribute("nonce"), "nonce-r2-secret");
  }

  // M-4: vscode://{file} lacks safe /file/ or open? path prefix and is rejected (no <a> link)
  assert.equal(h.panel.querySelector("a.loc-link"), null);
  assert.equal(h.panel.querySelector("a"), null);
  assert.match(h.panel.textContent, /src\/app\.rs:42/);

  // L-4: Copy AI escapes Markdown image/link brackets in inline text
  h.shadow.querySelector('[data-action="copy-ai"]').click();
  await flushMicrotasks();
  assert.equal(h.copied.length, 1);
  const md = h.copied[0];
  assert.match(md, /!\\\[x\\\]\(https:\/\/evil\.test\)/);
  assert.match(md, /\\\[click\\\]\(https:\/\/evil\.test\)/);
  assert.match(md, /!\\\[avatar\\\]\(https:\/\/evil\.test\)/);
  assert.doesNotMatch(md, /!\[x\]\(https:\/\/evil\.test\)/);
  assert.doesNotMatch(md, /!\[avatar\]\(https:\/\/evil\.test\)/);
});

test("Timeline truncation badge sums all 8 truncation counters including cache, HTTP, views, and exceptions", async () => {
  const detailAll8 = {
    id: "req-trunc-8",
    method: "GET",
    path: "/trunc-8",
    status: 200,
    duration_ms: 50,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 50,
          app_ms: 50,
          sql_ms: 0,
          sql_wall_ms: 0,
          truncated_count: 1,
          truncated_queries: 2,
          truncated_messages: 3,
          truncated_tracing_spans: 4,
          truncated_cache_events: 5,
          truncated_http_calls: 6,
          truncated_views: 7,
          truncated_exceptions: 8,
          events: [
            {
              kind: "span",
              order: 1,
              depth: 0,
              span_index: 0,
              source: "measure",
              label: "work",
              start_ms: 0,
              duration_ms: 10,
              end_ms: 10,
            },
          ],
        },
      },
    ],
  };

  const hAll8 = createToolbarHarness({
    summaries: [makeSummary("req-trunc-8", [{ id: "timeline", label: "Timeline" }])],
    details: { "req-trunc-8": detailAll8 },
    initialTab: "timeline",
  });
  await flushMicrotasks();
  assert.match(hAll8.panel.textContent, /\b36 truncated\b/);

  // Only the 4 newer counters non-zero
  const detailNew4 = {
    id: "req-trunc-4",
    method: "GET",
    path: "/trunc-4",
    status: 200,
    duration_ms: 50,
    collectors: [
      {
        id: "timeline",
        label: "Timeline",
        data: {
          total_ms: 50,
          app_ms: 50,
          sql_ms: 0,
          sql_wall_ms: 0,
          truncated_cache_events: 2,
          truncated_http_calls: 3,
          truncated_views: 1,
          truncated_exceptions: 4,
          events: [
            {
              kind: "span",
              order: 1,
              depth: 0,
              span_index: 0,
              source: "measure",
              label: "work",
              start_ms: 0,
              duration_ms: 10,
              end_ms: 10,
            },
          ],
        },
      },
    ],
  };

  const hNew4 = createToolbarHarness({
    summaries: [makeSummary("req-trunc-4", [{ id: "timeline", label: "Timeline" }])],
    details: { "req-trunc-4": detailNew4 },
    initialTab: "timeline",
  });
  await flushMicrotasks();
  assert.match(hNew4.panel.textContent, /\b10 truncated\b/);
});

test("Views tab prefers server-computed inertia.payload_bytes over re-stringified redacted JSON", async () => {
  const detail = {
    id: "req-inertia-bytes",
    method: "GET",
    path: "/dashboard",
    status: 200,
    duration_ms: 15,
    collectors: [
      {
        id: "views",
        label: "Views",
        data: {
          count: 1,
          inertia_component: "Dashboard/Index",
          inertia: {
            component: "Dashboard/Index",
            payload_bytes: 20480,
            props: { secret: "[redacted]" },
          },
          renders: [],
        },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-inertia-bytes", [{ id: "views", label: "Views" }])],
    details: { "req-inertia-bytes": detail },
    initialTab: "views",
  });
  await flushMicrotasks();

  assert.match(h.panel.textContent, /20\.0\s*KB/);
});

test("isExplainableSelect stays in sync with Rust EXPLAIN guard for forbidden keywords, REPLACE, executable comments, and unclosed/ambiguous quotes", async () => {
  const statements = [
    // Allowed: REPLACE() used as a SQL function call
    {
      sql: "SELECT REPLACE(name, 'a', 'b') FROM users",
      driver: "sqlite",
      elapsed_ms: 1,
      bindings: [],
    },
    // Rejected: forbidden keywords synced with Rust
    { sql: "SELECT 1 FROM users WHERE x = set", driver: "sqlite", elapsed_ms: 1, bindings: [] },
    { sql: "CALL my_proc()", driver: "mysql", elapsed_ms: 1, bindings: [] },
    { sql: "EXPLAIN SELECT 1", driver: "sqlite", elapsed_ms: 1, bindings: [] },
    {
      sql: "WITH cte AS (SELECT 1) REPLACE INTO users VALUES (1)",
      driver: "mysql",
      elapsed_ms: 1,
      bindings: [],
    },
    // Rejected: MySQL/MariaDB conditional executable comments
    {
      sql: "SELECT /*!50000 1 */ FROM users",
      driver: "mysql",
      elapsed_ms: 1,
      bindings: [],
    },
    {
      sql: "SELECT /*M!100001 1 */ FROM users",
      driver: "mysql",
      elapsed_ms: 1,
      bindings: [],
    },
    {
      sql: "SELECT /*m!100001 1 */ FROM users",
      driver: "mysql",
      elapsed_ms: 1,
      bindings: [],
    },
    // Rejected: unclosed string and unclosed block comment
    { sql: "SELECT 'unterminated FROM users", driver: "sqlite", elapsed_ms: 1, bindings: [] },
    { sql: "SELECT /* unterminated", driver: "sqlite", elapsed_ms: 1, bindings: [] },
    // Rejected: ambiguous backslash-escaped single quote in MySQL and unknown/generic driver
    {
      sql: "SELECT * FROM users WHERE name = 'O\\'Brien'",
      driver: "mysql",
      elapsed_ms: 1,
      bindings: [],
    },
    {
      sql: "SELECT 'a\\' OR 1=1 -- ' FROM users",
      driver: "",
      elapsed_ms: 1,
      bindings: [],
    },
  ];

  const detail = {
    id: "req-explain-sync",
    method: "GET",
    path: "/explain-sync",
    status: 200,
    duration_ms: 10,
    collectors: [
      {
        id: "queries",
        label: "Queries",
        data: { count: statements.length, statements },
      },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-explain-sync", [{ id: "queries", label: "Queries" }])],
    details: { "req-explain-sync": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const explainButtons = h.panel.querySelectorAll('[data-action="explain-query"]');
  assert.equal(
    explainButtons.length,
    1,
    "Only the safe SELECT REPLACE(...) statement should get an Explain button",
  );
  assert.equal(explainButtons[0].getAttribute("data-q-idx"), "0");
});

test("refresh replaces stale request history when server responds with reset: true", async () => {
  let phase = 0;
  const oldSummary = makeSummary("r1-1", [{ id: "queries", label: "Queries" }], { path: "/old" });
  const newSummary = makeSummary("r2-1", [{ id: "queries", label: "Queries" }], { path: "/new" });
  const details = {
    "r1-1": {
      id: "r1-1",
      method: "GET",
      path: "/old",
      status: 200,
      duration_ms: 5,
      collectors: [],
    },
    "r2-1": {
      id: "r2-1",
      method: "GET",
      path: "/new",
      status: 200,
      duration_ms: 5,
      collectors: [],
    },
  };

  const h = createToolbarHarness({
    summaries: [oldSummary],
    details,
    requestsHandler: async (url) => {
      if (phase === 0) {
        return {
          ok: true,
          status: 200,
          async json() {
            return { requests: [oldSummary] };
          },
        };
      }
      if (phase === 1) {
        assert.match(url, /\?after=r1-1$/);
        // Simulate cross-tab clear: server returns empty list + reset: true
        return {
          ok: true,
          status: 200,
          async json() {
            return { requests: [], reset: true };
          },
        };
      }
      // Simulate new server session after restart
      return {
        ok: true,
        status: 200,
        async json() {
          return { requests: [newSummary], reset: true };
        },
      };
    },
  });
  await flushMicrotasks();

  const select = h.shadow.getElementById("req-select");
  assert.equal(select.querySelectorAll("option").length, 1);
  assert.equal(select.querySelectorAll("option")[0].value, "r1-1");

  // Trigger a poll refresh after cross-tab clear
  phase = 1;
  h.sandbox.dispatchEvent({ type: "pageshow", persisted: true });
  await flushMicrotasks();
  assert.equal(
    select.hidden,
    true,
    "Request dropdown should hide when server returns reset: true with empty list",
  );
  assert.match(h.panel.textContent, /No requests captured yet/);

  // Trigger a poll refresh after server restart
  phase = 2;
  h.sandbox.dispatchEvent({ type: "pageshow", persisted: true });
  await flushMicrotasks();
  const options = select.querySelectorAll("option");
  assert.equal(select.hidden, false);
  assert.equal(options.length, 1);
  assert.equal(options[0].value, "r2-1");
});

test("more-tabs and actions menus close visually when clicking in-place panel actions", async () => {
  const statements = [
    {
      sql: "SELECT * FROM users WHERE id = ?",
      driver: "sqlite",
      elapsed_ms: 1.2,
      bindings: [{ type_name: "i64", value: "1" }],
    },
    {
      sql: "SELECT * FROM users WHERE id = ?",
      driver: "sqlite",
      elapsed_ms: 1.1,
      bindings: [{ type_name: "i64", value: "1" }],
    },
  ];
  const detail = {
    id: "req-menu-sync",
    method: "GET",
    path: "/menu-sync",
    status: 200,
    duration_ms: 8,
    collectors: [
      { id: "queries", label: "Queries", badge: 2, data: { count: 2, statements } },
      { id: "cache", label: "Cache", badge: 0, data: {} },
    ],
  };

  const h = createToolbarHarness({
    summaries: [
      makeSummary("req-menu-sync", [
        { id: "queries", label: "Queries", badge: 2 },
        { id: "cache", label: "Cache", badge: 0 },
      ]),
    ],
    details: { "req-menu-sync": detail },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const actionsBtn = h.shadow.getElementById("actions-menu-btn");
  const actionsMenu = h.shadow.getElementById("actions-menu");
  const moreBtn = h.shadow.getElementById("more-tabs-btn");
  const moreMenu = h.shadow.getElementById("more-tabs-menu");

  // 1) Open actions menu, then click an in-place panel action (toggle-sql-pretty)
  actionsBtn.click();
  assert.equal(actionsMenu.hidden, false);
  assert.equal(actionsBtn.getAttribute("aria-expanded"), "true");

  const prettyBtn = h.panel.querySelector('[data-action="toggle-sql-pretty"]');
  prettyBtn.click();
  assert.equal(
    actionsMenu.hidden,
    true,
    "Actions menu must hide when clicking an in-place panel action",
  );
  assert.equal(actionsBtn.getAttribute("aria-expanded"), "false");

  // Clicking the trigger once should re-open it (proving state and DOM are in sync)
  actionsBtn.click();
  assert.equal(actionsMenu.hidden, false);
  assert.equal(actionsBtn.getAttribute("aria-expanded"), "true");

  // 2) Open more-tabs menu, then click toggle-group (which toggles in-place without render())
  moreBtn.click();
  assert.equal(moreMenu.hidden, false);
  assert.equal(moreBtn.getAttribute("aria-expanded"), "true");
  assert.equal(actionsMenu.hidden, true);

  const groupBtn = h.panel.querySelector('[data-action="toggle-group"]');
  groupBtn.click();
  assert.equal(moreMenu.hidden, true, "More-tabs menu must hide when clicking toggle-group");
  assert.equal(moreBtn.getAttribute("aria-expanded"), "false");
});

test("SQLite/MySQL dialect rules do not parse Postgres $$ or ?|/?& operators", async () => {
  const statements = [
    {
      sql: "SELECT ?|?",
      driver: "sqlite",
      elapsed_ms: 1,
      bindings: [
        { type_name: "i64", value: "1" },
        { type_name: "i64", value: "2" },
      ],
    },
    {
      sql: "SELECT ?&?",
      driver: "mysql",
      elapsed_ms: 1,
      bindings: [
        { type_name: "i64", value: "3" },
        { type_name: "i64", value: "4" },
      ],
    },
    {
      sql: "SELECT $$x$$ FROM users",
      driver: "sqlite",
      elapsed_ms: 1,
      bindings: [],
    },
    {
      sql: "SELECT $$ FROM users",
      driver: "sqlite",
      elapsed_ms: 1,
      bindings: [],
    },
  ];
  const detail = {
    id: "req-dialect-rules",
    method: "GET",
    path: "/dialect",
    status: 200,
    duration_ms: 5,
    collectors: [
      { id: "queries", label: "Queries", data: { count: statements.length, statements } },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-dialect-rules", [{ id: "queries", label: "Queries" }])],
    details: { "req-dialect-rules": detail },
    meta: { explain_enabled: true },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const copyRunnable = async (idx) => {
    const btn = h.panel.querySelector(`[data-copy-runnable-idx="${idx}"]`);
    assert.ok(btn, `missing copy-runnable button for idx ${idx}`);
    btn.click();
    await flushMicrotasks();
    return h.copied.at(-1);
  };

  assert.equal(await copyRunnable(0), "SELECT 1|2");
  assert.equal(await copyRunnable(1), "SELECT 3&4");

  // SQLite $$x$$ must NOT be highlighted as a Postgres dollar-quoted string
  const sqlBlocks = h.panel.querySelectorAll(".q-sql");
  const sqliteDollarStrings = sqlBlocks[2].querySelectorAll(".sql-str");
  assert.equal(
    sqliteDollarStrings.length,
    0,
    "SQLite must not highlight $$...$$ as a string literal",
  );

  // And isExplainableSelect must accept unclosed $$ on SQLite (matching Rust),
  // whereas Postgres dollar-quote parsing would treat it as an unclosed string literal.
  const explainBtn3 = h.panel.querySelector('[data-action="explain-query"][data-q-idx="3"]');
  assert.ok(explainBtn3, "SQLite query containing a single $$ should still be explainable");
});

test("unquoteRustDebugString preserves backslashes on unrecognized, malformed, or surrogate escapes", async () => {
  const statements = [
    {
      sql: "SELECT ?, ?, ?, ?",
      driver: "sqlite",
      elapsed_ms: 1,
      bindings: [
        { type_name: "String", value: '"bad \\xZZ \\u{nothex} \\q"' },
        { type_name: "String", value: '"\\u{d800}"' },
        { type_name: "String", value: '"\\u{110000}"' },
        { type_name: "String", value: '"\\u"' },
      ],
    },
    {
      sql: "SELECT ?",
      driver: "mysql",
      elapsed_ms: 1,
      bindings: [{ type_name: "String", value: '"bad \\q"' }],
    },
  ];
  const detail = {
    id: "req-unquote-escapes",
    method: "GET",
    path: "/unquote",
    status: 200,
    duration_ms: 4,
    collectors: [
      { id: "queries", label: "Queries", data: { count: statements.length, statements } },
    ],
  };

  const h = createToolbarHarness({
    summaries: [makeSummary("req-unquote-escapes", [{ id: "queries", label: "Queries" }])],
    details: { "req-unquote-escapes": detail },
    initialTab: "queries",
  });
  await flushMicrotasks();

  const btn0 = h.panel.querySelector('[data-copy-runnable-idx="0"]');
  assert.ok(btn0);
  btn0.click();
  await flushMicrotasks();

  assert.equal(
    h.copied.at(-1),
    "SELECT 'bad \\xZZ \\u{nothex} \\q', '\\u{d800}', '\\u{110000}', '\\u'",
  );

  const btn1 = h.panel.querySelector('[data-copy-runnable-idx="1"]');
  assert.ok(btn1);
  btn1.click();
  await flushMicrotasks();

  assert.equal(h.copied.at(-1), "SELECT 'bad \\\\q'");
});
