use std::collections::BTreeMap;
use std::str::FromStr;

use kinora::hash::Hash;

use crate::types::{Diagnostic, EventHash, KeyType, LinkItem, ScalarType, TypedValue};

/// Reserved edge types that cannot be used as explicit `type:` prefixes in `links`.
pub const RESERVED_LINK_TYPES: &[&str] = &["ref", "entry", "parent", "supersedes"];

/// Return the effective `KeyType` for `key`. Reserved bare keys are fixed in
/// code and cannot be overridden by caller declarations.
pub fn effective_key_type(key: &str, declared: &BTreeMap<String, KeyType>) -> KeyType {
    match key {
        "tags" => KeyType::List(ScalarType::String),
        "links" => KeyType::Links,
        "supersedes" => KeyType::List(ScalarType::Ref),
        "draft" | "inline" => KeyType::Scalar(ScalarType::Bool),
        "name" | "title" | "description" | "entry_notes" => KeyType::Scalar(ScalarType::String),
        _ => declared
            .get(key)
            .copied()
            .unwrap_or(KeyType::Scalar(ScalarType::String)),
    }
}

/// Check if `s` is a canonical 64-char lowercase hex kino id / hash.
pub fn is_hex_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Parse a styx sequence `(item1 item2 "quoted item")` into raw item strings.
/// Returns `Ok(items)` if `raw` is a valid parenthesized styx sequence.
pub fn parse_styx_sequence(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return Err("expected styx sequence `(...)`".to_owned());
    };
    let mut items = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() || ch == ',' {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut buf = String::new();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '"' {
                    closed = true;
                    break;
                }
                if c == '\\' {
                    match chars.next() {
                        Some('"') => buf.push('"'),
                        Some('\\') => buf.push('\\'),
                        Some('n') => buf.push('\n'),
                        Some('r') => buf.push('\r'),
                        Some('t') => buf.push('\t'),
                        Some(other) => {
                            buf.push('\\');
                            buf.push(other);
                        }
                        None => return Err("unterminated escape in quoted string".to_owned()),
                    }
                } else {
                    buf.push(c);
                }
            }
            if !closed {
                return Err("unterminated quoted string in styx sequence".to_owned());
            }
            items.push(buf);
        } else {
            let mut buf = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == ',' || c == '(' || c == ')' || c == '"' {
                    break;
                }
                buf.push(c);
                chars.next();
            }
            if buf.is_empty() {
                return Err(format!("unexpected character `{ch}` in styx sequence"));
            }
            items.push(buf);
        }
    }
    Ok(items)
}

/// Parse a single scalar value into `TypedValue`.
pub fn parse_scalar(ty: ScalarType, raw: &str) -> Result<TypedValue, String> {
    match ty {
        ScalarType::String => Ok(TypedValue::String(raw.to_owned())),
        ScalarType::Int => raw
            .trim()
            .parse::<i64>()
            .map(TypedValue::Int)
            .map_err(|e| format!("invalid int: {e}")),
        ScalarType::Bool => match raw.trim() {
            "true" => Ok(TypedValue::Bool(true)),
            "false" => Ok(TypedValue::Bool(false)),
            other => Err(format!("invalid bool `{other}` (expected `true` or `false`)")),
        },
        ScalarType::Time => {
            let trimmed = raw.trim();
            trimmed
                .parse::<jiff::Timestamp>()
                .map_err(|e| format!("invalid RFC 3339 timestamp: {e}"))?;
            Ok(TypedValue::Time(trimmed.to_owned()))
        }
        ScalarType::Ref => {
            let trimmed = raw.trim();
            if is_hex_hash(trimmed) {
                Ok(TypedValue::Ref(trimmed.to_owned()))
            } else {
                Err(format!(
                    "invalid ref `{trimmed}` (expected 64-char lowercase hex id)"
                ))
            }
        }
    }
}

/// Parse a raw metadata value according to its `KeyType`, recording any
/// non-fatal diagnostics (legacy CSV, parse fallback, reserved link types).
pub fn parse_metadata_value(
    event_hash: &EventHash,
    key: &str,
    raw: &str,
    ty: KeyType,
    diagnostics: &mut Vec<Diagnostic>,
) -> TypedValue {
    match ty {
        KeyType::Scalar(st) => match parse_scalar(st, raw) {
            Ok(v) => v,
            Err(reason) => {
                diagnostics.push(Diagnostic::ParseFallback {
                    event_hash: event_hash.clone(),
                    key: key.to_owned(),
                    raw: raw.to_owned(),
                    reason,
                });
                TypedValue::ParseFallback(raw.to_owned())
            }
        },
        KeyType::List(elem_ty) => parse_list_value(event_hash, key, raw, elem_ty, diagnostics),
        KeyType::Links => parse_links_value(event_hash, key, raw, diagnostics),
    }
}

fn parse_list_value(
    event_hash: &EventHash,
    key: &str,
    raw: &str,
    elem_ty: ScalarType,
    diagnostics: &mut Vec<Diagnostic>,
) -> TypedValue {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return TypedValue::List(Vec::new());
    }
    let raw_items = if trimmed.starts_with('(') {
        match parse_styx_sequence(trimmed) {
            Ok(items) => items,
            Err(reason) => {
                diagnostics.push(Diagnostic::ParseFallback {
                    event_hash: event_hash.clone(),
                    key: key.to_owned(),
                    raw: raw.to_owned(),
                    reason,
                });
                return TypedValue::ParseFallback(raw.to_owned());
            }
        }
    } else {
        // Legacy CSV fallback: report diagnostic and parse comma-separated items.
        diagnostics.push(Diagnostic::LegacyCsvList {
            event_hash: event_hash.clone(),
            key: key.to_owned(),
            raw: raw.to_owned(),
        });
        trimmed
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };

    let mut parsed = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        match parse_scalar(elem_ty, &item) {
            Ok(v) => parsed.push(v),
            Err(reason) => {
                diagnostics.push(Diagnostic::ParseFallback {
                    event_hash: event_hash.clone(),
                    key: key.to_owned(),
                    raw: raw.to_owned(),
                    reason,
                });
                return TypedValue::ParseFallback(raw.to_owned());
            }
        }
    }
    TypedValue::List(parsed)
}

fn parse_links_value(
    event_hash: &EventHash,
    key: &str,
    raw: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> TypedValue {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return TypedValue::Links(Vec::new());
    }
    let raw_items = if trimmed.starts_with('(') {
        match parse_styx_sequence(trimmed) {
            Ok(items) => items,
            Err(reason) => {
                diagnostics.push(Diagnostic::ParseFallback {
                    event_hash: event_hash.clone(),
                    key: key.to_owned(),
                    raw: raw.to_owned(),
                    reason,
                });
                return TypedValue::ParseFallback(raw.to_owned());
            }
        }
    } else {
        diagnostics.push(Diagnostic::LegacyCsvList {
            event_hash: event_hash.clone(),
            key: key.to_owned(),
            raw: raw.to_owned(),
        });
        trimmed
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };

    let mut links = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        if let Some((ty, id)) = item.split_once(':') {
            if RESERVED_LINK_TYPES.contains(&ty) {
                diagnostics.push(Diagnostic::ReservedLinkType {
                    event_hash: event_hash.clone(),
                    edge_type: ty.to_owned(),
                    raw: item,
                });
                continue;
            }
            if ty.is_empty() || !is_hex_hash(id) {
                diagnostics.push(Diagnostic::InvalidLinkTarget {
                    event_hash: event_hash.clone(),
                    raw: item,
                });
                continue;
            }
            links.push(LinkItem {
                edge_type: ty.to_owned(),
                target: id.to_owned(),
            });
        } else if is_hex_hash(&item) {
            links.push(LinkItem {
                edge_type: "ref".to_owned(),
                target: item,
            });
        } else {
            diagnostics.push(Diagnostic::InvalidLinkTarget {
                event_hash: event_hash.clone(),
                raw: item,
            });
        }
    }
    TypedValue::Links(links)
}

/// Extract all `kino://<64hex>` target ids from markdown text.
pub fn extract_kino_urls(body: &str) -> Vec<String> {
    const PREFIX: &str = "kino://";
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(idx) = rest.find(PREFIX) {
        let after = &rest[idx + PREFIX.len()..];
        if after.len() >= 64 && after.is_char_boundary(64) {
            let candidate = &after[..64];
            if Hash::from_str(candidate).is_ok() {
                out.push(candidate.to_owned());
                rest = &after[64..];
                continue;
            }
        }
        rest = after;
    }
    out
}
