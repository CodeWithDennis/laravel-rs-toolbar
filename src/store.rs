use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use laravel::axum::http::response::Parts;
#[cfg(feature = "database")]
use laravel::db::QueryInfo;
use laravel::http::{Request, header};
use serde::{Serialize, Serializer};
use serde_json::{Value, json};

use crate::collector::{
    Badge, BadgeTone, CollectContext, CollectorOutput, DynCollector, Entry, RequestSnapshot,
};
use crate::config::strip_port;
use crate::logging::LensLogLayer;

const MAX_STRING_BYTES: usize = 16 * 1024;
const MAX_FIELDS_PER_MESSAGE: usize = 64;
const TRUNCATED_SUFFIX: &str = "… [truncated]";

tokio::task_local! {
    static ACTIVE_SCOPE: RequestScope;
}

/// Authorization predicate controlling access to Lens JSON endpoints.
pub type Authorizer = Arc<dyn Fn(&Request) -> bool + Send + Sync>;

fn generate_nonce() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.write_u64(now_ms());
    hasher.finish()
}

pub(crate) fn cap_string(mut value: String) -> String {
    if value.len() <= MAX_STRING_BYTES {
        return value;
    }
    let mut end = MAX_STRING_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value.push_str(TRUNCATED_SUFFIX);
    value
}

fn cap_json_value(value: &mut Value, depth: usize) {
    if depth >= 32 {
        return;
    }
    match value {
        Value::String(s) if s.len() > MAX_STRING_BYTES => {
            *s = cap_string(std::mem::take(s));
        }
        Value::Array(items) => {
            for item in items {
                cap_json_value(item, depth + 1);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                cap_json_value(val, depth + 1);
            }
        }
        _ => {}
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

/// Severity level for a captured log or custom Lens message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum MessageLevel {
    /// Verbose trace diagnostic message.
    Trace,
    /// Debugging message.
    Debug,
    /// Informational message.
    Info,
    /// Warning message.
    Warn,
    /// Error message.
    Error,
}

impl From<tracing::Level> for MessageLevel {
    fn from(level: tracing::Level) -> Self {
        match level {
            tracing::Level::TRACE => Self::Trace,
            tracing::Level::DEBUG => Self::Debug,
            tracing::Level::INFO => Self::Info,
            tracing::Level::WARN => Self::Warn,
            tracing::Level::ERROR => Self::Error,
        }
    }
}

/// Message captured from `tracing` / `laravel-rust` logging or recorded via
/// [`crate::debug`], [`crate::info`], [`crate::warn`], or [`crate::error`].
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct LensMessage {
    /// Severity level.
    pub level: MessageLevel,
    /// Message text.
    pub message: String,
    /// Optional `tracing` target or module path (e.g. `"app::orders"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Optional `file:line` source location.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Structured key-value fields attached to a `tracing` event.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    /// Active `laravel::context` logged values at the time the event was emitted.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub context: BTreeMap<String, String>,
    /// Wall-clock timestamp in Unix milliseconds.
    pub timestamp_ms: u64,
    /// Offset from the start of the profiled request.
    #[serde(rename = "offset_ms", serialize_with = "serialize_duration_ms")]
    pub offset: Duration,
}

impl LensMessage {
    /// Creates a [`LensMessage`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(
        level: MessageLevel,
        message: impl Into<String>,
        timestamp_ms: u64,
        offset: Duration,
    ) -> Self {
        Self {
            level,
            message: message.into(),
            target: None,
            location: None,
            fields: BTreeMap::new(),
            context: BTreeMap::new(),
            timestamp_ms,
            offset,
        }
    }

    /// Sets the `tracing` target on this message fixture.
    #[must_use]
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    /// Sets the `file:line` source location on this message fixture.
    #[must_use]
    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }

    /// Attaches structured fields to this message fixture.
    #[must_use]
    pub fn with_fields(mut self, fields: BTreeMap<String, String>) -> Self {
        self.fields = fields;
        self
    }

    /// Attaches `laravel::context` values to this message fixture.
    #[must_use]
    pub fn with_context(mut self, context: BTreeMap<String, String>) -> Self {
        self.context = context;
        self
    }
}

#[derive(Default)]
pub(crate) struct MessageMetadata {
    pub(crate) target: Option<String>,
    pub(crate) location: Option<String>,
    pub(crate) fields: BTreeMap<String, String>,
    pub(crate) context: BTreeMap<String, String>,
}

fn cap_string_map(map: BTreeMap<String, String>) -> BTreeMap<String, String> {
    map.into_iter()
        .take(MAX_FIELDS_PER_MESSAGE)
        .map(|(k, v)| (cap_string(k), cap_string(v)))
        .collect()
}

/// Named span recorded via [`crate::measure`].
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct TimelineSpan {
    /// Display label for the measured span.
    pub label: String,
    /// Offset from the start of the profiled request.
    #[serde(rename = "start_ms", serialize_with = "serialize_duration_ms")]
    pub start: Duration,
    /// Duration of the span.
    #[serde(rename = "duration_ms", serialize_with = "serialize_duration_ms")]
    pub duration: Duration,
}

impl TimelineSpan {
    /// Creates a [`TimelineSpan`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(label: impl Into<String>, start: Duration, duration: Duration) -> Self {
        Self {
            label: label.into(),
            start,
            duration,
        }
    }
}

/// Bound parameter metadata captured from a SQL query.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CapturedBinding {
    /// Rust type name of the bound parameter.
    pub type_name: String,
    /// Formatted value when available.
    pub value: Option<String>,
}

impl CapturedBinding {
    /// Creates a [`CapturedBinding`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(type_name: impl Into<String>, value: Option<String>) -> Self {
        Self {
            type_name: type_name.into(),
            value,
        }
    }
}

/// SQL statement executed during a profiled request.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CapturedQuery {
    /// Configured database connection name.
    pub connection: String,
    /// Database driver name (e.g. `"sqlite"`, `"postgres"`, `"mysql"`).
    pub driver: String,
    /// SQL statement text.
    pub sql: String,
    /// Parameter bindings.
    pub bindings: Vec<CapturedBinding>,
    /// Execution time.
    #[serde(rename = "elapsed_ms", serialize_with = "serialize_duration_ms")]
    pub elapsed: Duration,
    /// Start offset relative to the beginning of the profiled request.
    #[serde(rename = "offset_ms", serialize_with = "serialize_duration_ms")]
    pub offset: Duration,
    /// Rust `file:line` call site.
    pub location: String,
    /// Whether the query ran on the read connection.
    pub read: bool,
    /// Whether the query joined an active transaction.
    pub joined_transaction: bool,
}

impl CapturedQuery {
    /// Creates a [`CapturedQuery`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(
        connection: impl Into<String>,
        driver: impl Into<String>,
        sql: impl Into<String>,
        elapsed: Duration,
    ) -> Self {
        Self {
            connection: connection.into(),
            driver: driver.into(),
            sql: sql.into(),
            bindings: Vec::new(),
            elapsed,
            offset: Duration::ZERO,
            location: String::new(),
            read: false,
            joined_transaction: false,
        }
    }

    /// Attaches parameter bindings to this query fixture.
    #[must_use]
    pub fn with_bindings(mut self, bindings: Vec<CapturedBinding>) -> Self {
        self.bindings = bindings;
        self
    }

    /// Sets the `file:line` call site on this query fixture.
    #[must_use]
    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = location.into();
        self
    }
}

/// Shared HTTP metadata for a profiled request.
#[derive(Clone, Debug, Default, Serialize)]
#[non_exhaustive]
pub struct RequestSummary {
    /// HTTP method (e.g. `"GET"`).
    pub method: String,
    /// Request path.
    pub path: String,
    /// Redacted query string (without leading `?`).
    pub query_string: String,
    /// HTTP response status code.
    pub status: u16,
    /// Total request duration.
    #[serde(rename = "duration_ms", serialize_with = "serialize_duration_ms")]
    pub duration: Duration,
    /// Whether the request carried the `X-Inertia` header.
    pub is_inertia: bool,
    /// Detected Inertia page component name, if any.
    pub inertia_component: Option<String>,
}

/// Tab badge summary attached to [`RequestSummaryItem`].
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CollectorBadgeSummary {
    /// Collector tab identifier.
    pub id: String,
    /// Collector tab display label.
    pub label: String,
    /// Optional badge count and tone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge: Option<Badge>,
}

/// Lightweight request summary returned by `GET /_lens/requests`.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct RequestSummaryItem {
    /// Unique request profile ID (scoped with a boot nonce).
    pub id: String,
    /// Wall-clock timestamp in Unix milliseconds.
    pub timestamp_ms: u64,
    /// Core HTTP summary fields.
    #[serde(flatten)]
    pub summary: RequestSummary,
    /// Number of SQL queries executed.
    pub query_count: usize,
    /// Cumulative SQL execution time in milliseconds.
    pub total_query_ms: f64,
    /// Collector tab metadata for quick bar rendering.
    pub collectors: Vec<CollectorBadgeSummary>,
}

/// Full profile with serialized collector payloads returned by `GET /_lens/requests/{id}`.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct RequestProfile {
    /// Unique request profile ID (scoped with a boot nonce).
    pub id: String,
    /// Wall-clock timestamp in Unix milliseconds.
    pub timestamp_ms: u64,
    /// Core HTTP summary fields.
    #[serde(flatten)]
    pub summary: RequestSummary,
    /// Number of SQL queries executed.
    pub query_count: usize,
    /// Cumulative SQL execution time in milliseconds.
    pub total_query_ms: f64,
    /// Per-collector serialized tab outputs.
    pub collectors: Vec<CollectorOutput>,
}

impl RequestProfile {
    /// Projects this full profile into a lightweight [`RequestSummaryItem`].
    pub fn to_summary(&self) -> RequestSummaryItem {
        RequestSummaryItem {
            id: self.id.clone(),
            timestamp_ms: self.timestamp_ms,
            summary: self.summary.clone(),
            query_count: self.query_count,
            total_query_ms: self.total_query_ms,
            collectors: self
                .collectors
                .iter()
                .map(|c| CollectorBadgeSummary {
                    id: c.id.to_string(),
                    label: c.label.to_string(),
                    badge: c.badge,
                })
                .collect(),
        }
    }
}

#[derive(Default)]
pub(crate) struct RequestData {
    pub(crate) queries: Vec<CapturedQuery>,
    pub(crate) messages: Vec<LensMessage>,
    pub(crate) spans: Vec<TimelineSpan>,
    pub(crate) raw_entries: HashMap<&'static str, Vec<Value>>,
    pub(crate) typed_entries: HashMap<TypeId, Vec<Box<dyn Any + Send + Sync>>>,
    pub(crate) truncated_queries: usize,
    pub(crate) truncated_messages: usize,
    pub(crate) truncated_spans: usize,
    pub(crate) truncated_entries: usize,
}

pub(crate) struct ActiveBuffer {
    started: Instant,
    max_entries: usize,
    data: RequestData,
}

impl ActiveBuffer {
    fn new(started: Instant, max_entries: usize) -> Self {
        Self {
            started,
            max_entries,
            data: RequestData::default(),
        }
    }

    #[cfg(feature = "database")]
    pub(crate) fn push_query(&mut self, query: CapturedQuery) {
        if self.data.queries.len() < self.max_entries {
            self.data.queries.push(query);
        } else {
            self.data.truncated_queries += 1;
        }
    }

    pub(crate) fn push_message(&mut self, level: MessageLevel, message: String) -> bool {
        self.push_message_with_metadata(level, message, MessageMetadata::default())
    }

    pub(crate) fn push_message_with_metadata(
        &mut self,
        level: MessageLevel,
        message: String,
        meta: MessageMetadata,
    ) -> bool {
        if self.data.messages.len() < self.max_entries {
            self.data.messages.push(LensMessage {
                level,
                message: cap_string(message),
                target: meta.target.map(cap_string),
                location: meta.location.map(cap_string),
                fields: cap_string_map(meta.fields),
                context: cap_string_map(meta.context),
                timestamp_ms: now_ms(),
                offset: self.started.elapsed(),
            });
            self.data.messages.len() >= self.max_entries
        } else {
            self.data.truncated_messages += 1;
            true
        }
    }

    pub(crate) fn increment_truncated_messages(&mut self) {
        self.data.truncated_messages += 1;
    }

    pub(crate) fn push_span(&mut self, label: String, started: Instant, duration: Duration) {
        if self.data.spans.len() < self.max_entries {
            self.data.spans.push(TimelineSpan {
                label: cap_string(label),
                start: started.saturating_duration_since(self.started),
                duration,
            });
        } else {
            self.data.truncated_spans += 1;
        }
    }

    pub(crate) fn push_raw_entry(&mut self, key: &'static str, mut value: Value) {
        let bucket = self.data.raw_entries.entry(key).or_default();
        if bucket.len() < self.max_entries {
            cap_json_value(&mut value, 0);
            bucket.push(value);
        } else {
            self.data.truncated_entries += 1;
        }
    }

    pub(crate) fn push_typed_entry<E: Entry>(&mut self, entry: E) -> Option<E> {
        let bucket = self
            .data
            .typed_entries
            .entry(TypeId::of::<E>())
            .or_default();
        if bucket.len() < self.max_entries {
            bucket.push(Box::new(entry));
            None
        } else {
            self.data.truncated_entries += 1;
            Some(entry)
        }
    }
}

struct ScopeInner {
    buffer: Mutex<ActiveBuffer>,
    messages_full: AtomicBool,
}

impl ScopeInner {
    fn new(started: Instant, max_entries: usize) -> Self {
        Self {
            buffer: Mutex::new(ActiveBuffer::new(started, max_entries)),
            messages_full: AtomicBool::new(max_entries == 0),
        }
    }
}

/// Handle passed to [`crate::Collector::on_request`] and [`crate::Collector::on_response`]
/// for recording data directly into the active request.
#[derive(Clone)]
#[non_exhaustive]
pub struct RequestScope {
    store_nonce: u64,
    inner: Arc<ScopeInner>,
}

impl fmt::Debug for RequestScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestScope").finish_non_exhaustive()
    }
}

impl RequestScope {
    /// Creates an isolated [`RequestScope`] for unit-testing [`crate::Collector::on_request`]
    /// and [`crate::Collector::on_response`] without spinning up an HTTP application.
    #[must_use]
    pub fn new_for_test() -> Self {
        Self::new_with_limit(0, 500)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_with_limit(max_entries: usize) -> Self {
        Self::new_with_limit(0, max_entries)
    }

    fn new_with_limit(store_nonce: u64, max_entries: usize) -> Self {
        Self {
            store_nonce,
            inner: Arc::new(ScopeInner::new(Instant::now(), max_entries)),
        }
    }

    /// Consumes this scope and extracts its recorded entries into a [`RequestSnapshot`].
    #[must_use]
    pub fn into_snapshot(self) -> RequestSnapshot {
        let data = std::mem::take(&mut mutex_lock(&self.inner.buffer).data);
        RequestSnapshot {
            queries: data.queries,
            messages: data.messages,
            spans: data.spans,
            truncated_queries: data.truncated_queries,
            truncated_messages: data.truncated_messages,
            truncated_spans: data.truncated_spans,
            truncated_entries: data.truncated_entries,
            raw_entries: data.raw_entries,
            typed_entries: data.typed_entries,
            ..RequestSnapshot::default()
        }
    }

    /// Runs `future` with this [`RequestScope`] active so Lens helpers and queries
    /// inside spawned tasks record into this request.
    pub async fn run<F: Future>(&self, future: F) -> F::Output {
        run_in_scope(self.clone(), future).await
    }

    /// Appends a message to this request's Messages tab.
    pub fn record_message(&self, level: MessageLevel, message: impl Into<String>) {
        let msg = message.into();
        let full = mutex_lock(&self.inner.buffer).push_message(level, msg);
        if full {
            self.inner.messages_full.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn messages_full(&self) -> bool {
        self.inner.messages_full.load(Ordering::Relaxed)
    }

    pub(crate) fn increment_truncated_messages(&self) {
        mutex_lock(&self.inner.buffer).increment_truncated_messages();
    }

    pub(crate) fn record_message_with_metadata(
        &self,
        level: MessageLevel,
        message: String,
        meta: MessageMetadata,
    ) {
        let full = mutex_lock(&self.inner.buffer).push_message_with_metadata(level, message, meta);
        if full {
            self.inner.messages_full.store(true, Ordering::Relaxed);
        }
    }

    /// Records a named timing span on this request's Timeline tab.
    pub fn record_span(&self, label: impl Into<String>, started: Instant, duration: Duration) {
        let label = label.into();
        mutex_lock(&self.inner.buffer).push_span(label, started, duration);
    }

    /// Appends a raw JSON entry under `key` for this request.
    pub fn record_entry(&self, key: &'static str, value: Value) {
        mutex_lock(&self.inner.buffer).push_raw_entry(key, value);
    }

    /// Appends a strongly typed [`Entry`] for this request.
    pub fn record_typed<E: Entry>(&self, entry: E) {
        let rejected = mutex_lock(&self.inner.buffer).push_typed_entry(entry);
        drop(rejected);
    }
}

/// RAII guard tracking an in-flight request buffer and active-request count.
pub(crate) struct ActiveRequestGuard {
    scope: RequestScope,
    active_counter: Arc<AtomicUsize>,
}

impl ActiveRequestGuard {
    pub(crate) fn scope(&self) -> RequestScope {
        self.scope.clone()
    }

    pub(crate) fn finish(self) -> RequestData {
        std::mem::take(&mut mutex_lock(&self.scope.inner.buffer).data)
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.active_counter.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) async fn run_in_scope<F: Future>(scope: RequestScope, future: F) -> F::Output {
    ACTIVE_SCOPE.scope(scope, future).await
}

pub(crate) fn active_scope(expected_nonce: Option<u64>) -> Option<RequestScope> {
    ACTIVE_SCOPE
        .try_with(|scope| {
            expected_nonce
                .is_none_or(|nonce| scope.store_nonce == nonce)
                .then(|| scope.clone())
        })
        .ok()
        .flatten()
}

#[cfg(any(test, feature = "database"))]
pub(crate) fn with_current_buffer<F: FnOnce(&mut ActiveBuffer)>(expected_nonce: Option<u64>, f: F) {
    if let Some(scope) = active_scope(expected_nonce) {
        f(&mut mutex_lock(&scope.inner.buffer));
    }
}

/// In-memory ring buffer storing completed request profiles and registered collectors.
pub struct LensStore {
    nonce: u64,
    max_requests: usize,
    max_entries_per_request: usize,
    collectors: Vec<Arc<dyn DynCollector>>,
    authorizer: Authorizer,
    next_id: AtomicU64,
    active_requests: Arc<AtomicUsize>,
    profiles: RwLock<VecDeque<Arc<RequestProfile>>>,
}

impl fmt::Debug for LensStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LensStore")
            .field("max_requests", &self.max_requests)
            .field("max_entries_per_request", &self.max_entries_per_request)
            .field("collector_count", &self.collectors.len())
            .field("active_requests", &self.active_count())
            .field("stored_profiles", &read_lock(&self.profiles).len())
            .finish_non_exhaustive()
    }
}

impl LensStore {
    pub(crate) fn new(
        max_requests: usize,
        max_entries_per_request: usize,
        collectors: Vec<Arc<dyn DynCollector>>,
        authorizer: Authorizer,
    ) -> Self {
        Self {
            nonce: generate_nonce(),
            max_requests,
            max_entries_per_request,
            collectors,
            authorizer,
            next_id: AtomicU64::new(1),
            active_requests: Arc::new(AtomicUsize::new(0)),
            profiles: RwLock::new(VecDeque::with_capacity(max_requests)),
        }
    }

    pub(crate) fn start_request(&self, started: Instant) -> (String, ActiveRequestGuard) {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let inner = Arc::new(ScopeInner::new(started, self.max_entries_per_request));

        self.active_requests.fetch_add(1, Ordering::Relaxed);
        let scope = RequestScope {
            store_nonce: self.nonce,
            inner,
        };
        let id = format!("r{:x}-{req_id}", self.nonce & 0xffff);
        let guard = ActiveRequestGuard {
            scope,
            active_counter: Arc::clone(&self.active_requests),
        };
        (id, guard)
    }

    pub(crate) fn run_on_request(&self, request: &Request, scope: &RequestScope) {
        for collector in &self.collectors {
            if let Err(payload) =
                catch_unwind(AssertUnwindSafe(|| collector.on_request(request, scope)))
            {
                tracing::warn!(
                    collector = %collector.id(),
                    panic = panic_message(&*payload),
                    "lens collector panicked in on_request"
                );
            }
        }
    }

    pub(crate) async fn run_on_response(&self, parts: &Parts, scope: &RequestScope) {
        for collector in &self.collectors {
            if let Err(payload) = AssertUnwindSafe(collector.on_response(parts, scope))
                .catch_unwind()
                .await
            {
                tracing::warn!(
                    collector = %collector.id(),
                    panic = panic_message(&*payload),
                    "lens collector panicked in on_response"
                );
            }
        }
    }

    pub(crate) const fn nonce(&self) -> u64 {
        self.nonce
    }

    /// Returns a [`LensLogLayer`] scoped to requests profiled by this store.
    ///
    /// Useful when installing a custom `tracing` subscriber outside [`laravel::Application::run`].
    #[must_use]
    pub fn log_layer(&self) -> LensLogLayer {
        LensLogLayer::for_store(self)
    }

    /// Returns whether `request` is permitted to access Lens endpoints.
    pub fn is_authorized(&self, request: &Request) -> bool {
        (self.authorizer)(request)
    }

    /// Records a SQL query on the currently active request, if one is being profiled.
    #[cfg(feature = "database")]
    #[cfg_attr(docsrs, doc(cfg(feature = "database")))]
    pub fn record_query(&self, query: &QueryInfo) {
        with_current_buffer(Some(self.nonce), |buffer| {
            let elapsed = *query.elapsed;
            let offset = buffer.started.elapsed().saturating_sub(elapsed);
            let captured = CapturedQuery {
                connection: query.connection.clone(),
                driver: query.driver.to_string(),
                sql: cap_string(query.sql.clone()),
                bindings: query
                    .bindings
                    .iter()
                    .map(|b| CapturedBinding {
                        type_name: b.type_name.to_owned(),
                        value: b.value.clone().map(cap_string),
                    })
                    .collect(),
                elapsed,
                offset,
                location: format!("{}:{}", query.location.file(), query.location.line()),
                read: query.read,
                joined_transaction: query.joined_transaction,
            };
            buffer.push_query(captured);
        });
    }

    pub(crate) fn finalize(&self, id: String, snapshot: RequestSnapshot) {
        let cx = CollectContext::new(&snapshot);
        let collectors = self
            .collectors
            .iter()
            .map(|collector| {
                let col_id = collector.id();
                let label = collector.label();
                match catch_unwind(AssertUnwindSafe(|| {
                    (collector.badge(&cx), collector.collect(&cx))
                })) {
                    Ok((badge, data)) => CollectorOutput {
                        id: col_id,
                        label,
                        badge,
                        data,
                    },
                    Err(payload) => {
                        let msg = panic_message(&*payload);
                        tracing::warn!(
                            collector = %col_id,
                            panic = msg,
                            "lens collector panicked in badge/collect"
                        );
                        CollectorOutput {
                            id: col_id,
                            label,
                            badge: Some(Badge::new(1).with_tone(BadgeTone::Danger)),
                            data: json!({ "error": format!("collector panicked: {msg}") }),
                        }
                    }
                }
            })
            .collect();

        let query_count = snapshot.queries.len();
        let total_query_ms = snapshot.total_query_ms();

        let profile = Arc::new(RequestProfile {
            id,
            timestamp_ms: now_ms(),
            summary: snapshot.summary,
            query_count,
            total_query_ms,
            collectors,
        });

        let mut profiles = write_lock(&self.profiles);
        profiles.push_front(profile);
        while profiles.len() > self.max_requests {
            profiles.pop_back();
        }
    }

    /// Returns stored request profiles, newest first (cheap `Arc` clones).
    pub fn list(&self) -> Vec<Arc<RequestProfile>> {
        read_lock(&self.profiles).iter().cloned().collect()
    }

    /// Returns lightweight summaries, newest first, optionally stopping at `after_id`.
    pub fn summaries(&self, after_id: Option<&str>) -> Vec<RequestSummaryItem> {
        let profiles = read_lock(&self.profiles);
        profiles
            .iter()
            .take_while(|p| after_id.is_none_or(|cursor| p.id != cursor))
            .map(|p| p.to_summary())
            .collect()
    }

    /// Looks up a single stored profile by its request ID.
    pub fn get(&self, id: &str) -> Option<Arc<RequestProfile>> {
        read_lock(&self.profiles)
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    /// Returns the number of currently in-flight requests tracked by this store.
    pub fn active_count(&self) -> usize {
        self.active_requests.load(Ordering::Relaxed)
    }

    /// Clears all stored request profiles.
    pub fn clear(&self) {
        write_lock(&self.profiles).clear();
    }
}

pub(crate) fn default_authorizer(app_host: Option<String>) -> Authorizer {
    Arc::new(move |request: &Request| {
        let host_val = request
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| {
                request
                    .uri()
                    .authority()
                    .map(laravel::axum::http::uri::Authority::as_str)
            });

        let Some(host) = host_val.and_then(strip_port) else {
            return false;
        };
        let lower = host.to_ascii_lowercase();
        matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1")
            || app_host.as_deref().is_some_and(|allowed| lower == allowed)
    })
}

fn mutex_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn round_ms(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

pub(crate) fn serialize_duration_ms<S: Serializer>(
    duration: &Duration,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(round_ms(duration.as_secs_f64() * 1000.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_do_not_panic_outside_profiled_request() {
        let mut called = false;
        with_current_buffer(None, |_| called = true);
        assert!(!called);
        crate::info("safe outside app");
        crate::record("k", Value::Null);
        crate::record_typed("typed");
    }

    #[test]
    fn tracks_truncation_per_category_and_caps_string_length() {
        let mut buf = ActiveBuffer::new(Instant::now(), 2);
        buf.push_message(MessageLevel::Info, "1".to_owned());
        buf.push_message(MessageLevel::Info, "2".to_owned());
        buf.push_message(MessageLevel::Info, "3".to_owned());
        assert_eq!(buf.data.messages.len(), 2);
        assert_eq!(buf.data.truncated_messages, 1);
        assert_eq!(buf.data.truncated_queries, 0);

        let huge = "a".repeat(MAX_STRING_BYTES + 200);
        let capped = cap_string(huge);
        assert!(capped.ends_with(TRUNCATED_SUFFIX));
        assert!(capped.len() < MAX_STRING_BYTES + 64);
    }

    #[test]
    fn request_scope_supports_standalone_unit_testing() {
        let scope = RequestScope::new_for_test();
        scope.record_message(MessageLevel::Warn, "slow op");
        scope.record_typed(42_u32);
        let snap = scope.into_snapshot();
        assert_eq!(snap.messages.len(), 1);
        assert_eq!(snap.entries::<u32>().copied().collect::<Vec<_>>(), vec![42]);
    }
}
