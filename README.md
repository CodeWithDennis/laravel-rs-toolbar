# laravel-rust-lens

A lightweight developer inspector toolbar for [`laravel-rust`](https://crates.io/crates/laravel-rust) applications with zero frontend build setup.

![laravel-rust-lens running in the Laravel Rust Starterkit](https://raw.githubusercontent.com/CodeWithDennis/laravel-rust-lens/main/docs/screenshot.png)

## What It Does

When enabled in local development, `laravel-rust-lens` injects a collapsible toolbar at the bottom of your HTML pages and profiles every request in real time:

- **SQL Queries** *(with the `database` feature)* — Captures queries, bindings, duration, `file.rs:line` call sites, and groups repeated queries into expandable cards: **N+1** (same SQL run 3+ times with different bindings) in red and exact **duplicates** (same SQL and bindings) in orange, each with a count, total time, duration sparkline and per-run breakdown.
- **Route & Inertia** — Shows method, status, matched route, handler, parameters, and active Inertia component.
- **Request & Response** — Inspects headers with automatic redaction for cookies, tokens, and secrets.
- **Messages** — Automatically intercepts `laravel-rust`'s `tracing` logging pipeline (`tracing::info!`, `warn!`, `error!`, `debug!`, `log`-bridged records, reported errors, and `laravel::context` values).
- **Timeline** — Chronological waterfall plotting SQL queries in execution order (with offsets, gaps, bindings, duplicate/N+1/parallel/slow indicators, and jump-to-Queries), nested `measure()` spans, and message markers against a request overview bar.
- **Live Updates** — Automatically refreshes on Inertia, HTMX, `fetch`, and XHR requests, with a request history picker and Pin toggle.

When disabled (default outside `local`), Lens registers nothing and adds zero runtime overhead.

## Installation

### 1. Add the dependency

```toml
[dependencies]
laravel-rust-lens = { version = "0.1", features = ["database"] }
```

> Omit `features = ["database"]` if your app does not use a database.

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

## Logging & Timing

Any standard `tracing` log emitted during a request (along with structured fields, reported `laravel::errors`, `log`-bridged records, and `laravel::context::add` values) is captured into the **Messages** tab automatically via `laravel-rust`'s `Registrar::logging()` pipeline:

```rust
tracing::debug!(cache_hit = false, "Checking cache");
tracing::info!(order_id = 42, "Order placed");
tracing::warn!("Cache miss");
tracing::error!(%error, "Webhook failed");
```

Record timed spans for the **Timeline** tab with `laravel_rust_lens::measure`:

```rust
let users = laravel_rust_lens::measure("load_users", async {
    load_users().await
}).await;
```

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `LENS_ENABLED` | `APP_DEBUG && APP_ENV == "local"` | Explicitly enable or disable Lens |
| `LENS_MAX_REQUESTS` | `50` | Recent requests kept in memory |
| `LENS_MAX_ENTRIES_PER_REQUEST` | `500` | Maximum queries, messages, spans, or entries stored per request before truncation |
| `LENS_MAX_INSPECT_BYTES` | `2097152` | Maximum HTML response body size (bytes) inspected for toolbar injection |
| `LENS_COLLECT_API` | `true` | Profile `api` routes in addition to `web` |
| `LENS_CAPTURE_LOGS` | `true` | Automatically intercept `laravel-rust` `tracing` logs into Messages |
| `LENS_LOG_LEVEL` | *(inherits `RUST_LOG` / `LOG_LEVEL`)* | Override `tracing` level/filter captured by Lens (e.g. `debug`, `info,app=debug`) |
| `LENS_SKIP_PATHS` | *(empty)* | Comma-separated path prefixes to ignore |
| `LENS_REDACT_HEADERS` | *(empty)* | Extra header names to redact |
| `LENS_ROUTE_PREFIX` | `/_lens` | Route prefix for Lens endpoints |

> **Local development only.** Do not enable `LENS_ENABLED=true` in production.

## License

MIT
