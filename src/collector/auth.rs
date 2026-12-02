use std::borrow::Cow;
use std::fmt;
use std::future::Future;

use laravel::axum::http::response::Parts;
use serde::Serialize;
use serde_json::{Value, json};

use crate::collector::{Badge, BoxFuture, CollectContext, Collector};
use crate::redact::redact_json_value;
use crate::store::RequestScope;

type AuthResolver = Box<dyn Fn(&Parts) -> BoxFuture<'static, Option<Value>> + Send + Sync>;

#[derive(Serialize)]
struct ResolvedAuth(Value);

/// Built-in collector for authenticated user details, with an optional custom resolver hook.
#[non_exhaustive]
pub struct AuthCollector {
    resolver: Option<AuthResolver>,
}

impl fmt::Debug for AuthCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthCollector")
            .field("has_resolver", &self.resolver.is_some())
            .finish()
    }
}

impl Default for AuthCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthCollector {
    /// Tab identifier (`"auth"`).
    pub const ID: &'static str = "auth";

    /// Creates a new [`AuthCollector`] without a custom user resolver.
    #[must_use]
    pub const fn new() -> Self {
        Self { resolver: None }
    }

    /// Configures a custom async resolver invoked during [`Collector::on_response`] to inspect
    /// the authenticated user for the current request.
    ///
    /// Returned JSON payloads are automatically redacted before being exposed in the Auth tab.
    #[must_use]
    pub fn with_resolver<F, Fut>(mut self, resolver: F) -> Self
    where
        F: Fn(&Parts) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<Value>> + Send + 'static,
    {
        self.resolver = Some(Box::new(move |parts: &Parts| Box::pin(resolver(parts))));
        self
    }
}

impl Collector for AuthCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Auth")
    }

    async fn on_response(&self, parts: &Parts, scope: &RequestScope) {
        if let Some(ref resolver) = self.resolver
            && let Some(user) = resolver(parts).await
        {
            scope.record_typed(ResolvedAuth(user));
        }
    }

    fn badge(&self, _cx: &CollectContext<'_>) -> Option<Badge> {
        None
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let resolved = cx
            .entries::<ResolvedAuth>()
            .last()
            .map(|entry| redact_json_value(entry.0.clone()));
        let inertia_user = if resolved.is_none() && snapshot.auth_user.is_none() {
            snapshot
                .inertia_page
                .as_ref()
                .and_then(|page| page.get("props"))
                .and_then(|props| props.get("auth"))
                .and_then(|auth| auth.get("user"))
                .filter(|v| !v.is_null())
                .map(|v| redact_json_value(v.clone()))
        } else {
            None
        };

        let user_label = resolved
            .as_ref()
            .and_then(derive_user_label)
            .or_else(|| snapshot.summary.user_label.clone())
            .or_else(|| inertia_user.as_ref().and_then(derive_user_label));
        let user = resolved
            .or_else(|| snapshot.auth_user.clone())
            .or(inertia_user);
        let authenticated = user.as_ref().is_some_and(|v| !v.is_null());

        json!({
            "authenticated": authenticated,
            "user_label": user_label,
            "user": user,
        })
    }
}

fn derive_user_label(user: &Value) -> Option<String> {
    let obj = user.as_object()?;
    for key in ["label", "name", "email"] {
        if let Some(val) = obj.get(key).and_then(Value::as_str)
            && !val.trim().is_empty()
            && val != "[redacted]"
        {
            return Some(val.to_owned());
        }
    }
    match obj.get("id") {
        Some(Value::String(s)) if !s.is_empty() => Some(format!("User #{s}")),
        Some(Value::Number(n)) => Some(format!("User #{n}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::RequestSnapshot;

    #[test]
    fn falls_back_to_snapshot_auth_user_and_has_no_badge() {
        let collector = AuthCollector::new();
        let empty = RequestSnapshot::default();
        let empty_cx = CollectContext::new(&empty);
        assert_eq!(collector.badge(&empty_cx), None);
        assert_eq!(collector.collect(&empty_cx)["authenticated"], false);

        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.user_label = Some("dennis@example.com".to_owned());
        snapshot.auth_user = Some(json!({ "id": 1, "email": "dennis@example.com" }));

        let cx = CollectContext::new(&snapshot);
        assert_eq!(collector.badge(&cx), None);
        let data = collector.collect(&cx);
        assert_eq!(data["authenticated"], true);
        assert_eq!(data["user_label"], "dennis@example.com");
        assert_eq!(data["user"]["id"], 1);
    }

    #[tokio::test]
    async fn custom_resolver_overrides_snapshot_and_redacts_secrets() {
        let collector = AuthCollector::new().with_resolver(|_parts| async {
            Some(json!({
                "id": 7,
                "name": "Ada",
                "password": "secret-hash",
                "remember_token": "tok-123",
            }))
        });

        let scope = RequestScope::new_for_test();
        let (parts, ()) = laravel::axum::http::Response::new(()).into_parts();
        collector.on_response(&parts, &scope).await;

        let mut snapshot = scope.into_snapshot();
        snapshot.auth_user = Some(json!({ "id": 999, "name": "Fallback" }));

        let data = collector.collect(&CollectContext::new(&snapshot));
        assert_eq!(data["authenticated"], true);
        assert_eq!(data["user"]["id"], 7);
        assert_eq!(data["user"]["name"], "Ada");
        assert_eq!(data["user"]["password"], "[redacted]");
        assert_eq!(data["user"]["remember_token"], "[redacted]");
    }

    #[test]
    fn falls_back_to_redacted_inertia_auth_user_props() {
        let collector = AuthCollector::new();
        let snapshot = RequestSnapshot {
            inertia_page: Some(json!({
                "component": "Dashboard",
                "props": {
                    "auth": {
                        "user": {
                            "id": 9,
                            "name": "Grace Hopper",
                            "email": "grace@example.com",
                            "password": "secret"
                        }
                    }
                }
            })),
            ..RequestSnapshot::default()
        };

        let data = collector.collect(&CollectContext::new(&snapshot));
        assert_eq!(data["authenticated"], true);
        assert_eq!(data["user_label"], "Grace Hopper");
        assert_eq!(data["user"]["id"], 9);
        assert_eq!(data["user"]["email"], "grace@example.com");
        assert_eq!(data["user"]["password"], "[redacted]");
    }
}
