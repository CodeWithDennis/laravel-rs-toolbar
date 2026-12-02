use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use laravel::routing::RouteInfo;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::collector::{Badge, CollectorOutput};

pub(crate) const MAX_STRING_BYTES: usize = 16 * 1024;
pub(super) const MAX_FIELDS_PER_MESSAGE: usize = 64;
pub(crate) const TRUNCATED_SUFFIX: &str = "… [truncated]";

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

pub(super) fn cap_string_map(map: BTreeMap<String, String>) -> BTreeMap<String, String> {
    map.into_iter()
        .take(MAX_FIELDS_PER_MESSAGE)
        .map(|(k, v)| (cap_string(k), cap_string(v)))
        .collect()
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

/// Severity level for a captured log or custom Toolbar message.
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
pub struct ToolbarMessage {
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

impl ToolbarMessage {
    /// Creates a [`ToolbarMessage`] fixture (useful when unit-testing custom collectors).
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

/// Lightweight request summary returned by `GET /_toolbar/requests`.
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

/// Full profile with serialized collector payloads returned by `GET /_toolbar/requests/{id}`.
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

/// Runtime metadata exposed by Toolbar endpoints for UI configuration and status display.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct ToolbarMeta {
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
    /// Version of the `laravel-rs-toolbar` crate.
    pub toolbar_version: &'static str,
    /// Number of currently in-flight profiled requests.
    pub active_requests: usize,
    /// Current process resident set size in bytes (populated on Linux).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_rss_bytes: Option<u64>,
    /// Process uptime in seconds since the store was initialized.
    pub uptime_secs: u64,
}

/// Serializable route entry exposed by `GET /_toolbar/routes`.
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn caps_string_length_and_appends_truncated_suffix() {
        let huge = "a".repeat(MAX_STRING_BYTES + 200);
        let capped = cap_string(huge);
        assert!(capped.ends_with(TRUNCATED_SUFFIX));
        assert!(capped.len() < MAX_STRING_BYTES + 64);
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
}
