use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{CollectContext, Collector};

/// Built-in collector for redacted request/response headers, query parameters, request input,
/// response preview, and redirect linkage.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RequestHeadersCollector;

impl RequestHeadersCollector {
    /// Tab identifier (`"request"`).
    pub const ID: &'static str = "request";

    /// Creates a new [`RequestHeadersCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for RequestHeadersCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Request")
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        json!({
            "request_headers": snapshot.request_headers,
            "response_headers": snapshot.response_headers,
            "query_params": snapshot.query_params,
            "input": snapshot.request_input,
            "response_bytes": snapshot.summary.response_bytes,
            "response_content_type": snapshot.response_content_type,
            "response_preview": snapshot.response_preview,
            "redirect_from": snapshot.summary.redirect_from,
            "redirect_from_label": snapshot.summary.redirect_from_label,
            "redirect_to": snapshot.summary.redirect_to,
        })
    }
}
