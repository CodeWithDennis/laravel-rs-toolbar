(() => {
  if (window.self !== window.top) return;

  if (window.__LARAVEL_RS_TOOLBAR_INIT__) {
    const prevHost = window.__LARAVEL_RS_TOOLBAR_HOST__;
    if (prevHost && !prevHost.isConnected) {
      document.documentElement.appendChild(prevHost);
    }
    return;
  }

  function isSameOriginUrl(url) {
    const raw =
      typeof URL !== "undefined" && url instanceof URL
        ? url.href
        : typeof url === "string"
          ? url.trim()
          : "";
    if (!raw) return false;
    if (typeof URL === "undefined" || !window.location?.href) {
      return raw.startsWith("/") && !raw.startsWith("//");
    }
    try {
      const parsed = new URL(raw, window.location.href);
      return parsed.origin === window.location.origin;
    } catch {
      return false;
    }
  }

  const scriptEl =
    document.currentScript || document.querySelector("script[data-laravel-rs-toolbar]");
  const rawEndpoint = (scriptEl?.getAttribute("data-endpoint") || "/_toolbar").replace(/\/+$/, "");
  const endpoint =
    /^\/[A-Za-z0-9._/-]*$/.test(rawEndpoint) &&
    !rawEndpoint.startsWith("//") &&
    !rawEndpoint.includes("/..") &&
    isSameOriginUrl(rawEndpoint)
      ? rawEndpoint
      : "/_toolbar";
  const scriptNonce = scriptEl?.nonce || scriptEl?.getAttribute("nonce") || "";
  const styleNonce = scriptEl?.getAttribute("data-style-nonce") || scriptNonce;
  scriptEl?.removeAttribute("data-style-nonce");
  const textEncoder = typeof TextEncoder !== "undefined" ? new TextEncoder() : null;

  // ── Constants & Storage Keys ──

  const STORAGE = {
    open: "laravel_rs_toolbar_open",
    minimized: "laravel_rs_toolbar_minimized",
    tab: "laravel_rs_toolbar_tab",
    height: "laravel_rs_toolbar_height",
    sqlPretty: "laravel_rs_toolbar_sql_pretty",
  };

  const DEFAULT_PANEL_HEIGHT = 280;
  const MIN_PANEL_HEIGHT = 160;
  const DEFAULT_MAX_PANEL_HEIGHT = 600;
  const MIN_VIEWPORT_MAX_HEIGHT = 120;
  const MAX_PANEL_HEIGHT_RATIO = 0.65;
  const RESIZER_KEY_STEP_PX = 24;
  const COPY_FEEDBACK_MS = 1200;
  const HIGHLIGHT_FLASH_MS = 1600;
  const OBJECT_URL_REVOKE_MS = 1000;

  const MAX_RENDERED_QUERIES = 500;
  const MAX_RENDERED_MESSAGES = 500;
  const MAX_RENDERED_TIMELINE_EVENTS = 500;
  const MAX_RENDERED_ROUTES = 300;
  const MAX_RENDERED_CACHE = 300;
  const MAX_RENDERED_HTTP = 300;
  const MAX_HIGHLIGHT_SQL_LEN = 20_000;
  const MAX_CLIENT_SUMMARIES = 200;
  const SLOW_QUERY_MS = 50;
  const N_PLUS_ONE_THRESHOLD = 3;
  // Sparkline bars per group; longer groups are bucketed so the bars still cover every run.
  const SPARK_BARS = 12;
  const TIMELINE_COALESCE_THRESHOLD = 120;
  const MAX_TIMELINE_MSG_TICKS = 120;
  const MAX_TIMELINE_EXC_TICKS = 60;
  const MAX_TIMELINE_DEPTH = 4;
  const DOMINANT_QUERY_SHARE = 0.35;
  const AI_REPORT_MAX_SLOWEST_QUERIES = 5;
  const AI_REPORT_MAX_HTTP_CALLS = 10;
  const AI_REPORT_MAX_MESSAGES = 15;
  const AI_REPORT_MAX_SPANS = 5;
  const AI_REPORT_MAX_JSON_CHARS = 1500;
  const AI_REPORT_MAX_EXPLAIN_ROWS = 30;
  const AI_REPORT_MAX_REDIRECT_CHAIN = 5;
  const AI_REPORT_MAX_TIMELINE_EVENTS = 10;
  const OPTIONAL_TABS = new Set([
    "exceptions",
    "views",
    "cache",
    "http_client",
    "session",
    "auth",
    "mail",
    "context",
  ]);

  const storage = {
    get(key) {
      try {
        return localStorage.getItem(key);
      } catch {
        return null;
      }
    },
    set(key, val) {
      try {
        localStorage.setItem(key, val);
      } catch {}
    },
  };

  const state = {
    open: storage.get(STORAGE.open) === "true",
    minimized: storage.get(STORAGE.minimized) === "true",
    tab: storage.get(STORAGE.tab) || "queries",
    height: clampHeight(Number(storage.get(STORAGE.height)) || DEFAULT_PANEL_HEIGHT),
    sqlPretty: storage.get(STORAGE.sqlPretty) === "true",
    meta: null,
    summaries: [],
    details: new Map(),
    inFlightDetails: new Map(),
    explains: new Map(),
    allRoutes: null,
    showAllRoutes: false,
    routesFilter: "",
    selectedId: null,
    pinned: false,
    dark: null,
    queryFilter: "",
    messageFilter: "",
    cacheFilter: "",
    historyFilter: "",
    historyFilterOpen: false,
    moreTabsOpen: false,
    actionsMenuOpen: false,
    duplicatesOnly: false,
    nPlusOneOnly: false,
    slowOnly: false,
    expandedGroups: new Set(),
    ensureQueryIdx: null,
    timelineFilter: "all",
    timelineSort: "order",
    timelineExpandedKey: null,
    clearSeq: 0,
    listError: null,
    lastTabsHtml: "",
    lastMoreTabsHtml: "",
    lastPillsHtml: "",
    lastDurationTooltip: "",
    lastSelectHtml: "",
    lastPanelKey: "",
    lastPanelDetailId: null,
  };

  const origFetch = window.fetch.bind(window);
  const xhrUrls = new WeakMap();
  const copyTimers = new WeakMap();

  // ── Formatting & Value Utilities ──

  function heightBounds() {
    const max = Math.max(
      MIN_VIEWPORT_MAX_HEIGHT,
      Math.floor(window.innerHeight * MAX_PANEL_HEIGHT_RATIO),
    );
    const min = Math.min(MIN_PANEL_HEIGHT, max);
    return { min, max };
  }

  function clampHeight(px) {
    const { min, max } = heightBounds();
    return Math.max(min, Math.min(max, px));
  }

  function isDark() {
    const root = document.documentElement;
    const theme = root.getAttribute("data-theme");
    if (theme === "dark") return true;
    if (theme === "light") return false;
    if (root.classList.contains("dark")) return true;
    if (root.classList.contains("light")) return false;
    return window.matchMedia?.("(prefers-color-scheme: dark)").matches ?? false;
  }

  function esc(value) {
    return String(value ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  const elapsed = (q) => {
    const ms = Number(q?.elapsed_ms);
    return Number.isFinite(ms) && ms > 0 ? ms : 0;
  };

  function formatMs(ms) {
    if (typeof ms !== "number" || !Number.isFinite(ms) || ms <= 0) return "0ms";
    return ms * 1000 < 999.5 ? `${Math.round(ms * 1000)}µs` : `${ms.toFixed(2)}ms`;
  }

  function statusTone(status) {
    if (status >= 500) return "err";
    if (status >= 400) return "warn";
    if (status >= 300) return "info";
    return "ok";
  }

  function badgeToneClass(tone) {
    if (tone === "danger") return "err";
    if (tone === "warning") return "warn";
    if (tone === "info") return "info";
    return "";
  }

  function messageTone(level) {
    if (level === "error") return "err";
    if (level === "warn") return "warn";
    if (level === "info") return "info";
    return "";
  }

  function cacheOpTone(op) {
    const lower = String(op || "").toLowerCase();
    if (lower === "hit") return "ok";
    if (lower === "miss") return "warn";
    if (lower === "write") return "info";
    return "muted";
  }

  function selectedSummary() {
    if (!state.summaries.length) return null;
    return state.summaries.find((r) => r.id === state.selectedId) || state.summaries[0];
  }

  function selectedDetail() {
    const summary = selectedSummary();
    return summary ? state.details.get(summary.id) || null : null;
  }

  function formatTime(tsMs) {
    if (typeof tsMs !== "number" || !Number.isFinite(tsMs)) return "";
    const d = new Date(tsMs);
    return d.toTimeString().slice(0, 8);
  }

  function parseNonNegativeMs(val) {
    if (val === null || val === undefined || val === "") return null;
    const num = Number(val);
    return Number.isFinite(num) && num >= 0 ? num : null;
  }

  function slowThresholdMs(data) {
    return (
      parseNonNegativeMs(data?.slow_threshold_ms) ??
      parseNonNegativeMs(state.meta?.slow_query_ms) ??
      SLOW_QUERY_MS
    );
  }

  function formatBytes(bytes) {
    const n = Number(bytes);
    if (!Number.isFinite(n) || n <= 0) return "0 B";
    if (n < 1024) return `${Math.round(n)} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    return `${(n / (1024 * 1024)).toFixed(2)} MB`;
  }

  function formatUptime(secs) {
    const s = Math.max(0, Math.floor(Number(secs) || 0));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const rem = s % 60;
    if (h > 0) return `${h}h ${m}m`;
    if (m > 0) return `${m}m ${rem}s`;
    return `${rem}s`;
  }

  function isEmptyValue(val) {
    if (val === null || val === undefined) return true;
    if (typeof val === "string") return val.length === 0;
    if (Array.isArray(val)) return val.length === 0;
    if (typeof val === "object") return Object.keys(val).length === 0;
    return false;
  }

  function objectEntries(obj) {
    return obj && typeof obj === "object" && !Array.isArray(obj) ? Object.entries(obj) : [];
  }

  function queryParamEntries(raw) {
    if (Array.isArray(raw)) {
      return raw
        .filter((item) => Array.isArray(item) && item.length >= 2)
        .map(([k, v]) => [String(k ?? ""), v]);
    }
    return objectEntries(raw);
  }

  function clampPct(value) {
    if (!Number.isFinite(value)) return 0;
    return Math.max(0, Math.min(100, value));
  }

  function shortLocation(loc) {
    if (!loc) return "";
    const normalized = String(loc).replace(/\\/g, "/");
    const idx = normalized.lastIndexOf("/");
    return idx >= 0 ? normalized.slice(idx + 1) : normalized;
  }

  function truncateStr(value, max) {
    const text = String(value ?? "");
    return text.length > max ? `${text.slice(0, Math.max(1, max - 1))}…` : text;
  }

  function estimateUtf8Bytes(str) {
    return textEncoder ? textEncoder.encode(str).length : str.length;
  }

  // ── IDE Source Links ──

  const SAFE_EDITOR_SCHEMES = [
    "cursor://",
    "vscode://",
    "vscode-insiders://",
    "zed://",
    "rustrover://",
    "phpstorm://",
    "idea://",
    "subl://",
    "windsurf://",
    "jetbrains://",
  ];

  const EDITOR_TEMPLATES = {
    cursor: "cursor://file/{file}:{line}",
    vscode: "vscode://file/{file}:{line}",
    "vscode-insiders": "vscode-insiders://file/{file}:{line}",
    zed: "zed://file/{file}:{line}",
    rustrover: "rustrover://open?file={file}&line={line}",
    phpstorm: "phpstorm://open?file={file}&line={line}",
    idea: "idea://open?file={file}&line={line}",
    sublime: "subl://open?url=file://{file}&line={line}",
    windsurf: "windsurf://file/{file}:{line}",
  };

  function encodeEditorPath(path) {
    return path
      .split("/")
      .map((seg, i) => (i === 0 && /^[a-zA-Z]:$/.test(seg) ? seg : encodeURIComponent(seg)))
      .join("/");
  }

  function hasControlChars(str) {
    for (let i = 0; i < str.length; i += 1) {
      const code = str.charCodeAt(i);
      if (code < 32 || code === 127) return true;
    }
    return false;
  }

  function normalizeEditorPath(rawPath) {
    const replaced = String(rawPath).replace(/\\/g, "/");
    if (!replaced || hasControlChars(replaced)) return null;
    const winDrive = replaced.match(/^([a-zA-Z]:)\/(.*)$/);
    const leadingSlash = !winDrive && replaced.startsWith("/");
    const body = winDrive ? winDrive[2] : replaced;
    const rawSegs = body.split("/");
    const cleanSegs = [];
    for (const seg of rawSegs) {
      if (!seg || seg === ".") continue;
      if (seg === ".." || seg.startsWith("-")) return null;
      cleanSegs.push(seg);
    }
    if (!cleanSegs.length) return null;
    if (winDrive) return `${winDrive[1]}/${cleanSegs.join("/")}`;
    return leadingSlash ? `/${cleanSegs.join("/")}` : cleanSegs.join("/");
  }

  function isSafeCustomEditorTemplate(template) {
    if (!template.includes("{file}") || /\s/.test(template)) return false;
    const lower = template.toLowerCase();
    const scheme = SAFE_EDITOR_SCHEMES.find((s) => lower.startsWith(s));
    if (!scheme) return false;
    const rest = lower.slice(scheme.length);
    if (rest.includes("..") || rest.includes("@")) return false;
    if (rest.startsWith("file/") || rest.startsWith("open?") || rest.startsWith("?file=")) {
      return true;
    }
    if (scheme === "jetbrains://") {
      return /^[a-z0-9_-]+\/(?:open|navigate\/reference)\?/.test(rest);
    }
    return false;
  }

  function buildEditorHref(loc) {
    const rawEditor = typeof state.meta?.editor === "string" ? state.meta.editor.trim() : "";
    if (!rawEditor || !loc) return null;

    const text = String(loc).trim();
    if (!text || hasControlChars(rawEditor) || hasControlChars(text)) return null;

    const m = text.match(/^(.*?):(\d+)(?::(\d+))?$/);
    const rawFile = (m ? m[1] : text).replace(/\\/g, "/");
    const line = m ? m[2] : "1";
    const col = m?.[3] || "";

    let file = normalizeEditorPath(rawFile);
    if (!file) return null;

    const isAbsolute = file.startsWith("/") || /^[a-zA-Z]:\//.test(file);
    const rawBase =
      typeof state.meta?.editor_base_path === "string" ? state.meta.editor_base_path.trim() : "";
    if (rawBase) {
      const base = normalizeEditorPath(rawBase);
      if (!base) return null;
      if (!isAbsolute) {
        file = normalizeEditorPath(`${base}/${file}`);
        if (!file) return null;
      }
      if (!file.startsWith(`${base}/`)) return null;
    }

    const lowerEditor = rawEditor.toLowerCase();
    let template = Object.hasOwn(EDITOR_TEMPLATES, lowerEditor)
      ? EDITOR_TEMPLATES[lowerEditor]
      : null;
    if (!template) {
      if (!isSafeCustomEditorTemplate(rawEditor)) return null;
      template = rawEditor;
    }

    const fileIdx = template.indexOf("{file}");
    const qIdx = template.indexOf("?");
    const inQuery = qIdx !== -1 && fileIdx > qIdx;
    const isFileUri = template.slice(0, fileIdx).toLowerCase().endsWith("file://");
    const encodedFile = inQuery && !isFileUri ? encodeURIComponent(file) : encodeEditorPath(file);
    const normalizedFile =
      (!inQuery || isFileUri) && !encodedFile.startsWith("/") && /^[a-zA-Z]:\//.test(encodedFile)
        ? `/${encodedFile}`
        : encodedFile;

    let href = template
      .replaceAll("{file}", normalizedFile)
      .replaceAll("{line}", encodeURIComponent(line))
      .replaceAll("{col}", encodeURIComponent(col || "1"));

    if (
      col &&
      !template.includes("{col}") &&
      (lowerEditor === "cursor" ||
        lowerEditor === "vscode" ||
        lowerEditor === "vscode-insiders" ||
        lowerEditor === "zed" ||
        lowerEditor === "windsurf")
    ) {
      href += `:${encodeURIComponent(col)}`;
    }

    // Collapse redundant slashes after ://file/ (e.g. cursor://file//srv/app -> cursor://file/srv/app)
    href = href.replace(/:\/\/file\/\/+/, "://file/");

    if (hasControlChars(href)) return null;
    const lowerHref = href.toLowerCase();
    if (!SAFE_EDITOR_SCHEMES.some((scheme) => lowerHref.startsWith(scheme))) return null;
    return href;
  }

  function renderLocation(loc) {
    if (!loc) return "";
    const text = String(loc);
    const href = buildEditorHref(text);
    if (!href) return esc(text);
    return `<a class="loc-link mono" href="${esc(href)}" title="Open in editor">${esc(text)}</a>`;
  }

  // ── Dialect-Aware SQL Engine ──

  // Tokenizer

  const SQL_KEYWORDS = new Set([
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "NULL",
    "AS",
    "ON",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "CROSS",
    "FULL",
    "NATURAL",
    "USING",
    "GROUP",
    "BY",
    "ORDER",
    "ASC",
    "DESC",
    "NULLS",
    "FIRST",
    "LAST",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "NEXT",
    "ONLY",
    "HAVING",
    "UNION",
    "ALL",
    "DISTINCT",
    "INTERSECT",
    "EXCEPT",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "REPLACE",
    "RETURNING",
    "CONFLICT",
    "DO",
    "NOTHING",
    "WITH",
    "RECURSIVE",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "EXISTS",
    "BETWEEN",
    "LIKE",
    "ILIKE",
    "SIMILAR",
    "TO",
    "TRUE",
    "FALSE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
    "TRANSACTION",
    "CREATE",
    "ALTER",
    "DROP",
    "TABLE",
    "INDEX",
    "VIEW",
    "PRIMARY",
    "KEY",
    "FOREIGN",
    "REFERENCES",
    "DEFAULT",
    "CASCADE",
    "PRAGMA",
    "EXPLAIN",
    "QUERY",
    "PLAN",
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "CAST",
    "OVER",
    "PARTITION",
    "WINDOW",
    "FILTER",
    "LATERAL",
    "FOR",
    "SHARE",
    "NOWAIT",
    "SKIP",
    "LOCKED",
  ]);

  function normalizeSqlDriver(driver) {
    const d = String(driver || "")
      .trim()
      .toLowerCase();
    if (d === "mysql" || d === "mariadb" || d.includes("mysql") || d.includes("mariadb")) {
      return "mysql";
    }
    if (d === "postgres" || d === "postgresql" || d === "pg" || d.includes("postgres")) {
      return "postgres";
    }
    if (d === "sqlite" || d === "sqlite3" || d.includes("sqlite")) {
      return "sqlite";
    }
    return d;
  }

  function isSqlDollarIdentStart(ch) {
    if (!ch) return false;
    return ch.charCodeAt(0) >= 0x80 || /[a-zA-Z_]/.test(ch);
  }

  function isSqlDollarIdentPart(ch) {
    if (!ch) return false;
    return ch.charCodeAt(0) >= 0x80 || /[a-zA-Z0-9_]/.test(ch);
  }

  function readSqlDollarTag(str, pos) {
    if (str[pos] !== "$") return null;
    if (str[pos + 1] === "$") return "$$";
    if (!isSqlDollarIdentStart(str[pos + 1])) return null;
    let p = pos + 2;
    while (p < str.length && isSqlDollarIdentPart(str[p])) p += 1;
    return str[p] === "$" ? str.slice(pos, p + 1) : null;
  }

  // Unified dialect-aware SQL scanner shared by highlightSql, formatSqlPretty,
  // interpolateSql, and isExplainableSelect.
  function readSqlToken(sql, i, dialect) {
    const len = sql.length;
    const ch = sql[i];
    const next = sql[i + 1];

    // Block comment /* ... */ (Postgres supports nesting; MySQL and SQLite do not)
    if (ch === "/" && next === "*") {
      const allowNesting = dialect !== "mysql" && dialect !== "sqlite";
      let j = i + 2;
      let depth = 1;
      while (j < len && depth > 0) {
        if (allowNesting && sql[j] === "/" && sql[j + 1] === "*") {
          depth += 1;
          j += 2;
        } else if (sql[j] === "*" && sql[j + 1] === "/") {
          depth -= 1;
          j += 2;
        } else {
          j += 1;
        }
      }
      return { type: "block_comment", end: j };
    }

    // Line comment: -- everywhere (on MySQL only when followed by ASCII whitespace/control/EOF);
    // # ONLY on MySQL/MariaDB (on Postgres # is an operator)
    const isDashComment =
      ch === "-" &&
      next === "-" &&
      (dialect !== "mysql" || i + 2 >= len || sql.charCodeAt(i + 2) <= 0x20);
    if (isDashComment || (dialect === "mysql" && ch === "#")) {
      let j = i + (ch === "-" ? 2 : 1);
      while (j < len && sql[j] !== "\n" && sql[j] !== "\r") j += 1;
      return { type: "line_comment", end: j };
    }

    // Postgres E'...' / e'...' backslash-escaped string literal
    if (
      dialect !== "mysql" &&
      dialect !== "sqlite" &&
      (ch === "E" || ch === "e") &&
      next === "'" &&
      (i === 0 || !/[a-zA-Z0-9_$]/.test(sql[i - 1]))
    ) {
      let j = i + 2;
      while (j < len) {
        if (sql[j] === "\\" && j + 1 < len) {
          j += 2;
          continue;
        }
        if (sql[j] === "'") {
          j += 1;
          if (sql[j] === "'") {
            j += 1;
            continue;
          }
          break;
        }
        j += 1;
      }
      return { type: "string", end: j };
    }

    // Single-quoted string literal (backslash escape ONLY on MySQL/MariaDB)
    if (ch === "'") {
      let j = i + 1;
      const backslashEsc = dialect === "mysql";
      while (j < len) {
        if (backslashEsc && sql[j] === "\\" && j + 1 < len) {
          j += 2;
          continue;
        }
        if (sql[j] === "'") {
          j += 1;
          if (sql[j] === "'") {
            j += 1;
            continue;
          }
          break;
        }
        j += 1;
      }
      return { type: "string", end: j };
    }

    // Quoted identifiers ("..." or `...`); on MySQL, "..." may contain \" escapes
    if (ch === '"' || ch === "`") {
      let j = i + 1;
      const backslashEsc = dialect === "mysql" && ch === '"';
      while (j < len) {
        if (backslashEsc && sql[j] === "\\" && j + 1 < len) {
          j += 2;
          continue;
        }
        if (sql[j] === ch) {
          j += 1;
          if (sql[j] === ch) {
            j += 1;
            continue;
          }
          break;
        }
        j += 1;
      }
      return { type: "ident", end: j };
    }

    // SQLite bracket-quoted identifiers ([col name])
    if (dialect === "sqlite" && ch === "[") {
      let j = i + 1;
      while (j < len && sql[j] !== "]") j += 1;
      if (j < len) j += 1;
      return { type: "ident", end: j };
    }

    // Dollar-quoted string ($tag$...$tag$) or positional parameter ($1)
    if (ch === "$") {
      if (dialect !== "mysql") {
        const tag = readSqlDollarTag(sql, i);
        if (tag) {
          const endIdx = sql.indexOf(tag, i + tag.length);
          const j = endIdx === -1 ? len : endIdx + tag.length;
          return { type: "string", end: j };
        }
      }
      if (next && /\d/.test(next) && (i === 0 || !/[a-zA-Z0-9_$]/.test(sql[i - 1]))) {
        let j = i + 1;
        while (j < len && /\d/.test(sql[j])) j += 1;
        return { type: "dollar_param", end: j };
      }
    }

    // Postgres JSONB operators ?| and ?& must not be parsed as ? placeholders
    if (ch === "?") {
      if (next === "|" || next === "&") {
        return { type: "op", end: i + 2 };
      }
      return { type: "qmark", end: i + 1 };
    }

    // Numeric literal (integers, decimals, scientific notation)
    if (/\d/.test(ch) && (i === 0 || !/[a-zA-Z0-9_$]/.test(sql[i - 1]))) {
      let j = i + 1;
      while (j < len && /\d/.test(sql[j])) j += 1;
      if (sql[j] === "." && /\d/.test(sql[j + 1] || "")) {
        j += 1;
        while (j < len && /\d/.test(sql[j])) j += 1;
      }
      if ((sql[j] === "e" || sql[j] === "E") && /^[+-]?\d/.test(sql.slice(j + 1, j + 3))) {
        j += 1;
        if (sql[j] === "+" || sql[j] === "-") j += 1;
        while (j < len && /\d/.test(sql[j])) j += 1;
      }
      if (j === len || !/[a-zA-Z_$]/.test(sql[j])) {
        return { type: "number", end: j };
      }
    }

    // Word / identifier / SQL keyword
    if (/[a-zA-Z_]/.test(ch)) {
      let j = i + 1;
      while (j < len && /[a-zA-Z0-9_$]/.test(sql[j])) j += 1;
      return { type: "word", end: j };
    }

    // Whitespace run
    if (/\s/.test(ch)) {
      let j = i + 1;
      while (j < len && /\s/.test(sql[j])) j += 1;
      return { type: "ws", end: j };
    }

    return { type: "other", end: i + 1 };
  }

  // Highlighter

  function highlightSql(rawSql, driver) {
    const sql = String(rawSql ?? "");
    if (sql.length > MAX_HIGHLIGHT_SQL_LEN) return esc(sql);

    const dialect = normalizeSqlDriver(driver);
    let out = "";
    let plainStart = -1;
    let i = 0;
    const len = sql.length;

    const flushPlain = (end) => {
      if (plainStart !== -1) {
        out += esc(sql.slice(plainStart, end));
        plainStart = -1;
      }
    };

    while (i < len) {
      const tok = readSqlToken(sql, i, dialect);
      let cls = "";
      if (tok.type === "block_comment" || tok.type === "line_comment") cls = "sql-cmt";
      else if (tok.type === "string") cls = "sql-str";
      else if (tok.type === "dollar_param" || (tok.type === "qmark" && dialect !== "postgres")) {
        cls = "sql-param";
      } else if (tok.type === "number") cls = "sql-num";
      else if (tok.type === "word" && SQL_KEYWORDS.has(sql.slice(i, tok.end).toUpperCase())) {
        cls = "sql-kw";
      }

      if (cls) {
        flushPlain(i);
        out += `<span class="${cls}">${esc(sql.slice(i, tok.end))}</span>`;
      } else if (plainStart === -1) {
        plainStart = i;
      }
      i = tok.end;
    }

    flushPlain(len);
    return out;
  }

  // Formatter

  const SQL_PRETTY_CLAUSE_SPECS = [
    "NATURAL LEFT OUTER JOIN",
    "NATURAL RIGHT OUTER JOIN",
    "NATURAL LEFT JOIN",
    "NATURAL RIGHT JOIN",
    "NATURAL INNER JOIN",
    "NATURAL JOIN",
    "LEFT OUTER JOIN",
    "RIGHT OUTER JOIN",
    "FULL OUTER JOIN",
    "INNER JOIN",
    "LEFT JOIN",
    "RIGHT JOIN",
    "FULL JOIN",
    "CROSS JOIN",
    "OUTER JOIN",
    "UNION ALL",
    "GROUP BY",
    "ORDER BY",
    "ON CONFLICT",
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "UNION",
    "SET",
    "VALUES",
    "RETURNING",
  ].map((clause) => ({
    clause,
    isJoin: clause.includes("JOIN"),
    parts: clause.split(" "),
  }));

  function formatSqlPretty(rawSql, driver) {
    const sql = String(rawSql ?? "").trim();
    if (!sql || sql.length > MAX_HIGHLIGHT_SQL_LEN) return sql;

    const dialect = normalizeSqlDriver(driver);
    let out = "";
    let i = 0;
    const len = sql.length;
    let depth = 0;

    while (i < len) {
      const tok = readSqlToken(sql, i, dialect);

      if (tok.type === "block_comment" || tok.type === "string" || tok.type === "ident") {
        out += sql.slice(i, tok.end);
        i = tok.end;
        continue;
      }

      // Preserve trailing newline on line comments so the next token is never commented out
      if (tok.type === "line_comment") {
        out += sql.slice(i, tok.end);
        if (sql[tok.end] === "\r" && sql[tok.end + 1] === "\n") {
          out += "\n";
          i = tok.end + 2;
        } else if (sql[tok.end] === "\n") {
          out += "\n";
          i = tok.end + 1;
        } else if (sql[tok.end] === "\r") {
          out += "\n";
          i = tok.end + 1;
        } else {
          i = tok.end;
        }
        continue;
      }

      if (tok.type === "other") {
        const ch = sql[i];
        if (ch === "(") depth += 1;
        else if (ch === ")") depth = Math.max(0, depth - 1);
        out += ch;
        i = tok.end;
        continue;
      }

      if (tok.type === "ws") {
        if (out.length && !out.endsWith("\n") && !out.endsWith(" ")) out += " ";
        i = tok.end;
        continue;
      }

      // Top-level clause line breaks
      if (depth === 0 && tok.type === "word" && !out.endsWith(".")) {
        const firstWord = sql.slice(i, tok.end).toUpperCase();
        let matchedSpec = null;
        let matchedEnd = i;
        for (const spec of SQL_PRETTY_CLAUSE_SPECS) {
          if (spec.parts[0] !== firstWord) continue;
          let p = tok.end;
          let ok = true;
          for (let k = 1; k < spec.parts.length; k += 1) {
            if (p >= len) {
              ok = false;
              break;
            }
            const wsTok = readSqlToken(sql, p, dialect);
            if (wsTok.type !== "ws") {
              ok = false;
              break;
            }
            p = wsTok.end;
            if (p >= len) {
              ok = false;
              break;
            }
            const nextTok = readSqlToken(sql, p, dialect);
            if (
              nextTok.type !== "word" ||
              sql.slice(p, nextTok.end).toUpperCase() !== spec.parts[k]
            ) {
              ok = false;
              break;
            }
            p = nextTok.end;
          }
          if (ok) {
            matchedSpec = spec;
            matchedEnd = p;
            break;
          }
        }
        if (matchedSpec) {
          const trimmed = out.trimEnd();
          if (trimmed.length > 0) {
            out = `${trimmed}\n${matchedSpec.isJoin ? "  " : ""}`;
          }
          out += sql.slice(i, matchedEnd).replace(/\s+/g, " ");
          i = matchedEnd;
          continue;
        }
      }

      out += sql.slice(i, tok.end);
      i = tok.end;
    }

    return out.trim();
  }

  // Interpolator

  const SQL_NUMBER_RE = /^-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?$/;

  function unquoteRustDebugString(raw) {
    if (raw.length < 2 || !raw.startsWith('"') || !raw.endsWith('"')) {
      return raw;
    }
    let out = "";
    const innerEnd = raw.length - 1;
    let i = 1;
    while (i < innerEnd) {
      const ch = raw[i];
      if (ch !== "\\" || i + 1 >= innerEnd) {
        out += ch;
        i += 1;
        continue;
      }
      const escCh = raw[i + 1];
      if (escCh === "n") {
        out += "\n";
        i += 2;
      } else if (escCh === "r") {
        out += "\r";
        i += 2;
      } else if (escCh === "t") {
        out += "\t";
        i += 2;
      } else if (escCh === "\\") {
        out += "\\";
        i += 2;
      } else if (escCh === '"') {
        out += '"';
        i += 2;
      } else if (escCh === "'") {
        out += "'";
        i += 2;
      } else if (escCh === "0") {
        out += "\0";
        i += 2;
      } else if (escCh === "x" && i + 3 < innerEnd) {
        const hex = raw.slice(i + 2, i + 4);
        if (/^[0-9a-fA-F]{2}$/.test(hex)) {
          out += String.fromCharCode(Number.parseInt(hex, 16));
          i += 4;
        } else {
          out += escCh;
          i += 2;
        }
      } else if (escCh === "u" && raw[i + 2] === "{") {
        const closeBrace = raw.indexOf("}", i + 3);
        if (closeBrace !== -1 && closeBrace < innerEnd) {
          const hex = raw.slice(i + 3, closeBrace);
          if (/^[0-9a-fA-F]{1,6}$/.test(hex)) {
            const cp = Number.parseInt(hex, 16);
            if (cp <= 0x10ffff) {
              out += String.fromCodePoint(cp);
              i = closeBrace + 1;
              continue;
            }
          }
        }
        out += escCh;
        i += 2;
      } else {
        out += escCh;
        i += 2;
      }
    }
    return out;
  }

  function quoteSqlStringLiteral(str, dialect) {
    if (dialect === "mysql") {
      const escaped = str
        .replaceAll("\\", "\\\\")
        .replaceAll("'", "''")
        .replaceAll("\0", "\\0")
        .replaceAll("\r", "\\r")
        .replaceAll("\n", "\\n")
        .replaceAll("\x1a", "\\Z");
      return `'${escaped}'`;
    }
    return `'${str.replaceAll("'", "''")}'`;
  }

  function formatSqlBinding(binding, driver) {
    if (!binding || binding.value === null || binding.value === undefined) {
      return "NULL /* opaque */";
    }
    if (typeof binding.value === "number" && Number.isFinite(binding.value)) {
      return String(binding.value);
    }
    if (typeof binding.value === "boolean") {
      return binding.value ? "TRUE" : "FALSE";
    }
    let ty = String(binding.type_name || "").trim();
    let raw = String(binding.value).trim();

    if (!ty) {
      if (raw === "None" || raw === "null") return "NULL";
      if (raw === "true") return "TRUE";
      if (raw === "false") return "FALSE";
      if (SQL_NUMBER_RE.test(raw)) return raw;
    }

    // Strip leading & / &mut references
    while (ty.startsWith("&mut ") || ty.startsWith("&")) {
      ty = ty.startsWith("&mut ") ? ty.slice(5).trim() : ty.slice(1).trim();
    }

    const optMatch = ty.match(/^(?:core::option::|std::option::)?Option<(.+)>$/);
    if (optMatch) {
      if (raw === "None") return "NULL";
      const someMatch = raw.match(/^Some\(([\s\S]*)\)$/);
      if (someMatch) {
        ty = optMatch[1].trim();
        while (ty.startsWith("&mut ") || ty.startsWith("&")) {
          ty = ty.startsWith("&mut ") ? ty.slice(5).trim() : ty.slice(1).trim();
        }
        raw = someMatch[1].trim();
      }
    }

    const baseType = ty.split("::").pop() || ty;
    if (
      [
        "i8",
        "i16",
        "i32",
        "i64",
        "i128",
        "u8",
        "u16",
        "u32",
        "u64",
        "u128",
        "isize",
        "usize",
        "f32",
        "f64",
      ].includes(baseType)
    ) {
      if (SQL_NUMBER_RE.test(raw)) return raw;
    }
    if (baseType === "bool") {
      if (raw === "true") return "TRUE";
      if (raw === "false") return "FALSE";
    }

    const str = unquoteRustDebugString(raw);
    return quoteSqlStringLiteral(str, normalizeSqlDriver(driver));
  }

  function hasSqlDollarParam(sql, dialect) {
    let i = 0;
    const len = sql.length;
    while (i < len) {
      const tok = readSqlToken(sql, i, dialect);
      if (tok.type === "dollar_param") return true;
      i = tok.end;
    }
    return false;
  }

  function interpolateSql(rawSql, bindings, driver) {
    const sql = String(rawSql ?? "");
    const list = Array.isArray(bindings) ? bindings : [];
    if (!list.length) return sql;

    const dialect = normalizeSqlDriver(driver);
    const allowQuestionMark = dialect !== "postgres" && !hasSqlDollarParam(sql, dialect);

    let out = "";
    let i = 0;
    let qPos = 0;
    const len = sql.length;

    const appendFormatted = (formatted) => {
      if (
        (out.endsWith("-") && formatted.startsWith("-")) ||
        (out.endsWith("+") && formatted.startsWith("+"))
      ) {
        out += ` ${formatted}`;
      } else {
        out += formatted;
      }
    };

    while (i < len) {
      const tok = readSqlToken(sql, i, dialect);
      if (tok.type === "dollar_param") {
        const idx = Number(sql.slice(i + 1, tok.end)) - 1;
        if (idx >= 0 && idx < list.length) {
          appendFormatted(formatSqlBinding(list[idx], dialect));
        } else {
          out += sql.slice(i, tok.end);
        }
      } else if (tok.type === "qmark" && allowQuestionMark) {
        if (qPos < list.length) {
          appendFormatted(formatSqlBinding(list[qPos], dialect));
          qPos += 1;
        } else {
          out += "?";
        }
      } else {
        out += sql.slice(i, tok.end);
      }
      i = tok.end;
    }

    return out;
  }

  // EXPLAIN Guard

  const EXPLAIN_FORBIDDEN_KEYWORDS = new Set([
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "CREATE",
    "DROP",
    "ALTER",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "INTO",
    "COPY",
    "PRAGMA",
    "VACUUM",
    "ATTACH",
    "DETACH",
  ]);

  function skipBalancedSqlParens(tokens, start) {
    if (tokens[start]?.type !== "other" || tokens[start].text !== "(") return -1;
    let depth = 0;
    for (let idx = start; idx < tokens.length; idx += 1) {
      if (tokens[idx].type === "other") {
        if (tokens[idx].text === "(") depth += 1;
        else if (tokens[idx].text === ")") {
          depth -= 1;
          if (depth === 0) return idx + 1;
        }
      }
    }
    return -1;
  }

  function isExplainableSelect(rawSql, driver) {
    const sql = String(rawSql ?? "").trim();
    if (!sql || sql.endsWith("… [truncated]")) return false;
    const dialect = normalizeSqlDriver(driver);
    const len = sql.length;
    const tokens = [];
    let seenSemi = false;
    let parenBalance = 0;
    let i = 0;

    while (i < len) {
      const tok = readSqlToken(sql, i, dialect);
      if (tok.type === "ws" || tok.type === "block_comment" || tok.type === "line_comment") {
        i = tok.end;
        continue;
      }
      if (seenSemi) return false;
      const text = sql.slice(i, tok.end);
      if (tok.type === "other" && text === ";") {
        seenSemi = true;
        i = tok.end;
        continue;
      }
      if (tok.type === "other") {
        if (text === "(") parenBalance += 1;
        else if (text === ")") {
          parenBalance -= 1;
          if (parenBalance < 0) return false;
        }
      }
      tokens.push({
        type: tok.type,
        text,
        upper: tok.type === "word" ? text.toUpperCase() : "",
      });
      i = tok.end;
    }

    if (parenBalance !== 0 || !tokens.length) return false;

    const isWord = (idx, expected) =>
      tokens[idx]?.type === "word" && tokens[idx].upper === expected;

    for (let idx = 0; idx < tokens.length; idx += 1) {
      if (tokens[idx].type !== "word") continue;
      const word = tokens[idx].upper;
      if (EXPLAIN_FORBIDDEN_KEYWORDS.has(word)) return false;
      if (
        word === "FOR" &&
        (isWord(idx + 1, "UPDATE") ||
          isWord(idx + 1, "SHARE") ||
          (isWord(idx + 1, "NO") && isWord(idx + 2, "KEY") && isWord(idx + 3, "UPDATE")) ||
          (isWord(idx + 1, "KEY") && isWord(idx + 2, "SHARE")))
      ) {
        return false;
      }
      if (
        word === "LOCK" &&
        isWord(idx + 1, "IN") &&
        isWord(idx + 2, "SHARE") &&
        isWord(idx + 3, "MODE")
      ) {
        return false;
      }
    }

    let pos = 0;
    while (tokens[pos]?.type === "other" && tokens[pos].text === "(") pos += 1;
    if (isWord(pos, "SELECT")) return true;
    if (!isWord(0, "WITH")) return false;

    let p = 1;
    if (isWord(p, "RECURSIVE")) p += 1;
    while (p < tokens.length) {
      const nameTok = tokens[p];
      if (!nameTok || (nameTok.type !== "word" && nameTok.type !== "ident")) return false;
      p += 1;
      if (tokens[p]?.type === "other" && tokens[p].text === "(") {
        p = skipBalancedSqlParens(tokens, p);
        if (p === -1) return false;
      }
      if (!isWord(p, "AS")) return false;
      p += 1;
      if (isWord(p, "NOT") && isWord(p + 1, "MATERIALIZED")) {
        p += 2;
      } else if (isWord(p, "MATERIALIZED")) {
        p += 1;
      }
      if (tokens[p]?.type !== "other" || tokens[p].text !== "(") return false;
      p = skipBalancedSqlParens(tokens, p);
      if (p === -1) return false;
      if (tokens[p]?.type === "other" && tokens[p].text === ",") {
        p += 1;
        continue;
      }
      break;
    }

    while (tokens[p]?.type === "other" && tokens[p].text === "(") p += 1;
    return isWord(p, "SELECT");
  }

  // ── Shared Render Helpers ──

  function kvRowsHtml(entries, monoKey = false) {
    if (!entries.length) return '<tr><td colspan="2">—</td></tr>';
    return entries
      .map(
        ([k, v]) =>
          `<tr><th class="${monoKey ? "mono" : ""}">${esc(k)}</th><td class="mono">${v}</td></tr>`,
      )
      .join("");
  }

  function kvRows(entries, monoKey = false) {
    return kvRowsHtml(
      entries.map(([k, v]) => [k, esc(v)]),
      monoKey,
    );
  }

  function headerRows(map) {
    return Object.entries(map || {}).map(([k, raw]) => {
      const values = Array.isArray(raw) ? raw : [raw];
      return [k, values.map((v) => `<div>${esc(v)}</div>`).join("")];
    });
  }

  function renderKvTable(rowsHtml, extraClass = "") {
    const cls = extraClass ? `kv-table ${extraClass}` : "kv-table";
    return `<table class="${cls}"><tbody>${rowsHtml}</tbody></table>`;
  }

  function renderValueKvTable(entries, extraClass = "") {
    return renderKvTable(
      kvRowsHtml(
        entries.map(([k, v]) => [k, renderValueCell(v)]),
        true,
      ),
      extraClass,
    );
  }

  function renderSection(title, bodyHtml, extraClass = "") {
    const cls = extraClass ? `req-section ${extraClass}` : "req-section";
    return `<div class="${cls}"><div class="section-title">${esc(title)}</div>${bodyHtml}</div>`;
  }

  function renderDetailsBox(summaryHtml, bodyHtml, { open = false, extraClass = "" } = {}) {
    const cls = extraClass ? `toolbar-details ${extraClass}` : "toolbar-details";
    return `<details class="${cls}"${open ? " open" : ""}>
      <summary>${summaryHtml}</summary>
      <div class="details-body" tabindex="0">${bodyHtml}</div>
    </details>`;
  }

  function renderTruncatedBadge(count, ariaHiddenSep = false) {
    if (!(count > 0)) return "";
    const sep = ariaHiddenSep
      ? '<span class="sep" aria-hidden="true">·</span>'
      : '<span class="sep">·</span>';
    return `${sep}<span class="badge warn">${esc(count)} truncated</span>`;
  }

  function renderTruncationBanner(shown, total, noun, cls = "empty") {
    if (!(total > shown)) return "";
    return `<div class="${cls}">Showing first ${esc(shown)} of ${esc(total)} ${esc(noun)}.</div>`;
  }

  function renderJsonBlock(value) {
    if (typeof value === "string") {
      return `<pre class="json-pre mono">${esc(value)}</pre>`;
    }
    let text;
    try {
      text = JSON.stringify(value, null, 2);
    } catch {
      text = String(value);
    }
    return `<pre class="json-pre mono">${esc(text ?? "null")}</pre>`;
  }

  function renderValueCell(value) {
    if (value === null || value === undefined) return '<span class="muted">null</span>';
    if (typeof value === "object") {
      return renderJsonBlock(value);
    }
    return esc(value);
  }

  function renderObjectOrJson(val) {
    if (val && typeof val === "object" && !Array.isArray(val)) {
      return renderValueKvTable(Object.entries(val));
    }
    return renderJsonBlock(val);
  }

  function renderBindingsHtml(bindings, extraClass = "") {
    if (!Array.isArray(bindings) || !bindings.length) return "";
    const cls = extraClass ? `bindings ${extraClass}` : "bindings";
    return `<div class="${cls}">${bindings
      .map((b, i) => {
        const display =
          b?.value !== null && b?.value !== undefined
            ? esc(b.value)
            : `&lt;${esc(b?.type_name || "opaque")}&gt;`;
        return `<span class="binding">#${i + 1}: ${display}</span>`;
      })
      .join("")}</div>`;
  }

  // ── Collector Renderers ──

  // Queries

  function queryKey(q) {
    const bindings = Array.isArray(q.bindings) ? q.bindings : [];
    if (bindings.some((b) => b?.value === null || b?.value === undefined)) {
      return null;
    }
    return JSON.stringify([String(q.sql ?? ""), bindings.map((b) => String(b.value))]);
  }

  // Groups statements by SQL and returns the groups that look like N+1. Repeats with the same
  // SQL *and* bindings every time are exact duplicates instead, and are handled separately.
  const nPlusOneCache = new WeakMap();
  function findNPlusOne(statements) {
    if (!nPlusOneCache.has(statements)) nPlusOneCache.set(statements, detectNPlusOne(statements));
    return nPlusOneCache.get(statements);
  }

  function detectNPlusOne(statements) {
    const groups = new Map();
    for (const q of statements) {
      if (typeof q?.sql !== "string" || !q.sql) continue;
      const group = groups.get(q.sql) || { count: 0, ms: 0, keys: new Set() };
      group.count += 1;
      group.ms += elapsed(q);
      group.keys.add(queryKey(q));
      groups.set(q.sql, group);
    }
    for (const [sql, group] of groups) {
      const identical = group.keys.size === 1 && !group.keys.has(null);
      if (group.count < N_PLUS_ONE_THRESHOLD || identical) groups.delete(sql);
    }
    return groups;
  }

  function isWarnExplainRow(row, columns, dialect) {
    if (!Array.isArray(row)) return false;
    const cols = Array.isArray(columns)
      ? columns.map((c) =>
          String(c || "")
            .trim()
            .toLowerCase(),
        )
      : [];

    if (dialect === "mysql") {
      const typeIdx = cols.indexOf("type");
      if (typeIdx === -1) return false;
      const cell = row[typeIdx];
      return typeof cell === "string" && cell.trim().toUpperCase() === "ALL";
    }

    if (dialect === "postgres") {
      return row.some(
        (cell) => typeof cell === "string" && cell.toUpperCase().includes("SEQ SCAN"),
      );
    }

    const isSqliteScan = (cell) => {
      if (typeof cell !== "string") return false;
      const upper = cell.toUpperCase();
      return (
        (upper.startsWith("SCAN ") || upper.includes(" SCAN ")) &&
        !upper.includes("USING INDEX") &&
        !upper.includes("USING COVERING INDEX")
      );
    };

    if (dialect === "sqlite") {
      const detailIdx = cols.indexOf("detail");
      if (detailIdx !== -1) {
        return isSqliteScan(row[detailIdx]);
      }
      return row.some(isSqliteScan);
    }

    return row.some(
      (cell) =>
        isSqliteScan(cell) || (typeof cell === "string" && cell.toUpperCase().includes("SEQ SCAN")),
    );
  }

  function formatExplainCell(cell) {
    if (cell === null || cell === undefined) return "NULL";
    if (typeof cell === "object") {
      try {
        return esc(JSON.stringify(cell));
      } catch {
        return esc(String(cell));
      }
    }
    return esc(cell);
  }

  function renderExplainBox(requestId, idx) {
    if (!requestId) return "";
    const key = `${requestId}:${idx}`;
    const entry = state.explains.get(key);
    if (!entry || entry.hidden) return "";

    if (entry.loading) {
      return `
        <div class="explain-box" role="status">
          <div class="explain-head">
            <span class="explain-title">Running EXPLAIN…</span>
            <button type="button" class="copy-btn" data-action="close-explain" data-explain-key="${esc(key)}" aria-label="Close EXPLAIN">×</button>
          </div>
        </div>`;
    }

    if (entry.error) {
      return `
        <div class="explain-box explain-err" role="alert">
          <div class="explain-head">
            <span class="explain-title">EXPLAIN failed</span>
            <button type="button" class="copy-btn" data-action="close-explain" data-explain-key="${esc(key)}" aria-label="Close EXPLAIN">×</button>
          </div>
          <div class="explain-msg">${esc(entry.error)}</div>
        </div>`;
    }

    const res = entry.data || {};
    const columns = Array.isArray(res.columns) ? res.columns : [];
    const rows = Array.isArray(res.rows) ? res.rows : [];
    const warnings = Array.isArray(res.warnings) ? res.warnings : [];

    const warningsHtml = warnings.length
      ? `<div class="explain-warnings">${warnings
          .map(
            (w) =>
              `<div class="explain-warn-item"><span class="badge warn">SCAN</span><span>${esc(w)}</span></div>`,
          )
          .join("")}</div>`
      : "";

    const noteHtml = res.note ? `<div class="explain-note">${esc(res.note)}</div>` : "";

    const explainDialect = normalizeSqlDriver(res.driver);
    const tableHtml = columns.length
      ? `<div class="table-wrap"><table class="data-table mono">
          <thead><tr>${columns.map((c) => `<th>${esc(c)}</th>`).join("")}</tr></thead>
          <tbody>${
            rows.length
              ? rows
                  .map(
                    (r) =>
                      `<tr class="${isWarnExplainRow(r, columns, explainDialect) ? "explain-row-warn" : ""}">${(Array.isArray(
                        r,
                      )
                        ? r
                        : []
                      )
                        .map((cell) => `<td>${formatExplainCell(cell)}</td>`)
                        .join("")}</tr>`,
                  )
                  .join("")
              : `<tr><td colspan="${columns.length}">(no rows)</td></tr>`
          }</tbody>
        </table></div>`
      : '<div class="explain-note">EXPLAIN returned no columns.</div>';

    return `
      <div class="explain-box" role="status">
        <div class="explain-head">
          <div class="explain-head-left">
            <span class="explain-title">EXPLAIN</span>
            ${res.driver ? `<span class="badge info mono">${esc(res.driver)}</span>` : ""}
            ${typeof entry.durationMs === "number" ? `<span class="badge mono">${formatMs(entry.durationMs)}</span>` : ""}
            ${
              warnings.length
                ? `<span class="badge err">${esc(warnings.length)} ${warnings.length === 1 ? "warning" : "warnings"}</span>`
                : '<span class="badge ok">No full scan warnings</span>'
            }
          </div>
          <div class="explain-head-actions">
            <button type="button" class="copy-btn" data-action="copy-explain-ai" data-q-idx="${idx}" title="Copy SQL and EXPLAIN plan for AI" aria-live="polite">Copy AI</button>
            <button type="button" class="copy-btn" data-action="close-explain" data-explain-key="${esc(key)}" aria-label="Close EXPLAIN">×</button>
          </div>
        </div>
        ${warningsHtml}
        ${noteHtml}
        ${tableHtml}
      </div>`;
  }

  function renderQueryRows(data, detail) {
    const requestId = detail?.id || state.selectedId;
    const statements = Array.isArray(data?.statements) ? data.statements : [];
    const nPlusOne = findNPlusOne(statements);
    const threshold = slowThresholdMs(data);
    // Toolbar stops capturing past its limit, so a truncated request may have run more.
    const atLeast = Number(data?.truncated_count ?? 0) > 0 ? "≥" : "";
    // Exact repeats (same SQL and bindings): how often, and how long they took in total.
    const exact = new Map();
    let hasSlow = false;
    for (const q of statements) {
      if (elapsed(q) >= threshold) hasSlow = true;
      const key = queryKey(q);
      if (key === null) continue;
      const entry = exact.get(key) || { count: 0, ms: 0 };
      entry.count += 1;
      entry.ms += elapsed(q);
      exact.set(key, entry);
    }

    const hasDup = [...exact.values()].some((entry) => entry.count > 1);
    const needle = state.queryFilter.trim().toLowerCase();
    const firstIdx = new Map(); // group key -> index of its first statement
    const filtered = statements
      .map((q, idx) => {
        const key = queryKey(q);
        const dup = key !== null && exact.get(key).count > 1;
        const n1 = nPlusOne.get(q.sql);
        const slow = elapsed(q) >= threshold;
        // Repeats of the same N+1 or exact-duplicate query collapse into one card.
        const group = n1 ? `n1:${q.sql}` : dup && q.sql ? `dup:${key}` : null;
        if (group && !firstIdx.has(group)) firstIdx.set(group, idx);
        return { q, idx, dup, n1, slow, group, stats: n1 || exact.get(key) };
      })
      .filter(({ q, dup, n1, slow }) => {
        if (state.duplicatesOnly && hasDup && !dup) return false;
        if (state.nPlusOneOnly && nPlusOne.size && !n1) return false;
        if (state.slowOnly && hasSlow && !slow) return false;
        if (!needle) return true;
        const sql = String(q.sql ?? "").toLowerCase();
        const loc = String(q.location ?? "").toLowerCase();
        return sql.includes(needle) || loc.includes(needle);
      });

    if (!filtered.length) {
      return '<div class="empty">No queries match the current filter.</div>';
    }

    // A group's runs collect under its first appearance; the render cap counts cards, not runs.
    const byGroup = new Map();
    const units = [];
    for (const item of filtered) {
      if (!item.group) {
        units.push(item);
      } else if (byGroup.has(item.group)) {
        byGroup.get(item.group).push(item);
      } else {
        byGroup.set(item.group, [item]);
        units.push(byGroup.get(item.group));
      }
    }
    let limit = MAX_RENDERED_QUERIES;
    if (typeof state.ensureQueryIdx === "number") {
      const pos = units.findIndex((u) =>
        (Array.isArray(u) ? u : [u]).some((item) => item.idx === state.ensureQueryIdx),
      );
      if (pos >= limit) limit = pos + 1;
    }
    const visible = units.slice(0, limit);
    const explainAllowed = state.meta?.explain_enabled !== false;

    const formatDisplaySql = (rawSql, driver) =>
      highlightSql(state.sqlPretty ? formatSqlPretty(rawSql, driver) : rawSql, driver);
    const bindingsHtml = (q) => renderBindingsHtml(q.bindings);
    const copyBtn = (q, idx) =>
      `<button type="button" class="copy-btn" data-copy-idx="${idx}" title="Copy SQL: ${esc(truncateStr(q?.sql ?? "", 120))}" aria-live="polite">Copy</button>`;
    const copyRunnableBtn = (q, idx) =>
      Array.isArray(q?.bindings) && q.bindings.length > 0
        ? `<button type="button" class="copy-btn" data-copy-runnable-idx="${idx}" title="Copy runnable SQL with bindings interpolated" aria-live="polite">Copy SQL+</button>`
        : "";
    const copySlowAiBtn = (idx, slow) =>
      slow
        ? `<button type="button" class="copy-btn" data-action="copy-query-ai" data-q-idx="${idx}" title="Copy slow query diagnostic context for AI" aria-live="polite">Copy AI</button>`
        : "";
    const explainBtn = (q, idx) => {
      if (!explainAllowed || !isExplainableSelect(q?.sql, q?.driver)) return "";
      const entry = requestId ? state.explains.get(`${requestId}:${idx}`) : null;
      const explainOpen = Boolean(entry && !entry.hidden);
      return `<button type="button" class="copy-btn${explainOpen ? " active" : ""}" data-action="explain-query" data-q-idx="${idx}" aria-expanded="${explainOpen}" title="Run EXPLAIN on this query">Explain</button>`;
    };

    const renderRow = ({ q, idx, dup, slow }) => {
      const connDriver = [q.connection, q.driver].filter(Boolean).map(esc).join(" · ");
      const locParts = [
        renderLocation(q.location),
        q.joined_transaction ? "in transaction" : "",
      ].filter(Boolean);
      return `
          <div class="q-row${dup ? " q-dup" : ""}${slow ? " q-slow" : ""}" data-q-idx="${idx}" tabindex="-1">
            <div class="q-top">
              <span class="q-idx">${idx + 1}</span>
              <code class="q-sql">${formatDisplaySql(q.sql, q.driver)}</code>
              <div class="q-meta">
                ${slow ? '<span class="badge err">SLOW</span>' : ""}
                ${connDriver ? `<span class="badge">${connDriver}</span>` : ""}
                <span class="badge mono">${formatMs(elapsed(q))}</span>
                ${explainBtn(q, idx)}
                ${copySlowAiBtn(idx, slow)}
                ${copyRunnableBtn(q, idx)}
                ${copyBtn(q, idx)}
              </div>
            </div>
            ${bindingsHtml(q)}
            ${locParts.length ? `<div class="q-loc mono">${locParts.join(" · ")}</div>` : ""}
            ${renderExplainBox(requestId, idx)}
          </div>`;
    };

    const renderRun = (run, sameLocation, maxMs, isN1) => `
              <div class="q-run" data-q-idx="${run.idx}" tabindex="-1">
                <span class="q-idx">${run.idx + 1}</span>
                <div class="q-run-main">
                  ${bindingsHtml(run.q)}
                  ${sameLocation || !run.q.location ? "" : `<span class="q-loc mono">${renderLocation(run.q.location)}</span>`}
                  ${run.slow ? '<span class="badge err">SLOW</span>' : ""}
                  ${run.q.joined_transaction ? '<span class="badge">in transaction</span>' : ""}
                  ${isN1 && run.dup ? '<span class="badge warn">Duplicate</span>' : ""}
                </div>
                <svg class="q-bar" viewBox="0 0 100 4" preserveAspectRatio="none" aria-hidden="true"><rect width="${Math.max(2, Math.round((elapsed(run.q) / maxMs) * 100))}" height="4" rx="2"/></svg>
                <span class="q-run-ms mono">${formatMs(elapsed(run.q))}</span>
              </div>`;

    // One card per group of repeated queries: a count tile, the SQL once, a sparkline of the
    // run durations, and the individual runs on expand. The tile and total always describe the
    // whole group; the runs listed are the ones that match the current filters.
    // N+1 (same SQL, varying bindings) is red; exact duplicates (same SQL and bindings) are orange.
    const renderGroup = (runs) => {
      const { q, group, stats } = runs[0];
      const isN1 = group.startsWith("n1:");
      const id = `${requestId}:${firstIdx.get(group)}`;
      if (runs.some((r) => r.idx === state.ensureQueryIdx)) {
        state.expandedGroups.add(id);
      }
      const open = state.expandedGroups.has(id);
      const sameLocation = runs.every((r) => r.q.location === q.location);
      const hasSlowRun = runs.some((r) => r.slow);
      const atLeastCount = `${atLeast}${stats.count}`;
      const title = isN1
        ? `This query ran ${atLeast ? "at least " : ""}${stats.count} times, ${formatMs(stats.ms)} in total`
        : `Same SQL and bindings ran ${atLeast ? "at least " : ""}${stats.count} times, ${formatMs(stats.ms)} in total`;
      const label = `${atLeastCount} ${isN1 ? "N+1" : "duplicate"} queries, ${formatMs(stats.ms)} total: ${q.sql}`;
      const maxMs = runs.reduce((max, r) => Math.max(max, elapsed(r.q)), 0.001);
      const bars = Math.min(runs.length, SPARK_BARS);
      const spark = Array.from({ length: bars }, (_, i) => {
        const bucket = runs.slice(
          Math.floor((i * runs.length) / bars),
          Math.floor(((i + 1) * runs.length) / bars),
        );
        const peak = bucket.reduce((max, r) => Math.max(max, elapsed(r.q)), 0);
        const h = Math.max(2, Math.round((peak / maxMs) * 18));
        return `<rect x="${i * 5}" y="${20 - h}" width="3" height="${h}" rx="1"/>`;
      }).join("");
      const connDriver = [q.connection, q.driver].filter(Boolean).map(esc).join(" · ");
      const sub = [sameLocation ? esc(q.location) : "", connDriver].filter(Boolean).join(" · ");
      const note =
        runs.length < stats.count ? `Showing ${runs.length} of ${atLeastCount} runs` : "";
      const firstRun = runs[0];
      const footLoc =
        sameLocation && firstRun.q.location && buildEditorHref(firstRun.q.location)
          ? renderLocation(firstRun.q.location)
          : "";
      const footLeft = [note, footLoc].filter(Boolean).join(" · ");
      return `
          <div class="q-group${isN1 ? "" : " dup"}${open ? " open" : ""}">
            <button type="button" class="q-group-head" data-action="toggle-group" data-group="${esc(id)}" aria-expanded="${open}" aria-label="${esc(label)}" title="Show or hide ${runs.length} ${runs.length === 1 ? "run" : "runs"}">
              <span class="q-tile" title="${title}" aria-hidden="true"><b>${atLeastCount}×</b><i>${isN1 ? "N+1" : "Dup"}</i></span>
              <span class="q-group-main">
                <code class="q-sql">${formatDisplaySql(q.sql, q.driver)}</code>
                <span class="q-group-sub mono">${sub}</span>
              </span>
              ${hasSlowRun ? '<span class="badge err" aria-hidden="true">SLOW</span>' : ""}
              <svg class="q-spark" width="${bars * 5 - 2}" height="20" aria-hidden="true">${spark}</svg>
              <span class="q-total" aria-hidden="true"><b>${formatMs(stats.ms)}</b><i>total</i></span>
              <span class="q-chevron" aria-hidden="true">›</span>
            </button>
            <div class="q-runs"${open ? "" : " inert"}><div class="q-runs-clip"><div class="q-runs-panel">
              ${runs.map((run) => renderRun(run, sameLocation, maxMs, isN1)).join("")}
              <div class="q-runs-foot"><span class="q-run-note">${footLeft}</span><div class="q-runs-actions">${explainBtn(firstRun.q, firstRun.idx)}<button type="button" class="copy-btn" data-action="copy-group-ai" data-q-idx="${firstRun.idx}" data-group-kind="${isN1 ? "n1" : "dup"}" title="Copy ${isN1 ? "N+1" : "duplicate"} query group for AI" aria-live="polite">Copy AI</button>${copyRunnableBtn(firstRun.q, firstRun.idx)}${copyBtn(firstRun.q, firstRun.idx)}</div></div>
              ${renderExplainBox(requestId, firstRun.idx)}
            </div></div></div>
          </div>`;
    };

    const rows = visible
      .map((unit) => (Array.isArray(unit) ? renderGroup(unit) : renderRow(unit)))
      .join("");

    return rows + renderTruncationBanner(visible.length, units.length, "results");
  }

  function renderQueries(data, detail) {
    const statements = Array.isArray(data?.statements) ? data.statements : [];
    if (!statements.length) {
      return '<div class="empty">No database queries executed during this request.</div>';
    }

    const threshold = slowThresholdMs(data);
    const count = Number(data?.count ?? statements.length);
    const exactCounts = new Map();
    for (const q of statements) {
      const key = queryKey(q);
      if (key !== null) exactCounts.set(key, (exactCounts.get(key) || 0) + 1);
    }
    let exactDupRuns = 0;
    for (const c of exactCounts.values()) {
      if (c > 1) exactDupRuns += c - 1;
    }
    const dupCount = Number(data?.duplicate_count) || exactDupRuns;
    const similarCount = Number(data?.similar_count ?? 0);
    const truncCount = Number(data?.truncated_count ?? 0);
    const slowCount = statements.filter((q) => elapsed(q) >= threshold).length;
    let nPlusOneCount = 0;
    for (const group of findNPlusOne(statements).values()) nPlusOneCount += group.count;

    return `
      <div class="q-summary">
        <div class="q-summary-left">
          <span><strong>${esc(count)}</strong> ${count === 1 ? "statement" : "statements"}</span>
          <span class="sep">·</span>
          <span>Total SQL: <strong class="mono">${formatMs(data?.total_ms)}</strong></span>
          ${
            dupCount > 0
              ? `<span class="sep">·</span><button type="button" class="badge-btn ${state.duplicatesOnly ? "active" : ""}" data-action="toggle-dups" aria-pressed="${state.duplicatesOnly}">${esc(dupCount)} ${dupCount === 1 ? "duplicate" : "duplicates"}</button>`
              : ""
          }
          ${
            nPlusOneCount > 0
              ? `<span class="sep">·</span><button type="button" class="badge-btn err ${state.nPlusOneOnly ? "active" : ""}" data-action="toggle-n1" aria-pressed="${state.nPlusOneOnly}">${esc(nPlusOneCount)} N+1 queries</button>`
              : ""
          }
          ${
            slowCount > 0
              ? `<span class="sep">·</span><button type="button" class="badge-btn err ${state.slowOnly ? "active" : ""}" data-action="toggle-slow" aria-pressed="${state.slowOnly}">${esc(slowCount)} slow (≥${esc(threshold)}ms)</button>`
              : ""
          }
          ${
            similarCount > 0
              ? `<span class="sep">·</span><span class="badge">${esc(similarCount)} similar</span>`
              : ""
          }
          ${renderTruncatedBadge(truncCount)}
        </div>
        <div class="q-summary-right">
          <button type="button" class="icon-btn ${state.sqlPretty ? "active" : ""}" data-action="toggle-sql-pretty" aria-pressed="${state.sqlPretty}" title="Toggle SQL pretty-print formatting">Pretty</button>
          <input class="filter-input" data-action="filter-queries" type="search" placeholder="Filter SQL or file…" value="${esc(state.queryFilter)}" aria-label="Filter queries" />
        </div>
      </div>
      <div class="q-list" id="q-list">${renderQueryRows(data, detail)}</div>`;
  }

  // Route

  function renderAllRoutesRows(currentRoute) {
    const entry = state.allRoutes;
    if (!entry || entry.loading) {
      return '<div class="empty">Loading registered routes…</div>';
    }
    if (entry.error) {
      return `<div class="err-box">${esc(entry.error)} <button type="button" class="copy-btn" data-action="retry-routes">Retry</button></div>`;
    }
    const routes = Array.isArray(entry.routes) ? entry.routes : [];
    if (!routes.length) {
      return '<div class="empty">No registered routes reported by the application.</div>';
    }
    const needle = state.routesFilter.trim().toLowerCase();
    const filtered = routes.filter((r) => {
      if (!needle) return true;
      const methods = Array.isArray(r.methods) ? r.methods.join(" ") : String(r.method || "");
      const mw = Array.isArray(r.middleware) ? r.middleware.join(" ") : "";
      return (
        methods.toLowerCase().includes(needle) ||
        String(r.uri || "")
          .toLowerCase()
          .includes(needle) ||
        String(r.domain || "")
          .toLowerCase()
          .includes(needle) ||
        String(r.handler || "")
          .toLowerCase()
          .includes(needle) ||
        mw.toLowerCase().includes(needle)
      );
    });
    if (!filtered.length) {
      return '<div class="empty">No routes match the current filter.</div>';
    }
    const visible = filtered.slice(0, MAX_RENDERED_ROUTES);
    const currentMethod = currentRoute?.method ? String(currentRoute.method).toUpperCase() : "";
    const rowsHtml = visible
      .map((r) => {
        const methods = Array.isArray(r.methods) ? r.methods : r.method ? [String(r.method)] : [];
        const upperMethods = methods.map((m) => String(m).toUpperCase());
        const methodMatches =
          !currentMethod || !upperMethods.length || upperMethods.includes(currentMethod);
        const mw = Array.isArray(r.middleware) ? r.middleware : [];
        const isCurrent =
          Boolean(currentRoute?.uri) &&
          r.uri === currentRoute.uri &&
          methodMatches &&
          (!currentRoute.domain || r.domain === currentRoute.domain) &&
          (!currentRoute.handler || r.handler === currentRoute.handler);
        const methodsHtml = methods
          .map((m) => `<span class="badge info mono">${esc(m)}</span>`)
          .join(" ");
        const mwHtml = mw.length
          ? `<div class="chip-list">${mw.map((m) => `<span class="badge mono">${esc(m)}</span>`).join("")}</div>`
          : '<span class="muted">—</span>';
        return `<tr class="${isCurrent ? "route-current" : ""}">
          <td>${methodsHtml || "—"}</td>
          <td class="mono">${esc(r.uri || "—")}</td>
          <td class="mono">${esc(r.domain || "—")}</td>
          <td class="mono">${esc(r.handler || "—")}</td>
          <td>${mwHtml}</td>
        </tr>`;
      })
      .join("");

    const footer = renderTruncationBanner(visible.length, filtered.length, "routes");

    return `<div class="table-wrap"><table class="data-table">
      <thead><tr><th>Methods</th><th>URI</th><th>Domain</th><th>Handler</th><th>Middleware</th></tr></thead>
      <tbody>${rowsHtml}</tbody>
    </table></div>${footer}`;
  }

  function renderRoute(data) {
    const params =
      Array.isArray(data?.params) && data.params.length
        ? data.params.map(([k, v]) => `${esc(k)} = ${esc(v)}`).join(", ")
        : "—";
    const inertia = data?.inertia_component
      ? `${esc(data.inertia_component)} (${data.is_inertia ? "XHR" : "initial HTML"})`
      : data?.is_inertia
        ? "Yes (XHR)"
        : "No";
    const middlewareList = Array.isArray(data?.middleware) ? data.middleware : [];
    const middlewareHtml = middlewareList.length
      ? `<div class="chip-list">${middlewareList.map((m) => `<span class="badge mono">${esc(m)}</span>`).join("")}</div>`
      : "—";

    const rows = [
      ["Method", esc(data?.method)],
      ["Path", `${esc(data?.path)}${data?.query_string ? `?${esc(data.query_string)}` : ""}`],
      [
        "Status",
        `<span class="badge ${statusTone(data?.status)} mono">${esc(data?.status)}</span>`,
      ],
      ["Route URI", esc(data?.uri || "—")],
    ];
    if (data?.domain) {
      rows.push(["Domain", esc(data.domain)]);
    }
    rows.push(
      ["Handler", esc(data?.handler || "—")],
      ["Middleware", middlewareHtml],
      ["Route Params", params],
      ["Inertia", inertia],
    );

    const routeCount = Array.isArray(state.allRoutes?.routes)
      ? ` (${state.allRoutes.routes.length})`
      : "";

    const allRoutesSection = state.showAllRoutes
      ? `<div class="routes-browser">
          <div class="q-summary">
            <div class="q-summary-left"><span class="section-title">Registered Routes<span id="routes-count">${esc(routeCount)}</span></span></div>
            <input class="filter-input" data-action="filter-routes" type="search" placeholder="Filter method, URI, handler…" value="${esc(state.routesFilter)}" aria-label="Filter registered routes" />
          </div>
          <div id="routes-list">${renderAllRoutesRows(data)}</div>
        </div>`
      : "";

    return `
      <div class="route-actions">
        <button type="button" class="icon-btn ${state.showAllRoutes ? "active" : ""}" data-action="toggle-all-routes" aria-pressed="${state.showAllRoutes}">${state.showAllRoutes ? "Hide All Routes" : "Browse All Routes"}</button>
      </div>
      ${renderKvTable(kvRowsHtml(rows))}
      ${allRoutesSection}`;
  }

  // Request

  function renderRequest(data) {
    const redirectInHistory = Boolean(
      data?.redirect_from && state.summaries.some((r) => r.id === data.redirect_from),
    );
    const redirectFromHtml = data?.redirect_from
      ? `<div class="redirect-banner">
          <span>← Redirected from <strong class="mono">${esc(data.redirect_from_label || data.redirect_from)}</strong></span>
          <div class="redirect-actions">
            ${
              redirectInHistory
                ? `<button type="button" class="copy-btn" data-action="select-request" data-id="${esc(data.redirect_from)}">Inspect redirect</button><button type="button" class="copy-btn" data-action="copy-chain-ai" title="Copy redirect chain diagnostic report for AI" aria-live="polite">Copy Chain AI</button>`
                : '<button type="button" class="copy-btn" disabled title="Redirect request is no longer in history">Inspect redirect</button>'
            }
          </div>
        </div>`
      : "";
    const redirectToHtml = data?.redirect_to
      ? `<div class="redirect-banner redirect-out">
          <span>→ Redirected to <strong class="mono">${esc(data.redirect_to)}</strong></span>
        </div>`
      : "";

    const respBytes = Number(data?.response_bytes) || 0;
    const respType = data?.response_content_type || "";
    const metaBarHtml = `<div class="q-summary">
            <div class="q-summary-left">
              ${respBytes > 0 ? `<span>Response Size: <strong class="mono">${esc(formatBytes(respBytes))}</strong></span>` : ""}
              ${respBytes > 0 && respType ? '<span class="sep">·</span>' : ""}
              ${respType ? `<span>Content-Type: <strong class="mono">${esc(respType)}</strong></span>` : ""}
              ${!respBytes && !respType ? '<span class="muted">HTTP Request</span>' : ""}
            </div>
            <div class="q-summary-right">
              <button type="button" class="copy-btn" data-action="copy-curl" title="Copy redacted cURL command" aria-live="polite">Copy cURL</button>
            </div>
          </div>`;

    const queryEntries = queryParamEntries(data?.query_params);
    const queryParamsHtml = queryEntries.length
      ? renderSection("Query Parameters", renderValueKvTable(queryEntries))
      : "";

    const hasInput = !isEmptyValue(data?.input);
    const inputHtml = hasInput
      ? renderSection("Request Input", renderObjectOrJson(data.input))
      : "";

    const hasPreview =
      data?.response_preview !== null &&
      data?.response_preview !== undefined &&
      data?.response_preview !== "";
    const previewHtml = hasPreview
      ? `<div class="req-section">${renderDetailsBox("Response Preview", renderJsonBlock(data.response_preview), { open: true })}</div>`
      : "";

    return `
      ${redirectFromHtml}
      ${redirectToHtml}
      ${metaBarHtml}
      ${queryParamsHtml}
      ${inputHtml}
      ${previewHtml}
      <div class="split">
        <div>
          <div class="section-title">Request Headers</div>
          ${renderKvTable(kvRowsHtml(headerRows(data?.request_headers), true))}
        </div>
        <div>
          <div class="section-title">Response Headers</div>
          ${renderKvTable(kvRowsHtml(headerRows(data?.response_headers), true))}
        </div>
      </div>`;
  }

  // Messages

  function matchesMessageFilter(m, needle) {
    if (!needle) return true;
    const fields = objectEntries(m?.fields);
    const context = objectEntries(m?.context);
    return (
      String(m?.message ?? "")
        .toLowerCase()
        .includes(needle) ||
      String(m?.level ?? "")
        .toLowerCase()
        .includes(needle) ||
      String(m?.target ?? "")
        .toLowerCase()
        .includes(needle) ||
      String(m?.location ?? "")
        .toLowerCase()
        .includes(needle) ||
      fields.some(
        ([k, v]) =>
          k.toLowerCase().includes(needle) ||
          String(v ?? "")
            .toLowerCase()
            .includes(needle),
      ) ||
      context.some(
        ([k, v]) =>
          k.toLowerCase().includes(needle) ||
          String(v ?? "")
            .toLowerCase()
            .includes(needle),
      )
    );
  }

  function renderMessageRows(data) {
    const messages = Array.isArray(data) ? data : Array.isArray(data?.items) ? data.items : [];
    const needle = state.messageFilter.trim().toLowerCase();
    const filtered = messages.filter((m) => matchesMessageFilter(m, needle));

    if (!filtered.length) {
      return '<div class="empty">No messages match the current filter.</div>';
    }

    const visible = filtered.slice(0, MAX_RENDERED_MESSAGES);

    const rows = visible
      .map((m) => {
        const level = m?.level || "info";
        const tone = messageTone(level);
        const rowTone = level === "error" ? "msg-row-err" : level === "warn" ? "msg-row-warn" : "";
        const text = String(m?.message ?? "");
        const fieldEntries = objectEntries(m?.fields);
        const contextEntries = objectEntries(m?.context);
        const chipsHtml =
          fieldEntries.length || contextEntries.length
            ? `<div class="msg-fields">${fieldEntries
                .map(
                  ([k, v]) =>
                    `<span class="msg-field"><span class="msg-field-key">${esc(k)}=</span>${esc(v)}</span>`,
                )
                .join("")}${contextEntries
                .map(
                  ([k, v]) =>
                    `<span class="msg-field msg-ctx" title="Laravel Context"><span class="msg-field-key">ctx.${esc(k)}=</span>${esc(v)}</span>`,
                )
                .join("")}</div>`
            : "";
        const metaParts = [];
        if (m?.target) metaParts.push(`<span class="badge mono">${esc(m.target)}</span>`);
        if (typeof m?.offset_ms === "number") {
          metaParts.push(`<span class="badge mono">+${formatMs(m.offset_ms)}</span>`);
        }
        const locHtml = m?.location
          ? `<div class="msg-loc mono">${renderLocation(m.location)}</div>`
          : "";
        return `
          <div class="q-row ${rowTone}">
            <div class="q-top">
              <span class="badge ${tone}">${esc(level)}</span>
              ${text ? `<span class="msg-text">${esc(text)}</span>` : '<span class="msg-text msg-empty-text"></span>'}
              ${metaParts.length ? `<div class="q-meta">${metaParts.join("")}</div>` : ""}
            </div>
            ${chipsHtml}
            ${locHtml}
          </div>`;
      })
      .join("");

    return rows + renderTruncationBanner(visible.length, filtered.length, "matching messages");
  }

  function renderMessages(data) {
    const messages = Array.isArray(data) ? data : Array.isArray(data?.items) ? data.items : [];
    const truncated = Number(data?.truncated_count) || 0;
    if (!messages.length) {
      return '<div class="empty">No messages logged. Emit <code>tracing::info!("...")</code> in a handler.</div>';
    }
    const errCount = messages.filter((m) => m?.level === "error").length;
    const warnCount = messages.filter((m) => m?.level === "warn").length;
    return `
      <div class="q-summary">
        <div class="q-summary-left">
          <span><strong>${esc(messages.length)}</strong> ${messages.length === 1 ? "message" : "messages"}</span>
          ${
            errCount > 0
              ? `<span class="sep">·</span><span class="badge err">${esc(errCount)} ${errCount === 1 ? "error" : "errors"}</span>`
              : ""
          }
          ${
            warnCount > 0
              ? `<span class="sep">·</span><span class="badge warn">${esc(warnCount)} ${warnCount === 1 ? "warning" : "warnings"}</span>`
              : ""
          }
          ${renderTruncatedBadge(truncated)}
        </div>
        <input class="filter-input" data-action="filter-messages" type="search" placeholder="Filter messages, target, or fields…" value="${esc(state.messageFilter)}" aria-label="Filter messages" />
      </div>
      <div class="q-list" id="msg-list">${renderMessageRows(data)}</div>`;
  }

  // Timeline

  function timelineOpTone(op) {
    const upper = String(op || "").toUpperCase();
    if (upper === "INSERT") return "insert";
    if (upper === "UPDATE") return "update";
    if (upper === "DELETE") return "delete";
    if (upper === "TX") return "tx";
    return "select";
  }

  function summarizeSqlFallback(rawSql) {
    const stripped = String(rawSql || "")
      .replace(/^\s*(?:\/\*[\s\S]*?\*\/\s*|--[^\n]*(?:\n|$)\s*|#[^\n]*(?:\n|$)\s*)+/g, "")
      .trim();
    if (!stripped) return { op: "SQL", label: "SQL query" };
    const clean = stripped.replace(/^\(+/, "").trim();
    const first = (clean.split(/[\s;(]+/)[0] || "SQL").toUpperCase();
    if (first === "SELECT") {
      const m = clean.match(/\bfrom\s+(?:only\s+)?([`"[\w.]+)/i);
      const tbl = m ? m[1].replace(/[`"[\]]/g, "") : "";
      return { op: "SELECT", label: tbl ? `SELECT ${tbl}` : truncateStr(stripped, 56) };
    }
    if (first === "INSERT" || first === "REPLACE") {
      const m = clean.match(/\binto\s+([`"[\w.]+)/i);
      const tbl = m ? m[1].replace(/[`"[\]]/g, "") : "";
      return { op: "INSERT", label: tbl ? `${first} ${tbl}` : truncateStr(stripped, 56) };
    }
    if (first === "UPDATE") {
      const m = clean.match(
        /^update\s+(?:(?:low_priority|quick|ignore|only)\s+|or\s+\w+\s+)*([`"[\w.]+)/i,
      );
      const tbl = m ? m[1].replace(/[`"[\]]/g, "") : "";
      return { op: "UPDATE", label: tbl ? `UPDATE ${tbl}` : truncateStr(stripped, 56) };
    }
    if (first === "DELETE") {
      const m = clean.match(/\bfrom\s+(?:only\s+)?([`"[\w.]+)/i);
      const tbl = m ? m[1].replace(/[`"[\]]/g, "") : "";
      return { op: "DELETE", label: tbl ? `DELETE ${tbl}` : truncateStr(stripped, 56) };
    }
    if (["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT", "RELEASE"].includes(first)) {
      return { op: "TX", label: first };
    }
    if (first === "PRAGMA" || first === "EXPLAIN") {
      return { op: first, label: truncateStr(stripped, 56) };
    }
    if (["CREATE", "ALTER", "DROP"].includes(first)) {
      return { op: "DDL", label: truncateStr(stripped, 56) };
    }
    return { op: "SQL", label: truncateStr(stripped, 56) };
  }

  function getMessageItems(detail) {
    const msgsCol = detail?.collectors?.find((c) => c.id === "messages");
    if (Array.isArray(msgsCol?.data)) return msgsCol.data;
    if (Array.isArray(msgsCol?.data?.items)) return msgsCol.data.items;
    return [];
  }

  function resolveTimelineQuery(ev, detail) {
    const queriesCol = detail?.collectors?.find((c) => c.id === "queries");
    const stmt =
      Number.isInteger(ev?.query_index) && ev.query_index >= 0
        ? queriesCol?.data?.statements?.[ev.query_index] || null
        : null;
    return {
      sql: stmt?.sql ?? ev?.sql ?? ev?.label ?? "",
      bindings: Array.isArray(stmt?.bindings) ? stmt.bindings : null,
      bindingsCount: Array.isArray(stmt?.bindings)
        ? stmt.bindings.length
        : Number(ev?.bindings_count) || 0,
      connection: stmt?.connection ?? ev?.connection ?? "",
      driver: stmt?.driver ?? ev?.driver ?? "",
      location: stmt?.location ?? ev?.location ?? "",
      joinedTransaction: Boolean(stmt?.joined_transaction ?? ev?.joined_transaction),
      read: Boolean(stmt?.read ?? ev?.read),
    };
  }

  function resolveTimelineMessageItem(ev, detail) {
    const items = getMessageItems(detail);
    return Number.isInteger(ev?.message_index) && ev.message_index >= 0
      ? items[ev.message_index] || null
      : null;
  }

  function resolveTimelineMessage(ev, detail) {
    const item = resolveTimelineMessageItem(ev, detail);
    return String(item?.message ?? ev?.label ?? "");
  }

  function resolveTimelineSpanLabel(ev, detail) {
    if (ev?.source === "tracing") {
      return String(ev?.label ?? "");
    }
    const tlCol = detail?.collectors?.find((c) => c.id === "timeline");
    const spans = Array.isArray(tlCol?.data?.spans) ? tlCol.data.spans : [];
    const span =
      Number.isInteger(ev?.span_index) && ev.span_index >= 0 ? spans[ev.span_index] || null : null;
    return String(span?.label ?? ev?.label ?? "");
  }

  function resolveTimelineCache(ev, detail) {
    const col = detail?.collectors?.find((c) => c.id === "cache");
    const items = Array.isArray(col?.data?.events) ? col.data.events : [];
    const item =
      Number.isInteger(ev?.cache_index) && ev.cache_index >= 0
        ? items[ev.cache_index] || null
        : null;
    return {
      operation: item?.operation ?? ev?.operation ?? "hit",
      store: item?.store ?? ev?.store ?? "",
      key: item?.key ?? "",
      ttl_seconds: item?.ttl_seconds ?? null,
    };
  }

  function resolveTimelineHttp(ev, detail) {
    const col = detail?.collectors?.find((c) => c.id === "http_client");
    const items = Array.isArray(col?.data?.requests) ? col.data.requests : [];
    const item =
      Number.isInteger(ev?.http_index) && ev.http_index >= 0 ? items[ev.http_index] || null : null;
    return {
      method: item?.method ?? ev?.method ?? "GET",
      url: item?.url ?? ev?.label ?? "",
      status: item?.status ?? ev?.status ?? null,
      error: item?.error ?? ev?.error ?? null,
    };
  }

  function resolveTimelineView(ev, detail) {
    const col = detail?.collectors?.find((c) => c.id === "views");
    const items = Array.isArray(col?.data?.templates) ? col.data.templates : [];
    const item =
      Number.isInteger(ev?.view_index) && ev.view_index >= 0 ? items[ev.view_index] || null : null;
    return {
      name: item?.name ?? ev?.label ?? "",
      engine: item?.engine ?? ev?.engine ?? "",
    };
  }

  function resolveTimelineException(ev, detail) {
    const col = detail?.collectors?.find((c) => c.id === "exceptions");
    const items = Array.isArray(col?.data?.items) ? col.data.items : [];
    const item =
      Number.isInteger(ev?.exception_index) && ev.exception_index >= 0
        ? items[ev.exception_index] || null
        : null;
    return {
      error_type: item?.error_type ?? ev?.error_type ?? "Error",
      message: item?.message ?? ev?.label ?? "",
      status: item?.status ?? ev?.status ?? 500,
      location: item?.location ?? "",
      chain: Array.isArray(item?.chain) ? item.chain : [],
    };
  }

  function timelineShortLabel(ev, resolvedSql) {
    const raw = String(ev?.label || "");
    if (ev?.kind === "query" && ev?.op) {
      const upperOp = String(ev.op).toUpperCase();
      const prefix = `${upperOp} `;
      const target =
        raw.toUpperCase().startsWith(prefix) && raw.length > prefix.length
          ? raw.slice(prefix.length)
          : raw;
      const sqlText = String(resolvedSql ?? ev.sql ?? "");
      if (
        upperOp === "SELECT" &&
        /^\s*(?:\/\*[\s\S]*?\*\/\s*|--[^\n]*\n\s*|#[^\n]*\n\s*)*select\s+(?:distinct\s+)?count\s*\(/i.test(
          sqlText,
        )
      ) {
        return `${target} (count)`;
      }
      return target || "SQL";
    }
    if (ev?.kind === "message") return raw || "(empty message)";
    if (ev?.kind === "span") return raw || "span";
    if (ev?.kind === "cache") return raw || "cache";
    if (ev?.kind === "http") return raw || "HTTP";
    if (ev?.kind === "view") return raw || "view";
    if (ev?.kind === "exception") return raw || ev?.error_type || "exception";
    return raw || "SQL";
  }

  function computeMergedWallMs(intervals) {
    if (!intervals.length) return 0;
    const sorted = [...intervals].sort((a, b) => a[0] - b[0]);
    let total = 0;
    let [curStart, curEnd] = sorted[0];
    for (let i = 1; i < sorted.length; i += 1) {
      const [s, e] = sorted[i];
      if (s <= curEnd) {
        if (e > curEnd) curEnd = e;
      } else {
        total += curEnd - curStart;
        curStart = s;
        curEnd = e;
      }
    }
    return total + (curEnd - curStart);
  }

  function normalizeTimelineEvents(data, detail) {
    if (Array.isArray(data?.events)) {
      return data.events.map((ev, i) => ({
        ...ev,
        order: typeof ev?.order === "number" && Number.isFinite(ev.order) ? ev.order : i + 1,
      }));
    }

    const raw = [];
    const spans = Array.isArray(data?.spans) ? data.spans : [];
    spans.forEach((s, idx) => {
      const start = Number(s?.start_ms) || 0;
      const dur = Number(s?.duration_ms) || 0;
      raw.push({
        kind: "span",
        span_index: idx,
        label: s?.label || "span",
        start_ms: start,
        duration_ms: dur,
        end_ms: start + dur,
        _rank: 0,
        _src: idx,
      });
    });

    const queriesCol = detail?.collectors?.find((c) => c.id === "queries");
    const statements = Array.isArray(queriesCol?.data?.statements)
      ? queriesCol.data.statements
      : [];
    const exactCounts = new Map();
    const sqlCounts = new Map();
    for (const q of statements) {
      const key = queryKey(q);
      if (key !== null) exactCounts.set(key, (exactCounts.get(key) || 0) + 1);
      const sqlKey = String(q?.sql ?? "");
      sqlCounts.set(sqlKey, (sqlCounts.get(sqlKey) || 0) + 1);
    }

    const queryIntervals = statements
      .map((q, idx) => {
        const s = Number(q?.offset_ms) || 0;
        const d = Number(q?.elapsed_ms) || 0;
        return [s, s + d, idx];
      })
      .sort((a, b) => a[0] - b[0] || a[1] - b[1]);
    const parallelSet = new Set();
    if (queryIntervals.length >= 2) {
      let maxEnd = queryIntervals[0][1];
      let maxIdx = queryIntervals[0][2];
      for (let i = 1; i < queryIntervals.length; i += 1) {
        const [s, e, idx] = queryIntervals[i];
        if (s < maxEnd) {
          parallelSet.add(idx);
          parallelSet.add(maxIdx);
        }
        if (e > maxEnd) {
          maxEnd = e;
          maxIdx = idx;
        }
      }
    }

    statements.forEach((q, idx) => {
      const start = Number(q?.offset_ms) || 0;
      const dur = Number(q?.elapsed_ms) || 0;
      const sql = String(q?.sql || "").trim();
      const summary = summarizeSqlFallback(sql);
      const key = queryKey(q);
      raw.push({
        kind: "query",
        op: summary.op,
        query_index: idx,
        label: summary.label,
        sql,
        start_ms: start,
        duration_ms: dur,
        end_ms: start + dur,
        connection: q?.connection,
        driver: q?.driver,
        location: q?.location,
        bindings_count: Array.isArray(q?.bindings) ? q.bindings.length : 0,
        duplicate: key !== null && (exactCounts.get(key) || 0) > 1,
        repeat_count: sqlCounts.get(String(q?.sql ?? "")) || 1,
        parallel: parallelSet.has(idx),
        joined_transaction: Boolean(q?.joined_transaction),
        read: Boolean(q?.read),
        _rank: 1,
        _src: idx,
      });
    });

    const msgItems = getMessageItems(detail);
    msgItems.forEach((m, idx) => {
      const start = Number(m?.offset_ms) || 0;
      raw.push({
        kind: "message",
        message_index: idx,
        level: m?.level || "info",
        label: m?.message || "",
        start_ms: start,
        duration_ms: 0,
        end_ms: start,
        _rank: 2,
        _src: idx,
      });
    });

    raw.sort(
      (a, b) =>
        a.start_ms - b.start_ms ||
        a._rank - b._rank ||
        (a._rank === 0 ? b.duration_ms - a.duration_ms || b._src - a._src : a._src - b._src),
    );

    const activeSpans = [];
    return raw.map((ev, i) => {
      for (let j = activeSpans.length - 1; j >= 0; j -= 1) {
        if (activeSpans[j].end <= ev.start_ms) activeSpans.splice(j, 1);
      }
      let depth = 0;
      for (let j = activeSpans.length - 1; j >= 0; j -= 1) {
        if (ev.end_ms <= activeSpans[j].end + 0.001) {
          depth = activeSpans[j].depth + 1;
          break;
        }
      }
      if (ev.kind === "span" && ev.duration_ms > 0) {
        activeSpans.push({ end: ev.end_ms, depth });
      }
      const { _rank, _src, ...rest } = ev;
      return { ...rest, order: i + 1, depth };
    });
  }

  function computeTimelineContext(data, detail) {
    const parsedTotal = Number(data?.total_ms);
    const rawTotal = Number.isFinite(parsedTotal) && parsedTotal > 0 ? parsedTotal : 0;
    const allEvents = normalizeTimelineEvents(data, detail);
    const maxEventEnd = allEvents.reduce((max, ev) => {
      const end = Number(
        ev?.end_ms ?? (Number(ev?.start_ms) || 0) + (Number(ev?.duration_ms) || 0),
      );
      return Math.max(max, Number.isFinite(end) ? end : 0);
    }, 0);
    const hasPositiveScale = Math.max(rawTotal, maxEventEnd) > 0;
    const axisTotal = hasPositiveScale ? Math.max(rawTotal, maxEventEnd) : 1;
    const sqlSumMs = Number(data?.sql_ms) || 0;
    const sqlWallMs =
      typeof data?.sql_wall_ms === "number" && Number.isFinite(data.sql_wall_ms)
        ? data.sql_wall_ms
        : Math.min(rawTotal, sqlSumMs);
    const appMs =
      typeof data?.app_ms === "number" && Number.isFinite(data.app_ms)
        ? data.app_ms
        : Math.max(0, rawTotal - sqlWallMs);
    const sqlSharePct = rawTotal > 0 ? clampPct((sqlWallMs / rawTotal) * 100) : 0;
    const appSharePct = rawTotal > 0 ? clampPct((appMs / rawTotal) * 100) : 0;

    const queryEvents = allEvents.filter((e) => e.kind === "query");
    const spanEvents = allEvents.filter((e) => e.kind === "span");
    const msgEvents = allEvents.filter((e) => e.kind === "message");
    const cacheEvents = allEvents.filter((e) => e.kind === "cache");
    const httpEvents = allEvents.filter((e) => e.kind === "http");
    const viewEvents = allEvents.filter((e) => e.kind === "view");
    const exceptionEvents = allEvents.filter((e) => e.kind === "exception");

    // Compute inter-query gaps strictly over query intervals so enclosing spans
    // do not advance prevEnd and hide idle/app gaps between child queries.
    const gapByOrder = new Map();
    let prevQueryEnd = 0;
    for (const ev of queryEvents) {
      const start = Number(ev.start_ms) || 0;
      const end = Number(ev.end_ms ?? start + (Number(ev.duration_ms) || 0)) || start;
      gapByOrder.set(ev.order, Math.max(0, start - prevQueryEnd));
      if (end > prevQueryEnd) prevQueryEnd = end;
    }

    const queryOrderByOrder = new Map();
    for (let i = 0; i < queryEvents.length; i += 1) {
      queryOrderByOrder.set(queryEvents[i].order, i + 1);
    }

    const queriesCol = detail?.collectors?.find((c) => c.id === "queries");
    const threshold = slowThresholdMs(queriesCol?.data);
    const slowOrders = new Set();
    let slowestQuery = null;
    for (const ev of queryEvents) {
      const dur = Number(ev.duration_ms) || 0;
      if (!slowestQuery || dur > (Number(slowestQuery.duration_ms) || 0)) {
        slowestQuery = ev;
      }
      const isAbsoluteSlow = dur >= threshold;
      const isDominant =
        queryEvents.length >= 2 &&
        rawTotal >= 1 &&
        dur >= 1 &&
        dur >= rawTotal * DOMINANT_QUERY_SHARE;
      if (isAbsoluteSlow || isDominant) {
        slowOrders.add(ev.order);
      }
    }

    return {
      rawTotal,
      maxEventEnd,
      hasPositiveScale,
      axisTotal,
      sqlSumMs,
      sqlWallMs,
      appMs,
      sqlSharePct,
      appSharePct,
      allEvents,
      queryEvents,
      spanEvents,
      msgEvents,
      cacheEvents,
      httpEvents,
      viewEvents,
      exceptionEvents,
      gapByOrder,
      queryOrderByOrder,
      slowOrders,
      slowestQuery,
    };
  }

  function coalesceOverviewSegments(items, axisTotal, toneFn, noun = "events") {
    if (!items.length) return [];
    const mapped = items.map((item) => {
      const durMs = Number(item.duration_ms) || 0;
      const rawLeft = clampPct(((Number(item.start_ms) || 0) / axisTotal) * 100);
      const left = Math.min(rawLeft, 99.4);
      const rawWidth = (durMs / axisTotal) * 100;
      const width = Math.min(100 - left, Math.max(0.6, rawWidth));
      return {
        left,
        right: Math.min(100, left + width),
        tone: toneFn(item),
        count: 1,
        title: `#${item.order} ${item.label || item.kind || "event"} (${formatMs(durMs)})`,
      };
    });

    if (mapped.length <= TIMELINE_COALESCE_THRESHOLD) return mapped;

    const merged = [mapped[0]];
    for (let i = 1; i < mapped.length; i += 1) {
      const cur = mapped[i];
      const prev = merged[merged.length - 1];
      if (cur.tone === prev.tone && cur.left <= prev.right + 0.35) {
        prev.right = Math.max(prev.right, cur.right);
        prev.count += 1;
        prev.title = `${prev.count} ${noun} (${prev.left.toFixed(0)}%–${prev.right.toFixed(0)}%)`;
      } else {
        merged.push(cur);
      }
    }
    return merged;
  }

  function renderTimelineDetail(ev, ctx, detail) {
    const totalMs = ctx.rawTotal || ctx.axisTotal;
    const startMs = Number(ev.start_ms) || 0;
    const durMs = Number(ev.duration_ms) || 0;
    const endMs = Number(ev.end_ms ?? startMs + durMs) || startMs;
    const sharePct = totalMs > 0 ? Math.min(100, (durMs / totalMs) * 100) : 0;
    const detailId = `tl-detail-${esc(ev.order)}`;

    if (ev.kind === "query") {
      const resolved = resolveTimelineQuery(ev, detail);
      const hasQueriesTab = Boolean(detail?.collectors?.some((c) => c.id === "queries"));
      const gapBeforeMs = ctx.gapByOrder.get(ev.order) || 0;
      const repeatCount = Number(ev.repeat_count) || 1;
      const isSlow = ctx.slowOrders.has(ev.order);
      const bindingsHtml = renderBindingsHtml(resolved.bindings, "tl-bindings");

      const meta = [
        `<span class="badge mono">Order #${esc(ev.order)}</span>`,
        `<span class="badge mono">Start +${formatMs(startMs)}</span>`,
        `<span class="badge mono">Duration ${formatMs(durMs)} (${sharePct.toFixed(1)}%)</span>`,
        `<span class="badge mono">End +${formatMs(endMs)}</span>`,
        gapBeforeMs > 0.01
          ? `<span class="badge mono">Gap before +${formatMs(gapBeforeMs)}</span>`
          : "",
        resolved.connection || resolved.driver
          ? `<span class="badge">${esc(resolved.connection || "db")}${resolved.driver ? ` · ${esc(resolved.driver)}` : ""}</span>`
          : "",
        resolved.read ? '<span class="badge info">Read</span>' : "",
        !bindingsHtml && resolved.bindingsCount > 0
          ? `<span class="badge mono">${esc(resolved.bindingsCount)} ${resolved.bindingsCount === 1 ? "binding" : "bindings"}</span>`
          : "",
        isSlow ? '<span class="badge err">Slow</span>' : "",
        repeatCount >= N_PLUS_ONE_THRESHOLD
          ? `<span class="badge err">N+1 (${esc(repeatCount)}×)</span>`
          : "",
        ev.duplicate ? '<span class="badge warn">Duplicate</span>' : "",
        ev.parallel ? '<span class="badge info">Parallel</span>' : "",
        resolved.joinedTransaction ? '<span class="badge info">In transaction</span>' : "",
      ]
        .filter(Boolean)
        .join("");

      return `
        <div class="tl-detail" id="${detailId}">
          <div class="tl-detail-top">
            <code class="q-sql" tabindex="0">${highlightSql(resolved.sql, resolved.driver)}</code>
            <div class="tl-detail-actions">
              <button type="button" class="copy-btn" data-action="tl-copy-sql" data-tl-order="${esc(ev.order)}">Copy SQL</button>
              ${
                hasQueriesTab && Number.isInteger(ev.query_index) && ev.query_index >= 0
                  ? `<button type="button" class="copy-btn" data-action="tl-jump-query" data-q-idx="${esc(ev.query_index)}">View in Queries</button>`
                  : ""
              }
            </div>
          </div>
          ${bindingsHtml}
          <div class="tl-detail-meta">${meta}</div>
          ${resolved.location ? `<div class="tl-detail-loc mono">${renderLocation(resolved.location)}</div>` : ""}
        </div>`;
    }

    if (ev.kind === "span") {
      const fullSpanLabel = resolveTimelineSpanLabel(ev, detail);
      const innerQueries = [];
      for (const other of ctx.queryEvents) {
        const s = Number(other.start_ms) || 0;
        const e = Number(other.end_ms ?? s + (Number(other.duration_ms) || 0)) || s;
        if (s >= startMs - 0.01 && e <= endMs + 0.01) innerQueries.push(other);
      }

      const innerSumMs = innerQueries.reduce((acc, q) => acc + (Number(q.duration_ms) || 0), 0);
      const innerWallMs = computeMergedWallMs(
        innerQueries.map((q) => {
          const s = Math.max(startMs, Number(q.start_ms) || 0);
          const e = Math.min(endMs, Number(q.end_ms ?? s + (Number(q.duration_ms) || 0)) || s);
          return [s, Math.max(s, e)];
        }),
      );
      const selfMs = Math.max(0, durMs - innerWallMs);
      const sqlBreakdown =
        innerSumMs > innerWallMs + 0.05
          ? `${formatMs(innerWallMs)} wall · ${formatMs(innerSumMs)} sum`
          : formatMs(innerSumMs);

      const meta = [
        ev.source === "tracing" ? '<span class="badge info">tracing</span>' : "",
        ev.target ? `<span class="badge mono">${esc(ev.target)}</span>` : "",
        `<span class="badge mono">Order #${esc(ev.order)}</span>`,
        `<span class="badge mono">Start +${formatMs(startMs)}</span>`,
        `<span class="badge mono">Duration ${formatMs(durMs)} (${sharePct.toFixed(1)}%)</span>`,
        `<span class="badge mono">End +${formatMs(endMs)}</span>`,
        innerQueries.length
          ? `<span class="badge mono">${esc(innerQueries.length)} ${innerQueries.length === 1 ? "query" : "queries"} (${sqlBreakdown})</span>`
          : "",
        innerQueries.length ? `<span class="badge mono">Self ${formatMs(selfMs)}</span>` : "",
      ]
        .filter(Boolean)
        .join("");
      return `
        <div class="tl-detail" id="${detailId}">
          ${fullSpanLabel ? `<div class="tl-detail-msg mono">${esc(fullSpanLabel)}</div>` : ""}
          <div class="tl-detail-meta">${meta}</div>
        </div>`;
    }

    if (ev.kind === "cache") {
      const resolved = resolveTimelineCache(ev, detail);
      const op = String(resolved.operation || "hit").toUpperCase();
      const tone = cacheOpTone(resolved.operation);
      const badgeTone = tone === "muted" ? "" : tone;
      const meta = [
        `<span class="badge ${badgeTone}">${esc(op)}</span>`,
        resolved.store ? `<span class="badge mono">${esc(resolved.store)}</span>` : "",
        resolved.ttl_seconds != null
          ? `<span class="badge mono">TTL ${esc(resolved.ttl_seconds)}s</span>`
          : "",
        `<span class="badge mono">Order #${esc(ev.order)}</span>`,
        `<span class="badge mono">Start +${formatMs(startMs)}</span>`,
        `<span class="badge mono">Duration ${formatMs(durMs)} (${sharePct.toFixed(1)}%)</span>`,
      ]
        .filter(Boolean)
        .join("");
      return `
        <div class="tl-detail" id="${detailId}">
          <div class="tl-detail-msg mono">${esc(resolved.key || ev.label || op)}</div>
          <div class="tl-detail-meta">${meta}</div>
        </div>`;
    }

    if (ev.kind === "http") {
      const resolved = resolveTimelineHttp(ev, detail);
      const hasStatus = typeof resolved.status === "number";
      const meta = [
        `<span class="badge info mono">${esc(resolved.method)}</span>`,
        hasStatus
          ? `<span class="badge ${statusTone(resolved.status)} mono">${esc(resolved.status)}</span>`
          : '<span class="badge err">ERR</span>',
        `<span class="badge mono">Order #${esc(ev.order)}</span>`,
        `<span class="badge mono">Start +${formatMs(startMs)}</span>`,
        `<span class="badge mono">Duration ${formatMs(durMs)} (${sharePct.toFixed(1)}%)</span>`,
      ].join("");
      return `
        <div class="tl-detail" id="${detailId}">
          <div class="tl-detail-msg mono">${esc(resolved.url)}</div>
          <div class="tl-detail-meta">${meta}</div>
          ${resolved.error ? `<div class="err-box http-err mono">${esc(resolved.error)}</div>` : ""}
        </div>`;
    }

    if (ev.kind === "view") {
      const resolved = resolveTimelineView(ev, detail);
      const meta = [
        resolved.engine ? `<span class="badge info">${esc(resolved.engine)}</span>` : "",
        `<span class="badge mono">Order #${esc(ev.order)}</span>`,
        `<span class="badge mono">Start +${formatMs(startMs)}</span>`,
        `<span class="badge mono">Duration ${formatMs(durMs)} (${sharePct.toFixed(1)}%)</span>`,
      ]
        .filter(Boolean)
        .join("");
      return `
        <div class="tl-detail" id="${detailId}">
          <div class="tl-detail-msg mono">${esc(resolved.name || ev.label || "view")}</div>
          <div class="tl-detail-meta">${meta}</div>
        </div>`;
    }

    if (ev.kind === "exception") {
      const resolved = resolveTimelineException(ev, detail);
      const atPct = totalMs > 0 ? Math.min(100, (startMs / totalMs) * 100) : 0;
      return `
        <div class="tl-detail" id="${detailId}">
          <div class="tl-detail-msg">${esc(resolved.message || resolved.error_type)}</div>
          <div class="tl-detail-meta">
            <span class="badge ${statusTone(resolved.status)} mono">${esc(resolved.status)}</span>
            <span class="badge err mono">${esc(resolved.error_type)}</span>
            <span class="badge mono">Order #${esc(ev.order)}</span>
            <span class="badge mono">At +${formatMs(startMs)} (${atPct.toFixed(1)}% of request)</span>
          </div>
          ${resolved.location ? `<div class="tl-detail-loc mono">${renderLocation(resolved.location)}</div>` : ""}
        </div>`;
    }

    const msgItem = resolveTimelineMessageItem(ev, detail);
    const fullMsg = resolveTimelineMessage(ev, detail);
    const levelTone = messageTone(ev.level || "info");
    const atPct = totalMs > 0 ? Math.min(100, (startMs / totalMs) * 100) : 0;
    return `
      <div class="tl-detail" id="${detailId}">
        <div class="tl-detail-msg">${esc(fullMsg || "(empty message)")}</div>
        <div class="tl-detail-meta">
          <span class="badge ${levelTone}">${esc(ev.level || "info")}</span>
          <span class="badge mono">Order #${esc(ev.order)}</span>
          <span class="badge mono">At +${formatMs(startMs)} (${atPct.toFixed(1)}% of request)</span>
        </div>
        ${msgItem?.location ? `<div class="tl-detail-loc mono">${renderLocation(msgItem.location)}</div>` : ""}
      </div>`;
  }

  function renderTimeline(data, detail) {
    const ctx = computeTimelineContext(data, detail);
    const {
      rawTotal,
      hasPositiveScale,
      axisTotal,
      sqlSumMs,
      sqlWallMs,
      appMs,
      sqlSharePct,
      appSharePct,
      allEvents,
      queryEvents,
      spanEvents,
      msgEvents,
      cacheEvents,
      httpEvents,
      viewEvents,
      exceptionEvents,
      queryOrderByOrder,
      slowOrders,
    } = ctx;

    const validFilters = new Set(["all"]);
    if (queryEvents.length) validFilters.add("query");
    if (spanEvents.length) validFilters.add("span");
    if (msgEvents.length) validFilters.add("message");
    if (cacheEvents.length) validFilters.add("cache");
    if (httpEvents.length) validFilters.add("http");
    if (viewEvents.length) validFilters.add("view");
    if (exceptionEvents.length) validFilters.add("exception");
    const activeFilter = validFilters.has(state.timelineFilter) ? state.timelineFilter : "all";

    const visibleEvents = allEvents.filter(
      (ev) => activeFilter === "all" || ev.kind === activeFilter,
    );
    const orderedEvents =
      state.timelineSort === "duration"
        ? [...visibleEvents].sort(
            (a, b) =>
              (Number(b.duration_ms) || 0) - (Number(a.duration_ms) || 0) || a.order - b.order,
          )
        : visibleEvents;

    const renderedEvents = orderedEvents.slice(0, MAX_RENDERED_TIMELINE_EVENTS);

    const truncTotal =
      (Number(data?.truncated_count) || 0) +
      (Number(data?.truncated_queries) || 0) +
      (Number(data?.truncated_messages) || 0) +
      (Number(data?.truncated_tracing_spans) || 0) +
      (Number(data?.truncated_cache_events) || 0) +
      (Number(data?.truncated_http_calls) || 0) +
      (Number(data?.truncated_views) || 0) +
      (Number(data?.truncated_exceptions) || 0);

    const sqlMeta =
      sqlSumMs > sqlWallMs + 0.05
        ? `${formatMs(sqlWallMs)} wall · ${formatMs(sqlSumMs)} sum (${sqlSharePct.toFixed(0)}%)`
        : `${formatMs(sqlSumMs)} (${sqlSharePct.toFixed(0)}%)`;

    const filterBtns = [
      ["all", `All (${allEvents.length})`],
      queryEvents.length ? ["query", `Queries (${queryEvents.length})`] : null,
      spanEvents.length ? ["span", `Spans (${spanEvents.length})`] : null,
      cacheEvents.length ? ["cache", `Cache (${cacheEvents.length})`] : null,
      httpEvents.length ? ["http", `HTTP (${httpEvents.length})`] : null,
      viewEvents.length ? ["view", `Views (${viewEvents.length})`] : null,
      msgEvents.length ? ["message", `Msgs (${msgEvents.length})`] : null,
      exceptionEvents.length ? ["exception", `Exceptions (${exceptionEvents.length})`] : null,
    ]
      .filter(Boolean)
      .map(
        ([val, text]) =>
          `<button type="button" class="seg-btn ${activeFilter === val ? "active" : ""}" data-action="tl-filter" data-filter="${val}" aria-pressed="${activeFilter === val}">${esc(text)}</button>`,
      )
      .join("");

    const sortBtns = [
      ["order", "Order"],
      ["duration", "Slowest"],
    ]
      .map(
        ([val, text]) =>
          `<button type="button" class="seg-btn ${state.timelineSort === val ? "active" : ""}" data-action="tl-sort" data-sort="${val}" aria-pressed="${state.timelineSort === val}">${esc(text)}</button>`,
      )
      .join("");

    const renderOverviewSegs = (items, toneFn, noun) =>
      coalesceOverviewSegments(items, axisTotal, toneFn, noun)
        .map(
          (seg) =>
            `<span class="tl-seg ${seg.tone}" data-left="${seg.left.toFixed(2)}" data-width="${Math.max(0.6, seg.right - seg.left).toFixed(2)}" title="${esc(seg.title)}"></span>`,
        )
        .join("");

    const reqSpanSegsHtml = renderOverviewSegs(spanEvents, () => "span", "spans");
    const reqViewSegsHtml = renderOverviewSegs(viewEvents, () => "span", "views");
    const reqCacheSegsHtml = renderOverviewSegs(
      cacheEvents,
      (c) => {
        const tone = cacheOpTone(c.operation);
        return tone === "ok"
          ? "insert"
          : tone === "warn"
            ? "update"
            : tone === "info"
              ? "tx"
              : "span";
      },
      "cache ops",
    );
    const reqHttpSegsHtml = renderOverviewSegs(
      httpEvents,
      (h) => (h.error || (typeof h.status === "number" && h.status >= 400) ? "delete" : "tx"),
      "HTTP calls",
    );
    const reqQuerySegsHtml = renderOverviewSegs(
      queryEvents,
      (q) => timelineOpTone(q.op),
      "queries",
    );

    const reqMsgTicksHtml = msgEvents
      .slice(0, MAX_TIMELINE_MSG_TICKS)
      .map((m) => {
        const left = clampPct(((Number(m.start_ms) || 0) / axisTotal) * 100);
        const tone = messageTone(m.level || "info") || "muted";
        return `<span class="tl-seg-tick ${tone}" data-left="${left.toFixed(2)}" title="${esc(m.level || "info")}: ${esc(truncateStr(m.label, 120))} (+${formatMs(Number(m.start_ms) || 0)})"></span>`;
      })
      .join("");

    const reqExcTicksHtml = exceptionEvents
      .slice(0, MAX_TIMELINE_EXC_TICKS)
      .map((ex) => {
        const left = clampPct(((Number(ex.start_ms) || 0) / axisTotal) * 100);
        return `<span class="tl-seg-tick err" data-left="${left.toFixed(2)}" title="${esc(ex.error_type || "Exception")}: ${esc(truncateStr(ex.label, 120))} (+${formatMs(Number(ex.start_ms) || 0)})"></span>`;
      })
      .join("");

    const requestLabel =
      detail?.method && detail?.path ? `${detail.method} ${detail.path}` : "Total Request";

    const rulerTitle = state.timelineSort === "duration" ? "Slowest First" : "Execution Order";
    const rulerTicksHtml = hasPositiveScale
      ? `
          <span class="tl-tick start">0ms</span>
          <span class="tl-tick mid q1" data-left="25">${formatMs(axisTotal * 0.25)}</span>
          <span class="tl-tick mid q2" data-left="50">${formatMs(axisTotal * 0.5)}</span>
          <span class="tl-tick mid q3" data-left="75">${formatMs(axisTotal * 0.75)}</span>
          <span class="tl-tick end">${formatMs(axisTotal)}</span>`
      : '<span class="tl-tick start">0ms</span>';

    const rulerHtml = `
      <div class="tl-ruler">
        <div class="tl-ruler-label">${rulerTitle}</div>
        <div class="tl-axis mono" aria-hidden="true">${rulerTicksHtml}</div>
        <div class="tl-ruler-timing"><span class="tl-start">Start · </span>Dur</div>
      </div>`;

    const requestRowHtml = `
      <div class="tl-item tl-item-request">
        <div class="tl-row tl-row-request">
          <div class="tl-name" title="${esc(requestLabel)}">
            <span class="tl-kind req">REQ</span>
            <span class="tl-text">${esc(requestLabel)}</span>
          </div>
          <div class="tl-track-cell" aria-hidden="true">
            <div class="tl-req-bar" title="Total ${formatMs(rawTotal)} · App ${formatMs(appMs)} · SQL ${formatMs(sqlSumMs)}">
              ${reqSpanSegsHtml}${reqViewSegsHtml}${reqCacheSegsHtml}${reqHttpSegsHtml}${reqQuerySegsHtml}${reqMsgTicksHtml}${reqExcTicksHtml}
            </div>
          </div>
          <div class="tl-timing mono">
            <span class="tl-start">0ms</span>
            <span class="tl-dur">${formatMs(rawTotal)}</span>
          </div>
        </div>
      </div>`;

    const inlineDurationHtml = (left, width, durMs) => {
      const barRightEdge = left + width;
      if (barRightEdge <= 72) {
        return `<span class="tl-inline-val mono after" data-left="${barRightEdge.toFixed(2)}">${formatMs(durMs)}</span>`;
      }
      if (left >= 28) {
        return `<span class="tl-inline-val mono before" data-left="${left.toFixed(2)}">${formatMs(durMs)}</span>`;
      }
      return "";
    };

    const rowsHtml = renderedEvents
      .map((ev) => {
        const startMs = Number(ev.start_ms) || 0;
        const durMs = Number(ev.duration_ms) || 0;
        const isPoint = ev.kind === "message" || ev.kind === "exception";
        const rawLeft = hasPositiveScale ? clampPct((startMs / axisTotal) * 100) : 0;
        const left = isPoint ? rawLeft : Math.min(rawLeft, 99.2);
        const width = isPoint
          ? 0
          : Math.min(100 - left, Math.max(0.5, hasPositiveScale ? (durMs / axisTotal) * 100 : 0.5));
        const key = `${detail?.id || "req"}:${ev.order}`;
        const expanded = state.timelineExpandedKey === key;
        const depth =
          state.timelineSort === "order"
            ? Math.max(0, Math.min(MAX_TIMELINE_DEPTH, Math.floor(Number(ev.depth) || 0)))
            : 0;

        let kindTag = "";
        let barHtml = "";
        let labelText = "";
        let subLabel = "";
        let extraBadges = "";

        if (ev.kind === "query") {
          const resolved = resolveTimelineQuery(ev, detail);
          const tone = timelineOpTone(ev.op);
          const qNum = queryOrderByOrder.get(ev.order);
          const repeatCount = Number(ev.repeat_count) || 1;
          const isSlow = slowOrders.has(ev.order);
          labelText = timelineShortLabel(ev, resolved.sql) || `Query #${qNum}`;
          kindTag = `<span class="tl-kind ${tone}">${esc(ev.op || "SQL")}</span>`;
          if (isSlow) extraBadges += '<span class="tl-mini err">SLOW</span>';
          if (repeatCount >= N_PLUS_ONE_THRESHOLD) {
            extraBadges += `<span class="tl-mini err">${esc(repeatCount)}×</span>`;
          } else if (ev.duplicate) {
            extraBadges += '<span class="tl-mini warn">DUP</span>';
          }
          if (ev.parallel) extraBadges += '<span class="tl-mini info">PAR</span>';
          if (resolved.joinedTransaction) extraBadges += '<span class="tl-mini info">TX</span>';
          const locHint = shortLocation(resolved.location);
          if (locHint) subLabel = `<span class="tl-sub mono">${esc(locHint)}</span>`;

          barHtml = `
            <span class="tl-bar ${tone}${ev.duplicate ? " dup" : ""}${isSlow ? " slow" : ""}" data-left="${left.toFixed(2)}" data-width="${width.toFixed(2)}"></span>
            ${inlineDurationHtml(left, width, durMs)}`;
        } else if (ev.kind === "span") {
          labelText = timelineShortLabel(ev);
          kindTag =
            ev.source === "tracing"
              ? '<span class="tl-kind span">TRACE</span>'
              : '<span class="tl-kind span">SPAN</span>';
          if (ev.target) {
            subLabel = `<span class="tl-sub mono">${esc(ev.target)}</span>`;
          }
          barHtml = `
            <span class="tl-bar span" data-left="${left.toFixed(2)}" data-width="${width.toFixed(2)}"></span>
            ${inlineDurationHtml(left, width, durMs)}`;
        } else if (ev.kind === "cache") {
          labelText = timelineShortLabel(ev);
          const tone = cacheOpTone(ev.operation);
          kindTag = `<span class="tl-kind ${tone === "ok" ? "req" : tone}">CACHE</span>`;
          if (ev.store) subLabel = `<span class="tl-sub mono">${esc(ev.store)}</span>`;
          const barTone =
            tone === "ok" ? "insert" : tone === "warn" ? "update" : tone === "info" ? "tx" : "span";
          barHtml = `
            <span class="tl-bar ${barTone}" data-left="${left.toFixed(2)}" data-width="${width.toFixed(2)}"></span>
            ${inlineDurationHtml(left, width, durMs)}`;
        } else if (ev.kind === "http") {
          labelText = timelineShortLabel(ev);
          const failed = Boolean(ev.error) || (typeof ev.status === "number" && ev.status >= 400);
          kindTag = `<span class="tl-kind ${failed ? "err" : "info"}">HTTP</span>`;
          if (typeof ev.status === "number") {
            extraBadges += `<span class="tl-mini ${statusTone(ev.status) === "ok" ? "info" : statusTone(ev.status)}">${esc(ev.status)}</span>`;
          } else if (ev.error) {
            extraBadges += '<span class="tl-mini err">ERR</span>';
          }
          barHtml = `
            <span class="tl-bar ${failed ? "delete" : "tx"}" data-left="${left.toFixed(2)}" data-width="${width.toFixed(2)}"></span>
            ${inlineDurationHtml(left, width, durMs)}`;
        } else if (ev.kind === "view") {
          labelText = timelineShortLabel(ev);
          kindTag = '<span class="tl-kind span">VIEW</span>';
          if (ev.engine) subLabel = `<span class="tl-sub mono">${esc(ev.engine)}</span>`;
          barHtml = `
            <span class="tl-bar span" data-left="${left.toFixed(2)}" data-width="${width.toFixed(2)}"></span>
            ${inlineDurationHtml(left, width, durMs)}`;
        } else if (ev.kind === "exception") {
          labelText = timelineShortLabel(ev);
          kindTag = '<span class="tl-kind err">ERR</span>';
          if (ev.error_type) subLabel = `<span class="tl-sub mono">${esc(ev.error_type)}</span>`;
          const pinLeft = Math.max(1.2, Math.min(98.8, left));
          barHtml = `<span class="tl-pin err" data-left="${pinLeft.toFixed(2)}"></span>`;
        } else {
          labelText = timelineShortLabel(ev);
          const lvl = messageTone(ev.level || "info") || "muted";
          kindTag = `<span class="tl-kind ${lvl}">${esc((ev.level || "info").toUpperCase())}</span>`;
          const pinLeft = Math.max(1.2, Math.min(98.8, left));
          barHtml = `<span class="tl-pin ${lvl}" data-left="${pinLeft.toFixed(2)}"></span>`;
        }

        const seqTitle =
          ev.kind === "query"
            ? `Timeline #${ev.order} (Query ${queryOrderByOrder.get(ev.order)} of ${queryEvents.length})`
            : `Timeline #${ev.order}`;
        const tooltipLabel =
          ev.kind === "query" ? truncateStr(ev.sql || ev.label, 180) : truncateStr(ev.label, 180);
        const rowTitle = `#${ev.order} ${tooltipLabel} · Start +${formatMs(startMs)}${isPoint ? "" : ` · Duration ${formatMs(durMs)}`}`;

        const detailHtml = expanded ? renderTimelineDetail(ev, ctx, detail) : "";
        const ariaControls = expanded ? ` aria-controls="tl-detail-${esc(ev.order)}"` : "";

        return `
          <div class="tl-item ${expanded ? "expanded" : ""}" data-tl-order="${esc(ev.order)}">
            <button type="button" class="tl-row tl-row-event" aria-expanded="${expanded}"${ariaControls} data-action="tl-toggle" data-tl-key="${esc(key)}" data-tl-order="${esc(ev.order)}" title="${esc(rowTitle)}">
              <span class="tl-name" data-depth="${depth}">
                <span class="tl-chev" aria-hidden="true">${expanded ? "▾" : "▸"}</span>
                ${depth > 0 ? '<span class="tl-tree" aria-hidden="true">└</span>' : ""}
                <span class="tl-ord mono" title="${esc(seqTitle)}">#${esc(ev.order)}</span>
                ${kindTag}
                <span class="tl-text${subLabel ? " has-sub" : ""}">${esc(labelText)}</span>
                ${subLabel}
                ${extraBadges}
              </span>
              <span class="tl-track-cell" aria-hidden="true">${barHtml}</span>
              <span class="tl-timing mono">
                <span class="tl-start">+${formatMs(startMs)}</span>
                <span class="tl-dur">${isPoint ? (ev.kind === "exception" ? "error" : "event") : formatMs(durMs)}</span>
              </span>
            </button>
            ${detailHtml}
          </div>`;
      })
      .join("");

    const capFooter = renderTruncationBanner(
      renderedEvents.length,
      orderedEvents.length,
      "timeline events",
      "tl-hint",
    );

    const emptyNotice = !allEvents.length
      ? '<div class="tl-hint">No SQL queries, messages, or spans recorded for this request. Wrap code with <code>laravel_rs_toolbar::measure("label", async { ... })</code> to trace custom spans.</div>'
      : !orderedEvents.length
        ? '<div class="tl-hint">No timeline events match the selected filter.</div>'
        : "";

    const bottleneckBadge =
      slowOrders.size > 0 && ctx.slowestQuery
        ? `<span class="sep" aria-hidden="true">·</span><span class="badge err mono">Slowest: ${esc(timelineShortLabel(ctx.slowestQuery, resolveTimelineQuery(ctx.slowestQuery, detail).sql))} (${formatMs(Number(ctx.slowestQuery.duration_ms) || 0)})</span>`
        : "";

    return `
      <div class="tl-header">
        <div class="tl-stats">
          <span class="tl-stat">Total <strong class="mono">${formatMs(rawTotal)}</strong></span>
          <span class="sep" aria-hidden="true">·</span>
          <span class="tl-stat"><span class="tl-dot app" aria-hidden="true"></span>App <strong class="mono">${formatMs(appMs)}</strong> <span class="tl-muted">(${appSharePct.toFixed(0)}%)</span></span>
          <span class="sep" aria-hidden="true">·</span>
          <span class="tl-stat"><span class="tl-dot sql" aria-hidden="true"></span>SQL <strong class="mono">${esc(queryEvents.length)}q</strong> <span class="tl-muted">${sqlMeta}</span></span>
          ${
            spanEvents.length
              ? `<span class="sep" aria-hidden="true">·</span><span class="tl-stat"><span class="tl-dot span" aria-hidden="true"></span><strong class="mono">${esc(spanEvents.length)}</strong> ${spanEvents.length === 1 ? "span" : "spans"}</span>`
              : ""
          }
          ${bottleneckBadge}
          ${renderTruncatedBadge(truncTotal, true)}
        </div>
        ${
          allEvents.length > 0 || rawTotal > 0
            ? `<div class="tl-controls">
                ${validFilters.size > 2 ? `<div class="seg-group" role="group" aria-label="Filter timeline">${filterBtns}</div>` : ""}
                ${allEvents.length > 1 ? `<div class="seg-group" role="group" aria-label="Sort timeline">${sortBtns}</div>` : ""}
                <button type="button" class="copy-btn" data-action="copy-timeline-ai" title="Copy timeline bottleneck breakdown for AI" aria-live="polite">Copy AI</button>
              </div>`
            : ""
        }
      </div>
      <div class="tl-board">
        ${rulerHtml}
        ${requestRowHtml}
        ${rowsHtml}
        ${capFooter}
        ${emptyNotice}
      </div>`;
  }

  // Exceptions

  function renderExceptions(data) {
    const items = Array.isArray(data?.items) ? data.items : [];
    const trunc = Number(data?.truncated_count) || 0;
    if (!items.length) {
      return '<div class="empty">No exceptions captured during this request.</div>';
    }
    const cardsHtml = items
      .map((item, idx) => {
        const chain = Array.isArray(item?.chain) ? item.chain : [];
        const chainHtml = chain.length
          ? `<details class="toolbar-details" open>
              <summary>Cause chain (${esc(chain.length)})</summary>
              <ol class="exc-chain mono">${chain.map((c) => `<li>${esc(c)}</li>`).join("")}</ol>
            </details>`
          : "";
        return `
          <div class="q-row exc-card">
            <div class="q-top">
              <span class="badge ${statusTone(item?.status)} mono">${esc(item?.status ?? 500)}</span>
              <span class="exc-type mono">${esc(item?.error_type || "Error")}</span>
              <div class="q-meta">
                ${typeof item?.offset_ms === "number" ? `<span class="badge mono">+${formatMs(item.offset_ms)}</span>` : ""}
                <button type="button" class="copy-btn" data-action="copy-exception-ai" data-exc-idx="${idx}" title="Copy crash diagnostic context for AI" aria-live="polite">Copy AI</button>
              </div>
            </div>
            <div class="exc-msg">${esc(item?.message || "(no message)")}</div>
            ${item?.location ? `<div class="msg-loc mono">${renderLocation(item.location)}</div>` : ""}
            ${chainHtml}
          </div>`;
      })
      .join("");
    return `
      <div class="q-summary">
        <div class="q-summary-left">
          <span><strong>${esc(items.length)}</strong> ${items.length === 1 ? "exception" : "exceptions"}</span>
          ${renderTruncatedBadge(trunc)}
        </div>
      </div>
      <div class="q-list">${cardsHtml}</div>`;
  }

  // Views

  function renderViews(data) {
    const inertia = data?.inertia && typeof data.inertia === "object" ? data.inertia : null;
    const templates = Array.isArray(data?.templates) ? data.templates : [];
    const trunc = Number(data?.truncated_count) || 0;
    if (!inertia && !templates.length) {
      return '<div class="empty">No views or Inertia pages rendered during this request.</div>';
    }

    let html = "";
    if (inertia) {
      let payloadBytes = 0;
      try {
        payloadBytes = estimateUtf8Bytes(JSON.stringify(inertia));
      } catch {}

      const props = inertia.props && typeof inertia.props === "object" ? inertia.props : null;
      const errors = !isEmptyValue(inertia.errors)
        ? inertia.errors
        : !isEmptyValue(props?.errors)
          ? props.errors
          : null;
      const flash = !isEmptyValue(inertia.flash)
        ? inertia.flash
        : !isEmptyValue(props?.flash)
          ? props.flash
          : null;
      const deferredProps = !isEmptyValue(inertia.deferredProps) ? inertia.deferredProps : null;
      const propsCount = props ? Object.keys(props).length : 0;

      const errorsCount = Array.isArray(errors)
        ? errors.length
        : typeof errors === "object" && errors !== null
          ? Object.keys(errors).length
          : 1;

      html += `
        <div class="req-section">
          <div class="q-summary">
            <div class="q-summary-left">
              <span class="section-title">Inertia Page</span>
              ${inertia.component ? `<span class="badge info mono">${esc(inertia.component)}</span>` : ""}
              <span class="badge">${data?.is_inertia_xhr ? "XHR" : "Initial HTML"}</span>
              ${inertia.url ? `<span class="mono muted">${esc(inertia.url)}</span>` : ""}
              ${inertia.version ? `<span class="badge mono">v:${esc(truncateStr(inertia.version, 20))}</span>` : ""}
              ${payloadBytes > 0 ? `<span class="badge mono">${esc(formatBytes(payloadBytes))}</span>` : ""}
            </div>
          </div>
          <div class="q-list">
            ${
              errors
                ? renderDetailsBox(
                    `Errors <span class="badge err">${esc(errorsCount)}</span>`,
                    renderJsonBlock(errors),
                    { open: true, extraClass: "details-err" },
                  )
                : ""
            }
            ${flash ? renderDetailsBox("Flash", renderJsonBlock(flash), { open: true }) : ""}
            ${
              props
                ? renderDetailsBox(
                    `Props <span class="badge mono">${esc(propsCount)}</span>`,
                    renderJsonBlock(props),
                    { open: true },
                  )
                : ""
            }
            ${
              deferredProps
                ? renderDetailsBox("Deferred Props", renderJsonBlock(deferredProps))
                : ""
            }
          </div>
        </div>`;
    }

    if (templates.length) {
      const rowsHtml = templates
        .map(
          (t) => `<tr>
            <td class="mono">${esc(t?.name || "—")}</td>
            <td><span class="badge">${esc(t?.engine || "template")}</span></td>
            <td class="mono">${formatMs(Number(t?.duration_ms) || 0)}</td>
            <td class="mono">+${formatMs(Number(t?.offset_ms) || 0)}</td>
          </tr>`,
        )
        .join("");
      html += `
        <div class="req-section">
          <div class="q-summary">
            <div class="q-summary-left">
              <span class="section-title">Templates (${esc(templates.length)})</span>
              ${renderTruncatedBadge(trunc)}
            </div>
          </div>
          <div class="table-wrap"><table class="data-table">
            <thead><tr><th>Template</th><th>Engine</th><th>Duration</th><th>Offset</th></tr></thead>
            <tbody>${rowsHtml}</tbody>
          </table></div>
        </div>`;
    }

    return html;
  }

  // Cache

  function renderCacheRows(data) {
    const events = Array.isArray(data?.events) ? data.events : [];
    const needle = state.cacheFilter.trim().toLowerCase();
    const filtered = events.filter((ev) => {
      if (!needle) return true;
      return (
        String(ev?.operation || "")
          .toLowerCase()
          .includes(needle) ||
        String(ev?.store || "")
          .toLowerCase()
          .includes(needle) ||
        String(ev?.key || "")
          .toLowerCase()
          .includes(needle)
      );
    });
    if (!filtered.length) {
      return '<div class="empty">No cache operations match the current filter.</div>';
    }
    const visible = filtered.slice(0, MAX_RENDERED_CACHE);
    const rows = visible
      .map((ev) => {
        const op = String(ev?.operation || "hit").toUpperCase();
        const tone = cacheOpTone(ev?.operation);
        const badgeTone = tone === "muted" ? "" : tone;
        const keyDisplay = ev?.key ? esc(ev.key) : '<span class="muted">(all keys)</span>';
        return `
          <div class="q-row">
            <div class="q-top">
              <span class="badge ${badgeTone}">${esc(op)}</span>
              <span class="badge mono">${esc(ev?.store || "default")}</span>
              <span class="msg-text mono">${keyDisplay}</span>
              <div class="q-meta">
                ${ev?.ttl_seconds != null ? `<span class="badge mono">TTL ${esc(ev.ttl_seconds)}s</span>` : ""}
                <span class="badge mono">${formatMs(Number(ev?.duration_ms) || 0)}</span>
                ${typeof ev?.offset_ms === "number" ? `<span class="badge mono">+${formatMs(ev.offset_ms)}</span>` : ""}
              </div>
            </div>
          </div>`;
      })
      .join("");
    return rows + renderTruncationBanner(visible.length, filtered.length, "cache operations");
  }

  function renderCache(data) {
    const events = Array.isArray(data?.events) ? data.events : [];
    if (!events.length) {
      return '<div class="empty">No cache operations recorded during this request.</div>';
    }
    const hits = Number(data?.hits) || 0;
    const misses = Number(data?.misses) || 0;
    const writes = Number(data?.writes) || 0;
    const forgets = Number(data?.forgets) || 0;
    const flushes = Number(data?.flushes) || 0;
    const trunc = Number(data?.truncated_count) || 0;
    const hitRate = typeof data?.hit_rate_pct === "number" ? data.hit_rate_pct : null;
    const hitTone = hitRate === null ? "" : hitRate >= 80 ? "ok" : hitRate < 50 ? "warn" : "info";

    return `
      <div class="q-summary">
        <div class="q-summary-left">
          ${hitRate !== null ? `<span class="badge ${hitTone} mono">${esc(hitRate.toFixed(1))}% hit rate</span><span class="sep">·</span>` : ""}
          <span><strong>${esc(hits)}</strong> hits</span>
          <span class="sep">·</span>
          <span><strong>${esc(misses)}</strong> misses</span>
          <span class="sep">·</span>
          <span><strong>${esc(writes)}</strong> writes</span>
          ${forgets > 0 ? `<span class="sep">·</span><span><strong>${esc(forgets)}</strong> forgets</span>` : ""}
          ${flushes > 0 ? `<span class="sep">·</span><span><strong>${esc(flushes)}</strong> flushes</span>` : ""}
          <span class="sep">·</span>
          <span>Total: <strong class="mono">${formatMs(Number(data?.total_ms) || 0)}</strong></span>
          ${renderTruncatedBadge(trunc)}
        </div>
        <input class="filter-input" data-action="filter-cache" type="search" placeholder="Filter cache key, store, op…" value="${esc(state.cacheFilter)}" aria-label="Filter cache operations" />
      </div>
      <div class="q-list" id="cache-list">${renderCacheRows(data)}</div>`;
  }

  // HTTP Client

  function renderHttpClient(data) {
    const calls = Array.isArray(data?.requests) ? data.requests : [];
    if (!calls.length) {
      return '<div class="empty">No outbound HTTP requests recorded during this request.</div>';
    }
    const failed = Number(data?.failed_count) || 0;
    const trunc = Number(data?.truncated_count) || 0;
    const visible = calls.slice(0, MAX_RENDERED_HTTP);
    const rowsHtml = visible
      .map((call) => {
        const hasStatus = typeof call?.status === "number";
        const isErr = Boolean(call?.error) || (hasStatus && call.status >= 400);
        return `
          <div class="q-row ${isErr ? "msg-row-err" : ""}">
            <div class="q-top">
              <span class="badge info mono">${esc(call?.method || "GET")}</span>
              ${
                hasStatus
                  ? `<span class="badge ${statusTone(call.status)} mono">${esc(call.status)}</span>`
                  : '<span class="badge err">ERR</span>'
              }
              <span class="msg-text mono">${esc(call?.url || "")}</span>
              <div class="q-meta">
                <span class="badge mono">${formatMs(Number(call?.duration_ms) || 0)}</span>
                ${typeof call?.offset_ms === "number" ? `<span class="badge mono">+${formatMs(call.offset_ms)}</span>` : ""}
              </div>
            </div>
            ${call?.error ? `<div class="err-box http-err mono">${esc(call.error)}</div>` : ""}
          </div>`;
      })
      .join("");
    const footer = renderTruncationBanner(visible.length, calls.length, "outbound HTTP requests");

    return `
      <div class="q-summary">
        <div class="q-summary-left">
          <span><strong>${esc(calls.length)}</strong> ${calls.length === 1 ? "request" : "requests"}</span>
          ${failed > 0 ? `<span class="sep">·</span><span class="badge err">${esc(failed)} failed</span>` : ""}
          <span class="sep">·</span>
          <span>Total: <strong class="mono">${formatMs(Number(data?.total_ms) || 0)}</strong></span>
          ${renderTruncatedBadge(trunc)}
        </div>
      </div>
      <div class="q-list">${rowsHtml}${footer}</div>`;
  }

  // Session

  function renderSession(data) {
    const attrs = objectEntries(data?.attributes);
    if (!data?.has_session && !attrs.length) {
      return '<div class="empty">No session active for this request.</div>';
    }

    const renderSessionCard = (title, value, extraClass = "", actionHtml = "") => {
      if (isEmptyValue(value)) return "";
      const head = actionHtml
        ? `<div class="session-card-head"><div class="section-title">${esc(title)}</div>${actionHtml}</div>`
        : `<div class="section-title">${esc(title)}</div>`;
      return `<div class="session-card ${extraClass}">${head}${renderObjectOrJson(value)}</div>`;
    };

    const validationCopyBtn =
      '<button type="button" class="copy-btn" data-action="copy-validation-ai" title="Copy validation errors and input for AI" aria-live="polite">Copy AI</button>';

    return `
      <div class="q-summary">
        <div class="q-summary-left">
          <span>Session ID: <strong class="mono">${esc(data?.id || "—")}</strong></span>
          <span class="sep">·</span>
          <span><strong>${esc(attrs.length)}</strong> ${attrs.length === 1 ? "attribute" : "attributes"}</span>
        </div>
      </div>
      ${renderSessionCard("Validation Errors", data?.errors, "session-err", validationCopyBtn)}
      ${renderSessionCard("Flash Data", data?.flash, "session-info")}
      ${renderSessionCard("Old Input", data?.old_input)}
      ${renderSection("Attributes", renderValueKvTable(attrs))}`;
  }

  // Auth

  function renderAuth(data) {
    const authed = Boolean(data?.authenticated);
    const user = data?.user;
    const headerHtml = `
      <div class="q-summary">
        <div class="q-summary-left">
          ${authed ? '<span class="badge ok">Authenticated</span>' : '<span class="badge">Guest</span>'}
          ${data?.user_label ? `<strong class="mono">${esc(data.user_label)}</strong>` : !authed ? '<span class="muted">No authenticated user on this request.</span>' : ""}
        </div>
      </div>`;

    if (!user || isEmptyValue(user)) {
      return `${headerHtml}${authed ? '<div class="empty">No additional user attributes captured.</div>' : ""}`;
    }

    return `${headerHtml}${renderObjectOrJson(user)}`;
  }

  // Mail

  function renderMail(data) {
    const items = Array.isArray(data?.items) ? data.items : [];
    if (!items.length) {
      return '<div class="empty">No outbound emails or SMS messages captured during this request.</div>';
    }
    const mailCount = Number(data?.mail_count) || 0;
    const smsCount = Number(data?.sms_count) || 0;
    const trunc = Number(data?.truncated_count) || 0;

    const cardsHtml = items
      .map((item) => {
        const isSms = String(item?.kind || "mail").toLowerCase() === "sms";
        const addrRows = [
          item?.from ? ["From", item.from] : null,
          item?.to ? ["To", item.to] : null,
          item?.cc ? ["CC", item.cc] : null,
          item?.bcc ? ["BCC", item.bcc] : null,
        ].filter(Boolean);
        const attCount = Number(item?.attachments) || 0;

        return `
          <div class="q-row">
            <div class="q-top">
              <span class="badge ${isSms ? "warn" : "info"}">${isSms ? "SMS" : "MAIL"}</span>
              <strong class="msg-text">${esc(item?.subject || (isSms ? "SMS Message" : "(no subject)"))}</strong>
              <div class="q-meta">
                ${attCount > 0 ? `<span class="badge">${esc(attCount)} ${attCount === 1 ? "attachment" : "attachments"}</span>` : ""}
                ${typeof item?.offset_ms === "number" ? `<span class="badge mono">+${formatMs(item.offset_ms)}</span>` : ""}
              </div>
            </div>
            ${addrRows.length ? renderKvTable(kvRows(addrRows), "mail-kv") : ""}
            ${
              item?.text_preview
                ? renderDetailsBox("Text Preview", renderJsonBlock(String(item.text_preview)), {
                    open: true,
                  })
                : ""
            }
            ${
              item?.html_preview
                ? renderDetailsBox(
                    "HTML Source Preview",
                    renderJsonBlock(String(item.html_preview)),
                  )
                : ""
            }
          </div>`;
      })
      .join("");

    return `
      <div class="q-summary">
        <div class="q-summary-left">
          <span><strong>${esc(mailCount)}</strong> ${mailCount === 1 ? "email" : "emails"}</span>
          <span class="sep">·</span>
          <span><strong>${esc(smsCount)}</strong> SMS</span>
          ${renderTruncatedBadge(trunc)}
        </div>
      </div>
      <div class="q-list">${cardsHtml}</div>`;
  }

  // Context

  function renderContext(data) {
    const entries = objectEntries(data?.values);
    if (!entries.length) {
      return '<div class="empty">No Laravel Context values set during this request.</div>';
    }
    return renderValueKvTable(entries);
  }

  // Generic

  function renderGeneric(data) {
    return renderObjectOrJson(data);
  }

  const RENDERERS = new Map([
    ["queries", renderQueries],
    ["route", renderRoute],
    ["request", renderRequest],
    ["messages", renderMessages],
    ["timeline", renderTimeline],
    ["exceptions", renderExceptions],
    ["views", renderViews],
    ["cache", renderCache],
    ["http_client", renderHttpClient],
    ["session", renderSession],
    ["auth", renderAuth],
    ["mail", renderMail],
    ["context", renderContext],
  ]);

  // ── Styles & Shadow DOM Shell ──

  function themeCss(dark) {
    return dark
      ? `:host {
          color-scheme: dark;
          --toolbar-bg: #0f0f10; --toolbar-bg-bar: #161618; --toolbar-bg-float: #1c1c20; --toolbar-bg-muted: #1e1e21; --toolbar-bg-hover: #27272a;
          --toolbar-border: #2a2a2e; --toolbar-border-float: #3a3a42; --toolbar-fg: #f4f4f5; --toolbar-fg-muted: #a1a1aa; --toolbar-accent: #f97316; --toolbar-accent-fg: #fb923c;
          --toolbar-shadow-pill: 0 10px 28px rgba(0,0,0,0.55), 0 2px 8px rgba(0,0,0,0.38), inset 0 1px 0 rgba(255,255,255,0.07);
          --toolbar-shadow-bar: 0 -12px 32px rgba(0,0,0,0.5), 0 -2px 10px rgba(0,0,0,0.32);
          --toolbar-ok-bg: rgba(34,197,94,0.14); --toolbar-ok-fg: #4ade80;
          --toolbar-warn-bg: rgba(245,158,11,0.14); --toolbar-warn-fg: #fbbf24; --toolbar-warn-strong: #fbbf24; --toolbar-err-strong: #f87171;
          --toolbar-err-bg: rgba(239,68,68,0.14); --toolbar-err-fg: #f87171;
          --toolbar-info-bg: rgba(59,130,246,0.14); --toolbar-info-fg: #60a5fa;
          --toolbar-span-bg: rgba(167,139,250,0.16); --toolbar-span-fg: #c4b5fd;
          --toolbar-accent-bg: rgba(249,115,22,0.16);
          --toolbar-grid-line: rgba(255,255,255,0.06);
          --toolbar-sql-kw: #93c5fd; --toolbar-sql-str: #86efac; --toolbar-sql-num: #fcd34d; --toolbar-sql-cmt: #8e8e98; --toolbar-sql-param: #fb923c;
        }`
      : `:host {
          color-scheme: light;
          --toolbar-bg: #ffffff; --toolbar-bg-bar: #f8f8f9; --toolbar-bg-float: #ffffff; --toolbar-bg-muted: #f4f4f5; --toolbar-bg-hover: #ececee;
          --toolbar-border: #e4e4e7; --toolbar-border-float: #d4d4d8; --toolbar-fg: #18181b; --toolbar-fg-muted: #52525b; --toolbar-accent: #ea580c; --toolbar-accent-fg: #9a3412;
          --toolbar-shadow-pill: 0 8px 24px rgba(0,0,0,0.12), 0 2px 6px rgba(0,0,0,0.08);
          --toolbar-shadow-bar: 0 -8px 24px rgba(0,0,0,0.1), 0 -2px 6px rgba(0,0,0,0.06);
          --toolbar-ok-bg: rgba(22,163,74,0.12); --toolbar-ok-fg: #166534;
          --toolbar-warn-bg: rgba(217,119,6,0.12); --toolbar-warn-fg: #92400e; --toolbar-warn-strong: #92400e; --toolbar-err-strong: #991b1b;
          --toolbar-err-bg: rgba(220,38,38,0.12); --toolbar-err-fg: #b91c1c;
          --toolbar-info-bg: rgba(37,99,235,0.12); --toolbar-info-fg: #1d4ed8;
          --toolbar-span-bg: rgba(124,58,237,0.12); --toolbar-span-fg: #6d28d9;
          --toolbar-accent-bg: rgba(234,88,12,0.12);
          --toolbar-grid-line: rgba(24,24,27,0.07);
          --toolbar-sql-kw: #1d4ed8; --toolbar-sql-str: #15803d; --toolbar-sql-num: #b45309; --toolbar-sql-cmt: #71717a; --toolbar-sql-param: #c2410c;
        }`;
  }

  const BASE_CSS = `
    :host { all: initial; direction: ltr; unicode-bidi: isolate; font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; color: var(--toolbar-fg); font-size: 12px; }
    * { box-sizing: border-box; }
    [hidden] { display: none !important; }
    @media print { :host { display: none !important; } }
    .mini-btn { appearance: none; display: inline-flex; align-items: center; gap: 6px; height: 32px; padding: 0 10px; border-radius: 999px; border: 1px solid var(--toolbar-border-float); background: var(--toolbar-bg-float); color: var(--toolbar-fg); font: inherit; font-weight: 500; cursor: pointer; box-shadow: var(--toolbar-shadow-pill); transition: background-color 150ms ease; }
    .mini-btn:hover { background: var(--toolbar-bg-hover); }
    .mini-sep { color: var(--toolbar-fg-muted); opacity: 0.5; }
    .shell { position: relative; background: var(--toolbar-bg); border-top: 1px solid var(--toolbar-border-float); box-shadow: var(--toolbar-shadow-bar); }
    .resizer { position: absolute; top: -4px; left: 0; right: 0; height: 7px; z-index: 5; cursor: ns-resize; background: transparent; touch-action: none; }
    .resizer::after { content: ""; position: absolute; left: 0; right: 0; top: 3px; height: 2px; background: transparent; transition: background-color 120ms ease; }
    .resizer:hover::after, .resizer:focus-visible::after { background: var(--toolbar-accent); }
    .resizer:focus-visible { outline: none; }
    .bar { display: flex; align-items: center; justify-content: space-between; gap: 8px; height: 36px; padding: 0 10px; background: var(--toolbar-bg-bar); border-bottom: 1px solid transparent; }
    .shell.open .bar { border-bottom-color: var(--toolbar-border); }
    .bar-left { display: flex; align-items: center; gap: 6px; flex: 1; min-width: 0; }
    .bar-right { display: flex; align-items: center; gap: 6px; flex-shrink: 0; min-width: 0; }
    #pills { display: inline-flex; align-items: center; gap: 5px; flex-shrink: 0; min-width: 0; }
    .brand { appearance: none; border: none; background: transparent; display: inline-flex; align-items: center; gap: 6px; font: inherit; font-weight: 600; color: var(--toolbar-fg); padding: 4px; border-radius: 6px; cursor: pointer; flex-shrink: 0; }
    .brand:hover { background: var(--toolbar-bg-hover); }
    .dot { width: 8px; height: 8px; border-radius: 999px; background: var(--toolbar-accent); display: inline-block; flex-shrink: 0; }
    .tabs-wrap { display: flex; align-items: center; gap: 2px; flex: 1; min-width: 0; }
    .tabs { display: flex; align-items: center; gap: 2px; flex: 0 1 auto; min-width: 0; overflow-x: auto; scrollbar-width: none; }
    .tabs::-webkit-scrollbar { display: none; }
    .tabs.overflow-right { mask-image: linear-gradient(to right, #000 calc(100% - 24px), transparent); -webkit-mask-image: linear-gradient(to right, #000 calc(100% - 24px), transparent); }
    .tabs.overflow-left { mask-image: linear-gradient(to right, transparent, #000 24px); -webkit-mask-image: linear-gradient(to right, transparent, #000 24px); }
    .tabs.overflow-left.overflow-right { mask-image: linear-gradient(to right, transparent, #000 24px, #000 calc(100% - 24px), transparent); -webkit-mask-image: linear-gradient(to right, transparent, #000 24px, #000 calc(100% - 24px), transparent); }
    .more-tabs-wrap, .bar-menu-wrap { position: relative; flex-shrink: 0; }
    .more-tabs-btn { color: var(--toolbar-fg-muted); font-size: 11px; padding: 4px 7px; }
    .more-tabs-btn.active { background: var(--toolbar-bg-hover); color: var(--toolbar-fg); }
    .bar-menu { position: absolute; bottom: calc(100% + 6px); min-width: 148px; padding: 4px; border-radius: 8px; border: 1px solid var(--toolbar-border-float); background: var(--toolbar-bg-float); box-shadow: var(--toolbar-shadow-pill); z-index: 20; display: flex; flex-direction: column; gap: 1px; }
    .more-tabs-menu { left: 0; }
    .actions-menu { right: 0; }
    .bar-menu-item { appearance: none; border: none; background: transparent; color: var(--toolbar-fg); font: inherit; font-size: 12px; font-weight: 500; text-align: left; padding: 5px 8px; border-radius: 5px; cursor: pointer; display: flex; align-items: center; justify-content: space-between; gap: 10px; white-space: nowrap; }
    .bar-menu-item:hover { background: var(--toolbar-bg-hover); }
    .bar-menu-item:focus-visible { outline: 2px solid var(--toolbar-accent); outline-offset: -1px; }
    .bar-menu-item.active { color: var(--toolbar-fg); }
    .bar-menu-item.active::after { content: ""; width: 6px; height: 6px; border-radius: 999px; background: var(--toolbar-accent); flex-shrink: 0; }
    .bar-menu-item.danger:hover { background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); }
    .bar-menu-sep { height: 1px; margin: 3px 4px; background: var(--toolbar-border); }
    .tab { appearance: none; border: none; background: transparent; color: var(--toolbar-fg-muted); font: inherit; font-weight: 500; height: 24px; line-height: 1; padding: 0 8px; border-radius: 6px; cursor: pointer; display: inline-flex; align-items: center; gap: 5px; white-space: nowrap; flex-shrink: 0; }
    .tab:hover { background: color-mix(in srgb, var(--toolbar-bg-hover) 65%, transparent); color: var(--toolbar-fg); }
    .tab.active { background: var(--toolbar-bg-hover); color: var(--toolbar-fg); }
    .tab:focus-visible, .icon-btn:focus-visible, .badge-btn:focus-visible, .copy-btn:focus-visible, .seg-btn:focus-visible, .tl-detail .q-sql:focus-visible, .details-body:focus-visible, .brand:focus-visible, .mini-btn:focus-visible, .select:focus-visible, .toolbar-details summary:focus-visible, .pill-btn:focus-visible, .pill-pin:focus-visible, .loc-link:focus-visible { outline: 2px solid var(--toolbar-accent); outline-offset: -1px; }
    .tab-count { display: inline-flex; align-items: center; justify-content: center; height: 15px; line-height: 1; font-size: 10px; padding: 0 5px; border-radius: 999px; background: var(--toolbar-bg-muted); color: var(--toolbar-fg-muted); font-variant-numeric: tabular-nums; }
    .tab-count.warn { background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .tab-count.err { background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); }
    .tab-count.info { background: var(--toolbar-info-bg); color: var(--toolbar-info-fg); }
    .pill { display: inline-flex; align-items: center; gap: 5px; padding: 2px 7px; border-radius: 6px; background: var(--toolbar-bg-muted); color: var(--toolbar-fg-muted); font-size: 11px; white-space: nowrap; }
    .pill strong { color: var(--toolbar-fg); font-weight: 600; }
    .select-wrap { position: relative; display: inline-flex; align-items: center; min-width: 0; }
    .select { appearance: none; -webkit-appearance: none; background-color: var(--toolbar-bg-muted); color: var(--toolbar-fg); border: 1px solid var(--toolbar-border); border-radius: 6px; height: 24px; padding: 0 24px 0 8px; font: inherit; font-size: 11px; line-height: 22px; max-width: min(240px, 26vw); cursor: pointer; text-overflow: ellipsis; }
    .select:hover { background-color: var(--toolbar-bg-hover); }
    .select-chevron { position: absolute; right: 7px; top: 50%; transform: translateY(-50%); pointer-events: none; color: var(--toolbar-fg-muted); flex-shrink: 0; }
    .select-wrap:hover .select-chevron { color: var(--toolbar-fg); }
    .icon-btn { position: relative; appearance: none; display: inline-flex; align-items: center; justify-content: center; height: 24px; border: 1px solid var(--toolbar-border); background: var(--toolbar-bg-muted); color: var(--toolbar-fg-muted); border-radius: 6px; padding: 0 8px; font: inherit; font-size: 11px; cursor: pointer; flex-shrink: 0; }
    .icon-btn:hover { background: var(--toolbar-bg-hover); color: var(--toolbar-fg); }
    .icon-btn.active { background: var(--toolbar-bg-hover); color: var(--toolbar-fg); }
    .icon-btn.active::after { content: ""; position: absolute; top: 3px; right: 3px; width: 5px; height: 5px; border-radius: 999px; background: var(--toolbar-accent); pointer-events: none; }
    .ai-bar-btn { width: 24px; padding: 0; }
    .ai-bar-btn .ai-icon-ok, .ai-bar-btn .ai-icon-err { display: none; }
    .ai-bar-btn.copy-ok { color: var(--toolbar-ok-fg); border-color: var(--toolbar-ok-fg); }
    .ai-bar-btn.copy-ok .ai-icon-default { display: none; }
    .ai-bar-btn.copy-ok .ai-icon-ok { display: block; }
    .ai-bar-btn.copy-err { color: var(--toolbar-err-fg); border-color: var(--toolbar-err-fg); }
    .ai-bar-btn.copy-err .ai-icon-default { display: none; }
    .ai-bar-btn.copy-err .ai-icon-err { display: block; }
    .panel { overflow: auto; overscroll-behavior: contain; padding: 10px 12px; background: var(--toolbar-bg); max-height: calc(100dvh - 44px); }
    .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-variant-numeric: tabular-nums; }
    .empty { color: var(--toolbar-fg-muted); padding: 20px 8px; text-align: center; }
    .err-box { border: 1px solid var(--toolbar-err-fg); background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); border-radius: 8px; padding: 10px 12px; }
    .q-summary { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; padding: 0 0 8px; margin-bottom: 8px; border-bottom: 1px solid var(--toolbar-border); color: var(--toolbar-fg-muted); }
    .q-summary-left { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
    .filter-input { height: 24px; width: min(220px, 100%); padding: 0 8px; border-radius: 6px; border: 1px solid var(--toolbar-border); background: var(--toolbar-bg-muted); color: var(--toolbar-fg); font: inherit; font-size: 11px; }
    .filter-input:focus-visible { outline: 2px solid var(--toolbar-accent); outline-offset: -1px; }
    .badge-btn { appearance: none; border: 1px solid transparent; border-radius: 5px; padding: 1px 6px; font: inherit; font-size: 11px; font-weight: 500; cursor: pointer; background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .badge-btn.active { border-color: var(--toolbar-warn-fg); }
    .badge-btn.err { background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); }
    .badge-btn.err.active { border-color: var(--toolbar-err-fg); }
    .sep { opacity: 0.5; }
    .q-list { display: flex; flex-direction: column; gap: 6px; }
    .q-row { border: 1px solid var(--toolbar-border); border-radius: 8px; padding: 8px 10px; background: var(--toolbar-bg-bar); transition: border-color 200ms ease, box-shadow 200ms ease; }
    .q-row.q-dup { border-color: var(--toolbar-warn-fg); }
    .q-run.q-highlight { background: var(--toolbar-accent-bg); box-shadow: inset 0 0 0 1px var(--toolbar-accent); }
    .q-row.q-highlight { border-color: var(--toolbar-accent); box-shadow: 0 0 0 2px var(--toolbar-accent-bg); }
    .q-row:focus-visible, .q-run:focus-visible { outline: 2px solid var(--toolbar-accent); outline-offset: -1px; }
    .q-group { --grp-fg: var(--toolbar-err-fg); --grp-bg: var(--toolbar-err-bg); --grp-strong: var(--toolbar-err-strong); --ease: cubic-bezier(0.2, 0.8, 0.2, 1); border: 1px solid var(--toolbar-border); border-radius: 8px; background: var(--toolbar-bg-bar); overflow: clip; transition: border-color 0.15s, background 0.15s; }
    .q-group.dup { --grp-fg: var(--toolbar-warn-fg); --grp-bg: var(--toolbar-warn-bg); --grp-strong: var(--toolbar-warn-strong); }
    .q-group:hover, .q-group.open { border-color: color-mix(in srgb, var(--grp-fg) 55%, var(--toolbar-border)); }
    .q-group-head { appearance: none; display: flex; align-items: center; gap: 12px; width: 100%; padding: 8px 12px 8px 8px; border: 0; background: none; color: inherit; font: inherit; text-align: left; cursor: pointer; }
    /* top matches .panel's 10px padding so rows never show above the pinned header */
    .q-group.open .q-group-head { position: sticky; top: -10px; z-index: 1; background: var(--toolbar-bg-bar); border-bottom: 1px solid transparent; }
    .q-group-head:focus-visible { outline: 2px solid var(--grp-fg); outline-offset: -2px; }
    .q-tile { flex: none; display: flex; flex-direction: column; align-items: center; justify-content: center; min-width: 44px; height: 40px; padding: 0 6px; border-radius: 8px; background: var(--grp-bg); color: var(--grp-strong); line-height: 1.1; }
    .q-tile b { font: 700 14px ui-monospace, SFMono-Regular, Menlo, monospace; }
    .q-tile i { font-style: normal; font-size: 10px; font-weight: 700; letter-spacing: 0.06em; text-transform: uppercase; }
    .q-group-main { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
    .q-group-sub { font-size: 11px; color: var(--toolbar-fg-muted); overflow-wrap: anywhere; }
    .q-spark { flex: none; }
    .q-spark rect, .q-bar rect { fill: var(--grp-strong); }
    .q-spark rect { opacity: 0.7; }
    .q-total { flex: none; display: flex; flex-direction: column; align-items: flex-end; min-width: 56px; line-height: 1.2; }
    .q-total b { font: 600 12px ui-monospace, SFMono-Regular, Menlo, monospace; color: var(--toolbar-fg); }
    .q-total i { font-style: normal; font-size: 10px; color: var(--toolbar-fg-muted); }
    .q-chevron { flex: none; width: 16px; text-align: center; color: var(--toolbar-fg-muted); font-size: 16px; line-height: 1; transition: transform 0.25s var(--ease), color 0.15s; }
    .q-group-head:hover .q-chevron { color: var(--grp-strong); }
    .q-group.open .q-chevron { transform: rotate(90deg); color: var(--grp-strong); }
    .q-runs { display: grid; grid-template-rows: 0fr; visibility: hidden; transition: grid-template-rows 0.3s cubic-bezier(0.4, 0, 0.2, 1), visibility 0s 0.3s; }
    .q-group.open .q-runs { grid-template-rows: 1fr; visibility: visible; transition: grid-template-rows 0.25s var(--ease), visibility 0s; }
    .q-runs-clip { overflow: hidden; min-height: 0; }
    .q-runs-panel { padding: 2px 12px 6px 64px; border-top: 1px solid var(--toolbar-border); }
    .q-run { border-radius: 6px; display: flex; align-items: center; gap: 12px; padding: 6px 0; opacity: 0; transform: translateY(-4px); transition: opacity 0.2s var(--ease), transform 0.2s var(--ease), box-shadow 200ms ease; }
    .q-group.open .q-run { opacity: 1; transform: none; }
    .q-group.open .q-run:nth-child(2) { transition-delay: 0.03s; }
    .q-group.open .q-run:nth-child(3) { transition-delay: 0.06s; }
    .q-group.open .q-run:nth-child(4) { transition-delay: 0.09s; }
    .q-group.open .q-run:nth-child(n + 5) { transition-delay: 0.12s; }
    .q-run + .q-run { border-top: 1px solid color-mix(in srgb, var(--toolbar-border) 60%, transparent); }
    .q-run .q-idx { min-width: 18px; text-align: right; }
    .q-run-main { flex: 1; display: flex; flex-wrap: wrap; align-items: center; gap: 4px 10px; min-width: 0; }
    .q-run .bindings { margin: 0; padding: 0; }
    .q-run .q-loc { margin: 0; padding: 0; }
    .q-run .badge.warn { color: var(--toolbar-warn-strong); }
    .q-bar { flex: none; width: 90px; height: 4px; border-radius: 2px; background: color-mix(in srgb, var(--grp-fg) 12%, transparent); }
    .q-bar rect { transform-box: fill-box; transform-origin: left; transform: scaleX(0); transition: transform 0.4s var(--ease) 0.08s; }
    .q-group.open .q-bar rect { transform: scaleX(1); }
    .q-run-ms { flex: none; min-width: 48px; text-align: right; font-size: 11px; color: var(--toolbar-fg-muted); }
    .q-runs-foot { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 6px 0 2px; border-top: 1px solid color-mix(in srgb, var(--toolbar-border) 60%, transparent); }
    .q-run-note { font-size: 11px; color: var(--toolbar-fg-muted); }
    .q-group .q-sql { min-width: 0; }
    @media (max-width: 420px) {
      .q-group-head { flex-wrap: wrap; }
      .q-group-main { flex-basis: calc(100% - 110px); }
      .q-total { order: 5; flex-direction: row; align-items: baseline; gap: 4px; width: 100%; padding-left: 56px; }
    }
    @media (max-width: 520px) {
      .q-spark { display: none; }
      .q-runs-panel { padding-left: 12px; }
      .q-run { flex-wrap: wrap; gap: 4px 10px; }
      .q-run-main { flex-basis: calc(100% - 32px); }
      .q-bar { flex: 1; width: auto; }
    }
    .q-top { display: flex; flex-wrap: wrap; align-items: flex-start; justify-content: space-between; gap: 8px; }
    .q-idx { color: var(--toolbar-fg-muted); font-size: 11px; min-width: 18px; }
    .q-sql { flex: 1; min-width: 180px; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 12px; color: var(--toolbar-fg); white-space: pre-wrap; word-break: break-word; }
    .q-meta { display: flex; flex-wrap: wrap; align-items: center; gap: 5px; flex-shrink: 0; }
    .q-loc { margin-top: 4px; padding-left: 26px; font-size: 11px; color: var(--toolbar-fg-muted); overflow-wrap: anywhere; }
    .bindings { margin-top: 5px; padding-left: 26px; display: flex; flex-wrap: wrap; gap: 4px; }
    .binding { font-size: 11px; padding: 1px 6px; border-radius: 4px; background: var(--toolbar-bg-muted); color: var(--toolbar-fg-muted); font-family: ui-monospace, SFMono-Regular, Menlo, monospace; overflow-wrap: anywhere; }
    .badge { display: inline-flex; align-items: center; padding: 1px 6px; border-radius: 5px; font-size: 11px; font-weight: 500; background: var(--toolbar-bg-muted); color: var(--toolbar-fg-muted); }
    .badge.ok { background: var(--toolbar-ok-bg); color: var(--toolbar-ok-fg); }
    .badge.warn { background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .badge.err { background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); }
    .badge.info { background: var(--toolbar-info-bg); color: var(--toolbar-info-fg); }
    .copy-btn { appearance: none; border: 1px solid var(--toolbar-border); background: transparent; color: var(--toolbar-fg-muted); border-radius: 5px; padding: 1px 6px; font: inherit; font-size: 11px; cursor: pointer; }
    .copy-btn:hover { background: var(--toolbar-bg-hover); color: var(--toolbar-fg); }
    .copy-btn.active { border-color: var(--toolbar-accent); color: var(--toolbar-accent-fg); }
    .copy-btn:disabled, .pill-btn:disabled { opacity: 0.55; cursor: not-allowed; }
    .kv-table { width: 100%; border-collapse: collapse; table-layout: fixed; }
    .kv-table th, .kv-table td { text-align: left; padding: 6px 8px; border-bottom: 1px solid var(--toolbar-border); vertical-align: top; overflow-wrap: anywhere; }
    .kv-table th { width: 30%; max-width: 220px; color: var(--toolbar-fg-muted); font-weight: 500; }
    .split { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 16px; }
    .section-title { font-weight: 600; margin-bottom: 6px; color: var(--toolbar-fg); }
    .tl-header { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; padding: 0 0 8px; margin-bottom: 8px; border-bottom: 1px solid var(--toolbar-border); color: var(--toolbar-fg-muted); }
    .tl-stats { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
    .tl-stat { display: inline-flex; align-items: center; gap: 4px; }
    .tl-stat strong { color: var(--toolbar-fg); font-weight: 600; }
    .tl-muted { color: var(--toolbar-fg-muted); font-size: 11px; }
    .tl-dot { width: 7px; height: 7px; border-radius: 999px; display: inline-block; flex-shrink: 0; }
    .tl-dot.app { background: var(--toolbar-ok-fg); }
    .tl-dot.sql { background: var(--toolbar-accent); }
    .tl-dot.span { background: var(--toolbar-span-fg); }
    .tl-controls { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
    .seg-group { display: inline-flex; align-items: center; background: var(--toolbar-bg-muted); border: 1px solid var(--toolbar-border); border-radius: 6px; padding: 1px; gap: 1px; }
    .seg-btn { appearance: none; border: none; background: transparent; color: var(--toolbar-fg-muted); font: inherit; font-size: 11px; font-weight: 500; padding: 2px 7px; border-radius: 4px; cursor: pointer; white-space: nowrap; transition: background-color 140ms ease, color 140ms ease; }
    .seg-btn:hover { color: var(--toolbar-fg); }
    .seg-btn.active { background: var(--toolbar-bg-float); color: var(--toolbar-fg); box-shadow: 0 1px 2px rgba(0,0,0,0.12); }
    .tl-board { border: 1px solid var(--toolbar-border); border-radius: 8px; overflow: hidden; background: var(--toolbar-bg-bar); }
    .tl-ruler { display: grid; grid-template-columns: minmax(180px, 310px) 1fr 134px; align-items: center; gap: 10px; padding: 5px 10px; background: var(--toolbar-bg-muted); border-bottom: 1px solid var(--toolbar-border); font-size: 10px; font-weight: 600; text-transform: uppercase; letter-spacing: 0.03em; color: var(--toolbar-fg-muted); }
    .tl-axis { position: relative; height: 14px; text-transform: none; letter-spacing: 0; font-weight: 500; }
    .tl-tick { position: absolute; top: 0; line-height: 14px; white-space: nowrap; }
    .tl-tick.start { left: 0; }
    .tl-tick.mid { transform: translateX(-50%); }
    .tl-tick.end { right: 0; }
    .tl-ruler-timing { text-align: right; }
    .tl-item { border-bottom: 1px solid var(--toolbar-border); }
    .tl-item:last-child { border-bottom: none; }
    .tl-item-request { background: var(--toolbar-bg); }
    .tl-item.expanded { background: var(--toolbar-bg); }
    .tl-row { display: grid; grid-template-columns: minmax(180px, 310px) 1fr 134px; align-items: center; gap: 10px; min-height: 28px; padding: 4px 10px; width: 100%; }
    .tl-row-event { appearance: none; border: none; background: transparent; color: inherit; font: inherit; text-align: left; cursor: pointer; transition: background-color 120ms ease; }
    .tl-row-event:hover { background: var(--toolbar-bg-hover); }
    .tl-row-event:focus-visible { outline: 2px solid var(--toolbar-accent); outline-offset: -2px; }
    .tl-name { display: flex; align-items: center; gap: 5px; min-width: 0; overflow: hidden; padding-left: calc(var(--tl-depth, 0) * var(--tl-indent, 14px)); }
    .tl-chev { color: var(--toolbar-fg-muted); font-size: 10px; width: 10px; text-align: center; flex-shrink: 0; }
    .tl-tree { color: var(--toolbar-fg-muted); opacity: 0.55; font-size: 11px; flex-shrink: 0; }
    .tl-ord { color: var(--toolbar-fg-muted); font-size: 10px; min-width: 18px; flex-shrink: 0; }
    .tl-kind { display: inline-flex; align-items: center; justify-content: center; padding: 1px 5px; border-radius: 4px; font-size: 10px; font-weight: 600; letter-spacing: 0.02em; flex-shrink: 0; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; }
    .tl-kind.req { background: var(--toolbar-ok-bg); color: var(--toolbar-ok-fg); }
    .tl-kind.select { background: var(--toolbar-accent-bg); color: var(--toolbar-accent-fg); }
    .tl-kind.insert { background: var(--toolbar-ok-bg); color: var(--toolbar-ok-fg); }
    .tl-kind.update { background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .tl-kind.delete { background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); }
    .tl-kind.tx { background: var(--toolbar-info-bg); color: var(--toolbar-info-fg); }
    .tl-kind.span { background: var(--toolbar-span-bg); color: var(--toolbar-span-fg); }
    .tl-kind.info { background: var(--toolbar-info-bg); color: var(--toolbar-info-fg); }
    .tl-kind.warn { background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .tl-kind.err { background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); }
    .tl-kind.muted { background: var(--toolbar-bg-muted); color: var(--toolbar-fg-muted); }
    .tl-text { color: var(--toolbar-fg); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 11.5px; min-width: 0; }
    .tl-text.has-sub { flex: 0 1 auto; max-width: 58%; }
    .tl-sub { color: var(--toolbar-fg-muted); font-size: 10.5px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; min-width: 0; flex: 1 2 auto; }
    .tl-mini { font-size: 9.5px; font-weight: 600; padding: 0 4px; border-radius: 3px; flex-shrink: 0; }
    .tl-mini.warn { background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .tl-mini.info { background: var(--toolbar-info-bg); color: var(--toolbar-info-fg); }
    .tl-mini.err { background: var(--toolbar-err-bg); color: var(--toolbar-err-fg); }
    .tl-track-cell { position: relative; height: 20px; display: flex; align-items: center; overflow: hidden; background-image: linear-gradient(to right, transparent calc(25% - 1px), var(--toolbar-grid-line) calc(25% - 1px), var(--toolbar-grid-line) 25%, transparent 25%, transparent calc(50% - 1px), var(--toolbar-grid-line) calc(50% - 1px), var(--toolbar-grid-line) 50%, transparent 50%, transparent calc(75% - 1px), var(--toolbar-grid-line) calc(75% - 1px), var(--toolbar-grid-line) 75%, transparent 75%); }
    .tl-req-bar { position: relative; width: 100%; height: 10px; border-radius: 4px; background: var(--toolbar-ok-bg); border: 1px solid var(--toolbar-border); overflow: hidden; }
    .tl-seg { position: absolute; top: 0; bottom: 0; min-width: 2px; border-radius: 2px; opacity: 0.92; }
    .tl-seg.span { background: var(--toolbar-span-fg); opacity: 0.35; }
    .tl-seg.select { background: var(--toolbar-accent); }
    .tl-seg.insert { background: var(--toolbar-ok-fg); }
    .tl-seg.update { background: var(--toolbar-warn-fg); }
    .tl-seg.delete { background: var(--toolbar-err-fg); }
    .tl-seg.tx { background: var(--toolbar-info-fg); }
    .tl-seg-tick { position: absolute; top: 0; bottom: 0; width: 2px; transform: translateX(-1px); }
    .tl-seg-tick.info { background: var(--toolbar-info-fg); }
    .tl-seg-tick.warn { background: var(--toolbar-warn-fg); }
    .tl-seg-tick.err { background: var(--toolbar-err-fg); }
    .tl-seg-tick.muted { background: var(--toolbar-fg-muted); }
    .tl-bar { position: absolute; top: 4px; height: 12px; min-width: 3px; border-radius: 3px; display: block; }
    .tl-bar.select { background: var(--toolbar-accent); }
    .tl-bar.insert { background: var(--toolbar-ok-fg); }
    .tl-bar.update { background: var(--toolbar-warn-fg); }
    .tl-bar.delete { background: var(--toolbar-err-fg); }
    .tl-bar.tx { background: var(--toolbar-info-fg); }
    .tl-bar.span { background: var(--toolbar-span-fg); opacity: 0.85; }
    .tl-bar.dup { box-shadow: 0 0 0 1px var(--toolbar-warn-fg); }
    .tl-bar.slow { box-shadow: 0 0 0 1px var(--toolbar-err-fg); }
    .tl-inline-val { position: absolute; top: 50%; transform: translateY(-50%); font-size: 10px; color: var(--toolbar-fg-muted); white-space: nowrap; pointer-events: none; }
    .tl-inline-val.after { margin-left: 5px; }
    .tl-inline-val.before { transform: translate(calc(-100% - 5px), -50%); }
    .tl-pin { position: absolute; top: 50%; width: 8px; height: 8px; border-radius: 2px; transform: translate(-50%, -50%) rotate(45deg); }
    .tl-pin.info { background: var(--toolbar-info-fg); }
    .tl-pin.warn { background: var(--toolbar-warn-fg); }
    .tl-pin.err { background: var(--toolbar-err-fg); }
    .tl-pin.muted { background: var(--toolbar-fg-muted); }
    .tl-timing { display: flex; align-items: baseline; justify-content: flex-end; gap: 6px; white-space: nowrap; font-size: 11px; }
    .tl-start { color: var(--toolbar-fg-muted); font-size: 10.5px; }
    .tl-dur { color: var(--toolbar-fg); font-weight: 600; min-width: 52px; text-align: right; }
    .tl-detail { padding: 8px 12px 10px; border-top: 1px dashed var(--toolbar-border); background: var(--toolbar-bg); display: flex; flex-direction: column; gap: 6px; }
    .tl-detail .q-sql { max-height: 220px; overflow: auto; }
    .tl-bindings { margin-top: 0; padding-left: 0; }
    .tl-detail-top { display: flex; flex-wrap: wrap; align-items: flex-start; justify-content: space-between; gap: 8px; }
    .tl-detail-actions { display: flex; align-items: center; gap: 5px; flex-shrink: 0; }
    .tl-detail-meta { display: flex; flex-wrap: wrap; align-items: center; gap: 5px; }
    .tl-detail-loc { font-size: 11px; color: var(--toolbar-fg-muted); overflow-wrap: anywhere; }
    .tl-detail-msg { color: var(--toolbar-fg); white-space: pre-wrap; overflow-wrap: anywhere; }
    .tl-hint { color: var(--toolbar-fg-muted); padding: 14px 12px; text-align: center; font-size: 11.5px; }
    .msg-text { flex: 1; color: var(--toolbar-fg); overflow-wrap: anywhere; }
    .msg-empty-text { min-width: 0; }
    .msg-row-err { border-color: var(--toolbar-err-fg); }
    .msg-row-warn { border-color: var(--toolbar-warn-fg); }
    .msg-fields { margin-top: 5px; display: flex; flex-wrap: wrap; gap: 4px; }
    .msg-field { font-size: 11px; padding: 1px 6px; border-radius: 4px; background: var(--toolbar-bg-muted); color: var(--toolbar-fg); font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; overflow-wrap: anywhere; }
    .msg-field-key { color: var(--toolbar-fg-muted); }
    .msg-ctx { background: var(--toolbar-info-bg); color: var(--toolbar-info-fg); }
    .msg-ctx .msg-field-key { color: var(--toolbar-info-fg); opacity: 0.78; }
    .msg-loc { margin-top: 4px; font-size: 11px; color: var(--toolbar-fg-muted); overflow-wrap: anywhere; }
    .json-pre { margin: 0; white-space: pre-wrap; word-break: break-word; color: var(--toolbar-fg); }
    .tab.tab-empty { opacity: 0.84; }
    .tab:hover, .tab.active { opacity: 1; }
    .pill-btn { appearance: none; border: 1px solid var(--toolbar-border); cursor: pointer; font: inherit; font-size: 11px; color: var(--toolbar-info-fg); background: var(--toolbar-info-bg); }
    .pill-btn:hover:not(:disabled) { background: color-mix(in srgb, var(--toolbar-info-fg) 20%, transparent); }
    .pill-pin { appearance: none; border: 1px solid var(--toolbar-border); cursor: pointer; font: inherit; font-size: 11px; font-weight: 500; color: var(--toolbar-fg); background: var(--toolbar-bg-muted); }
    .pill-pin::before { content: ""; width: 6px; height: 6px; border-radius: 999px; background: var(--toolbar-accent); flex-shrink: 0; }
    .pill-pin:hover { background: var(--toolbar-bg-hover); }
    .history-filter-input { width: 136px; flex-shrink: 0; }
    .muted { color: var(--toolbar-fg-muted); }
    .q-summary-right { display: flex; align-items: center; gap: 6px; max-width: 100%; min-width: 0; }
    .q-summary-right .filter-input { min-width: 0; flex: 1 1 140px; }
    .q-row.q-slow { border-color: var(--toolbar-err-fg); }
    .q-runs-actions { display: flex; align-items: center; gap: 5px; }
    .sql-kw { color: var(--toolbar-sql-kw); font-weight: 600; }
    .sql-str { color: var(--toolbar-sql-str); }
    .sql-num { color: var(--toolbar-sql-num); }
    .sql-cmt { color: var(--toolbar-sql-cmt); font-style: italic; }
    .sql-param { color: var(--toolbar-sql-param); font-weight: 600; }
    .loc-link { color: var(--toolbar-info-fg); text-decoration: none; border-radius: 3px; }
    .loc-link:hover { text-decoration: underline; }
    .explain-box { margin-top: 8px; border: 1px solid var(--toolbar-border-float); border-radius: 6px; background: var(--toolbar-bg); padding: 8px 10px; display: flex; flex-direction: column; gap: 6px; }
    .explain-err { border-color: var(--toolbar-err-fg); background: var(--toolbar-err-bg); }
    .explain-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
    .explain-head-left { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
    .explain-head-actions { display: inline-flex; align-items: center; gap: 5px; flex-shrink: 0; }
    .explain-title { font-weight: 600; font-size: 11px; color: var(--toolbar-fg); text-transform: uppercase; letter-spacing: 0.04em; }
    .explain-msg { color: var(--toolbar-err-fg); font-size: 11.5px; }
    .explain-warnings { display: flex; flex-direction: column; gap: 4px; }
    .explain-warn-item { display: flex; align-items: center; gap: 6px; font-size: 11.5px; color: var(--toolbar-warn-fg); }
    .explain-note { font-size: 11px; color: var(--toolbar-fg-muted); }
    .explain-row-warn td { background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .table-wrap { overflow-x: auto; }
    .data-table { width: 100%; border-collapse: collapse; font-size: 11.5px; }
    .data-table th, .data-table td { text-align: left; padding: 5px 8px; border-bottom: 1px solid var(--toolbar-border); vertical-align: top; overflow-wrap: anywhere; }
    .data-table th { color: var(--toolbar-fg-muted); font-weight: 600; background: var(--toolbar-bg-muted); white-space: nowrap; }
    .route-actions { display: flex; justify-content: flex-end; margin-bottom: 6px; }
    .routes-browser { margin-top: 12px; padding-top: 10px; border-top: 1px solid var(--toolbar-border); }
    .route-current td { background: var(--toolbar-accent-bg); }
    .chip-list { display: flex; flex-wrap: wrap; gap: 4px; }
    .redirect-banner { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; padding: 7px 10px; margin-bottom: 8px; border-radius: 7px; border: 1px solid var(--toolbar-info-fg); background: var(--toolbar-info-bg); color: var(--toolbar-info-fg); }
    .redirect-actions { display: inline-flex; align-items: center; gap: 5px; flex-shrink: 0; }
    .redirect-out { border-color: var(--toolbar-warn-fg); background: var(--toolbar-warn-bg); color: var(--toolbar-warn-fg); }
    .req-section { margin-bottom: 12px; }
    .exc-card { border-color: var(--toolbar-err-fg); }
    .exc-type { font-weight: 600; color: var(--toolbar-err-fg); flex: 1; overflow-wrap: anywhere; }
    .exc-msg { margin-top: 5px; color: var(--toolbar-fg); white-space: pre-wrap; overflow-wrap: anywhere; }
    .exc-chain { margin: 6px 0 0; padding-left: 20px; color: var(--toolbar-fg-muted); font-size: 11px; display: flex; flex-direction: column; gap: 3px; }
    .toolbar-details { border: 1px solid var(--toolbar-border); border-radius: 6px; background: var(--toolbar-bg); padding: 6px 8px; margin-top: 6px; }
    .toolbar-details summary { cursor: pointer; font-weight: 600; color: var(--toolbar-fg); display: flex; align-items: center; gap: 6px; list-style: none; }
    .toolbar-details summary::-webkit-details-marker { display: none; }
    .toolbar-details summary::before { content: "▸"; color: var(--toolbar-fg-muted); font-size: 10px; }
    .toolbar-details[open] summary::before { content: "▾"; }
    .details-err { border-color: var(--toolbar-err-fg); background: var(--toolbar-err-bg); }
    .details-body { margin-top: 6px; padding-top: 6px; border-top: 1px solid var(--toolbar-border); max-height: 280px; overflow: auto; }
    .session-card { border: 1px solid var(--toolbar-border); border-radius: 8px; padding: 8px 10px; margin-bottom: 10px; background: var(--toolbar-bg-bar); }
    .session-card-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; margin-bottom: 6px; }
    .session-card-head .section-title { margin-bottom: 0; }
    .session-err { border-color: var(--toolbar-err-fg); background: var(--toolbar-err-bg); }
    .session-info { border-color: var(--toolbar-info-fg); background: var(--toolbar-info-bg); }
    .http-err { margin-top: 6px; padding: 6px 8px; font-size: 11px; }
    .mail-kv { margin-top: 6px; }
    @media (prefers-reduced-motion: reduce) { .mini-btn, .q-row, .seg-btn, .tl-row-event, .resizer::after { transition: none; } .q-group, .q-group * { transition: none !important; } }
    @media (max-width: 960px) { .pill-duration { display: none; } }
    @media (max-width: 720px) { .split { grid-template-columns: 1fr; } .pill { display: none; } .select { max-width: 150px; } .history-filter-input { width: 100px; } .tl-ruler, .tl-row { grid-template-columns: minmax(120px, 160px) 1fr 68px; gap: 6px; } .tl-start, .tl-sub, .tl-tick.q1, .tl-tick.q3 { display: none; } .tl-text.has-sub { max-width: none; } .tl-name { --tl-indent: 8px; } }
    @media (max-width: 520px) { .brand-label { display: none; } .history-filter-input { width: 76px; } .select { max-width: 84px; } .tl-inline-val, .tl-tick.q2 { display: none; } }
  `;

  const host = document.createElement("div");
  host.id = "laravel-rs-toolbar";
  window.__LARAVEL_RS_TOOLBAR_HOST__ = host;
  document.documentElement.appendChild(host);
  const shadow = host.attachShadow({ mode: "open" });

  const supportsAdopted =
    typeof CSSStyleSheet !== "undefined" &&
    "replaceSync" in CSSStyleSheet.prototype &&
    "adoptedStyleSheets" in shadow;
  let themeSheet = null;
  let themeStyleEl = null;

  if (supportsAdopted) {
    const baseSheet = new CSSStyleSheet();
    baseSheet.replaceSync(BASE_CSS);
    themeSheet = new CSSStyleSheet();
    shadow.adoptedStyleSheets = [baseSheet, themeSheet];
  } else {
    themeStyleEl = document.createElement("style");
    const baseStyleEl = document.createElement("style");
    if (styleNonce) {
      themeStyleEl.setAttribute("nonce", styleNonce);
      baseStyleEl.setAttribute("nonce", styleNonce);
    }
    baseStyleEl.textContent = BASE_CSS;
    shadow.append(themeStyleEl, baseStyleEl);
  }

  const wrapper = document.createElement("div");
  wrapper.innerHTML = `
    <button type="button" class="mini-btn" id="restore-btn" title="Restore Toolbar (Alt+Shift+L)" aria-label="Restore Toolbar" hidden></button>
    <div class="shell" id="shell" role="region" aria-label="Laravel Toolbar" hidden>
      <div class="resizer" id="resizer" role="separator" aria-orientation="horizontal" aria-label="Resize Toolbar panel" aria-valuemin="${MIN_PANEL_HEIGHT}" aria-valuemax="${DEFAULT_MAX_PANEL_HEIGHT}" aria-valuenow="${DEFAULT_PANEL_HEIGHT}" tabindex="0" hidden></div>
      <div class="bar">
        <div class="bar-left">
          <button type="button" class="brand" id="brand-btn" data-action="toggle-open" title="Toggle Toolbar (Alt+Shift+L)" aria-label="Toggle Laravel Toolbar" aria-expanded="false"><span class="dot"></span><span class="brand-label">Toolbar</span></button>
          <div class="tabs-wrap">
            <div class="tabs" id="tabs" role="tablist" aria-label="Toolbar collectors"></div>
            <div class="more-tabs-wrap" id="more-tabs-wrap" hidden>
              <button type="button" class="tab more-tabs-btn" id="more-tabs-btn" data-action="toggle-more-tabs" aria-haspopup="menu" aria-expanded="false" aria-controls="more-tabs-menu" title="Show empty tabs"></button>
              <div class="bar-menu more-tabs-menu" id="more-tabs-menu" role="menu" aria-label="Empty collectors" hidden></div>
            </div>
          </div>
        </div>
        <div class="bar-right">
          <div id="pills"></div>
          <button type="button" class="icon-btn" id="history-filter-btn" data-action="toggle-history-filter" title="Filter captured requests" aria-label="Filter captured requests" aria-expanded="false" aria-controls="history-filter-input" hidden><svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="7" cy="7" r="4.5"/><path d="m10.5 10.5 3 3"/></svg></button>
          <input type="search" class="filter-input history-filter-input" id="history-filter-input" data-action="filter-history" placeholder="Filter GET, 5xx, /path…" aria-label="Filter request history" hidden />
          <span class="select-wrap" id="req-select-wrap" hidden>
            <select class="select mono" id="req-select" aria-label="Select captured request" hidden></select>
            <svg class="select-chevron" width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 4.5 6 7.5 9 4.5"/></svg>
          </span>
          <button type="button" class="icon-btn ai-bar-btn" id="bar-copy-ai-btn" data-action="copy-ai" title="Copy AI diagnostic report (Alt+Shift+C)" aria-label="Copy AI diagnostic report" aria-live="polite" hidden><svg class="ai-icon-default" width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M8 1.75 9.7 6.3 14.25 8 9.7 9.7 8 14.25 6.3 9.7 1.75 8 6.3 6.3Z"/></svg><svg class="ai-icon-ok" width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.25 8.5 6.5 11.75 12.75 4.75"/></svg><svg class="ai-icon-err" width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m4.5 4.5 7 7m0-7-7 7"/></svg></button>
          <div class="bar-menu-wrap" id="actions-menu-wrap">
            <button type="button" class="icon-btn" id="actions-menu-btn" data-action="toggle-actions-menu" title="More actions (Pin, Copy AI, Diff, JSON, Clear)" aria-label="More actions" aria-haspopup="menu" aria-expanded="false" aria-controls="actions-menu">⋯</button>
            <div class="bar-menu actions-menu" id="actions-menu" role="menu" aria-label="Request actions" hidden>
              <button type="button" class="bar-menu-item" id="pin-btn" role="menuitemcheckbox" data-action="toggle-pin" title="Pin selected request (pause auto-follow)" aria-label="Pin selected request" aria-checked="false" aria-pressed="false" hidden>Pin</button>
              <button type="button" class="bar-menu-item" id="copy-ai-btn" role="menuitem" data-action="copy-ai" title="Copy Markdown diagnostic report for AI / GitHub issues (Alt+Shift+C)" aria-live="polite" hidden>Copy AI</button>
              <button type="button" class="bar-menu-item" id="copy-chain-ai-btn" role="menuitem" data-action="copy-chain-ai" title="Copy redirect chain diagnostic report for AI" aria-live="polite" hidden>Copy Redirect Chain</button>
              <button type="button" class="bar-menu-item" id="copy-diff-ai-btn" role="menuitem" data-action="copy-diff-ai" title="Copy before/after diff against previous request to this route" aria-live="polite" hidden>Copy Diff vs prev</button>
              <button type="button" class="bar-menu-item" id="export-json-btn" role="menuitem" data-action="export-json" title="Download request profile as JSON" hidden>JSON</button>
              <div class="bar-menu-sep" id="actions-menu-sep" role="separator" hidden></div>
              <button type="button" class="bar-menu-item danger" role="menuitem" data-action="clear" title="Clear request history">Clear</button>
            </div>
          </div>
          <button type="button" class="icon-btn" id="toggle-btn" data-action="toggle-open" aria-label="Expand Toolbar" aria-expanded="false">▲</button>
          <button type="button" class="icon-btn" data-action="minimize" title="Minimize to bottom-left corner" aria-label="Minimize Toolbar">↙</button>
        </div>
      </div>
      <div class="panel" id="panel" role="tabpanel" hidden></div>
    </div>
  `;
  shadow.appendChild(wrapper);

  const el = {
    restore: shadow.getElementById("restore-btn"),
    shell: shadow.getElementById("shell"),
    resizer: shadow.getElementById("resizer"),
    brandBtn: shadow.getElementById("brand-btn"),
    tabs: shadow.getElementById("tabs"),
    moreTabsWrap: shadow.getElementById("more-tabs-wrap"),
    moreTabsBtn: shadow.getElementById("more-tabs-btn"),
    moreTabsMenu: shadow.getElementById("more-tabs-menu"),
    pills: shadow.getElementById("pills"),
    historyFilterBtn: shadow.getElementById("history-filter-btn"),
    historyFilterInput: shadow.getElementById("history-filter-input"),
    selectWrap: shadow.getElementById("req-select-wrap"),
    select: shadow.getElementById("req-select"),
    actionsMenuBtn: shadow.getElementById("actions-menu-btn"),
    actionsMenu: shadow.getElementById("actions-menu"),
    actionsMenuSep: shadow.getElementById("actions-menu-sep"),
    pinBtn: shadow.getElementById("pin-btn"),
    barCopyAiBtn: shadow.getElementById("bar-copy-ai-btn"),
    copyAiBtn: shadow.getElementById("copy-ai-btn"),
    copyChainAiBtn: shadow.getElementById("copy-chain-ai-btn"),
    copyDiffAiBtn: shadow.getElementById("copy-diff-ai-btn"),
    exportJsonBtn: shadow.getElementById("export-json-btn"),
    toggleBtn: shadow.getElementById("toggle-btn"),
    panel: shadow.getElementById("panel"),
  };

  // ── History Filter, Export (Copy AI / JSON) & Transport ──

  function matchesHistoryFilter(r, rawFilter) {
    const tokens = String(rawFilter || "")
      .trim()
      .toLowerCase()
      .split(/\s+/)
      .filter(Boolean);
    if (!tokens.length) return true;
    const statusNum = Number(r?.status) || 0;
    const haystack =
      `${r?.method || ""} ${r?.path || ""}${r?.query_string ? `?${r.query_string}` : ""} ${statusNum} ${r?.inertia_component || ""}`.toLowerCase();
    return tokens.every((tok) => {
      if (/^[1-5]xx$/.test(tok)) {
        return Math.floor(statusNum / 100) === Number(tok[0]);
      }
      if (/^\d{3}$/.test(tok)) {
        return String(statusNum) === tok;
      }
      return haystack.includes(tok);
    });
  }

  function buildMetaTooltip(meta) {
    if (!meta || typeof meta !== "object") return "";
    const parts = [];
    if (meta.app_env) parts.push(meta.app_env);
    if (meta.laravel_version) parts.push(`Laravel ${meta.laravel_version}`);
    if (meta.toolbar_version) parts.push(`Toolbar ${meta.toolbar_version}`);
    if (typeof meta.app_debug === "boolean") parts.push(`debug: ${meta.app_debug ? "on" : "off"}`);
    if (typeof meta.active_requests === "number") parts.push(`active: ${meta.active_requests}`);
    if (typeof meta.memory_rss_bytes === "number" && meta.memory_rss_bytes > 0) {
      parts.push(`RSS: ${formatBytes(meta.memory_rss_bytes)}`);
    }
    if (typeof meta.uptime_secs === "number") parts.push(`up: ${formatUptime(meta.uptime_secs)}`);
    return parts.join(" · ");
  }

  function buildDurationTooltip(summary, meta) {
    const parts = [];
    if (summary) {
      if (Number(summary.query_count) > 0 || Number(summary.total_query_ms) > 0) {
        parts.push(`${summary.query_count} SQL (${formatMs(summary.total_query_ms)})`);
      }
      if (Number(summary.response_bytes) > 0) parts.push(formatBytes(summary.response_bytes));
      if (summary.inertia_component) parts.push(`Inertia ${summary.inertia_component}`);
      if (summary.user_label) parts.push(summary.user_label);
    }
    const metaInfo = buildMetaTooltip(meta);
    if (metaInfo) parts.push(metaInfo);
    return parts.join(" · ");
  }

  function flashButtonLabel(btn, nextLabel, restoreLabel) {
    if (!btn) return;
    btn.textContent = nextLabel;
    const prevTimer = copyTimers.get(btn);
    if (prevTimer) clearTimeout(prevTimer);
    copyTimers.set(
      btn,
      setTimeout(() => {
        btn.textContent = restoreLabel;
      }, COPY_FEEDBACK_MS),
    );
  }

  function flashCopyFeedback(btn, ok, restoreLabel = "Copy AI") {
    if (!btn) return;
    if (btn.classList?.contains("ai-bar-btn")) {
      const prevTimer = copyTimers.get(btn);
      if (prevTimer) clearTimeout(prevTimer);
      btn.classList.remove("copy-ok", "copy-err");
      btn.classList.add(ok ? "copy-ok" : "copy-err");
      btn.setAttribute("aria-label", ok ? "Copied AI report" : "Failed to copy AI report");
      copyTimers.set(
        btn,
        setTimeout(() => {
          btn.classList.remove("copy-ok", "copy-err");
          btn.setAttribute("aria-label", "Copy AI diagnostic report");
        }, COPY_FEEDBACK_MS),
      );
      return;
    }
    flashButtonLabel(btn, ok ? "Copied" : "Failed", restoreLabel);
  }

  function mdInlineText(value) {
    return String(value ?? "")
      .replace(/\s+/g, " ")
      .trim()
      .replace(/[\\`[\]<>]/g, "\\$&");
  }

  function mdInlineCode(value) {
    const text = String(value ?? "")
      .replace(/[\r\n]+/g, " ")
      .trim();
    let longest = 0;
    for (const m of text.matchAll(/`+/g)) {
      if (m[0].length > longest) longest = m[0].length;
    }
    const fence = "`".repeat(longest + 1);
    const needsPad = text.startsWith("`") || text.endsWith("`");
    return needsPad ? `${fence} ${text} ${fence}` : `${fence}${text}${fence}`;
  }

  function mdCodeBlock(lang, content) {
    const text = String(content ?? "").replace(/\r\n/g, "\n");
    let longest = 2;
    for (const m of text.matchAll(/`+/g)) {
      if (m[0].length > longest) longest = m[0].length;
    }
    const fence = "`".repeat(longest + 1);
    const safeLang = String(lang || "").replace(/[^a-zA-Z0-9_-]/g, "");
    return `${fence}${safeLang}\n${text}\n${fence}`;
  }

  function mdTableCell(value) {
    return mdInlineText(value).replace(/\|/g, "\\|");
  }

  function compactJsonBlock(value, maxChars = AI_REPORT_MAX_JSON_CHARS) {
    let raw;
    try {
      raw = typeof value === "string" ? value : JSON.stringify(value, null, 2);
    } catch {
      raw = String(value ?? "");
    }
    if (raw.length > maxChars) {
      raw = `${raw.slice(0, maxChars)}\n… [truncated]`;
    }
    return mdCodeBlock("json", raw);
  }

  function summarizeJsonSchema(value, depth = 0) {
    if (value === null) return "null";
    if (value === undefined) return "undefined";
    const t = typeof value;
    if (t === "boolean" || t === "number" || t === "string") return t;
    if (Array.isArray(value)) {
      if (!value.length) return "Array(0)";
      if (depth >= 3) return `Array(${value.length})`;
      return `Array(${value.length}) [${summarizeJsonSchema(value[0], depth + 1)}]`;
    }
    if (t === "object") {
      const keys = Object.keys(value);
      if (!keys.length) return "{}";
      if (depth >= 3) return `{… ${keys.length} keys}`;
      const limit = depth === 0 ? 12 : 6;
      const shown = keys
        .slice(0, limit)
        .map((k) => `${k}: ${summarizeJsonSchema(value[k], depth + 1)}`);
      if (keys.length > limit) shown.push(`… +${keys.length - limit} more`);
      return `{ ${shown.join(", ")} }`;
    }
    return t;
  }

  function formatBindingsInline(bindings, limit = 10) {
    if (!Array.isArray(bindings) || !bindings.length) return "";
    const shown = bindings.slice(0, limit).map((b) => {
      if (b && b.value !== null && b.value !== undefined) {
        return truncateStr(String(b.value), 60);
      }
      return `<${b?.type_name || "opaque"}>`;
    });
    if (bindings.length > limit) shown.push(`… +${bindings.length - limit} more`);
    return `[${shown.join(", ")}]`;
  }

  function buildExplainMarkdown(explainEntry) {
    if (!explainEntry || explainEntry.loading || explainEntry.error || !explainEntry.data) {
      return [];
    }
    const res = explainEntry.data;
    const lines = [];
    const driver = res.driver ? ` (${mdInlineText(res.driver)})` : "";
    const dur =
      typeof explainEntry.durationMs === "number" ? ` — ${formatMs(explainEntry.durationMs)}` : "";
    lines.push(`### EXPLAIN Plan${driver}${dur}`);
    const warnings = Array.isArray(res.warnings) ? res.warnings : [];
    if (warnings.length) {
      for (const w of warnings) {
        lines.push(`- **Warning:** ${mdInlineText(w)}`);
      }
    }
    if (res.note) {
      lines.push(`- **Note:** ${mdInlineText(res.note)}`);
    }
    const cols = Array.isArray(res.columns) ? res.columns : [];
    const rows = Array.isArray(res.rows) ? res.rows : [];
    if (cols.length) {
      lines.push("");
      lines.push(`| ${cols.map(mdTableCell).join(" | ")} |`);
      lines.push(`| ${cols.map(() => "---").join(" | ")} |`);
      for (const r of rows.slice(0, AI_REPORT_MAX_EXPLAIN_ROWS)) {
        const cells = cols.map((_, i) => {
          const cell = Array.isArray(r) ? r[i] : null;
          if (cell === null || cell === undefined) return "NULL";
          if (typeof cell === "object") {
            try {
              return mdTableCell(JSON.stringify(cell));
            } catch {
              return mdTableCell(String(cell));
            }
          }
          return mdTableCell(String(cell));
        });
        lines.push(`| ${cells.join(" | ")} |`);
      }
      if (rows.length > AI_REPORT_MAX_EXPLAIN_ROWS) {
        lines.push(`_… ${rows.length - AI_REPORT_MAX_EXPLAIN_ROWS} more EXPLAIN rows omitted_`);
      }
    }
    return lines;
  }

  function collectorData(detail, id) {
    return detail?.collectors?.find((c) => c.id === id)?.data || null;
  }

  function requestTitle(summary, detail) {
    const req = detail || summary || {};
    const qs = req.query_string ? `?${mdInlineText(req.query_string)}` : "";
    return `${mdInlineText(req.method || "GET")} ${mdInlineText(req.path || "/")}${qs}`;
  }

  function extractValidationErrors(sessionData, viewsData) {
    if (!isEmptyValue(sessionData?.errors)) return sessionData.errors;
    const inertia = viewsData?.inertia;
    if (!isEmptyValue(inertia?.errors)) return inertia.errors;
    if (!isEmptyValue(inertia?.props?.errors)) return inertia.props.errors;
    return null;
  }

  function extractFlashData(sessionData, viewsData) {
    if (!isEmptyValue(sessionData?.flash)) return sessionData.flash;
    const inertia = viewsData?.inertia;
    if (!isEmptyValue(inertia?.flash)) return inertia.flash;
    if (!isEmptyValue(inertia?.props?.flash)) return inertia.props.flash;
    return null;
  }

  function buildAiReport(summary, detail) {
    const req = detail || summary || {};
    const reqId = detail?.id || summary?.id || "";
    const lines = [`# Toolbar Request Report: ${requestTitle(summary, detail)}`, ""];

    const route = collectorData(detail, "route");
    const requestData = collectorData(detail, "request");
    const sessionData = collectorData(detail, "session");
    const viewsData = collectorData(detail, "views");
    const timelineData = collectorData(detail, "timeline");
    const exceptions = collectorData(detail, "exceptions");
    const queries = collectorData(detail, "queries");
    const cache = collectorData(detail, "cache");
    const http = collectorData(detail, "http_client");
    const messages = collectorData(detail, "messages");

    lines.push("## Overview");
    lines.push(`- **Status:** ${req.status ?? "—"}`);
    lines.push(`- **Duration:** ${formatMs(Number(req.duration_ms) || 0)}`);
    const respBytes =
      Number(requestData?.response_bytes) ||
      Number(detail?.response_bytes) ||
      Number(summary?.response_bytes) ||
      0;
    if (respBytes > 0) {
      lines.push(`- **Response Size:** ${formatBytes(respBytes)}`);
    }
    const inertiaComp =
      viewsData?.inertia?.component || detail?.inertia_component || summary?.inertia_component;
    if (inertiaComp) lines.push(`- **Inertia:** ${mdInlineText(inertiaComp)}`);
    const userLabel = detail?.user_label || summary?.user_label;
    if (userLabel) lines.push(`- **User:** ${mdInlineText(userLabel)}`);
    if (state.meta?.app_env) {
      lines.push(
        `- **Environment:** ${mdInlineText(state.meta.app_env)} (Laravel ${mdInlineText(state.meta.laravel_version || "?")}, Toolbar ${mdInlineText(state.meta.toolbar_version || "?")})`,
      );
    }
    if (route?.uri || route?.handler) {
      lines.push(
        `- **Route:** ${mdInlineCode(route.uri || "—")} -> ${mdInlineCode(route.handler || "—")}`,
      );
    }
    if (Array.isArray(route?.middleware) && route.middleware.length) {
      lines.push(`- **Middleware:** ${route.middleware.map(mdInlineText).join(", ")}`);
    }
    const redirectFrom =
      requestData?.redirect_from_label ||
      detail?.redirect_from_label ||
      summary?.redirect_from_label;
    const redirectTo = requestData?.redirect_to || detail?.redirect_to || summary?.redirect_to;
    if (redirectFrom) lines.push(`- **Redirected From:** ${mdInlineText(redirectFrom)}`);
    if (redirectTo) lines.push(`- **Redirected To:** ${mdInlineText(redirectTo)}`);

    const queryEntries = queryParamEntries(requestData?.query_params);
    const hasInput = !isEmptyValue(requestData?.input);
    if (queryEntries.length || hasInput) {
      lines.push("", "## Request Input");
      if (queryEntries.length) {
        lines.push(
          `- **Query Params:** ${queryEntries
            .slice(0, 20)
            .map(
              ([k, v]) =>
                `${mdInlineCode(k)}=${mdInlineCode(truncateStr(typeof v === "string" ? v : JSON.stringify(v), 80))}`,
            )
            .join(", ")}`,
        );
      }
      if (hasInput) {
        lines.push(compactJsonBlock(requestData.input));
      }
    }

    const validationErrors = extractValidationErrors(sessionData, viewsData);
    const flashData = extractFlashData(sessionData, viewsData);
    if (validationErrors || flashData) {
      lines.push("", "## Validation Errors & Flash");
      if (validationErrors) {
        lines.push("- **Validation Errors:**");
        lines.push(compactJsonBlock(validationErrors));
      }
      if (flashData) {
        lines.push("- **Flash:**");
        lines.push(compactJsonBlock(flashData, 600));
      }
    }

    const inertia =
      viewsData?.inertia && typeof viewsData.inertia === "object" ? viewsData.inertia : null;
    const templates = Array.isArray(viewsData?.templates) ? viewsData.templates : [];
    if (inertia || templates.length) {
      lines.push("", "## Views");
      if (inertia) {
        const mode = viewsData.is_inertia_xhr ? "XHR" : "Initial HTML";
        lines.push(
          `- **Inertia Component:** ${mdInlineCode(inertia.component || "unknown")} (${mode})`,
        );
        if (
          inertia.props &&
          typeof inertia.props === "object" &&
          Object.keys(inertia.props).length
        ) {
          lines.push(`- **Props Shape:** ${mdInlineCode(summarizeJsonSchema(inertia.props, 0))}`);
        }
      }
      if (templates.length) {
        lines.push(
          `- **Templates (${templates.length}):** ${templates
            .slice(0, 10)
            .map(
              (t) =>
                `${mdInlineCode(t.name || "template")} (${mdInlineText(t.engine || "view")}, ${formatMs(Number(t.duration_ms) || 0)})`,
            )
            .join(", ")}`,
        );
      }
    }

    const excItems = Array.isArray(exceptions?.items) ? exceptions.items : [];
    if (excItems.length) {
      lines.push("", `## Exceptions (${excItems.length})`);
      for (const ex of excItems) {
        lines.push(
          `- **[${ex.status ?? 500}] ${mdInlineCode(ex.error_type || "Error")}**: ${mdInlineText(ex.message || "")}`,
        );
        if (ex.location) lines.push(`  - Location: ${mdInlineCode(ex.location)}`);
        if (Array.isArray(ex.chain) && ex.chain.length) {
          lines.push(`  - Cause chain: ${ex.chain.map(mdInlineText).join(" -> ")}`);
        }
      }
    }

    const statements = Array.isArray(queries?.statements) ? queries.statements : [];
    if (statements.length) {
      const nPlusOne = findNPlusOne(statements);
      const threshold = slowThresholdMs(queries);
      const slowCount = statements.filter((q) => elapsed(q) >= threshold).length;
      lines.push(
        "",
        `## SQL Queries (${queries?.count ?? statements.length} statements, ${formatMs(Number(queries?.total_ms) || 0)} total)`,
      );
      if (Number(queries?.duplicate_count) > 0) {
        lines.push(`- **Exact Duplicates:** ${queries.duplicate_count}`);
      }
      if (slowCount > 0) {
        lines.push(`- **Slow Queries (≥${threshold}ms):** ${slowCount}`);
      }
      if (nPlusOne.size) {
        lines.push("- **N+1 Suspects:**");
        for (const [sql, group] of nPlusOne) {
          const locs = [
            ...new Set(
              statements.filter((s) => s.sql === sql && s.location).map((s) => s.location),
            ),
          ];
          const locSuffix = locs.length === 1 ? ` (${mdInlineText(locs[0])})` : "";
          lines.push(
            `  - ${group.count}× (${formatMs(group.ms)} total): ${mdInlineCode(truncateStr(sql, 200))}${locSuffix}`,
          );
        }
      }
      const indexed = statements.map((q, idx) => ({ q, idx }));
      const slowest = [...indexed]
        .sort((a, b) => elapsed(b.q) - elapsed(a.q))
        .slice(0, AI_REPORT_MAX_SLOWEST_QUERIES);
      const explainedIndices = new Set();
      lines.push("- **Slowest Statements:**");
      for (const { q, idx } of slowest) {
        const loc = q.location ? ` (${mdInlineText(q.location)})` : "";
        const bindStr = formatBindingsInline(q.bindings);
        const bindPart = bindStr ? ` — bindings: ${mdInlineCode(bindStr)}` : "";
        lines.push(
          `  - ${formatMs(elapsed(q))}: ${mdInlineCode(truncateStr(q.sql, 200))}${loc}${bindPart}`,
        );
        const exp = reqId ? state.explains.get(`${reqId}:${idx}`) : null;
        if (exp && !exp.loading && !exp.error && exp.data) {
          explainedIndices.add(idx);
          const warnSummary =
            Array.isArray(exp.data.warnings) && exp.data.warnings.length
              ? `Warnings: ${exp.data.warnings.map(mdInlineText).join("; ")}`
              : "No full scan warnings";
          lines.push(`    - EXPLAIN: ${warnSummary}`);
        }
      }
      // Include full EXPLAIN tables for any cached EXPLAIN plans on this request
      if (reqId) {
        for (let idx = 0; idx < statements.length; idx += 1) {
          const exp = state.explains.get(`${reqId}:${idx}`);
          const expLines = buildExplainMarkdown(exp);
          if (expLines.length) {
            lines.push("", ...expLines);
            if (!explainedIndices.has(idx)) {
              lines.push(
                `_Query #${idx + 1}:_ ${mdInlineCode(truncateStr(statements[idx]?.sql || "", 160))}`,
              );
            }
          }
        }
      }
    }

    if (timelineData) {
      const ctx = computeTimelineContext(timelineData, detail);
      if (ctx.rawTotal > 0 || ctx.allEvents.length > 0) {
        const httpSum = ctx.httpEvents.reduce((s, e) => s + (Number(e.duration_ms) || 0), 0);
        const cacheSum = ctx.cacheEvents.reduce((s, e) => s + (Number(e.duration_ms) || 0), 0);
        const viewSum = ctx.viewEvents.reduce((s, e) => s + (Number(e.duration_ms) || 0), 0);
        const breakdown = [
          `App ${formatMs(ctx.appMs)} (${ctx.appSharePct.toFixed(0)}%)`,
          `SQL ${ctx.queryEvents.length}q ${formatMs(ctx.sqlSumMs)} (${ctx.sqlSharePct.toFixed(0)}%)`,
        ];
        if (ctx.httpEvents.length)
          breakdown.push(`HTTP ${ctx.httpEvents.length} (${formatMs(httpSum)})`);
        if (ctx.cacheEvents.length)
          breakdown.push(`Cache ${ctx.cacheEvents.length} (${formatMs(cacheSum)})`);
        if (ctx.viewEvents.length)
          breakdown.push(`Views ${ctx.viewEvents.length} (${formatMs(viewSum)})`);
        lines.push("", `## Timeline (${formatMs(ctx.rawTotal)})`);
        lines.push(`- **Breakdown:** ${breakdown.join(" · ")}`);
        if (ctx.spanEvents.length) {
          const topSpans = [...ctx.spanEvents]
            .sort((a, b) => (Number(b.duration_ms) || 0) - (Number(a.duration_ms) || 0))
            .slice(0, AI_REPORT_MAX_SPANS);
          lines.push("- **Top Spans:**");
          for (const sp of topSpans) {
            lines.push(
              `  - ${mdInlineCode(sp.label || "span")}: ${formatMs(Number(sp.duration_ms) || 0)} (at +${formatMs(Number(sp.start_ms) || 0)})`,
            );
          }
        }
      }
    }

    if (cache && Number(cache.count) > 0) {
      const rate =
        typeof cache.hit_rate_pct === "number"
          ? `${cache.hit_rate_pct.toFixed(1)}% hit rate, `
          : "";
      lines.push(
        "",
        `## Cache (${cache.count} ops, ${rate}${formatMs(Number(cache.total_ms) || 0)})`,
      );
      lines.push(
        `- Hits: ${cache.hits || 0}, Misses: ${cache.misses || 0}, Writes: ${cache.writes || 0}, Forgets: ${cache.forgets || 0}, Flushes: ${cache.flushes || 0}`,
      );
    }

    const httpCalls = Array.isArray(http?.requests) ? http.requests : [];
    if (httpCalls.length) {
      lines.push(
        "",
        `## Outbound HTTP (${httpCalls.length} calls, ${http.failed_count || 0} failed, ${formatMs(Number(http.total_ms) || 0)})`,
      );
      for (const call of httpCalls.slice(0, AI_REPORT_MAX_HTTP_CALLS)) {
        const statusStr = call.status != null ? String(call.status) : "ERR";
        const errStr = call.error ? ` — ${mdInlineText(call.error)}` : "";
        lines.push(
          `- ${mdInlineCode(`${call.method || "GET"} ${call.url || ""}`)} [${statusStr}] (${formatMs(Number(call.duration_ms) || 0)})${errStr}`,
        );
      }
    }

    const msgItems = Array.isArray(messages)
      ? messages
      : Array.isArray(messages?.items)
        ? messages.items
        : [];
    const importantMsgs = msgItems.filter((m) => m?.level === "error" || m?.level === "warn");
    if (importantMsgs.length) {
      lines.push("", `## Warnings & Errors (${importantMsgs.length})`);
      for (const m of importantMsgs.slice(0, AI_REPORT_MAX_MESSAGES)) {
        const loc = m.location ? ` (${mdInlineText(m.location)})` : "";
        const target = m.target ? ` [${mdInlineText(m.target)}]` : "";
        lines.push(
          `- **${mdInlineText(String(m.level || "warn").toUpperCase())}**${target}: ${mdInlineText(m.message || "")}${loc}`,
        );
        const fields = objectEntries(m.fields);
        if (fields.length) {
          lines.push(
            `  - Fields: ${fields
              .slice(0, 8)
              .map(
                ([k, v]) => `${mdInlineCode(k)}=${mdInlineCode(truncateStr(String(v ?? ""), 80))}`,
              )
              .join(", ")}`,
          );
        }
      }
    }

    return lines.join("\n");
  }

  function buildExceptionAiReport(summary, detail, excIdx) {
    const exceptions = collectorData(detail, "exceptions");
    const items = Array.isArray(exceptions?.items) ? exceptions.items : [];
    const ex = items[excIdx];
    if (!ex) return buildAiReport(summary, detail);

    const route = collectorData(detail, "route");
    const requestData = collectorData(detail, "request");
    const queries = collectorData(detail, "queries");
    const messages = collectorData(detail, "messages");

    const lines = [
      `# Exception Report: ${mdInlineText(ex.error_type || "Error")} (${requestTitle(summary, detail)})`,
      "",
      "## Exception",
      `- **Type:** ${mdInlineCode(ex.error_type || "Error")}`,
      `- **Status:** ${ex.status ?? detail?.status ?? 500}`,
      `- **Message:** ${mdInlineText(ex.message || "(no message)")}`,
    ];
    if (ex.location) lines.push(`- **Location:** ${mdInlineCode(ex.location)}`);
    if (typeof ex.offset_ms === "number")
      lines.push(`- **Occurred At:** +${formatMs(ex.offset_ms)}`);
    if (Array.isArray(ex.chain) && ex.chain.length) {
      lines.push("- **Cause Chain:**");
      ex.chain.forEach((cause, i) => {
        lines.push(`  ${i + 1}. ${mdInlineText(cause)}`);
      });
    }

    lines.push("", "## Request Context");
    if (route?.uri || route?.handler) {
      lines.push(
        `- **Route:** ${mdInlineCode(route.uri || "—")} -> ${mdInlineCode(route.handler || "—")}`,
      );
    }
    const routeParams = objectEntries(route?.parameters);
    if (routeParams.length) {
      lines.push(
        `- **Route Params:** ${routeParams
          .map(([k, v]) => `${mdInlineCode(k)}=${mdInlineCode(String(v ?? ""))}`)
          .join(", ")}`,
      );
    }
    if (Array.isArray(route?.middleware) && route.middleware.length) {
      lines.push(`- **Middleware:** ${route.middleware.map(mdInlineText).join(", ")}`);
    }
    const userLabel = detail?.user_label || summary?.user_label;
    if (userLabel) lines.push(`- **User:** ${mdInlineText(userLabel)}`);

    const queryEntries = queryParamEntries(requestData?.query_params);
    if (queryEntries.length) {
      lines.push(
        `- **Query Params:** ${queryEntries
          .slice(0, 20)
          .map(
            ([k, v]) =>
              `${mdInlineCode(k)}=${mdInlineCode(truncateStr(typeof v === "string" ? v : JSON.stringify(v), 80))}`,
          )
          .join(", ")}`,
      );
    }
    if (!isEmptyValue(requestData?.input)) {
      lines.push("", "### Request Input", compactJsonBlock(requestData.input));
    }

    const statements = Array.isArray(queries?.statements) ? queries.statements : [];
    if (statements.length) {
      const exOffset = typeof ex.offset_ms === "number" ? ex.offset_ms : Infinity;
      const prior = statements.filter((q) => (Number(q.offset_ms) || 0) <= exOffset);
      const recent = (prior.length ? prior : statements).slice(-5);
      lines.push("", `## Preceding SQL Queries (${recent.length} of ${statements.length})`);
      for (const q of recent) {
        const loc = q.location ? ` (${mdInlineText(q.location)})` : "";
        const bindStr = formatBindingsInline(q.bindings);
        const bindPart = bindStr ? ` — bindings: ${mdInlineCode(bindStr)}` : "";
        lines.push(
          `- ${formatMs(elapsed(q))}: ${mdInlineCode(truncateStr(q.sql, 220))}${loc}${bindPart}`,
        );
      }
    }

    const msgItems = Array.isArray(messages)
      ? messages
      : Array.isArray(messages?.items)
        ? messages.items
        : [];
    const importantMsgs = msgItems.filter((m) => m?.level === "error" || m?.level === "warn");
    if (importantMsgs.length) {
      lines.push("", `## Warnings & Errors (${importantMsgs.length})`);
      for (const m of importantMsgs.slice(0, AI_REPORT_MAX_MESSAGES)) {
        const loc = m.location ? ` (${mdInlineText(m.location)})` : "";
        lines.push(
          `- **${mdInlineText(String(m.level || "warn").toUpperCase())}**: ${mdInlineText(m.message || "")}${loc}`,
        );
      }
    }

    return lines.join("\n");
  }

  function buildQueryAiReport(summary, detail, queryIdx, mode = "slow") {
    const queries = collectorData(detail, "queries");
    const statements = Array.isArray(queries?.statements) ? queries.statements : [];
    const q = statements[queryIdx];
    if (!q) return buildAiReport(summary, detail);

    const route = collectorData(detail, "route");
    const reqId = detail?.id || summary?.id || "";
    const threshold = slowThresholdMs(queries);

    let titlePrefix = "Slow Query Report";
    let groupRuns = [q];
    if (mode === "n1") {
      titlePrefix = "N+1 Query Report";
      groupRuns = statements.filter((s) => s.sql === q.sql);
    } else if (mode === "dup") {
      titlePrefix = "Duplicate Query Report";
      const targetKey = queryKey(q);
      groupRuns = targetKey !== null ? statements.filter((s) => queryKey(s) === targetKey) : [q];
    } else if (mode === "explain") {
      titlePrefix = "SQL Query & EXPLAIN Report";
    }

    const totalMs = groupRuns.reduce((sum, s) => sum + elapsed(s), 0);
    const locations = [...new Set(groupRuns.map((s) => s.location).filter(Boolean))];
    const lines = [`# ${titlePrefix}: ${requestTitle(summary, detail)}`, "", "## Query Details"];
    if (route?.uri || route?.handler) {
      lines.push(
        `- **Route:** ${mdInlineCode(route.uri || "—")} -> ${mdInlineCode(route.handler || "—")}`,
      );
    }
    const connDriver = [q.connection, q.driver].filter(Boolean).join(" / ");
    if (connDriver) lines.push(`- **Connection / Driver:** ${mdInlineText(connDriver)}`);
    if (mode === "n1" || mode === "dup") {
      lines.push(`- **Executions:** ${groupRuns.length}× (${formatMs(totalMs)} total)`);
    } else {
      const slowTag = elapsed(q) >= threshold ? ` (≥${threshold}ms slow threshold)` : "";
      lines.push(`- **Duration:** ${formatMs(elapsed(q))}${slowTag}`);
    }
    if (locations.length === 1) {
      lines.push(`- **Location:** ${mdInlineCode(locations[0])}`);
    } else if (locations.length > 1) {
      lines.push(`- **Locations:** ${locations.slice(0, 6).map(mdInlineCode).join(", ")}`);
    }
    if (q.joined_transaction) lines.push("- **Transaction:** Inside active transaction");

    lines.push("", "### SQL", mdCodeBlock("sql", q.sql || ""));

    if (mode === "n1") {
      const sampleRuns = groupRuns
        .filter((r) => Array.isArray(r.bindings) && r.bindings.length)
        .slice(0, 6);
      if (sampleRuns.length) {
        lines.push("", `### Sample Bindings (${sampleRuns.length} of ${groupRuns.length} runs)`);
        for (const run of sampleRuns) {
          lines.push(
            `- ${formatMs(elapsed(run))}: ${mdInlineCode(formatBindingsInline(run.bindings))}`,
          );
        }
      }
    } else if (Array.isArray(q.bindings) && q.bindings.length) {
      lines.push("", `- **Bindings:** ${mdInlineCode(formatBindingsInline(q.bindings))}`);
      lines.push(
        "",
        "### Runnable SQL",
        mdCodeBlock("sql", interpolateSql(q.sql, q.bindings, q.driver)),
      );
    }

    const explainEntry = reqId ? state.explains.get(`${reqId}:${queryIdx}`) : null;
    const explainLines = buildExplainMarkdown(explainEntry);
    if (explainLines.length) {
      lines.push("", ...explainLines);
    }

    return lines.join("\n");
  }

  function buildTimelineAiReport(summary, detail) {
    const timelineData = collectorData(detail, "timeline");
    if (!timelineData) return buildAiReport(summary, detail);
    const ctx = computeTimelineContext(timelineData, detail);
    const route = collectorData(detail, "route");
    const queries = collectorData(detail, "queries");
    const statements = Array.isArray(queries?.statements) ? queries.statements : [];

    const httpSum = ctx.httpEvents.reduce((s, e) => s + (Number(e.duration_ms) || 0), 0);
    const cacheSum = ctx.cacheEvents.reduce((s, e) => s + (Number(e.duration_ms) || 0), 0);
    const viewSum = ctx.viewEvents.reduce((s, e) => s + (Number(e.duration_ms) || 0), 0);
    const pctOf = (ms) =>
      ctx.rawTotal > 0 ? `${Math.min(100, (ms / ctx.rawTotal) * 100).toFixed(1)}%` : "0%";

    const lines = [
      `# Timeline Bottleneck Report: ${requestTitle(summary, detail)}`,
      "",
      "## Summary",
      `- **Total Duration:** ${formatMs(ctx.rawTotal)}`,
      `- **App Time:** ${formatMs(ctx.appMs)} (${ctx.appSharePct.toFixed(1)}%)`,
      `- **SQL Time:** ${ctx.queryEvents.length} queries — ${formatMs(ctx.sqlWallMs)} wall / ${formatMs(ctx.sqlSumMs)} sum (${ctx.sqlSharePct.toFixed(1)}%)`,
    ];
    if (ctx.httpEvents.length) {
      lines.push(
        `- **Outbound HTTP:** ${ctx.httpEvents.length} calls — ${formatMs(httpSum)} (${pctOf(httpSum)})`,
      );
    }
    if (ctx.cacheEvents.length) {
      lines.push(
        `- **Cache:** ${ctx.cacheEvents.length} ops — ${formatMs(cacheSum)} (${pctOf(cacheSum)})`,
      );
    }
    if (ctx.viewEvents.length) {
      lines.push(
        `- **Views:** ${ctx.viewEvents.length} renders — ${formatMs(viewSum)} (${pctOf(viewSum)})`,
      );
    }
    if (route?.uri || route?.handler) {
      lines.push(
        `- **Route:** ${mdInlineCode(route.uri || "—")} -> ${mdInlineCode(route.handler || "—")}`,
      );
    }

    const timedEvents = ctx.allEvents
      .filter((ev) => (Number(ev.duration_ms) || 0) > 0)
      .sort((a, b) => (Number(b.duration_ms) || 0) - (Number(a.duration_ms) || 0))
      .slice(0, AI_REPORT_MAX_TIMELINE_EVENTS);

    if (timedEvents.length) {
      lines.push("", `## Slowest Events (Top ${timedEvents.length})`);
      for (const ev of timedEvents) {
        const dur = Number(ev.duration_ms) || 0;
        const start = Number(ev.start_ms) || 0;
        let kind = String(ev.kind || "event").toUpperCase();
        let label = ev.label || "";
        let loc = ev.location || "";
        if (ev.kind === "query") {
          const resolved = resolveTimelineQuery(ev, detail);
          kind = ev.op || "SQL";
          label = truncateStr(resolved.sql || ev.label || "query", 160);
          loc = resolved.location || loc;
        } else if (ev.kind === "http") {
          kind = "HTTP";
          label = `${ev.method || "GET"} ${ev.url || ev.label || ""}${ev.status != null ? ` [${ev.status}]` : ""}`;
        } else if (ev.kind === "cache") {
          kind = `CACHE ${String(ev.operation || "").toUpperCase()}`.trim();
          label = ev.key || ev.label || "";
        }
        const locPart = loc ? ` (${mdInlineText(loc)})` : "";
        lines.push(
          `- **${formatMs(dur)}** (${pctOf(dur)}, +${formatMs(start)}) [${mdInlineText(kind)}] ${mdInlineCode(label)}${locPart}`,
        );
      }
    }

    const nPlusOne = findNPlusOne(statements);
    if (nPlusOne.size) {
      lines.push("", "## N+1 Suspects");
      for (const [sql, group] of nPlusOne) {
        lines.push(
          `- ${group.count}× (${formatMs(group.ms)} total): ${mdInlineCode(truncateStr(sql, 180))}`,
        );
      }
    }

    return lines.join("\n");
  }

  function shellSingleQuote(str) {
    return `'${String(str ?? "").replace(/'/g, "'\\''")}'`;
  }

  function buildCurlCommand(summary, detail) {
    const req = detail || summary || {};
    const requestData = collectorData(detail, "request");
    const method = String(req.method || "GET").toUpperCase();
    const path = String(req.path || "/");
    const qs = req.query_string ? `?${req.query_string}` : "";

    const rawHeaders = Object.entries(requestData?.request_headers || {}).flatMap(([k, raw]) =>
      (Array.isArray(raw) ? raw : [raw]).map((v) => [k, v]),
    );

    let origin = "";
    try {
      if (typeof location !== "undefined" && /^https?:\/\//i.test(String(location.origin || ""))) {
        origin = location.origin;
      }
    } catch {}
    if (!origin) {
      const hostRow = rawHeaders.find(([k]) => k.toLowerCase() === "host");
      if (hostRow?.[1]) {
        const cleanHost = String(hostRow[1]).replace(/[\r\n\s]/g, "");
        if (cleanHost) origin = `http://${cleanHost}`;
      }
    }
    const url = `${origin}${path}${qs}`.replace(/[\r\n]/g, "");

    const skipHeaders = new Set([
      "host",
      "content-length",
      "connection",
      "accept-encoding",
      "upgrade-insecure-requests",
      "priority",
      "origin",
      "referer",
    ]);

    const lines = [
      method !== "GET" ? `curl -X ${shellSingleQuote(method)}` : "curl",
      shellSingleQuote(url),
    ];

    let hasContentType = false;
    for (const [rawKey, rawVal] of rawHeaders) {
      const k = String(rawKey || "")
        .replace(/[\r\n:]/g, "")
        .trim();
      const lower = k.toLowerCase();
      if (!k || skipHeaders.has(lower) || lower.startsWith("sec-")) continue;
      if (lower === "content-type") hasContentType = true;
      const v = String(rawVal ?? "")
        .replace(/[\r\n]+/g, " ")
        .trim();
      lines.push(`-H ${shellSingleQuote(`${k}: ${v}`)}`);
    }

    const hasInput = !isEmptyValue(requestData?.input);
    if (hasInput && method !== "GET" && method !== "HEAD") {
      const bodyStr =
        typeof requestData.input === "string"
          ? requestData.input
          : JSON.stringify(requestData.input);
      if (!hasContentType && typeof requestData.input === "object") {
        lines.push(`-H ${shellSingleQuote("Content-Type: application/json")}`);
      }
      lines.push(`--data-raw ${shellSingleQuote(bodyStr)}`);
    }

    return lines.join(" \\\n  ");
  }

  function buildValidationAiReport(summary, detail) {
    const route = collectorData(detail, "route");
    const requestData = collectorData(detail, "request");
    const sessionData = collectorData(detail, "session");
    const viewsData = collectorData(detail, "views");
    const errors = extractValidationErrors(sessionData, viewsData);
    const flash = extractFlashData(sessionData, viewsData);

    const lines = [
      `# Validation Error Report: ${requestTitle(summary, detail)}`,
      "",
      "## Overview",
      `- **Status:** ${detail?.status ?? summary?.status ?? "—"}`,
    ];
    if (route?.uri || route?.handler) {
      lines.push(
        `- **Route:** ${mdInlineCode(route.uri || "—")} -> ${mdInlineCode(route.handler || "—")}`,
      );
    }
    const redirectFrom =
      requestData?.redirect_from_label ||
      detail?.redirect_from_label ||
      summary?.redirect_from_label;
    if (redirectFrom) lines.push(`- **Redirected From:** ${mdInlineText(redirectFrom)}`);

    if (errors) {
      lines.push("", "## Validation Errors", compactJsonBlock(errors));
    }
    if (!isEmptyValue(sessionData?.old_input)) {
      lines.push("", "## Old Input", compactJsonBlock(sessionData.old_input));
    }
    if (!isEmptyValue(requestData?.input)) {
      lines.push("", "## Request Input", compactJsonBlock(requestData.input));
    }
    if (flash) {
      lines.push("", "## Flash Data", compactJsonBlock(flash, 600));
    }

    return lines.join("\n");
  }

  function collectRedirectChain(startSummary) {
    if (!startSummary) return [];
    const byId = new Map(state.summaries.map((s) => [s.id, s]));
    const chain = [];
    const seen = new Set();
    let cur = startSummary;
    while (cur && !seen.has(cur.id) && chain.length < AI_REPORT_MAX_REDIRECT_CHAIN) {
      seen.add(cur.id);
      chain.push(cur);
      cur = cur.redirect_from ? byId.get(cur.redirect_from) : null;
    }
    return chain.reverse();
  }

  function buildRedirectChainAiReport(steps) {
    const lines = [`# Redirect Chain Report (${steps.length} requests)`, "", "## Flow"];
    steps.forEach(({ summary, detail }, i) => {
      const req = detail || summary || {};
      const to =
        collectorData(detail, "request")?.redirect_to ||
        detail?.redirect_to ||
        summary?.redirect_to;
      const arrow = to ? ` -> ${mdInlineCode(to)}` : "";
      lines.push(
        `${i + 1}. **${requestTitle(summary, detail)}** [${req.status ?? "—"}] (${formatMs(Number(req.duration_ms) || 0)})${arrow}`,
      );
    });
    steps.forEach(({ summary, detail }, i) => {
      const stepReport = buildAiReport(summary, detail).replace(/^# /gm, `## Step ${i + 1}: `);
      lines.push("", "---", "", stepReport);
    });
    return lines.join("\n");
  }

  function findPreviousSameRoute(summary) {
    if (!summary) return null;
    const idx = state.summaries.findIndex((r) => r.id === summary.id);
    const start = idx === -1 ? 0 : idx + 1;
    const method = String(summary.method || "").toUpperCase();
    const path = String(summary.path || "");
    for (let i = start; i < state.summaries.length; i += 1) {
      const cand = state.summaries[i];
      if (
        cand.id !== summary.id &&
        String(cand.method || "").toUpperCase() === method &&
        String(cand.path || "") === path
      ) {
        return cand;
      }
    }
    return null;
  }

  function formatDelta(before, after, unit = "") {
    const diff = after - before;
    if (Math.abs(diff) < 0.005) return "0";
    const sign = diff > 0 ? "+" : "";
    const absStr =
      unit === "ms" ? formatMs(Math.abs(diff)) : String(Math.round(Math.abs(diff) * 10) / 10);
    const signed = `${sign}${diff < 0 ? "-" : ""}${absStr}${unit && unit !== "ms" ? unit : ""}`;
    if (before > 0) {
      const pct = ((diff / before) * 100).toFixed(1);
      return `${signed} (${diff > 0 ? "+" : ""}${pct}%)`;
    }
    return signed;
  }

  function buildDiffAiReport(prevSummary, prevDetail, currSummary, currDetail) {
    const prevReq = prevDetail || prevSummary || {};
    const currReq = currDetail || currSummary || {};
    const prevQ = collectorData(prevDetail, "queries");
    const currQ = collectorData(currDetail, "queries");
    const prevStmts = Array.isArray(prevQ?.statements) ? prevQ.statements : [];
    const currStmts = Array.isArray(currQ?.statements) ? currQ.statements : [];
    const prevN1 = findNPlusOne(prevStmts);
    const currN1 = findNPlusOne(currStmts);
    const prevExc = collectorData(prevDetail, "exceptions")?.items || [];
    const currExc = collectorData(currDetail, "exceptions")?.items || [];
    const prevCache = collectorData(prevDetail, "cache");
    const currCache = collectorData(currDetail, "cache");
    const prevHttp = collectorData(prevDetail, "http_client")?.requests || [];
    const currHttp = collectorData(currDetail, "http_client")?.requests || [];

    const prevDur = Number(prevReq.duration_ms) || 0;
    const currDur = Number(currReq.duration_ms) || 0;
    const prevQCount = Number(prevQ?.count ?? prevSummary?.query_count ?? prevStmts.length) || 0;
    const currQCount = Number(currQ?.count ?? currSummary?.query_count ?? currStmts.length) || 0;
    const prevQMs = Number(prevQ?.total_ms ?? prevSummary?.total_query_ms) || 0;
    const currQMs = Number(currQ?.total_ms ?? currSummary?.total_query_ms) || 0;

    const lines = [
      `# Request Diff Report: ${requestTitle(currSummary, currDetail)}`,
      "",
      `- **Before:** ${mdInlineCode(prevSummary.id)} (${prevReq.status ?? "—"}, ${formatMs(prevDur)})`,
      `- **After:** ${mdInlineCode(currSummary.id)} (${currReq.status ?? "—"}, ${formatMs(currDur)})`,
      "",
      "| Metric | Before | After | Delta |",
      "| --- | --- | --- | --- |",
      `| Status | ${prevReq.status ?? "—"} | ${currReq.status ?? "—"} | ${prevReq.status === currReq.status ? "same" : `${prevReq.status ?? "—"} -> ${currReq.status ?? "—"}`} |`,
      `| Duration | ${formatMs(prevDur)} | ${formatMs(currDur)} | ${formatDelta(prevDur, currDur, "ms")} |`,
      `| SQL Queries | ${prevQCount} | ${currQCount} | ${formatDelta(prevQCount, currQCount)} |`,
      `| SQL Time | ${formatMs(prevQMs)} | ${formatMs(currQMs)} | ${formatDelta(prevQMs, currQMs, "ms")} |`,
    ];

    if (prevN1.size || currN1.size) {
      lines.push(
        `| N+1 Groups | ${prevN1.size} | ${currN1.size} | ${formatDelta(prevN1.size, currN1.size)} |`,
      );
    }
    const prevDups = Number(prevQ?.duplicate_count) || 0;
    const currDups = Number(currQ?.duplicate_count) || 0;
    if (prevDups || currDups) {
      lines.push(
        `| Exact Duplicates | ${prevDups} | ${currDups} | ${formatDelta(prevDups, currDups)} |`,
      );
    }
    if (Number(prevCache?.count) || Number(currCache?.count)) {
      lines.push(
        `| Cache Ops | ${prevCache?.count || 0} | ${currCache?.count || 0} | ${formatDelta(Number(prevCache?.count) || 0, Number(currCache?.count) || 0)} |`,
      );
    }
    if (prevHttp.length || currHttp.length) {
      lines.push(
        `| Outbound HTTP | ${prevHttp.length} | ${currHttp.length} | ${formatDelta(prevHttp.length, currHttp.length)} |`,
      );
    }
    if (prevExc.length || currExc.length) {
      lines.push(
        `| Exceptions | ${prevExc.length} | ${currExc.length} | ${formatDelta(prevExc.length, currExc.length)} |`,
      );
    }

    const resolvedN1 = [...prevN1.keys()].filter((sql) => !currN1.has(sql));
    const newN1 = [...currN1.keys()].filter((sql) => !prevN1.has(sql));
    if (resolvedN1.length || newN1.length) {
      lines.push("", "## N+1 Changes");
      for (const sql of resolvedN1) {
        const g = prevN1.get(sql);
        lines.push(
          `- **Resolved:** ${g.count}× (${formatMs(g.ms)}) ${mdInlineCode(truncateStr(sql, 160))}`,
        );
      }
      for (const sql of newN1) {
        const g = currN1.get(sql);
        lines.push(
          `- **New:** ${g.count}× (${formatMs(g.ms)}) ${mdInlineCode(truncateStr(sql, 160))}`,
        );
      }
    }

    return lines.join("\n");
  }

  async function ensureDetail(id, seq) {
    let detail = state.details.get(id);
    if (!detail) {
      await loadDetail(id);
      if (seq !== state.clearSeq) return null;
      detail = state.details.get(id);
    }
    if (!detail || detail.__error) return null;
    return detail;
  }

  async function triggerCopyAi(btn) {
    const summary = selectedSummary();
    if (!summary) return;
    const seq = state.clearSeq;
    let detail = state.details.get(summary.id);
    if (!detail) {
      await loadDetail(summary.id);
      if (seq !== state.clearSeq) return;
      detail = state.details.get(summary.id);
    }
    if (!detail || detail.__error) {
      flashCopyFeedback(btn, false, "Copy AI");
      return;
    }
    try {
      await copyText(buildAiReport(summary, detail));
      flashCopyFeedback(btn, true, "Copy AI");
    } catch {
      flashCopyFeedback(btn, false, "Copy AI");
    }
  }

  function rerenderQueryRows() {
    const list = el.panel.querySelector("#q-list");
    const detail = selectedDetail();
    const queries = detail?.collectors?.find((c) => c.id === "queries");
    if (list && queries) {
      list.innerHTML = renderQueryRows(queries.data, detail);
    }
  }

  function updateRoutesListInPlace() {
    if (!state.open || state.tab !== "route" || !state.showAllRoutes) return;
    const detail = selectedDetail();
    const route = detail?.collectors?.find((c) => c.id === "route");
    const list = el.panel.querySelector("#routes-list");
    const countEl = el.panel.querySelector("#routes-count");
    if (list) {
      list.innerHTML = renderAllRoutesRows(route?.data);
    }
    if (countEl) {
      countEl.textContent = Array.isArray(state.allRoutes?.routes)
        ? ` (${state.allRoutes.routes.length})`
        : "";
    }
  }

  async function loadAllRoutes() {
    if (state.allRoutes?.loading) return;
    state.allRoutes = { loading: true };
    const seq = state.clearSeq;
    updateRoutesListInPlace();
    try {
      const res = await origFetch(`${endpoint}/routes`, {
        headers: { Accept: "application/json" },
      });
      if (seq !== state.clearSeq) return;
      if (!res.ok) {
        state.allRoutes = { error: `Failed to load routes (HTTP ${res.status}).` };
      } else {
        const body = await res.json();
        if (seq !== state.clearSeq) return;
        state.allRoutes = { routes: Array.isArray(body?.routes) ? body.routes : [] };
      }
    } catch {
      if (seq === state.clearSeq) {
        state.allRoutes = { error: "Network error while loading routes." };
      }
    } finally {
      if (seq === state.clearSeq) {
        updateRoutesListInPlace();
      }
    }
  }

  async function runExplain(requestId, queryIdx, restoreFocus = false) {
    const key = `${requestId}:${queryIdx}`;
    const focusExplainBtn = () => {
      el.panel
        .querySelector(`[data-action="explain-query"][data-q-idx="${queryIdx}"]`)
        ?.focus({ preventScroll: true });
    };
    const existing = state.explains.get(key);
    if (existing?.loading) return;
    if (existing && !existing.error) {
      existing.hidden = !existing.hidden;
      rerenderQueryRows();
      if (restoreFocus) focusExplainBtn();
      return;
    }

    const seq = state.clearSeq;
    const loadingEntry = { loading: true, hidden: false };
    state.explains.set(key, loadingEntry);
    const updateList = (shouldRestoreFocus) => {
      if (selectedDetail()?.id !== requestId) return;
      const activeEl = shadow.activeElement;
      const hadFocusOnExplain = Boolean(
        activeEl &&
          ((activeEl.getAttribute?.("data-action") === "explain-query" &&
            activeEl.getAttribute?.("data-q-idx") === String(queryIdx)) ||
            (activeEl.getAttribute?.("data-action") === "close-explain" &&
              activeEl.getAttribute?.("data-explain-key") === key)),
      );
      rerenderQueryRows();
      if (shouldRestoreFocus || hadFocusOnExplain) {
        focusExplainBtn();
      }
    };
    updateList(restoreFocus);

    const startedAt = Date.now();
    let committed = false;
    try {
      const res = await origFetch(`${endpoint}/explain`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-Toolbar": "1",
        },
        body: JSON.stringify({ request_id: requestId, query_index: queryIdx }),
      });
      if (seq !== state.clearSeq || state.explains.get(key) !== loadingEntry) return;
      let body = null;
      try {
        body = await res.json();
      } catch {}
      if (seq !== state.clearSeq || state.explains.get(key) !== loadingEntry) return;
      if (!res.ok) {
        state.explains.set(key, {
          error: body?.error || `EXPLAIN failed (HTTP ${res.status}).`,
          hidden: false,
        });
      } else {
        state.explains.set(key, {
          data: body,
          durationMs: Math.max(0, Date.now() - startedAt),
          hidden: false,
        });
      }
      committed = true;
    } catch {
      if (seq === state.clearSeq && state.explains.get(key) === loadingEntry) {
        state.explains.set(key, {
          error: "Network error while running EXPLAIN.",
          hidden: false,
        });
        committed = true;
      }
    } finally {
      if (committed && seq === state.clearSeq) updateList(false);
    }
  }

  async function copyText(text) {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return;
    }
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.cssText = "position:fixed;left:-9999px;top:-9999px;opacity:0;";
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand("copy");
    ta.remove();
    if (!ok) throw new Error("Copy command rejected");
  }

  let inFlight = false;
  let queuedId;
  let hasQueued = false;

  function loadDetail(id) {
    const existing = state.inFlightDetails.get(id);
    if (existing) return existing;
    const seq = state.clearSeq;
    const promise = (async () => {
      try {
        const res = await origFetch(`${endpoint}/requests/${encodeURIComponent(id)}`, {
          headers: { Accept: "application/json" },
        });
        if (seq !== state.clearSeq) return;
        if (!res.ok) {
          state.details.set(id, {
            __error: `Failed to load request details (HTTP ${res.status}).`,
          });
        } else {
          const profile = await res.json();
          if (seq !== state.clearSeq) return;
          state.details.set(profile?.id || id, profile);
        }
      } catch {
        if (seq === state.clearSeq) {
          state.details.set(id, { __error: "Network error while loading request details." });
        }
      } finally {
        if (state.inFlightDetails.get(id) === promise) {
          state.inFlightDetails.delete(id);
        }
        if (seq === state.clearSeq && state.open && selectedSummary()?.id === id) {
          const summary = selectedSummary();
          const activeMeta = resolveTab(summary?.collectors || []);
          renderPanel(summary, activeMeta, true);
        }
      }
    })();
    state.inFlightDetails.set(id, promise);
    return promise;
  }

  async function refresh(selectId) {
    if (inFlight) {
      hasQueued = true;
      queuedId = selectId ?? queuedId;
      return;
    }
    inFlight = true;
    const seq = state.clearSeq;
    try {
      const latestId = state.summaries[0]?.id;
      const url = latestId
        ? `${endpoint}/requests?after=${encodeURIComponent(latestId)}`
        : `${endpoint}/requests`;
      const res = await origFetch(url, {
        headers: { Accept: "application/json" },
      });
      if (seq !== state.clearSeq) return;
      if (!res.ok) {
        state.listError =
          res.status === 403
            ? "Toolbar endpoint denied (403 — check Host / APP_URL or authorize())."
            : `Toolbar endpoint error (HTTP ${res.status}).`;
        return;
      }
      state.listError = null;
      const data = await res.json();
      if (seq !== state.clearSeq) return;
      if (data.meta && typeof data.meta === "object") {
        state.meta = data.meta;
      }
      const incoming = Array.isArray(data.requests) ? data.requests : [];
      if (latestId && incoming.length) {
        const seen = new Set(incoming.map((r) => r.id));
        state.summaries = [...incoming, ...state.summaries.filter((r) => !seen.has(r.id))].slice(
          0,
          MAX_CLIENT_SUMMARIES,
        );
      } else if (!latestId) {
        state.summaries = incoming.slice(0, MAX_CLIENT_SUMMARIES);
      }

      const validIds = new Set(state.summaries.map((r) => r.id));
      for (const cachedId of state.details.keys()) {
        if (!validIds.has(cachedId)) state.details.delete(cachedId);
      }
      for (const explainKey of state.explains.keys()) {
        const sep = explainKey.lastIndexOf(":");
        const reqId = sep === -1 ? explainKey : explainKey.slice(0, sep);
        if (!validIds.has(reqId)) state.explains.delete(explainKey);
      }
      for (const groupKey of state.expandedGroups) {
        const sep = groupKey.lastIndexOf(":");
        const reqId = sep === -1 ? groupKey : groupKey.slice(0, sep);
        if (!validIds.has(reqId)) state.expandedGroups.delete(groupKey);
      }

      if (selectId && !state.pinned && validIds.has(selectId)) {
        state.selectedId = selectId;
      } else if (!state.selectedId || !validIds.has(state.selectedId)) {
        state.selectedId = state.summaries[0]?.id || null;
        state.pinned = false;
      }
    } catch {
      // Ignore transient errors during dev restarts
    } finally {
      inFlight = false;
      render();
      if (hasQueued) {
        const nextId = queuedId;
        hasQueued = false;
        queuedId = undefined;
        refresh(nextId);
      }
    }
  }

  // ── Rendering, Live Polling, Network Interceptors & Event Delegation ──

  function syncTheme() {
    const dark = isDark();
    if (state.dark !== dark) {
      state.dark = dark;
      const css = themeCss(dark);
      if (themeSheet) themeSheet.replaceSync(css);
      else if (themeStyleEl) themeStyleEl.textContent = css;
    }
  }

  function syncHostPosition() {
    host.style.cssText = state.minimized
      ? "position:fixed;left:12px;bottom:12px;z-index:2147483647;"
      : "position:fixed;left:0;right:0;bottom:0;z-index:2147483647;";
  }

  function resolveTab(collectors) {
    const found = collectors.find((c) => c.id === state.tab) || collectors[0] || null;
    if (found && found.id !== state.tab) state.tab = found.id;
    return found;
  }

  function applyTimelineWidths() {
    if (!el.panel.querySelector(".tl-board")) return;
    el.panel.querySelectorAll(".tl-bar[data-width], .tl-seg[data-width]").forEach((bar) => {
      const left = clampPct(Number(bar.getAttribute("data-left")));
      const width = clampPct(Number(bar.getAttribute("data-width")));
      bar.style.left = `${left}%`;
      bar.style.width = `${width}%`;
    });
    el.panel
      .querySelectorAll(
        ".tl-pin[data-left], .tl-seg-tick[data-left], .tl-inline-val[data-left], .tl-tick[data-left]",
      )
      .forEach((node) => {
        const left = clampPct(Number(node.getAttribute("data-left")));
        node.style.left = `${left}%`;
      });
    el.panel.querySelectorAll(".tl-name[data-depth]").forEach((node) => {
      const depth = Math.max(
        0,
        Math.min(MAX_TIMELINE_DEPTH, Math.floor(Number(node.getAttribute("data-depth")) || 0)),
      );
      if (depth > 0) {
        node.style.setProperty("--tl-depth", String(depth));
      }
    });
  }

  function syncResizerAria() {
    const { min, max } = heightBounds();
    el.resizer.setAttribute("aria-valuemin", String(min));
    el.resizer.setAttribute("aria-valuemax", String(max));
    el.resizer.setAttribute("aria-valuenow", String(Math.round(state.height)));
  }

  function syncTabsOverflow() {
    const sw = Number(el.tabs.scrollWidth) || 0;
    const cw = Number(el.tabs.clientWidth) || 0;
    const sl = Number(el.tabs.scrollLeft) || 0;
    el.tabs.classList.toggle("overflow-left", sl > 2);
    el.tabs.classList.toggle("overflow-right", sw - cw - sl > 2);
  }

  function render() {
    syncTheme();
    syncHostPosition();
    const summary = selectedSummary();

    el.restore.hidden = !state.minimized;
    el.shell.hidden = state.minimized;

    if (state.minimized) {
      const meta = summary
        ? `<span class="mini-sep">·</span><span class="mono">${esc(summary.query_count)}q</span><span class="mini-sep">·</span><span class="mono">${formatMs(summary.duration_ms)}</span>`
        : "";
      el.restore.innerHTML = `<span class="dot"></span><span>Toolbar</span>${meta}`;
      return;
    }

    const collectors = summary?.collectors || [];
    const activeMeta = resolveTab(collectors);

    el.shell.classList.toggle("open", state.open);
    el.resizer.hidden = !state.open;
    syncResizerAria();
    el.panel.hidden = !state.open;
    el.panel.style.height = `${state.height}px`;
    el.toggleBtn.textContent = state.open ? "▼" : "▲";
    const toggleLabel = state.open ? "Collapse Toolbar" : "Expand Toolbar";
    el.toggleBtn.title = `${toggleLabel} (Alt+Shift+L)`;
    el.toggleBtn.setAttribute("aria-label", toggleLabel);
    el.toggleBtn.setAttribute("aria-expanded", String(state.open));
    el.brandBtn?.setAttribute("aria-expanded", String(state.open));

    const visibleTabs = [];
    const collapsedTabs = [];
    for (const c of collectors) {
      const isCurrent = state.tab === c.id;
      const badgeCount = typeof c.badge === "number" ? c.badge : c.badge?.count;
      const hasBadge = typeof badgeCount === "number" && badgeCount > 0;
      const hasAuthUser = c.id === "auth" && Boolean(summary?.user_label);
      const isEmptyOptional = OPTIONAL_TABS.has(c.id) && !hasBadge && !hasAuthUser;
      if (isEmptyOptional && !isCurrent) {
        collapsedTabs.push(c);
      } else {
        visibleTabs.push({ c, isCurrent, badgeCount, isEmptyOptional });
      }
    }

    const tabsHtml = visibleTabs
      .map(({ c, isCurrent, badgeCount, isEmptyOptional }) => {
        const isSelected = state.open && isCurrent;
        const tone = typeof c.badge === "object" && c.badge ? badgeToneClass(c.badge.tone) : "";
        const badge =
          typeof badgeCount === "number"
            ? `<span class="tab-count ${tone}">${esc(badgeCount)}</span>`
            : "";
        return `<button type="button" id="tab-${esc(c.id)}" class="tab ${isSelected ? "active" : ""}${isEmptyOptional ? " tab-empty" : ""}" role="tab" aria-selected="${isSelected}" aria-controls="panel" tabindex="${isCurrent ? "0" : "-1"}" data-tab="${esc(c.id)}">${esc(c.label)}${badge}</button>`;
      })
      .join("");

    if (tabsHtml !== state.lastTabsHtml) {
      const focusedTab = shadow.activeElement?.getAttribute?.("data-tab");
      el.tabs.innerHTML = tabsHtml;
      state.lastTabsHtml = tabsHtml;
      if (focusedTab) {
        el.tabs.querySelector(`[data-tab="${CSS.escape(focusedTab)}"]`)?.focus();
      }
    }
    syncTabsOverflow();

    if (!collapsedTabs.length) {
      state.moreTabsOpen = false;
    }
    el.moreTabsWrap.hidden = !collapsedTabs.length;
    el.moreTabsBtn.textContent = collapsedTabs.length ? `+${collapsedTabs.length}` : "";
    el.moreTabsBtn.classList.toggle("active", state.moreTabsOpen);
    el.moreTabsBtn.setAttribute("aria-expanded", String(state.moreTabsOpen));
    el.moreTabsBtn.title = collapsedTabs.length
      ? `${collapsedTabs.length} empty ${collapsedTabs.length === 1 ? "tab" : "tabs"}: ${collapsedTabs.map((c) => c.label).join(", ")}`
      : "";
    el.moreTabsMenu.hidden = !collapsedTabs.length || !state.moreTabsOpen;

    const moreTabsHtml = collapsedTabs
      .map(
        (c) =>
          `<button type="button" id="tab-${esc(c.id)}" class="bar-menu-item tab-empty" role="menuitem" data-tab="${esc(c.id)}"><span>${esc(c.label)}</span></button>`,
      )
      .join("");
    if (moreTabsHtml !== state.lastMoreTabsHtml) {
      el.moreTabsMenu.innerHTML = moreTabsHtml;
      state.lastMoreTabsHtml = moreTabsHtml;
    }

    if (activeMeta) {
      el.panel.setAttribute("aria-labelledby", `tab-${activeMeta.id}`);
    } else {
      el.panel.removeAttribute("aria-labelledby");
    }

    let pillsHtml = state.listError
      ? `<span class="badge err">${esc(state.listError)}</span>`
      : '<span class="pill">Waiting for requests…</span>';

    const durationTooltip = summary ? buildDurationTooltip(summary, state.meta) : "";
    if (summary) {
      const redirectInHistory = Boolean(
        summary.redirect_from && state.summaries.some((r) => r.id === summary.redirect_from),
      );
      const redirectPill =
        summary.redirect_from_label && summary.redirect_from
          ? redirectInHistory
            ? `<button type="button" class="pill pill-btn mono" data-action="select-request" data-id="${esc(summary.redirect_from)}" title="Redirected from ${esc(summary.redirect_from_label)} — click to inspect">↪ ${esc(truncateStr(summary.redirect_from_label, 28))}</button>`
            : `<button type="button" class="pill pill-btn mono" disabled title="Redirect request is no longer in history">↪ ${esc(truncateStr(summary.redirect_from_label, 28))}</button>`
          : "";
      const pinnedPill = state.pinned
        ? '<button type="button" class="pill pill-pin" data-action="toggle-pin" title="Pinned (auto-follow paused) — click to unpin">Pinned</button>'
        : "";
      pillsHtml = `
        ${redirectPill}
        ${pinnedPill}
        <span class="pill pill-duration mono" data-duration-pill><strong>${formatMs(summary.duration_ms)}</strong></span>
      `;
    }

    if (pillsHtml !== state.lastPillsHtml) {
      el.pills.innerHTML = pillsHtml;
      state.lastPillsHtml = pillsHtml;
      state.lastDurationTooltip = "";
    }
    if (summary && durationTooltip !== state.lastDurationTooltip) {
      const durEl = el.pills.querySelector("[data-duration-pill]");
      if (durEl) {
        if (durationTooltip) durEl.setAttribute("title", durationTooltip);
        else durEl.removeAttribute("title");
      }
      state.lastDurationTooltip = durationTooltip;
    }

    el.historyFilterBtn.hidden = !summary;
    el.historyFilterBtn.classList.toggle(
      "active",
      state.historyFilterOpen || Boolean(state.historyFilter.trim()),
    );
    el.historyFilterBtn.setAttribute("aria-expanded", String(state.historyFilterOpen));
    el.historyFilterInput.hidden = !summary || !state.historyFilterOpen;
    if (el.historyFilterInput.value !== state.historyFilter) {
      el.historyFilterInput.value = state.historyFilter;
    }

    el.selectWrap.hidden = !summary;
    el.select.hidden = !summary;
    el.actionsMenuBtn.classList.toggle("active", state.actionsMenuOpen || state.pinned);
    el.actionsMenuBtn.setAttribute("aria-expanded", String(state.actionsMenuOpen));
    el.actionsMenu.hidden = !state.actionsMenuOpen;
    el.actionsMenuSep.hidden = !summary;
    el.pinBtn.hidden = !summary;
    el.pinBtn.classList.toggle("active", state.pinned);
    el.pinBtn.setAttribute("aria-checked", String(state.pinned));
    el.pinBtn.setAttribute("aria-pressed", String(state.pinned));
    el.pinBtn.textContent = state.pinned ? "Pinned" : "Pin";
    el.barCopyAiBtn.hidden = !summary;
    el.copyAiBtn.hidden = !summary;
    const hasChainInHistory = Boolean(
      summary?.redirect_from && state.summaries.some((r) => r.id === summary.redirect_from),
    );
    el.copyChainAiBtn.hidden = !hasChainInHistory;
    el.copyDiffAiBtn.hidden = !(summary && findPreviousSameRoute(summary));
    el.exportJsonBtn.hidden = !summary;

    if (summary) {
      const hasFilter = Boolean(state.historyFilter.trim());
      const filteredSummaries = hasFilter
        ? state.summaries.filter((r) => matchesHistoryFilter(r, state.historyFilter))
        : state.summaries;
      const summaryIncluded = filteredSummaries.some((r) => r.id === summary.id);
      const placeholderOption =
        hasFilter && !summaryIncluded && filteredSummaries.length > 0
          ? `<option value="" disabled selected>${esc(filteredSummaries.length)} matching…</option>`
          : "";
      const selectHtml = filteredSummaries.length
        ? placeholderOption +
          filteredSummaries
            .map((r) => {
              const ts = formatTime(r.timestamp_ms);
              const label = `${ts ? `[${ts}] ` : ""}${r.method} ${r.path}${r.query_string ? `?${r.query_string}` : ""} · ${r.status} · ${formatMs(r.duration_ms)} · ${r.query_count}q`;
              return `<option value="${esc(r.id)}" ${r.id === summary.id ? "selected" : ""}>${esc(label)}</option>`;
            })
            .join("")
        : '<option value="" disabled selected>No matching requests</option>';
      if (shadow.activeElement !== el.select) {
        if (selectHtml !== state.lastSelectHtml) {
          el.select.innerHTML = selectHtml;
          state.lastSelectHtml = selectHtml;
        }
        if (summaryIncluded && el.select.value !== summary.id) {
          el.select.value = summary.id;
        } else if (!summaryIncluded && el.select.value !== "") {
          el.select.value = "";
        }
      }
    }

    if (state.open) {
      if (summary && !state.details.has(summary.id) && !state.inFlightDetails.has(summary.id)) {
        loadDetail(summary.id);
      }
      renderPanel(summary, activeMeta);
    }
  }

  function renderPanel(summary, activeMeta, force = false) {
    if (!summary) {
      el.panel.innerHTML = state.listError
        ? `<div class="err-box">${esc(state.listError)}</div>`
        : '<div class="empty">No requests captured yet.</div>';
      state.lastPanelKey = "empty";
      return;
    }

    const detail = state.details.get(summary.id);
    if (!detail) {
      el.panel.innerHTML = '<div class="empty">Loading request details…</div>';
      state.lastPanelKey = `loading:${summary.id}`;
      return;
    }

    if (detail.__error) {
      el.panel.innerHTML = `<div class="err-box">${esc(detail.__error)} <button type="button" class="copy-btn" data-action="retry-detail" data-id="${esc(summary.id)}">Retry</button></div>`;
      state.lastPanelKey = `error:${summary.id}`;
      return;
    }

    const active =
      detail.collectors?.find((c) => c.id === activeMeta?.id) || detail.collectors?.[0] || null;
    const panelKey = `${detail.id}:${active?.id || "none"}`;
    if (!force && panelKey === state.lastPanelKey && state.lastPanelDetailId === detail.id) {
      return;
    }

    const prevScroll = state.lastPanelKey === panelKey ? el.panel.scrollTop : 0;
    if (!active) {
      el.panel.innerHTML = '<div class="empty">No collector data available.</div>';
    } else {
      const renderer = RENDERERS.get(active.id) || renderGeneric;
      try {
        const rendered = renderer(active.data, detail);
        if (rendered instanceof Node) {
          el.panel.replaceChildren(rendered);
        } else {
          el.panel.innerHTML = String(rendered ?? "");
        }
        if (active.id === "timeline") {
          applyTimelineWidths();
        } else if (active.id === "route" && state.showAllRoutes && !state.allRoutes) {
          loadAllRoutes();
        }
      } catch (err) {
        console.error(`[laravel-rs-toolbar] Renderer "${active.id}" failed:`, err);
        el.panel.innerHTML = `<div class="err-box">Renderer <strong>${esc(active.id)}</strong> failed: ${esc(err?.message || err)}</div>`;
      }
    }

    state.lastPanelKey = panelKey;
    state.lastPanelDetailId = detail.id;
    el.panel.scrollTop = prevScroll;
  }

  function closeMenus() {
    const changed = state.moreTabsOpen || state.actionsMenuOpen;
    state.moreTabsOpen = false;
    state.actionsMenuOpen = false;
    return changed;
  }

  function toggleOpen(force) {
    closeMenus();
    state.open = typeof force === "boolean" ? force : !state.open;
    storage.set(STORAGE.open, String(state.open));
    render();
  }

  function toggleMinimized(force, manageFocus = false) {
    closeMenus();
    state.minimized = typeof force === "boolean" ? force : !state.minimized;
    storage.set(STORAGE.minimized, String(state.minimized));
    render();
    if (manageFocus) {
      if (state.minimized) el.restore.focus?.();
      else el.toggleBtn.focus?.();
    }
  }

  function handleShortcut(e) {
    if (e.key === "Escape" && (state.moreTabsOpen || state.actionsMenuOpen)) {
      const returnFocusTo = state.moreTabsOpen ? el.moreTabsBtn : el.actionsMenuBtn;
      closeMenus();
      render();
      returnFocusTo?.focus?.();
      return;
    }
    if (e.repeat || !e.altKey || !e.shiftKey) return;
    if (e.code !== "KeyL" && e.code !== "KeyC") return;
    const active = e.composedPath?.()[0] || document.activeElement;
    const tag = active?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || active?.isContentEditable) {
      return;
    }
    e.preventDefault();
    if (e.code === "KeyC") {
      if (selectedSummary()) {
        triggerCopyAi(el.barCopyAiBtn);
      }
      return;
    }
    if (state.minimized) toggleMinimized(false, true);
    else toggleOpen();
  }

  for (const evt of [
    "keydown",
    "keyup",
    "keypress",
    "pointerdown",
    "pointerup",
    "mousedown",
    "click",
    "focusin",
    "input",
    "wheel",
    "touchmove",
  ]) {
    host.addEventListener(evt, (e) => {
      if (evt === "keydown") handleShortcut(e);
      e.stopPropagation();
    });
  }

  document.addEventListener?.("click", (e) => {
    if (e.target === host) return;
    if (closeMenus()) render();
  });

  el.restore.addEventListener("click", () => toggleMinimized(false, true));

  shadow.addEventListener("click", async (e) => {
    const insideMore = Boolean(e.target?.closest?.("#more-tabs-wrap"));
    const insideActions = Boolean(e.target?.closest?.("#actions-menu-wrap"));
    const target = e.target.closest(
      "[data-action], [data-tab], [data-copy-idx], [data-copy-runnable-idx]",
    );
    if (!target) {
      let changed = false;
      if (state.moreTabsOpen && !insideMore) {
        state.moreTabsOpen = false;
        changed = true;
      }
      if (state.actionsMenuOpen && !insideActions) {
        state.actionsMenuOpen = false;
        changed = true;
      }
      if (changed) render();
      return;
    }

    const action = target.getAttribute("data-action");
    if (action === "toggle-more-tabs") {
      state.moreTabsOpen = !state.moreTabsOpen;
      state.actionsMenuOpen = false;
      render();
      return;
    }
    if (action === "toggle-actions-menu") {
      state.actionsMenuOpen = !state.actionsMenuOpen;
      state.moreTabsOpen = false;
      render();
      return;
    }
    if (!insideMore && state.moreTabsOpen) state.moreTabsOpen = false;
    if (!insideActions && state.actionsMenuOpen) state.actionsMenuOpen = false;

    if (action === "toggle-open") return toggleOpen();
    if (action === "minimize") return toggleMinimized(true, true);
    if (action === "toggle-pin") {
      state.pinned = !state.pinned;
      state.actionsMenuOpen = false;
      render();
      return;
    }
    if (action === "toggle-history-filter") {
      state.historyFilterOpen = !state.historyFilterOpen;
      if (!state.historyFilterOpen && state.historyFilter) {
        state.historyFilter = "";
      }
      state.lastSelectHtml = "";
      render();
      if (state.historyFilterOpen) {
        el.historyFilterInput.focus?.();
      }
      return;
    }
    if (action === "select-request") {
      const id = target.getAttribute("data-id");
      if (id && state.summaries.some((r) => r.id === id)) {
        state.selectedId = id;
        state.pinned = id !== state.summaries[0]?.id;
        state.lastPanelKey = "";
        if (!state.details.has(id) && !state.inFlightDetails.has(id)) {
          loadDetail(id);
        }
        render();
      }
      return;
    }
    if (action === "copy-ai") {
      await triggerCopyAi(target);
      return;
    }
    if (action === "copy-chain-ai") {
      const restoreLabel =
        target.id === "copy-chain-ai-btn" ? "Copy Redirect Chain" : "Copy Chain AI";
      const summary = selectedSummary();
      if (!summary) return;
      const chain = collectRedirectChain(summary);
      if (chain.length < 2) {
        flashButtonLabel(target, "Failed", restoreLabel);
        return;
      }
      const seq = state.clearSeq;
      const details = await Promise.all(chain.map((s) => ensureDetail(s.id, seq)));
      if (seq !== state.clearSeq) return;
      if (details.some((d) => !d)) {
        flashButtonLabel(target, "Failed", restoreLabel);
        return;
      }
      try {
        const steps = chain.map((s, i) => ({ summary: s, detail: details[i] }));
        await copyText(buildRedirectChainAiReport(steps));
        flashButtonLabel(target, "Copied", restoreLabel);
      } catch {
        flashButtonLabel(target, "Failed", restoreLabel);
      }
      return;
    }
    if (action === "copy-diff-ai") {
      const restoreLabel = "Copy Diff vs prev";
      const summary = selectedSummary();
      const prevSummary = findPreviousSameRoute(summary);
      if (!summary || !prevSummary) {
        flashButtonLabel(target, "Failed", restoreLabel);
        return;
      }
      const seq = state.clearSeq;
      const [prevDetail, currDetail] = await Promise.all([
        ensureDetail(prevSummary.id, seq),
        ensureDetail(summary.id, seq),
      ]);
      if (seq !== state.clearSeq) return;
      if (!prevDetail || !currDetail) {
        flashButtonLabel(target, "Failed", restoreLabel);
        return;
      }
      try {
        await copyText(buildDiffAiReport(prevSummary, prevDetail, summary, currDetail));
        flashButtonLabel(target, "Copied", restoreLabel);
      } catch {
        flashButtonLabel(target, "Failed", restoreLabel);
      }
      return;
    }
    if (
      action === "copy-exception-ai" ||
      action === "copy-query-ai" ||
      action === "copy-group-ai" ||
      action === "copy-explain-ai" ||
      action === "copy-timeline-ai" ||
      action === "copy-curl" ||
      action === "copy-validation-ai"
    ) {
      const restoreLabel = action === "copy-curl" ? "Copy cURL" : "Copy AI";
      const summary = selectedSummary();
      if (!summary) return;
      const seq = state.clearSeq;
      const detail = await ensureDetail(summary.id, seq);
      if (seq !== state.clearSeq) return;
      if (!detail) {
        flashButtonLabel(target, "Failed", restoreLabel);
        return;
      }
      try {
        let text = "";
        if (action === "copy-exception-ai") {
          const excIdx = Number(target.getAttribute("data-exc-idx"));
          text = buildExceptionAiReport(summary, detail, excIdx);
        } else if (action === "copy-query-ai") {
          const qIdx = Number(target.getAttribute("data-q-idx"));
          text = buildQueryAiReport(summary, detail, qIdx, "slow");
        } else if (action === "copy-group-ai") {
          const qIdx = Number(target.getAttribute("data-q-idx"));
          const kind = target.getAttribute("data-group-kind") === "dup" ? "dup" : "n1";
          text = buildQueryAiReport(summary, detail, qIdx, kind);
        } else if (action === "copy-explain-ai") {
          const qIdx = Number(target.getAttribute("data-q-idx"));
          text = buildQueryAiReport(summary, detail, qIdx, "explain");
        } else if (action === "copy-timeline-ai") {
          text = buildTimelineAiReport(summary, detail);
        } else if (action === "copy-curl") {
          text = buildCurlCommand(summary, detail);
        } else if (action === "copy-validation-ai") {
          text = buildValidationAiReport(summary, detail);
        }
        await copyText(text);
        flashButtonLabel(target, "Copied", restoreLabel);
      } catch {
        flashButtonLabel(target, "Failed", restoreLabel);
      }
      return;
    }
    if (action === "export-json") {
      const summary = selectedSummary();
      if (!summary) return;
      const seq = state.clearSeq;
      let detail = state.details.get(summary.id);
      if (!detail) {
        await loadDetail(summary.id);
        if (seq !== state.clearSeq) return;
        detail = state.details.get(summary.id);
      }
      if (!detail || detail.__error) {
        flashButtonLabel(target, "Failed", "JSON");
        return;
      }
      try {
        const json = JSON.stringify(detail, null, 2);
        if (typeof Blob !== "undefined" && typeof URL !== "undefined" && URL.createObjectURL) {
          const blob = new Blob([json], { type: "application/json" });
          const url = URL.createObjectURL(blob);
          const a = document.createElement("a");
          a.href = url;
          a.download = `toolbar-${String(detail.id || "request").replace(/[^a-zA-Z0-9._-]/g, "_")}.json`;
          document.body.appendChild(a);
          a.addEventListener("click", (ev) => ev.stopPropagation(), { once: true });
          a.click();
          a.remove();
          setTimeout(() => URL.revokeObjectURL(url), OBJECT_URL_REVOKE_MS);
          flashButtonLabel(target, "Saved", "JSON");
        } else {
          await copyText(json);
          flashButtonLabel(target, "Copied", "JSON");
        }
      } catch {
        flashButtonLabel(target, "Failed", "JSON");
      }
      return;
    }
    if (action === "retry-detail") {
      const id = target.getAttribute("data-id");
      if (id) {
        state.details.delete(id);
        state.lastPanelKey = "";
        loadDetail(id);
        render();
      }
      return;
    }
    if (action === "toggle-group") {
      // Toggle in place (no re-render) so the CSS transition can run.
      const group = target.getAttribute("data-group");
      const open = !state.expandedGroups.delete(group);
      if (open) state.expandedGroups.add(group);
      // A header pinned to the top of the panel drops back to its natural spot, far above, the
      // moment `open` goes away; note that now and put it back in view right after.
      const panelTop = el.panel.getBoundingClientRect?.().top;
      const pinned = !open && target.getBoundingClientRect?.().top <= panelTop + 1;
      const card = target.closest(".q-group");
      card?.classList.toggle("open", open);
      target.setAttribute("aria-expanded", String(open));
      // `inert` takes collapsed runs out of the tab order and a11y tree immediately, while the
      // CSS height transition is still running; focus goes back to the header.
      card?.querySelector?.(".q-runs")?.toggleAttribute?.("inert", !open);
      if (!open) target.focus?.();
      if (pinned) target.scrollIntoView?.({ block: "start" });
      return;
    }
    if (action === "toggle-dups" || action === "toggle-n1" || action === "toggle-slow") {
      const key =
        action === "toggle-dups"
          ? "duplicatesOnly"
          : action === "toggle-n1"
            ? "nPlusOneOnly"
            : "slowOnly";
      state[key] = !state[key];
      target.classList.toggle("active", state[key]);
      target.setAttribute("aria-pressed", String(state[key]));
      rerenderQueryRows();
      return;
    }
    if (action === "toggle-sql-pretty") {
      state.sqlPretty = !state.sqlPretty;
      storage.set(STORAGE.sqlPretty, String(state.sqlPretty));
      target.classList.toggle("active", state.sqlPretty);
      target.setAttribute("aria-pressed", String(state.sqlPretty));
      rerenderQueryRows();
      return;
    }
    if (action === "explain-query") {
      const qIdx = Number(target.getAttribute("data-q-idx"));
      const detail = selectedDetail();
      if (detail?.id && Number.isInteger(qIdx) && qIdx >= 0) {
        runExplain(detail.id, qIdx, true);
      }
      return;
    }
    if (action === "close-explain") {
      const key = target.getAttribute("data-explain-key");
      if (key) {
        state.explains.delete(key);
        rerenderQueryRows();
        const sep = key.lastIndexOf(":");
        const qIdx = sep === -1 ? "" : key.slice(sep + 1);
        if (qIdx !== "") {
          el.panel
            .querySelector(`[data-action="explain-query"][data-q-idx="${CSS.escape(qIdx)}"]`)
            ?.focus({ preventScroll: true });
        }
      }
      return;
    }
    if (action === "toggle-all-routes") {
      state.showAllRoutes = !state.showAllRoutes;
      const summary = selectedSummary();
      const activeMeta = resolveTab(summary?.collectors || []);
      renderPanel(summary, activeMeta, true);
      if (state.showAllRoutes && (!state.allRoutes || state.allRoutes.error)) {
        loadAllRoutes();
      }
      el.panel.querySelector('[data-action="toggle-all-routes"]')?.focus({ preventScroll: true });
      return;
    }
    if (action === "retry-routes") {
      loadAllRoutes();
      return;
    }
    if (action === "tl-filter") {
      const next = target.getAttribute("data-filter") || "all";
      if (state.timelineFilter !== next) {
        state.timelineFilter = next;
        const summary = selectedSummary();
        const activeMeta = resolveTab(summary?.collectors || []);
        renderPanel(summary, activeMeta, true);
        el.panel.scrollTop = 0;
        el.panel
          .querySelector(`[data-action="tl-filter"][data-filter="${CSS.escape(next)}"]`)
          ?.focus({ preventScroll: true });
      }
      return;
    }
    if (action === "tl-sort") {
      const next = target.getAttribute("data-sort") || "order";
      if (state.timelineSort !== next) {
        state.timelineSort = next;
        const summary = selectedSummary();
        const activeMeta = resolveTab(summary?.collectors || []);
        renderPanel(summary, activeMeta, true);
        el.panel.scrollTop = 0;
        el.panel
          .querySelector(`[data-action="tl-sort"][data-sort="${CSS.escape(next)}"]`)
          ?.focus({ preventScroll: true });
      }
      return;
    }
    if (action === "tl-toggle") {
      const key = target.getAttribute("data-tl-key");
      const order = Number(target.getAttribute("data-tl-order"));
      const itemEl = target.closest(".tl-item");
      const wasExpanded = state.timelineExpandedKey === key;

      // Collapse previously expanded item in-place (O(1) DOM update)
      const prevExpanded = el.panel.querySelector(".tl-item.expanded");
      if (prevExpanded && prevExpanded !== itemEl) {
        prevExpanded.classList.remove("expanded");
        const prevBtn = prevExpanded.querySelector('[data-action="tl-toggle"]');
        prevBtn?.setAttribute("aria-expanded", "false");
        prevBtn?.removeAttribute("aria-controls");
        const prevChev = prevBtn?.querySelector(".tl-chev");
        if (prevChev) prevChev.textContent = "▸";
        prevExpanded.querySelector(".tl-detail")?.remove();
      }

      if (wasExpanded) {
        state.timelineExpandedKey = null;
        if (itemEl) {
          itemEl.classList.remove("expanded");
          target.setAttribute("aria-expanded", "false");
          target.removeAttribute("aria-controls");
          const chev = target.querySelector(".tl-chev");
          if (chev) chev.textContent = "▸";
          itemEl.querySelector(".tl-detail")?.remove();
        }
      } else {
        state.timelineExpandedKey = null;
        const detail = selectedDetail();
        const tl = detail?.collectors?.find((c) => c.id === "timeline");
        if (itemEl && detail && tl) {
          const ctx = computeTimelineContext(tl.data, detail);
          const ev = ctx.allEvents.find((item) => item.order === order);
          if (ev) {
            state.timelineExpandedKey = key;
            itemEl.classList.add("expanded");
            target.setAttribute("aria-expanded", "true");
            target.setAttribute("aria-controls", `tl-detail-${ev.order}`);
            const chev = target.querySelector(".tl-chev");
            if (chev) chev.textContent = "▾";
            itemEl.querySelector(".tl-detail")?.remove();
            const tpl = document.createElement("div");
            tpl.innerHTML = renderTimelineDetail(ev, ctx, detail);
            const detailNode = tpl.firstElementChild;
            if (detailNode) itemEl.appendChild(detailNode);
          }
        }
      }
      return;
    }
    if (action === "tl-copy-sql") {
      const order = Number(target.getAttribute("data-tl-order"));
      const detail = selectedDetail();
      const tl = detail?.collectors?.find((c) => c.id === "timeline");
      const events = normalizeTimelineEvents(tl?.data, detail);
      const ev = events.find((item) => item.order === order);
      const resolvedSql = ev ? resolveTimelineQuery(ev, detail).sql : "";
      if (resolvedSql) {
        try {
          await copyText(String(resolvedSql));
          flashButtonLabel(target, "Copied", "Copy SQL");
        } catch {
          flashButtonLabel(target, "Failed", "Copy SQL");
        }
      }
      return;
    }
    if (action === "tl-jump-query") {
      const qIdx = target.getAttribute("data-q-idx");
      const parsedIdx = qIdx !== null ? Number(qIdx) : Number.NaN;
      state.queryFilter = "";
      state.duplicatesOnly = false;
      state.nPlusOneOnly = false;
      state.slowOnly = false;
      state.ensureQueryIdx = Number.isInteger(parsedIdx) && parsedIdx >= 0 ? parsedIdx : null;
      state.tab = "queries";
      storage.set(STORAGE.tab, state.tab);
      state.lastPanelKey = "";
      render();
      if (qIdx !== null) {
        const sel = `[data-q-idx="${CSS.escape(qIdx)}"]`;
        const row =
          el.panel.querySelector(`.q-row${sel}`) || el.panel.querySelector(`.q-run${sel}`);
        if (row) {
          row.scrollIntoView({ block: "center" });
          row.focus({ preventScroll: true });
          row.classList.add("q-highlight");
          setTimeout(() => row.classList.remove("q-highlight"), HIGHLIGHT_FLASH_MS);
        }
      }
      state.ensureQueryIdx = null;
      return;
    }
    if (action === "clear") {
      try {
        const res = await origFetch(`${endpoint}/requests`, {
          method: "DELETE",
          headers: { "X-Toolbar": "1" },
        });
        if (!res.ok) {
          flashButtonLabel(target, "Failed", "Clear");
          return;
        }
        state.clearSeq += 1;
        state.summaries = [];
        state.details.clear();
        state.inFlightDetails.clear();
        state.explains.clear();
        state.allRoutes = null;
        state.showAllRoutes = false;
        state.expandedGroups.clear();
        state.selectedId = null;
        state.pinned = false;
        state.listError = null;
        state.queryFilter = "";
        state.messageFilter = "";
        state.cacheFilter = "";
        state.routesFilter = "";
        state.historyFilter = "";
        state.historyFilterOpen = false;
        closeMenus();
        state.duplicatesOnly = false;
        state.nPlusOneOnly = false;
        state.slowOnly = false;
        state.ensureQueryIdx = null;
        state.timelineFilter = "all";
        state.timelineSort = "order";
        state.timelineExpandedKey = null;
        state.lastTabsHtml = "";
        state.lastMoreTabsHtml = "";
        state.lastPillsHtml = "";
        state.lastDurationTooltip = "";
        state.lastSelectHtml = "";
        state.lastPanelKey = "";
        state.lastPanelDetailId = null;
        render();
      } catch (err) {
        console.error("[laravel-rs-toolbar] Failed to clear requests:", err);
        flashButtonLabel(target, "Failed", "Clear");
      }
      return;
    }

    const tab = target.getAttribute("data-tab");
    if (tab) {
      closeMenus();
      if (state.open && state.tab === tab) {
        toggleOpen(false);
      } else {
        state.tab = tab;
        storage.set(STORAGE.tab, state.tab);
        toggleOpen(true);
      }
      return;
    }

    const copyRunnableIdx = target.getAttribute("data-copy-runnable-idx");
    if (copyRunnableIdx !== null) {
      const detail = selectedDetail();
      const queries = detail?.collectors?.find((c) => c.id === "queries");
      const stmt = queries?.data?.statements?.[Number(copyRunnableIdx)];
      if (stmt) {
        try {
          await copyText(interpolateSql(stmt.sql ?? "", stmt.bindings, stmt.driver));
          flashButtonLabel(target, "Copied", "Copy SQL+");
        } catch {
          flashButtonLabel(target, "Failed", "Copy SQL+");
        }
      }
      return;
    }

    const copyIdx = target.getAttribute("data-copy-idx");
    if (copyIdx !== null) {
      const detail = selectedDetail();
      const queries = detail?.collectors?.find((c) => c.id === "queries");
      const stmt = queries?.data?.statements?.[Number(copyIdx)];
      if (stmt) {
        try {
          await copyText(String(stmt.sql ?? ""));
          flashButtonLabel(target, "Copied", "Copy");
        } catch {
          flashButtonLabel(target, "Failed", "Copy");
        }
      }
    }
  });

  el.select.addEventListener("blur", () => {
    render();
  });

  shadow.addEventListener("change", (e) => {
    if (e.target.id === "req-select") {
      if (!e.target.value) return;
      state.selectedId = e.target.value;
      state.pinned = state.selectedId !== state.summaries[0]?.id;
      state.lastPanelKey = "";
      render();
    }
  });

  shadow.addEventListener("input", (e) => {
    const action = e.target.getAttribute("data-action");
    if (action === "filter-queries") {
      state.queryFilter = e.target.value;
      rerenderQueryRows();
    } else if (action === "filter-messages") {
      state.messageFilter = e.target.value;
      const list = el.panel.querySelector("#msg-list");
      const detail = selectedDetail();
      const messages = detail?.collectors?.find((c) => c.id === "messages");
      if (list && messages) {
        list.innerHTML = renderMessageRows(messages.data);
      }
    } else if (action === "filter-cache") {
      state.cacheFilter = e.target.value;
      const list = el.panel.querySelector("#cache-list");
      const detail = selectedDetail();
      const cache = detail?.collectors?.find((c) => c.id === "cache");
      if (list && cache) {
        list.innerHTML = renderCacheRows(cache.data);
      }
    } else if (action === "filter-routes") {
      state.routesFilter = e.target.value;
      const container = el.panel.querySelector("#routes-list");
      const detail = selectedDetail();
      const route = detail?.collectors?.find((c) => c.id === "route");
      if (container) {
        container.innerHTML = renderAllRoutesRows(route?.data);
      }
    } else if (action === "filter-history") {
      state.historyFilter = e.target.value;
      state.lastSelectHtml = "";
      render();
    }
  });

  el.tabs.addEventListener("scroll", syncTabsOverflow, { passive: true });
  el.tabs.addEventListener("keydown", (e) => {
    if (!["ArrowRight", "ArrowLeft", "Home", "End"].includes(e.key)) return;
    const tabs = Array.from(el.tabs.querySelectorAll('[role="tab"]'));
    const idx = tabs.indexOf(shadow.activeElement);
    if (idx === -1 || !tabs.length) return;
    e.preventDefault();
    let nextIdx = idx;
    if (e.key === "ArrowRight") nextIdx = (idx + 1) % tabs.length;
    else if (e.key === "ArrowLeft") nextIdx = (idx - 1 + tabs.length) % tabs.length;
    else if (e.key === "Home") nextIdx = 0;
    else if (e.key === "End") nextIdx = tabs.length - 1;
    const next = tabs[nextIdx];
    next.focus();
    if (state.open && (tabs.length <= 1 || nextIdx === idx)) return;
    next.click();
  });

  el.resizer.addEventListener("pointerdown", (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    el.resizer.setPointerCapture(e.pointerId);
    const startY = e.clientY;
    const startH = state.height;
    const onMove = (ev) => {
      state.height = clampHeight(startH + (startY - ev.clientY));
      el.panel.style.height = `${state.height}px`;
      syncResizerAria();
    };
    const onUp = () => {
      storage.set(STORAGE.height, String(Math.round(state.height)));
      el.resizer.removeEventListener("pointermove", onMove);
      el.resizer.removeEventListener("pointerup", onUp);
      el.resizer.removeEventListener("pointercancel", onUp);
    };
    el.resizer.addEventListener("pointermove", onMove);
    el.resizer.addEventListener("pointerup", onUp);
    el.resizer.addEventListener("pointercancel", onUp);
  });

  el.resizer.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowUp" && e.key !== "ArrowDown") return;
    e.preventDefault();
    state.height = clampHeight(
      state.height + (e.key === "ArrowUp" ? RESIZER_KEY_STEP_PX : -RESIZER_KEY_STEP_PX),
    );
    el.panel.style.height = `${state.height}px`;
    syncResizerAria();
    storage.set(STORAGE.height, String(Math.round(state.height)));
  });

  window.addEventListener("keydown", handleShortcut);
  window.addEventListener("resize", () => {
    state.height = clampHeight(state.height);
    if (state.open) el.panel.style.height = `${state.height}px`;
    syncResizerAria();
    syncTabsOverflow();
  });

  window.fetch = async (...args) => {
    const response = await origFetch(...args);
    const first = args[0];
    const reqUrl =
      typeof first === "string"
        ? first
        : typeof URL !== "undefined" && first instanceof URL
          ? first.href
          : typeof first?.url === "string"
            ? first.url
            : "";
    if (isSameOriginUrl(reqUrl)) {
      const id = response.headers.get("x-toolbar-id");
      if (id) refresh(id);
    }
    return response;
  };

  const origOpen = XMLHttpRequest.prototype.open;
  const origSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function (method, url, ...rest) {
    xhrUrls.set(this, String(url || ""));
    return origOpen.call(this, method, url, ...rest);
  };
  XMLHttpRequest.prototype.send = function (...args) {
    const url = xhrUrls.get(this) || "";
    if (!url.includes(`${endpoint}/`) && isSameOriginUrl(url)) {
      this.addEventListener(
        "loadend",
        () => {
          const id = this.getResponseHeader("x-toolbar-id");
          if (id) refresh(id);
        },
        { once: true },
      );
    }
    return origSend.apply(this, args);
  };

  new MutationObserver(() => syncTheme()).observe(document.documentElement, {
    attributes: true,
    attributeFilter: ["class", "data-theme"],
  });
  window.matchMedia?.("(prefers-color-scheme: dark)").addEventListener?.("change", syncTheme);
  window.addEventListener("pageshow", (e) => {
    if (e.persisted) refresh();
  });

  window.__LARAVEL_RS_TOOLBAR_INIT__ = true;
  window.LaravelRsToolbar = {
    registerRenderer(id, fn) {
      if (typeof id === "string" && typeof fn === "function") {
        RENDERERS.set(id, fn);
        state.lastPanelKey = "";
        render();
      }
    },
    esc,
    refresh,
  };

  window.dispatchEvent(
    new CustomEvent("laravel-rs-toolbar:ready", { detail: window.LaravelRsToolbar }),
  );

  render();
  refresh();
})();
