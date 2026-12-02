use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{Badge, CollectContext, Collector, RegisterContext};

/// Built-in collector for Inertia page payloads and rendered view templates.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct ViewsCollector;

impl ViewsCollector {
    /// Tab identifier (`"views"`).
    pub const ID: &'static str = "views";

    /// Creates a new [`ViewsCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for ViewsCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Views")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        cx.enable_telemetry_capture();
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let snapshot = cx.snapshot();
        let count = usize::from(snapshot.inertia_page.is_some()) + snapshot.views.len();
        (count > 0).then(|| Badge::new(count))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "inertia": snapshot.inertia_page,
            "is_inertia_xhr": snapshot.summary.is_inertia,
            "templates": snapshot.views,
            "truncated_count": snapshot.truncated_views,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::collector::RequestSnapshot;
    use crate::store::CapturedView;

    #[test]
    fn combines_inertia_page_and_rendered_templates() {
        let collector = ViewsCollector::new();
        let empty = RequestSnapshot::default();
        assert_eq!(collector.badge(&CollectContext::new(&empty)), None);

        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.is_inertia = true;
        snapshot.inertia_page = Some(json!({
            "component": "Dashboard/Index",
            "props": { "stats": { "users": 12 } },
            "url": "/dashboard",
        }));
        snapshot.views.push(CapturedView::new(
            "emails/welcome.html",
            "minijinja",
            Duration::from_millis(3),
            Duration::from_millis(4),
        ));
        snapshot.truncated_views = 1;

        let cx = CollectContext::new(&snapshot);
        assert_eq!(collector.badge(&cx), Some(Badge::new(2)));

        let data = collector.collect(&cx);
        assert_eq!(data["inertia"]["component"], "Dashboard/Index");
        assert_eq!(data["is_inertia_xhr"], true);
        assert_eq!(data["templates"][0]["name"], "emails/welcome.html");
        assert_eq!(data["templates"][0]["engine"], "minijinja");
        assert_eq!(data["truncated_count"], 1);
    }
}
