# laravel-rust-lens

A lightweight developer inspector toolbar for [`laravel-rust`](https://crates.io/crates/laravel-rust) applications with zero frontend build setup.

![laravel-rust-lens running in the Laravel Rust Starterkit](https://raw.githubusercontent.com/CodeWithDennis/laravel-rust-lens/main/docs/screenshot.png)

## What It Does

When enabled in local development, `laravel-rust-lens` injects a collapsible, Shadow-DOM-isolated toolbar at the bottom of your HTML pages and profiles every request in real time.

### Built-in Collectors

- **Queries** *(requires the `database` feature)* — Captures SQL statements, bindings, durations, and `file.rs:line` call sites with syntax highlighting, pretty-printing, **Copy SQL+** (copies runnable SQL with interpolated bindings), slow query threshold and filtering, **N+1** (same SQL run 3+ times with different bindings) and exact **duplicate** grouping with sparklines, plus inline read-only SQL `EXPLAIN` (`EXPLAIN QUERY PLAN` on SQLite) with full-table-scan warnings.
- **Exceptions** — Captures reported `laravel-rust` errors and exceptions with error type, status code, message, source location, and cause chain.
- **Timeline** — Chronological waterfall plotting SQL queries (with offsets, gaps, bindings, duplicate/N+1/parallel/slow indicators, and jump-to-Queries), automatic `tracing` spans, `laravel_rust_lens::measure` spans, cache events, outbound HTTP calls, rendered views, exceptions, and logged messages.
- **Views** — Inspects Inertia page payloads (component, props, URL) alongside rendered view templates and render durations.
- **Cache** — Tracks cache hits, misses, writes, forgets, flushes, hit rate, and durations.
- **HTTP** — Records outbound HTTP client calls with method, URL, status code, errors, and timing.
- **Mail** — Captures outbound email and SMS messages including recipients, subject, and text/HTML previews.
- **Messages** — Automatically intercepts `laravel-rust`'s `tracing` logging pipeline (`tracing::info!`, `warn!`, `error!`, `debug!`, `log`-bridged records, and structured fields).
- **Route** — Shows method, status, matched route URI, handler, domain, middleware stack, parameters, active Inertia component, and an interactive **Registered Routes** browser (`GET /_lens/routes`).
- **Request** — Inspects redacted request/response headers, query parameters, request input, response size and preview, and redirect linkage.
- **Session** — Displays redacted session attributes with dedicated sections for flash data, old input, and validation errors.
- **Auth** — Displays authenticated user details inferred from the session, Inertia `props.auth.user`, or a custom `.with_resolver(...)`.
- **Context** — Displays active `laravel::context` key-value pairs captured during the request.

> Framework telemetry targets (`laravel::cache`, `laravel::http::client`, `laravel::mail`, `laravel::sms`, `laravel::view`) automatically admit `DEBUG` events even at `LOG_LEVEL=info` (via `LensTracingFilter`) and independently of `LENS_CAPTURE_LOGS=false`. Automatic `tracing` spans follow the active log filter, so `info_span!` and above work at `LOG_LEVEL=info` (including when `LENS_CAPTURE_LOGS=false`), while `debug_span!` requires `LENS_LOG_LEVEL=debug`.

### Highlights

- **Live Updates & Redirect Stacking** — Automatically refreshes on Inertia, HTMX, `fetch`, and XHR requests, and links `3xx` redirect responses to the subsequent page so you can jump back to inspect POST queries, validation errors, or flash data.
- **Toolbar DX** — Includes request history search/filter, Pin toggle, **Copy AI** (copies a structured Markdown diagnostic bundle), **JSON** (downloads the request profile as JSON), and summary pills for response size, authenticated user, SQL count/time, total duration, and app environment.
- **Clickable IDE Links** — Configure `LENS_EDITOR` (and optionally `LENS_EDITOR_BASE_PATH`) to turn Rust `file.rs:line` locations into clickable links that open directly in your editor.
- **Disk Persistence** — Optionally persist recent request profiles across server restarts with `LENS_PERSIST_DIR`.

When disabled (default outside `local`), Lens registers nothing and adds zero runtime overhead.

## Installation

### 1. Add the dependency

```toml
[dependencies]
laravel-rust-lens = { version = "0.2", features = ["database"] }
```

> Omit `features = ["database"]` if your app does not use a database. Driver convenience features (`database-sqlite`, `database-postgres`, `database-mysql`) are also available alongside `database` if you want Lens to enable the matching `laravel-rust` database driver feature.

### 2. Register the service provider

Add `LensServiceProvider` in your application bootstrap (`src/app.rs`):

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

### 3. Enable it

Lens is enabled automatically whenever:

```env
APP_ENV=local
APP_DEBUG=true
```

You can also toggle it explicitly at any time with `LENS_ENABLED=true` or `LENS_ENABLED=false` (useful for E2E tests).

Press **`Alt+Shift+L`** to toggle the toolbar.

## Logging, Spans & Timing

Any standard `tracing` log emitted during a request (along with structured fields, `log`-bridged records, reported `laravel::errors`, and `laravel::context` values) is captured automatically via `laravel-rust`'s `Registrar::logging()` pipeline:

```rust
tracing::debug!(cache_hit = false, "Checking cache");
tracing::info!(order_id = 42, "Order placed");
tracing::warn!("Cache miss");
tracing::error!(%error, "Webhook failed");
```

Framework telemetry targets (`laravel::cache`, `laravel::http::client`, `laravel::mail`, `laravel::sms`, `laravel::view`) automatically admit `DEBUG` events even at `LOG_LEVEL=info` (via `LensTracingFilter`) and independently of `LENS_CAPTURE_LOGS=false`. Active `tracing` spans are captured into the **Timeline** tab automatically (disable with `LENS_CAPTURE_SPANS=false`) and follow the active log filter — so `info_span!` and above work at `LOG_LEVEL=info` and even when `LENS_CAPTURE_LOGS=false`, while `debug_span!` requires `LENS_LOG_LEVEL=debug`. You can also record explicit timed spans with `laravel_rust_lens::measure`:

```rust
let users = laravel_rust_lens::measure("load_users", async {
    load_users().await
}).await;
```

When spawning background tasks during a request, wrap the future with `laravel_rust_lens::in_current_request` so telemetry recorded inside the task attaches to the originating request.

## Optional Setup

### Registered Routes Browser

Lens automatically discovers routes as requests hit them and exposes them at `GET /_lens/routes` inside the **Route** tab. To list every registered application route and its middleware stack upfront before any requests arrive, call `laravel_rust_lens::register_routes` after creating your app:

```rust
let app = configure().create();
laravel_rust_lens::register_routes(&app).await;
```

### Custom Auth User Resolver

By default, `AuthCollector` infers the authenticated user from the session or Inertia `props.auth.user`. To provide custom user details (automatically redacted before display), register a customized `AuthCollector` on `LensServiceProvider`:

```rust
use laravel_rust_lens::{AuthCollector, LensServiceProvider};
use serde_json::json;

let lens = LensServiceProvider::new().with_collector(
    AuthCollector::new().with_resolver(|_parts| async {
        // Resolve the authenticated user for the current request
        Some(json!({
            "id": 1,
            "name": "Ada Lovelace",
            "email": "ada@example.com",
        }))
    }),
);
```

### Clickable IDE Links

Set `LENS_EDITOR` to open Rust `file.rs:line` call sites directly in your editor:

```env
LENS_EDITOR=cursor
# Optional: defaults to the current working directory when LENS_EDITOR is set
# LENS_EDITOR_BASE_PATH=/path/to/your/project
```

Supported presets: `cursor`, `vscode`, `vscode-insiders`, `zed`, `rustrover`, `phpstorm`, `idea`, `sublime`, `windsurf`, or a custom URL template containing `{file}`, `{line}`, and optionally `{col}` (for example `vscode://file/{file}:{line}:{col}`). Custom URL templates are restricted to the safe editor scheme allowlist (`cursor://`, `vscode://`, `vscode-insiders://`, `zed://`, `rustrover://`, `phpstorm://`, `idea://`, `subl://`, `windsurf://`, `jetbrains://`).

### Disk Persistence

Persist up to `LENS_MAX_REQUESTS` request profiles as JSON files across server restarts:

```env
LENS_PERSIST_DIR=storage/lens
```

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `LENS_ENABLED` | `APP_DEBUG && APP_ENV == "local"` | Explicitly enable or disable Lens |
| `LENS_MAX_REQUESTS` | `50` | Recent requests kept in memory (and on disk when `LENS_PERSIST_DIR` is set) |
| `LENS_MAX_ENTRIES_PER_REQUEST` | `500` | Maximum queries, messages, spans, or entries stored per request before truncation |
| `LENS_MAX_INSPECT_BYTES` | `2097152` | Maximum response body size (bytes) inspected for HTML injection or Inertia/JSON preview |
| `LENS_COLLECT_API` | `true` | Profile `api` routes in addition to `web` |
| `LENS_CAPTURE_LOGS` | `true` | Automatically intercept `laravel-rust` `tracing` logs into the Messages tab (does not disable Cache/HTTP/Mail/Views telemetry or tracing spans) |
| `LENS_CAPTURE_SPANS` | `true` | Automatically capture `tracing` spans into the Timeline |
| `LENS_LOG_LEVEL` | *(inherits `RUST_LOG` / `LOG_LEVEL`)* | Override `tracing` level/filter captured by Lens (e.g. `debug`, `info,app=debug`) |
| `LENS_SLOW_QUERY_MS` | `50` | Duration threshold in milliseconds at or above which (`>=`) SQL queries are flagged as slow |
| `LENS_EXPLAIN_ENABLED` | `true` | Enable the local-only `POST /_lens/explain` endpoint for inline read-only `SELECT` query plans *(requires the `database` feature)* |
| `LENS_EDITOR` | *(unset)* | IDE preset (`cursor`, `vscode`, `vscode-insiders`, `zed`, `rustrover`, `phpstorm`, `idea`, `sublime`, `windsurf`) or custom `{file}`/`{line}`/`{col}` URL template |
| `LENS_EDITOR_BASE_PATH` | *(cwd when `LENS_EDITOR` is set)* | Base path prepended to relative source file paths when building IDE links |
| `LENS_PERSIST_DIR` | *(unset)* | Directory for persisting recent request profiles as JSON files across server restarts |
| `LENS_SKIP_PATHS` | *(empty)* | Comma-separated path prefixes to ignore |
| `LENS_REDACT_HEADERS` | *(empty)* | Extra header names to redact |
| `LENS_ROUTE_PREFIX` | `/_lens` | Route prefix for Lens endpoints |

> **Local development only.** Do not enable `LENS_ENABLED=true` in production.

## License

MIT
