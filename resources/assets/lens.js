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
  const MAX_RENDERED_TIMELINE_EVENTS = 500;
  const MAX_CLIENT_SUMMARIES = 200;
  const SLOW_QUERY_MS = 50;
  const N_PLUS_ONE_THRESHOLD = 3;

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
    ensureQueryIdx: null,
    timelineFilter: "all",
    timelineSort: "order",
    timelineExpandedKey: null,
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
  const copyTimers = new WeakMap();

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
    if (typeof ms !== "number" || !Number.isFinite(ms) || ms <= 0) return "0ms";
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
    let limit = MAX_RENDERED_QUERIES;
    if (typeof state.ensureQueryIdx === "number") {
      const pos = units.findIndex((u) =>
        (Array.isArray(u) ? u : [u]).some((item) => item.idx === state.ensureQueryIdx),
      );
      if (pos >= limit) limit = pos + 1;
    }
    const visible = units.slice(0, limit);
    const hiddenCount = units.length - visible.length;

    const bindingsHtml = (q) => renderBindingsHtml(q.bindings);
    const copyBtn = (idx) =>
      `<button type="button" class="copy-btn" data-copy-idx="${idx}" title="Copy SQL" aria-live="polite">Copy</button>`;

    const renderRow = ({ q, idx, dup }) => `
          <div class="q-row${dup ? " q-dup" : ""}" data-q-idx="${idx}" tabindex="-1">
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
              <div class="q-run" data-q-idx="${run.idx}" tabindex="-1">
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
      const open = state.expandedGroups.has(id) || runs.some((r) => r.idx === state.ensureQueryIdx);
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
        ? `<div class="empty">Showing first ${visible.length} of ${units.length} results.</div>`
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

  function clampPct(value) {
    if (!Number.isFinite(value)) return 0;
    return Math.max(0, Math.min(100, value));
  }

  function timelineOpTone(op) {
    const upper = String(op || "").toUpperCase();
    if (upper === "INSERT") return "insert";
    if (upper === "UPDATE") return "update";
    if (upper === "DELETE") return "delete";
    if (upper === "TX") return "tx";
    return "select";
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

  function resolveTimelineMessage(ev, detail) {
    const items = getMessageItems(detail);
    const item =
      Number.isInteger(ev?.message_index) && ev.message_index >= 0
        ? items[ev.message_index] || null
        : null;
    return String(item?.message ?? ev?.label ?? "");
  }

  function resolveTimelineSpanLabel(ev, detail) {
    const tlCol = detail?.collectors?.find((c) => c.id === "timeline");
    const spans = Array.isArray(tlCol?.data?.spans) ? tlCol.data.spans : [];
    const span =
      Number.isInteger(ev?.span_index) && ev.span_index >= 0 ? spans[ev.span_index] || null : null;
    return String(span?.label ?? ev?.label ?? "");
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

    const slowOrders = new Set();
    let slowestQuery = null;
    for (const ev of queryEvents) {
      const dur = Number(ev.duration_ms) || 0;
      if (!slowestQuery || dur > (Number(slowestQuery.duration_ms) || 0)) {
        slowestQuery = ev;
      }
      const isAbsoluteSlow = dur >= SLOW_QUERY_MS;
      const isDominant =
        queryEvents.length >= 2 && rawTotal >= 1 && dur >= 1 && dur >= rawTotal * 0.35;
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

    if (mapped.length <= 120) return mapped;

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
            <code class="q-sql" tabindex="0">${esc(resolved.sql)}</code>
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
          ${resolved.location ? `<div class="tl-detail-loc mono">${esc(resolved.location)}</div>` : ""}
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
      queryOrderByOrder,
      slowOrders,
    } = ctx;

    const validFilters = new Set(["all"]);
    if (queryEvents.length) validFilters.add("query");
    if (spanEvents.length) validFilters.add("span");
    if (msgEvents.length) validFilters.add("message");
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
    const hiddenEventCount = orderedEvents.length - renderedEvents.length;

    const truncSpans = Number(data?.truncated_count) || 0;
    const truncQueries = Number(data?.truncated_queries) || 0;
    const truncMsgs = Number(data?.truncated_messages) || 0;
    const truncTotal = truncSpans + truncQueries + truncMsgs;

    const sqlMeta =
      sqlSumMs > sqlWallMs + 0.05
        ? `${formatMs(sqlWallMs)} wall · ${formatMs(sqlSumMs)} sum (${sqlSharePct.toFixed(0)}%)`
        : `${formatMs(sqlSumMs)} (${sqlSharePct.toFixed(0)}%)`;

    const filterBtns = [
      ["all", `All (${allEvents.length})`],
      queryEvents.length ? ["query", `Queries (${queryEvents.length})`] : null,
      spanEvents.length ? ["span", `Spans (${spanEvents.length})`] : null,
      msgEvents.length ? ["message", `Msgs (${msgEvents.length})`] : null,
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

    const reqSpanSegsHtml = coalesceOverviewSegments(spanEvents, axisTotal, () => "span", "spans")
      .map(
        (seg) =>
          `<span class="tl-seg span" data-left="${seg.left.toFixed(2)}" data-width="${Math.max(0.6, seg.right - seg.left).toFixed(2)}" title="${esc(seg.title)}"></span>`,
      )
      .join("");

    const reqQuerySegsHtml = coalesceOverviewSegments(
      queryEvents,
      axisTotal,
      (q) => timelineOpTone(q.op),
      "queries",
    )
      .map(
        (seg) =>
          `<span class="tl-seg ${seg.tone}" data-left="${seg.left.toFixed(2)}" data-width="${Math.max(0.6, seg.right - seg.left).toFixed(2)}" title="${esc(seg.title)}"></span>`,
      )
      .join("");

    const reqMsgTicksHtml = msgEvents
      .slice(0, 120)
      .map((m) => {
        const left = clampPct(((Number(m.start_ms) || 0) / axisTotal) * 100);
        const tone = messageTone(m.level || "info") || "muted";
        return `<span class="tl-seg-tick ${tone}" data-left="${left.toFixed(2)}" title="${esc(m.level || "info")}: ${esc(truncateStr(m.label, 120))} (+${formatMs(Number(m.start_ms) || 0)})"></span>`;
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
              ${reqSpanSegsHtml}${reqQuerySegsHtml}${reqMsgTicksHtml}
            </div>
          </div>
          <div class="tl-timing mono">
            <span class="tl-start">0ms</span>
            <span class="tl-dur">${formatMs(rawTotal)}</span>
          </div>
        </div>
      </div>`;

    const rowsHtml = renderedEvents
      .map((ev) => {
        const startMs = Number(ev.start_ms) || 0;
        const durMs = Number(ev.duration_ms) || 0;
        const rawLeft = hasPositiveScale ? clampPct((startMs / axisTotal) * 100) : 0;
        const left = ev.kind === "message" ? rawLeft : Math.min(rawLeft, 99.2);
        const width =
          ev.kind === "message"
            ? 0
            : Math.min(
                100 - left,
                Math.max(0.5, hasPositiveScale ? (durMs / axisTotal) * 100 : 0.5),
              );
        const key = `${detail?.id || "req"}:${ev.order}`;
        const expanded = state.timelineExpandedKey === key;
        const depth =
          state.timelineSort === "order"
            ? Math.max(0, Math.min(4, Math.floor(Number(ev.depth) || 0)))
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

          const barRightEdge = left + width;
          let inlineVal = "";
          if (barRightEdge <= 72) {
            inlineVal = `<span class="tl-inline-val mono after" data-left="${barRightEdge.toFixed(2)}">${formatMs(durMs)}</span>`;
          } else if (left >= 28) {
            inlineVal = `<span class="tl-inline-val mono before" data-left="${left.toFixed(2)}">${formatMs(durMs)}</span>`;
          }
          barHtml = `
            <span class="tl-bar ${tone}${ev.duplicate ? " dup" : ""}${isSlow ? " slow" : ""}" data-left="${left.toFixed(2)}" data-width="${width.toFixed(2)}"></span>
            ${inlineVal}`;
        } else if (ev.kind === "span") {
          labelText = timelineShortLabel(ev);
          kindTag = '<span class="tl-kind span">SPAN</span>';
          const barRightEdge = left + width;
          let inlineVal = "";
          if (barRightEdge <= 72) {
            inlineVal = `<span class="tl-inline-val mono after" data-left="${barRightEdge.toFixed(2)}">${formatMs(durMs)}</span>`;
          } else if (left >= 28) {
            inlineVal = `<span class="tl-inline-val mono before" data-left="${left.toFixed(2)}">${formatMs(durMs)}</span>`;
          }
          barHtml = `
            <span class="tl-bar span" data-left="${left.toFixed(2)}" data-width="${width.toFixed(2)}"></span>
            ${inlineVal}`;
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
        const rowTitle = `#${ev.order} ${tooltipLabel} · Start +${formatMs(startMs)}${ev.kind === "message" ? "" : ` · Duration ${formatMs(durMs)}`}`;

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
                <span class="tl-dur">${ev.kind === "message" ? "event" : formatMs(durMs)}</span>
              </span>
            </button>
            ${detailHtml}
          </div>`;
      })
      .join("");

    const capFooter =
      hiddenEventCount > 0
        ? `<div class="tl-hint">Showing first ${renderedEvents.length} of ${orderedEvents.length} timeline events.</div>`
        : "";

    const emptyNotice = !allEvents.length
      ? '<div class="tl-hint">No SQL queries, messages, or spans recorded for this request. Wrap code with <code>laravel_rust_lens::measure("label", async { ... })</code> to trace custom spans.</div>'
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
          ${
            truncTotal > 0
              ? `<span class="sep" aria-hidden="true">·</span><span class="badge warn">${esc(truncTotal)} truncated</span>`
              : ""
          }
        </div>
        ${
          allEvents.length > 0
            ? `<div class="tl-controls">
                ${validFilters.size > 2 ? `<div class="seg-group" role="group" aria-label="Filter timeline">${filterBtns}</div>` : ""}
                ${allEvents.length > 1 ? `<div class="seg-group" role="group" aria-label="Sort timeline">${sortBtns}</div>` : ""}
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
          --lens-border: #2a2a2e; --lens-border-float: #3a3a42; --lens-fg: #f4f4f5; --lens-fg-muted: #a1a1aa; --lens-accent: #f97316; --lens-accent-fg: #fb923c;
          --lens-shadow-pill: 0 10px 28px rgba(0,0,0,0.55), 0 2px 8px rgba(0,0,0,0.38), inset 0 1px 0 rgba(255,255,255,0.07);
          --lens-shadow-bar: 0 -12px 32px rgba(0,0,0,0.5), 0 -2px 10px rgba(0,0,0,0.32);
          --lens-ok-bg: rgba(34,197,94,0.14); --lens-ok-fg: #4ade80;
          --lens-warn-bg: rgba(245,158,11,0.14); --lens-warn-fg: #fbbf24; --lens-warn-strong: #fbbf24; --lens-err-strong: #f87171;
          --lens-err-bg: rgba(239,68,68,0.14); --lens-err-fg: #f87171;
          --lens-info-bg: rgba(59,130,246,0.14); --lens-info-fg: #60a5fa;
          --lens-span-bg: rgba(167,139,250,0.16); --lens-span-fg: #c4b5fd;
          --lens-accent-bg: rgba(249,115,22,0.16);
          --lens-grid-line: rgba(255,255,255,0.06);
        }`
      : `:host {
          color-scheme: light;
          --lens-bg: #ffffff; --lens-bg-bar: #f8f8f9; --lens-bg-float: #ffffff; --lens-bg-muted: #f4f4f5; --lens-bg-hover: #ececee;
          --lens-border: #e4e4e7; --lens-border-float: #d4d4d8; --lens-fg: #18181b; --lens-fg-muted: #52525b; --lens-accent: #ea580c; --lens-accent-fg: #9a3412;
          --lens-shadow-pill: 0 8px 24px rgba(0,0,0,0.12), 0 2px 6px rgba(0,0,0,0.08);
          --lens-shadow-bar: 0 -8px 24px rgba(0,0,0,0.1), 0 -2px 6px rgba(0,0,0,0.06);
          --lens-ok-bg: rgba(22,163,74,0.12); --lens-ok-fg: #166534;
          --lens-warn-bg: rgba(217,119,6,0.12); --lens-warn-fg: #92400e; --lens-warn-strong: #92400e; --lens-err-strong: #991b1b;
          --lens-err-bg: rgba(220,38,38,0.12); --lens-err-fg: #b91c1c;
          --lens-info-bg: rgba(37,99,235,0.12); --lens-info-fg: #1d4ed8;
          --lens-span-bg: rgba(124,58,237,0.12); --lens-span-fg: #6d28d9;
          --lens-accent-bg: rgba(234,88,12,0.12);
          --lens-grid-line: rgba(24,24,27,0.07);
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
    .tab:focus-visible, .icon-btn:focus-visible, .badge-btn:focus-visible, .copy-btn:focus-visible, .seg-btn:focus-visible, .tl-detail .q-sql:focus-visible { outline: 2px solid var(--lens-accent); outline-offset: -1px; }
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
    .icon-btn.active { border-color: var(--lens-accent); color: var(--lens-accent-fg); }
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
    .q-row { border: 1px solid var(--lens-border); border-radius: 8px; padding: 8px 10px; background: var(--lens-bg-bar); transition: border-color 200ms ease, box-shadow 200ms ease; }
    .q-row.q-dup { border-color: var(--lens-warn-fg); }
    .q-run.q-highlight { box-shadow: 0 0 0 2px var(--lens-accent-bg); }
    .q-row.q-highlight { border-color: var(--lens-accent); box-shadow: 0 0 0 2px var(--lens-accent-bg); }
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
    .q-run { border-radius: 6px; transition: box-shadow 200ms ease; display: flex; align-items: center; gap: 12px; padding: 6px 0; opacity: 0; transform: translateY(-4px); transition: opacity 0.2s var(--ease), transform 0.2s var(--ease); }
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
    .tl-header { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; padding: 0 0 8px; margin-bottom: 8px; border-bottom: 1px solid var(--lens-border); color: var(--lens-fg-muted); }
    .tl-stats { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
    .tl-stat { display: inline-flex; align-items: center; gap: 4px; }
    .tl-stat strong { color: var(--lens-fg); font-weight: 600; }
    .tl-muted { color: var(--lens-fg-muted); font-size: 11px; }
    .tl-dot { width: 7px; height: 7px; border-radius: 999px; display: inline-block; flex-shrink: 0; }
    .tl-dot.app { background: var(--lens-ok-fg); }
    .tl-dot.sql { background: var(--lens-accent); }
    .tl-dot.span { background: var(--lens-span-fg); }
    .tl-controls { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
    .seg-group { display: inline-flex; align-items: center; background: var(--lens-bg-muted); border: 1px solid var(--lens-border); border-radius: 6px; padding: 1px; gap: 1px; }
    .seg-btn { appearance: none; border: none; background: transparent; color: var(--lens-fg-muted); font: inherit; font-size: 11px; font-weight: 500; padding: 2px 7px; border-radius: 4px; cursor: pointer; white-space: nowrap; transition: background-color 140ms ease, color 140ms ease; }
    .seg-btn:hover { color: var(--lens-fg); }
    .seg-btn.active { background: var(--lens-bg-float); color: var(--lens-fg); box-shadow: 0 1px 2px rgba(0,0,0,0.12); }
    .tl-board { border: 1px solid var(--lens-border); border-radius: 8px; overflow: hidden; background: var(--lens-bg-bar); }
    .tl-ruler { display: grid; grid-template-columns: minmax(180px, 310px) 1fr 134px; align-items: center; gap: 10px; padding: 5px 10px; background: var(--lens-bg-muted); border-bottom: 1px solid var(--lens-border); font-size: 10px; font-weight: 600; text-transform: uppercase; letter-spacing: 0.03em; color: var(--lens-fg-muted); }
    .tl-axis { position: relative; height: 14px; text-transform: none; letter-spacing: 0; font-weight: 500; }
    .tl-tick { position: absolute; top: 0; line-height: 14px; white-space: nowrap; }
    .tl-tick.start { left: 0; }
    .tl-tick.mid { transform: translateX(-50%); }
    .tl-tick.end { right: 0; }
    .tl-ruler-timing { text-align: right; }
    .tl-item { border-bottom: 1px solid var(--lens-border); }
    .tl-item:last-child { border-bottom: none; }
    .tl-item-request { background: var(--lens-bg); }
    .tl-item.expanded { background: var(--lens-bg); }
    .tl-row { display: grid; grid-template-columns: minmax(180px, 310px) 1fr 134px; align-items: center; gap: 10px; min-height: 28px; padding: 4px 10px; width: 100%; }
    .tl-row-event { appearance: none; border: none; background: transparent; color: inherit; font: inherit; text-align: left; cursor: pointer; transition: background-color 120ms ease; }
    .tl-row-event:hover { background: var(--lens-bg-hover); }
    .tl-row-event:focus-visible { outline: 2px solid var(--lens-accent); outline-offset: -2px; }
    .tl-name { display: flex; align-items: center; gap: 5px; min-width: 0; overflow: hidden; padding-left: calc(var(--tl-depth, 0) * var(--tl-indent, 14px)); }
    .tl-chev { color: var(--lens-fg-muted); font-size: 10px; width: 10px; text-align: center; flex-shrink: 0; }
    .tl-tree { color: var(--lens-fg-muted); opacity: 0.55; font-size: 11px; flex-shrink: 0; }
    .tl-ord { color: var(--lens-fg-muted); font-size: 10px; min-width: 18px; flex-shrink: 0; }
    .tl-kind { display: inline-flex; align-items: center; justify-content: center; padding: 1px 5px; border-radius: 4px; font-size: 10px; font-weight: 600; letter-spacing: 0.02em; flex-shrink: 0; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; }
    .tl-kind.req { background: var(--lens-ok-bg); color: var(--lens-ok-fg); }
    .tl-kind.select { background: var(--lens-accent-bg); color: var(--lens-accent-fg); }
    .tl-kind.insert { background: var(--lens-ok-bg); color: var(--lens-ok-fg); }
    .tl-kind.update { background: var(--lens-warn-bg); color: var(--lens-warn-fg); }
    .tl-kind.delete { background: var(--lens-err-bg); color: var(--lens-err-fg); }
    .tl-kind.tx { background: var(--lens-info-bg); color: var(--lens-info-fg); }
    .tl-kind.span { background: var(--lens-span-bg); color: var(--lens-span-fg); }
    .tl-kind.info { background: var(--lens-info-bg); color: var(--lens-info-fg); }
    .tl-kind.warn { background: var(--lens-warn-bg); color: var(--lens-warn-fg); }
    .tl-kind.err { background: var(--lens-err-bg); color: var(--lens-err-fg); }
    .tl-kind.muted { background: var(--lens-bg-muted); color: var(--lens-fg-muted); }
    .tl-text { color: var(--lens-fg); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 11.5px; min-width: 0; }
    .tl-text.has-sub { flex: 0 1 auto; max-width: 58%; }
    .tl-sub { color: var(--lens-fg-muted); font-size: 10.5px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; min-width: 0; flex: 1 2 auto; }
    .tl-mini { font-size: 9.5px; font-weight: 600; padding: 0 4px; border-radius: 3px; flex-shrink: 0; }
    .tl-mini.warn { background: var(--lens-warn-bg); color: var(--lens-warn-fg); }
    .tl-mini.info { background: var(--lens-info-bg); color: var(--lens-info-fg); }
    .tl-mini.err { background: var(--lens-err-bg); color: var(--lens-err-fg); }
    .tl-track-cell { position: relative; height: 20px; display: flex; align-items: center; overflow: hidden; background-image: linear-gradient(to right, transparent calc(25% - 1px), var(--lens-grid-line) calc(25% - 1px), var(--lens-grid-line) 25%, transparent 25%, transparent calc(50% - 1px), var(--lens-grid-line) calc(50% - 1px), var(--lens-grid-line) 50%, transparent 50%, transparent calc(75% - 1px), var(--lens-grid-line) calc(75% - 1px), var(--lens-grid-line) 75%, transparent 75%); }
    .tl-req-bar { position: relative; width: 100%; height: 10px; border-radius: 4px; background: var(--lens-ok-bg); border: 1px solid var(--lens-border); overflow: hidden; }
    .tl-seg { position: absolute; top: 0; bottom: 0; min-width: 2px; border-radius: 2px; opacity: 0.92; }
    .tl-seg.span { background: var(--lens-span-fg); opacity: 0.35; }
    .tl-seg.select { background: var(--lens-accent); }
    .tl-seg.insert { background: var(--lens-ok-fg); }
    .tl-seg.update { background: var(--lens-warn-fg); }
    .tl-seg.delete { background: var(--lens-err-fg); }
    .tl-seg.tx { background: var(--lens-info-fg); }
    .tl-seg-tick { position: absolute; top: 0; bottom: 0; width: 2px; transform: translateX(-1px); }
    .tl-seg-tick.info { background: var(--lens-info-fg); }
    .tl-seg-tick.warn { background: var(--lens-warn-fg); }
    .tl-seg-tick.err { background: var(--lens-err-fg); }
    .tl-seg-tick.muted { background: var(--lens-fg-muted); }
    .tl-bar { position: absolute; top: 4px; height: 12px; min-width: 3px; border-radius: 3px; display: block; }
    .tl-bar.select { background: var(--lens-accent); }
    .tl-bar.insert { background: var(--lens-ok-fg); }
    .tl-bar.update { background: var(--lens-warn-fg); }
    .tl-bar.delete { background: var(--lens-err-fg); }
    .tl-bar.tx { background: var(--lens-info-fg); }
    .tl-bar.span { background: var(--lens-span-fg); opacity: 0.85; }
    .tl-bar.dup { box-shadow: 0 0 0 1px var(--lens-warn-fg); }
    .tl-bar.slow { box-shadow: 0 0 0 1px var(--lens-err-fg); }
    .tl-inline-val { position: absolute; top: 50%; transform: translateY(-50%); font-size: 10px; color: var(--lens-fg-muted); white-space: nowrap; pointer-events: none; }
    .tl-inline-val.after { margin-left: 5px; }
    .tl-inline-val.before { transform: translate(calc(-100% - 5px), -50%); }
    .tl-pin { position: absolute; top: 50%; width: 8px; height: 8px; border-radius: 2px; transform: translate(-50%, -50%) rotate(45deg); }
    .tl-pin.info { background: var(--lens-info-fg); }
    .tl-pin.warn { background: var(--lens-warn-fg); }
    .tl-pin.err { background: var(--lens-err-fg); }
    .tl-pin.muted { background: var(--lens-fg-muted); }
    .tl-timing { display: flex; align-items: baseline; justify-content: flex-end; gap: 6px; white-space: nowrap; font-size: 11px; }
    .tl-start { color: var(--lens-fg-muted); font-size: 10.5px; }
    .tl-dur { color: var(--lens-fg); font-weight: 600; min-width: 52px; text-align: right; }
    .tl-detail { padding: 8px 12px 10px; border-top: 1px dashed var(--lens-border); background: var(--lens-bg); display: flex; flex-direction: column; gap: 6px; }
    .tl-detail .q-sql { max-height: 220px; overflow: auto; }
    .tl-bindings { margin-top: 0; padding-left: 0; }
    .tl-detail-top { display: flex; flex-wrap: wrap; align-items: flex-start; justify-content: space-between; gap: 8px; }
    .tl-detail-actions { display: flex; align-items: center; gap: 5px; flex-shrink: 0; }
    .tl-detail-meta { display: flex; flex-wrap: wrap; align-items: center; gap: 5px; }
    .tl-detail-loc { font-size: 11px; color: var(--lens-fg-muted); overflow-wrap: anywhere; }
    .tl-detail-msg { color: var(--lens-fg); white-space: pre-wrap; overflow-wrap: anywhere; }
    .tl-hint { color: var(--lens-fg-muted); padding: 14px 12px; text-align: center; font-size: 11.5px; }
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
    @media (prefers-reduced-motion: reduce) { .mini-btn, .q-row, .seg-btn, .tl-row-event { transition: none; } }
    @media (max-width: 960px) { .pill { display: none; } }
    @media (max-width: 720px) { .split { grid-template-columns: 1fr; } .select { max-width: 150px; } .tl-ruler, .tl-row { grid-template-columns: minmax(120px, 160px) 1fr 68px; gap: 6px; } .tl-start, .tl-sub, .tl-tick.q1, .tl-tick.q3 { display: none; } .tl-text.has-sub { max-width: none; } .tl-name { --tl-indent: 8px; } }
    @media (max-width: 520px) { .brand-label { display: none; } .select { max-width: 110px; } .tl-inline-val, .tl-tick.q2 { display: none; } }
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
        Math.min(4, Math.floor(Number(node.getAttribute("data-depth")) || 0)),
      );
      if (depth > 0) {
        node.style.setProperty("--tl-depth", String(depth));
      }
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
        if (active.id === "timeline") {
          applyTimelineWidths();
        }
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
          target.textContent = "Copied";
        } catch {
          target.textContent = "Failed";
        }
        const prevTimer = copyTimers.get(target);
        if (prevTimer) clearTimeout(prevTimer);
        copyTimers.set(
          target,
          setTimeout(() => {
            target.textContent = "Copy SQL";
          }, 1200),
        );
      }
      return;
    }
    if (action === "tl-jump-query") {
      const qIdx = target.getAttribute("data-q-idx");
      const parsedIdx = qIdx !== null ? Number(qIdx) : Number.NaN;
      state.queryFilter = "";
      state.duplicatesOnly = false;
      state.nPlusOneOnly = false;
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
          setTimeout(() => row.classList.remove("q-highlight"), 1600);
        }
      }
      state.ensureQueryIdx = null;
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
        state.queryFilter = "";
        state.messageFilter = "";
        state.duplicatesOnly = false;
        state.ensureQueryIdx = null;
        state.timelineFilter = "all";
        state.timelineSort = "order";
        state.timelineExpandedKey = null;
        state.lastTabsHtml = "";
        state.lastPillsHtml = "";
        state.lastSelectHtml = "";
        state.lastPanelKey = "";
        state.lastPanelDetailId = null;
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
        const prevTimer = copyTimers.get(target);
        if (prevTimer) clearTimeout(prevTimer);
        copyTimers.set(
          target,
          setTimeout(() => {
            target.textContent = "Copy";
          }, 1200),
        );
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
