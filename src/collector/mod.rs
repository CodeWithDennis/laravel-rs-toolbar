mod auth;
mod cache;
mod context;
mod exceptions;
mod http_client;
mod mail;
mod messages;
#[cfg(feature = "database")]
mod queries;
mod request;
mod route;
mod session;
mod timeline;
mod views;

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use laravel::axum::http::response::Parts;
use laravel::container::{Container, Registrar};
use laravel::http::Request;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::{
    CapturedCacheEvent, CapturedException, CapturedHttpCall, CapturedMail, CapturedQuery,
    CapturedView, LensMessage, LensStore, RequestScope, RequestSummary, TimelineSpan, TracingSpan,
    round_ms,
};

pub use self::auth::AuthCollector;
pub use self::cache::CacheCollector;
pub use self::context::ContextCollector;
pub use self::exceptions::ExceptionsCollector;
pub use self::http_client::HttpClientCollector;
pub use self::mail::MailCollector;
pub use self::messages::MessagesCollector;
#[cfg(feature = "database")]
#[cfg_attr(docsrs, doc(cfg(feature = "database")))]
pub use self::queries::QueriesCollector;
#[cfg(feature = "database")]
pub(crate) use self::queries::{ExplainError, explain_query};
pub use self::request::RequestHeadersCollector;
pub use self::route::RouteCollector;
pub use self::session::SessionCollector;
pub use self::timeline::TimelineCollector;
pub use self::views::ViewsCollector;

/// Visual tone for a [`Collector`] tab badge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

/// Internal accumulator populated by built-in collectors during [`Collector::register`] so
/// [`crate::LensServiceProvider`] registers a single unified [`crate::LensLogLayer`] and
/// [`crate::logging::LensTracingFilter`] after all collector hooks complete.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct LogCaptureRegistration {
    pub(crate) capture_messages: bool,
    pub(crate) capture_telemetry: bool,
    pub(crate) capture_spans: bool,
    pub(crate) capture_spans_override: Option<bool>,
    pub(crate) log_filter: Option<String>,
    pub(crate) ignored_targets: Vec<String>,
    pub(crate) include_default_ignored: bool,
}

impl LogCaptureRegistration {
    pub(crate) const fn new() -> Self {
        Self {
            capture_messages: false,
            capture_telemetry: false,
            capture_spans: false,
            capture_spans_override: None,
            log_filter: None,
            ignored_targets: Vec::new(),
            include_default_ignored: true,
        }
    }
}

/// Context passed to [`Collector::register`] while the application is registering providers.
#[non_exhaustive]
pub struct RegisterContext<'a> {
    registrar: &'a mut Registrar,
    store: Arc<LensStore>,
    scripts: &'a mut Vec<String>,
    log_capture: &'a mut LogCaptureRegistration,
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
        log_capture: &'a mut LogCaptureRegistration,
    ) -> Self {
        Self {
            registrar,
            store,
            scripts,
            log_capture,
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

    pub(crate) fn configure_log_capture(
        &mut self,
        capture_messages: bool,
        log_filter: Option<String>,
        ignored_targets: Vec<String>,
        include_default_ignored: bool,
        capture_spans_override: Option<bool>,
    ) {
        self.log_capture.capture_messages = capture_messages;
        if log_filter.is_some() {
            self.log_capture.log_filter = log_filter;
        }
        self.log_capture.ignored_targets.extend(ignored_targets);
        if !include_default_ignored {
            self.log_capture.include_default_ignored = false;
        }
        if capture_spans_override.is_some() {
            self.log_capture.capture_spans_override = capture_spans_override;
        }
    }

    pub(crate) const fn enable_telemetry_capture(&mut self) {
        self.log_capture.capture_telemetry = true;
    }

    pub(crate) const fn enable_span_capture(&mut self) {
        self.log_capture.capture_spans = true;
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
    /// Matched route domain constraint, if any.
    pub route_domain: Option<String>,
    /// Middleware names applied to the matched route.
    pub route_middleware: Vec<String>,
    /// Matched route parameters.
    pub route_params: Vec<(String, String)>,
    /// Redacted and decoded query parameters.
    pub query_params: Vec<(String, String)>,
    /// Redacted request payload (JSON or form input), if inspected.
    pub request_input: Option<Value>,
    /// Response `Content-Type` header value, if present.
    pub response_content_type: Option<String>,
    /// Truncated response body preview for inspectable non-HTML responses, if captured.
    pub response_preview: Option<String>,
    /// Redacted Inertia page payload extracted from HTML or JSON responses, if any.
    pub inertia_page: Option<Value>,
    /// Active session identifier, if the request carried a session.
    pub session_id: Option<String>,
    /// Redacted session attributes, if captured.
    pub session_data: Option<BTreeMap<String, Value>>,
    /// Redacted authenticated user payload inferred from session, custom [`AuthCollector`]
    /// resolver, or Inertia props, if any.
    pub auth_user: Option<Value>,
    /// Active `laravel::context` logged values captured during the request.
    pub context_values: BTreeMap<String, String>,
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
    /// Reported framework errors and exceptions captured during the request.
    pub exceptions: Vec<CapturedException>,
    /// Cache operations captured during the request.
    pub cache_events: Vec<CapturedCacheEvent>,
    /// Outbound HTTP client calls captured during the request.
    pub http_calls: Vec<CapturedHttpCall>,
    /// Outbound email and SMS messages captured during the request.
    pub mails: Vec<CapturedMail>,
    /// Rendered view templates captured during the request.
    pub views: Vec<CapturedView>,
    /// Automatic `tracing` spans captured during the request.
    pub tracing_spans: Vec<TracingSpan>,
    /// Queries dropped after reaching `max_entries_per_request`.
    pub truncated_queries: usize,
    /// Messages dropped after reaching `max_entries_per_request`.
    pub truncated_messages: usize,
    /// Spans dropped after reaching `max_entries_per_request`.
    pub truncated_spans: usize,
    /// Exceptions dropped after reaching `max_entries_per_request`.
    pub truncated_exceptions: usize,
    /// Cache events dropped after reaching `max_entries_per_request`.
    pub truncated_cache_events: usize,
    /// Outbound HTTP calls dropped after reaching `max_entries_per_request`.
    pub truncated_http_calls: usize,
    /// Outbound mails dropped after reaching `max_entries_per_request`.
    pub truncated_mails: usize,
    /// Rendered views dropped after reaching `max_entries_per_request`.
    pub truncated_views: usize,
    /// Automatic `tracing` spans dropped after reaching `max_entries_per_request`.
    pub truncated_tracing_spans: usize,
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

    pub(crate) fn apply_data(&mut self, data: crate::store::RequestData) {
        self.queries = data.queries;
        self.messages = data.messages;
        self.spans = data.spans;
        self.exceptions = data.exceptions;
        self.cache_events = data.cache_events;
        self.http_calls = data.http_calls;
        self.mails = data.mails;
        self.views = data.views;
        self.tracing_spans = data.tracing_spans;
        self.truncated_queries = data.truncated_queries;
        self.truncated_messages = data.truncated_messages;
        self.truncated_spans = data.truncated_spans;
        self.truncated_exceptions = data.truncated_exceptions;
        self.truncated_cache_events = data.truncated_cache_events;
        self.truncated_http_calls = data.truncated_http_calls;
        self.truncated_mails = data.truncated_mails;
        self.truncated_views = data.truncated_views;
        self.truncated_tracing_spans = data.truncated_tracing_spans;
        self.truncated_entries = data.truncated_entries;
        self.raw_entries = data.raw_entries;
        self.typed_entries = data.typed_entries;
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
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CollectorOutput {
    /// Unique collector identifier.
    pub id: Cow<'static, str>,
    /// Tab display label.
    pub label: Cow<'static, str>,
    /// Optional numeric badge and tone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

pub(crate) fn default_collectors() -> Vec<Arc<dyn DynCollector>> {
    vec![
        #[cfg(feature = "database")]
        Arc::new(QueriesCollector::new()),
        Arc::new(TimelineCollector::new()),
        Arc::new(ExceptionsCollector::new()),
        Arc::new(RouteCollector::new()),
        Arc::new(ViewsCollector::new()),
        Arc::new(RequestHeadersCollector::new()),
        Arc::new(MessagesCollector::new()),
        Arc::new(CacheCollector::new()),
        Arc::new(HttpClientCollector::new()),
        Arc::new(SessionCollector::new()),
        Arc::new(AuthCollector::new()),
        Arc::new(MailCollector::new()),
        Arc::new(ContextCollector::new()),
    ]
}
