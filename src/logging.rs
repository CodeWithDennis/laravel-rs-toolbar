use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber, span};
use tracing_subscriber::layer::{Context, Filter};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Layer};

use crate::redact::{
    REDACTED, extract_redacted_context, is_sensitive_key, redact_url, scrub_secret_text,
};
use crate::store::{
    CacheOperation, CapturedCacheEvent, CapturedHttpCall, CapturedMail, CapturedView, LensStore,
    MailKind, MessageLevel, MessageMetadata, RequestScope, active_scope, duration_from_ms,
};

const SELF_TARGET: &str = "laravel_rust_lens";
const LARAVEL_ERRORS_TARGET: &str = "laravel::errors";
const LARAVEL_CACHE_TARGET: &str = "laravel::cache";
const LARAVEL_HTTP_CLIENT_TARGET: &str = "laravel::http::client";
const LARAVEL_MAIL_TARGET: &str = "laravel::mail";
const LARAVEL_SMS_TARGET: &str = "laravel::sms";
const LARAVEL_VIEW_TARGET: &str = "laravel::view";
const MAX_EXTRACTED_FIELDS: usize = 64;

/// Targets ignored at all levels by default because Lens captures them in dedicated tabs.
const DEFAULT_IGNORED_TARGETS: &[&str] = &["sqlx::query"];

/// Low-level transport/runtime targets ignored at `DEBUG` and `TRACE` by default so
/// setting `LENS_LOG_LEVEL=debug` does not drown application logs in framing noise.
/// `INFO`, `WARN`, and `ERROR` events from these targets are still captured.
const DEFAULT_NOISY_DEBUG_TARGETS: &[&str] =
    &["hyper", "hyper_util", "h2", "mio", "rustls", "want"];

/// Framework, SQL, and transport/runtime span targets skipped during automatic `tracing`
/// span capture because they either have dedicated telemetry tabs or add low-level noise.
const DEFAULT_IGNORED_SPAN_TARGETS: &[&str] = &[
    "sqlx",
    "sqlx_core",
    "sqlx_sqlite",
    "sqlx_postgres",
    "sqlx_mysql",
    "hyper",
    "hyper_util",
    "h2",
    "mio",
    "rustls",
    "want",
    "tower",
    "tower_http",
    "axum",
    "tokio",
    "runtime",
    "laravel::http::request",
    "laravel::db",
    "laravel::database",
    "laravel_database",
    LARAVEL_CACHE_TARGET,
    LARAVEL_HTTP_CLIENT_TARGET,
    LARAVEL_MAIL_TARGET,
    LARAVEL_SMS_TARGET,
    LARAVEL_VIEW_TARGET,
];

/// A [`tracing_subscriber::Layer`] that captures `tracing` (and `log`-bridged) events into
/// the active Lens request's Messages tab, routes framework telemetry events (`laravel::cache`,
/// `laravel::http::client`, `laravel::mail`, `laravel::sms`, `laravel::view`) into their
/// dedicated request buffers, and automatically records application `tracing` spans on the
/// Timeline tab.
///
/// [`crate::LensServiceProvider`] registers this layer automatically via
/// `laravel::container::Registrar::logging()` whenever any Messages, Telemetry, or Timeline
/// collector is enabled, so standard `tracing::info!`, `tracing::warn!`, `tracing::error!`,
/// `tracing::debug!`, framework telemetry, and application spans appear in the toolbar with
/// zero setup.
///
/// Outside a profiled HTTP request, [`Layer::on_event`] and [`Layer::on_new_span`] return
/// immediately without allocating or acquiring any lock.
///
/// If your application installs a custom global `tracing` subscriber before
/// `Application::run()`, you can attach `LensLogLayer::new()` directly to your subscriber.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct LensLogLayer {
    store_nonce: Option<u64>,
    ignored_targets: Arc<[String]>,
    include_default_ignored: bool,
    capture_messages: bool,
    capture_telemetry: bool,
    capture_spans: bool,
    message_filter: Option<Arc<EnvFilter>>,
}

impl Default for LensLogLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl LensLogLayer {
    /// Creates a log layer that captures events into whichever Lens request scope is active
    /// on the current Tokio task.
    #[must_use]
    pub fn new() -> Self {
        Self {
            store_nonce: None,
            ignored_targets: Arc::from([]),
            include_default_ignored: true,
            capture_messages: true,
            capture_telemetry: true,
            capture_spans: true,
            message_filter: None,
        }
    }

    /// Creates a log layer scoped specifically to requests profiled by `store`.
    #[must_use]
    pub fn for_store(store: &LensStore) -> Self {
        Self {
            store_nonce: Some(store.nonce()),
            ignored_targets: Arc::from([]),
            include_default_ignored: true,
            capture_messages: true,
            capture_telemetry: true,
            capture_spans: true,
            message_filter: None,
        }
    }

    /// Adds target prefixes (matched on `::` boundaries) to ignore when capturing events
    /// and spans.
    ///
    /// For example, `"my_crate::noisy"` ignores `"my_crate::noisy"` and
    /// `"my_crate::noisy::sub"`, without ignoring `"my_crate::noisy_other"`.
    #[must_use]
    pub fn with_ignored_targets<I, S>(mut self, targets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut combined: Vec<String> = self.ignored_targets.iter().cloned().collect();
        combined.extend(
            targets
                .into_iter()
                .map(|t| t.into().trim().to_owned())
                .filter(|t| !t.is_empty()),
        );
        self.ignored_targets = combined.into();
        self
    }

    /// Disables the built-in noisy target exclusions (`sqlx::query`, transport debug logs,
    /// default Messages suppression for framework telemetry targets, and default span
    /// target exclusions).
    ///
    /// Events and spans from `laravel_rust_lens` itself are always ignored to prevent
    /// recursive logging.
    #[must_use]
    pub const fn without_default_ignored_targets(mut self) -> Self {
        self.include_default_ignored = false;
        self
    }

    /// Enables or disables capturing application log events into the Messages tab.
    #[must_use]
    pub const fn with_capture_messages(mut self, enabled: bool) -> Self {
        self.capture_messages = enabled;
        self
    }

    /// Enables or disables capturing framework telemetry events (`laravel::cache`,
    /// `laravel::http::client`, `laravel::mail`, `laravel::sms`, `laravel::view`) into their
    /// dedicated tabs.
    #[must_use]
    pub const fn with_capture_telemetry(mut self, enabled: bool) -> Self {
        self.capture_telemetry = enabled;
        self
    }

    /// Enables or disables automatic capture of `tracing` spans into the Timeline tab.
    ///
    /// Enabled by default. Framework and low-level transport spans (such as `sqlx`, `hyper`,
    /// `tokio`, and `laravel::cache`) are skipped automatically.
    #[must_use]
    pub const fn with_capture_spans(mut self, enabled: bool) -> Self {
        self.capture_spans = enabled;
        self
    }

    /// Wraps this layer with an internal tracing filter built from `primary_filter` (falling back
    /// to `fallback_level`, then `"info"`).
    ///
    /// When telemetry capture is enabled, framework telemetry events (`laravel::cache`,
    /// `laravel::http::client`, `laravel::mail`, `laravel::sms`, `laravel::view`) up to
    /// `DEBUG` are admitted regardless of the user's `LOG_LEVEL`, while `DEBUG` telemetry
    /// events never leak into the Messages tab when the user's filter only enables `INFO+`.
    #[must_use]
    pub fn into_filtered_layer<S>(
        mut self,
        primary_filter: Option<&str>,
        fallback_level: &str,
    ) -> impl Layer<S> + Send + Sync + 'static
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let user_filter = Arc::new(build_env_filter(primary_filter, fallback_level));
        let filter = LensTracingFilter::new(
            Arc::clone(&user_filter),
            self.capture_telemetry,
            self.capture_messages,
            self.capture_spans,
        );
        self.message_filter = Some(user_filter);
        self.with_filter(filter)
    }

    fn should_ignore_target(&self, target: &str, level: Level) -> bool {
        if matches_target(target, SELF_TARGET) {
            return true;
        }
        if self.include_default_ignored {
            if DEFAULT_IGNORED_TARGETS
                .iter()
                .any(|prefix| matches_target(target, prefix))
            {
                return true;
            }
            if matches!(level, Level::DEBUG | Level::TRACE)
                && DEFAULT_NOISY_DEBUG_TARGETS
                    .iter()
                    .any(|prefix| matches_target(target, prefix))
            {
                return true;
            }
        }
        self.ignored_targets
            .iter()
            .any(|prefix| matches_target(target, prefix))
    }

    fn should_ignore_span_target(&self, target: &str) -> bool {
        if matches_target(target, SELF_TARGET) {
            return true;
        }
        if self.include_default_ignored
            && DEFAULT_IGNORED_SPAN_TARGETS
                .iter()
                .any(|prefix| matches_target(target, prefix))
        {
            return true;
        }
        self.ignored_targets
            .iter()
            .any(|prefix| matches_target(target, prefix))
    }
}

/// Per-layer [`tracing_subscriber::layer::Filter`] attached alongside [`LensLogLayer`] that
/// enforces the user's configured [`EnvFilter`] while always admitting `laravel-rust` framework
/// telemetry targets up to `DEBUG` when telemetry capture is enabled.
#[derive(Debug)]
pub(crate) struct LensTracingFilter {
    user_filter: Arc<EnvFilter>,
    capture_telemetry: bool,
    capture_messages: bool,
    capture_spans: bool,
}

impl LensTracingFilter {
    pub(crate) const fn new(
        user_filter: Arc<EnvFilter>,
        capture_telemetry: bool,
        capture_messages: bool,
        capture_spans: bool,
    ) -> Self {
        Self {
            user_filter,
            capture_telemetry,
            capture_messages,
            capture_spans,
        }
    }

    fn is_telemetry_allowed(&self, meta: &Metadata<'_>) -> bool {
        self.capture_telemetry
            && meta.is_event()
            && is_telemetry_target(meta.target())
            && matches!(
                *meta.level(),
                Level::ERROR | Level::WARN | Level::INFO | Level::DEBUG
            )
    }
}

impl<S> Filter<S> for LensTracingFilter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn enabled(&self, meta: &Metadata<'_>, cx: &Context<'_, S>) -> bool {
        if self.is_telemetry_allowed(meta) {
            return true;
        }
        if meta.is_event() {
            return self.capture_messages && Filter::enabled(self.user_filter.as_ref(), meta, cx);
        }
        if meta.is_span() {
            return (self.capture_spans || self.capture_messages)
                && Filter::enabled(self.user_filter.as_ref(), meta, cx);
        }
        false
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if self.is_telemetry_allowed(meta) {
            return Interest::always();
        }
        if meta.is_event() {
            return if self.capture_messages {
                Filter::<S>::callsite_enabled(self.user_filter.as_ref(), meta)
            } else {
                Interest::never()
            };
        }
        if meta.is_span() {
            return if self.capture_spans || self.capture_messages {
                Filter::<S>::callsite_enabled(self.user_filter.as_ref(), meta)
            } else {
                Interest::never()
            };
        }
        Interest::never()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        if !self.capture_messages && !self.capture_spans && !self.capture_telemetry {
            return Some(LevelFilter::OFF);
        }
        let user_hint = if self.capture_messages || self.capture_spans {
            Filter::<S>::max_level_hint(self.user_filter.as_ref())
        } else {
            Some(LevelFilter::OFF)
        };
        if self.capture_telemetry {
            user_hint.map(|hint| hint.max(LevelFilter::DEBUG))
        } else {
            user_hint
        }
    }

    fn event_enabled(&self, event: &Event<'_>, cx: &Context<'_, S>) -> bool {
        if self.is_telemetry_allowed(event.metadata()) {
            return true;
        }
        self.capture_messages && Filter::event_enabled(self.user_filter.as_ref(), event, cx)
    }

    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        if self.capture_spans || self.capture_messages {
            Filter::on_new_span(self.user_filter.as_ref(), attrs, id, ctx);
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        if self.capture_spans || self.capture_messages {
            Filter::on_record(self.user_filter.as_ref(), id, values, ctx);
        }
    }

    fn on_enter(&self, id: &span::Id, ctx: Context<'_, S>) {
        if self.capture_spans || self.capture_messages {
            Filter::on_enter(self.user_filter.as_ref(), id, ctx);
        }
    }

    fn on_exit(&self, id: &span::Id, ctx: Context<'_, S>) {
        if self.capture_spans || self.capture_messages {
            Filter::on_exit(self.user_filter.as_ref(), id, ctx);
        }
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        if self.capture_spans || self.capture_messages {
            Filter::on_close(self.user_filter.as_ref(), id, ctx);
        }
    }
}

struct SpanTiming {
    scope: RequestScope,
    label: &'static str,
    target: Option<&'static str>,
    started: Instant,
}

impl<S> Layer<S> for LensLogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, _attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        if !self.capture_spans {
            return;
        }
        let Some(scope) = active_scope(self.store_nonce) else {
            return;
        };
        if scope.is_closed() {
            return;
        }
        let Some(span) = ctx.span(id) else {
            return;
        };
        let metadata = span.metadata();
        let target = metadata.target();
        if self.should_ignore_span_target(target) {
            return;
        }

        let timing = SpanTiming {
            scope,
            label: metadata.name(),
            target: (!target.is_empty()).then_some(target),
            started: Instant::now(),
        };
        span.extensions_mut().insert(timing);
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        if !self.capture_spans {
            return;
        }
        let timing = {
            let Some(span) = ctx.span(&id) else {
                return;
            };
            let mut extensions = span.extensions_mut();
            extensions.remove::<SpanTiming>()
        };
        if let Some(timing) = timing {
            if timing.scope.is_closed() {
                return;
            }
            timing.scope.record_tracing_span(
                timing.label,
                timing.target.map(str::to_owned),
                timing.started,
                timing.started.elapsed(),
            );
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if !self.capture_messages && !self.capture_telemetry {
            return;
        }
        let Some(scope) = active_scope(self.store_nonce) else {
            return;
        };
        if scope.is_closed() {
            return;
        }

        let metadata = event.metadata();
        let level = *metadata.level();
        let raw_target = metadata.target();
        let is_log_bridge = raw_target == "log";
        let is_telemetry = !is_log_bridge && is_telemetry_target(raw_target);

        if !is_telemetry && !is_log_bridge && !self.capture_messages {
            return;
        }

        if !is_log_bridge && !is_telemetry {
            if self.should_ignore_target(raw_target, level) {
                return;
            }
            // Fast path once the request's message cap is reached: avoid formatting fields
            // or reading `laravel::context` just to discard the event.
            if scope.messages_full() {
                scope.increment_truncated_messages();
                return;
            }
        }

        // Visit fields and read context BEFORE locking the request buffer so re-entrant
        // logging inside a custom `Display`/`Debug` implementation can never deadlock.
        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);

        let effective_target = if is_log_bridge {
            visitor.log_target.as_deref().unwrap_or(raw_target)
        } else {
            raw_target
        };

        let suppressed_telemetry = if self.capture_telemetry {
            handle_framework_telemetry(&scope, effective_target, level, &visitor)
        } else {
            false
        };

        if !self.capture_messages {
            return;
        }
        if suppressed_telemetry && self.include_default_ignored {
            return;
        }
        if is_telemetry
            && let Some(ref filter) = self.message_filter
            && !(Filter::enabled(filter.as_ref(), metadata, &ctx)
                && Filter::event_enabled(filter.as_ref(), event, &ctx))
        {
            return;
        }

        if is_log_bridge || is_telemetry {
            if self.should_ignore_target(effective_target, level) {
                return;
            }
            if scope.messages_full() {
                scope.increment_truncated_messages();
                return;
            }
        }

        let location = if effective_target == LARAVEL_ERRORS_TARGET {
            visitor
                .fields
                .remove("location")
                .or_else(|| format_location(metadata.file(), metadata.line().map(u64::from)))
        } else if is_log_bridge {
            format_location(visitor.log_file.as_deref(), visitor.log_line)
        } else {
            format_location(metadata.file(), metadata.line().map(u64::from))
        };

        let context = extract_laravel_context();

        let meta = MessageMetadata {
            target: (!effective_target.is_empty()).then(|| effective_target.to_owned()),
            location,
            fields: visitor.fields,
            context,
        };

        scope.record_message_with_metadata(MessageLevel::from(level), visitor.message, meta);
    }
}

fn is_telemetry_target(target: &str) -> bool {
    matches!(
        target,
        LARAVEL_CACHE_TARGET
            | LARAVEL_HTTP_CLIENT_TARGET
            | LARAVEL_MAIL_TARGET
            | LARAVEL_SMS_TARGET
            | LARAVEL_VIEW_TARGET
    )
}

/// Captures known framework telemetry events into their dedicated typed [`RequestScope`]
/// buffers and returns whether the event should be suppressed from the Messages tab by
/// default.
fn handle_framework_telemetry(
    scope: &RequestScope,
    target: &str,
    level: Level,
    visitor: &EventVisitor,
) -> bool {
    match target {
        LARAVEL_CACHE_TARGET => capture_cache_event(scope, level, visitor),
        LARAVEL_HTTP_CLIENT_TARGET => capture_http_client_event(scope, level, visitor),
        LARAVEL_MAIL_TARGET => capture_mail_event(scope, level, visitor),
        LARAVEL_SMS_TARGET => capture_sms_event(scope, level, visitor),
        LARAVEL_VIEW_TARGET => capture_view_event(scope, level, visitor),
        _ => false,
    }
}

fn capture_cache_event(scope: &RequestScope, level: Level, visitor: &EventVisitor) -> bool {
    if let Some(operation) = classify_cache_operation(level, &visitor.message) {
        let store =
            non_empty_field(&visitor.fields, "store").unwrap_or_else(|| "default".to_owned());
        let duration = parse_duration_ms(visitor.fields.get("duration_ms").map(String::as_str));
        let offset = scope.elapsed_since_start().saturating_sub(duration);
        let mut event = CapturedCacheEvent::new(operation, store, duration, offset);
        if let Some(key) = non_empty_field(&visitor.fields, "key") {
            event = event.with_key(key);
        }
        if let Some(ttl) = visitor
            .fields
            .get("ttl_seconds")
            .and_then(|v| v.parse::<u64>().ok())
        {
            event = event.with_ttl_seconds(ttl);
        }
        scope.record_cache_event(event);
    }
    !matches!(level, Level::WARN | Level::ERROR)
}

fn classify_cache_operation(level: Level, message: &str) -> Option<CacheOperation> {
    if matches!(level, Level::WARN | Level::ERROR) {
        return None;
    }
    match message {
        "Cache hit" => Some(CacheOperation::Hit),
        "Cache missed" => Some(CacheOperation::Miss),
        "Cache key written" => Some(CacheOperation::Write),
        _ => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("forget") || lower.contains("forgotten") || lower.contains("deleted")
            {
                Some(CacheOperation::Forget)
            } else if lower.contains("flush") {
                Some(CacheOperation::Flush)
            } else {
                None
            }
        }
    }
}

fn is_valid_http_method(token: &str) -> bool {
    matches!(
        token,
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" | "CONNECT" | "TRACE"
    )
}

fn is_valid_http_url_token(token: &str) -> bool {
    token.starts_with("http://") || token.starts_with("https://") || token.starts_with('/')
}

fn parse_http_message_fallback(message: &str) -> (Option<String>, Option<String>) {
    let mut tokens = message.split_whitespace();
    let Some(first) = tokens.next() else {
        return (None, None);
    };
    if !is_valid_http_method(first) {
        return (None, None);
    }
    let url = tokens
        .next()
        .filter(|tok| is_valid_http_url_token(tok))
        .map(str::to_owned);
    (Some(first.to_owned()), url)
}

fn capture_http_client_event(scope: &RequestScope, level: Level, visitor: &EventVisitor) -> bool {
    let status = visitor
        .fields
        .get("status")
        .and_then(|v| v.parse::<u16>().ok());
    let error = non_empty_field(&visitor.fields, "error");
    let has_http_fields = status.is_some()
        || error.is_some()
        || visitor.fields.contains_key("duration_ms")
        || visitor.fields.contains_key("method")
        || visitor.fields.contains_key("url");

    if has_http_fields {
        let field_method = non_empty_field(&visitor.fields, "method");
        let field_url = non_empty_field(&visitor.fields, "url");
        let (fallback_method, fallback_url) = if field_method.is_none() || field_url.is_none() {
            parse_http_message_fallback(&visitor.message)
        } else {
            (None, None)
        };
        let method = field_method.or(fallback_method);
        let url = field_url.or(fallback_url);

        if let (Some(method), Some(url)) = (method, url) {
            let duration = parse_duration_ms(visitor.fields.get("duration_ms").map(String::as_str));
            let offset = scope.elapsed_since_start().saturating_sub(duration);
            let mut call = CapturedHttpCall::new(method, redact_url(&url), duration, offset);
            if let Some(status) = status {
                call = call.with_status(status);
            }
            if let Some(error) = error {
                call = call.with_error(error);
            }
            scope.record_http_call(call);
        }
    }

    matches!(level, Level::DEBUG | Level::TRACE)
}

fn capture_mail_event(scope: &RequestScope, level: Level, visitor: &EventVisitor) -> bool {
    match visitor.message.as_str() {
        "Mail logged" => {
            let offset = scope.elapsed_since_start();
            let mut mail = CapturedMail::new(MailKind::Mail, offset);
            if let Some(id) = non_empty_field(&visitor.fields, "id") {
                mail = mail.with_id(id);
            }
            if let Some(from) = non_empty_field(&visitor.fields, "from") {
                mail = mail.with_from(from);
            }
            if let Some(to) = non_empty_field(&visitor.fields, "to") {
                mail = mail.with_to(to);
            }
            if let Some(cc) = non_empty_field(&visitor.fields, "cc") {
                mail = mail.with_cc(cc);
            }
            if let Some(bcc) = non_empty_field(&visitor.fields, "bcc") {
                mail = mail.with_bcc(bcc);
            }
            if let Some(subject) = non_empty_field(&visitor.fields, "subject") {
                mail = mail.with_subject(subject);
            }
            if let Some(text) = non_empty_field(&visitor.fields, "text") {
                mail = mail.with_text_preview(text);
            }
            if let Some(html) = non_empty_field(&visitor.fields, "html") {
                mail = mail.with_html_preview(html);
            }
            if let Some(attachments) = visitor
                .fields
                .get("attachments")
                .and_then(|v| v.parse::<usize>().ok())
            {
                mail = mail.with_attachments(attachments);
            }
            scope.record_mail(mail);
        }
        "Mail logged bodies" | "Mail logged HTML" => {
            if let Some(id) = non_empty_field(&visitor.fields, "id") {
                let text = non_empty_field(&visitor.fields, "text");
                let html = non_empty_field(&visitor.fields, "html");
                scope.merge_mail_body(MailKind::Mail, &id, text, html);
            }
        }
        _ => {}
    }

    matches!(level, Level::TRACE | Level::DEBUG | Level::INFO)
        && visitor.message.starts_with("Mail logged")
}

fn capture_sms_event(scope: &RequestScope, level: Level, visitor: &EventVisitor) -> bool {
    match visitor.message.as_str() {
        "SMS logged" => {
            let offset = scope.elapsed_since_start();
            let mut sms = CapturedMail::new(MailKind::Sms, offset);
            if let Some(id) = non_empty_field(&visitor.fields, "id") {
                sms = sms.with_id(id);
            }
            if let Some(from) = non_empty_field(&visitor.fields, "from") {
                sms = sms.with_from(from);
            }
            if let Some(to) = non_empty_field(&visitor.fields, "to") {
                sms = sms.with_to(to);
            }
            if let Some(text) = non_empty_field(&visitor.fields, "text") {
                sms = sms.with_text_preview(text);
            }
            scope.record_mail(sms);
        }
        "SMS logged text" => {
            if let Some(id) = non_empty_field(&visitor.fields, "id") {
                let text = non_empty_field(&visitor.fields, "text");
                scope.merge_mail_body(MailKind::Sms, &id, text, None);
            }
        }
        _ => {}
    }

    matches!(level, Level::TRACE | Level::DEBUG | Level::INFO)
        && visitor.message.starts_with("SMS logged")
}

fn capture_view_event(scope: &RequestScope, level: Level, visitor: &EventVisitor) -> bool {
    if visitor.message == "View rendered"
        && let Some(view) = non_empty_field(&visitor.fields, "view")
    {
        let duration = parse_duration_ms(visitor.fields.get("duration_ms").map(String::as_str));
        let offset = scope.elapsed_since_start().saturating_sub(duration);
        scope.record_view(CapturedView::new(view, "view", duration, offset));
    }

    matches!(level, Level::DEBUG | Level::TRACE)
}

fn non_empty_field(fields: &BTreeMap<String, String>, key: &str) -> Option<String> {
    fields.get(key).filter(|v| !v.is_empty()).cloned()
}

fn parse_duration_ms(raw: Option<&str>) -> Duration {
    let Some(raw) = raw else {
        return Duration::ZERO;
    };
    let Ok(ms) = raw.parse::<f64>() else {
        return Duration::ZERO;
    };
    duration_from_ms(ms)
}

#[derive(Default)]
struct EventVisitor {
    message: String,
    fields: BTreeMap<String, String>,
    log_target: Option<String>,
    log_file: Option<String>,
    log_line: Option<u64>,
}

impl EventVisitor {
    fn record_value(&mut self, field: &Field, value: &str) {
        let name = field.name();
        if name == "message" {
            self.message = scrub_secret_text(value);
            return;
        }
        if name.starts_with("log.") {
            return;
        }
        if self.fields.len() < MAX_EXTRACTED_FIELDS {
            let clean_name = name.strip_prefix("r#").unwrap_or(name);
            let sanitized = if is_sensitive_key(clean_name) {
                REDACTED.to_owned()
            } else {
                scrub_secret_text(value)
            };
            self.fields.insert(clean_name.to_owned(), sanitized);
        }
    }
}

impl Visit for EventVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record_value(field, &value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == "log.line" {
            self.log_line = u64::try_from(value).ok();
            return;
        }
        self.record_value(field, &value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "log.line" {
            self.log_line = Some(value);
            return;
        }
        self.record_value(field, &value.to_string());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.record_value(field, &value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.record_value(field, &value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_value(field, if value { "true" } else { "false" });
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "log.target" => {
                self.log_target = Some(value.to_owned());
            }
            "log.file" => {
                self.log_file = Some(value.to_owned());
            }
            _ => self.record_value(field, value),
        }
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.record_value(field, &format!("{value:?}"));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn StdError + 'static)) {
        self.record_value(field, &value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_value(field, &format!("{value:?}"));
    }
}

fn format_location(file: Option<&str>, line: Option<u64>) -> Option<String> {
    let file = file.filter(|f| !f.is_empty())?;
    match line {
        Some(line) => Some(format!("{file}:{line}")),
        None => Some(file.to_owned()),
    }
}

fn extract_laravel_context() -> BTreeMap<String, String> {
    extract_redacted_context()
        .into_iter()
        .take(MAX_EXTRACTED_FIELDS)
        .map(|(k, v)| (k, format_json_value(v)))
        .collect()
}

fn format_json_value(value: Value) -> String {
    match value {
        Value::String(s) => s,
        other => other.to_string(),
    }
}

pub(crate) fn matches_target(target: &str, prefix: &str) -> bool {
    target == prefix
        || target
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with("::"))
}

/// Builds an [`EnvFilter`] from `primary` (if valid), falling back to `fallback`, and
/// finally `"info"`. Supports syslog aliases (`notice`, `warning`, `critical`, `alert`,
/// `emergency`) to match `laravel-rust`'s `LOG_LEVEL` conventions.
pub(crate) fn build_env_filter(primary: Option<&str>, fallback: &str) -> EnvFilter {
    if let Some(raw) = primary {
        let normalized = normalize_filter_directives(raw);
        if !normalized.is_empty()
            && let Ok(filter) = EnvFilter::try_new(&normalized)
        {
            return filter;
        }
    }

    let normalized_fallback = normalize_filter_directives(fallback);
    if !normalized_fallback.is_empty()
        && let Ok(filter) = EnvFilter::try_new(&normalized_fallback)
    {
        return filter;
    }

    EnvFilter::new("info")
}

fn normalize_filter_directives(raw: &str) -> String {
    raw.split(',')
        .map(str::trim)
        .filter(|directive| !directive.is_empty())
        .map(|directive| match directive.rsplit_once('=') {
            Some((target, level)) => {
                format!("{}={}", target.trim(), map_syslog_alias(level.trim()))
            }
            None => map_syslog_alias(directive).to_owned(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn map_syslog_alias(level: &str) -> &str {
    match level.to_ascii_lowercase().as_str() {
        "notice" => "info",
        "warning" => "warn",
        "critical" | "alert" | "emergency" => "error",
        _ => level,
    }
}

#[cfg(test)]
mod tests {
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::{Layer, Registry};

    use super::*;
    use crate::store::RequestScope;

    #[test]
    fn matches_target_on_module_boundaries() {
        assert!(matches_target("sqlx::query", "sqlx::query"));
        assert!(matches_target("sqlx::query::detail", "sqlx::query"));
        assert!(!matches_target("sqlx::query_builder", "sqlx::query"));
        assert!(matches_target("hyper::proto::h1", "hyper"));
        assert!(!matches_target("hyperdrive::app", "hyper"));
        assert!(matches_target(
            "laravel_rust_lens::store",
            "laravel_rust_lens"
        ));
        assert!(!matches_target(
            "laravel_rust_lens_ext",
            "laravel_rust_lens"
        ));
    }

    #[test]
    fn normalizes_syslog_aliases_and_whitespace_in_filter_directives() {
        assert_eq!(
            normalize_filter_directives(" warning , my_app = notice , worker=CRITICAL "),
            "warn,my_app=info,worker=error"
        );
        assert_eq!(normalize_filter_directives("  debug  "), "debug");

        // Invalid primary filter falls back cleanly without panicking.
        let fallback = build_env_filter(Some("my_app[unclosed=debug"), "warn");
        assert_eq!(fallback.to_string(), "warn");

        // `off` disables all tracing capture cleanly.
        let off = build_env_filter(Some("off"), "info");
        assert_eq!(off.to_string(), "off");
    }

    #[tokio::test]
    async fn captures_tracing_events_fields_and_filters_noisy_targets() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default().with(
            LensLogLayer::new()
                .with_ignored_targets(["noisy_pkg"])
                .with_filter(build_env_filter(Some("debug"), "info")),
        );

        scope
            .run(async {
                tracing::debug!(target: "app::auth", user_id = 42, active = true, "checked session");
                tracing::info!(target: "app::orders", order_id = 7, "order created");
                tracing::warn!(target: "app::billing", retries = 3_u64);
                tracing::error!(
                    target: "laravel::errors",
                    r#type = "app::BillingError",
                    location = "src/billing.rs:88:9",
                    "card declined"
                );
                // Should be ignored: self target, default sqlx::query, hyper debug, custom ignored
                tracing::error!(target: "laravel_rust_lens::store", "internal self log");
                tracing::info!(target: "sqlx::query", "SELECT 1");
                tracing::debug!(target: "hyper::proto", "frame read");
                tracing::warn!(target: "hyper::proto", "connection reset");
                tracing::error!(target: "noisy_pkg::sub", "muted");
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.messages.len(), 5);
        assert_captured_app_messages(&snapshot.messages);
    }

    fn assert_captured_app_messages(messages: &[crate::store::LensMessage]) {
        assert_eq!(messages[0].level, MessageLevel::Debug);
        assert_eq!(messages[0].message, "checked session");
        assert_eq!(messages[0].target.as_deref(), Some("app::auth"));
        assert_eq!(
            messages[0].fields.get("user_id").map(String::as_str),
            Some("42")
        );
        assert_eq!(
            messages[0].fields.get("active").map(String::as_str),
            Some("true")
        );
        assert!(
            messages[0]
                .location
                .as_deref()
                .is_some_and(|l| l.contains("logging.rs:"))
        );

        assert_eq!(messages[1].level, MessageLevel::Info);
        assert_eq!(messages[1].message, "order created");
        assert_eq!(
            messages[1].fields.get("order_id").map(String::as_str),
            Some("7")
        );

        assert_eq!(messages[2].level, MessageLevel::Warn);
        assert_eq!(messages[2].message, "");
        assert_eq!(
            messages[2].fields.get("retries").map(String::as_str),
            Some("3")
        );

        assert_eq!(messages[3].level, MessageLevel::Error);
        assert_eq!(messages[3].message, "card declined");
        assert_eq!(messages[3].target.as_deref(), Some("laravel::errors"));
        assert_eq!(messages[3].location.as_deref(), Some("src/billing.rs:88:9"));
        assert_eq!(
            messages[3].fields.get("type").map(String::as_str),
            Some("app::BillingError")
        );
        assert!(!messages[3].fields.contains_key("location"));

        assert_eq!(messages[4].level, MessageLevel::Warn);
        assert_eq!(messages[4].target.as_deref(), Some("hyper::proto"));
        assert_eq!(messages[4].message, "connection reset");
    }

    #[tokio::test]
    async fn normalizes_log_bridge_metadata_and_allows_reentrant_formatting() {
        struct ReentrantDisplay;

        impl fmt::Display for ReentrantDisplay {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                crate::record("reentrant", "inside-display");
                f.write_str("formatted")
            }
        }

        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default().with(LensLogLayer::new());

        scope
            .run(async {
                // Simulate tracing-log's `log` target carrying `log.*` metadata fields
                tracing::info!(
                    target: "log",
                    {
                        "log.target" = "sqlx::query",
                        "log.file" = "sqlx.rs",
                        "log.line" = 10_u64,
                    },
                    "SELECT 1"
                );
                tracing::warn!(
                    target: "log",
                    {
                        "log.target" = "third_party::client",
                        "log.file" = "src/client.rs",
                        "log.line" = 77_u64,
                    },
                    "retrying request"
                );
                tracing::info!(target: "app::outer", val = %ReentrantDisplay, "outer");
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.messages.len(), 2);

        assert_eq!(snapshot.messages[0].level, MessageLevel::Warn);
        assert_eq!(
            snapshot.messages[0].target.as_deref(),
            Some("third_party::client")
        );
        assert_eq!(
            snapshot.messages[0].location.as_deref(),
            Some("src/client.rs:77")
        );
        assert_eq!(snapshot.messages[0].message, "retrying request");
        assert!(snapshot.messages[0].fields.is_empty());

        // Reentrant Display recording finishes without deadlocking
        assert_eq!(snapshot.messages[1].message, "outer");
        assert_eq!(
            snapshot.messages[1].fields.get("val").map(String::as_str),
            Some("formatted")
        );
        assert_eq!(
            snapshot.raw_entries("reentrant"),
            &[serde_json::json!("inside-display")]
        );
    }

    #[tokio::test]
    async fn ignores_events_outside_request_scope_and_respects_without_default_ignored() {
        let dispatch = tracing::Dispatch::new(
            Registry::default().with(LensLogLayer::new().without_default_ignored_targets()),
        );

        // Outside any request scope: safe no-op
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::info!(target: "app::boot", "starting up");
        });

        let scope = RequestScope::new_for_test();
        scope
            .run(async {
                tracing::info!(target: "sqlx::query", "SELECT 1");
                // Self target is STILL ignored even with without_default_ignored_targets()
                tracing::warn!(target: "laravel_rust_lens", "never captured");
            })
            .with_subscriber(dispatch)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].target.as_deref(), Some("sqlx::query"));
    }

    #[tokio::test]
    async fn skips_field_formatting_once_message_cap_is_reached() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingDisplay<'a>(&'a AtomicUsize);

        impl fmt::Display for CountingDisplay<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fetch_add(1, Ordering::SeqCst);
                f.write_str("expensive")
            }
        }

        let formats = AtomicUsize::new(0);
        let scope = RequestScope::new_for_test_with_limit(2);
        let subscriber = Registry::default().with(LensLogLayer::new());

        scope
            .run(async {
                for _ in 0..5 {
                    tracing::info!(target: "app::loop", val = %CountingDisplay(&formats), "tick");
                }
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.messages.len(), 2);
        assert_eq!(snapshot.truncated_messages, 3);
        assert_eq!(formats.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn captures_cache_telemetry_and_preserves_cache_warnings_in_messages() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(LensLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

        scope
            .run(async {
                tracing::debug!(
                    target: "laravel::cache",
                    store = "redis",
                    key = "users:42",
                    duration_ms = 1.5_f64,
                    "Cache hit"
                );
                tracing::debug!(
                    target: "laravel::cache",
                    store = "redis",
                    key = "users:99",
                    duration_ms = 0.8_f64,
                    "Cache missed"
                );
                tracing::debug!(
                    target: "laravel::cache",
                    store = "redis",
                    key = "users:99",
                    ttl_seconds = 300_u64,
                    duration_ms = 2.25_f64,
                    "Cache key written"
                );
                tracing::debug!(
                    target: "laravel::cache",
                    store = "redis",
                    key = "users:42",
                    duration_ms = 0.5_f64,
                    "Cache key forgotten"
                );
                tracing::debug!(
                    target: "laravel::cache",
                    store = "array",
                    duration_ms = 3_u64,
                    "Cache flushed"
                );
                tracing::warn!(
                    target: "laravel::cache",
                    store = "failover",
                    failed_store = "redis",
                    "The cache failed over to its next store"
                );
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_cache_snapshot_events(&snapshot);
    }

    fn assert_cache_snapshot_events(snapshot: &crate::collector::RequestSnapshot) {
        assert_eq!(snapshot.cache_events.len(), 5);

        assert_eq!(snapshot.cache_events[0].operation, CacheOperation::Hit);
        assert_eq!(snapshot.cache_events[0].store, "redis");
        assert_eq!(snapshot.cache_events[0].key.as_deref(), Some("users:42"));
        assert_eq!(
            snapshot.cache_events[0].duration,
            Duration::from_micros(1_500)
        );

        assert_eq!(snapshot.cache_events[1].operation, CacheOperation::Miss);
        assert_eq!(snapshot.cache_events[1].key.as_deref(), Some("users:99"));

        assert_eq!(snapshot.cache_events[2].operation, CacheOperation::Write);
        assert_eq!(snapshot.cache_events[2].ttl_seconds, Some(300));
        assert_eq!(
            snapshot.cache_events[2].duration,
            Duration::from_micros(2_250)
        );

        assert_eq!(snapshot.cache_events[3].operation, CacheOperation::Forget);
        assert_eq!(snapshot.cache_events[3].key.as_deref(), Some("users:42"));

        assert_eq!(snapshot.cache_events[4].operation, CacheOperation::Flush);
        assert_eq!(snapshot.cache_events[4].store, "array");
        assert_eq!(snapshot.cache_events[4].key, None);
        assert_eq!(snapshot.cache_events[4].duration, Duration::from_millis(3));

        // Normal DEBUG cache events do not pollute Messages, while WARN failover does.
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].level, MessageLevel::Warn);
        assert_eq!(
            snapshot.messages[0].target.as_deref(),
            Some("laravel::cache")
        );
        assert_eq!(
            snapshot.messages[0].message,
            "The cache failed over to its next store"
        );
    }

    #[tokio::test]
    async fn captures_outbound_http_calls_with_query_redaction() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(LensLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

        scope
            .run(async {
                tracing::debug!(
                    target: "laravel::http::client",
                    status = 200_u16,
                    duration_ms = 42.5_f64,
                    "GET https://api.example.com/v1/users?api_key=supersecret&page=2 200 42.5ms"
                );
                tracing::debug!(
                    target: "laravel::http::client",
                    error = "connection timed out",
                    duration_ms = 1000_u64,
                    "POST https://payments.example.com/charge?token=tok_live_123 failed 1.0s"
                );
                tracing::warn!(
                    target: "laravel::http::client",
                    status = 503_u16,
                    duration_ms = 15.0_f64,
                    method = "DELETE",
                    url = "https://api.example.com/items/1?secret=xyz",
                    ""
                );
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.http_calls.len(), 3);

        assert_eq!(snapshot.http_calls[0].method, "GET");
        assert_eq!(
            snapshot.http_calls[0].url,
            "https://api.example.com/v1/users?api_key=[redacted]&page=2"
        );
        assert_eq!(snapshot.http_calls[0].status, Some(200));
        assert_eq!(snapshot.http_calls[0].error, None);
        assert_eq!(
            snapshot.http_calls[0].duration,
            Duration::from_micros(42_500)
        );

        assert_eq!(snapshot.http_calls[1].method, "POST");
        assert_eq!(
            snapshot.http_calls[1].url,
            "https://payments.example.com/charge?token=[redacted]"
        );
        assert_eq!(snapshot.http_calls[1].status, None);
        assert_eq!(
            snapshot.http_calls[1].error.as_deref(),
            Some("connection timed out")
        );
        assert_eq!(snapshot.http_calls[1].duration, Duration::from_secs(1));

        assert_eq!(snapshot.http_calls[2].method, "DELETE");
        assert_eq!(
            snapshot.http_calls[2].url,
            "https://api.example.com/items/1?secret=[redacted]"
        );
        assert_eq!(snapshot.http_calls[2].status, Some(503));

        // DEBUG calls are suppressed from Messages; WARN call still appears in Messages.
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].level, MessageLevel::Warn);
        assert_eq!(
            snapshot.messages[0].target.as_deref(),
            Some("laravel::http::client")
        );
    }

    #[tokio::test]
    async fn captures_and_merges_mail_telemetry_without_hiding_warnings() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(LensLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

        scope
            .run(async {
                tracing::info!(
                    target: "laravel::mail",
                    id = "mail-1",
                    from = "noreply@example.com",
                    to = "alice@example.com",
                    cc = "ops@example.com",
                    bcc = "",
                    subject = "Welcome!",
                    attachments = 2_usize,
                    "Mail logged"
                );
                tracing::debug!(
                    target: "laravel::mail",
                    id = "mail-1",
                    text = "Hello Alice",
                    html = "<h1>Hello Alice</h1>",
                    "Mail logged bodies"
                );
                tracing::info!(
                    target: "laravel::mail",
                    id = "mail-2",
                    from = "billing@example.com",
                    to = "bob@example.com",
                    subject = "Receipt",
                    text = "Total: $42",
                    attachments = 0_usize,
                    "Mail logged"
                );
                tracing::debug!(
                    target: "laravel::mail",
                    id = "mail-2",
                    html = "<p>Total: $42</p>",
                    "Mail logged HTML"
                );
                tracing::warn!(
                    target: "laravel::mail",
                    failover = "primary",
                    "Mailer failed, trying the next one"
                );
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.mails.len(), 2);

        let m1 = &snapshot.mails[0];
        assert_eq!(m1.kind, MailKind::Mail);
        assert_eq!(m1.id.as_deref(), Some("mail-1"));
        assert_eq!(m1.from.as_deref(), Some("noreply@example.com"));
        assert_eq!(m1.to.as_deref(), Some("alice@example.com"));
        assert_eq!(m1.cc.as_deref(), Some("ops@example.com"));
        assert_eq!(m1.bcc, None);
        assert_eq!(m1.subject.as_deref(), Some("Welcome!"));
        assert_eq!(m1.attachments, Some(2));
        assert_eq!(m1.text_preview.as_deref(), Some("Hello Alice"));
        assert_eq!(m1.html_preview.as_deref(), Some("<h1>Hello Alice</h1>"));

        let m2 = &snapshot.mails[1];
        assert_eq!(m2.kind, MailKind::Mail);
        assert_eq!(m2.id.as_deref(), Some("mail-2"));
        assert_eq!(m2.text_preview.as_deref(), Some("Total: $42"));
        assert_eq!(m2.html_preview.as_deref(), Some("<p>Total: $42</p>"));

        // Only the failover warning reaches Messages.
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].level, MessageLevel::Warn);
        assert_eq!(
            snapshot.messages[0].target.as_deref(),
            Some("laravel::mail")
        );
        assert_eq!(
            snapshot.messages[0].message,
            "Mailer failed, trying the next one"
        );
    }

    #[tokio::test]
    async fn captures_and_merges_sms_telemetry() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(LensLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

        scope
            .run(async {
                tracing::info!(
                    target: "laravel::sms",
                    id = "sms-1",
                    from = "+15550001111",
                    to = "+15550002222",
                    "SMS logged"
                );
                tracing::debug!(
                    target: "laravel::sms",
                    id = "sms-1",
                    text = "Your code is 123456",
                    "SMS logged text"
                );
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.mails.len(), 1);
        assert!(snapshot.messages.is_empty());

        let sms = &snapshot.mails[0];
        assert_eq!(sms.kind, MailKind::Sms);
        assert_eq!(sms.id.as_deref(), Some("sms-1"));
        assert_eq!(sms.from.as_deref(), Some("+15550001111"));
        assert_eq!(sms.to.as_deref(), Some("+15550002222"));
        assert_eq!(sms.text_preview.as_deref(), Some("Your code is 123456"));
        assert_eq!(sms.html_preview, None);
    }

    #[tokio::test]
    async fn captures_view_rendered_events_and_suppresses_debug_from_messages() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(LensLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

        scope
            .run(async {
                tracing::debug!(
                    target: "laravel::view",
                    view = "dashboard.index",
                    duration_ms = 4.5_f64,
                    "View rendered"
                );
                tracing::error!(target: "laravel::view", "template missing");
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.views.len(), 1);
        assert_eq!(snapshot.views[0].name, "dashboard.index");
        assert_eq!(snapshot.views[0].engine, "view");
        assert_eq!(snapshot.views[0].duration, Duration::from_micros(4_500));

        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].level, MessageLevel::Error);
        assert_eq!(snapshot.messages[0].message, "template missing");
    }

    #[tokio::test]
    async fn captures_application_tracing_spans_and_skips_noisy_or_disabled_spans() {
        use tracing::Instrument;

        let dispatch = tracing::Dispatch::new(
            Registry::default().with(
                LensLogLayer::new()
                    .with_ignored_targets(["custom_noisy"])
                    .with_filter(build_env_filter(Some("debug"), "info")),
            ),
        );

        // Spans outside a request scope must be harmless no-ops.
        tracing::dispatcher::with_default(&dispatch, || {
            let _outside = tracing::info_span!(target: "app::boot", "outside_span").entered();
        });

        let scope = RequestScope::new_for_test();
        scope
            .run(async {
                async {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                .instrument(tracing::info_span!(
                    target: "app::checkout",
                    "calculate_totals"
                ))
                .await;

                // All noisy/runtime/framework/self/custom-ignored span targets must be skipped.
                {
                    let _lens =
                        tracing::info_span!(target: "laravel_rust_lens::mw", "lens_span").entered();
                    let _sqlx = tracing::info_span!(target: "sqlx::query", "sql_span").entered();
                    let _hyper =
                        tracing::info_span!(target: "hyper::proto::h1", "hyper_span").entered();
                    let _tokio = tracing::info_span!(target: "tokio::task", "tokio_span").entered();
                    let _req =
                        tracing::info_span!(target: "laravel::http::request", "req_span").entered();
                    let _cache =
                        tracing::info_span!(target: "laravel::cache", "cache_span").entered();
                    let _client =
                        tracing::info_span!(target: "laravel::http::client", "http_span").entered();
                    let _mail = tracing::info_span!(target: "laravel::mail", "mail_span").entered();
                    let _sms = tracing::info_span!(target: "laravel::sms", "sms_span").entered();
                    let _view = tracing::info_span!(target: "laravel::view", "view_span").entered();
                    let _custom =
                        tracing::info_span!(target: "custom_noisy::inner", "muted_span").entered();
                }
            })
            .with_subscriber(dispatch)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.tracing_spans.len(), 1);
        assert_eq!(snapshot.tracing_spans[0].label, "calculate_totals");
        assert_eq!(
            snapshot.tracing_spans[0].target.as_deref(),
            Some("app::checkout")
        );
        assert!(snapshot.tracing_spans[0].duration >= Duration::from_millis(4));

        // Disabling span capture via `with_capture_spans(false)` suppresses all tracing spans.
        let disabled_scope = RequestScope::new_for_test();
        let disabled_subscriber =
            Registry::default().with(LensLogLayer::new().with_capture_spans(false));

        disabled_scope
            .run(async {
                let _app = tracing::info_span!(target: "app::checkout", "disabled_span").entered();
            })
            .with_subscriber(disabled_subscriber)
            .await;

        let disabled_snapshot = disabled_scope.into_snapshot();
        assert!(disabled_snapshot.tracing_spans.is_empty());
    }

    #[tokio::test]
    async fn lens_tracing_filter_admits_debug_telemetry_at_info_without_leaking_to_messages() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default().with(
            LensLogLayer::new()
                .without_default_ignored_targets()
                .into_filtered_layer(None, "info"),
        );

        scope
            .run(async {
                // Regular DEBUG app event is filtered out by user_filter=info.
                tracing::debug!(target: "app::noise", "ignored debug app log");
                // INFO app event passes user_filter=info.
                tracing::info!(target: "app::orders", "order placed");
                // Framework DEBUG telemetry passes LensTracingFilter even at LOG_LEVEL=info,
                // populates its dedicated buffer, and MUST NOT leak into Messages even when
                // `without_default_ignored_targets()` is enabled!
                tracing::debug!(
                    target: "laravel::cache",
                    store = "redis",
                    key = "users:7",
                    duration_ms = 1.2_f64,
                    "Cache hit"
                );
                tracing::debug!(
                    target: "laravel::view",
                    view = "home.html",
                    duration_ms = 2.0_f64,
                    "View rendered"
                );
                // WARN framework event STILL appears in Messages and is NOT misclassified as Flush.
                tracing::warn!(
                    target: "laravel::cache",
                    store = "redis",
                    "Failed to flush cache"
                );
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.cache_events.len(), 1);
        assert_eq!(snapshot.cache_events[0].operation, CacheOperation::Hit);
        assert_eq!(snapshot.views.len(), 1);
        assert_eq!(snapshot.views[0].name, "home.html");

        let msgs: Vec<&str> = snapshot
            .messages
            .iter()
            .map(|m| m.message.as_str())
            .collect();
        assert_eq!(msgs, vec!["order placed", "Failed to flush cache"]);
    }

    #[tokio::test]
    async fn redacts_sensitive_tracing_fields_and_mail_previews() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(LensLogLayer::new().into_filtered_layer(Some("debug"), "info"));

        scope
            .run(async {
                tracing::info!(
                    target: "app::auth",
                    password = "super-secret-password",
                    api_key = "key-123",
                    detail = "Authorization: Bearer secret-jwt-token",
                    "login for https://user:pass@app.test/callback?token=abc&ok=1"
                );
                tracing::info!(
                    target: "laravel::mail",
                    id = "m-1",
                    to = "ada@example.com",
                    subject = "Reset password",
                    text = "Click https://app.test/reset?token=secret123&lang=en",
                    "Mail logged"
                );
                tracing::debug!(
                    target: "laravel::mail",
                    id = "m-1",
                    html = "<a href=\"https://app.test/reset?token=secret123\">Reset</a>",
                    "Mail logged HTML"
                );
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(
            snapshot.messages[0]
                .fields
                .get("password")
                .map(String::as_str),
            Some("[redacted]")
        );
        assert_eq!(
            snapshot.messages[0]
                .fields
                .get("api_key")
                .map(String::as_str),
            Some("[redacted]")
        );
        assert_eq!(
            snapshot.messages[0]
                .fields
                .get("detail")
                .map(String::as_str),
            Some("Authorization: Bearer [redacted]")
        );
        assert_eq!(
            snapshot.messages[0].message,
            "login for https://[redacted]@app.test/callback?token=[redacted]&ok=1"
        );
        assert_eq!(snapshot.mails.len(), 1);
        assert_eq!(
            snapshot.mails[0].text_preview.as_deref(),
            Some("Click https://app.test/reset?token=[redacted]&lang=en")
        );
        assert_eq!(
            snapshot.mails[0].html_preview.as_deref(),
            Some("<a href=\"https://app.test/reset?token=[redacted]\">Reset</a>")
        );
    }

    #[tokio::test]
    async fn validates_http_client_fields_and_fallback() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(LensLogLayer::new().into_filtered_layer(Some("debug"), "info"));

        scope
            .run(async {
                tracing::debug!(
                    target: "laravel::http::client",
                    status = 502_u16,
                    method = "POST",
                    url = "https://api.example.com/hook?api_key=live",
                    error = "upstream failed with Bearer topsecret",
                    duration_ms = 10.0_f64,
                    "Retrying webhook delivery"
                );
                tracing::debug!(
                    target: "laravel::http::client",
                    status = 500_u16,
                    "Connection refused"
                );
            })
            .with_subscriber(subscriber)
            .await;

        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.http_calls.len(), 1);
        assert_eq!(snapshot.http_calls[0].method, "POST");
        assert_eq!(
            snapshot.http_calls[0].url,
            "https://api.example.com/hook?api_key=[redacted]"
        );
        assert_eq!(
            snapshot.http_calls[0].error.as_deref(),
            Some("upstream failed with Bearer [redacted]")
        );
    }
}
