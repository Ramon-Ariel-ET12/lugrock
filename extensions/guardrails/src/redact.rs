//! Secret redaction for tool output.
//!
//! Static analysis runs before a command; this runs after it, on the text the
//! model is about to read. It is the answer to "the command printed a secret
//! nobody predicted": a high-confidence pattern is replaced and the model is
//! told that something was removed, instead of the secret entering the
//! transcript, the provider request and the logs.
//!
//! It is a filter, not a proof. A secret with no recognisable shape, split
//! across lines, or encoded will pass. The documentation says so, and the
//! sensitive-file floor is the primary control.

use harness_api::{AfterToolCallContext, AfterToolCallHook, AfterToolCallResult, Content};
use tokio_util::sync::CancellationToken;

/// Shapes redacted from output: the prefix and the run of token characters that
/// follows it.
const TOKEN_PREFIXES: &[&str] = &[
    "AKIA", "ASIA", "ghp_", "gho_", "ghs_", "ghu_", "ghr_", "glpat-", "xoxb-", "xoxp-", "xoxa-",
    "sk-ant-", "sk_live_", "rk_live_", "sk-", "AIza", "npm_", "pypi-",
];

/// Marker that starts a private-key block.
const KEY_BEGIN: &str = "-----BEGIN ";
/// Marker that ends one.
const KEY_END: &str = "-----END ";

/// Field names whose values are secret in a `key=value` or `"key": "value"` line.
const SECRET_FIELDS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "client_secret",
    "api_key",
    "apikey",
    "api-key",
    "access_key",
    "private_key",
    "auth_token",
    "token",
    "bearer",
];

/// Redacts what it recognises and reports how many values it replaced.
#[must_use]
pub fn redact(text: &str) -> (String, usize) {
    let (text, keys) = redact_key_blocks(text);
    let (text, tokens) = redact_tokens(&text);
    let (text, fields) = redact_assignments(&text);
    (text, keys + tokens + fields)
}

/// Replaces every private-key block, from its BEGIN header to the following END.
fn redact_key_blocks(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut count = 0;
    while let Some(start) = rest.find(KEY_BEGIN) {
        let after_begin = &rest[start + KEY_BEGIN.len()..];
        let Some(header_end) = after_begin.find('\n') else {
            break;
        };
        if !after_begin[..header_end].trim_end().ends_with("-----") {
            // Not a block header: keep the text and continue past it.
            out.push_str(&rest[..start + KEY_BEGIN.len()]);
            rest = after_begin;
            continue;
        }
        let Some(end_offset) = after_begin.find(KEY_END) else {
            // Unterminated: redact to the end rather than leak the body.
            out.push_str(&rest[..start]);
            out.push_str("[redacted: private key block]");
            return (out, count + 1);
        };
        out.push_str(&rest[..start]);
        out.push_str("[redacted: private key block]");
        let after_end = &after_begin[end_offset + KEY_END.len()..];
        rest = after_end
            .find('\n')
            .map_or("", |line| &after_end[line + 1..]);
        count += 1;
    }
    out.push_str(rest);
    (out, count)
}

fn is_token_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '~' | '+')
}

/// Replaces `PREFIX<token>` runs of at least eight characters.
fn redact_tokens(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut count = 0;
    'outer: while let Some(character) = rest.chars().next() {
        for prefix in TOKEN_PREFIXES {
            if let Some(stripped) = rest.strip_prefix(prefix) {
                let length = stripped
                    .char_indices()
                    .take_while(|(_, character)| is_token_char(*character))
                    .map(|(index, character)| index + character.len_utf8())
                    .last()
                    .unwrap_or(0);
                if length >= 8 {
                    out.push_str("[redacted: token]");
                    rest = &rest[prefix.len() + length..];
                    count += 1;
                    continue 'outer;
                }
            }
        }
        out.push(character);
        rest = &rest[character.len_utf8()..];
    }
    (out, count)
}

/// Masks the value of `password=…`, `"api_key": "…"` and similar assignments.
///
/// The key is kept so the model can still reason about the configuration; only
/// the value disappears.
fn redact_assignments(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    for line in text.split_inclusive('\n') {
        let mut rest = line;
        while let Some(position) = rest.find(['=', ':']) {
            let (before, after) = rest.split_at(position);
            let separator = after.chars().next().unwrap_or('=');
            let after = &after[separator.len_utf8()..];
            let name = identifier_before(before);
            out.push_str(before);
            out.push(separator);
            if is_secret_name(&name) {
                let trimmed = after.trim_start();
                let leading = &after[..after.len() - trimmed.len()];
                out.push_str(leading);
                let (value, tail) = split_value(trimmed);
                if value.len() >= 6 && !value.contains('$') && !value.starts_with("[redacted") {
                    out.push_str("[redacted]");
                    count += 1;
                } else {
                    out.push_str(value);
                }
                rest = tail;
            } else {
                rest = after;
            }
        }
        out.push_str(rest);
    }
    (out, count)
}

/// The identifier ending at `before`, ignoring quotes and spaces.
fn identifier_before(before: &str) -> String {
    before
        .trim_end()
        .trim_end_matches(['"', '\''])
        .rsplit(|character: char| {
            !(character.is_alphanumeric() || character == '_' || character == '-')
        })
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn is_secret_name(name: &str) -> bool {
    SECRET_FIELDS.iter().any(|field| {
        name == *field || name.ends_with(&format!("_{field}")) || name.starts_with(field)
    })
}

/// Splits a value (quoted or bare) from the rest of the line.
fn split_value(text: &str) -> (&str, &str) {
    match text.chars().next() {
        Some(quote) if quote == '"' || quote == '\'' => {
            let body = &text[1..];
            match body.find(quote) {
                Some(end) => (&body[..end], &body[end + 1..]),
                None => (body, ""),
            }
        }
        _ => {
            let end = text.find([',', ';', '}', ' ']).unwrap_or(text.len());
            (&text[..end], &text[end..])
        }
    }
}

/// The hook the composition layer installs so redaction runs on every tool
/// result, whatever tool produced it.
pub struct RedactionHook {
    enabled: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
}

impl std::fmt::Debug for RedactionHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RedactionHook")
    }
}

impl RedactionHook {
    /// A hook whose switch is read on every result, so `/reload` can turn it off.
    #[must_use]
    pub fn new(enabled: std::sync::Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self { enabled }
    }

    /// A hook that is always on.
    #[must_use]
    pub fn always() -> Self {
        Self::new(std::sync::Arc::new(|| true))
    }
}

#[async_trait::async_trait]
impl AfterToolCallHook for RedactionHook {
    async fn after_tool_call(
        &self,
        context: &AfterToolCallContext,
        _cancel: CancellationToken,
    ) -> Option<AfterToolCallResult> {
        if !(self.enabled)() {
            return None;
        }
        let mut total = 0;
        let mut blocks = Vec::with_capacity(context.result.content.len());
        for block in &context.result.content {
            match block {
                Content::Text(text) => {
                    let (redacted, count) = redact(&text.text);
                    total += count;
                    blocks.push(Content::Text(harness_api::TextContent::new(redacted)));
                }
                other => blocks.push(other.clone()),
            }
        }
        if total == 0 {
            return None;
        }
        let notice = format!("\n[guardrails: {total} secret value(s) redacted from this output]\n");
        if let Some(Content::Text(first)) = blocks.first_mut() {
            first.text.push_str(&notice);
        } else {
            blocks.push(Content::Text(harness_api::TextContent::new(notice)));
        }
        tracing::warn!(values = total, "tool output redacted");
        Some(AfterToolCallResult {
            content: Some(blocks),
            ..AfterToolCallResult::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_block() -> String {
        format!(
            "{KEY_BEGIN}OPENSSH PRIVATE KEY-----\nAAAAB3NzaC1yc2E\nAAAAB3NzaC1yc2E\n{KEY_END}OPENSSH PRIVATE KEY-----",
        )
    }

    #[test]
    fn a_private_key_block_is_replaced_whole() {
        let text = format!("before\n{}\nafter", key_block());
        let (redacted, count) = redact(&text);
        assert_eq!(count, 1);
        assert!(redacted.contains("[redacted: private key block]"));
        assert!(!redacted.contains("AAAAB3NzaC1yc2E"));
        assert!(redacted.contains("before") && redacted.contains("after"));
    }

    #[test]
    fn token_shapes_are_replaced_but_short_words_are_not() {
        let text = "key AKIAIOSFODNN7EXAMPLE and ghx_ short";
        let (redacted, count) = redact(text);
        assert_eq!(count, 1, "{redacted}");
        assert!(redacted.contains("[redacted: token]"));
        assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(redacted.contains("short"), "a short run is not a token");
    }

    #[test]
    fn assignment_values_are_masked_and_the_key_is_kept() {
        let text = "API_KEY=sk_live_abcdefghijklmnop\nDEBUG=true\npassword: \"hunter2hunter2\"\n";
        let (redacted, count) = redact(text);
        assert!(count >= 2, "{redacted}");
        assert!(redacted.contains("API_KEY="), "the key is kept: {redacted}");
        assert!(!redacted.contains("hunter2hunter2"), "{redacted}");
        assert!(
            redacted.contains("DEBUG=true"),
            "non-secret lines survive: {redacted}"
        );
        assert!(redacted.contains("password:"), "{redacted}");
    }

    #[test]
    fn an_unterminated_key_block_is_redacted_to_the_end() {
        let text = format!("{KEY_BEGIN}OPENSSH PRIVATE KEY-----\nsecret body\n");
        let (redacted, count) = redact(&text);
        assert_eq!(count, 1);
        assert!(!redacted.contains("secret body"), "{redacted}");
    }

    #[test]
    fn ordinary_output_is_untouched() {
        let text = "running 12 tests\ntest result: ok. 12 passed\n";
        let (redacted, count) = redact(text);
        assert_eq!(count, 0);
        assert_eq!(redacted, text);
    }
}
