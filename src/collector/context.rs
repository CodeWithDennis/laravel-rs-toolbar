use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{Badge, CollectContext, Collector};

/// Built-in collector for `laravel::context` values captured during a request.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct ContextCollector;

impl ContextCollector {
    /// Tab identifier (`"context"`).
    pub const ID: &'static str = "context";

    /// Creates a new [`ContextCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for ContextCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Context")
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let count = cx.snapshot().context_values.len();
        (count > 0).then(|| Badge::new(count))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "count": snapshot.context_values.len(),
            "values": snapshot.context_values,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::RequestSnapshot;

    #[test]
    fn collects_context_values_and_sets_badge() {
        let collector = ContextCollector::new();
        let empty = RequestSnapshot::default();
        assert_eq!(collector.badge(&CollectContext::new(&empty)), None);

        let mut snapshot = RequestSnapshot::default();
        snapshot
            .context_values
            .insert("tenant".to_owned(), "acme".to_owned());
        snapshot
            .context_values
            .insert("request_id".to_owned(), "req-42".to_owned());

        let cx = CollectContext::new(&snapshot);
        assert_eq!(collector.badge(&cx), Some(Badge::new(2)));

        let data = collector.collect(&cx);
        assert_eq!(data["count"], 2);
        assert_eq!(data["values"]["tenant"], "acme");
        assert_eq!(data["values"]["request_id"], "req-42");
    }
}
