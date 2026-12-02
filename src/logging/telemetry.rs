use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::time::Duration;

use tracing::Level;
use tracing::field::{Field, Visit};

use crate::redact::{REDACTED, is_sensitive_key, redact_url, scrub_secret_text};
use crate::store::{
    CacheOperation, CapturedCacheEvent, CapturedHttpCall, CapturedMail, CapturedView, MailKind,
    RequestScope, duration_from_ms,
};

pub(super) const LARAVEL_CACHE_TARGET: &str = "laravel::cache";
pub(super) const LARAVEL_HTTP_CLIENT_TARGET: &str = "laravel::http::client";
pub(super) const LARAVEL_MAIL_TARGET: &str = "laravel::mail";
pub(super) const LARAVEL_SMS_TARGET: &str = "laravel::sms";
pub(super) const LARAVEL_VIEW_TARGET: &str = "laravel::view";
pub(super) const MAX_EXTRACTED_FIELDS: usize = 64;

pub(super) fn is_telemetry_target(target: &str) -> bool {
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
pub(super) fn handle_framework_telemetry(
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
pub(super) struct EventVisitor {
    pub(super) message: String,
    pub(super) fields: BTreeMap<String, String>,
    pub(super) log_target: Option<String>,
    pub(super) log_file: Option<String>,
    pub(super) log_line: Option<u64>,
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

pub(super) fn format_location(file: Option<&str>, line: Option<u64>) -> Option<String> {
    let file = file.filter(|f| !f.is_empty())?;
    match line {
        Some(line) => Some(format!("{file}:{line}")),
        None => Some(file.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::{Layer, Registry};

    use super::*;
    use crate::logging::{ToolbarLogLayer, build_env_filter};
    use crate::store::{MessageLevel, RequestScope};

    #[tokio::test]
    async fn captures_cache_telemetry_and_preserves_cache_warnings_in_messages() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(ToolbarLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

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
            .with(ToolbarLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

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
            .with(ToolbarLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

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
            .with(ToolbarLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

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
            .with(ToolbarLogLayer::new().with_filter(build_env_filter(Some("debug"), "info")));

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
    async fn redacts_sensitive_tracing_fields_and_mail_previews() {
        let scope = RequestScope::new_for_test();
        let subscriber = Registry::default()
            .with(ToolbarLogLayer::new().into_filtered_layer(Some("debug"), "info"));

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
            .with(ToolbarLogLayer::new().into_filtered_layer(Some("debug"), "info"));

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
