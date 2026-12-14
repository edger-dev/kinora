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

/// Check whether an RFC 3339 timestamp string uses a UTC designator (`Z`/`z` or `+00:00`/`-00:00`).
fn is_utc_rfc3339(s: &str) -> bool {
    s.ends_with('Z')
        || s.ends_with('z')
        || s.ends_with("+00:00")
        || s.ends_with("-00:00")
}

/// Parse a styx sequence `(item1 item2 "quoted item")` into raw item strings.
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
/// For `ScalarType::Time`, non-UTC RFC 3339 offsets are accepted and flagged via
/// `non_utc = true` so callers can emit `Diagnostic::NonUtcTime`.
pub fn parse_scalar(ty: ScalarType, raw: &str) -> Result<(TypedValue, bool), String> {
    match ty {
        ScalarType::String => Ok((TypedValue::String(raw.to_owned()), false)),
        ScalarType::Int => raw
            .trim()
            .parse::<i64>()
            .map(|n| (TypedValue::Int(n), false))
            .map_err(|e| format!("invalid int: {e}")),
        ScalarType::Bool => match raw.trim() {
            "true" => Ok((TypedValue::Bool(true), false)),
            "false" => Ok((TypedValue::Bool(false), false)),
            other => Err(format!("invalid bool `{other}` (expected `true` or `false`)")),
        },
        ScalarType::Time => {
            let trimmed = raw.trim();
            let ts = trimmed
                .parse::<jiff::Timestamp>()
                .map_err(|e| format!("invalid RFC 3339 timestamp: {e}"))?;
            let non_utc = !is_utc_rfc3339(trimmed);
            Ok((
                TypedValue::Time {
                    raw: trimmed.to_owned(),
                    nanos: ts.as_nanosecond(),
                    canonical: ts.to_string(),
                },
                non_utc,
            ))
        }
        ScalarType::Ref => {
            let trimmed = raw.trim();
            if is_hex_hash(trimmed) {
                Ok((TypedValue::Ref(trimmed.to_owned()), false))
            } else {
                Err(format!(
                    "invalid ref `{trimmed}` (expected 64-char lowercase hex id)"
                ))
            }
        }
    }
}

/// Parse a raw metadata value according to its `KeyType`, recording any
/// non-fatal diagnostics (legacy CSV, parse fallback, non-UTC time, reserved link types).
///
/// Returns `None` when a `Ref`-typed key carries an empty string (treated as absent
/// without emitting a `ParseFallback` diagnostic, e.g. `kudo::claim=""` in traces).
pub fn parse_metadata_value(
    event_hash: &EventHash,
    key: &str,
    raw: &str,
    ty: KeyType,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TypedValue> {
    match ty {
        KeyType::Scalar(ScalarType::Ref) if raw.trim().is_empty() => None,
        KeyType::Scalar(st) => match parse_scalar(st, raw) {
            Ok((v, non_utc)) => {
                if non_utc {
                    diagnostics.push(Diagnostic::NonUtcTime {
                        event_hash: event_hash.clone(),
                        key: key.to_owned(),
                        raw: raw.to_owned(),
                    });
                }
                Some(v)
            }
            Err(reason) => {
                diagnostics.push(Diagnostic::ParseFallback {
                    event_hash: event_hash.clone(),
                    key: key.to_owned(),
                    raw: raw.to_owned(),
                    reason,
                });
                Some(TypedValue::ParseFallback(raw.to_owned()))
            }
        },
        KeyType::List(elem_ty) => Some(parse_list_value(event_hash, key, raw, elem_ty, diagnostics)),
        KeyType::Links => Some(parse_links_value(event_hash, key, raw, diagnostics)),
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
    } else if trimmed.contains(',') {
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
    } else {
        vec![trimmed.to_owned()]
    };

    let mut parsed = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        match parse_scalar(elem_ty, &item) {
            Ok((v, non_utc)) => {
                if non_utc {
                    diagnostics.push(Diagnostic::NonUtcTime {
                        event_hash: event_hash.clone(),
                        key: key.to_owned(),
                        raw: item,
                    });
                }
                parsed.push(v);
            }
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
    } else if trimmed.contains(',') {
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
    } else {
        vec![trimmed.to_owned()]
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
