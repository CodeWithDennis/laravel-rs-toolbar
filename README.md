# laravel-rs-toolbar

A lightweight developer toolbar for [`laravel-rust`](https://crates.io/crates/laravel-rust) apps — inspect SQL queries, request timelines, logs, Inertia props, cache, session, auth, and more right inside your browser.

![laravel-rs-toolbar Queries and EXPLAIN running in a Laravel Rust app](docs/screenshot.png)

## Why Use Toolbar?

- **No frontend setup** — ships as a single embedded script with no npm packages or bundler config.
- **Zero production overhead** — turns on automatically only when `APP_ENV=local` and `APP_DEBUG=true`.
- **Safe by default** — automatically replaces passwords, tokens, cookies, API keys, and URL secrets with `[redacted]`.
- **Live updates** — refreshes automatically on page loads, Inertia visits, HTMX swaps, `fetch`, and XHR requests.

---

## Installation

### 1. Add the dependency to `Cargo.toml`

Open the `Cargo.toml` file in the root of your Laravel Rust project (similar to `composer.json` in PHP) and add `laravel-rs-toolbar` under `[dependencies]`:

```toml
[dependencies]
laravel-rust = { version = "0.1", features = ["database-sqlite"] }
laravel-rs-toolbar = { version = "0.1", features = ["database"] }
```

Or run this from your project folder:

```bash
cargo add laravel-rs-toolbar --features database
```

> If your app doesn't use a database, leave off `features = ["database"]`.

### 2. Register the provider in `src/app.rs`

Open `src/app.rs` and add `ToolbarServiceProvider::default()` inside `.with_providers(...)`:

```rust
use laravel::Application;
use laravel::foundation::ApplicationBuilder;
use laravel_rs_toolbar::ToolbarServiceProvider;

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|providers| {
            providers.add(ToolbarServiceProvider::default());
        })
}
```

### 3. Start your app locally

Make sure your `.env` file has:

```env
APP_ENV=local
APP_DEBUG=true
```

Visit any page in your browser and the **Toolbar** will appear at the bottom of the screen. Press **`Alt+Shift+L`** anytime to open or close it.

---

## What It Can Do

- **SQL Queries, N+1 Detection & Inline `EXPLAIN`** — syntax-highlighted SQL with bound values, duration, clickable Rust `file.rs:line` links, automatic **N+1** and **Duplicate** grouping, and inline **`Explain`** plans highlighting full-table scans.
- **Request Timeline Waterfall** — one chronological waterfall combining SQL queries, cache lookups, outbound HTTP calls, logs, views, and code spans.
- **Inertia Views, Session, Auth & Automatic Redaction** — inspect Inertia page props, rendered templates, session data, flash messages, and auth state with sensitive fields automatically scrubbed to `[redacted]`.
- **Automatic Light & Dark Mode** — adapts automatically to your browser's `prefers-color-scheme` setting.

---

## Built-In Tabs

Empty optional tabs automatically tuck into the **`+N`** menu so the bar stays compact, and pop into view whenever a request has activity for them.

| Tab | What it shows |
| --- | --- |
| **Queries** | SQL statements, bindings, Pretty formatting, **Copy SQL+**, slow-query filter, N+1/Duplicate grouping, and inline **`EXPLAIN`**. |
| **Timeline** | Chronological waterfall of SQL, code spans, cache, HTTP calls, views, logs, and errors. |
| **Exceptions** | Reported (`laravel::report`) and unhandled errors with cause chains and source links. |
| **Route** | Matched route, handler, middleware stack, route params, and **Browse All Routes**. |
| **Views** | Inertia page component, version, redacted props, and rendered templates. |
| **Request** | Headers, query params, request input, JSON response preview, and `3xx` redirect links. |
| **Messages** | Request logs from `tracing` (`info!`, `warn!`, `error!`, etc.) and `log`. |
| **Cache** | Cache hits, misses, writes, hit-rate percentage, and key filter. |
| **HTTP** | Outbound `laravel::http::Client` requests with status, URL, and timing. |
| **Session** | Masked session ID, validation errors, flash data, old input, and session values. |
| **Auth** | Signed-in user or Guest state (supports custom resolvers via `AuthCollector::with_resolver`). |
| **Mail** | Outbound emails and SMS notifications with recipients, subject, and previews. |
| **Context** | `laravel::context` key-value pairs attached to the request. |

> Open the **`⋯`** menu in the toolbar to **Pin** a request, **Copy AI** (a clean Markdown summary ready to paste into an AI chat or issue), export **JSON**, or **Clear** history.

---

## Handy Optional Settings

Add any of these to your `.env` file when you need them:

```env
# Click file.rs:line links to jump straight into your editor
# Presets: cursor, vscode, zed, rustrover, phpstorm, idea, sublime, windsurf
TOOLBAR_EDITOR=cursor

# Keep request history across server restarts
TOOLBAR_PERSIST_DIR=storage/toolbar

# Flag SQL queries slower than N milliseconds (default: 50)
TOOLBAR_SLOW_QUERY_MS=50

# Explicitly force Toolbar on or off (useful in tests)
TOOLBAR_ENABLED=true
```

### Timing a block of code

Wrap any async block with `laravel_rs_toolbar::measure` to plot it on the **Timeline**:

```rust
let users = laravel_rs_toolbar::measure("load_users", async {
    load_users().await
}).await;
```

You can also add custom tabs with `.with_collector(...)`, remove built-in tabs with `.without_collector("mail")`, or register all routes upfront for **Browse All Routes** with `laravel_rs_toolbar::register_routes(&app).await`.

---

## Screenshots

### Queries & Inline `EXPLAIN` (Dark Mode)

![laravel-rs-toolbar Queries and EXPLAIN in dark mode](docs/screenshot-dark.png)

### Request Timeline Waterfall (Light & Dark Mode)

![laravel-rs-toolbar Timeline Waterfall in light mode](docs/screenshot-timeline.png)

![laravel-rs-toolbar Timeline Waterfall in dark mode](docs/screenshot-timeline-dark.png)

### Inertia Views, Redirects & Automatic Redaction

![laravel-rs-toolbar Views tab showing Inertia props with automatic redaction](docs/screenshot-views.png)

---

## License

MIT
