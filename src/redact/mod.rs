mod keys;
mod text;
mod url;

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use self::keys::{is_url_like_key, should_redact_json_entry};
use self::url::starts_with_credential_uri_scheme;
use crate::store::cap_string;

pub(crate) use self::keys::is_sensitive_key;
pub(crate) use self::text::{mask_session_id, scrub_secret_text};
pub(crate) use self::url::{
    parse_and_redact_query_params, redact_query_string, redact_url, sanitize_headers,
};

pub(crate) const REDACTED: &str = "[redacted]";
const MAX_DEPTH_MARKER: &str = "[max depth]";
const TRUNCATED_MARKER: &str = "[truncated]";
const MAX_JSON_DEPTH: usize = 32;
const MAX_JSON_KEYS: usize = 200;
const MAX_JSON_ARRAY_ITEMS: usize = 200;

/// Recursively caps JSON nesting depth, container cardinalities, and string lengths in place.
pub(crate) fn cap_json_value(value: &mut Value) {
    cap_json_value_inner(value, 0);
}

fn cap_json_value_inner(value: &mut Value, depth: usize) {
    match value {
        Value::String(s) => {
            *s = cap_string(std::mem::take(s));
        }
        Value::Array(items) => {
            if depth >= MAX_JSON_DEPTH {
                *value = Value::String(MAX_DEPTH_MARKER.to_owned());
                return;
            }
            let total = items.len();
            if total > MAX_JSON_ARRAY_ITEMS {
                items.truncate(MAX_JSON_ARRAY_ITEMS);
                for item in items.iter_mut() {
                    cap_json_value_inner(item, depth + 1);
                }
                items.push(Value::String(format!(
                    "... ({} more items)",
                    total - MAX_JSON_ARRAY_ITEMS
                )));
            } else {
                for item in items.iter_mut() {
                    cap_json_value_inner(item, depth + 1);
                }
            }
        }
        Value::Object(map) => {
            if depth >= MAX_JSON_DEPTH {
                *value = Value::String(MAX_DEPTH_MARKER.to_owned());
                return;
            }
            let total = map.len();
            let taken = std::mem::take(map);
            let mut out = Map::with_capacity(total.min(MAX_JSON_KEYS + 1));
            for (k, mut v) in taken.into_iter().take(MAX_JSON_KEYS) {
                cap_json_value_inner(&mut v, depth + 1);
                out.insert(cap_string(k), v);
            }
            if total > MAX_JSON_KEYS {
                out.insert(
                    format!("(... {} more keys)", total - MAX_JSON_KEYS),
                    Value::String(TRUNCATED_MARKER.to_owned()),
                );
            }
            *map = out;
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Recursively redacts sensitive keys/values and caps depth, cardinality, and string lengths
/// inside a [`serde_json::Value`].
pub(crate) fn redact_json_value(value: Value) -> Value {
    redact_json_value_inner(value, 0, None)
}

fn redact_json_string(s: String, parent_key: Option<&str>) -> Value {
    let url_redacted =
        if parent_key.is_some_and(is_url_like_key) || starts_with_credential_uri_scheme(&s) {
            redact_url(&s)
        } else {
            s
        };
    let scrubbed = scrub_secret_text(&url_redacted);
    Value::String(cap_string(scrubbed))
}

fn redact_json_value_inner(value: Value, depth: usize, parent_key: Option<&str>) -> Value {
    match value {
        Value::String(s) => redact_json_string(s, parent_key),
        Value::Array(items) => {
            if depth >= MAX_JSON_DEPTH {
                return Value::String(MAX_DEPTH_MARKER.to_owned());
            }
            let total = items.len();
            let mut out: Vec<Value> = items
                .into_iter()
                .take(MAX_JSON_ARRAY_ITEMS)
                .map(|item| redact_json_value_inner(item, depth + 1, None))
                .collect();
            if total > MAX_JSON_ARRAY_ITEMS {
                out.push(Value::String(format!(
                    "... ({} more items)",
                    total - MAX_JSON_ARRAY_ITEMS
                )));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            if depth >= MAX_JSON_DEPTH {
                return Value::String(MAX_DEPTH_MARKER.to_owned());
            }
            let total = map.len();
            let mut out = Map::with_capacity(total.min(MAX_JSON_KEYS + 1));
            for (k, v) in map.into_iter().take(MAX_JSON_KEYS) {
                let redacted = if should_redact_json_entry(&k, &v) {
                    Value::String(REDACTED.to_owned())
                } else {
                    redact_json_value_inner(v, depth + 1, Some(&k))
                };
                out.insert(cap_string(k), redacted);
            }
            if total > MAX_JSON_KEYS {
                out.insert(
                    format!("(... {} more keys)", total - MAX_JSON_KEYS),
                    Value::String(TRUNCATED_MARKER.to_owned()),
                );
            }
            Value::Object(out)
        }
        primitive => primitive,
    }
}

/// Redacts sensitive keys/values and caps sizes inside a JSON object map, returning a sorted
/// [`BTreeMap`].
pub(crate) fn redact_json_map(map: Map<String, Value>) -> BTreeMap<String, Value> {
    let total = map.len();
    let mut out: BTreeMap<String, Value> = map
        .into_iter()
        .take(MAX_JSON_KEYS)
        .map(|(k, v)| {
            let redacted = if should_redact_json_entry(&k, &v) {
                Value::String(REDACTED.to_owned())
            } else {
                redact_json_value_inner(v, 1, Some(&k))
            };
            (cap_string(k), redacted)
        })
        .collect();
    if total > MAX_JSON_KEYS {
        out.insert(
            format!("(... {} more keys)", total - MAX_JSON_KEYS),
            Value::String(TRUNCATED_MARKER.to_owned()),
        );
    }
    out
}

/// Reads all active `laravel::context` values, redacting sensitive entries and capping sizes.
fn extract_redacted_context() -> BTreeMap<String, Value> {
    if laravel::context::Context::current().is_none() {
        return BTreeMap::new();
    }
    let map: Map<String, Value> = laravel::context::all().into_iter().collect();
    redact_json_map(map)
}

/// Reads all active `laravel::context` values, redacting sensitive entries, capping sizes,
/// and formatting each value as a display string.
pub(crate) fn extract_redacted_context_strings() -> BTreeMap<String, String> {
    extract_redacted_context()
        .into_iter()
        .map(|(k, v)| {
            let formatted = match v {
                Value::String(s) => s,
                other => cap_string(other.to_string()),
            };
            (k, formatted)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn redacts_json_recursively_and_enforces_object_only_container_exemptions() {
        let input = json!({
            "_token": "csrf-secret",
            "api_key": "live-key",
            "password": "hunter2",
            "author": "Dennis",
            "code_language": "rust",
            "status_code": 200,
            "sort_key": "created_at",
            "intended": "/checkout?token=abc&step=2",
            "note": "Call https://user:pw@api.test/v1?api_key=k1 with Bearer eyJ123",
            "auth": {
                "user": {
                    "name": "Dennis",
                    "email": "dennis@example.com",
                    "password": "hashed-password",
                    "remember_token": "rem-123",
                    "two_factor_secret": "totp-secret",
                    "two_factor_recovery_codes": ["a", "b"]
                }
            },
            "_auth": {
                "web": {
                    "id": 42,
                    "fingerprint": "fp-secret"
                }
            },
            "_flash": {
                "status": "Profile updated"
            },
            "items": [
                { "label": "ok", "cvv": "123", "ssn": "000-00-0000", "cardNumber": "4111" }
            ]
        });

        let redacted = redact_json_value(input);
        assert_eq!(redacted["_token"], REDACTED);
        assert_eq!(redacted["api_key"], REDACTED);
        assert_eq!(redacted["password"], REDACTED);
        assert_eq!(redacted["author"], "Dennis");
        assert_eq!(redacted["code_language"], "rust");
        assert_eq!(redacted["status_code"], 200);
        assert_eq!(redacted["sort_key"], "created_at");
        assert_eq!(redacted["intended"], "/checkout?token=[redacted]&step=2");
        assert_eq!(
            redacted["note"],
            "Call https://[redacted]@api.test/v1?api_key=[redacted] with Bearer [redacted]"
        );
        assert_eq!(redacted["auth"]["user"]["name"], "Dennis");
        assert_eq!(redacted["auth"]["user"]["email"], "dennis@example.com");
        assert_eq!(redacted["auth"]["user"]["password"], REDACTED);
        assert_eq!(redacted["auth"]["user"]["remember_token"], REDACTED);
        assert_eq!(redacted["auth"]["user"]["two_factor_secret"], REDACTED);
        assert_eq!(
            redacted["auth"]["user"]["two_factor_recovery_codes"],
            REDACTED
        );
        assert_eq!(redacted["_auth"]["web"]["id"], 42);
        assert_eq!(redacted["_auth"]["web"]["fingerprint"], REDACTED);
        assert_eq!(redacted["_flash"]["status"], "Profile updated");
        assert_eq!(redacted["items"][0]["label"], "ok");
        assert_eq!(redacted["items"][0]["cvv"], REDACTED);
        assert_eq!(redacted["items"][0]["ssn"], REDACTED);
        assert_eq!(redacted["items"][0]["cardNumber"], REDACTED);

        // Non-object `auth` / `session` / `_auth` values MUST be redacted!
        let flat = redact_json_value(json!({
            "auth": "Bearer sk_live_123",
            "session": "raw-session-token",
            "_auth": ["raw"],
            "errors": ["Email is required"]
        }));
        assert_eq!(flat["auth"], REDACTED);
        assert_eq!(flat["session"], REDACTED);
        assert_eq!(flat["_auth"], REDACTED);
        assert_eq!(flat["errors"], json!(["Email is required"]));
    }

    #[test]
    fn redacts_json_map_into_sorted_btreemap() {
        let mut map = Map::new();
        map.insert("z_field".to_owned(), json!("visible"));
        map.insert("a_secret".to_owned(), json!("hidden"));
        map.insert("_flash".to_owned(), json!({ "status": "ok" }));
        map.insert("session".to_owned(), json!("raw-cookie-value"));

        let redacted = redact_json_map(map);
        let keys: Vec<_> = redacted.keys().cloned().collect();
        assert_eq!(keys, vec!["_flash", "a_secret", "session", "z_field"]);
        assert_eq!(redacted["a_secret"], REDACTED);
        assert_eq!(redacted["session"], REDACTED);
        assert_eq!(redacted["z_field"], "visible");
        assert_eq!(redacted["_flash"]["status"], "ok");
    }

    #[test]
    fn caps_deeply_nested_and_high_cardinality_json_in_both_redact_and_cap() {
        let mut nested = json!({ "leaf": "ok" });
        for _ in 0..40 {
            nested = json!({ "child": nested });
        }

        let redacted = redact_json_value(nested.clone());
        let mut cursor = &redacted;
        for _ in 0..MAX_JSON_DEPTH {
            cursor = &cursor["child"];
        }
        assert_eq!(cursor.as_str(), Some(MAX_DEPTH_MARKER));

        let mut capped_nested = nested;
        cap_json_value(&mut capped_nested);
        let mut cap_cursor = &capped_nested;
        for _ in 0..MAX_JSON_DEPTH {
            cap_cursor = &cap_cursor["child"];
        }
        assert_eq!(cap_cursor.as_str(), Some(MAX_DEPTH_MARKER));

        // High-cardinality array
        let big_arr: Value = Value::Array((0..250).map(|i| json!(i)).collect());
        let redacted_arr = redact_json_value(big_arr.clone());
        let arr_items = redacted_arr.as_array().unwrap();
        assert_eq!(arr_items.len(), MAX_JSON_ARRAY_ITEMS + 1);
        assert_eq!(arr_items.last().unwrap(), "... (50 more items)");

        let mut capped_arr = big_arr;
        cap_json_value(&mut capped_arr);
        assert_eq!(
            capped_arr.as_array().unwrap().len(),
            MAX_JSON_ARRAY_ITEMS + 1
        );
        assert_eq!(
            capped_arr.as_array().unwrap().last().unwrap(),
            "... (50 more items)"
        );

        // High-cardinality object
        let mut big_obj = Map::new();
        for i in 0..250 {
            big_obj.insert(format!("k{i:03}"), json!(i));
        }
        let redacted_obj = redact_json_value(Value::Object(big_obj.clone()));
        let obj_map = redacted_obj.as_object().unwrap();
        assert_eq!(obj_map.len(), MAX_JSON_KEYS + 1);
        assert_eq!(obj_map["(... 50 more keys)"], TRUNCATED_MARKER);

        let mut capped_obj = Value::Object(big_obj);
        cap_json_value(&mut capped_obj);
        let capped_map = capped_obj.as_object().unwrap();
        assert_eq!(capped_map.len(), MAX_JSON_KEYS + 1);
        assert_eq!(capped_map["(... 50 more keys)"], TRUNCATED_MARKER);

        let long = "x".repeat(20_000);
        let capped = redact_json_value(Value::String(long));
        let capped_str = capped.as_str().unwrap();
        assert!(capped_str.ends_with("… [truncated]"));
        assert!(capped_str.len() < 17_000);
    }
}
