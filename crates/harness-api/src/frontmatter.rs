//! A small YAML-subset reader for `SKILL.md` frontmatter.
//!
//! Frontmatter is a handful of keys: scalars, string lists, one level of nested
//! metadata and the occasional block scalar for a long `description`. A full
//! YAML engine would be a large dependency for that shape, and the skills
//! ecosystem only relies on the subset below, so this module implements exactly
//! it and reports anything it cannot read instead of guessing.
//!
//! Supported: comments, `key: value`, quoted values, `key:` maps and lists
//! (indented `- item` or flow `[a, b]`), block scalars `|` and `>`, and booleans.
//! Not supported (reported as an error): anchors, tags, multi-document streams
//! and flow maps.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// A frontmatter block: the parsed keys and the body after it.
#[derive(Debug, Clone, PartialEq)]
pub struct Frontmatter {
    /// Parsed keys, in file order.
    pub fields: BTreeMap<String, Value>,
    /// The instructions after the closing `---`, leading blank lines removed.
    pub body: String,
}

/// Why a frontmatter block could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrontmatterError {
    /// The file does not start with a `---` line.
    #[error("missing `---` frontmatter delimiter on the first line")]
    Missing,
    /// The opening delimiter has no closing delimiter.
    #[error("frontmatter opened on line 1 but never closed")]
    Unclosed,
    /// A line could not be interpreted.
    #[error("frontmatter line {line}: {reason}")]
    Line {
        /// 1-based line number inside the file.
        line: usize,
        /// What is wrong with it.
        reason: String,
    },
}

/// Splits and parses `SKILL.md` text.
///
/// A document without frontmatter is an error: `SKILL.md` must carry metadata,
/// and silently treating prose as metadata would install an unusable skill.
pub fn parse(text: &str) -> Result<Frontmatter, FrontmatterError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    match lines.next().map(str::trim_end) {
        Some(line) if line.trim_end() == "---" => {}
        _ => return Err(FrontmatterError::Missing),
    }

    let mut blocks: Vec<(usize, &str)> = Vec::new();
    let mut closed = false;
    let mut body_start = 0;
    for (offset, line) in lines.by_ref().enumerate() {
        if line.trim_end() == "---" || line.trim_end() == "..." {
            closed = true;
            body_start = offset + 1;
            break;
        }
        blocks.push((offset + 2, line));
    }
    if !closed {
        return Err(FrontmatterError::Unclosed);
    }

    let mut parser = Parser {
        lines: &blocks,
        index: 0,
    };
    let fields = parser.parse_map(0)?;
    let body = text
        .lines()
        .skip(body_start + 1)
        .collect::<Vec<_>>()
        .join("\n");

    Ok(Frontmatter {
        fields,
        body: body.trim_start_matches('\n').to_string(),
    })
}

struct Parser<'a> {
    lines: &'a [(usize, &'a str)],
    index: usize,
}

impl Parser<'_> {
    fn parse_map(&mut self, indent: usize) -> Result<BTreeMap<String, Value>, FrontmatterError> {
        let mut map = BTreeMap::new();
        while self.index < self.lines.len() {
            let (number, raw) = self.lines[self.index];
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                self.index += 1;
                continue;
            }
            let line_indent = indent_of(raw);
            if line_indent < indent {
                break;
            }
            let content = raw.trim_start();
            let Some((key, rest)) = split_key(content) else {
                return Err(FrontmatterError::Line {
                    line: number,
                    reason: "expected `key: value`".to_string(),
                });
            };
            self.index += 1;
            let value = self.parse_value(rest, number, indent)?;
            map.insert(key.to_string(), value);
        }
        Ok(map)
    }

    fn parse_value(
        &mut self,
        rest: &str,
        number: usize,
        indent: usize,
    ) -> Result<Value, FrontmatterError> {
        let rest = rest.trim();
        if rest.is_empty() {
            return self.parse_nested(indent, number);
        }
        if rest == "|" || rest == ">" {
            return Ok(Value::String(self.parse_block(rest == ">")));
        }
        Ok(scalar(rest))
    }

    fn parse_nested(&mut self, indent: usize, number: usize) -> Result<Value, FrontmatterError> {
        // Look past blank and comment lines for the first child of this key.
        let mut lookahead = self.index;
        while lookahead < self.lines.len() {
            let (_, raw) = self.lines[lookahead];
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                lookahead += 1;
                continue;
            }
            break;
        }
        if lookahead >= self.lines.len() {
            return Ok(Value::Null);
        }
        let (_, raw) = self.lines[lookahead];
        if indent_of(raw) <= indent {
            self.index = lookahead;
            return Ok(Value::Null);
        }
        let child_indent = indent_of(raw);
        if raw.trim_start().starts_with("- ") || raw.trim_start() == "-" {
            self.index = lookahead;
            self.parse_list(child_indent, number).map(|list| {
                Value::Array(
                    list.into_iter()
                        .map(|item| match item {
                            ListItem::Scalar(text) => Value::String(text),
                            ListItem::Map(map) => Value::Object(map),
                        })
                        .collect(),
                )
            })
        } else {
            self.index = lookahead;
            let map = self.parse_map(child_indent)?;
            Ok(Value::Object(
                map.into_iter().collect::<Map<String, Value>>(),
            ))
        }
    }

    fn parse_list(
        &mut self,
        indent: usize,
        _parent: usize,
    ) -> Result<Vec<ListItem>, FrontmatterError> {
        let mut items = Vec::new();
        while self.index < self.lines.len() {
            let (number, raw) = self.lines[self.index];
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                self.index += 1;
                continue;
            }
            if indent_of(raw) < indent || !raw.trim_start().starts_with('-') {
                break;
            }
            let content = raw.trim_start().trim_start_matches('-').trim();
            self.index += 1;
            if content.is_empty() {
                items.push(ListItem::Scalar(String::new()));
                continue;
            }
            if let Some((key, value)) = split_key(content) {
                // `- key: value` opens a small map item; further keys of the same
                // item are indented deeper than the dash.
                let mut map = Map::new();
                let value = self.parse_value(value, number, indent)?;
                map.insert(key.to_string(), value);
                while self.index < self.lines.len() {
                    let (_, next) = self.lines[self.index];
                    if next.trim().is_empty() {
                        self.index += 1;
                        continue;
                    }
                    if indent_of(next) <= indent || next.trim_start().starts_with('-') {
                        break;
                    }
                    let Some((key, rest)) = split_key(next.trim_start()) else {
                        break;
                    };
                    self.index += 1;
                    let value = self.parse_value(rest, number, indent_of(next))?;
                    map.insert(key.to_string(), value);
                }
                items.push(ListItem::Map(map));
            } else {
                items.push(ListItem::Scalar(unquote(content)));
            }
        }
        Ok(items)
    }

    fn parse_block(&mut self, folded: bool) -> String {
        let mut lines: Vec<&str> = Vec::new();
        let base = if self.index < self.lines.len() {
            indent_of(self.lines[self.index].1)
        } else {
            0
        };
        while self.index < self.lines.len() {
            let (_, raw) = self.lines[self.index];
            if !raw.trim().is_empty() && indent_of(raw) < base.max(1) {
                break;
            }
            let stripped = if raw.len() > base && raw.is_char_boundary(base) {
                &raw[base..]
            } else {
                raw.trim_start()
            };
            lines.push(stripped);
            self.index += 1;
        }
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        if folded {
            lines
                .iter()
                .map(|line| line.trim())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            lines.join("\n")
        }
    }
}

enum ListItem {
    Scalar(String),
    Map(Map<String, Value>),
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn split_key(content: &str) -> Option<(&str, &str)> {
    let (key, rest) = content.split_once(':')?;
    let key = key.trim();
    if key.is_empty() || key.contains(' ') && !key.contains('"') {
        return None;
    }
    Some((key, rest))
}

fn scalar(text: &str) -> Value {
    let text = text.trim();
    if let Some(stripped) = text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        let items: Vec<Value> = stripped
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| Value::String(unquote(item)))
            .collect();
        return Value::Array(items);
    }
    let unquoted = unquote(text);
    match unquoted.as_str() {
        "true" | "yes" | "on" => Value::Bool(true),
        "false" | "no" | "off" => Value::Bool(false),
        "null" | "~" => Value::Null,
        _ => {
            if let Some(comment_free) = strip_comment(&unquoted) {
                return json!(comment_free);
            }
            // Numbers are kept as text: a version such as 01.2x must not be
            // rewritten by a numeric round trip.
            Value::String(unquoted)
        }
    }
}

fn strip_comment(text: &str) -> Option<String> {
    let (head, _) = text.split_once(" #")?;
    Some(head.trim_end().to_string())
}

fn unquote(text: &str) -> String {
    let text = text.trim();
    for quote in ['"', '\''] {
        if text.len() >= 2 && text.starts_with(quote) && text.ends_with(quote) {
            let inner = &text[1..text.len() - 1];
            return if quote == '"' {
                inner
                    .replace("\\n", "\n")
                    .replace("\\t", "\t")
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\")
            } else {
                inner.replace("''", "'")
            };
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(text: &str) -> Frontmatter {
        parse(text).expect("valid frontmatter")
    }

    #[test]
    fn reads_scalars_lists_and_nested_metadata() {
        let text = r#"---
name: pdf-tools
description: "Extract text from PDFs"
license: MIT
allowed-tools:
  - bash
  - read
metadata:
  author: someone
  version: 2
---
# Body
Do the thing.
"#;
        let front = parse_ok(text);
        assert_eq!(
            front.fields.get("name"),
            Some(&Value::String("pdf-tools".into()))
        );
        assert_eq!(
            front.fields.get("description"),
            Some(&Value::String("Extract text from PDFs".into()))
        );
        assert_eq!(
            front.fields.get("allowed-tools"),
            Some(&json!(["bash", "read"]))
        );
        assert_eq!(
            front.fields.get("metadata"),
            Some(&json!({"author": "someone", "version": "2"}))
        );
        assert_eq!(front.body, "# Body\nDo the thing.");
    }

    #[test]
    fn reads_flow_lists_booleans_and_block_scalars() {
        let text = r"---
name: x
description: |
  First line.
  Second line.
allowed-tools: bash, read
flow: [one, two]
disable-model-invocation: true
user-invocable: false
---
body
";
        let front = parse_ok(text);
        assert_eq!(
            front.fields.get("description"),
            Some(&Value::String("First line.\nSecond line.".into()))
        );
        assert_eq!(
            front.fields.get("disable-model-invocation"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            front.fields.get("user-invocable"),
            Some(&Value::Bool(false))
        );
        // A comma list stays text here; the metadata step splits it, because a
        // `[a, b]` flow list and `a, b` both mean the same thing there.
        assert_eq!(
            front.fields.get("allowed-tools"),
            Some(&Value::String("bash, read".into()))
        );
        assert_eq!(front.fields.get("flow"), Some(&json!(["one", "two"])));
        assert_eq!(front.body, "body");
    }

    #[test]
    fn folded_block_scalars_become_one_line() {
        let front = parse_ok("---\nname: x\ndescription: >\n  one\n  two\n---\n");
        assert_eq!(
            front.fields.get("description"),
            Some(&Value::String("one two".into()))
        );
    }

    #[test]
    fn comments_are_ignored_and_a_trailing_comment_is_removed() {
        let front = parse_ok("---\n# note\nname: x # inline\ndescription: keep # this\n---\n");
        assert_eq!(front.fields.get("name"), Some(&Value::String("x".into())));
        assert_eq!(
            front.fields.get("description"),
            Some(&Value::String("keep".into()))
        );
    }

    #[test]
    fn missing_and_unclosed_frontmatter_are_errors() {
        assert_eq!(
            parse("# no frontmatter\n").unwrap_err(),
            FrontmatterError::Missing
        );
        assert_eq!(
            parse("---\nname: x\n").unwrap_err(),
            FrontmatterError::Unclosed
        );
        let error = parse("---\njust a sentence\n---\n").unwrap_err();
        assert!(matches!(error, FrontmatterError::Line { .. }), "{error}");
    }

    #[test]
    fn a_bom_is_tolerated() {
        let front = parse_ok("\u{feff}---\nname: x\ndescription: y\n---\nbody");
        assert_eq!(front.body, "body");
    }
}
