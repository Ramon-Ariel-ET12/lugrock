//! Null-tolerant field readers for hand-parsed JSON payloads.
//!
//! Protocol decoders read a few fields out of a payload whose full schema they do
//! not model (an event body, a streaming delta, a catalog entry's extras). These
//! helpers treat a missing key and an explicit `null` identically, which is what
//! the wire formats actually do.

use serde_json::Value;

/// Reads a string field, treating JSON null as absent.
#[must_use]
pub fn field_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Reads a boolean field.
#[must_use]
pub fn field_bool(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

/// Reads a `u64` field.
#[must_use]
pub fn field_u64(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// Reads an object field.
#[must_use]
pub fn field_object<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|value| value.is_object())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn field_helpers_treat_null_as_absent() {
        let value = json!({"a": "x", "b": true, "c": 7, "d": null, "e": {"f": 1}});
        assert_eq!(field_str(&value, "a"), Some("x"));
        assert_eq!(field_str(&value, "d"), None);
        assert_eq!(field_str(&value, "missing"), None);
        assert_eq!(field_bool(&value, "b"), Some(true));
        assert_eq!(field_u64(&value, "c"), Some(7));
        assert!(field_object(&value, "a").is_none());
        assert!(field_object(&value, "e").is_some());
    }
}
