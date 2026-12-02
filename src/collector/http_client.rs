use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{Badge, BadgeTone, CollectContext, Collector, RegisterContext};
use crate::store::{CapturedHttpCall, round_ms};

/// Built-in collector for outbound HTTP client requests, status codes, errors, and timings.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct HttpClientCollector;

impl HttpClientCollector {
    /// Tab identifier (`"http_client"`).
    pub const ID: &'static str = "http_client";

    /// Creates a new [`HttpClientCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for HttpClientCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("HTTP")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        cx.enable_telemetry_capture();
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let calls = &cx.snapshot().http_calls;
        if calls.is_empty() {
            return None;
        }
        let failed = calls.iter().filter(|c| is_failed_call(c)).count();
        let tone = if failed > 0 {
            BadgeTone::Danger
        } else {
            BadgeTone::Info
        };
        Some(Badge::new(calls.len()).with_tone(tone))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let failed_count = snapshot
            .http_calls
            .iter()
            .filter(|c| is_failed_call(c))
            .count();
        let total_ms = round_ms(
            snapshot
                .http_calls
                .iter()
                .map(|c| c.duration.as_secs_f64() * 1000.0)
                .sum(),
        );
        json!({
            "count": snapshot.http_calls.len(),
            "failed_count": failed_count,
            "total_ms": total_ms,
            "truncated_count": snapshot.truncated_http_calls,
            "requests": snapshot.http_calls,
        })
    }
}

const fn is_failed_call(call: &CapturedHttpCall) -> bool {
    call.error.is_some() || matches!(call.status, Some(status) if status >= 400)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::collector::RequestSnapshot;

    #[test]
    fn summarizes_outbound_http_calls_and_failure_badges() {
        let collector = HttpClientCollector::new();
        let empty = RequestSnapshot::default();
        assert_eq!(collector.badge(&CollectContext::new(&empty)), None);

        let mut ok_snap = RequestSnapshot::default();
        ok_snap.http_calls.push(
            CapturedHttpCall::new(
                "GET",
                "https://api.example.com/health",
                Duration::from_millis(12),
                Duration::from_millis(1),
            )
            .with_status(200),
        );
        assert_eq!(
            collector.badge(&CollectContext::new(&ok_snap)),
            Some(Badge::new(1).with_tone(BadgeTone::Info))
        );

        let mut fail_snap = ok_snap;
        fail_snap.http_calls.push(
            CapturedHttpCall::new(
                "POST",
                "https://api.example.com/charge",
                Duration::from_millis(30),
                Duration::from_millis(15),
            )
            .with_status(502),
        );
        fail_snap.http_calls.push(
            CapturedHttpCall::new(
                "GET",
                "https://api.example.com/timeout",
                Duration::from_millis(5),
                Duration::from_millis(50),
            )
            .with_error("timed out"),
        );
        fail_snap.truncated_http_calls = 1;

        let cx = CollectContext::new(&fail_snap);
        assert_eq!(
            collector.badge(&cx),
            Some(Badge::new(3).with_tone(BadgeTone::Danger))
        );

        let data = collector.collect(&cx);
        assert_eq!(data["count"], 3);
        assert_eq!(data["failed_count"], 2);
        assert_eq!(data["total_ms"], 47.0);
        assert_eq!(data["truncated_count"], 1);
        assert_eq!(data["requests"].as_array().unwrap().len(), 3);
    }
}
