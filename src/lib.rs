#![cfg_attr(docsrs, feature(doc_cfg))]
//! Extensible developer inspector toolbar for `laravel-rust`.
//!
//! `laravel-rust-lens` injects a collapsible, Shadow-DOM-isolated developer toolbar
//! into local HTML pages and records SQL queries (with the `database` feature), route metadata,
//! Inertia components, redacted request/response headers, messages, timing spans, and custom
//! [`Collector`] tabs.
//!
//! # Quick start
//!
//! Register [`LensServiceProvider`] on your `laravel-rust` application:
//!
//! ```no_run
//! use laravel::Application;
//! use laravel_rust_lens::LensServiceProvider;
//!
//! let _app = Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(LensServiceProvider::default());
//!     })
//!     .create();
//! ```
//!
//! When disabled (`APP_DEBUG=false`, `APP_ENV != local`, or `LENS_ENABLED=false`), the
//! provider registers no middleware, routes, or assets.
//!
//! # Recording telemetry
//!
//! Standard `tracing` logs (`tracing::info!`, `tracing::warn!`, `tracing::error!`,
//! `tracing::debug!`, plus `log`-bridged records and reported framework errors) emitted during a
//! request are captured automatically into the Messages tab via `laravel-rust`'s
//! `Registrar::logging()` pipeline.
//!
//! For toolbar-only messages (that do not write to stdout or log files), timing spans, or custom
//! collector data, use [`debug`], [`info`], [`warn`], [`error`], [`measure`], [`record`], and
//! [`record_typed`] from any handler or service. Outside a profiled request they are
//! zero-overhead no-ops.
//!
//! When spawning background tasks during a request (`tokio::spawn`, `laravel::task::spawn`),
//! wrap the spawned future with [`in_current_request`] so telemetry and queries recorded inside
//! the task attach to the originating request.
//!
//! # Feature flags
//!
//! - `database` — enables `QueriesCollector` and SQL query capture via `laravel-rust/database`
//!   (combine with your app's driver feature, or enable `database-sqlite`, `database-postgres`,
//!   or `database-mysql`).

mod collector;
mod config;
mod logging;
mod middleware;
mod routes;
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
pub use crate::collector::QueriesCollector;
pub use crate::collector::{
    Badge, BadgeTone, BootContext, CollectContext, Collector, CollectorOutput, Entry,
    MessagesCollector, RegisterContext, RequestHeadersCollector, RequestSnapshot, RouteCollector,
    TimelineCollector,
};
pub use crate::config::LensConfig;
pub use crate::logging::LensLogLayer;
pub use crate::store::{
    Authorizer, CapturedBinding, CapturedQuery, CollectorBadgeSummary, LensMessage, LensStore,
    MessageLevel, RequestProfile, RequestScope, RequestSummary, RequestSummaryItem, TimelineSpan,
};

use crate::collector::{DynCollector, default_collectors};
use crate::middleware::LensMiddleware;
use crate::store::{active_scope, default_authorizer};

/// Service provider that wires the Lens store, middleware, routes,
/// embedded UI asset, and registered [`Collector`] hooks into a `laravel-rust` app.
pub struct LensServiceProvider {
    collectors: Vec<Arc<dyn DynCollector>>,
    authorizer: Option<Authorizer>,
    redacted_headers: Vec<String>,
}

impl fmt::Debug for LensServiceProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<_> = self.collectors.iter().map(|c| c.id()).collect();
        f.debug_struct("LensServiceProvider")
            .field("collectors", &ids)
            .field("custom_authorizer", &self.authorizer.is_some())
            .field("redacted_headers", &self.redacted_headers)
            .finish()
    }
}

impl Default for LensServiceProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl LensServiceProvider {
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

    /// Sets a custom authorization predicate for Lens JSON endpoints.
    ///
    /// By default, only loopback hosts (`localhost`, `127.0.0.1`, `[::1]`) and the
    /// host from `APP_URL` are permitted.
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

impl ServiceProvider for LensServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(LensConfig::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        let settings = app.config().section::<LensConfig>().clone();
        if !settings.is_enabled(app.config()) {
            return;
        }

        let authorizer = self
            .authorizer
            .clone()
            .unwrap_or_else(|| default_authorizer(settings.app_host.clone()));

        let store = Arc::new(LensStore::new(
            settings.max_requests,
            settings.max_entries_per_request,
            self.collectors.clone(),
            authorizer,
        ));
        app.instance_as::<LensStore>(Arc::clone(&store));

        let mut extra_scripts = Vec::new();
        for collector in &self.collectors {
            let mut cx = RegisterContext::new(app, Arc::clone(&store), &mut extra_scripts);
            collector.register(&mut cx);
        }

        let mut redacted = settings.redacted_headers;
        redacted.extend(self.redacted_headers.iter().cloned());

        let mw = LensMiddleware::new(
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

        app.routing()
            .assets("lens", laravel::embed!("resources/assets"))
            .routes(move |route| {
                route.get(&list_path, routes::index);
                route.get(&show_path, routes::show);
                route.delete(&list_path, routes::clear);
            });
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        let Ok(store) = app.resolve::<LensStore>().await else {
            return Ok(());
        };

        if !app.config().app.env.is_local() {
            tracing::warn!(
                env = ?app.config().app.env,
                "laravel-rust-lens is enabled outside the local environment"
            );
        }

        let cx = BootContext::new(app, &store);
        for collector in &self.collectors {
            collector.boot(&cx).await?;
        }

        Ok(())
    }
}

/// Returns a clone of the active [`RequestScope`], if called inside a profiled request.
///
/// Useful for propagating Lens profiling across `tokio::spawn` or `laravel::task::spawn`
/// via [`RequestScope::run`] or [`in_current_request`].
pub fn current_scope() -> Option<RequestScope> {
    active_scope(None)
}

/// Wraps `future` so telemetry recorded inside a spawned task flows into the caller's active
/// Lens request. If called outside a profiled request, `future` runs unchanged.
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

/// Logs a debug message to the current request's Messages tab without writing to log channels.
///
/// Safe to call from sync or async code; does nothing outside a profiled request.
pub fn debug(message: impl Into<String>) {
    if let Some(scope) = active_scope(None) {
        scope.record_message(MessageLevel::Debug, message);
    }
}

/// Logs an info message to the current request's Messages tab without writing to log channels.
///
/// Safe to call from sync or async code; does nothing outside a profiled request.
pub fn info(message: impl Into<String>) {
    if let Some(scope) = active_scope(None) {
        scope.record_message(MessageLevel::Info, message);
    }
}

/// Logs a warning message to the current request's Messages tab without writing to log channels.
///
/// Safe to call from sync or async code; does nothing outside a profiled request.
pub fn warn(message: impl Into<String>) {
    if let Some(scope) = active_scope(None) {
        scope.record_message(MessageLevel::Warn, message);
    }
}

/// Logs an error message to the current request's Messages tab without writing to log channels.
///
/// Safe to call from sync or async code; does nothing outside a profiled request.
pub fn error(message: impl Into<String>) {
    if let Some(scope) = active_scope(None) {
        scope.record_message(MessageLevel::Error, message);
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
        Err(err) => tracing::debug!(key, error = %err, "failed to serialize lens entry"),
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
