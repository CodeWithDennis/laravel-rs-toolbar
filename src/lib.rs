#![cfg_attr(docsrs, feature(doc_cfg))]
//! Extensible developer inspector toolbar for `laravel-rust`.
//!
//! `laravel-rs-toolbar` injects a collapsible, Shadow-DOM-isolated developer toolbar
//! into local HTML pages and ships with 13 built-in collectors:
//!
//! - **Timeline** ([`TimelineCollector`]) — chronological waterfall combining manual [`measure`]
//!   spans, automatic `tracing` spans, SQL queries, views, outgoing HTTP calls, cache operations,
//!   messages, and exceptions.
//! - **Queries** (`QueriesCollector`, requires `database` feature) — SQL statements, bindings,
//!   slow-query thresholds, duplicate / N+1 detection, and one-click `EXPLAIN` plans.
//! - **Cache** ([`CacheCollector`]) — hits, misses, writes, forgets, flushes, and hit ratio.
//! - **HTTP** ([`HttpClientCollector`]) — outgoing `laravel::http::Client` requests and timings.
//! - **Mail** ([`MailCollector`]) — outgoing emails and SMS messages with redacted previews.
//! - **Views** ([`ViewsCollector`]) — Inertia page payloads and rendered templates with durations.
//! - **Exceptions** ([`ExceptionsCollector`]) — reported errors, cause chains, and source links.
//! - **Messages** ([`MessagesCollector`]) — request-scoped `tracing` logs, `log`-bridged records,
//!   and formatted messages.
//! - **Request** ([`RequestHeadersCollector`]) — redacted request/response headers, query params,
//!   request body input, JSON response preview, and redirect chains (`3xx` stacking).
//! - **Route** ([`RouteCollector`]) — matched route URI, handler, parameters, middleware stack,
//!   plus a full route explorer when [`register_routes`] is called at boot.
//! - **Session** ([`SessionCollector`]) — masked session ID and redacted session payload.
//! - **Auth** ([`AuthCollector`]) — authenticated guard/user via [`AuthCollector::with_resolver`],
//!   session `_auth`, or redacted Inertia `props.auth.user` fallback.
//! - **Context** ([`ContextCollector`]) — redacted `laravel::context` key-value pairs.
//!
//! Additional DX features include clickable IDE source links (`TOOLBAR_EDITOR` / `TOOLBAR_EDITOR_BASE_PATH`),
//! optional disk persistence across restarts (`TOOLBAR_PERSIST_DIR`), and custom [`Collector`] tabs.
//!
//! # Quick start
//!
//! Register [`ToolbarServiceProvider`] on your `laravel-rust` application:
//!
//! ```no_run
//! use laravel::Application;
//! use laravel_rs_toolbar::ToolbarServiceProvider;
//!
//! let _app = Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(ToolbarServiceProvider::default());
//!     })
//!     .create();
//! ```
//!
//! When disabled (`APP_DEBUG=false`, `APP_ENV != local`, or `TOOLBAR_ENABLED=false`), the
//! provider registers no middleware, routes, or assets.
//!
//! # Recording telemetry
//!
//! Standard `tracing` logs, automatic `tracing` spans, framework cache/HTTP/mail/view telemetry,
//! `laravel::context`, and reported errors emitted during a request are captured automatically
//! via `laravel-rust`'s `Registrar::logging()` pipeline.
//!
//! For custom timing spans or custom collector data, use [`measure`], [`record`], and
//! [`record_typed`] from any handler or service. Outside a profiled request they are
//! zero-overhead no-ops.
//!
//! When spawning background tasks during a request (`tokio::spawn`, `laravel::task::spawn`),
//! wrap the spawned future with [`in_current_request`] so telemetry and queries recorded inside
//! the task attach to the originating request.
//!
//! # Feature flags
//!
//! - `database` — enables `QueriesCollector`, SQL query capture, and `POST /_toolbar/explain`
//!   via `laravel-rust/database` (combine with your app's driver feature, or enable
//!   `database-sqlite`, `database-postgres`, or `database-mysql`).

mod collector;
mod config;
mod logging;
mod middleware;
mod persistence;
mod redact;
mod routes;
mod sql;
mod store;

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;
use laravel::http::Request;
use serde::Serialize;

#[cfg(feature = "database")]
#[cfg_attr(docsrs, doc(cfg(feature = "database")))]
pub use crate::collector::QueriesCollector;
pub use crate::collector::{
    AuthCollector, Badge, BadgeTone, BootContext, CacheCollector, CollectContext, Collector,
    CollectorOutput, ContextCollector, Entry, ExceptionsCollector, HttpClientCollector,
    MailCollector, MessagesCollector, RegisterContext, RequestHeadersCollector, RequestSnapshot,
    RouteCollector, SessionCollector, TimelineCollector, ViewsCollector,
};
pub use crate::config::ToolbarConfig;
pub use crate::logging::ToolbarLogLayer;
pub use crate::store::{
    Authorizer, CacheOperation, CapturedBinding, CapturedCacheEvent, CapturedException,
    CapturedHttpCall, CapturedMail, CapturedQuery, CapturedView, CollectorBadgeSummary, MailKind,
    MessageLevel, RequestProfile, RequestScope, RequestSummary, RequestSummaryItem, RouteEntry,
    TimelineSpan, ToolbarMessage, ToolbarMeta, ToolbarStore, TracingSpan,
};

use crate::collector::{DynCollector, LogCaptureRegistration, default_collectors};
use crate::logging::CaptureFlags;
use crate::middleware::ToolbarMiddleware;
use crate::persistence::DiskPersistence;
use crate::store::{StoreOptions, active_scope, default_authorizer};

/// Service provider that wires the Toolbar store, middleware, routes,
/// embedded UI asset, and registered [`Collector`] hooks into a `laravel-rust` app.
pub struct ToolbarServiceProvider {
    collectors: Vec<Arc<dyn DynCollector>>,
    authorizer: Option<Authorizer>,
    redacted_headers: Vec<String>,
}

impl fmt::Debug for ToolbarServiceProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<_> = self.collectors.iter().map(|c| c.id()).collect();
        f.debug_struct("ToolbarServiceProvider")
            .field("collectors", &ids)
            .field("custom_authorizer", &self.authorizer.is_some())
            .field("redacted_headers", &self.redacted_headers)
            .finish()
    }
}

impl Default for ToolbarServiceProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolbarServiceProvider {
    /// Creates a provider pre-loaded with the built-in collectors.
    #[must_use]
    pub fn new() -> Self {
        Self {
            collectors: default_collectors(),
            authorizer: None,
            redacted_headers: Vec::new(),
        }
    }

    /// Creates a provider with no collectors registered.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            collectors: Vec::new(),
            authorizer: None,
            redacted_headers: Vec::new(),
        }
    }

    /// Registers a [`Collector`] tab. If a collector with the same `id()` already
    /// exists, it is replaced in place.
    #[must_use]
    pub fn with_collector<C: Collector>(mut self, collector: C) -> Self {
        let collector: Arc<dyn DynCollector> = Arc::new(collector);
        if let Some(existing) = self
            .collectors
            .iter_mut()
            .find(|c| c.id() == collector.id())
        {
            *existing = collector;
        } else {
            self.collectors.push(collector);
        }
        self
    }

    /// Removes a previously registered [`Collector`] by its `id()`.
    #[must_use]
    pub fn without_collector(mut self, id: &str) -> Self {
        self.collectors.retain(|c| c.id() != id);
        self
    }

    /// Sets a custom authorization predicate for Toolbar JSON endpoints.
    ///
    /// By default, only loopback hosts (`localhost`, `127.0.0.1`, `[::1]`) — and, in
    /// `local` environments only, the host from `APP_URL` — are permitted, and non-loopback
    /// peer addresses (`ConnectInfo<SocketAddr>`) are rejected when available.
    #[must_use]
    pub fn authorize(
        mut self,
        predicate: impl Fn(&Request) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.authorizer = Some(Arc::new(predicate));
        self
    }

    /// Adds additional header names to redact in the Request tab.
    #[must_use]
    pub fn with_redacted_headers<I, S>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.redacted_headers.extend(
            headers
                .into_iter()
                .map(|h| h.into().trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty()),
        );
        self
    }
}

impl ServiceProvider for ToolbarServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(ToolbarConfig::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        let settings = app.config().section::<ToolbarConfig>().clone();
        if !settings.is_enabled(app.config()) {
            return;
        }

        let is_local = app.config().app.env.is_local();
        let authorizer = self
            .authorizer
            .clone()
            .unwrap_or_else(|| default_authorizer(settings.app_host.clone(), is_local));

        let persistence = settings
            .persist_dir
            .clone()
            .map(|dir| DiskPersistence::new(dir, settings.max_requests));

        let store_options = StoreOptions {
            max_requests: settings.max_requests,
            max_entries_per_request: settings.max_entries_per_request,
            slow_query_ms: settings.slow_query_ms,
            editor: settings.editor.clone(),
            editor_base_path: settings.editor_base_path.clone(),
            explain_enabled: settings.explain_enabled,
            capture_spans: settings.capture_spans,
            app_env: app.config().app.env.as_str().to_owned(),
            app_debug: app.config().app.debug,
            persistence,
        };

        let store = Arc::new(ToolbarStore::new(
            store_options,
            self.collectors.clone(),
            authorizer,
        ));
        app.instance_as::<ToolbarStore>(Arc::clone(&store));

        let mut extra_scripts = Vec::new();
        let mut log_capture = LogCaptureRegistration::new();
        for collector in &self.collectors {
            let mut cx = RegisterContext::new(
                app,
                Arc::clone(&store),
                &mut extra_scripts,
                &mut log_capture,
            );
            collector.register(&mut cx);
        }

        register_log_layer(app, &store, &settings, log_capture);

        let mut redacted = settings.redacted_headers;
        redacted.extend(self.redacted_headers.iter().cloned());

        let mw = ToolbarMiddleware::new(
            Arc::clone(&store),
            settings.max_inspect_bytes,
            settings.route_prefix.clone(),
            settings.skip_paths,
            redacted,
            extra_scripts,
        );

        app.middleware().web({
            let mw = mw.clone();
            move |web| {
                web.prepend(mw);
            }
        });

        if settings.collect_api {
            app.middleware().api(move |api| {
                api.prepend(mw);
            });
        }

        let prefix = settings.route_prefix;
        let list_path = format!("{prefix}/requests");
        let show_path = format!("{prefix}/requests/{{id}}");
        let routes_path = format!("{prefix}/routes");
        #[cfg(feature = "database")]
        let explain_path = format!("{prefix}/explain");

        app.routing()
            .assets("toolbar", laravel::embed!("resources/assets"))
            .routes(move |route| {
                route.get(&list_path, routes::index);
                route.get(&show_path, routes::show);
                route.delete(&list_path, routes::clear);
                route.get(&routes_path, routes::routes_list);
                #[cfg(feature = "database")]
                route.post(&explain_path, routes::explain);
            });
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        let Ok(store) = app.resolve::<ToolbarStore>().await else {
            return Ok(());
        };

        if !app.config().app.env.is_local() {
            tracing::warn!(
                env = %app.config().app.env,
                "laravel-rs-toolbar is enabled outside the local environment"
            );
        }

        let cx = BootContext::new(app, &store);
        for collector in &self.collectors {
            collector.boot(&cx).await?;
        }

        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct LogCapturePlan {
    capture: CaptureFlags,
    include_default_ignored: bool,
    ignored_targets: Vec<String>,
    primary_filter: Option<String>,
}

fn compute_log_capture_plan(
    settings: &ToolbarConfig,
    log_capture: LogCaptureRegistration,
) -> Option<LogCapturePlan> {
    let capture = CaptureFlags {
        messages: settings.capture_logs && log_capture.capture.messages,
        telemetry: log_capture.capture.telemetry,
        spans: log_capture
            .capture_spans_override
            .unwrap_or(settings.capture_spans && log_capture.capture.spans),
    };

    if !capture.any() {
        return None;
    }

    let primary_filter = log_capture
        .log_filter
        .or_else(|| settings.log_level.clone());

    Some(LogCapturePlan {
        capture,
        include_default_ignored: log_capture.include_default_ignored,
        ignored_targets: log_capture.ignored_targets,
        primary_filter,
    })
}

fn register_log_layer(
    app: &mut Registrar,
    store: &ToolbarStore,
    settings: &ToolbarConfig,
    log_capture: LogCaptureRegistration,
) {
    let Some(plan) = compute_log_capture_plan(settings, log_capture) else {
        return;
    };

    let mut layer = store
        .log_layer()
        .with_capture_messages(plan.capture.messages)
        .with_capture_telemetry(plan.capture.telemetry)
        .with_capture_spans(plan.capture.spans);
    if !plan.include_default_ignored {
        layer = layer.without_default_ignored_targets();
    }
    if !plan.ignored_targets.is_empty() {
        layer = layer.with_ignored_targets(plan.ignored_targets);
    }
    let fallback_level = app.config().logging.level.to_string();
    app.logging()
        .layer(layer.into_filtered_layer(plan.primary_filter.as_deref(), &fallback_level));
}

/// Populates the full application [`RouteTable`](laravel::routing::RouteTable) into Toolbar
/// so the Routes explorer displays every registered route and its middleware stack immediately,
/// even before requests hit them.
///
/// Safe to call when Toolbar is disabled (becomes a no-op).
pub async fn register_routes(app: &laravel::Application) {
    let routes = app.routes();
    app.scope(async || {
        if let Ok(store) = laravel::resolve::<ToolbarStore>().await {
            store.set_routes(routes);
        }
    })
    .await;
}

/// Returns a clone of the active [`RequestScope`], if called inside a profiled request.
///
/// Useful for propagating Toolbar profiling across `tokio::spawn` or `laravel::task::spawn`
/// via [`RequestScope::run`] or [`in_current_request`].
pub fn current_scope() -> Option<RequestScope> {
    active_scope(None)
}

/// Wraps `future` so telemetry recorded inside a spawned task flows into the caller's active
/// Toolbar request. If called outside a profiled request, `future` runs unchanged.
pub fn in_current_request<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let scope = active_scope(None);
    async move {
        if let Some(scope) = scope {
            scope.run(future).await
        } else {
            future.await
        }
    }
}

/// Records a raw JSON entry under `key` for custom [`Collector`] tabs.
///
/// Serialization is skipped completely when no request is being profiled, and runs without
/// holding the request buffer lock so re-entrant logging inside `Serialize` never deadlocks.
pub fn record<T: Serialize>(key: &'static str, value: T) {
    let Some(scope) = active_scope(None) else {
        return;
    };
    match serde_json::to_value(value) {
        Ok(json) => scope.record_entry(key, json),
        Err(err) => tracing::debug!(key, error = %err, "failed to serialize toolbar entry"),
    }
}

/// Records a strongly typed [`Entry`] for custom [`Collector`] tabs with zero JSON round-trip.
///
/// Safe to call from sync or async code; does nothing outside a profiled request.
pub fn record_typed<E: Entry>(entry: E) {
    if let Some(scope) = active_scope(None) {
        scope.record_typed(entry);
    }
}

struct SpanGuard {
    scope: Option<RequestScope>,
    label: Option<String>,
    started: Instant,
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if let (Some(scope), Some(label)) = (self.scope.take(), self.label.take()) {
            scope.record_span(label, self.started, self.started.elapsed());
        }
    }
}

/// Times an async operation and records it as a named span in the Timeline tab,
/// even if the future is cancelled or panics.
pub async fn measure<F, T>(label: impl Into<String>, future: F) -> T
where
    F: Future<Output = T>,
{
    let scope = active_scope(None);
    let _guard = scope.map(|scope| SpanGuard {
        scope: Some(scope),
        label: Some(label.into()),
        started: Instant::now(),
    });
    future.await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_from_pairs(pairs: &[(&str, &str)]) -> ToolbarConfig {
        let mut env = Env::default();
        env.set(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        );
        ToolbarConfig::from_env(&env)
    }

    fn plan_for_provider(
        provider: &ToolbarServiceProvider,
        settings: &ToolbarConfig,
    ) -> Option<LogCapturePlan> {
        let mut reg = LogCaptureRegistration::new();
        for collector in &provider.collectors {
            match collector.id().as_ref() {
                "timeline" => reg.capture.spans = true,
                "cache" | "http_client" | "mail" | "views" => reg.capture.telemetry = true,
                "messages" => reg.capture.messages = true,
                _ => {}
            }
        }
        compute_log_capture_plan(settings, reg)
    }

    #[test]
    fn compute_log_capture_plan_handles_env_and_collector_combinations() {
        let default_cfg = config_from_pairs(&[]);

        // 1. Default provider enables messages, telemetry, and spans.
        let default_plan = plan_for_provider(&ToolbarServiceProvider::default(), &default_cfg)
            .expect("default plan");
        assert!(default_plan.capture.messages);
        assert!(default_plan.capture.telemetry);
        assert!(default_plan.capture.spans);

        // 2. TOOLBAR_CAPTURE_LOGS=false disables messages while preserving telemetry & spans.
        let no_logs_cfg = config_from_pairs(&[("TOOLBAR_CAPTURE_LOGS", "false")]);
        let no_logs_plan = plan_for_provider(&ToolbarServiceProvider::default(), &no_logs_cfg)
            .expect("telemetry and spans still active");
        assert!(!no_logs_plan.capture.messages);
        assert!(no_logs_plan.capture.telemetry);
        assert!(no_logs_plan.capture.spans);

        // 3. CacheCollector-only enables telemetry only.
        let cache_only = ToolbarServiceProvider::empty().with_collector(CacheCollector::new());
        let cache_plan = plan_for_provider(&cache_only, &default_cfg).expect("cache telemetry");
        assert!(!cache_plan.capture.messages);
        assert!(cache_plan.capture.telemetry);
        assert!(!cache_plan.capture.spans);

        // 4. MessagesCollector::without_tracing() disables messages while keeping spans/telemetry.
        let mut without_tracing_reg = LogCaptureRegistration::new();
        without_tracing_reg.capture.messages = false;
        without_tracing_reg.capture.telemetry = true;
        without_tracing_reg.capture.spans = true;
        let without_tracing_plan =
            compute_log_capture_plan(&default_cfg, without_tracing_reg).expect("plan");
        assert!(!without_tracing_plan.capture.messages);
        assert!(without_tracing_plan.capture.telemetry);
        assert!(without_tracing_plan.capture.spans);

        // And MessagesCollector::without_tracing() alone skips layer registration entirely.
        assert_eq!(
            compute_log_capture_plan(&default_cfg, LogCaptureRegistration::new()),
            None
        );

        // 5. MessagesCollector::with_capture_spans(false) overrides TOOLBAR_CAPTURE_SPANS=true.
        let mut spans_override_reg = LogCaptureRegistration::new();
        spans_override_reg.capture.messages = true;
        spans_override_reg.capture.spans = true;
        spans_override_reg.capture_spans_override = Some(false);
        let spans_override_plan =
            compute_log_capture_plan(&default_cfg, spans_override_reg).expect("plan");
        assert!(spans_override_plan.capture.messages);
        assert!(!spans_override_plan.capture.spans);

        // 6. TOOLBAR_CAPTURE_SPANS=false disables spans while keeping messages and telemetry.
        let no_spans_cfg = config_from_pairs(&[("TOOLBAR_CAPTURE_SPANS", "false")]);
        let no_spans_plan = plan_for_provider(&ToolbarServiceProvider::default(), &no_spans_cfg)
            .expect("messages and telemetry still active");
        assert!(no_spans_plan.capture.messages);
        assert!(no_spans_plan.capture.telemetry);
        assert!(!no_spans_plan.capture.spans);

        // 7. ToolbarServiceProvider::empty() registers no log layer at all.
        assert_eq!(
            plan_for_provider(&ToolbarServiceProvider::empty(), &default_cfg),
            None
        );
    }
}
