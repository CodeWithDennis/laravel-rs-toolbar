use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use laravel::axum::http::response::Parts;
use laravel::container::{Container, Registrar};
#[cfg(feature = "database")]
use laravel::db::DatabaseManager;
use laravel::http::Request;
use serde::Serialize;
use serde_json::{Value, json};
use tracing_subscriber::Layer as _;

use crate::config::LensConfig;
use crate::logging::{LensLogLayer, build_env_filter};
use crate::store::{
    CapturedQuery, LensMessage, LensStore, MessageLevel, RequestScope, RequestSummary,
    TimelineSpan, round_ms,
};

/// Visual tone for a [`Collector`] tab badge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum BadgeTone {
    /// Neutral counter pill.
    #[default]
    Default,
    /// Informational accent.
    Info,
    /// Warning highlight (e.g. duplicate queries or warning messages).
    Warning,
    /// Error highlight (e.g. error messages or exceptions).
    Danger,
}

/// Numeric badge and tone displayed next to a collector's tab label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Badge {
    /// Numeric value shown inside the badge.
    pub count: usize,
    /// Semantic tone styling the badge.
    pub tone: BadgeTone,
}

impl Badge {
    /// Creates a neutral badge with `count`.
    #[must_use]
    pub const fn new(count: usize) -> Self {
        Self {
            count,
            tone: BadgeTone::Default,
        }
    }

    /// Sets the visual [`BadgeTone`].
    #[must_use]
    pub const fn with_tone(mut self, tone: BadgeTone) -> Self {
        self.tone = tone;
        self
    }
}

impl From<usize> for Badge {
    fn from(count: usize) -> Self {
        Self::new(count)
    }
}

/// Marker trait for typed per-request entries recorded via [`crate::record_typed`].
pub trait Entry: Serialize + Send + Sync + 'static {}

impl<T: Serialize + Send + Sync + 'static> Entry for T {}

/// Context passed to [`Collector::register`] while the application is registering providers.
#[non_exhaustive]
pub struct RegisterContext<'a> {
    registrar: &'a mut Registrar,
    store: Arc<LensStore>,
    scripts: &'a mut Vec<String>,
}

impl fmt::Debug for RegisterContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisterContext")
            .field("scripts", &self.scripts)
            .finish_non_exhaustive()
    }
}

impl<'a> RegisterContext<'a> {
    pub(crate) fn new(
        registrar: &'a mut Registrar,
        store: Arc<LensStore>,
        scripts: &'a mut Vec<String>,
    ) -> Self {
        Self {
            registrar,
            store,
            scripts,
        }
    }

    /// Accesses the framework [`Registrar`] to attach event listeners, error reporters,
    /// middleware, routes, or embedded assets.
    pub fn registrar(&mut self) -> &mut Registrar {
        self.registrar
    }

    /// Returns the shared [`LensStore`] for callbacks registered during setup.
    pub fn store(&self) -> &Arc<LensStore> {
        &self.store
    }

    /// Registers an additional JavaScript asset URL injected after the core Lens script.
    pub fn add_script(&mut self, url: impl Into<String>) {
        self.scripts.push(url.into());
    }
}

/// Context passed to [`Collector::boot`] after all providers have registered.
#[non_exhaustive]
pub struct BootContext<'a> {
    container: &'a Container,
    store: &'a Arc<LensStore>,
}

impl fmt::Debug for BootContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootContext").finish_non_exhaustive()
    }
}

impl<'a> BootContext<'a> {
    pub(crate) fn new(container: &'a Container, store: &'a Arc<LensStore>) -> Self {
        Self { container, store }
    }

    /// Returns the booted application [`Container`].
    pub fn container(&self) -> &Container {
        self.container
    }

    /// Returns the shared [`LensStore`].
    pub fn store(&self) -> &Arc<LensStore> {
        self.store
    }
}

/// Read-only request telemetry captured for a completed HTTP request.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RequestSnapshot {
    /// Core HTTP summary fields shared with [`crate::RequestProfile`].
    pub summary: RequestSummary,
    /// Matched route URI pattern, if any.
    pub route_uri: Option<String>,
    /// Matched route handler symbol, if any.
    pub route_handler: Option<String>,
    /// Matched route parameters.
    pub route_params: Vec<(String, String)>,
    /// Redacted request headers (preserving repeated header names).
    pub request_headers: BTreeMap<String, Vec<String>>,
    /// Redacted response headers (preserving repeated header names).
    pub response_headers: BTreeMap<String, Vec<String>>,
    /// Executed SQL queries captured during the request.
    pub queries: Vec<CapturedQuery>,
    /// Messages captured from `tracing` / `laravel-rust` logging or recorded via
    /// [`crate::debug`], [`crate::info`], [`crate::warn`], or [`crate::error`].
    pub messages: Vec<LensMessage>,
    /// Timed spans recorded via [`crate::measure`].
    pub spans: Vec<TimelineSpan>,
    /// Queries dropped after reaching `max_entries_per_request`.
    pub truncated_queries: usize,
    /// Messages dropped after reaching `max_entries_per_request`.
    pub truncated_messages: usize,
    /// Spans dropped after reaching `max_entries_per_request`.
    pub truncated_spans: usize,
    /// Custom raw or typed entries dropped after reaching `max_entries_per_request`.
    pub truncated_entries: usize,
    pub(crate) raw_entries: HashMap<&'static str, Vec<Value>>,
    pub(crate) typed_entries: HashMap<TypeId, Vec<Box<dyn Any + Send + Sync>>>,
}

impl RequestSnapshot {
    /// Appends a raw JSON entry under `key` (useful in unit tests for custom collectors).
    #[must_use]
    pub fn with_entry(mut self, key: &'static str, value: Value) -> Self {
        self.raw_entries.entry(key).or_default().push(value);
        self
    }

    /// Appends a typed [`Entry`] (useful in unit tests for custom collectors).
    #[must_use]
    pub fn with_typed_entry<E: Entry>(mut self, entry: E) -> Self {
        self.typed_entries
            .entry(TypeId::of::<E>())
            .or_default()
            .push(Box::new(entry));
        self
    }

    /// Returns raw JSON entries recorded under `key` via [`crate::record`].
    pub fn raw_entries(&self, key: &str) -> &[Value] {
        self.raw_entries.get(key).map_or(&[], Vec::as_slice)
    }

    /// Iterates over typed entries recorded via [`crate::record_typed`].
    pub fn entries<E: Entry>(&self) -> impl Iterator<Item = &E> {
        self.typed_entries
            .get(&TypeId::of::<E>())
            .into_iter()
            .flat_map(|items| items.iter().filter_map(|item| item.downcast_ref::<E>()))
    }

    /// Total time spent executing captured SQL queries, in milliseconds.
    pub fn total_query_ms(&self) -> f64 {
        round_ms(
            self.queries
                .iter()
                .map(|q| q.elapsed.as_secs_f64() * 1000.0)
                .sum(),
        )
    }
}

/// Context passed to [`Collector::badge`] and [`Collector::collect`].
#[derive(Debug)]
#[non_exhaustive]
pub struct CollectContext<'a> {
    snapshot: &'a RequestSnapshot,
}

impl<'a> CollectContext<'a> {
    /// Wraps a [`RequestSnapshot`] for collecting or testing a [`Collector`].
    #[must_use]
    pub const fn new(snapshot: &'a RequestSnapshot) -> Self {
        Self { snapshot }
    }

    /// Returns the underlying [`RequestSnapshot`].
    pub const fn snapshot(&self) -> &RequestSnapshot {
        self.snapshot
    }

    /// Iterates over typed entries recorded via [`crate::record_typed`].
    pub fn entries<E: Entry>(&self) -> impl Iterator<Item = &E> {
        self.snapshot.entries::<E>()
    }

    /// Returns raw JSON entries recorded under `key` via [`crate::record`].
    pub fn raw_entries(&self, key: &str) -> &[Value] {
        self.snapshot.raw_entries(key)
    }

    /// Returns the number of custom entries dropped after reaching `max_entries_per_request`.
    pub const fn truncated_entries(&self) -> usize {
        self.snapshot.truncated_entries
    }
}

/// Serialized output of a single [`Collector`] tab.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CollectorOutput {
    /// Unique collector identifier.
    pub id: Cow<'static, str>,
    /// Tab display label.
    pub label: Cow<'static, str>,
    /// Optional numeric badge and tone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge: Option<Badge>,
    /// Collector JSON payload rendered in the Lens panel.
    pub data: Value,
}

/// Extension point for adding custom tabs, listeners, and request hooks to the Lens.
pub trait Collector: Send + Sync + 'static {
    /// Unique tab identifier (e.g. `"queries"`, `"cache"`).
    fn id(&self) -> Cow<'static, str>;

    /// Display label rendered in the Lens tab strip.
    fn label(&self) -> Cow<'static, str>;

    /// Optional register-phase hook with access to [`Registrar`] (events, errors, routes, scripts).
    fn register(&self, _cx: &mut RegisterContext<'_>) {}

    /// Optional async boot hook with access to the booted [`Container`].
    fn boot(&self, _cx: &BootContext<'_>) -> impl Future<Output = laravel::Result<()>> + Send {
        async { Ok(()) }
    }

    /// Optional hook invoked immediately before a profiled request runs.
    fn on_request(&self, _request: &Request, _scope: &RequestScope) {}

    /// Optional async hook invoked inside the request context after the handler responds.
    fn on_response(
        &self,
        _parts: &Parts,
        _scope: &RequestScope,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Optional badge displayed beside the tab label.
    fn badge(&self, _cx: &CollectContext<'_>) -> Option<Badge> {
        None
    }

    /// Collects structured JSON data rendered by the Lens UI.
    fn collect(&self, cx: &CollectContext<'_>) -> Value;
}

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) trait DynCollector: Send + Sync + 'static {
    fn id(&self) -> Cow<'static, str>;
    fn label(&self) -> Cow<'static, str>;
    fn register(&self, cx: &mut RegisterContext<'_>);
    fn boot<'a>(&'a self, cx: &'a BootContext<'a>) -> BoxFuture<'a, laravel::Result<()>>;
    fn on_request(&self, request: &Request, scope: &RequestScope);
    fn on_response<'a>(&'a self, parts: &'a Parts, scope: &'a RequestScope) -> BoxFuture<'a, ()>;
    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge>;
    fn collect(&self, cx: &CollectContext<'_>) -> Value;
}

impl<C: Collector> DynCollector for C {
    fn id(&self) -> Cow<'static, str> {
        Collector::id(self)
    }

    fn label(&self) -> Cow<'static, str> {
        Collector::label(self)
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        Collector::register(self, cx);
    }

    fn boot<'a>(&'a self, cx: &'a BootContext<'a>) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(Collector::boot(self, cx))
    }

    fn on_request(&self, request: &Request, scope: &RequestScope) {
        Collector::on_request(self, request, scope);
    }

    fn on_response<'a>(&'a self, parts: &'a Parts, scope: &'a RequestScope) -> BoxFuture<'a, ()> {
        Box::pin(Collector::on_response(self, parts, scope))
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        Collector::badge(self, cx)
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        Collector::collect(self, cx)
    }
}

/// Built-in collector for executed SQL queries, exact duplicates, and similar statements.
#[cfg(feature = "database")]
#[cfg_attr(docsrs, doc(cfg(feature = "database")))]
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct QueriesCollector;

#[cfg(feature = "database")]
impl QueriesCollector {
    /// Tab identifier (`"queries"`).
    pub const ID: &'static str = "queries";

    /// Creates a new [`QueriesCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "database")]
impl Collector for QueriesCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Queries")
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let queries = &cx.snapshot().queries;
        let (duplicates, _) = analyze_query_duplicates(queries);
        let tone = if duplicates > 0 {
            BadgeTone::Warning
        } else {
            BadgeTone::Default
        };
        Some(Badge::new(queries.len()).with_tone(tone))
    }

    async fn boot(&self, cx: &BootContext<'_>) -> laravel::Result<()> {
        if let Ok(db) = cx.container().resolve::<DatabaseManager>().await {
            let store = Arc::clone(cx.store());
            db.listen(move |query| {
                store.record_query(query);
            });
        }
        Ok(())
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let (duplicate_count, similar_count) = analyze_query_duplicates(&snapshot.queries);
        json!({
            "count": snapshot.queries.len(),
            "duplicate_count": duplicate_count,
            "similar_count": similar_count,
            "total_ms": snapshot.total_query_ms(),
            "truncated_count": snapshot.truncated_queries,
            "statements": snapshot.queries,
        })
    }
}

/// Built-in collector for matched route metadata and Inertia component info.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RouteCollector;

impl RouteCollector {
    /// Tab identifier (`"route"`).
    pub const ID: &'static str = "route";

    /// Creates a new [`RouteCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for RouteCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Route")
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "method": snapshot.summary.method,
            "path": snapshot.summary.path,
            "query_string": snapshot.summary.query_string,
            "status": snapshot.summary.status,
            "uri": snapshot.route_uri,
            "handler": snapshot.route_handler,
            "params": snapshot.route_params,
            "is_inertia": snapshot.summary.is_inertia,
            "inertia_component": snapshot.summary.inertia_component,
        })
    }
}

/// Built-in collector for redacted request and response headers.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RequestHeadersCollector;

impl RequestHeadersCollector {
    /// Tab identifier (`"request"`).
    pub const ID: &'static str = "request";

    /// Creates a new [`RequestHeadersCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for RequestHeadersCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Request")
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "request_headers": snapshot.request_headers,
            "response_headers": snapshot.response_headers,
        })
    }
}

/// Built-in collector for messages captured from `laravel-rust`'s `tracing` logging
/// pipeline as well as manual [`crate::debug`], [`crate::info`], [`crate::warn`], and
/// [`crate::error`] calls.
#[derive(Debug)]
#[non_exhaustive]
pub struct MessagesCollector {
    capture_tracing: bool,
    log_filter: Option<String>,
    ignored_targets: Vec<String>,
    include_default_ignored: bool,
}

impl Default for MessagesCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl MessagesCollector {
    /// Tab identifier (`"messages"`).
    pub const ID: &'static str = "messages";

    /// Creates a new [`MessagesCollector`] with automatic `tracing` log capture enabled.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            capture_tracing: true,
            log_filter: None,
            ignored_targets: Vec::new(),
            include_default_ignored: true,
        }
    }

    /// Disables automatic interception of `laravel-rust`'s `tracing` logging pipeline.
    ///
    /// Manual [`crate::debug`], [`crate::info`], [`crate::warn`], and [`crate::error`] calls
    /// are still collected.
    #[must_use]
    pub const fn without_tracing(mut self) -> Self {
        self.capture_tracing = false;
        self
    }

    /// Overrides the `tracing` level or filter directive used by Lens (e.g. `"debug"` or
    /// `"info,app=debug"`). Takes precedence over `LENS_LOG_LEVEL` and the application's
    /// `LOG_LEVEL` / `RUST_LOG`.
    #[must_use]
    pub fn with_log_filter(mut self, filter: impl Into<String>) -> Self {
        let trimmed = filter.into().trim().to_owned();
        if !trimmed.is_empty() {
            self.log_filter = Some(trimmed);
        }
        self
    }

    /// Adds target prefixes (matched on `::` boundaries) to ignore when capturing `tracing` logs.
    #[must_use]
    pub fn with_ignored_targets<I, S>(mut self, targets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ignored_targets.extend(
            targets
                .into_iter()
                .map(|t| t.into().trim().to_owned())
                .filter(|t| !t.is_empty()),
        );
        self
    }

    /// Disables the built-in noisy target exclusions (`sqlx::query` and transport debug logs).
    ///
    /// Events from `laravel_rust_lens` itself are always ignored.
    #[must_use]
    pub const fn without_default_ignored_targets(mut self) -> Self {
        self.include_default_ignored = false;
        self
    }
}

impl Collector for MessagesCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Messages")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        let (capture_logs, env_log_level, app_log_level) = {
            let config = cx.registrar().config();
            let settings = config.section::<LensConfig>();
            (
                settings.capture_logs,
                settings.log_level.clone(),
                config.logging.level.as_str().to_owned(),
            )
        };

        if !self.capture_tracing || !capture_logs {
            return;
        }

        let primary = self.log_filter.as_deref().or(env_log_level.as_deref());
        let filter = build_env_filter(primary, &app_log_level);

        let mut layer = LensLogLayer::for_store(cx.store());
        if !self.include_default_ignored {
            layer = layer.without_default_ignored_targets();
        }
        if !self.ignored_targets.is_empty() {
            layer = layer.with_ignored_targets(self.ignored_targets.iter().cloned());
        }

        cx.registrar().logging().layer(layer.with_filter(filter));
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let messages = &cx.snapshot().messages;
        let tone = if messages.iter().any(|m| m.level == MessageLevel::Error) {
            BadgeTone::Danger
        } else if messages.iter().any(|m| m.level == MessageLevel::Warn) {
            BadgeTone::Warning
        } else {
            BadgeTone::Default
        };
        Some(Badge::new(messages.len()).with_tone(tone))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "items": snapshot.messages,
            "truncated_count": snapshot.truncated_messages,
        })
    }
}

/// Built-in collector for request duration breakdown and named [`crate::measure`] spans.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct TimelineCollector;

impl TimelineCollector {
    /// Tab identifier (`"timeline"`).
    pub const ID: &'static str = "timeline";

    /// Creates a new [`TimelineCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for TimelineCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Timeline")
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let count = cx.snapshot().spans.len();
        (count > 0).then(|| Badge::new(count).with_tone(BadgeTone::Info))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let total_ms = round_ms(snapshot.summary.duration.as_secs_f64() * 1000.0);
        let sql_ms = snapshot.total_query_ms();
        let sql_wall_ms = merged_query_wall_ms(&snapshot.queries);
        let app_ms = round_ms((total_ms - sql_wall_ms).max(0.0));
        json!({
            "total_ms": total_ms,
            "app_ms": app_ms,
            "sql_ms": sql_ms,
            "query_count": snapshot.queries.len(),
            "truncated_count": snapshot.truncated_spans,
            "spans": snapshot.spans,
        })
    }
}

fn merged_query_wall_ms(queries: &[CapturedQuery]) -> f64 {
    if queries.is_empty() {
        return 0.0;
    }
    let mut intervals: Vec<(f64, f64)> = queries
        .iter()
        .map(|q| {
            let start = q.offset.as_secs_f64() * 1000.0;
            let end = start + q.elapsed.as_secs_f64() * 1000.0;
            (start, end)
        })
        .collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut total = 0.0;
    let mut cur = intervals[0];
    for (start, end) in intervals.into_iter().skip(1) {
        if start <= cur.1 {
            cur.1 = cur.1.max(end);
        } else {
            total += cur.1 - cur.0;
            cur = (start, end);
        }
    }
    total += cur.1 - cur.0;
    round_ms(total)
}

pub(crate) fn default_collectors() -> Vec<Arc<dyn DynCollector>> {
    vec![
        #[cfg(feature = "database")]
        Arc::new(QueriesCollector),
        Arc::new(RouteCollector),
        Arc::new(RequestHeadersCollector),
        Arc::new(MessagesCollector::new()),
        Arc::new(TimelineCollector),
    ]
}

#[cfg(feature = "database")]
pub(crate) fn analyze_query_duplicates(queries: &[CapturedQuery]) -> (usize, usize) {
    let mut exact: HashMap<(&str, Vec<&str>), usize> = HashMap::with_capacity(queries.len());
    let mut by_sql: HashMap<&str, usize> = HashMap::with_capacity(queries.len());

    for query in queries {
        *by_sql.entry(query.sql.as_str()).or_insert(0) += 1;
        if let Some(bindings) = query
            .bindings
            .iter()
            .map(|b| b.value.as_deref())
            .collect::<Option<Vec<&str>>>()
        {
            *exact.entry((query.sql.as_str(), bindings)).or_insert(0) += 1;
        }
    }

    let duplicate_count = exact.values().filter(|&&c| c > 1).map(|&c| c - 1).sum();
    let similar_total: usize = by_sql.values().filter(|&&c| c > 1).map(|&c| c - 1).sum();
    (
        duplicate_count,
        similar_total.saturating_sub(duplicate_count),
    )
}

#[cfg(all(test, feature = "database"))]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::CapturedBinding;

    fn sample_query(sql: &str, binding: Option<&str>) -> CapturedQuery {
        CapturedQuery::new("sqlite", "sqlite", sql, Duration::from_millis(1))
            .with_bindings(
                binding.map_or_default(|v| vec![CapturedBinding::new("i64", Some(v.to_owned()))]),
            )
            .with_location("test.rs:1")
    }

    #[test]
    fn distinguishes_exact_duplicate_similar_and_opaque_bindings() {
        let queries = [
            sample_query("select * from users where id = ?", Some("1")),
            sample_query("select * from users where id = ?", Some("1")),
            sample_query("select * from users where id = ?", Some("2")),
        ];
        // Opaque-binding queries (value: None) must count as similar, never exact duplicate.
        let mut opaque_q = CapturedQuery::new(
            "sqlite",
            "sqlite",
            "select * from posts where id = ?",
            Duration::from_millis(1),
        )
        .with_bindings(vec![CapturedBinding::new("Option<i64>", None)]);
        let opaque_queries = [opaque_q.clone(), {
            opaque_q.elapsed = Duration::from_millis(2);
            opaque_q
        }];
        assert_eq!(analyze_query_duplicates(&queries), (1, 1));
        assert_eq!(analyze_query_duplicates(&opaque_queries), (0, 1));
    }
}
