(() => {
  if (window.self !== window.top) return;

  if (window.__LARAVEL_RUST_LENS_INIT__) {
    const prevHost = window.__LARAVEL_RUST_LENS_HOST__;
    if (prevHost && !prevHost.isConnected) {
      document.documentElement.appendChild(prevHost);
    }
    return;
  }

  const scriptEl =
    document.currentScript || document.querySelector("script[data-laravel-rust-lens]");
  const endpoint = (scriptEl?.getAttribute("data-endpoint") || "/_lens").replace(/\/+$/, "");
  const scriptNonce = scriptEl?.nonce || scriptEl?.getAttribute("nonce") || "";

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

  const STORAGE = {
    open: "laravel_rust_lens_open",
    minimized: "laravel_rust_lens_minimized",
    tab: "laravel_rust_lens_tab",
    height: "laravel_rust_lens_height",
  };

  const MAX_RENDERED_QUERIES = 500;
  const MAX_RENDERED_MESSAGES = 500;
  const MAX_CLIENT_SUMMARIES = 200;

  const state = {
    open: storage.get(STORAGE.open) === "true",
    minimized: storage.get(STORAGE.minimized) === "true",
    tab: storage.get(STORAGE.tab) || "queries",
    height: clampHeight(Number(storage.get(STORAGE.height)) || 280),
    summaries: [],
    details: new Map(),
    inFlightDetails: new Set(),
    selectedId: null,
    pinned: false,
    dark: null,
    queryFilter: "",
    messageFilter: "",
    duplicatesOnly: false,
    nPlusOneOnly: false,
    expandedGroups: new Set(),
    clearSeq: 0,
    listError: null,
    lastTabsHtml: "",
    lastPillsHtml: "",
    lastSelectHtml: "",
    lastPanelKey: "",
    lastPanelDetailId: null,
  };

  const origFetch = window.fetch.bind(window);
  const xhrUrls = new WeakMap();

  const host = document.createElement("div");
  host.id = "laravel-rust-lens";
  window.__LARAVEL_RUST_LENS_HOST__ = host;
  document.documentElement.appendChild(host);
  const shadow = host.attachShadow({ mode: "open" });

  function clampHeight(px) {
    const max = Math.max(120, Math.floor(window.innerHeight * 0.65));
    const min = Math.min(160, max);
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
    if (typeof ms !== "number" || Number.isNaN(ms)) return "0ms";
    return ms < 1 ? `${Math.round(ms * 1000)}µs` : `${ms.toFixed(2)}ms`;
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

  function isSameOriginUrl(url) {
    try {
      const parsed = new URL(String(url), window.location.href);
      return parsed.origin === window.location.origin;
    } catch {
      return false;
    }
  }

  function kvRows(entries, monoKey = false) {
    if (!entries.length) return '<tr><td colspan="2">—</td></tr>';
    return entries
      .map(
        ([k, v]) =>
          `<tr><th class="${monoKey ? "mono" : ""}">${esc(k)}</th><td class="mono">${v}</td></tr>`,
      )
      .join("");
  }

  function headerRows(map) {
    return Object.entries(map || {}).map(([k, raw]) => {
      const values = Array.isArray(raw) ? raw : [raw];
      return [k, values.map((v) => `<div>${esc(v)}</div>`).join("")];
    });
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

  function queryKey(q) {
    const bindings = Array.isArray(q.bindings) ? q.bindings : [];
    if (bindings.some((b) => b?.value === null || b?.value === undefined)) {
      return null;
    }
    return JSON.stringify([String(q.sql ?? ""), bindings.map((b) => String(b.value))]);
  }

  // Identical SQL run at least this many times with varying bindings is flagged as N+1.
  const N_PLUS_ONE_THRESHOLD = 3;
  // Sparkline bars per group; longer groups are bucketed so the bars still cover every run.
  const SPARK_BARS = 12;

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

  function renderQueryRows(data) {
    const statements = Array.isArray(data?.statements) ? data.statements : [];
    const nPlusOne = findNPlusOne(statements);
    // Lens stops capturing past its limit, so a truncated request may have run more.
    const atLeast = Number(data?.truncated_count ?? 0) > 0 ? "≥" : "";
    // Exact repeats (same SQL and bindings): how often, and how long they took in total.
    const exact = new Map();
    for (const q of statements) {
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
        // Repeats of the same N+1 or exact-duplicate query collapse into one card.
        const group = n1 ? `n1:${q.sql}` : dup && q.sql ? `dup:${key}` : null;
        if (group && !firstIdx.has(group)) firstIdx.set(group, idx);
        return { q, idx, dup, n1, group, stats: n1 || exact.get(key) };
      })
      .filter(({ q, dup, n1 }) => {
        if (state.duplicatesOnly && hasDup && !dup) return false;
        if (state.nPlusOneOnly && nPlusOne.size && !n1) return false;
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
    const visible = units.slice(0, MAX_RENDERED_QUERIES);
    const hiddenCount = units.length - visible.length;

    const bindingsHtml = (q) =>
      Array.isArray(q.bindings) && q.bindings.length
        ? `<div class="bindings">${q.bindings
            .map((b, i) => {
              const display =
                b?.value !== null && b?.value !== undefined
                  ? esc(b.value)
                  : `&lt;${esc(b?.type_name || "opaque")}&gt;`;
              return `<span class="binding">#${i + 1}: ${display}</span>`;
            })
            .join("")}</div>`
        : "";
    const copyBtn = (idx) =>
      `<button type="button" class="copy-btn" data-copy-idx="${idx}" title="Copy SQL" aria-live="polite">Copy</button>`;

    const renderRow = ({ q, idx }) => `
          <div class="q-row">
            <div class="q-top">
              <span class="q-idx">${idx + 1}</span>
              <code class="q-sql">${esc(q.sql)}</code>
              <div class="q-meta">
                <span class="badge">${esc(q.connection)} · ${esc(q.driver)}</span>
                <span class="badge mono">${formatMs(elapsed(q))}</span>
                ${copyBtn(idx)}
              </div>
            </div>
            ${bindingsHtml(q)}
            <div class="q-loc mono">${esc(q.location)}${q.joined_transaction ? " · in transaction" : ""}</div>
          </div>`;

    const renderRun = (run, sameLocation, maxMs, isN1) => `
              <div class="q-run">
                <span class="q-idx">${run.idx + 1}</span>
                <div class="q-run-main">
                  ${bindingsHtml(run.q)}
                  ${sameLocation ? "" : `<span class="q-loc mono">${esc(run.q.location)}</span>`}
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
      const id = `${state.selectedId}:${firstIdx.get(group)}`;
      const open = state.expandedGroups.has(id);
      const sameLocation = runs.every((r) => r.q.location === q.location);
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
      const sub = [sameLocation ? esc(q.location) : "", `${esc(q.connection)} · ${esc(q.driver)}`]
        .filter(Boolean)
        .join(" · ");
      const note =
        runs.length < stats.count ? `Showing ${runs.length} of ${atLeastCount} runs` : "";
      return `
          <div class="q-group${isN1 ? "" : " dup"}${open ? " open" : ""}">
            <button type="button" class="q-group-head" data-action="toggle-group" data-group="${esc(id)}" aria-expanded="${open}" aria-label="${esc(label)}" title="Show or hide ${runs.length} ${runs.length === 1 ? "run" : "runs"}">
              <span class="q-tile" title="${title}" aria-hidden="true"><b>${atLeastCount}×</b><i>${isN1 ? "N+1" : "Dup"}</i></span>
              <span class="q-group-main">
                <code class="q-sql">${esc(q.sql)}</code>
                <span class="q-group-sub mono">${sub}</span>
              </span>
              <svg class="q-spark" width="${bars * 5 - 2}" height="20" aria-hidden="true">${spark}</svg>
              <span class="q-total" aria-hidden="true"><b>${formatMs(stats.ms)}</b><i>total</i></span>
              <span class="q-chevron" aria-hidden="true">›</span>
            </button>
            <div class="q-runs"${open ? "" : " inert"}><div class="q-runs-clip"><div class="q-runs-panel">
              ${runs.map((run) => renderRun(run, sameLocation, maxMs, isN1)).join("")}
              <div class="q-runs-foot"><span class="q-run-note">${note}</span>${copyBtn(runs[0].idx)}</div>
            </div></div></div>
          </div>`;
    };

    const rows = visible
      .map((unit) => (Array.isArray(unit) ? renderGroup(unit) : renderRow(unit)))
      .join("");

    const footer =
      hiddenCount > 0
        ? `<div class="empty">Showing first ${MAX_RENDERED_QUERIES} of ${units.length} results.</div>`
        : "";
    return rows + footer;
  }

  function renderQueries(data) {
    const statements = Array.isArray(data?.statements) ? data.statements : [];
    if (!statements.length) {
      return '<div class="empty">No database queries executed during this request.</div>';
    }

    const count = Number(data?.count ?? statements.length);
    const dupCount = Number(data?.duplicate_count ?? 0);
    const similarCount = Number(data?.similar_count ?? 0);
    const truncCount = Number(data?.truncated_count ?? 0);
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
            similarCount > 0
              ? `<span class="sep">·</span><span class="badge">${esc(similarCount)} similar</span>`
              : ""
          }
          ${
            truncCount > 0
              ? `<span class="sep">·</span><span class="badge warn">${esc(truncCount)} truncated</span>`
              : ""
          }
        </div>
        <input class="filter-input" data-action="filter-queries" type="search" placeholder="Filter SQL or file…" value="${esc(state.queryFilter)}" aria-label="Filter queries" />
      </div>
      <div class="q-list" id="q-list">${renderQueryRows(data)}</div>`;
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
    return `<table class="kv-table"><tbody>${kvRows([
      ["Method", esc(data?.method)],
      ["Path", `${esc(data?.path)}${data?.query_string ? `?${esc(data.query_string)}` : ""}`],
      [
        "Status",
        `<span class="badge ${statusTone(data?.status)} mono">${esc(data?.status)}</span>`,
      ],
      ["Route URI", esc(data?.uri || "—")],
      ["Handler", esc(data?.handler || "—")],
      ["Route Params", params],
      ["Inertia", inertia],
    ])}</tbody></table>`;
  }

  function renderRequest(data) {
    return `
      <div class="split">
        <div>
          <div class="section-title">Request Headers</div>
          <table class="kv-table"><tbody>${kvRows(headerRows(data?.request_headers), true)}</tbody></table>
        </div>
        <div>
          <div class="section-title">Response Headers</div>
          <table class="kv-table"><tbody>${kvRows(headerRows(data?.response_headers), true)}</tbody></table>
        </div>
      </div>`;
  }

  function messageEntries(obj) {
    return obj && typeof obj === "object" && !Array.isArray(obj) ? Object.entries(obj) : [];
  }

  function matchesMessageFilter(m, needle) {
    if (!needle) return true;
    const fields = messageEntries(m?.fields);
    const context = messageEntries(m?.context);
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
    const hiddenCount = filtered.length - visible.length;

    const rows = visible
      .map((m) => {
        const level = m?.level || "info";
        const tone = messageTone(level);
        const rowTone = level === "error" ? "msg-row-err" : level === "warn" ? "msg-row-warn" : "";
        const text = String(m?.message ?? "");
        const fieldEntries = messageEntries(m?.fields);
        const contextEntries = messageEntries(m?.context);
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
        const locHtml = m?.location ? `<div class="msg-loc mono">${esc(m.location)}</div>` : "";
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

    const footer =
      hiddenCount > 0
        ? `<div class="empty">Showing first ${MAX_RENDERED_MESSAGES} of ${filtered.length} matching messages.</div>`
        : "";
    return rows + footer;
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
          ${
            truncated > 0
              ? `<span class="sep">·</span><span class="badge warn">${esc(truncated)} truncated</span>`
              : ""
          }
        </div>
        <input class="filter-input" data-action="filter-messages" type="search" placeholder="Filter messages, target, or fields…" value="${esc(state.messageFilter)}" aria-label="Filter messages" />
      </div>
      <div class="q-list" id="msg-list">${renderMessageRows(data)}</div>`;
  }

  function renderTimeline(data) {
    const total = Math.max(Number(data?.total_ms) || 0, 0.001);
    const sqlPct = Math.min(100, ((Number(data?.sql_ms) || 0) / total) * 100);
    const appPct = Math.max(0, 100 - sqlPct);
    const truncated = Number(data?.truncated_count) || 0;
    const baseRows = [
      ["Total Request", "total", 0, 100, Number(data?.total_ms) || 0],
      ["Rust / App (share)", "app", 0, appPct, Number(data?.app_ms) || 0],
      [
        `SQL (${Number(data?.query_count) || 0} queries)`,
        "sql",
        0,
        sqlPct,
        Number(data?.sql_ms) || 0,
      ],
    ];
    const spans = Array.isArray(data?.spans) ? data.spans : [];
    const spanRows = spans.map((s) => {
      const left = Math.min(100, Math.max(0, ((Number(s?.start_ms) || 0) / total) * 100));
      const width = Math.max(
        1.5,
        Math.min(100 - left, ((Number(s?.duration_ms) || 0) / total) * 100),
      );
      return [s?.label || "span", "span", left, width, Number(s?.duration_ms) || 0];
    });

    return `${
      truncated > 0
        ? `<div class="q-summary"><span class="badge warn">${esc(truncated)} truncated</span></div>`
        : ""
    }<div class="timeline">${[...baseRows, ...spanRows]
      .map(
        ([label, cls, left, width, ms]) => `
          <div class="tl-row">
            <div class="tl-label" title="${esc(label)}">${esc(label)}</div>
            <div class="tl-track"><div class="tl-fill ${cls}" data-left="${left.toFixed(1)}" data-width="${width.toFixed(1)}"></div></div>
            <div class="tl-val mono">${formatMs(ms)}</div>
          </div>`,
      )
      .join("")}</div>`;
  }

  function renderGeneric(data) {
    if (data && typeof data === "object" && !Array.isArray(data)) {
      const entries = Object.entries(data).map(([k, v]) => [
        k,
        esc(typeof v === "object" ? JSON.stringify(v, null, 2) : v),
      ]);
      return `<table class="kv-table"><tbody>${kvRows(entries, true)}</tbody></table>`;
    }
    return `<pre class="json-pre mono">${esc(JSON.stringify(data, null, 2))}</pre>`;
  }

  const RENDERERS = new Map([
    ["queries", renderQueries],
    ["route", renderRoute],
    ["request", renderRequest],
    ["messages", renderMessages],
    ["timeline", renderTimeline],
  ]);

  function themeCss(dark) {
    return dark
      ? `:host {
          color-scheme: dark;
          --lens-bg: #0f0f10; --lens-bg-bar: #161618; --lens-bg-float: #1c1c20; --lens-bg-muted: #1e1e21; --lens-bg-hover: #27272a;
          --lens-border: #2a2a2e; --lens-border-float: #3a3a42; --lens-fg: #f4f4f5; --lens-fg-muted: #a1a1aa; --lens-accent: #f97316;
          --lens-shadow-pill: 0 10px 28px rgba(0,0,0,0.55), 0 2px 8px rgba(0,0,0,0.38), inset 0 1px 0 rgba(255,255,255,0.07);
          --lens-shadow-bar: 0 -12px 32px rgba(0,0,0,0.5), 0 -2px 10px rgba(0,0,0,0.32);
          --lens-ok-bg: rgba(34,197,94,0.14); --lens-ok-fg: #4ade80;
          --lens-warn-bg: rgba(245,158,11,0.14); --lens-warn-fg: #fbbf24; --lens-warn-strong: #fbbf24; --lens-err-strong: #f87171;
          --lens-err-bg: rgba(239,68,68,0.14); --lens-err-fg: #f87171;
          --lens-info-bg: rgba(59,130,246,0.14); --lens-info-fg: #60a5fa;
          --lens-span-fg: #a78bfa;
        }`
      : `:host {
          color-scheme: light;
          --lens-bg: #ffffff; --lens-bg-bar: #f8f8f9; --lens-bg-float: #ffffff; --lens-bg-muted: #f4f4f5; --lens-bg-hover: #ececee;
          --lens-border: #e4e4e7; --lens-border-float: #d4d4d8; --lens-fg: #18181b; --lens-fg-muted: #71717a; --lens-accent: #ea580c;
          --lens-shadow-pill: 0 8px 24px rgba(0,0,0,0.12), 0 2px 6px rgba(0,0,0,0.08);
          --lens-shadow-bar: 0 -8px 24px rgba(0,0,0,0.1), 0 -2px 6px rgba(0,0,0,0.06);
          --lens-ok-bg: rgba(22,163,74,0.12); --lens-ok-fg: #15803d;
          --lens-warn-bg: rgba(217,119,6,0.12); --lens-warn-fg: #b45309; --lens-warn-strong: #92400e; --lens-err-strong: #991b1b;
          --lens-err-bg: rgba(220,38,38,0.12); --lens-err-fg: #b91c1c;
          --lens-info-bg: rgba(37,99,235,0.12); --lens-info-fg: #1d4ed8;
          --lens-span-fg: #7c3aed;
        }`;
  }

  const BASE_CSS = `
    :host { all: initial; direction: ltr; unicode-bidi: isolate; font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; color: var(--lens-fg); font-size: 12px; }
    * { box-sizing: border-box; }
    [hidden] { display: none !important; }
    @media print { :host { display: none !important; } }
    .mini-btn { appearance: none; display: inline-flex; align-items: center; gap: 6px; height: 32px; padding: 0 10px; border-radius: 999px; border: 1px solid var(--lens-border-float); background: var(--lens-bg-float); color: var(--lens-fg); font: inherit; font-weight: 500; cursor: pointer; box-shadow: var(--lens-shadow-pill); transition: background-color 150ms ease; }
    .mini-btn:hover { background: var(--lens-bg-hover); }
    .mini-sep { color: var(--lens-fg-muted); opacity: 0.5; }
    .shell { background: var(--lens-bg); border-top: 1px solid var(--lens-border-float); box-shadow: var(--lens-shadow-bar); }
    .resizer { height: 6px; cursor: ns-resize; background: transparent; touch-action: none; }
    .resizer:hover, .resizer:focus-visible { background: var(--lens-accent); opacity: 0.45; outline: none; }
    .bar { display: flex; align-items: center; justify-content: space-between; gap: 8px; height: 36px; padding: 0 10px; background: var(--lens-bg-bar); border-bottom: 1px solid transparent; }
    .shell.open .bar { border-bottom-color: var(--lens-border); }
    .bar-left { display: flex; align-items: center; gap: 6px; flex: 1; min-width: 0; }
    .bar-right { display: flex; align-items: center; gap: 6px; flex-shrink: 0; min-width: 0; }
    .brand { appearance: none; border: none; background: transparent; display: inline-flex; align-items: center; gap: 6px; font: inherit; font-weight: 600; color: var(--lens-fg); padding: 4px; border-radius: 6px; cursor: pointer; flex-shrink: 0; }
    .brand:hover { background: var(--lens-bg-hover); }
    .dot { width: 8px; height: 8px; border-radius: 999px; background: var(--lens-accent); display: inline-block; flex-shrink: 0; }
    .tabs { display: flex; align-items: center; gap: 2px; flex: 1; min-width: 0; overflow-x: auto; scrollbar-width: none; }
    .tabs::-webkit-scrollbar { display: none; }
    .tab { appearance: none; border: none; background: transparent; color: var(--lens-fg-muted); font: inherit; font-weight: 500; padding: 4px 8px; border-radius: 6px; cursor: pointer; display: inline-flex; align-items: center; gap: 5px; white-space: nowrap; flex-shrink: 0; }
    .tab:hover, .tab.active { background: var(--lens-bg-hover); color: var(--lens-fg); }
    .tab-count { font-size: 10px; padding: 0 5px; border-radius: 999px; background: var(--lens-bg-muted); color: var(--lens-fg-muted); font-variant-numeric: tabular-nums; }
    .tab-count.warn { background: var(--lens-warn-bg); color: var(--lens-warn-fg); }
    .tab-count.err { background: var(--lens-err-bg); color: var(--lens-err-fg); }
    .tab-count.info { background: var(--lens-info-bg); color: var(--lens-info-fg); }
    .pill { display: inline-flex; align-items: center; gap: 5px; padding: 2px 7px; border-radius: 6px; background: var(--lens-bg-muted); color: var(--lens-fg-muted); font-size: 11px; white-space: nowrap; }
    .pill strong { color: var(--lens-fg); font-weight: 600; }
    .select { background-color: var(--lens-bg-muted); color: var(--lens-fg); border: 1px solid var(--lens-border); border-radius: 6px; height: 24px; padding: 0 6px; font: inherit; font-size: 11px; line-height: 22px; max-width: min(320px, 34vw); cursor: pointer; }
    .select:hover { background-color: var(--lens-bg-hover); }
    .icon-btn { appearance: none; display: inline-flex; align-items: center; justify-content: center; height: 24px; border: 1px solid var(--lens-border); background: var(--lens-bg-muted); color: var(--lens-fg-muted); border-radius: 6px; padding: 0 8px; font: inherit; font-size: 11px; cursor: pointer; flex-shrink: 0; }
    .icon-btn:hover { background: var(--lens-bg-hover); color: var(--lens-fg); }
    .icon-btn.active { border-color: var(--lens-accent); color: var(--lens-accent); }
    .panel { overflow: auto; overscroll-behavior: contain; padding: 10px 12px; background: var(--lens-bg); max-height: calc(100dvh - 48px); }
    .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-variant-numeric: tabular-nums; }
    .empty { color: var(--lens-fg-muted); padding: 20px 8px; text-align: center; }
    .err-box { border: 1px solid var(--lens-err-fg); background: var(--lens-err-bg); color: var(--lens-err-fg); border-radius: 8px; padding: 10px 12px; }
    .q-summary { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; padding: 0 0 8px; margin-bottom: 8px; border-bottom: 1px solid var(--lens-border); color: var(--lens-fg-muted); }
    .q-summary-left { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
    .filter-input { height: 24px; width: min(220px, 100%); padding: 0 8px; border-radius: 6px; border: 1px solid var(--lens-border); background: var(--lens-bg-muted); color: var(--lens-fg); font: inherit; font-size: 11px; }
    .filter-input:focus-visible { outline: 2px solid var(--lens-accent); outline-offset: -1px; }
    .badge-btn { appearance: none; border: 1px solid transparent; border-radius: 5px; padding: 1px 6px; font: inherit; font-size: 11px; font-weight: 500; cursor: pointer; background: var(--lens-warn-bg); color: var(--lens-warn-fg); }
    .badge-btn.active { border-color: var(--lens-warn-fg); }
    .badge-btn.err { background: var(--lens-err-bg); color: var(--lens-err-fg); }
    .badge-btn.err.active { border-color: var(--lens-err-fg); }
    .sep { opacity: 0.5; }
    .q-list { display: flex; flex-direction: column; gap: 6px; }
    .q-row { border: 1px solid var(--lens-border); border-radius: 8px; padding: 8px 10px; background: var(--lens-bg-bar); }
    .q-group { --grp-fg: var(--lens-err-fg); --grp-bg: var(--lens-err-bg); --grp-strong: var(--lens-err-strong); --ease: cubic-bezier(0.2, 0.8, 0.2, 1); border: 1px solid var(--lens-border); border-radius: 8px; background: var(--lens-bg-bar); overflow: clip; transition: border-color 0.15s, background 0.15s; }
    .q-group.dup { --grp-fg: var(--lens-warn-fg); --grp-bg: var(--lens-warn-bg); --grp-strong: var(--lens-warn-strong); }
    .q-group:hover, .q-group.open { border-color: color-mix(in srgb, var(--grp-fg) 55%, var(--lens-border)); }
    .q-group-head { appearance: none; display: flex; align-items: center; gap: 12px; width: 100%; padding: 8px 12px 8px 8px; border: 0; background: none; color: inherit; font: inherit; text-align: left; cursor: pointer; }
    /* top matches .panel's 10px padding so rows never show above the pinned header */
    .q-group.open .q-group-head { position: sticky; top: -10px; z-index: 1; background: var(--lens-bg-bar); border-bottom: 1px solid transparent; }
    .q-group-head:focus-visible { outline: 2px solid var(--grp-fg); outline-offset: -2px; }
    .q-tile { flex: none; display: flex; flex-direction: column; align-items: center; justify-content: center; min-width: 44px; height: 40px; padding: 0 6px; border-radius: 8px; background: var(--grp-bg); color: var(--grp-strong); line-height: 1.1; }
    .q-tile b { font: 700 14px ui-monospace, SFMono-Regular, Menlo, monospace; }
    .q-tile i { font-style: normal; font-size: 10px; font-weight: 700; letter-spacing: 0.06em; text-transform: uppercase; }
    .q-group-main { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
    .q-group-sub { font-size: 11px; color: var(--lens-fg-muted); overflow-wrap: anywhere; }
    .q-spark { flex: none; }
    .q-spark rect, .q-bar rect { fill: var(--grp-strong); }
    .q-spark rect { opacity: 0.7; }
    .q-total { flex: none; display: flex; flex-direction: column; align-items: flex-end; min-width: 56px; line-height: 1.2; }
    .q-total b { font: 600 12px ui-monospace, SFMono-Regular, Menlo, monospace; color: var(--lens-fg); }
    .q-total i { font-style: normal; font-size: 10px; color: var(--lens-fg-muted); }
    .q-chevron { flex: none; width: 16px; text-align: center; color: var(--lens-fg-muted); font-size: 16px; line-height: 1; transition: transform 0.25s var(--ease), color 0.15s; }
    .q-group-head:hover .q-chevron { color: var(--grp-strong); }
    .q-group.open .q-chevron { transform: rotate(90deg); color: var(--grp-strong); }
    .q-runs { display: grid; grid-template-rows: 0fr; visibility: hidden; transition: grid-template-rows 0.3s cubic-bezier(0.4, 0, 0.2, 1), visibility 0s 0.3s; }
    .q-group.open .q-runs { grid-template-rows: 1fr; visibility: visible; transition: grid-template-rows 0.25s var(--ease), visibility 0s; }
    .q-runs-clip { overflow: hidden; min-height: 0; }
    .q-runs-panel { padding: 2px 12px 6px 64px; border-top: 1px solid var(--lens-border); }
    .q-run { display: flex; align-items: center; gap: 12px; padding: 6px 0; opacity: 0; transform: translateY(-4px); transition: opacity 0.2s var(--ease), transform 0.2s var(--ease); }
    .q-group.open .q-run { opacity: 1; transform: none; }
    .q-group.open .q-run:nth-child(2) { transition-delay: 0.03s; }
    .q-group.open .q-run:nth-child(3) { transition-delay: 0.06s; }
    .q-group.open .q-run:nth-child(4) { transition-delay: 0.09s; }
    .q-group.open .q-run:nth-child(n + 5) { transition-delay: 0.12s; }
    .q-run + .q-run { border-top: 1px solid color-mix(in srgb, var(--lens-border) 60%, transparent); }
    .q-run .q-idx { min-width: 18px; text-align: right; }
    .q-run-main { flex: 1; display: flex; flex-wrap: wrap; align-items: center; gap: 4px 10px; min-width: 0; }
    .q-run .bindings { margin: 0; padding: 0; }
    .q-run .q-loc { margin: 0; padding: 0; }
    .q-run .badge.warn { color: var(--lens-warn-strong); }
    .q-bar { flex: none; width: 90px; height: 4px; border-radius: 2px; background: color-mix(in srgb, var(--grp-fg) 12%, transparent); }
    .q-bar rect { transform-box: fill-box; transform-origin: left; transform: scaleX(0); transition: transform 0.4s var(--ease) 0.08s; }
    .q-group.open .q-bar rect { transform: scaleX(1); }
    .q-run-ms { flex: none; min-width: 48px; text-align: right; font-size: 11px; color: var(--lens-fg-muted); }
    .q-runs-foot { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 6px 0 2px; border-top: 1px solid color-mix(in srgb, var(--lens-border) 60%, transparent); }
    .q-run-note { font-size: 11px; color: var(--lens-fg-muted); }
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
    @media (prefers-reduced-motion: reduce) { .q-group, .q-group * { transition: none !important; } }
    .q-top { display: flex; flex-wrap: wrap; align-items: flex-start; justify-content: space-between; gap: 8px; }
    .q-idx { color: var(--lens-fg-muted); font-size: 11px; min-width: 18px; }
    .q-sql { flex: 1; min-width: 180px; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 12px; color: var(--lens-fg); white-space: pre-wrap; word-break: break-word; }
    .q-meta { display: flex; flex-wrap: wrap; align-items: center; gap: 5px; flex-shrink: 0; }
    .q-loc { margin-top: 4px; padding-left: 26px; font-size: 11px; color: var(--lens-fg-muted); overflow-wrap: anywhere; }
    .bindings { margin-top: 5px; padding-left: 26px; display: flex; flex-wrap: wrap; gap: 4px; }
    .binding { font-size: 11px; padding: 1px 6px; border-radius: 4px; background: var(--lens-bg-muted); color: var(--lens-fg-muted); font-family: ui-monospace, SFMono-Regular, Menlo, monospace; overflow-wrap: anywhere; }
    .badge { display: inline-flex; align-items: center; padding: 1px 6px; border-radius: 5px; font-size: 11px; font-weight: 500; background: var(--lens-bg-muted); color: var(--lens-fg-muted); }
    .badge.ok { background: var(--lens-ok-bg); color: var(--lens-ok-fg); }
    .badge.warn { background: var(--lens-warn-bg); color: var(--lens-warn-fg); }
    .badge.err { background: var(--lens-err-bg); color: var(--lens-err-fg); }
    .badge.info { background: var(--lens-info-bg); color: var(--lens-info-fg); }
    .copy-btn { appearance: none; border: 1px solid var(--lens-border); background: transparent; color: var(--lens-fg-muted); border-radius: 5px; padding: 1px 6px; font: inherit; font-size: 11px; cursor: pointer; }
    .copy-btn:hover { background: var(--lens-bg-hover); color: var(--lens-fg); }
    .kv-table { width: 100%; border-collapse: collapse; table-layout: fixed; }
    .kv-table th, .kv-table td { text-align: left; padding: 6px 8px; border-bottom: 1px solid var(--lens-border); vertical-align: top; overflow-wrap: anywhere; }
    .kv-table th { width: 30%; max-width: 220px; color: var(--lens-fg-muted); font-weight: 500; }
    .split { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 16px; }
    .section-title { font-weight: 600; margin-bottom: 6px; color: var(--lens-fg); }
    .timeline { display: flex; flex-direction: column; gap: 10px; max-width: 760px; padding: 4px 0; }
    .tl-row { display: grid; grid-template-columns: minmax(110px, 180px) 1fr 72px; align-items: center; gap: 10px; }
    .tl-label { color: var(--lens-fg-muted); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    .tl-track { height: 10px; background: var(--lens-bg-muted); border-radius: 999px; overflow: hidden; }
    .tl-fill { height: 100%; border-radius: 999px; }
    .tl-fill.total { background: var(--lens-info-fg); }
    .tl-fill.app { background: var(--lens-ok-fg); }
    .tl-fill.sql { background: var(--lens-accent); }
    .tl-fill.span { background: var(--lens-span-fg); }
    .tl-val { text-align: right; color: var(--lens-fg); }
    .msg-text { flex: 1; color: var(--lens-fg); overflow-wrap: anywhere; }
    .msg-empty-text { min-width: 0; }
    .msg-row-err { border-color: var(--lens-err-fg); }
    .msg-row-warn { border-color: var(--lens-warn-fg); }
    .msg-fields { margin-top: 5px; display: flex; flex-wrap: wrap; gap: 4px; }
    .msg-field { font-size: 11px; padding: 1px 6px; border-radius: 4px; background: var(--lens-bg-muted); color: var(--lens-fg); font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; overflow-wrap: anywhere; }
    .msg-field-key { color: var(--lens-fg-muted); }
    .msg-ctx { background: var(--lens-info-bg); color: var(--lens-info-fg); }
    .msg-ctx .msg-field-key { color: var(--lens-info-fg); opacity: 0.78; }
    .msg-loc { margin-top: 4px; font-size: 11px; color: var(--lens-fg-muted); overflow-wrap: anywhere; }
    .json-pre { margin: 0; white-space: pre-wrap; word-break: break-word; color: var(--lens-fg); }
    @media (max-width: 960px) { .pill { display: none; } }
    @media (max-width: 720px) { .split { grid-template-columns: 1fr; } .select { max-width: 150px; } }
    @media (max-width: 520px) { .brand-label { display: none; } .select { max-width: 110px; } }
  `;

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
    if (scriptNonce) {
      themeStyleEl.setAttribute("nonce", scriptNonce);
      baseStyleEl.setAttribute("nonce", scriptNonce);
    }
    baseStyleEl.textContent = BASE_CSS;
    shadow.append(themeStyleEl, baseStyleEl);
  }

  const wrapper = document.createElement("div");
  wrapper.innerHTML = `
    <button type="button" class="mini-btn" id="restore-btn" title="Restore Lens (Alt+Shift+L)" aria-label="Restore Lens" hidden></button>
    <div class="shell" id="shell" hidden>
      <div class="resizer" id="resizer" role="separator" aria-orientation="horizontal" aria-label="Resize Lens panel" tabindex="0" hidden></div>
      <div class="bar">
        <div class="bar-left">
          <button type="button" class="brand" data-action="toggle-open" title="Toggle Lens (Alt+Shift+L)"><span class="dot"></span><span class="brand-label">Lens</span></button>
          <div class="tabs" id="tabs" role="tablist" aria-label="Lens collectors"></div>
        </div>
        <div class="bar-right">
          <div class="bar-right" id="pills"></div>
          <select class="select mono" id="req-select" aria-label="Select captured request" hidden></select>
          <button type="button" class="icon-btn" id="pin-btn" data-action="toggle-pin" title="Pin selected request (pause auto-follow)" aria-label="Pin selected request" aria-pressed="false" hidden>Pin</button>
          <button type="button" class="icon-btn" data-action="clear" title="Clear request history">Clear</button>
          <button type="button" class="icon-btn" id="toggle-btn" data-action="toggle-open" aria-label="Expand Lens" aria-expanded="false">▲</button>
          <button type="button" class="icon-btn" data-action="minimize" title="Minimize to bottom-left corner" aria-label="Minimize Lens">↙</button>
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
    tabs: shadow.getElementById("tabs"),
    pills: shadow.getElementById("pills"),
    select: shadow.getElementById("req-select"),
    pinBtn: shadow.getElementById("pin-btn"),
    toggleBtn: shadow.getElementById("toggle-btn"),
    panel: shadow.getElementById("panel"),
  };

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
    el.panel.querySelectorAll(".tl-fill[data-width]").forEach((bar) => {
      bar.style.marginLeft = `${bar.getAttribute("data-left") || "0"}%`;
      bar.style.width = `${bar.getAttribute("data-width") || "0"}%`;
    });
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
      el.restore.innerHTML = `<span class="dot"></span><span>Lens</span>${meta}`;
      return;
    }

    const collectors = summary?.collectors || [];
    const activeMeta = resolveTab(collectors);

    el.shell.classList.toggle("open", state.open);
    el.resizer.hidden = !state.open;
    el.panel.hidden = !state.open;
    el.panel.style.height = `${state.height}px`;
    el.toggleBtn.textContent = state.open ? "▼" : "▲";
    const toggleLabel = state.open ? "Collapse Lens" : "Expand Lens";
    el.toggleBtn.title = `${toggleLabel} (Alt+Shift+L)`;
    el.toggleBtn.setAttribute("aria-label", toggleLabel);
    el.toggleBtn.setAttribute("aria-expanded", String(state.open));

    const tabsHtml = collectors
      .map((c) => {
        const isCurrent = state.tab === c.id;
        const isSelected = state.open && isCurrent;
        const badgeCount = typeof c.badge === "number" ? c.badge : c.badge?.count;
        const tone = typeof c.badge === "object" && c.badge ? badgeToneClass(c.badge.tone) : "";
        const badge =
          typeof badgeCount === "number"
            ? `<span class="tab-count ${tone}">${esc(badgeCount)}</span>`
            : "";
        return `<button type="button" id="tab-${esc(c.id)}" class="tab ${isSelected ? "active" : ""}" role="tab" aria-selected="${isSelected}" aria-controls="panel" tabindex="${isCurrent ? "0" : "-1"}" data-tab="${esc(c.id)}">${esc(c.label)}${badge}</button>`;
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

    if (activeMeta) {
      el.panel.setAttribute("aria-labelledby", `tab-${activeMeta.id}`);
    } else {
      el.panel.removeAttribute("aria-labelledby");
    }

    let pillsHtml = state.listError
      ? `<span class="badge err">${esc(state.listError)}</span>`
      : '<span class="pill">Waiting for requests…</span>';

    if (summary) {
      pillsHtml = `
        ${summary.inertia_component ? `<span class="pill">Inertia <strong>${esc(summary.inertia_component)}</strong></span>` : ""}
        <span class="pill mono"><strong>${esc(summary.query_count)}</strong> SQL · ${formatMs(summary.total_query_ms)}</span>
        <span class="pill mono"><strong>${formatMs(summary.duration_ms)}</strong></span>
      `;
    }

    if (pillsHtml !== state.lastPillsHtml) {
      el.pills.innerHTML = pillsHtml;
      state.lastPillsHtml = pillsHtml;
    }

    el.select.hidden = !summary;
    el.pinBtn.hidden = !summary;
    el.pinBtn.classList.toggle("active", state.pinned);
    el.pinBtn.setAttribute("aria-pressed", String(state.pinned));
    el.pinBtn.textContent = state.pinned ? "Pinned" : "Pin";

    if (summary) {
      const selectHtml = state.summaries
        .map((r) => {
          const ts = formatTime(r.timestamp_ms);
          const label = `${ts ? `[${ts}] ` : ""}${r.method} ${r.path}${r.query_string ? `?${r.query_string}` : ""} · ${r.status} · ${formatMs(r.duration_ms)} · ${r.query_count}q`;
          return `<option value="${esc(r.id)}" ${r.id === summary.id ? "selected" : ""}>${esc(label)}</option>`;
        })
        .join("");
      if (selectHtml !== state.lastSelectHtml && shadow.activeElement !== el.select) {
        el.select.innerHTML = selectHtml;
        state.lastSelectHtml = selectHtml;
      }
      if (el.select.value !== summary.id) {
        el.select.value = summary.id;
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
        applyTimelineWidths();
      } catch (err) {
        console.error(`[laravel-rust-lens] Renderer "${active.id}" failed:`, err);
        el.panel.innerHTML = `<div class="err-box">Renderer <strong>${esc(active.id)}</strong> failed: ${esc(err?.message || err)}</div>`;
      }
    }

    state.lastPanelKey = panelKey;
    state.lastPanelDetailId = detail.id;
    el.panel.scrollTop = prevScroll;
  }

  function toggleOpen(force) {
    state.open = typeof force === "boolean" ? force : !state.open;
    storage.set(STORAGE.open, String(state.open));
    render();
  }

  function toggleMinimized(force) {
    state.minimized = typeof force === "boolean" ? force : !state.minimized;
    storage.set(STORAGE.minimized, String(state.minimized));
    render();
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

  async function loadDetail(id) {
    if (state.inFlightDetails.has(id)) return;
    state.inFlightDetails.add(id);
    const seq = state.clearSeq;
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
        state.details.set(profile.id, profile);
      }
    } catch {
      if (seq === state.clearSeq) {
        state.details.set(id, { __error: "Network error while loading request details." });
      }
    } finally {
      state.inFlightDetails.delete(id);
      if (seq === state.clearSeq && state.open && selectedSummary()?.id === id) {
        const summary = selectedSummary();
        const activeMeta = resolveTab(summary?.collectors || []);
        renderPanel(summary, activeMeta, true);
      }
    }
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
            ? "Lens endpoint denied (403 — check Host / APP_URL or authorize())."
            : `Lens endpoint error (HTTP ${res.status}).`;
        return;
      }
      state.listError = null;
      const data = await res.json();
      if (seq !== state.clearSeq) return;
      const incoming = Array.isArray(data.requests) ? data.requests : [];
      if (latestId && incoming.length) {
        const seen = new Set(incoming.map((r) => r.id));
        state.summaries = [...incoming, ...state.summaries.filter((r) => !seen.has(r.id))].slice(
          0,
          MAX_CLIENT_SUMMARIES,
        );
      } else if (!latestId) {
        state.summaries = incoming;
      }

      const validIds = new Set(state.summaries.map((r) => r.id));
      for (const cachedId of state.details.keys()) {
        if (!validIds.has(cachedId)) state.details.delete(cachedId);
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

  function handleShortcut(e) {
    if (e.repeat || !e.altKey || !e.shiftKey || e.code !== "KeyL") return;
    const active = document.activeElement;
    const tag = active?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || active?.isContentEditable) return;
    e.preventDefault();
    if (state.minimized) toggleMinimized(false);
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

  el.restore.addEventListener("click", () => toggleMinimized(false));

  shadow.addEventListener("click", async (e) => {
    const target = e.target.closest("[data-action], [data-tab], [data-copy-idx]");
    if (!target) return;

    const action = target.getAttribute("data-action");
    if (action === "toggle-open") return toggleOpen();
    if (action === "minimize") return toggleMinimized(true);
    if (action === "toggle-pin") {
      state.pinned = !state.pinned;
      render();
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
    if (action === "toggle-dups" || action === "toggle-n1") {
      const key = action === "toggle-dups" ? "duplicatesOnly" : "nPlusOneOnly";
      state[key] = !state[key];
      target.classList.toggle("active", state[key]);
      target.setAttribute("aria-pressed", String(state[key]));
      const list = el.panel.querySelector("#q-list");
      const detail = selectedDetail();
      const queries = detail?.collectors?.find((c) => c.id === "queries");
      if (list && queries) {
        list.innerHTML = renderQueryRows(queries.data);
      }
      return;
    }
    if (action === "clear") {
      state.clearSeq += 1;
      try {
        const res = await origFetch(`${endpoint}/requests`, {
          method: "DELETE",
          headers: { "X-Lens": "1" },
        });
        if (!res.ok) return;
        state.summaries = [];
        state.details.clear();
        state.inFlightDetails.clear();
        state.selectedId = null;
        state.pinned = false;
        state.listError = null;
        state.lastTabsHtml = "";
        state.lastPillsHtml = "";
        state.lastSelectHtml = "";
        state.lastPanelKey = "";
        render();
      } catch (err) {
        console.error("[laravel-rust-lens] Failed to clear requests:", err);
      }
      return;
    }

    const tab = target.getAttribute("data-tab");
    if (tab) {
      if (state.open && state.tab === tab) {
        toggleOpen(false);
      } else {
        state.tab = tab;
        storage.set(STORAGE.tab, state.tab);
        toggleOpen(true);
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
          target.textContent = "Copied";
        } catch {
          target.textContent = "Failed";
        }
        setTimeout(() => {
          target.textContent = "Copy";
        }, 1200);
      }
    }
  });

  shadow.addEventListener("change", (e) => {
    if (e.target.id === "req-select") {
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
      const list = el.panel.querySelector("#q-list");
      const detail = selectedDetail();
      const queries = detail?.collectors?.find((c) => c.id === "queries");
      if (list && queries) {
        list.innerHTML = renderQueryRows(queries.data);
      }
    } else if (action === "filter-messages") {
      state.messageFilter = e.target.value;
      const list = el.panel.querySelector("#msg-list");
      const detail = selectedDetail();
      const messages = detail?.collectors?.find((c) => c.id === "messages");
      if (list && messages) {
        list.innerHTML = renderMessageRows(messages.data);
      }
    }
  });

  el.tabs.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowRight" && e.key !== "ArrowLeft") return;
    const tabs = Array.from(el.tabs.querySelectorAll('[role="tab"]'));
    const idx = tabs.indexOf(shadow.activeElement);
    if (idx === -1 || !tabs.length) return;
    e.preventDefault();
    const next = tabs[(idx + (e.key === "ArrowRight" ? 1 : -1) + tabs.length) % tabs.length];
    next.focus();
    next.click();
  });

  el.resizer.addEventListener("pointerdown", (e) => {
    e.preventDefault();
    el.resizer.setPointerCapture(e.pointerId);
    const startY = e.clientY;
    const startH = state.height;
    const onMove = (ev) => {
      state.height = clampHeight(startH + (startY - ev.clientY));
      el.panel.style.height = `${state.height}px`;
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
    state.height = clampHeight(state.height + (e.key === "ArrowUp" ? 24 : -24));
    el.panel.style.height = `${state.height}px`;
    storage.set(STORAGE.height, String(Math.round(state.height)));
  });

  window.addEventListener("keydown", handleShortcut);
  window.addEventListener("resize", () => {
    state.height = clampHeight(state.height);
    if (state.open) el.panel.style.height = `${state.height}px`;
  });

  window.fetch = async (...args) => {
    const response = await origFetch(...args);
    const reqUrl = typeof args[0] === "string" ? args[0] : args[0]?.url || "";
    if (isSameOriginUrl(reqUrl)) {
      const id = response.headers.get("x-lens-id");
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
          const id = this.getResponseHeader("x-lens-id");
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

  window.__LARAVEL_RUST_LENS_INIT__ = true;
  window.LaravelRustLens = {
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
    new CustomEvent("laravel-rust-lens:ready", { detail: window.LaravelRustLens }),
  );

  render();
  refresh();
})();
