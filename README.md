# laravel-rust-lens

A lightweight, extensible developer inspector toolbar for [`laravel-rust`](https://crates.io/crates/laravel-rust) applications — with zero frontend build setup and zero production overhead.

![laravel-rust-lens Queries and EXPLAIN running in a Laravel Rust starter app](docs/screenshot.png)

## Why Use Lens?

When you're building locally, `laravel-rust-lens` docks a Shadow-DOM-isolated toolbar at the bottom of your HTML pages so you can see everything that happened during a request without digging through terminal logs:

- **Zero frontend setup** — ships as a single embedded script with no npm packages, bundler, or CSS conflicts.
- **Zero production overhead** — disabled automatically outside `APP_ENV=local` / `APP_DEBUG=true`; when off, it registers no middleware, routes, or background workers.
- **Safe by default** — automatically redacts passwords, tokens, cookies, API keys, authorization headers, and secret URL parameters across every tab.
- **Live updates** — refreshes automatically on Inertia navigations, HTMX swaps, `fetch`, and XHR requests, and links `3xx` redirects back to the page you landed on.

---

## Visual Tour

### Queries, N+1 Detection & Inline `EXPLAIN`

Every SQL statement is captured with syntax highlighting, formatted bindings, duration, and clickable Rust `file.rs:line` call sites. Queries repeated 3+ times with varying bindings are automatically grouped into **N+1** cards with sparklines, identical repeats are grouped as **Duplicates**, and read-only `SELECT` / `WITH ... SELECT` queries can be analyzed inline with **`Explain`** (highlighting full-table-scan warnings like `SCAN`, `Seq Scan`, or `type = ALL`).

### Timeline Waterfall & Telemetry

![laravel-rust-lens Timeline Waterfall showing spans, SQL, cache, HTTP, and logs](docs/screenshot-timeline.png)

The **Timeline** tab combines SQL queries, `laravel_rust_lens::measure` spans, automatic `tracing` spans, cache operations, outbound HTTP calls, rendered views, logs, and exceptions into one chronological waterfall — showing where time went between your app code and the database.

### Inertia Views, Session, Auth & Automatic Redaction

![laravel-rust-lens Views tab showing Inertia props with automatic password redaction](docs/screenshot-views.png)

Inspect Inertia page payloads (`Initial HTML` vs `XHR`) and rendered templates alongside masked session IDs, flash data, auth state, and request/response previews — with sensitive fields like `password`, `_token`, `api_key`, and credentials in URLs automatically replaced with `[redacted]`.

---

## Built-In Collectors (13 Tabs)

| Tab | What it shows |
| --- | --- |
| **Queries** *(requires `database`)* | SQL statements, bindings, syntax highlighting, **Pretty** formatter, **Copy SQL+** (interpolated bindings), slow-query filter, **N+1** & **Duplicate** cards, and inline read-only **`EXPLAIN`**. |
| **Timeline** | Chronological waterfall of manual `measure()` spans, automatic `tracing` spans, SQL queries, cache ops, HTTP calls, views, logs, and exceptions. |
| **Exceptions** | Reported (`laravel::report`) and unhandled errors with status code, error type, message, cause chain, and clickable source location. |
| **Route** | HTTP method, status, matched route URI, handler, domain, middleware stack, redacted route params, active Inertia component, and **Browse All Routes** (`GET /_lens/routes`). |
| **Views** | Inertia page component, version, payload size, and redacted props, plus rendered view templates and timings. |
| **Request** | Redacted request/response headers, query parameters, request body input, response size, bounded JSON response preview, and `3xx` **Inspect redirect** banner. |
| **Messages** | Request-scoped `tracing` logs (`debug!`, `info!`, `warn!`, `error!`), `log`-bridged records, and structured fields. |
| **Cache** | Cache hits, misses, writes, forgets, flushes, hit-rate percentage, timings, and live key filtering. |
| **HTTP** | Outbound `laravel::http::Client` requests with method, status/error badge, redacted URL, and duration. |
| **Session** | Masked session ID and redacted session payload split into Validation Errors, Flash Data, Old Input, and Attributes. |
| **Auth** | Authenticated user or Guest state inferred from the session, Inertia `props.auth.user`, or a custom resolver. |
| **Mail** | Outbound email and SMS notifications (`MAIL` / `SMS` badges, recipients, subject, attachments, and escaped previews). |
| **Context** | Redacted `laravel::context` key-value pairs attached to the request. |

> **Toolbar utilities:** Search/filter request history, **Pin** a request to pause auto-follow, click **Copy AI** to copy a clean Markdown diagnostic report for AI assistants or bug reports, or click **JSON** to export the full request profile. Press **`Alt+Shift+L`** anytime to toggle the toolbar.

---

## Quick Start

### 1. Add the crate

```toml
[dependencies]
laravel-rust-lens = { version = "0.3", features = ["database"] }
```

> Omit `features = ["database"]` if your app does not use a database. Convenience driver features (`database-sqlite`, `database-postgres`, `database-mysql`) are also available if you want Lens to enable the matching `laravel-rust` driver feature.

### 2. Register `LensServiceProvider`

Add the provider in your app bootstrap (`src/app.rs`):

```rust
use laravel::Application;
use laravel::foundation::ApplicationBuilder;
use laravel_rust_lens::LensServiceProvider;

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|providers| {
            providers.add(LensServiceProvider::default());
        })
}
```

### 3. Run locally

Lens turns on automatically whenever your `.env` has:

```env
APP_ENV=local
APP_DEBUG=true
```

You can also override this explicitly with `LENS_ENABLED=true` or `LENS_ENABLED=false` (handy for automated tests).

---

## Logging, Spans & Background Tasks

Standard `tracing` logs, `log`-bridged records, `laravel::report(...)` errors, and `laravel::context` values emitted during a request are captured automatically through `laravel-rust`'s logging pipeline:

```rust
tracing::info!(order_id = 42, "Order placed");
tracing::warn!(retry_ms = 250, "Approaching rate limit");
```

- **Framework telemetry works at `LOG_LEVEL=info`:** Cache, HTTP Client, Mail, SMS, and View events are captured automatically even at default `LOG_LEVEL=info` and even if `LENS_CAPTURE_LOGS=false`, without cluttering your **Messages** tab with debug noise.
- **Automatic `tracing` spans:** Active application spans (`tracing::info_span!`, etc.) appear on the **Timeline** automatically (disable with `LENS_CAPTURE_SPANS=false`).
- **Manual timing spans:** Wrap any async block with `laravel_rust_lens::measure`:

```rust
let users = laravel_rust_lens::measure("load_users", async {
    load_users().await
}).await;
```

- **Spawned tasks:** Wrap futures passed to `tokio::spawn` / `laravel::task::spawn` with `laravel_rust_lens::in_current_request(...)` so queries and logs inside the background task attach to the originating request.

---

## Optional DX Setup

### Clickable IDE Links

Set `LENS_EDITOR` in `.env` to turn Rust `file.rs:line` locations into clickable links that jump straight to that line in your editor:

```env
LENS_EDITOR=cursor
# Optional: defaults to your project working directory
# LENS_EDITOR_BASE_PATH=/path/to/your/project
```

Built-in presets: `cursor`, `vscode`, `vscode-insiders`, `zed`, `rustrover`, `phpstorm`, `idea`, `sublime`, `windsurf`, or a custom template containing `{file}` and `{line}` (restricted to the safe editor URL scheme allowlist).

### Persist History Across Restarts

Keep your recent requests (including inline `EXPLAIN` support) across `cargo run` restarts by setting a local folder:

```env
LENS_PERSIST_DIR=storage/lens
```

### Browse All Registered Routes Upfront

Lens automatically discovers routes as requests arrive. To populate **Route → Browse All Routes** with every registered route and its middleware stack immediately on boot:

```rust
let app = configure().create();
laravel_rust_lens::register_routes(&app).await;
```

### Custom Auth User Resolver

By default, `AuthCollector` reads the authenticated user from the session or Inertia `props.auth.user`. You can override it with your own resolver (sensitive fields are still redacted automatically):

```rust
use laravel_rust_lens::{AuthCollector, LensServiceProvider};
use serde_json::json;

let lens = LensServiceProvider::new().with_collector(
    AuthCollector::new().with_resolver(|_parts| async {
        Some(json!({
            "id": 1,
            "name": "Ada Lovelace",
            "email": "ada@example.com",
        }))
    }),
);
```

### Custom Collectors

Implement the `Collector` trait and register it with `.with_collector(...)` (or remove any built-in tab with `.without_collector("mail")`) to add custom tabs to the toolbar. Use `laravel_rust_lens::record` / `record_typed` to attach custom data during a request.

---

## Configuration Reference

| Variable | Default | Description |
| --- | --- | --- |
| `LENS_ENABLED` | `APP_DEBUG && APP_ENV == "local"` | Explicitly enable or disable Lens |
| `LENS_MAX_REQUESTS` | `50` | Maximum recent requests kept in memory (and on disk if persisted) |
| `LENS_MAX_ENTRIES_PER_REQUEST` | `500` | Maximum entries captured per category per request before truncation |
| `LENS_MAX_INSPECT_BYTES` | `2097152` | Max response body size (bytes) inspected for injection or Inertia/JSON preview |
| `LENS_COLLECT_API` | `true` | Profile `api` routes in addition to `web` routes |
| `LENS_CAPTURE_LOGS` | `true` | Capture `tracing` logs into **Messages** (does not disable framework telemetry or spans) |
| `LENS_CAPTURE_SPANS` | `true` | Automatically capture application `tracing` spans onto the **Timeline** |
| `LENS_LOG_LEVEL` | *(inherits `RUST_LOG` / `LOG_LEVEL`)* | Override the `tracing` level/filter captured by Lens (e.g. `debug`, `info,app=debug`) |
| `LENS_SLOW_QUERY_MS` | `50` | Threshold in ms (`>=`) above which SQL queries are flagged as slow |
| `LENS_EXPLAIN_ENABLED` | `true` | Enable local-only `POST /_lens/explain` for read-only `SELECT` query plans *(requires `database`)* |
| `LENS_EDITOR` | *(unset)* | Editor preset (`cursor`, `vscode`, `zed`, `rustrover`, etc.) or custom `{file}`/`{line}` URL template |
| `LENS_EDITOR_BASE_PATH` | *(cwd when `LENS_EDITOR` is set)* | Project root prepended to relative source file paths in IDE links |
| `LENS_PERSIST_DIR` | *(unset)* | Directory for persisting recent request profiles as JSON files across restarts |
| `LENS_SKIP_PATHS` | *(empty)* | Comma-separated path prefixes to skip profiling |
| `LENS_REDACT_HEADERS` | *(empty)* | Extra header names to redact |
| `LENS_ROUTE_PREFIX` | `/_lens` | Route prefix for Lens endpoints |

> **Local development only.** Lens enforces loopback-only access, CSRF/Origin checks, read-only SQL `EXPLAIN` guards, and automatic secret redaction, but you should never enable `LENS_ENABLED=true` in production.

## License

MIT
