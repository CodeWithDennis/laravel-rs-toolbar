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
use laravel::routing::RouteInfo;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

use crate::collector::{
    AuthCollector, Badge, BadgeTone, CollectContext, CollectorOutput, DynCollector, Entry,
    RequestSnapshot,
};
use crate::config::{extract_url_host, strip_port};
use crate::logging::LensLogLayer;
use crate::persistence::DiskPersistence;
use crate::redact::{cap_json_value, scrub_secret_text};

pub(crate) const MAX_STRING_BYTES: usize = 16 * 1024;
const MAX_FIELDS_PER_MESSAGE: usize = 64;
pub(crate) const TRUNCATED_SUFFIX: &str = "… [truncated]";
const REDIRECT_TTL: Duration = Duration::from_secs(15);
const MAX_PENDING_REDIRECTS: usize = 16;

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

/// Message captured from `tracing` / `laravel-rust` logging.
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
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CapturedBinding {
    /// Rust type name of the bound parameter.
    pub type_name: String,
    /// Formatted value when available.
    #[serde(default)]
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
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CapturedQuery {
    /// Configured database connection name.
    #[serde(default)]
    pub connection: String,
    /// Database driver name (e.g. `"sqlite"`, `"postgres"`, `"mysql"`).
    #[serde(default)]
    pub driver: String,
    /// SQL statement text.
    pub sql: String,
    /// Parameter bindings.
    #[serde(default)]
    pub bindings: Vec<CapturedBinding>,
    /// Execution time.
    #[serde(
        default,
        rename = "elapsed_ms",
        serialize_with = "serialize_duration_ms",
        deserialize_with = "deserialize_duration_ms"
    )]
    pub elapsed: Duration,
    /// Start offset relative to the beginning of the profiled request.
    #[serde(
        default,
        rename = "offset_ms",
        serialize_with = "serialize_duration_ms",
        deserialize_with = "deserialize_duration_ms"
    )]
    pub offset: Duration,
    /// Rust `file:line` call site.
    #[serde(default)]
    pub location: String,
    /// Whether the query ran on the read connection.
    #[serde(default)]
    pub read: bool,
    /// Whether the query joined an active transaction.
    #[serde(default)]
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

/// Exception or reported framework error captured during a profiled request.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CapturedException {
    /// Rust type name of the error (e.g. `"app::BillingError"`).
    pub error_type: String,
    /// Human-readable error message.
    pub message: String,
    /// HTTP status code associated with the error.
    pub status: u16,
    /// Optional `file:line` source location where the error originated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Underlying error cause chain, excluding the top-level message.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
    /// Wall-clock timestamp in Unix milliseconds.
    pub timestamp_ms: u64,
    /// Offset from the start of the profiled request.
    #[serde(rename = "offset_ms", serialize_with = "serialize_duration_ms")]
    pub offset: Duration,
}

impl CapturedException {
    /// Creates a [`CapturedException`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(
        error_type: impl Into<String>,
        message: impl Into<String>,
        status: u16,
        timestamp_ms: u64,
        offset: Duration,
    ) -> Self {
        Self {
            error_type: error_type.into(),
            message: message.into(),
            status,
            location: None,
            chain: Vec::new(),
            timestamp_ms,
            offset,
        }
    }

    /// Sets the `file:line` source location on this exception fixture.
    #[must_use]
    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }

    /// Attaches an error cause chain to this exception fixture.
    #[must_use]
    pub fn with_chain(mut self, chain: Vec<String>) -> Self {
        self.chain = chain;
        self
    }
}

/// Cache operation kind recorded during a profiled request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CacheOperation {
    /// Cache lookup returned a cached value.
    Hit,
    /// Cache lookup did not find a value.
    Miss,
    /// Value was written to the cache.
    Write,
    /// Single key was removed from the cache.
    Forget,
    /// Cache store was flushed.
    Flush,
}

/// Cache operation captured during a profiled request.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CapturedCacheEvent {
    /// Kind of cache operation performed.
    pub operation: CacheOperation,
    /// Cache store name (e.g. `"array"`, `"redis"`, `"file"`).
    pub store: String,
    /// Optional cache key involved in the operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Optional time-to-live in seconds for write operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    /// Execution duration of the cache operation.
    #[serde(rename = "duration_ms", serialize_with = "serialize_duration_ms")]
    pub duration: Duration,
    /// Offset from the start of the profiled request.
    #[serde(rename = "offset_ms", serialize_with = "serialize_duration_ms")]
    pub offset: Duration,
}

impl CapturedCacheEvent {
    /// Creates a [`CapturedCacheEvent`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(
        operation: CacheOperation,
        store: impl Into<String>,
        duration: Duration,
        offset: Duration,
    ) -> Self {
        Self {
            operation,
            store: store.into(),
            key: None,
            ttl_seconds: None,
            duration,
            offset,
        }
    }

    /// Sets the cache key on this cache event fixture.
    #[must_use]
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Sets the TTL in seconds on this cache event fixture.
    #[must_use]
    pub const fn with_ttl_seconds(mut self, ttl_seconds: u64) -> Self {
        self.ttl_seconds = Some(ttl_seconds);
        self
    }
}

/// Outbound HTTP client request captured during a profiled request.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CapturedHttpCall {
    /// HTTP method (e.g. `"GET"`, `"POST"`).
    pub method: String,
    /// Target request URL.
    pub url: String,
    /// HTTP response status code, if a response was received.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Error message if the outbound request failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Total duration of the outbound HTTP call.
    #[serde(rename = "duration_ms", serialize_with = "serialize_duration_ms")]
    pub duration: Duration,
    /// Offset from the start of the profiled request.
    #[serde(rename = "offset_ms", serialize_with = "serialize_duration_ms")]
    pub offset: Duration,
}

impl CapturedHttpCall {
    /// Creates a [`CapturedHttpCall`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(
        method: impl Into<String>,
        url: impl Into<String>,
        duration: Duration,
        offset: Duration,
    ) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            status: None,
            error: None,
            duration,
            offset,
        }
    }

    /// Sets the HTTP response status code on this HTTP call fixture.
    #[must_use]
    pub const fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// Sets the failure error message on this HTTP call fixture.
    #[must_use]
    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }
}

/// Outbound communication channel kind for [`CapturedMail`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum MailKind {
    /// Email message.
    Mail,
    /// SMS text message.
    Sms,
}

/// Outbound email or SMS message captured during a profiled request.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CapturedMail {
    /// Whether this entry represents an email or an SMS message.
    pub kind: MailKind,
    /// Optional transport or log correlation identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Sender address or phone number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Primary recipient address(es) or phone number(s).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Carbon-copy recipient address(es).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    /// Blind carbon-copy recipient address(es).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bcc: Option<String>,
    /// Email subject line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Plain-text body preview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_preview: Option<String>,
    /// HTML body preview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_preview: Option<String>,
    /// Number of attachments on the message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<usize>,
    /// Offset from the start of the profiled request.
    #[serde(rename = "offset_ms", serialize_with = "serialize_duration_ms")]
    pub offset: Duration,
}

impl CapturedMail {
    /// Creates a [`CapturedMail`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub const fn new(kind: MailKind, offset: Duration) -> Self {
        Self {
            kind,
            id: None,
            from: None,
            to: None,
            cc: None,
            bcc: None,
            subject: None,
            text_preview: None,
            html_preview: None,
            attachments: None,
            offset,
        }
    }

    /// Sets the message correlation ID on this mail fixture.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Sets the sender on this mail fixture.
    #[must_use]
    pub fn with_from(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Sets the primary recipient(s) on this mail fixture.
    #[must_use]
    pub fn with_to(mut self, to: impl Into<String>) -> Self {
        self.to = Some(to.into());
        self
    }

    /// Sets the CC recipient(s) on this mail fixture.
    #[must_use]
    pub fn with_cc(mut self, cc: impl Into<String>) -> Self {
        self.cc = Some(cc.into());
        self
    }

    /// Sets the BCC recipient(s) on this mail fixture.
    #[must_use]
    pub fn with_bcc(mut self, bcc: impl Into<String>) -> Self {
        self.bcc = Some(bcc.into());
        self
    }

    /// Sets the subject line on this mail fixture.
    #[must_use]
    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// Sets the plain-text body preview on this mail fixture.
    #[must_use]
    pub fn with_text_preview(mut self, text_preview: impl Into<String>) -> Self {
        self.text_preview = Some(text_preview.into());
        self
    }

    /// Sets the HTML body preview on this mail fixture.
    #[must_use]
    pub fn with_html_preview(mut self, html_preview: impl Into<String>) -> Self {
        self.html_preview = Some(html_preview.into());
        self
    }

    /// Sets the attachment count on this mail fixture.
    #[must_use]
    pub const fn with_attachments(mut self, attachments: usize) -> Self {
        self.attachments = Some(attachments);
        self
    }
}

/// Rendered view template captured during a profiled request.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct CapturedView {
    /// Template or component name (e.g. `"emails/welcome.html"` or `"Users/Index"`).
    pub name: String,
    /// Rendering engine (e.g. `"minijinja"`, `"inertia"`).
    pub engine: String,
    /// Rendering duration.
    #[serde(rename = "duration_ms", serialize_with = "serialize_duration_ms")]
    pub duration: Duration,
    /// Offset from the start of the profiled request.
    #[serde(rename = "offset_ms", serialize_with = "serialize_duration_ms")]
    pub offset: Duration,
}

impl CapturedView {
    /// Creates a [`CapturedView`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        engine: impl Into<String>,
        duration: Duration,
        offset: Duration,
    ) -> Self {
        Self {
            name: name.into(),
            engine: engine.into(),
            duration,
            offset,
        }
    }
}

/// Automatic `tracing` span captured during a profiled request.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct TracingSpan {
    /// Display label for the captured span.
    pub label: String,
    /// Optional `tracing` target or module path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Offset from the start of the profiled request.
    #[serde(rename = "start_ms", serialize_with = "serialize_duration_ms")]
    pub start: Duration,
    /// Duration of the span.
    #[serde(rename = "duration_ms", serialize_with = "serialize_duration_ms")]
    pub duration: Duration,
}

impl TracingSpan {
    /// Creates a [`TracingSpan`] fixture (useful when unit-testing custom collectors).
    #[must_use]
    pub fn new(label: impl Into<String>, start: Duration, duration: Duration) -> Self {
        Self {
            label: label.into(),
            target: None,
            start,
            duration,
        }
    }

    /// Sets the `tracing` target on this span fixture.
    #[must_use]
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }
}

/// Shared HTTP metadata for a profiled request.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RequestSummary {
    /// HTTP method (e.g. `"GET"`).
    pub method: String,
    /// Request path.
    pub path: String,
    /// Redacted query string (without leading `?`).
    #[serde(default)]
    pub query_string: String,
    /// HTTP response status code.
    pub status: u16,
    /// Total request duration.
    #[serde(
        default,
        rename = "duration_ms",
        serialize_with = "serialize_duration_ms",
        deserialize_with = "deserialize_duration_ms"
    )]
    pub duration: Duration,
    /// Whether the request carried the `X-Inertia` header.
    #[serde(default)]
    pub is_inertia: bool,
    /// Detected Inertia page component name, if any.
    #[serde(default)]
    pub inertia_component: Option<String>,
    /// Response body size in bytes, when known.
    #[serde(default)]
    pub response_bytes: usize,
    /// Request ID of the preceding redirect response that led to this request, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_from: Option<String>,
    /// Human-readable label for the preceding redirect request (e.g. `"POST /login (302)"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_from_label: Option<String>,
    /// Target `Location` URL when this request returned a redirect response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_to: Option<String>,
    /// Display label for the authenticated user on this request, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_label: Option<String>,
}

/// Tab badge summary attached to [`RequestSummaryItem`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CollectorBadgeSummary {
    /// Collector tab identifier.
    pub id: String,
    /// Collector tab display label.
    pub label: String,
    /// Optional badge count and tone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<Badge>,
}

/// Lightweight request summary returned by `GET /_lens/requests`.
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    #[serde(default)]
    pub query_count: usize,
    /// Cumulative SQL execution time in milliseconds.
    #[serde(default)]
    pub total_query_ms: f64,
    /// Collector tab metadata for quick bar rendering.
    #[serde(default)]
    pub collectors: Vec<CollectorBadgeSummary>,
}

/// Full profile with serialized collector payloads returned by `GET /_lens/requests/{id}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    #[serde(default)]
    pub query_count: usize,
    /// Cumulative SQL execution time in milliseconds.
    #[serde(default)]
    pub total_query_ms: f64,
    /// Per-collector serialized tab outputs.
    #[serde(default)]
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
    pub(crate) exceptions: Vec<CapturedException>,
    pub(crate) cache_events: Vec<CapturedCacheEvent>,
    pub(crate) http_calls: Vec<CapturedHttpCall>,
    pub(crate) mails: Vec<CapturedMail>,
    pub(crate) views: Vec<CapturedView>,
    pub(crate) tracing_spans: Vec<TracingSpan>,
    pub(crate) raw_entries: HashMap<&'static str, Vec<Value>>,
    pub(crate) typed_entries: HashMap<TypeId, Vec<Box<dyn Any + Send + Sync>>>,
    pub(crate) truncated_queries: usize,
    pub(crate) truncated_messages: usize,
    pub(crate) truncated_spans: usize,
    pub(crate) truncated_exceptions: usize,
    pub(crate) truncated_cache_events: usize,
    pub(crate) truncated_http_calls: usize,
    pub(crate) truncated_mails: usize,
    pub(crate) truncated_views: usize,
    pub(crate) truncated_tracing_spans: usize,
    pub(crate) truncated_entries: usize,
}

fn push_bounded<T>(vec: &mut Vec<T>, truncated: &mut usize, max: usize, build: impl FnOnce() -> T) {
    if vec.len() < max {
        vec.push(build());
    } else {
        *truncated += 1;
    }
}

pub(crate) struct ActiveBuffer {
    started: Instant,
    max_entries: usize,
    closed: bool,
    data: RequestData,
}

impl ActiveBuffer {
    fn new(started: Instant, max_entries: usize) -> Self {
        Self {
            started,
            max_entries,
            closed: false,
            data: RequestData::default(),
        }
    }

    #[cfg(feature = "database")]
    pub(crate) fn push_query(&mut self, query: CapturedQuery) {
        push_bounded(
            &mut self.data.queries,
            &mut self.data.truncated_queries,
            self.max_entries,
            || query,
        );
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
        let req_started = self.started;
        push_bounded(
            &mut self.data.spans,
            &mut self.data.truncated_spans,
            self.max_entries,
            || TimelineSpan {
                label: cap_string(label),
                start: started.saturating_duration_since(req_started),
                duration,
            },
        );
    }

    pub(crate) fn push_exception(&mut self, mut exception: CapturedException) {
        push_bounded(
            &mut self.data.exceptions,
            &mut self.data.truncated_exceptions,
            self.max_entries,
            || {
                exception.error_type = cap_string(exception.error_type);
                exception.message = cap_string(exception.message);
                exception.location = exception.location.map(cap_string);
                exception.chain = exception
                    .chain
                    .into_iter()
                    .take(MAX_FIELDS_PER_MESSAGE)
                    .map(cap_string)
                    .collect();
                exception
            },
        );
    }

    pub(crate) fn push_cache_event(&mut self, mut event: CapturedCacheEvent) {
        push_bounded(
            &mut self.data.cache_events,
            &mut self.data.truncated_cache_events,
            self.max_entries,
            || {
                event.store = cap_string(event.store);
                event.key = event.key.map(cap_string);
                event
            },
        );
    }

    pub(crate) fn push_http_call(&mut self, mut call: CapturedHttpCall) {
        push_bounded(
            &mut self.data.http_calls,
            &mut self.data.truncated_http_calls,
            self.max_entries,
            || {
                call.method = cap_string(call.method);
                call.url = cap_string(call.url);
                call.error = call.error.map(cap_string);
                call
            },
        );
    }

    pub(crate) fn push_mail(&mut self, mut mail: CapturedMail) {
        push_bounded(
            &mut self.data.mails,
            &mut self.data.truncated_mails,
            self.max_entries,
            || {
                mail.id = mail.id.map(cap_string);
                mail.from = mail.from.map(cap_string);
                mail.to = mail.to.map(cap_string);
                mail.cc = mail.cc.map(cap_string);
                mail.bcc = mail.bcc.map(cap_string);
                mail.subject = mail.subject.map(cap_string);
                mail.text_preview = mail.text_preview.map(cap_string);
                mail.html_preview = mail.html_preview.map(cap_string);
                mail
            },
        );
    }

    pub(crate) fn merge_mail_body(
        &mut self,
        kind: MailKind,
        id: &str,
        text: Option<String>,
        html: Option<String>,
    ) {
        if let Some(mail) = self
            .data
            .mails
            .iter_mut()
            .rev()
            .find(|m| m.kind == kind && m.id.as_deref() == Some(id))
        {
            if let Some(text) = text {
                mail.text_preview = Some(cap_string(text));
            }
            if let Some(html) = html {
                mail.html_preview = Some(cap_string(html));
            }
        }
    }

    pub(crate) fn push_view(&mut self, mut view: CapturedView) {
        push_bounded(
            &mut self.data.views,
            &mut self.data.truncated_views,
            self.max_entries,
            || {
                view.name = cap_string(view.name);
                view.engine = cap_string(view.engine);
                view
            },
        );
    }

    pub(crate) fn push_tracing_span(
        &mut self,
        label: String,
        target: Option<String>,
        started: Instant,
        duration: Duration,
    ) {
        let req_started = self.started;
        push_bounded(
            &mut self.data.tracing_spans,
            &mut self.data.truncated_tracing_spans,
            self.max_entries,
            || TracingSpan {
                label: cap_string(label),
                target: target.map(cap_string),
                start: started.saturating_duration_since(req_started),
                duration,
            },
        );
    }

    pub(crate) fn push_raw_entry(&mut self, key: &'static str, mut value: Value) {
        let bucket = self.data.raw_entries.entry(key).or_default();
        if bucket.len() < self.max_entries {
            cap_json_value(&mut value);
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
    started: Instant,
    buffer: Mutex<ActiveBuffer>,
    messages_full: AtomicBool,
    closed: AtomicBool,
}

impl ScopeInner {
    fn new(started: Instant, max_entries: usize) -> Self {
        Self {
            started,
            buffer: Mutex::new(ActiveBuffer::new(started, max_entries)),
            messages_full: AtomicBool::new(max_entries == 0),
            closed: AtomicBool::new(false),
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

    pub(crate) fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// Consumes this scope and extracts its recorded entries into a [`RequestSnapshot`].
    #[must_use]
    pub fn into_snapshot(self) -> RequestSnapshot {
        self.inner.closed.store(true, Ordering::Release);
        let data = {
            let mut buf = mutex_lock(&self.inner.buffer);
            buf.closed = true;
            std::mem::take(&mut buf.data)
        };
        let mut snapshot = RequestSnapshot::default();
        snapshot.apply_data(data);
        snapshot
    }

    /// Runs `future` with this [`RequestScope`] active so Lens helpers and queries
    /// inside spawned tasks record into this request.
    pub async fn run<F: Future>(&self, future: F) -> F::Output {
        run_in_scope(self.clone(), future).await
    }

    /// Records a captured SQL query on this request's Queries tab.
    #[cfg(feature = "database")]
    #[cfg_attr(docsrs, doc(cfg(feature = "database")))]
    pub fn record_query(&self, query: CapturedQuery) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_query(query);
    }

    /// Appends a message to this request's Messages tab.
    pub fn record_message(&self, level: MessageLevel, message: impl Into<String>) {
        if self.is_closed() {
            return;
        }
        let msg = message.into();
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        let full = buf.push_message(level, msg);
        drop(buf);
        if full {
            self.inner.messages_full.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn messages_full(&self) -> bool {
        self.inner.messages_full.load(Ordering::Relaxed)
    }

    pub(crate) fn increment_truncated_messages(&self) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.increment_truncated_messages();
    }

    pub(crate) fn record_message_with_metadata(
        &self,
        level: MessageLevel,
        message: String,
        meta: MessageMetadata,
    ) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        let full = buf.push_message_with_metadata(level, message, meta);
        drop(buf);
        if full {
            self.inner.messages_full.store(true, Ordering::Relaxed);
        }
    }

    /// Records a named timing span on this request's Timeline tab.
    pub fn record_span(&self, label: impl Into<String>, started: Instant, duration: Duration) {
        if self.is_closed() {
            return;
        }
        let label = label.into();
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_span(label, started, duration);
    }

    /// Records a captured exception on this request's Exceptions tab.
    pub fn record_exception(&self, exception: CapturedException) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_exception(exception);
    }

    /// Records a cache operation on this request's Cache tab.
    pub fn record_cache_event(&self, event: CapturedCacheEvent) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_cache_event(event);
    }

    /// Records an outbound HTTP client call on this request's HTTP tab.
    pub fn record_http_call(&self, call: CapturedHttpCall) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_http_call(call);
    }

    /// Records an outbound email or SMS message on this request's Mail tab.
    pub fn record_mail(&self, mail: CapturedMail) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_mail(mail);
    }

    pub(crate) fn merge_mail_body(
        &self,
        kind: MailKind,
        id: &str,
        text: Option<String>,
        html: Option<String>,
    ) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.merge_mail_body(kind, id, text, html);
    }

    /// Records a rendered view template on this request's Views tab.
    pub fn record_view(&self, view: CapturedView) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_view(view);
    }

    /// Records an automatic `tracing` span on this request's Timeline tab.
    pub fn record_tracing_span(
        &self,
        label: impl Into<String>,
        target: Option<String>,
        started: Instant,
        duration: Duration,
    ) {
        if self.is_closed() {
            return;
        }
        let label = label.into();
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_tracing_span(label, target, started, duration);
    }

    pub(crate) fn elapsed_since_start(&self) -> Duration {
        self.inner.started.elapsed()
    }

    /// Appends a raw JSON entry under `key` for this request.
    pub fn record_entry(&self, key: &'static str, value: Value) {
        if self.is_closed() {
            return;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            return;
        }
        buf.push_raw_entry(key, value);
    }

    /// Appends a strongly typed [`Entry`] for this request.
    pub fn record_typed<E: Entry>(&self, entry: E) {
        if self.is_closed() {
            return;
        }
        let rejected = {
            let mut buf = mutex_lock(&self.inner.buffer);
            if buf.closed {
                Some(entry)
            } else {
                buf.push_typed_entry(entry)
            }
        };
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
        self.scope.inner.closed.store(true, Ordering::Release);
        let mut buf = mutex_lock(&self.scope.inner.buffer);
        buf.closed = true;
        std::mem::take(&mut buf.data)
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        if !self.scope.inner.closed.swap(true, Ordering::AcqRel) {
            mutex_lock(&self.scope.inner.buffer).closed = true;
        }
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

#[cfg(test)]
pub(crate) fn with_current_buffer<F: FnOnce(&mut ActiveBuffer)>(expected_nonce: Option<u64>, f: F) {
    if let Some(scope) = active_scope(expected_nonce)
        && !scope.is_closed()
    {
        let mut buf = mutex_lock(&scope.inner.buffer);
        if !buf.closed {
            f(&mut buf);
        }
    }
}

/// Runtime metadata exposed by Lens endpoints for UI configuration and status display.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct LensMeta {
    /// Slow query threshold in milliseconds.
    pub slow_query_ms: f64,
    /// Configured IDE identifier or URL template for source links.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor: Option<String>,
    /// Base filesystem path prepended to relative source file paths when building IDE links.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor_base_path: Option<String>,
    /// Whether the local `EXPLAIN` endpoint is enabled.
    pub explain_enabled: bool,
    /// Application environment name (e.g. `"local"`).
    pub app_env: String,
    /// Whether application debug mode is enabled.
    pub app_debug: bool,
    /// Version of the `laravel-rust` framework.
    pub laravel_version: &'static str,
    /// Version of the `laravel-rust-lens` crate.
    pub lens_version: &'static str,
    /// Number of currently in-flight profiled requests.
    pub active_requests: usize,
    /// Current process resident set size in bytes (populated on Linux).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_rss_bytes: Option<u64>,
    /// Process uptime in seconds since the store was initialized.
    pub uptime_secs: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct StoreOptions {
    pub(crate) max_requests: usize,
    pub(crate) max_entries_per_request: usize,
    pub(crate) slow_query_ms: f64,
    pub(crate) editor: Option<String>,
    pub(crate) editor_base_path: Option<String>,
    pub(crate) capture_spans: bool,
    pub(crate) explain_enabled: bool,
    pub(crate) app_env: String,
    pub(crate) app_debug: bool,
    pub(crate) persistence: Option<DiskPersistence>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            max_requests: 50,
            max_entries_per_request: 500,
            slow_query_ms: 50.0,
            editor: None,
            editor_base_path: None,
            capture_spans: true,
            explain_enabled: true,
            app_env: "local".to_owned(),
            app_debug: true,
            persistence: None,
        }
    }
}

struct StoredProfile {
    profile: Arc<RequestProfile>,
    #[cfg(feature = "database")]
    queries: Vec<CapturedQuery>,
}

pub(crate) struct RedirectInfo<'a> {
    pub(crate) id: String,
    pub(crate) method: &'a str,
    pub(crate) path: &'a str,
    pub(crate) status: u16,
    pub(crate) location: &'a str,
    pub(crate) request_host: Option<&'a str>,
}

struct PendingRedirect {
    id: String,
    label: String,
    target_path: String,
    expected_method: String,
    recorded_at: Instant,
}

/// Serializable route entry exposed by `GET /_lens/routes`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RouteEntry {
    /// HTTP methods accepted by the route.
    pub methods: Vec<String>,
    /// Route URI pattern (e.g. `"/users/{id}"`).
    pub uri: String,
    /// Optional domain pattern.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Route handler symbol or target description.
    pub handler: String,
    /// Middleware type names attached to the route.
    pub middleware: Vec<String>,
}

impl From<&RouteInfo> for RouteEntry {
    fn from(info: &RouteInfo) -> Self {
        Self {
            methods: info.methods.clone(),
            uri: info.uri.clone(),
            domain: info.domain.clone(),
            handler: info.handler.clone(),
            middleware: info.middleware.clone(),
        }
    }
}

const MAX_OBSERVED_ROUTES: usize = 500;

/// In-memory ring buffer storing completed request profiles and registered collectors.
pub struct LensStore {
    nonce: u64,
    started_at: Instant,
    options: StoreOptions,
    slow_query_ms: AtomicU64,
    collectors: Vec<Arc<dyn DynCollector>>,
    authorizer: Authorizer,
    next_id: AtomicU64,
    active_requests: Arc<AtomicUsize>,
    profiles: RwLock<VecDeque<StoredProfile>>,
    routes: RwLock<Option<Arc<[RouteInfo]>>>,
    observed_routes: RwLock<Vec<RouteEntry>>,
    pending_redirects: Mutex<VecDeque<PendingRedirect>>,
}

impl fmt::Debug for LensStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LensStore")
            .field("max_requests", &self.options.max_requests)
            .field(
                "max_entries_per_request",
                &self.options.max_entries_per_request,
            )
            .field("collector_count", &self.collectors.len())
            .field("active_requests", &self.active_count())
            .field("stored_profiles", &read_lock(&self.profiles).len())
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "database")]
fn rehydrate_queries(profile: &RequestProfile) -> Vec<CapturedQuery> {
    profile
        .collectors
        .iter()
        .find(|c| c.id == crate::collector::QueriesCollector::ID)
        .and_then(|c| c.data.get("statements"))
        .and_then(|statements| {
            serde_json::from_value::<Vec<CapturedQuery>>(statements.clone()).ok()
        })
        .unwrap_or_default()
}

impl LensStore {
    pub(crate) fn new(
        options: StoreOptions,
        collectors: Vec<Arc<dyn DynCollector>>,
        authorizer: Authorizer,
    ) -> Self {
        let mut initial_profiles = VecDeque::with_capacity(options.max_requests);
        if let Some(ref persistence) = options.persistence {
            for profile in persistence
                .load_profiles()
                .into_iter()
                .take(options.max_requests)
            {
                #[cfg(feature = "database")]
                let queries = rehydrate_queries(&profile);
                initial_profiles.push_back(StoredProfile {
                    profile,
                    #[cfg(feature = "database")]
                    queries,
                });
            }
        }

        let slow_query_ms = AtomicU64::new(options.slow_query_ms.to_bits());

        Self {
            nonce: generate_nonce(),
            started_at: Instant::now(),
            options,
            slow_query_ms,
            collectors,
            authorizer,
            next_id: AtomicU64::new(1),
            active_requests: Arc::new(AtomicUsize::new(0)),
            profiles: RwLock::new(initial_profiles),
            routes: RwLock::new(None),
            observed_routes: RwLock::new(Vec::new()),
            pending_redirects: Mutex::new(VecDeque::new()),
        }
    }

    pub(crate) fn start_request(&self, started: Instant) -> (String, ActiveRequestGuard) {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let inner = Arc::new(ScopeInner::new(
            started,
            self.options.max_entries_per_request,
        ));

        self.active_requests.fetch_add(1, Ordering::Relaxed);
        let scope = RequestScope {
            store_nonce: self.nonce,
            inner,
        };
        let id = format!("r{:08x}-{req_id}", self.nonce & 0xffff_ffff);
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

    #[cfg(feature = "database")]
    pub(crate) fn set_slow_query_ms(&self, ms: f64) {
        if ms.is_finite() && ms >= 0.0 {
            self.slow_query_ms.store(ms.to_bits(), Ordering::Relaxed);
        }
    }

    /// Returns a [`LensLogLayer`] scoped to requests profiled by this store.
    ///
    /// Useful when installing a custom `tracing` subscriber outside [`laravel::Application::run`].
    #[must_use]
    pub fn log_layer(&self) -> LensLogLayer {
        LensLogLayer::for_store(self).with_capture_spans(self.options.capture_spans)
    }

    /// Returns whether `request` is permitted to access Lens endpoints.
    pub fn is_authorized(&self, request: &Request) -> bool {
        (self.authorizer)(request)
    }

    /// Records a SQL query on the currently active request, if one is being profiled.
    #[cfg(feature = "database")]
    #[cfg_attr(docsrs, doc(cfg(feature = "database")))]
    pub fn record_query(&self, query: &QueryInfo) {
        let Some(scope) = active_scope(Some(self.nonce)) else {
            return;
        };
        if scope.is_closed() {
            return;
        }

        let elapsed = *query.elapsed;
        let offset = scope.elapsed_since_start().saturating_sub(elapsed);
        let captured = CapturedQuery {
            connection: query.connection.clone(),
            driver: query.driver.to_string(),
            sql: cap_string(query.sql.clone()),
            bindings: query
                .bindings
                .iter()
                .map(|b| CapturedBinding {
                    type_name: b.type_name.to_owned(),
                    value: b
                        .value
                        .as_deref()
                        .map(|raw| cap_string(scrub_secret_text(raw))),
                })
                .collect(),
            elapsed,
            offset,
            location: format!("{}:{}", query.location.file(), query.location.line()),
            read: query.read,
            joined_transaction: query.joined_transaction,
        };
        scope.record_query(captured);
    }

    /// Records a reported [`laravel::Error`] on the currently active request, if one is being
    /// profiled.
    pub fn record_error(&self, error: &laravel::Error) {
        let Some(scope) = active_scope(Some(self.nonce)) else {
            return;
        };
        if scope.is_closed() {
            return;
        }

        // Extract error metadata before locking the request buffer so custom `Display`
        // implementations that log or record telemetry cannot deadlock.
        let error_type = error.type_name().to_owned();
        let message = scrub_secret_text(&error.to_string());
        let status = error.status().as_u16();
        let location = error
            .location()
            .map(|loc| format!("{}:{}", loc.file(), loc.line()));
        let chain: Vec<String> = error
            .chain()
            .skip(1)
            .take(16)
            .map(|cause| scrub_secret_text(&cause.to_string()))
            .collect();
        let timestamp_ms = now_ms();
        let offset = scope.elapsed_since_start();

        let mut exception =
            CapturedException::new(error_type, message, status, timestamp_ms, offset)
                .with_chain(chain);
        if let Some(loc) = location {
            exception = exception.with_location(loc);
        }
        scope.record_exception(exception);
    }

    pub(crate) fn record_redirect(&self, info: RedirectInfo<'_>) {
        let Some(target_path) = normalize_redirect_target(info.location, info.request_host) else {
            return;
        };
        let expected_method = if matches!(info.status, 307 | 308) {
            info.method.to_ascii_uppercase()
        } else {
            "GET".to_owned()
        };
        let now = Instant::now();
        let label = cap_string(format!("{} {} ({})", info.method, info.path, info.status));
        let mut pending = mutex_lock(&self.pending_redirects);
        pending.retain(|entry| now.saturating_duration_since(entry.recorded_at) <= REDIRECT_TTL);
        while pending.len() >= MAX_PENDING_REDIRECTS {
            pending.pop_front();
        }
        pending.push_back(PendingRedirect {
            id: info.id,
            label,
            target_path,
            expected_method,
            recorded_at: now,
        });
    }

    pub(crate) fn take_redirect_source(
        &self,
        method: &str,
        target_path: &str,
    ) -> Option<(String, String)> {
        let normalized = normalize_redirect_path(target_path);
        let now = Instant::now();
        let mut pending = mutex_lock(&self.pending_redirects);
        pending.retain(|entry| now.saturating_duration_since(entry.recorded_at) <= REDIRECT_TTL);
        let pos = pending.iter().rposition(|entry| {
            entry.target_path == normalized && entry.expected_method.eq_ignore_ascii_case(method)
        })?;
        let entry = pending.remove(pos)?;
        Some((entry.id, entry.label))
    }

    /// Populates the full application route table for the Routes explorer and middleware lookup.
    pub fn set_routes(&self, routes: &laravel::routing::RouteTable) {
        let list: Vec<RouteInfo> = routes.iter().cloned().collect();
        *write_lock(&self.routes) = Some(Arc::from(list));
    }

    pub(crate) fn record_observed_route(
        &self,
        method: &str,
        uri: &str,
        domain: Option<&str>,
        handler: &str,
    ) {
        if read_lock(&self.routes).is_some() {
            return;
        }
        {
            let observed = read_lock(&self.observed_routes);
            if let Some(existing) = observed.iter().find(|entry| {
                entry.uri == uri && entry.handler == handler && entry.domain.as_deref() == domain
            }) {
                if existing.methods.iter().any(|m| m == method) {
                    return;
                }
            } else if observed.len() >= MAX_OBSERVED_ROUTES {
                return;
            }
        }

        let mut observed = write_lock(&self.observed_routes);
        if let Some(existing) = observed.iter_mut().find(|entry| {
            entry.uri == uri && entry.handler == handler && entry.domain.as_deref() == domain
        }) {
            if !existing.methods.iter().any(|m| m == method) {
                existing.methods.push(method.to_owned());
            }
            return;
        }
        if observed.len() < MAX_OBSERVED_ROUTES {
            observed.push(RouteEntry {
                methods: vec![method.to_owned()],
                uri: uri.to_owned(),
                domain: domain.map(ToOwned::to_owned),
                handler: handler.to_owned(),
                middleware: Vec::new(),
            });
        }
    }

    pub(crate) fn routes(&self) -> Option<Arc<[RouteInfo]>> {
        read_lock(&self.routes).as_ref().map(Arc::clone)
    }

    pub(crate) fn route_entries(&self) -> Vec<RouteEntry> {
        if let Some(routes) = self.routes() {
            return routes.iter().map(RouteEntry::from).collect();
        }
        read_lock(&self.observed_routes).clone()
    }

    /// Returns runtime metadata about this Lens store and the host application.
    pub fn meta(&self) -> LensMeta {
        LensMeta {
            slow_query_ms: f64::from_bits(self.slow_query_ms.load(Ordering::Relaxed)),
            editor: self.options.editor.clone(),
            editor_base_path: self.options.editor_base_path.clone(),
            explain_enabled: self.options.explain_enabled,
            app_env: self.options.app_env.clone(),
            app_debug: self.options.app_debug,
            laravel_version: laravel::VERSION,
            lens_version: env!("CARGO_PKG_VERSION"),
            active_requests: self.active_count(),
            memory_rss_bytes: current_rss_bytes(),
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }

    #[cfg(feature = "database")]
    pub(crate) fn get_query(&self, request_id: &str, query_index: usize) -> Option<CapturedQuery> {
        read_lock(&self.profiles)
            .iter()
            .find(|stored| stored.profile.id == request_id)
            .and_then(|stored| stored.queries.get(query_index).cloned())
    }

    #[cfg(feature = "database")]
    pub(crate) const fn explain_enabled(&self) -> bool {
        self.options.explain_enabled
    }

    pub(crate) fn finalize(&self, id: String, snapshot: RequestSnapshot) {
        let cx = CollectContext::new(&snapshot);
        let collectors: Vec<CollectorOutput> = self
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
        #[cfg(feature = "database")]
        let queries = snapshot.queries;

        let mut summary = snapshot.summary;
        if let Some(auth_label) = collectors
            .iter()
            .find(|c| c.id == AuthCollector::ID)
            .and_then(|c| c.data.get("user_label"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            summary.user_label = Some(auth_label.to_owned());
        }

        let profile = Arc::new(RequestProfile {
            id,
            timestamp_ms: now_ms(),
            summary,
            query_count,
            total_query_ms,
            collectors,
        });

        let persist_gen = {
            let mut profiles = write_lock(&self.profiles);
            let generation = self
                .options
                .persistence
                .as_ref()
                .map(DiskPersistence::current_generation);
            profiles.push_front(StoredProfile {
                profile: Arc::clone(&profile),
                #[cfg(feature = "database")]
                queries,
            });
            while profiles.len() > self.options.max_requests {
                profiles.pop_back();
            }
            generation
        };

        if let (Some(persistence), Some(generation)) = (&self.options.persistence, persist_gen) {
            persistence.enqueue_save(generation, Arc::clone(&profile));
        }
    }

    /// Returns stored request profiles, newest first (cheap `Arc` clones).
    pub fn list(&self) -> Vec<Arc<RequestProfile>> {
        read_lock(&self.profiles)
            .iter()
            .map(|stored| Arc::clone(&stored.profile))
            .collect()
    }

    /// Returns lightweight summaries, newest first, optionally stopping at `after_id`.
    pub fn summaries(&self, after_id: Option<&str>) -> Vec<RequestSummaryItem> {
        let profiles = read_lock(&self.profiles);
        profiles
            .iter()
            .take_while(|stored| after_id.is_none_or(|cursor| stored.profile.id != cursor))
            .map(|stored| stored.profile.to_summary())
            .collect()
    }

    /// Looks up a single stored profile by its request ID.
    pub fn get(&self, id: &str) -> Option<Arc<RequestProfile>> {
        read_lock(&self.profiles)
            .iter()
            .find(|stored| stored.profile.id == id)
            .map(|stored| Arc::clone(&stored.profile))
    }

    /// Returns the number of currently in-flight requests tracked by this store.
    pub fn active_count(&self) -> usize {
        self.active_requests.load(Ordering::Relaxed)
    }

    /// Clears all stored request profiles.
    pub fn clear(&self) {
        let clear_gen = self.clear_memory_and_bump_generation();
        if let (Some(persistence), Some(generation)) = (&self.options.persistence, clear_gen) {
            persistence.clear_blocking(generation);
        }
    }

    /// Clears all stored request profiles and awaits disk cleanup off the Tokio worker thread.
    pub(crate) async fn clear_async(&self) {
        let clear_gen = self.clear_memory_and_bump_generation();
        if let (Some(persistence), Some(generation)) = (&self.options.persistence, clear_gen) {
            persistence.clear_async(generation).await;
        }
    }

    fn clear_memory_and_bump_generation(&self) -> Option<u64> {
        let mut profiles = write_lock(&self.profiles);
        profiles.clear();
        mutex_lock(&self.pending_redirects).clear();
        self.options
            .persistence
            .as_ref()
            .map(DiskPersistence::bump_generation)
    }
}

fn normalize_redirect_target(location: &str, request_host: Option<&str>) -> Option<String> {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return None;
    }

    let path_and_more = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let target_host = extract_url_host(trimmed)?;
        if !request_host.is_some_and(|req| req.eq_ignore_ascii_case(&target_host)) {
            return None;
        }
        let after_authority = rest.find(['/', '?', '#']).map_or("/", |idx| &rest[idx..]);
        if after_authority.starts_with('/') {
            after_authority
        } else {
            "/"
        }
    } else if let Some(rest) = trimmed.strip_prefix("//") {
        let target_host = extract_url_host(rest)?;
        if !request_host.is_some_and(|req| req.eq_ignore_ascii_case(&target_host)) {
            return None;
        }
        let after_authority = rest.find(['/', '?', '#']).map_or("/", |idx| &rest[idx..]);
        if after_authority.starts_with('/') {
            after_authority
        } else {
            "/"
        }
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        return None;
    };

    Some(normalize_redirect_path(path_and_more))
}

fn normalize_redirect_path(path: &str) -> String {
    let stripped = path.split(['?', '#']).next().unwrap_or(path);
    let trimmed = stripped.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(target_os = "linux")]
fn current_rss_bytes() -> Option<u64> {
    let contents = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_proc_status_rss_bytes(&contents)
}

#[cfg(not(target_os = "linux"))]
const fn current_rss_bytes() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_rss_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("VmRSS:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let value: u64 = parts.next()?.parse().ok()?;
        let mult = match parts.next().unwrap_or("kB") {
            "kB" | "KB" => 1024_u64,
            "mB" | "MB" => 1024_u64 * 1024,
            "B" | "b" => 1_u64,
            _ => return None,
        };
        return value.checked_mul(mult);
    }
    None
}

pub(crate) fn request_authority(request: &Request) -> Option<&str> {
    request
        .header(header::HOST)
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(laravel::axum::http::uri::Authority::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub(crate) fn default_authorizer(app_host: Option<String>, allow_app_host: bool) -> Authorizer {
    Arc::new(move |request: &Request| {
        if let Some(connect_info) =
            request.extension::<laravel::axum::extract::ConnectInfo<std::net::SocketAddr>>()
            && !is_loopback_ip(connect_info.0.ip())
        {
            return false;
        }

        let Some(host) = request_authority(request).and_then(strip_port) else {
            return false;
        };
        let lower = host.to_ascii_lowercase();
        matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1")
            || (allow_app_host && app_host.as_deref().is_some_and(|allowed| lower == allowed))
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

pub(crate) fn duration_from_ms(ms: f64) -> Duration {
    if ms.is_finite() && ms > 0.0 {
        Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(Duration::ZERO)
    } else {
        Duration::ZERO
    }
}

pub(crate) fn serialize_duration_ms<S: Serializer>(
    duration: &Duration,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(round_ms(duration.as_secs_f64() * 1000.0))
}

pub(crate) fn deserialize_duration_ms<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Duration, D::Error> {
    // Must deserialize via `Value` rather than `f64` because `serde_json/arbitrary_precision`
    // combined with `#[serde(flatten)]` buffers numbers as maps that fail `f64::deserialize`.
    let value = Value::deserialize(deserializer)?;
    let ms = value
        .as_f64()
        .ok_or_else(|| serde::de::Error::custom("expected numeric duration_ms"))?;
    Ok(duration_from_ms(ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_do_not_panic_outside_profiled_request() {
        let mut called = false;
        with_current_buffer(None, |_| called = true);
        assert!(!called);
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

    #[test]
    fn deserializes_minimal_request_summary_and_duration_ms() {
        let summary: RequestSummary = serde_json::from_value(json!({
            "method": "GET",
            "path": "/posts",
            "status": 200,
            "duration_ms": 12.5,
        }))
        .expect("minimal summary deserializes");

        assert_eq!(summary.method, "GET");
        assert_eq!(summary.path, "/posts");
        assert_eq!(summary.query_string, "");
        assert_eq!(summary.status, 200);
        assert_eq!(summary.duration, Duration::from_micros(12_500));
        assert!(!summary.is_inertia);
        assert_eq!(summary.inertia_component, None);
        assert_eq!(summary.response_bytes, 0);
        assert_eq!(summary.redirect_from, None);
        assert_eq!(summary.redirect_from_label, None);
        assert_eq!(summary.redirect_to, None);
        assert_eq!(summary.user_label, None);

        let negative: RequestSummary = serde_json::from_value(json!({
            "method": "GET",
            "path": "/neg",
            "status": 200,
            "duration_ms": -4.2,
        }))
        .expect("negative duration clamps to zero");
        assert_eq!(negative.duration, Duration::ZERO);

        let missing_duration: RequestSummary = serde_json::from_value(json!({
            "method": "GET",
            "path": "/missing",
            "status": 204,
        }))
        .expect("missing duration defaults to zero");
        assert_eq!(missing_duration.duration, Duration::ZERO);
    }

    #[test]
    fn records_expanded_telemetry_truncation_and_mail_body_merge() {
        let mut buf = ActiveBuffer::new(Instant::now(), 1);
        buf.push_exception(
            CapturedException::new("app::Err", "boom", 500, 100, Duration::from_millis(2))
                .with_location("src/main.rs:10")
                .with_chain(vec!["inner".to_owned()]),
        );
        buf.push_exception(CapturedException::new(
            "app::Err2",
            "boom2",
            500,
            101,
            Duration::from_millis(3),
        ));
        assert_eq!(
            (buf.data.exceptions.len(), buf.data.truncated_exceptions),
            (1, 1)
        );

        buf.push_cache_event(
            CapturedCacheEvent::new(
                CacheOperation::Hit,
                "redis",
                Duration::from_millis(1),
                Duration::from_millis(4),
            )
            .with_key("users:1")
            .with_ttl_seconds(60),
        );
        buf.push_cache_event(CapturedCacheEvent::new(
            CacheOperation::Miss,
            "redis",
            Duration::from_millis(1),
            Duration::from_millis(5),
        ));
        assert_eq!(
            (buf.data.cache_events.len(), buf.data.truncated_cache_events),
            (1, 1)
        );

        buf.push_http_call(
            CapturedHttpCall::new(
                "POST",
                "https://api.example.com/v1/charge",
                Duration::from_millis(45),
                Duration::from_millis(6),
            )
            .with_status(201),
        );
        buf.push_http_call(
            CapturedHttpCall::new(
                "GET",
                "https://api.example.com/v1/health",
                Duration::from_millis(10),
                Duration::from_millis(52),
            )
            .with_error("timeout"),
        );
        assert_eq!(
            (buf.data.http_calls.len(), buf.data.truncated_http_calls),
            (1, 1)
        );

        assert_mail_view_and_span_truncation(&mut buf);
    }

    fn assert_mail_view_and_span_truncation(buf: &mut ActiveBuffer) {
        buf.push_mail(
            CapturedMail::new(MailKind::Mail, Duration::from_millis(7))
                .with_id("mail-1")
                .with_from("noreply@example.com")
                .with_to("user@example.com")
                .with_subject("Welcome")
                .with_attachments(1),
        );
        buf.merge_mail_body(MailKind::Sms, "mail-1", Some("Wrong kind".to_owned()), None);
        assert_eq!(buf.data.mails[0].text_preview, None);
        buf.merge_mail_body(
            MailKind::Mail,
            "mail-1",
            Some("Plain hello".to_owned()),
            Some("<p>HTML hello</p>".to_owned()),
        );
        buf.push_mail(CapturedMail::new(MailKind::Sms, Duration::from_millis(8)));
        assert_eq!((buf.data.mails.len(), buf.data.truncated_mails), (1, 1));
        assert_eq!(
            buf.data.mails[0].text_preview.as_deref(),
            Some("Plain hello")
        );
        assert_eq!(
            buf.data.mails[0].html_preview.as_deref(),
            Some("<p>HTML hello</p>")
        );

        buf.push_view(CapturedView::new(
            "home.html",
            "minijinja",
            Duration::from_millis(3),
            Duration::from_millis(9),
        ));
        buf.push_view(CapturedView::new(
            "layout.html",
            "minijinja",
            Duration::from_millis(1),
            Duration::from_millis(10),
        ));
        assert_eq!((buf.data.views.len(), buf.data.truncated_views), (1, 1));

        let now = Instant::now();
        buf.push_tracing_span(
            "app::render".to_owned(),
            Some("app::views".to_owned()),
            now,
            Duration::from_millis(4),
        );
        buf.push_tracing_span("app::extra".to_owned(), None, now, Duration::from_millis(1));
        assert_eq!(
            (
                buf.data.tracing_spans.len(),
                buf.data.truncated_tracing_spans
            ),
            (1, 1)
        );
    }

    #[test]
    fn tracks_redirect_chains_and_normalizes_locations() {
        let store = LensStore::new(
            StoreOptions::default(),
            Vec::new(),
            default_authorizer(None, false),
        );

        store.record_redirect(RedirectInfo {
            id: "r1-1".to_owned(),
            method: "POST",
            path: "/login",
            status: 302,
            location: "http://localhost:8000/dashboard/?welcome=1#top",
            request_host: Some("localhost"),
        });
        store.record_redirect(RedirectInfo {
            id: "r1-2".to_owned(),
            method: "POST",
            path: "/login",
            status: 303,
            location: "/dashboard",
            request_host: Some("localhost"),
        });
        // External / cross-origin and non-http redirects must be ignored.
        store.record_redirect(RedirectInfo {
            id: "r1-ext".to_owned(),
            method: "GET",
            path: "/out",
            status: 302,
            location: "https://external.example/dashboard",
            request_host: Some("localhost"),
        });
        store.record_redirect(RedirectInfo {
            id: "r1-3".to_owned(),
            method: "GET",
            path: "/old",
            status: 301,
            location: "javascript:alert(1)",
            request_host: Some("localhost"),
        });

        assert_eq!(
            store.take_redirect_source("GET", "/dashboard"),
            Some(("r1-2".to_owned(), "POST /login (303)".to_owned()))
        );
        assert_eq!(
            store.take_redirect_source("GET", "/dashboard/"),
            Some(("r1-1".to_owned(), "POST /login (302)".to_owned()))
        );
        assert_eq!(store.take_redirect_source("GET", "/dashboard"), None);

        // 307/308 preserve the original HTTP method.
        store.record_redirect(RedirectInfo {
            id: "r1-307".to_owned(),
            method: "POST",
            path: "/v1/submit",
            status: 307,
            location: "/v2/submit",
            request_host: Some("localhost"),
        });
        assert_eq!(store.take_redirect_source("GET", "/v2/submit"), None);
        assert_eq!(
            store.take_redirect_source("POST", "/v2/submit"),
            Some(("r1-307".to_owned(), "POST /v1/submit (307)".to_owned()))
        );

        store.record_redirect(RedirectInfo {
            id: "r1-root".to_owned(),
            method: "POST",
            path: "/logout",
            status: 302,
            location: "https://app.test?signed_out=1",
            request_host: Some("app.test"),
        });
        assert_eq!(
            store.take_redirect_source("GET", "/"),
            Some(("r1-root".to_owned(), "POST /logout (302)".to_owned()))
        );
    }

    #[test]
    fn parses_linux_proc_status_rss_and_builds_meta() {
        let status = "Name:\tlaravel\nVmPeak:\t  120000 kB\nVmRSS:\t   40960 kB\nThreads:\t4\n";
        assert_eq!(parse_proc_status_rss_bytes(status), Some(40_960 * 1024));
        assert_eq!(
            parse_proc_status_rss_bytes("VmRSS:\t2 MB\n"),
            Some(2 * 1024 * 1024)
        );
        assert_eq!(parse_proc_status_rss_bytes("invalid"), None);

        let store = LensStore::new(
            StoreOptions {
                slow_query_ms: 25.0,
                editor: Some("cursor".to_owned()),
                editor_base_path: Some("/workspace".to_owned()),
                explain_enabled: false,
                app_env: "local".to_owned(),
                app_debug: true,
                ..StoreOptions::default()
            },
            Vec::new(),
            default_authorizer(None, false),
        );
        let meta = store.meta();
        assert_eq!(meta.slow_query_ms.to_bits(), 25.0_f64.to_bits());
        assert_eq!(meta.editor.as_deref(), Some("cursor"));
        assert_eq!(meta.editor_base_path.as_deref(), Some("/workspace"));
        assert!(!meta.explain_enabled);
        assert_eq!(meta.app_env, "local");
        assert!(meta.app_debug);
        assert_eq!(meta.laravel_version, laravel::VERSION);
        assert_eq!(meta.lens_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(meta.active_requests, 0);
    }

    #[test]
    fn closed_scope_ignores_late_telemetry_and_default_authorizer_checks_connect_info() {
        let scope = RequestScope::new_for_test();
        let cloned = scope.clone();
        scope.record_message(MessageLevel::Info, "before close");
        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.messages.len(), 1);
        assert!(cloned.is_closed());
        cloned.record_message(MessageLevel::Warn, "after close");
        assert!(cloned.into_snapshot().messages.is_empty());

        let local_auth = default_authorizer(Some("myapp.test".to_owned()), true);
        let prod_auth = default_authorizer(Some("myapp.test".to_owned()), false);

        let app_host_req = Request::from_http(
            laravel::axum::http::Request::builder()
                .header(header::HOST, "myapp.test:8000")
                .body(laravel::axum::body::Body::empty())
                .unwrap(),
        );
        assert!(local_auth(&app_host_req));
        assert!(!prod_auth(&app_host_req));

        let mut remote_http = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        remote_http
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([192, 168, 1, 50], 12345)),
            ));
        assert!(!local_auth(&Request::from_http(remote_http)));

        let mut loopback_http = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        loopback_http
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 12345)),
            ));
        assert!(local_auth(&Request::from_http(loopback_http)));

        // IPv4-mapped IPv6 loopback (`::ffff:127.0.0.1`) is accepted on dual-stack listeners,
        // while IPv4-mapped remote addresses (`::ffff:192.168.1.50`) remain rejected.
        let mut mapped_loopback = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        mapped_loopback
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::new(
                    std::net::IpAddr::V6(std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
                    12345,
                ),
            ));
        assert!(local_auth(&Request::from_http(mapped_loopback)));

        let mut mapped_remote = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        mapped_remote
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::new(
                    std::net::IpAddr::V6(std::net::Ipv4Addr::new(192, 168, 1, 50).to_ipv6_mapped()),
                    12345,
                ),
            ));
        assert!(!local_auth(&Request::from_http(mapped_remote)));
    }
}
