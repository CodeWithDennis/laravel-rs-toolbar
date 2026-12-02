use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{CollectContext, Collector};

/// Built-in collector for matched route metadata, middleware, and Inertia component info.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RouteCollector;

impl RouteCollector {
    /// Tab identifier (`"route"`).
    pub const ID: &'static str = "route";

    /// Creates a new [`RouteCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for RouteCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Route")
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "method": snapshot.summary.method,
            "path": snapshot.summary.path,
            "query_string": snapshot.summary.query_string,
            "status": snapshot.summary.status,
            "uri": snapshot.route_uri,
            "handler": snapshot.route_handler,
            "domain": snapshot.route_domain,
            "middleware": snapshot.route_middleware,
            "params": snapshot.route_params,
            "is_inertia": snapshot.summary.is_inertia,
            "inertia_component": snapshot.summary.inertia_component,
        })
    }
}
