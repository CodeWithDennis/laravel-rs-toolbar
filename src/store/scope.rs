use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::collector::{Entry, RequestSnapshot};
use crate::redact::cap_json_value;

use super::mutex_lock;
use super::types::{
    CapturedCacheEvent, CapturedException, CapturedHttpCall, CapturedMail, CapturedQuery,
    CapturedView, MAX_FIELDS_PER_MESSAGE, MailKind, MessageLevel, MessageMetadata, TimelineSpan,
    ToolbarMessage, TracingSpan, cap_string, cap_string_map, now_ms,
};

tokio::task_local! {
    static ACTIVE_SCOPE: RequestScope;
}

#[derive(Default)]
pub(crate) struct RequestData {
    pub(crate) queries: Vec<CapturedQuery>,
    pub(crate) messages: Vec<ToolbarMessage>,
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
            self.data.messages.push(ToolbarMessage {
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

    fn with_open_buffer<R>(&self, f: impl FnOnce(&mut ActiveBuffer) -> R) -> Option<R> {
        if self.is_closed() {
            return None;
        }
        let mut buf = mutex_lock(&self.inner.buffer);
        if buf.closed {
            drop(buf);
            return None;
        }
        Some(f(&mut buf))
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

    /// Runs `future` with this [`RequestScope`] active so Toolbar helpers and queries
    /// inside spawned tasks record into this request.
    pub async fn run<F: Future>(&self, future: F) -> F::Output {
        run_in_scope(self.clone(), future).await
    }

    /// Records a captured SQL query on this request's Queries tab.
    #[cfg(feature = "database")]
    #[cfg_attr(docsrs, doc(cfg(feature = "database")))]
    pub fn record_query(&self, query: CapturedQuery) {
        self.with_open_buffer(|buf| buf.push_query(query));
    }

    /// Appends a message to this request's Messages tab.
    pub fn record_message(&self, level: MessageLevel, message: impl Into<String>) {
        if self.is_closed() {
            return;
        }
        let msg = message.into();
        if self
            .with_open_buffer(|buf| buf.push_message(level, msg))
            .unwrap_or(false)
        {
            self.inner.messages_full.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn messages_full(&self) -> bool {
        self.inner.messages_full.load(Ordering::Relaxed)
    }

    pub(crate) fn increment_truncated_messages(&self) {
        self.with_open_buffer(ActiveBuffer::increment_truncated_messages);
    }

    pub(crate) fn record_message_with_metadata(
        &self,
        level: MessageLevel,
        message: String,
        meta: MessageMetadata,
    ) {
        if self
            .with_open_buffer(|buf| buf.push_message_with_metadata(level, message, meta))
            .unwrap_or(false)
        {
            self.inner.messages_full.store(true, Ordering::Relaxed);
        }
    }

    /// Records a named timing span on this request's Timeline tab.
    pub fn record_span(&self, label: impl Into<String>, started: Instant, duration: Duration) {
        if self.is_closed() {
            return;
        }
        let label = label.into();
        self.with_open_buffer(|buf| buf.push_span(label, started, duration));
    }

    /// Records a captured exception on this request's Exceptions tab.
    pub fn record_exception(&self, exception: CapturedException) {
        self.with_open_buffer(|buf| buf.push_exception(exception));
    }

    /// Records a cache operation on this request's Cache tab.
    pub fn record_cache_event(&self, event: CapturedCacheEvent) {
        self.with_open_buffer(|buf| buf.push_cache_event(event));
    }

    /// Records an outbound HTTP client call on this request's HTTP tab.
    pub fn record_http_call(&self, call: CapturedHttpCall) {
        self.with_open_buffer(|buf| buf.push_http_call(call));
    }

    /// Records an outbound email or SMS message on this request's Mail tab.
    pub fn record_mail(&self, mail: CapturedMail) {
        self.with_open_buffer(|buf| buf.push_mail(mail));
    }

    pub(crate) fn merge_mail_body(
        &self,
        kind: MailKind,
        id: &str,
        text: Option<String>,
        html: Option<String>,
    ) {
        self.with_open_buffer(|buf| buf.merge_mail_body(kind, id, text, html));
    }

    /// Records a rendered view template on this request's Views tab.
    pub fn record_view(&self, view: CapturedView) {
        self.with_open_buffer(|buf| buf.push_view(view));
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
        self.with_open_buffer(|buf| buf.push_tracing_span(label, target, started, duration));
    }

    pub(crate) fn elapsed_since_start(&self) -> Duration {
        self.inner.started.elapsed()
    }

    /// Appends a raw JSON entry under `key` for this request.
    pub fn record_entry(&self, key: &'static str, value: Value) {
        self.with_open_buffer(|buf| buf.push_raw_entry(key, value));
    }

    /// Appends a strongly typed [`Entry`] for this request.
    pub fn record_typed<E: Entry>(&self, entry: E) {
        let rejected = self.with_open_buffer(|buf| buf.push_typed_entry(entry));
        drop(rejected);
    }
}

/// RAII guard tracking an in-flight request buffer and active-request count.
pub(crate) struct ActiveRequestGuard {
    scope: RequestScope,
    active_counter: Arc<AtomicUsize>,
}

impl ActiveRequestGuard {
    pub(super) fn new(
        store_nonce: u64,
        started: Instant,
        max_entries: usize,
        active_counter: Arc<AtomicUsize>,
    ) -> Self {
        let inner = Arc::new(ScopeInner::new(started, max_entries));
        active_counter.fetch_add(1, Ordering::Relaxed);
        let scope = RequestScope { store_nonce, inner };
        Self {
            scope,
            active_counter,
        }
    }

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
    if let Some(scope) = active_scope(expected_nonce) {
        scope.with_open_buffer(f);
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::CacheOperation;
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
    fn tracks_truncation_per_category() {
        let mut buf = ActiveBuffer::new(Instant::now(), 2);
        buf.push_message(MessageLevel::Info, "1".to_owned());
        buf.push_message(MessageLevel::Info, "2".to_owned());
        buf.push_message(MessageLevel::Info, "3".to_owned());
        assert_eq!(buf.data.messages.len(), 2);
        assert_eq!(buf.data.truncated_messages, 1);
        assert_eq!(buf.data.truncated_queries, 0);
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
    fn closed_scope_ignores_late_telemetry() {
        let scope = RequestScope::new_for_test();
        let cloned = scope.clone();
        scope.record_message(MessageLevel::Info, "before close");
        let snapshot = scope.into_snapshot();
        assert_eq!(snapshot.messages.len(), 1);
        assert!(cloned.is_closed());
        cloned.record_message(MessageLevel::Warn, "after close");
        assert!(cloned.into_snapshot().messages.is_empty());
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
}
