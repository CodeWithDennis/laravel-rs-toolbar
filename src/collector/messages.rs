use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{Badge, BadgeTone, CollectContext, Collector, RegisterContext};
use crate::store::MessageLevel;

/// Built-in collector for messages captured from `laravel-rust`'s `tracing` logging pipeline.
#[derive(Debug)]
#[non_exhaustive]
pub struct MessagesCollector {
    capture_tracing: bool,
    log_filter: Option<String>,
    ignored_targets: Vec<String>,
    include_default_ignored: bool,
    capture_spans: Option<bool>,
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
            capture_spans: None,
        }
    }

    /// Disables automatic registration of Messages capture on `laravel-rust`'s
    /// `Registrar::logging()` pipeline.
    ///
    /// Useful when attaching [`crate::ToolbarStore::log_layer`] to a custom `tracing_subscriber`
    /// manually.
    #[must_use]
    pub const fn without_tracing(mut self) -> Self {
        self.capture_tracing = false;
        self
    }

    /// Overrides the `tracing` level or filter directive used by Toolbar (e.g. `"debug"` or
    /// `"info,app=debug"`). Takes precedence over `TOOLBAR_LOG_LEVEL` and the application's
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

    /// Disables all built-in noisy target exclusions: `sqlx::query`, low-level transport debug
    /// logs (`hyper`, `h2`, `mio`, `rustls`, `want`), default Messages suppression for framework
    /// telemetry targets (`laravel::cache`, `laravel::http::client`, `laravel::mail`,
    /// `laravel::sms`, `laravel::view`), and default ignored span targets.
    ///
    /// Events and spans from `laravel_rs_toolbar` itself are always ignored.
    #[must_use]
    pub const fn without_default_ignored_targets(mut self) -> Self {
        self.include_default_ignored = false;
        self
    }

    /// Overrides whether automatic `tracing` spans are captured into the Timeline tab
    /// (takes precedence over `TOOLBAR_CAPTURE_SPANS`).
    #[must_use]
    pub const fn with_capture_spans(mut self, enabled: bool) -> Self {
        self.capture_spans = Some(enabled);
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
        cx.configure_log_capture(
            self.capture_tracing,
            self.log_filter.clone(),
            self.ignored_targets.clone(),
            self.include_default_ignored,
            self.capture_spans,
        );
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
