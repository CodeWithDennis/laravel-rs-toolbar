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
    /// Messages captured from `tracing` / `laravel-rust` logging during the request.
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

/// Built-in collector for messages captured from `laravel-rust`'s `tracing` logging pipeline.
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

    /// Disables automatic registration on `laravel-rust`'s `Registrar::logging()` pipeline.
    ///
    /// Useful when attaching [`LensStore::log_layer`] to a custom `tracing_subscriber` manually.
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

/// Built-in collector for the chronological request waterfall (SQL queries,
/// named [`crate::measure`] spans, and logged messages) and duration breakdown.
///
/// [`Collector::badge`] continues to report the count of custom [`crate::measure`]
/// spans when non-zero for backwards compatibility.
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
        let (unclamped_sql_wall, clamped_sql_wall) =
            merged_query_wall_durations(&snapshot.queries, snapshot.summary.duration);
        let sql_wall_ms = round_ms(unclamped_sql_wall.as_secs_f64() * 1000.0);
        let app_ms = round_ms(
            snapshot
                .summary
                .duration
                .saturating_sub(clamped_sql_wall)
                .as_secs_f64()
                * 1000.0,
        );
        let events = build_timeline_events(snapshot);
        json!({
            "total_ms": total_ms,
            "app_ms": app_ms,
            "sql_ms": sql_ms,
            "sql_wall_ms": sql_wall_ms,
            "query_count": snapshot.queries.len(),
            "truncated_count": snapshot.truncated_spans,
            "truncated_queries": snapshot.truncated_queries,
            "truncated_messages": snapshot.truncated_messages,
            "spans": snapshot.spans,
            "events": events,
        })
    }
}

const TIMELINE_LABEL_MAX_CHARS: usize = 256;
const TIMELINE_SQL_PREVIEW_MAX_CHARS: usize = 512;
const SQL_SUMMARY_MAX_CHARS: usize = 56;
const SQL_TOKEN_SCAN_LIMIT: usize = 1024;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum TimelineEvent {
    Span {
        order: usize,
        depth: usize,
        span_index: usize,
        label: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
    Query {
        order: usize,
        depth: usize,
        query_index: usize,
        op: &'static str,
        label: String,
        sql: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
        connection: String,
        driver: String,
        location: String,
        bindings_count: usize,
        duplicate: bool,
        repeat_count: usize,
        parallel: bool,
        joined_transaction: bool,
        read: bool,
    },
    Message {
        order: usize,
        depth: usize,
        message_index: usize,
        level: MessageLevel,
        label: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
}

enum RawTimelinePayload<'a> {
    Span {
        index: usize,
        span: &'a TimelineSpan,
    },
    Query {
        index: usize,
        query: &'a CapturedQuery,
        duplicate: bool,
        repeat_count: usize,
        parallel: bool,
    },
    Message {
        index: usize,
        message: &'a LensMessage,
    },
}

struct RawTimelineItem<'a> {
    start: std::time::Duration,
    end: std::time::Duration,
    duration: std::time::Duration,
    kind_rank: u8,
    source_index: usize,
    payload: RawTimelinePayload<'a>,
}

fn collect_raw_timeline_items(snapshot: &RequestSnapshot) -> Vec<RawTimelineItem<'_>> {
    let (dup_flags, repeat_counts) = query_timeline_flags(&snapshot.queries);
    let parallel_flags = parallel_query_flags(&snapshot.queries);
    let mut items =
        Vec::with_capacity(snapshot.spans.len() + snapshot.queries.len() + snapshot.messages.len());

    for (idx, span) in snapshot.spans.iter().enumerate() {
        items.push(RawTimelineItem {
            start: span.start,
            end: span.start.saturating_add(span.duration),
            duration: span.duration,
            kind_rank: 0,
            source_index: idx,
            payload: RawTimelinePayload::Span { index: idx, span },
        });
    }

    for (idx, query) in snapshot.queries.iter().enumerate() {
        items.push(RawTimelineItem {
            start: query.offset,
            end: query.offset.saturating_add(query.elapsed),
            duration: query.elapsed,
            kind_rank: 1,
            source_index: idx,
            payload: RawTimelinePayload::Query {
                index: idx,
                query,
                duplicate: dup_flags.get(idx).copied().unwrap_or(false),
                repeat_count: repeat_counts.get(idx).copied().unwrap_or(1),
                parallel: parallel_flags.get(idx).copied().unwrap_or(false),
            },
        });
    }

    for (idx, msg) in snapshot.messages.iter().enumerate() {
        items.push(RawTimelineItem {
            start: msg.offset,
            end: msg.offset,
            duration: std::time::Duration::ZERO,
            kind_rank: 2,
            source_index: idx,
            payload: RawTimelinePayload::Message {
                index: idx,
                message: msg,
            },
        });
    }

    items.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.kind_rank.cmp(&b.kind_rank))
            .then_with(|| {
                if a.kind_rank == 0 {
                    // Outer spans drop after inner spans (LIFO), so on identical
                    // (start, duration) higher source_index is the enclosing span.
                    b.duration
                        .cmp(&a.duration)
                        .then_with(|| b.source_index.cmp(&a.source_index))
                } else {
                    a.source_index.cmp(&b.source_index)
                }
            })
    });

    items
}

fn build_timeline_events(snapshot: &RequestSnapshot) -> Vec<TimelineEvent> {
    let items = collect_raw_timeline_items(snapshot);
    let mut active_spans: Vec<(std::time::Duration, usize)> = Vec::new();
    let mut events = Vec::with_capacity(items.len());

    for (pos, item) in items.into_iter().enumerate() {
        // Evict only spans that finished at or before `item.start` so overlapping
        // or slightly overshooting events never destroy still-active ancestors.
        active_spans.retain(|&(span_end, _)| span_end > item.start);
        let depth = active_spans
            .iter()
            .rev()
            .find(|&&(span_end, _)| item.end <= span_end)
            .map_or(0, |&(_, parent_depth)| parent_depth + 1);

        let start_ms = round_ms(item.start.as_secs_f64() * 1000.0);
        let duration_ms = round_ms(item.duration.as_secs_f64() * 1000.0);
        let end_ms = round_ms(item.end.as_secs_f64() * 1000.0);
        let order = pos + 1;

        let event = match item.payload {
            RawTimelinePayload::Span { index, span } => {
                if !item.duration.is_zero() {
                    active_spans.push((item.end, depth));
                }
                TimelineEvent::Span {
                    order,
                    depth,
                    span_index: index,
                    label: compact_text(&span.label, TIMELINE_LABEL_MAX_CHARS),
                    start_ms,
                    duration_ms,
                    end_ms,
                }
            }
            RawTimelinePayload::Query {
                index,
                query,
                duplicate,
                repeat_count,
                parallel,
            } => {
                let (op, label) = summarize_sql(&query.sql);
                TimelineEvent::Query {
                    order,
                    depth,
                    query_index: index,
                    op,
                    label,
                    sql: compact_text(&query.sql, TIMELINE_SQL_PREVIEW_MAX_CHARS),
                    start_ms,
                    duration_ms,
                    end_ms,
                    connection: query.connection.clone(),
                    driver: query.driver.clone(),
                    location: query.location.clone(),
                    bindings_count: query.bindings.len(),
                    duplicate,
                    repeat_count,
                    parallel,
                    joined_transaction: query.joined_transaction,
                    read: query.read,
                }
            }
            RawTimelinePayload::Message { index, message } => TimelineEvent::Message {
                order,
                depth,
                message_index: index,
                level: message.level,
                label: compact_text(&message.message, TIMELINE_LABEL_MAX_CHARS),
                start_ms,
                duration_ms: 0.0,
                end_ms: start_ms,
            },
        };
        events.push(event);
    }

    events
}

fn exact_query_key(query: &CapturedQuery) -> Option<(&str, Vec<&str>)> {
    query
        .bindings
        .iter()
        .map(|b| b.value.as_deref())
        .collect::<Option<Vec<&str>>>()
        .map(|bindings| (query.sql.as_str(), bindings))
}

fn query_timeline_flags(queries: &[CapturedQuery]) -> (Vec<bool>, Vec<usize>) {
    enum Seen {
        Once(usize),
        Many,
    }

    let mut dup_flags = vec![false; queries.len()];
    let mut exact: HashMap<(&str, Vec<&str>), Seen> = HashMap::with_capacity(queries.len());
    let mut by_sql: HashMap<&str, usize> = HashMap::with_capacity(queries.len());

    for (idx, query) in queries.iter().enumerate() {
        *by_sql.entry(query.sql.as_str()).or_insert(0) += 1;
        if let Some(key) = exact_query_key(query) {
            match exact.get_mut(&key) {
                Some(entry) => {
                    if let Seen::Once(first_idx) = *entry {
                        dup_flags[first_idx] = true;
                        *entry = Seen::Many;
                    }
                    dup_flags[idx] = true;
                }
                None => {
                    exact.insert(key, Seen::Once(idx));
                }
            }
        }
    }

    let repeat_counts = queries
        .iter()
        .map(|q| by_sql.get(q.sql.as_str()).copied().unwrap_or(1))
        .collect();
    (dup_flags, repeat_counts)
}

fn parallel_query_flags(queries: &[CapturedQuery]) -> Vec<bool> {
    let mut flags = vec![false; queries.len()];
    if queries.len() < 2 {
        return flags;
    }

    let mut intervals: Vec<(std::time::Duration, std::time::Duration, usize)> = queries
        .iter()
        .enumerate()
        .map(|(idx, q)| (q.offset, q.offset.saturating_add(q.elapsed), idx))
        .collect();
    intervals.sort_unstable_by_key(|&(start, end, _)| (start, end));

    let mut max_end = intervals[0].1;
    let mut max_idx = intervals[0].2;
    for &(start, end, idx) in intervals.iter().skip(1) {
        if start < max_end {
            flags[idx] = true;
            flags[max_idx] = true;
        }
        if end > max_end {
            max_end = end;
            max_idx = idx;
        }
    }
    flags
}

fn compact_text(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().min(max_chars + 4));
    let mut count = 0usize;
    let mut pending_space = false;

    for ch in input.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        let needed = usize::from(pending_space) + 1;
        if count + needed > max_chars {
            while count >= max_chars {
                if out.pop().is_some() {
                    count -= 1;
                } else {
                    break;
                }
            }
            while out.ends_with(' ') {
                out.pop();
            }
            out.push('…');
            return out;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(ch);
        count += 1;
    }

    out
}

struct SqlTokens<'a> {
    src: &'a str,
    pos: usize,
    paren_depth: usize,
    yielded: usize,
}

impl<'a> SqlTokens<'a> {
    const fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            paren_depth: 0,
            yielded: 0,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ignored(&mut self) {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
                continue;
            }
            if !b.is_ascii()
                && let Some(ch) = self.rest().chars().next()
                && ch.is_whitespace()
            {
                self.pos += ch.len_utf8();
                continue;
            }
            if b == b'-' && bytes.get(self.pos + 1) == Some(&b'-') {
                self.pos += 2;
                while self.pos < bytes.len() && bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if b == b'#' && !matches!(bytes.get(self.pos + 1), Some(b'>' | b'-')) {
                self.pos += 1;
                while self.pos < bytes.len() && bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if b == b'/' && bytes.get(self.pos + 1) == Some(&b'*') {
                self.pos += 2;
                let mut depth = 1usize;
                while self.pos < bytes.len() && depth > 0 {
                    if bytes[self.pos] == b'/' && bytes.get(self.pos + 1) == Some(&b'*') {
                        depth += 1;
                        self.pos += 2;
                    } else if bytes[self.pos] == b'*' && bytes.get(self.pos + 1) == Some(&b'/') {
                        depth -= 1;
                        self.pos += 2;
                    } else {
                        self.pos += 1;
                    }
                }
                continue;
            }
            if b == b'\'' {
                self.pos += 1;
                while self.pos < bytes.len() {
                    if bytes[self.pos] == b'\'' {
                        self.pos += 1;
                        if bytes.get(self.pos) == Some(&b'\'') {
                            self.pos += 1;
                            continue;
                        }
                        break;
                    }
                    self.pos += 1;
                }
                continue;
            }
            if b == b'(' {
                self.paren_depth += 1;
                self.pos += 1;
                continue;
            }
            if b == b')' {
                self.paren_depth = self.paren_depth.saturating_sub(1);
                self.pos += 1;
                continue;
            }
            if matches!(b, b',' | b';') {
                self.pos += 1;
                continue;
            }
            break;
        }
    }

    fn read_word(&mut self) -> &'a str {
        let bytes = self.src.as_bytes();
        let start = self.pos;
        let mut quote: Option<u8> = None;

        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if let Some(q) = quote {
                self.pos += 1;
                if b == q {
                    quote = None;
                }
                continue;
            }
            if b == b'"' || b == b'`' {
                quote = Some(b);
                self.pos += 1;
                continue;
            }
            if b == b'[' {
                quote = Some(b']');
                self.pos += 1;
                continue;
            }
            if b.is_ascii_whitespace()
                || matches!(b, b'(' | b')' | b',' | b';' | b'\'')
                || (b == b'#' && !matches!(bytes.get(self.pos + 1), Some(b'>' | b'-')))
                || (b == b'-' && bytes.get(self.pos + 1) == Some(&b'-'))
                || (b == b'/' && bytes.get(self.pos + 1) == Some(&b'*'))
            {
                break;
            }
            if !b.is_ascii()
                && let Some(ch) = self.rest().chars().next()
            {
                if ch.is_whitespace() {
                    break;
                }
                self.pos += ch.len_utf8();
                continue;
            }
            self.pos += 1;
        }
        &self.src[start..self.pos]
    }
}

impl<'a> Iterator for SqlTokens<'a> {
    type Item = (&'a str, usize);

    fn next(&mut self) -> Option<Self::Item> {
        if self.yielded >= SQL_TOKEN_SCAN_LIMIT {
            return None;
        }
        self.skip_ignored();
        if self.pos >= self.src.len() {
            return None;
        }
        let depth = self.paren_depth;
        let tok = self.read_word();
        if tok.is_empty() {
            return None;
        }
        self.yielded += 1;
        Some((tok, depth))
    }
}

fn clean_sql_identifier(token: &str) -> Option<String> {
    let cleaned: String = token
        .chars()
        .filter(|c| !matches!(c, '"' | '`' | '[' | ']'))
        .collect();
    if cleaned.trim().is_empty()
        || cleaned.eq_ignore_ascii_case("select")
        || cleaned.eq_ignore_ascii_case("values")
    {
        return None;
    }
    Some(cleaned)
}

fn next_table_at_depth(tokens: &mut SqlTokens<'_>, target_depth: usize) -> Option<String> {
    while let Some((tok, depth)) = tokens.next() {
        if depth != target_depth {
            return None;
        }
        if tok.eq_ignore_ascii_case("only")
            || tok.eq_ignore_ascii_case("lateral")
            || tok.eq_ignore_ascii_case("low_priority")
            || tok.eq_ignore_ascii_case("delayed")
            || tok.eq_ignore_ascii_case("high_priority")
            || tok.eq_ignore_ascii_case("quick")
            || tok.eq_ignore_ascii_case("ignore")
        {
            continue;
        }
        if tok.eq_ignore_ascii_case("or") {
            let _ = tokens.next();
            continue;
        }
        return clean_sql_identifier(tok);
    }
    None
}

fn find_table_after_keyword(
    tokens: &mut SqlTokens<'_>,
    keyword: &str,
    target_depth: usize,
) -> Option<String> {
    while let Some((tok, depth)) = tokens.next() {
        if depth == target_depth && tok.eq_ignore_ascii_case(keyword) {
            return next_table_at_depth(tokens, target_depth);
        }
    }
    None
}

fn format_verb_table(verb: &str, table: &str) -> String {
    let compact_table = compact_text(table, SQL_SUMMARY_MAX_CHARS.saturating_sub(verb.len() + 1));
    format!("{verb} {compact_table}")
}

fn classify_tx_verb(verb: &str) -> Option<&'static str> {
    if verb.eq_ignore_ascii_case("begin") {
        Some("BEGIN")
    } else if verb.eq_ignore_ascii_case("commit") {
        Some("COMMIT")
    } else if verb.eq_ignore_ascii_case("rollback") {
        Some("ROLLBACK")
    } else if verb.eq_ignore_ascii_case("savepoint") {
        Some("SAVEPOINT")
    } else if verb.eq_ignore_ascii_case("release") {
        Some("RELEASE")
    } else {
        None
    }
}

fn summarize_sql(sql: &str) -> (&'static str, String) {
    let mut tokens = SqlTokens::new(sql);
    let Some((first, mut base_depth)) = tokens.next() else {
        return ("SQL", "SQL query".to_owned());
    };
    let mut verb = first;

    if verb.eq_ignore_ascii_case("with") {
        for (tok, depth) in tokens.by_ref() {
            if depth == base_depth
                && (tok.eq_ignore_ascii_case("select")
                    || tok.eq_ignore_ascii_case("insert")
                    || tok.eq_ignore_ascii_case("update")
                    || tok.eq_ignore_ascii_case("delete")
                    || tok.eq_ignore_ascii_case("replace"))
            {
                verb = tok;
                base_depth = depth;
                break;
            }
        }
    }

    if verb.eq_ignore_ascii_case("select") {
        let label = find_table_after_keyword(&mut tokens, "from", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("SELECT", &t),
        );
        return ("SELECT", label);
    }
    if verb.eq_ignore_ascii_case("insert") {
        let label = find_table_after_keyword(&mut tokens, "into", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("INSERT", &t),
        );
        return ("INSERT", label);
    }
    if verb.eq_ignore_ascii_case("replace") {
        let label = find_table_after_keyword(&mut tokens, "into", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("REPLACE", &t),
        );
        return ("INSERT", label);
    }
    if verb.eq_ignore_ascii_case("update") {
        let label = next_table_at_depth(&mut tokens, base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("UPDATE", &t),
        );
        return ("UPDATE", label);
    }
    if verb.eq_ignore_ascii_case("delete") {
        let label = find_table_after_keyword(&mut tokens, "from", base_depth).map_or_else(
            || compact_text(sql, SQL_SUMMARY_MAX_CHARS),
            |t| format_verb_table("DELETE", &t),
        );
        return ("DELETE", label);
    }
    if verb.eq_ignore_ascii_case("start")
        && let Some((next, depth)) = tokens.next()
        && depth == base_depth
        && next.eq_ignore_ascii_case("transaction")
    {
        return ("TX", "START TRANSACTION".to_owned());
    }
    if let Some(tx) = classify_tx_verb(verb) {
        return ("TX", tx.to_owned());
    }
    let op = if verb.eq_ignore_ascii_case("pragma") {
        "PRAGMA"
    } else if verb.eq_ignore_ascii_case("explain") {
        "EXPLAIN"
    } else if verb.eq_ignore_ascii_case("create")
        || verb.eq_ignore_ascii_case("alter")
        || verb.eq_ignore_ascii_case("drop")
    {
        "DDL"
    } else {
        "SQL"
    };
    (op, compact_text(sql, SQL_SUMMARY_MAX_CHARS))
}

fn merged_query_wall_durations(
    queries: &[CapturedQuery],
    clamp_end: std::time::Duration,
) -> (std::time::Duration, std::time::Duration) {
    if queries.is_empty() {
        return (std::time::Duration::ZERO, std::time::Duration::ZERO);
    }
    let mut intervals: Vec<(std::time::Duration, std::time::Duration)> = queries
        .iter()
        .map(|q| (q.offset, q.offset.saturating_add(q.elapsed)))
        .collect();
    intervals.sort_unstable_by_key(|&(start, _)| start);

    let mut total = std::time::Duration::ZERO;
    let mut clamped = std::time::Duration::ZERO;
    let mut cur = intervals[0];
    for (start, end) in intervals.into_iter().skip(1) {
        if start <= cur.1 {
            cur.1 = cur.1.max(end);
        } else {
            total = total.saturating_add(cur.1.saturating_sub(cur.0));
            let cs = cur.0.min(clamp_end);
            let ce = cur.1.min(clamp_end);
            clamped = clamped.saturating_add(ce.saturating_sub(cs));
            cur = (start, end);
        }
    }
    total = total.saturating_add(cur.1.saturating_sub(cur.0));
    let cs = cur.0.min(clamp_end);
    let ce = cur.1.min(clamp_end);
    clamped = clamped.saturating_add(ce.saturating_sub(cs));
    (total, clamped)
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
        if let Some(key) = exact_query_key(query) {
            *exact.entry(key).or_insert(0) += 1;
        }
    }

    let duplicate_count = exact.values().filter(|&&c| c > 1).map(|&c| c - 1).sum();
    let similar_total: usize = by_sql.values().filter(|&&c| c > 1).map(|&c| c - 1).sum();
    (
        duplicate_count,
        similar_total.saturating_sub(duplicate_count),
    )
}

#[cfg(test)]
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

    #[cfg(feature = "database")]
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

    #[test]
    fn summarizes_common_sql_statements_and_comments() {
        assert_eq!(
            summarize_sql("/* auth */ SELECT * FROM \"users\" WHERE id = ?"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("-- write\nINSERT INTO sessions(id, payload) VALUES (?, ?)"),
            ("INSERT", "INSERT sessions".to_owned())
        );
        assert_eq!(
            summarize_sql("UPDATE OR REPLACE `users` SET name = ? WHERE id = ?"),
            ("UPDATE", "UPDATE users".to_owned())
        );
        assert_eq!(
            summarize_sql("DELETE FROM \"public\".\"tokens\" WHERE expired = 1"),
            ("DELETE", "DELETE public.tokens".to_owned())
        );
        assert_eq!(summarize_sql("BEGIN;"), ("TX", "BEGIN".to_owned()));
        assert_eq!(summarize_sql("COMMIT;"), ("TX", "COMMIT".to_owned()));
        assert_eq!(summarize_sql("ROLLBACK;"), ("TX", "ROLLBACK".to_owned()));
        assert_eq!(
            summarize_sql("SELECT 1 AS n"),
            ("SELECT", "SELECT 1 AS n".to_owned())
        );
    }

    #[test]
    fn summarizes_complex_sql_ctes_subqueries_strings_and_dialects() {
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) SELECT * FROM b"),
            ("SELECT", "SELECT b".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) DELETE FROM b WHERE id = 1"),
            ("DELETE", "DELETE b".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) INSERT INTO b(x) SELECT x FROM cte"),
            ("INSERT", "INSERT b".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) UPDATE b SET x = 1"),
            ("UPDATE", "UPDATE b".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT EXTRACT(YEAR FROM created_at) FROM users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT (SELECT count(*) FROM posts) AS c FROM users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT 'hello from world' FROM users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT 'it''s from here' FROM orders"),
            ("SELECT", "SELECT orders".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM /* tbl */ users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("/* outer /* inner */ still */ SELECT * FROM accounts"),
            ("SELECT", "SELECT accounts".to_owned())
        );
        assert_eq!(
            summarize_sql("# mysql comment\nSELECT * FROM items"),
            ("SELECT", "SELECT items".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM ONLY users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("UPDATE LOW_PRIORITY IGNORE users SET name = ?"),
            ("UPDATE", "UPDATE users".to_owned())
        );
        assert_eq!(
            summarize_sql("REPLACE INTO cache_entries (k, v) VALUES (?, ?)"),
            ("INSERT", "REPLACE cache_entries".to_owned())
        );
        assert_eq!(
            summarize_sql("(SELECT * FROM users) UNION (SELECT * FROM admins)"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM [dbo].[users]"),
            ("SELECT", "SELECT dbo.users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM (SELECT * FROM users) u"),
            ("SELECT", "SELECT * FROM (SELECT * FROM users) u".to_owned())
        );
        assert_eq!(
            summarize_sql("/* unclosed comment"),
            ("SQL", "SQL query".to_owned())
        );
        assert_eq!(summarize_sql("   \r\n\t "), ("SQL", "SQL query".to_owned()));
        assert_eq!(summarize_sql("PRAGMA table_info(users)").0, "PRAGMA");
        assert_eq!(
            summarize_sql("EXPLAIN QUERY PLAN SELECT * FROM users").0,
            "EXPLAIN"
        );
        assert_eq!(summarize_sql("CREATE TABLE logs (id INT)").0, "DDL");
        // UTF-8 safe truncation on multi-byte characters
        let emoji_sql = format!("SELECT '{}'", "🚀".repeat(80));
        let (op, label) = summarize_sql(&emoji_sql);
        assert_eq!(op, "SELECT");
        assert!(label.ends_with('…'));
        assert!(label.chars().count() <= SQL_SUMMARY_MAX_CHARS);
    }

    #[test]
    fn builds_chronological_nested_timeline_events() {
        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.duration = Duration::from_millis(12);
        snapshot.spans.push(TimelineSpan::new(
            "load_dashboard",
            Duration::from_millis(2),
            Duration::from_millis(6),
        ));

        // Second query finishes before first (e.g. concurrent), so snapshot.queries has q_late first
        let mut q_late = sample_query("SELECT * FROM posts WHERE user_id = ?", Some("1"));
        q_late.offset = Duration::from_millis(5);
        q_late.elapsed = Duration::from_millis(1);

        let mut q_early = sample_query("SELECT * FROM users WHERE id = ?", Some("1"));
        q_early.offset = Duration::from_millis(3);
        q_early.elapsed = Duration::from_millis(4);

        let mut q_dup = sample_query("SELECT * FROM users WHERE id = ?", Some("1"));
        q_dup.offset = Duration::from_millis(9);
        q_dup.elapsed = Duration::from_millis(1);

        snapshot.queries = vec![q_late, q_early, q_dup];
        snapshot.messages.push(LensMessage::new(
            MessageLevel::Info,
            "loaded",
            1_700_000_000,
            Duration::from_millis(4),
        ));

        let collector = TimelineCollector::new();
        let data = Collector::collect(&collector, &CollectContext::new(&snapshot));
        assert_eq!(data["total_ms"], 12.0);
        // q_early [3,7] + q_late [5,6] merge to [3,7] (4ms) + q_dup [9,10] (1ms) = 5ms wall
        assert_eq!(data["sql_ms"], 6.0);
        assert_eq!(data["sql_wall_ms"], 5.0);
        assert_eq!(data["app_ms"], 7.0);

        let events = data["events"].as_array().unwrap();
        assert_eq!(events.len(), 5);

        // Chronological order: span(2ms), q_early(3ms), message(4ms), q_late(5ms), q_dup(9ms)
        assert_eq!(events[0]["kind"], "span");
        assert_eq!(events[0]["order"], 1);
        assert_eq!(events[0]["depth"], 0);

        assert_eq!(events[1]["kind"], "query");
        assert_eq!(events[1]["label"], "SELECT users");
        assert_eq!(events[1]["query_index"], 1);
        assert_eq!(events[1]["depth"], 1);
        assert_eq!(events[1]["duplicate"], true);
        assert_eq!(events[1]["repeat_count"], 2);
        assert_eq!(events[1]["parallel"], true);

        assert_eq!(events[2]["kind"], "message");
        assert_eq!(events[2]["depth"], 1);
        assert_eq!(events[2]["message_index"], 0);

        assert_eq!(events[3]["kind"], "query");
        assert_eq!(events[3]["label"], "SELECT posts");
        assert_eq!(events[3]["query_index"], 0);
        assert_eq!(events[3]["depth"], 1);
        assert_eq!(events[3]["duplicate"], false);
        assert_eq!(events[3]["repeat_count"], 1);
        assert_eq!(events[3]["parallel"], true);

        assert_eq!(events[4]["kind"], "query");
        assert_eq!(events[4]["label"], "SELECT users");
        assert_eq!(events[4]["query_index"], 2);
        assert_eq!(events[4]["depth"], 0);
        assert_eq!(events[4]["duplicate"], true);
        assert_eq!(events[4]["parallel"], false);
    }

    #[test]
    fn preserves_nesting_with_overshooting_overlapping_boundary_and_zero_spans() {
        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.duration = Duration::from_millis(20);

        // Outer [2, 10] and inner [4, 7]; plus overlapping concurrent span [3, 15]
        // plus two zero-duration spans at 16ms
        snapshot.spans = vec![
            TimelineSpan::new("outer", Duration::from_millis(2), Duration::from_millis(8)),
            TimelineSpan::new(
                "overlap",
                Duration::from_millis(3),
                Duration::from_millis(12),
            ),
            TimelineSpan::new("inner", Duration::from_millis(4), Duration::from_millis(3)),
            TimelineSpan::new("zero_a", Duration::from_millis(16), Duration::ZERO),
            TimelineSpan::new("zero_b", Duration::from_millis(16), Duration::ZERO),
        ];

        // Query overshooting `outer` by 1us must NOT evict `outer` for `q_inside_inner`
        let mut q_overshoot = sample_query("SELECT * FROM a", None);
        q_overshoot.offset = Duration::from_micros(2500);
        q_overshoot.elapsed = Duration::from_micros(7501); // ends at 10.001ms > outer(10ms)

        let mut q_inside_inner = sample_query("SELECT * FROM b", None);
        q_inside_inner.offset = Duration::from_millis(5);
        q_inside_inner.elapsed = Duration::from_millis(1); // [5, 6] inside inner [4, 7]

        // Opaque bindings never flag exact duplicate, but repeat_count tracks N+1
        let mut q_opaque_1 = CapturedQuery::new(
            "sqlite",
            "sqlite",
            "SELECT * FROM c WHERE id = ?",
            Duration::from_millis(1),
        )
        .with_bindings(vec![CapturedBinding::new("Option<i64>", None)]);
        q_opaque_1.offset = Duration::from_millis(11);
        let mut q_opaque_2 = q_opaque_1.clone();
        q_opaque_2.offset = Duration::from_millis(12);

        snapshot.queries = vec![q_overshoot, q_inside_inner, q_opaque_1, q_opaque_2];

        // Message exactly at end of `overlap` (15ms) must have depth 0 (not nested inside)
        snapshot.messages.push(LensMessage::new(
            MessageLevel::Info,
            "at boundary",
            1_700_000_000,
            Duration::from_millis(15),
        ));

        let data = Collector::collect(&TimelineCollector::new(), &CollectContext::new(&snapshot));
        let events = data["events"].as_array().unwrap();
        let find = |label: &str| events.iter().find(|e| e["label"] == label).unwrap();

        assert_eq!(find("outer")["depth"], 0);
        assert_eq!(find("overlap")["depth"], 0);
        assert_eq!(find("SELECT a")["depth"], 0);
        // `inner` fits inside `outer` and `overlap` (most recent active container is `overlap`, depth 0 -> 1)
        assert_eq!(find("inner")["depth"], 1);
        // `q_inside_inner` nests cleanly under `inner` (depth 2)
        assert_eq!(find("SELECT b")["depth"], 2);
        // Boundary message at 15ms is NOT nested in `overlap` [3, 15]
        assert_eq!(find("at boundary")["depth"], 0);
        // Zero-duration spans never form a nesting staircase
        assert_eq!(find("zero_a")["depth"], 0);
        assert_eq!(find("zero_b")["depth"], 0);
        // Opaque bindings: duplicate == false, repeat_count == 2
        let opaque: Vec<&Value> = events.iter().filter(|e| e["label"] == "SELECT c").collect();
        assert_eq!(opaque.len(), 2);
        assert_eq!(opaque[0]["duplicate"], false);
        assert_eq!(opaque[0]["repeat_count"], 2);
    }

    #[test]
    fn clamps_post_handler_query_wall_time_and_caps_large_sql_previews() {
        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.duration = Duration::from_millis(10);

        let huge_sql = format!("SELECT * FROM users WHERE note = '{}'", "x".repeat(2000));
        let mut q_in = sample_query(&huge_sql, None);
        q_in.offset = Duration::from_millis(2);
        q_in.elapsed = Duration::from_millis(3); // [2, 5] inside request

        let mut q_post = sample_query("SELECT * FROM audit", None);
        q_post.offset = Duration::from_millis(12);
        q_post.elapsed = Duration::from_millis(20); // post-handler [12, 32]

        snapshot.queries = vec![q_in, q_post];

        let data = Collector::collect(&TimelineCollector::new(), &CollectContext::new(&snapshot));
        assert_eq!(data["sql_ms"], 23.0);
        assert_eq!(data["sql_wall_ms"], 23.0);
        // app_ms only subtracts the 3ms overlapping [0, 10], NOT the post-handler 20ms
        assert_eq!(data["app_ms"], 7.0);

        let sql_preview = data["events"][0]["sql"].as_str().unwrap();
        assert!(sql_preview.ends_with('…'));
        assert!(sql_preview.chars().count() <= TIMELINE_SQL_PREVIEW_MAX_CHARS);
    }

    #[test]
    fn summarizes_non_ascii_jsonb_wide_select_start_tx_and_caps_table_labels() {
        // Unquoted non-ASCII identifiers and Unicode whitespace must never panic
        assert_eq!(
            summarize_sql("SELECT * FROM café"),
            ("SELECT", "SELECT café".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT résumé,\u{00A0}日本語 FROM\u{00A0}users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT € FROM prices"),
            ("SELECT", "SELECT prices".to_owned())
        );
        // PostgreSQL JSONB #>, #>>, #- operators must not be treated as MySQL # comments
        assert_eq!(
            summarize_sql("SELECT data #>> '{user,name}' FROM profiles"),
            ("SELECT", "SELECT profiles".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT payload #> '{a}' FROM events"),
            ("SELECT", "SELECT events".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT payload #- '{secret}' FROM events"),
            ("SELECT", "SELECT events".to_owned())
        );
        // MySQL START TRANSACTION
        assert_eq!(
            summarize_sql("START TRANSACTION"),
            ("TX", "START TRANSACTION".to_owned())
        );
        // Oversized and multiline quoted table identifiers stay compacted & bounded
        let giant_table = "very_long_table_name_".repeat(10);
        let (op, label) = summarize_sql(&format!("SELECT * FROM {giant_table}"));
        assert_eq!(op, "SELECT");
        assert!(label.chars().count() <= SQL_SUMMARY_MAX_CHARS);
        assert!(label.ends_with('…'));
        assert_eq!(
            summarize_sql("SELECT * FROM \"my\n  table\""),
            ("SELECT", "SELECT my table".to_owned())
        );
        // Wide ORM SELECT list (> 256 tokens before FROM)
        let cols = (0..120)
            .map(|i| format!("t.col_{i} AS alias_{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            summarize_sql(&format!("SELECT {cols} FROM wide_table")),
            ("SELECT", "SELECT wide_table".to_owned())
        );
    }

    #[test]
    fn compact_text_boundaries_and_no_trailing_space_before_ellipsis() {
        assert_eq!(compact_text("hello", 0), "");
        assert_eq!(compact_text("hello", 1), "…");
        assert_eq!(compact_text("hello", 5), "hello");
        assert_eq!(compact_text("  a   b \n c  ", 10), "a b c");
        assert_eq!(compact_text("abc d e", 5), "abc…");
    }

    #[test]
    fn empty_snapshot_straddling_query_and_identical_span_lifo_tie_breaker() {
        // Empty snapshot
        let empty = RequestSnapshot::default();
        let empty_data =
            Collector::collect(&TimelineCollector::new(), &CollectContext::new(&empty));
        assert_eq!(empty_data["events"].as_array().unwrap().len(), 0);
        assert_eq!(empty_data["sql_wall_ms"], 0.0);
        assert_eq!(empty_data["app_ms"], 0.0);

        // Straddling query [8ms, 15ms] on a 10ms request -> sql_wall_ms = 7.0, app_ms = 8.0
        let mut straddle = RequestSnapshot::default();
        straddle.summary.duration = Duration::from_millis(10);
        let mut q = sample_query("SELECT * FROM jobs", None);
        q.offset = Duration::from_millis(8);
        q.elapsed = Duration::from_millis(7);
        straddle.queries = vec![q];
        let straddle_data =
            Collector::collect(&TimelineCollector::new(), &CollectContext::new(&straddle));
        assert_eq!(straddle_data["sql_wall_ms"], 7.0);
        assert_eq!(straddle_data["app_ms"], 8.0);

        // Identical (start, duration) nested spans: inner finishes first (source_index 0),
        // outer finishes second (source_index 1) -> outer must come first at depth 0, inner at depth 1
        let mut lifo = RequestSnapshot::default();
        lifo.summary.duration = Duration::from_millis(10);
        lifo.spans = vec![
            TimelineSpan::new(
                "inner_same",
                Duration::from_millis(2),
                Duration::from_millis(5),
            ),
            TimelineSpan::new(
                "outer_same",
                Duration::from_millis(2),
                Duration::from_millis(5),
            ),
        ];
        let lifo_data = Collector::collect(&TimelineCollector::new(), &CollectContext::new(&lifo));
        let events = lifo_data["events"].as_array().unwrap();
        assert_eq!(events[0]["label"], "outer_same");
        assert_eq!(events[0]["depth"], 0);
        assert_eq!(events[1]["label"], "inner_same");
        assert_eq!(events[1]["depth"], 1);
    }
}
