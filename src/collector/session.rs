use std::borrow::Cow;
use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::collector::{Badge, BadgeTone, CollectContext, Collector};

/// Built-in collector for redacted session attributes, flash data, old input, and validation
/// errors.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct SessionCollector;

impl SessionCollector {
    /// Tab identifier (`"session"`).
    pub const ID: &'static str = "session";

    /// Creates a new [`SessionCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for SessionCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Session")
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let snapshot = cx.snapshot();
        snapshot.session_id.as_ref()?;
        let data = snapshot.session_data.as_ref()?;
        if data.is_empty() {
            return None;
        }
        let has_errors = data.get("errors").is_some_and(|v| !is_empty_json(v));
        let tone = if has_errors {
            BadgeTone::Warning
        } else {
            BadgeTone::Default
        };
        Some(Badge::new(data.len()).with_tone(tone))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let has_session = snapshot.session_id.is_some();
        let flash = snapshot.session_data.as_ref().and_then(extract_flash);
        let old_input = snapshot
            .session_data
            .as_ref()
            .and_then(|data| data.get("_old_input"))
            .filter(|v| !is_empty_json(v))
            .cloned();
        let errors = snapshot
            .session_data
            .as_ref()
            .and_then(|data| data.get("errors"))
            .filter(|v| !is_empty_json(v))
            .cloned();

        json!({
            "id": snapshot.session_id,
            "has_session": has_session,
            "flash": flash,
            "old_input": old_input,
            "errors": errors,
            "attributes": snapshot.session_data,
        })
    }
}

fn is_empty_json(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}

fn extract_flash(data: &BTreeMap<String, Value>) -> Option<Value> {
    let raw_flash = data.get("_flash")?;
    let Value::Object(flash_obj) = raw_flash else {
        return (!is_empty_json(raw_flash)).then(|| raw_flash.clone());
    };

    let has_laravel_bags = flash_obj.get("new").is_some_and(Value::is_array)
        || flash_obj.get("old").is_some_and(Value::is_array);

    if !has_laravel_bags {
        return (!flash_obj.is_empty()).then(|| Value::Object(flash_obj.clone()));
    }

    let mut resolved = Map::new();
    for bag in ["new", "old"] {
        if let Some(Value::Array(keys)) = flash_obj.get(bag) {
            for key in keys.iter().filter_map(Value::as_str) {
                if let Some(val) = data.get(key) {
                    resolved.insert(key.to_owned(), val.clone());
                }
            }
        }
    }

    (!resolved.is_empty()).then(|| Value::Object(resolved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::RequestSnapshot;

    #[test]
    fn splits_flash_old_input_and_errors_from_session_attributes() {
        let collector = SessionCollector::new();
        let empty = RequestSnapshot::default();
        assert_eq!(collector.badge(&CollectContext::new(&empty)), None);
        let empty_data = collector.collect(&CollectContext::new(&empty));
        assert_eq!(empty_data["has_session"], false);

        let mut attrs = BTreeMap::new();
        attrs.insert(
            "_flash".to_owned(),
            json!({ "new": ["status"], "old": ["notice"] }),
        );
        attrs.insert("status".to_owned(), json!("Saved!"));
        attrs.insert("notice".to_owned(), json!("Welcome back"));
        attrs.insert("_old_input".to_owned(), json!({ "email": "a@example.com" }));
        attrs.insert(
            "errors".to_owned(),
            json!({ "name": ["The name field is required."] }),
        );

        let snapshot = RequestSnapshot {
            session_id: Some("sess-123".to_owned()),
            session_data: Some(attrs),
            ..RequestSnapshot::default()
        };

        let cx = CollectContext::new(&snapshot);
        assert_eq!(
            collector.badge(&cx),
            Some(Badge::new(5).with_tone(BadgeTone::Warning))
        );

        let data = collector.collect(&cx);
        assert_eq!(data["id"], "sess-123");
        assert_eq!(data["has_session"], true);
        assert_eq!(data["flash"]["status"], "Saved!");
        assert_eq!(data["flash"]["notice"], "Welcome back");
        assert_eq!(data["old_input"]["email"], "a@example.com");
        assert_eq!(data["errors"]["name"][0], "The name field is required.");
        assert_eq!(data["attributes"]["status"], "Saved!");
    }

    #[test]
    fn uses_default_badge_tone_when_session_has_no_errors() {
        let collector = SessionCollector::new();
        let mut attrs = BTreeMap::new();
        attrs.insert("theme".to_owned(), json!("dark"));
        attrs.insert("_flash".to_owned(), json!({ "banner": "Hello" }));

        let snapshot = RequestSnapshot {
            session_id: Some("sess-456".to_owned()),
            session_data: Some(attrs),
            ..RequestSnapshot::default()
        };

        let cx = CollectContext::new(&snapshot);
        assert_eq!(
            collector.badge(&cx),
            Some(Badge::new(2).with_tone(BadgeTone::Default))
        );

        let data = collector.collect(&cx);
        assert_eq!(data["flash"]["banner"], "Hello");
        assert!(data["errors"].is_null());
        assert!(data["old_input"].is_null());
    }
}
