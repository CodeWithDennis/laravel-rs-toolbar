use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use serde_json::Value;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::{EnvFilter, Layer};

use crate::store::{LensStore, MessageLevel, MessageMetadata, active_scope};

const SELF_TARGET: &str = "laravel_rust_lens";
const LARAVEL_ERRORS_TARGET: &str = "laravel::errors";
const MAX_EXTRACTED_FIELDS: usize = 64;

/// Targets ignored at all levels by default because Lens captures them in dedicated tabs.
const DEFAULT_IGNORED_TARGETS: &[&str] = &["sqlx::query"];

/// Low-level transport/runtime targets ignored at `DEBUG` and `TRACE` by default so
/// setting `LENS_LOG_LEVEL=debug` does not drown application logs in framing noise.
/// `INFO`, `WARN`, and `ERROR` events from these targets are still captured.
const DEFAULT_NOISY_DEBUG_TARGETS: &[&str] =
    &["hyper", "hyper_util", "h2", "mio", "rustls", "want"];

/// A [`tracing_subscriber::Layer`] that captures `tracing` (and `log`-bridged) events into
/// the active Lens request's Messages tab.
///
/// [`crate::MessagesCollector`] registers this layer automatically via
/// `laravel::container::Registrar::logging()`, so standard `tracing::info!`, `tracing::warn!`,
/// `tracing::error!`, and `tracing::debug!` calls appear in the toolbar with zero setup.
///
/// Outside a profiled HTTP request, [`Layer::on_event`] returns immediately without allocating
/// or acquiring any lock.
///
/// If your application installs a custom global `tracing` subscriber before
/// `Application::run()`, you can attach `LensLogLayer::new()` directly to your subscriber.
#[derive(Clone, Debug)]
pub struct LensLogLayer {
    store_nonce: Option<u64>,
    ignored_targets: Arc<[String]>,
    include_default_ignored: bool,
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
        }
    }

    /// Creates a log layer scoped specifically to requests profiled by `store`.
    #[must_use]
    pub fn for_store(store: &LensStore) -> Self {
        Self {
            store_nonce: Some(store.nonce()),
            ignored_targets: Arc::from([]),
            include_default_ignored: true,
        }
    }

    /// Adds target prefixes (matched on `::` boundaries) to ignore when capturing events.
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

    /// Disables the built-in noisy target exclusions (`sqlx::query` and transport debug logs).
    ///
    /// Events from `laravel_rust_lens` itself are always ignored to prevent recursive logging.
    #[must_use]
    pub const fn without_default_ignored_targets(mut self) -> Self {
        self.include_default_ignored = false;
        self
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
}

impl<S: Subscriber> Layer<S> for LensLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let Some(scope) = active_scope(self.store_nonce) else {
            return;
        };

        let metadata = event.metadata();
        let level = *metadata.level();
        let raw_target = metadata.target();
        let is_log_bridge = raw_target == "log";

        if !is_log_bridge {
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

        if is_log_bridge {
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

#[derive(Default)]
struct EventVisitor {
    message: String,
    fields: BTreeMap<String, String>,
    log_target: Option<String>,
    log_file: Option<String>,
    log_line: Option<u64>,
}

impl EventVisitor {
    fn record_value(&mut self, field: &Field, value: String) {
        let name = field.name();
        if name == "message" {
            self.message = value;
            return;
        }
        if name.starts_with("log.") {
            return;
        }
        if self.fields.len() < MAX_EXTRACTED_FIELDS {
            let clean_name = name.strip_prefix("r#").unwrap_or(name);
            self.fields.insert(clean_name.to_owned(), value);
        }
    }
}

impl Visit for EventVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record_value(field, value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == "log.line" {
            self.log_line = u64::try_from(value).ok();
            return;
        }
        self.record_value(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "log.line" {
            self.log_line = Some(value);
            return;
        }
        self.record_value(field, value.to_string());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.record_value(field, value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.record_value(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_value(field, value.to_string());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "log.target" => {
                self.log_target = Some(value.to_owned());
            }
            "log.file" => {
                self.log_file = Some(value.to_owned());
            }
            _ => self.record_value(field, value.to_owned()),
        }
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.record_value(field, format!("{value:?}"));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn StdError + 'static)) {
        self.record_value(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_value(field, format!("{value:?}"));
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
    if laravel::context::Context::current().is_none() {
        return BTreeMap::new();
    }
    laravel::context::all()
        .into_iter()
        .take(MAX_EXTRACTED_FIELDS)
        .map(|(k, v)| (k, format_json_value(&v)))
        .collect()
}

fn format_json_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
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
}
