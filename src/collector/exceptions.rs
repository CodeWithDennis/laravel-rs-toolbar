use std::borrow::Cow;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::collector::{Badge, BadgeTone, CollectContext, Collector, RegisterContext};

/// Built-in collector for reported `laravel-rust` errors and exceptions.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct ExceptionsCollector;

impl ExceptionsCollector {
    /// Tab identifier (`"exceptions"`).
    pub const ID: &'static str = "exceptions";

    /// Creates a new [`ExceptionsCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for ExceptionsCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Exceptions")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        let store = Arc::clone(cx.store());
        cx.registrar().errors().report_all(move |err| {
            store.record_error(err);
        });
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let count = cx.snapshot().exceptions.len();
        (count > 0).then(|| Badge::new(count).with_tone(BadgeTone::Danger))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "count": snapshot.exceptions.len(),
            "truncated_count": snapshot.truncated_exceptions,
            "items": snapshot.exceptions,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::collector::RequestSnapshot;
    use crate::store::CapturedException;

    #[test]
    fn collects_exceptions_and_sets_danger_badge() {
        let collector = ExceptionsCollector::new();
        let empty = RequestSnapshot::default();
        assert_eq!(collector.badge(&CollectContext::new(&empty)), None);

        let mut snapshot = RequestSnapshot::default();
        snapshot.exceptions.push(
            CapturedException::new(
                "app::BillingError",
                "card declined",
                422,
                1_700_000_000,
                Duration::from_millis(5),
            )
            .with_location("src/billing.rs:42")
            .with_chain(vec!["stripe timeout".to_owned()]),
        );
        snapshot.truncated_exceptions = 2;

        let cx = CollectContext::new(&snapshot);
        assert_eq!(
            collector.badge(&cx),
            Some(Badge::new(1).with_tone(BadgeTone::Danger))
        );

        let data = collector.collect(&cx);
        assert_eq!(data["count"], 1);
        assert_eq!(data["truncated_count"], 2);
        assert_eq!(data["items"][0]["error_type"], "app::BillingError");
        assert_eq!(data["items"][0]["message"], "card declined");
        assert_eq!(data["items"][0]["status"], 422);
        assert_eq!(data["items"][0]["location"], "src/billing.rs:42");
        assert_eq!(data["items"][0]["chain"], json!(["stripe timeout"]));
    }
}
