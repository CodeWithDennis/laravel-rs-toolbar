mod telemetry;

use std::sync::Arc;
use std::time::Instant;

use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber, span};
use tracing_subscriber::layer::{Context, Filter};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Layer};

use self::telemetry::{
    EventVisitor, LARAVEL_CACHE_TARGET, LARAVEL_HTTP_CLIENT_TARGET, LARAVEL_MAIL_TARGET,
    LARAVEL_SMS_TARGET, LARAVEL_VIEW_TARGET, MAX_EXTRACTED_FIELDS, format_location,
    handle_framework_telemetry, is_telemetry_target,
};
use crate::redact::extract_redacted_context_strings;
use crate::store::{MessageLevel, MessageMetadata, RequestScope, ToolbarStore, active_scope};

const SELF_TARGET: &str = "laravel_rs_toolbar";
const LARAVEL_ERRORS_TARGET: &str = "laravel::errors";

/// Targets ignored at all levels by default because Toolbar captures them in dedicated tabs.
const DEFAULT_IGNORED_TARGETS: &[&str] = &["sqlx::query"];

/// Low-level transport/runtime targets ignored at `DEBUG` and `TRACE` by default so
/// setting `TOOLBAR_LOG_LEVEL=debug` does not drown application logs in framing noise.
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

/// Shared capture mode toggles used across collector registration, log-layer planning,
/// [`ToolbarLogLayer`], and [`ToolbarTracingFilter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureFlags {
    pub(crate) messages: bool,
    pub(crate) telemetry: bool,
    pub(crate) spans: bool,
}

impl CaptureFlags {
    pub(crate) const fn all() -> Self {
        Self {
            messages: true,
            telemetry: true,
            spans: true,
        }
    }

    pub(crate) const fn none() -> Self {
        Self {
            messages: false,
            telemetry: false,
            spans: false,
        }
    }

    pub(crate) const fn any(self) -> bool {
        self.messages || self.telemetry || self.spans
    }
}

/// A [`tracing_subscriber::Layer`] that captures `tracing` (and `log`-bridged) events into
/// the active Toolbar request's Messages tab, routes framework telemetry events (`laravel::cache`,
/// `laravel::http::client`, `laravel::mail`, `laravel::sms`, `laravel::view`) into their
/// dedicated request buffers, and automatically records application `tracing` spans on the
/// Timeline tab.
///
/// [`crate::ToolbarServiceProvider`] registers this layer automatically via
/// `laravel::container::Registrar::logging()` whenever any Messages, Telemetry, or Timeline
/// collector is enabled, so standard `tracing::info!`, `tracing::warn!`, `tracing::error!`,
/// `tracing::debug!`, framework telemetry, and application spans appear in the toolbar with
/// zero setup.
///
/// Outside a profiled HTTP request, [`Layer::on_event`] and [`Layer::on_new_span`] return
/// immediately without allocating or acquiring any lock.
///
/// If your application installs a custom global `tracing` subscriber before
/// `Application::run()`, you can attach `ToolbarLogLayer::new()` directly to your subscriber.
#[derive(Clone, Debug)]
pub struct ToolbarLogLayer {
    store_nonce: Option<u64>,
    ignored_targets: Arc<[String]>,
    include_default_ignored: bool,
    capture: CaptureFlags,
    message_filter: Option<Arc<EnvFilter>>,
}

impl Default for ToolbarLogLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolbarLogLayer {
    /// Creates a log layer that captures events into whichever Toolbar request scope is active
    /// on the current Tokio task.
    #[must_use]
    pub fn new() -> Self {
        Self {
            store_nonce: None,
            ignored_targets: Arc::from([]),
            include_default_ignored: true,
            capture: CaptureFlags::all(),
            message_filter: None,
        }
    }

    /// Creates a log layer scoped specifically to requests profiled by `store`.
    #[must_use]
    pub fn for_store(store: &ToolbarStore) -> Self {
        Self {
            store_nonce: Some(store.nonce()),
            ignored_targets: Arc::from([]),
            include_default_ignored: true,
            capture: CaptureFlags::all(),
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
    /// Events and spans from `laravel_rs_toolbar` itself are always ignored to prevent
    /// recursive logging.
    #[must_use]
    pub const fn without_default_ignored_targets(mut self) -> Self {
        self.include_default_ignored = false;
        self
    }

    /// Enables or disables capturing application log events into the Messages tab.
    #[must_use]
    pub const fn with_capture_messages(mut self, enabled: bool) -> Self {
        self.capture.messages = enabled;
        self
    }

    /// Enables or disables capturing framework telemetry events (`laravel::cache`,
    /// `laravel::http::client`, `laravel::mail`, `laravel::sms`, `laravel::view`) into their
    /// dedicated tabs.
    #[must_use]
    pub const fn with_capture_telemetry(mut self, enabled: bool) -> Self {
        self.capture.telemetry = enabled;
        self
    }

    /// Enables or disables automatic capture of `tracing` spans into the Timeline tab.
    ///
    /// Enabled by default. Framework and low-level transport spans (such as `sqlx`, `hyper`,
    /// `tokio`, and `laravel::cache`) are skipped automatically.
    #[must_use]
    pub const fn with_capture_spans(mut self, enabled: bool) -> Self {
        self.capture.spans = enabled;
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
        let filter = ToolbarTracingFilter::new(Arc::clone(&user_filter), self.capture);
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

/// Per-layer [`tracing_subscriber::layer::Filter`] attached alongside [`ToolbarLogLayer`] that
/// enforces the user's configured [`EnvFilter`] while always admitting `laravel-rust` framework
/// telemetry targets up to `DEBUG` when telemetry capture is enabled.
#[derive(Debug)]
pub(crate) struct ToolbarTracingFilter {
    user_filter: Arc<EnvFilter>,
    capture: CaptureFlags,
}

impl ToolbarTracingFilter {
    pub(crate) const fn new(user_filter: Arc<EnvFilter>, capture: CaptureFlags) -> Self {
        Self {
            user_filter,
            capture,
        }
    }

    fn is_telemetry_allowed(&self, meta: &Metadata<'_>) -> bool {
        self.capture.telemetry
            && meta.is_event()
            && is_telemetry_target(meta.target())
            && matches!(
                *meta.level(),
                Level::ERROR | Level::WARN | Level::INFO | Level::DEBUG
            )
    }
}

impl<S> Filter<S> for ToolbarTracingFilter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn enabled(&self, meta: &Metadata<'_>, cx: &Context<'_, S>) -> bool {
        if self.is_telemetry_allowed(meta) {
            return true;
        }
        if meta.is_event() {
            return self.capture.messages && Filter::enabled(self.user_filter.as_ref(), meta, cx);
        }
        if meta.is_span() {
            return (self.capture.spans || self.capture.messages)
                && Filter::enabled(self.user_filter.as_ref(), meta, cx);
        }
        false
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if self.is_telemetry_allowed(meta) {
            return Interest::always();
        }
        if meta.is_event() {
            return if self.capture.messages {
                Filter::<S>::callsite_enabled(self.user_filter.as_ref(), meta)
            } else {
                Interest::never()
            };
        }
        if meta.is_span() {
            return if self.capture.spans || self.capture.messages {
                Filter::<S>::callsite_enabled(self.user_filter.as_ref(), meta)
            } else {
                Interest::never()
            };
        }
        Interest::never()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        if !self.capture.any() {
            return Some(LevelFilter::OFF);
        }
        let user_hint = if self.capture.messages || self.capture.spans {
            Filter::<S>::max_level_hint(self.user_filter.as_ref())
        } else {
            Some(LevelFilter::OFF)
        };
        if self.capture.telemetry {
            user_hint.map(|hint| hint.max(LevelFilter::DEBUG))
        } else {
            user_hint
        }
    }

    fn event_enabled(&self, event: &Event<'_>, cx: &Context<'_, S>) -> bool {
        if self.is_telemetry_allowed(event.metadata()) {
            return true;
        }
        self.capture.messages && Filter::event_enabled(self.user_filter.as_ref(), event, cx)
    }

    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        if self.capture.spans || self.capture.messages {
            Filter::on_new_span(self.user_filter.as_ref(), attrs, id, ctx);
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        if self.capture.spans || self.capture.messages {
            Filter::on_record(self.user_filter.as_ref(), id, values, ctx);
        }
    }

    fn on_enter(&self, id: &span::Id, ctx: Context<'_, S>) {
        if self.capture.spans || self.capture.messages {
            Filter::on_enter(self.user_filter.as_ref(), id, ctx);
        }
    }

    fn on_exit(&self, id: &span::Id, ctx: Context<'_, S>) {
        if self.capture.spans || self.capture.messages {
            Filter::on_exit(self.user_filter.as_ref(), id, ctx);
        }
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        if self.capture.spans || self.capture.messages {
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

impl<S> Layer<S> for ToolbarLogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, _attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        if !self.capture.spans {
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
        if !self.capture.spans {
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
        if !self.capture.messages && !self.capture.telemetry {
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

        if !is_telemetry && !is_log_bridge && !self.capture.messages {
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

        let suppressed_telemetry = if self.capture.telemetry {
            handle_framework_telemetry(&scope, effective_target, level, &visitor)
        } else {
            false
        };

        if !self.capture.messages {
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

        let target = (!effective_target.is_empty()).then(|| effective_target.to_owned());
        let location =
            resolve_event_location(target.as_deref(), is_log_bridge, metadata, &mut visitor);

        let context = extract_redacted_context_strings()
            .into_iter()
            .take(MAX_EXTRACTED_FIELDS)
            .collect();

        let meta = MessageMetadata {
            target,
            location,
            fields: visitor.fields,
            context,
        };

        scope.record_message_with_metadata(MessageLevel::from(level), visitor.message, meta);
    }
}

fn resolve_event_location(
    effective_target: Option<&str>,
    is_log_bridge: bool,
    metadata: &Metadata<'_>,
    visitor: &mut EventVisitor,
) -> Option<String> {
    if effective_target == Some(LARAVEL_ERRORS_TARGET) {
        visitor
            .fields
            .remove("location")
            .or_else(|| format_location(metadata.file(), metadata.line().map(u64::from)))
    } else if is_log_bridge {
        format_location(visitor.log_file.as_deref(), visitor.log_line)
    } else {
        format_location(metadata.file(), metadata.line().map(u64::from))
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
    use std::fmt;
    use std::time::Duration;

    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::{Layer, Registry};

    use super::*;
    use crate::store::{CacheOperation, RequestScope};

    #[test]
    fn matches_target_on_module_boundaries() {
        assert!(matches_target("sqlx::query", "sqlx::query"));
        assert!(matches_target("sqlx::query::detail", "sqlx::query"));
        assert!(!matches_target("sqlx::query_builder", "sqlx::query"));
        assert!(matches_target("hyper::proto::h1", "hyper"));
        assert!(!matches_target("hyperdrive::app", "hyper"));
        assert!(matches_target(
            "laravel_rs_toolbar::store",
            "laravel_rs_toolbar"
        ));
        assert!(!matches_target(
            "laravel_rs_toolbar_ext",
            "laravel_rs_toolbar"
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
            ToolbarLogLayer::new()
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
                tracing::error!(target: "laravel_rs_toolbar::store", "internal self log");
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

    fn assert_captured_app_messages(messages: &[crate::store::ToolbarMessage]) {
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
        let expected_prefix = format!("{}:", file!());
        assert!(
            messages[0]
                .location
                .as_deref()
                .is_some_and(|l| l.starts_with(&expected_prefix))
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
        let subscriber = Registry::default().with(ToolbarLogLayer::new());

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
            Registry::default().with(ToolbarLogLayer::new().without_default_ignored_targets()),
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
                tracing::warn!(target: "laravel_rs_toolbar", "never captured");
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
        let subscriber = Registry::default().with(ToolbarLogLayer::new());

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
    async fn captures_application_tracing_spans_and_skips_noisy_or_disabled_spans() {
        use tracing::Instrument;

        let dispatch = tracing::Dispatch::new(
            Registry::default().with(
                ToolbarLogLayer::new()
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
                    let _toolbar =
                        tracing::info_span!(target: "laravel_rs_toolbar::mw", "toolbar_span")
                            .entered();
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
            Registry::default().with(ToolbarLogLayer::new().with_capture_spans(false));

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
    async fn toolbar_tracing_filter_admits_debug_telemetry_at_info_without_leaking_to_messages() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default().with(
            ToolbarLogLayer::new()
                .without_default_ignored_targets()
                .into_filtered_layer(None, "info"),
        );

        scope
            .run(async {
                // Regular DEBUG app event is filtered out by user_filter=info.
                tracing::debug!(target: "app::noise", "ignored debug app log");
                // INFO app event passes user_filter=info.
                tracing::info!(target: "app::orders", "order placed");
                // Framework DEBUG telemetry passes ToolbarTracingFilter even at LOG_LEVEL=info,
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
}
