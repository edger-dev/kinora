use std::collections::BTreeMap;

use facet::Facet;

/// Reserved bare kind for schema kinos (RFC-0007 Phase 3).
pub const SCHEMA_KIND: &str = "schema";

/// Auto-provisioned root that holds schema kinos (policy `never`).
pub const SCHEMAS_ROOT: &str = "schemas";

/// Valid type names accepted in a schema kino's `keys { ... }` block.
pub const VALID_TYPE_NAMES: &[&str] = &[
    "string",
    "time",
    "int",
    "bool",
    "ref",
    "links",
    "list<string>",
    "list<time>",
    "list<int>",
    "list<bool>",
    "list<ref>",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchemaError {
    #[error("schema content is not valid UTF-8: {0}")]
    InvalidUtf8(String),
    #[error("failed to parse schema styx: {0}")]
    Parse(String),
    #[error("failed to serialize schema styx: {0}")]
    Serialize(String),
    #[error("invalid schema namespace `{0}`: must be non-empty without `::` or whitespace")]
    InvalidNamespace(String),
    #[error("invalid schema key `{0}`: must be a local key name without `::` or whitespace")]
    InvalidKey(String),
    #[error("unknown schema key type `{ty}` for key `{key}`")]
    UnknownType { key: String, ty: String },
}

#[derive(Facet, Debug, Clone)]
struct RawSchemaDoc {
    namespace: String,
    #[facet(default)]
    keys: BTreeMap<String, String>,
}

/// Parsed schema kino document declaring key types for one extension namespace.
///
/// Format:
/// ```styx
/// namespace kudo
/// keys {
///   kind        string
///   context     ref
///   after       list<ref>
///   due         time
///   attempt     int
///   check       bool
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDoc {
    pub namespace: String,
    pub keys: BTreeMap<String, String>,
}

impl SchemaDoc {
    /// Parse a schema kino's raw styx bytes and validate its namespace, local
    /// key names, and type names.
    ///
    /// Accepts both canonical quoted styx strings (`"list<ref>"`, produced by
    /// [`Self::to_styx`]) and unquoted `list<...>` tokens as written in RFC-0007.
    pub fn parse(bytes: &[u8]) -> Result<Self, SchemaError> {
        let text =
            std::str::from_utf8(bytes).map_err(|e| SchemaError::InvalidUtf8(e.to_string()))?;
        let raw: RawSchemaDoc = match facet_styx::from_str(text) {
            Ok(doc) => doc,
            Err(first_err) => {
                let normalized = quote_bare_list_types(text);
                if normalized == text {
                    return Err(SchemaError::Parse(first_err.to_string()));
                }
                facet_styx::from_str(&normalized).map_err(|e| SchemaError::Parse(e.to_string()))?
            }
        };
        let doc = Self {
            namespace: raw.namespace,
            keys: raw.keys,
        };
        doc.validate()?;
        Ok(doc)
    }

    /// Validate namespace, local key names, and declared type names.
    pub fn validate(&self) -> Result<(), SchemaError> {
        if self.namespace.is_empty()
            || self.namespace.contains("::")
            || self.namespace.chars().any(char::is_whitespace)
        {
            return Err(SchemaError::InvalidNamespace(self.namespace.clone()));
        }
        for (key, ty) in &self.keys {
            if key.is_empty() || key.contains("::") || key.chars().any(char::is_whitespace) {
                return Err(SchemaError::InvalidKey(key.clone()));
            }
            if !VALID_TYPE_NAMES.contains(&ty.as_str()) {
                return Err(SchemaError::UnknownType {
                    key: key.clone(),
                    ty: ty.clone(),
                });
            }
        }
        Ok(())
    }

    /// Serialize this schema document to canonical styx text.
    pub fn to_styx(&self) -> Result<String, SchemaError> {
        self.validate()?;
        let raw = RawSchemaDoc {
            namespace: self.namespace.clone(),
            keys: self.keys.clone(),
        };
        facet_styx::to_string(&raw).map_err(|e| SchemaError::Serialize(e.to_string()))
    }

    /// Return the full namespaced key (`<namespace>::<local_key>`).
    pub fn full_key(&self, local_key: &str) -> String {
        format!("{}::{local_key}", self.namespace)
    }
}

/// Quote unquoted `list<...>` type tokens (e.g. `list<ref>` -> `"list<ref>"`)
/// so RFC-0007's shorthand schema syntax parses cleanly through `facet_styx`.
fn quote_bare_list_types(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_quotes = false;
    let mut escaped = false;
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            let ch = input[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' {
            in_quotes = true;
            out.push('"');
            i += 1;
            continue;
        }
        if input[i..].starts_with("list<") {
            let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'{';
            if prev_ok && let Some(rel_end) = input[i..].find('>') {
                let end = i + rel_end + 1;
                let token = &input[i..end];
                if !token.chars().any(char::is_whitespace) {
                    out.push('"');
                    out.push_str(token);
                    out.push('"');
                    i = end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rfc_schema_styx_roundtrips() {
        let styx = r#"
namespace kudo
keys {
  kind        string
  context     ref
  subject     ref
  origin_id   ref
  supports    list<ref>
  blocks      list<ref>
  after       list<ref>
  blocked_on  list<ref>
  evidence    list<ref>
  due         time
  attempt     int
  check       bool
}
"#;
        let doc = SchemaDoc::parse(styx.as_bytes()).unwrap();
        assert_eq!(doc.namespace, "kudo");
        assert_eq!(doc.keys.get("context").map(String::as_str), Some("ref"));
        assert_eq!(doc.keys.get("supports").map(String::as_str), Some("list<ref>"));
        assert_eq!(doc.keys.get("due").map(String::as_str), Some("time"));
        assert_eq!(doc.keys.get("attempt").map(String::as_str), Some("int"));
        assert_eq!(doc.keys.get("check").map(String::as_str), Some("bool"));
        assert_eq!(doc.full_key("context"), "kudo::context");

        let serialized = doc.to_styx().unwrap();
        let reparsed = SchemaDoc::parse(serialized.as_bytes()).unwrap();
        assert_eq!(reparsed, doc);
    }

    #[test]
    fn rejects_invalid_namespace_key_and_type() {
        assert!(matches!(
            SchemaDoc::parse(b"namespace \"\"\nkeys {}\n").unwrap_err(),
            SchemaError::InvalidNamespace(_)
        ));
        assert!(matches!(
            SchemaDoc::parse(b"namespace \"a::b\"\nkeys {}\n").unwrap_err(),
            SchemaError::InvalidNamespace(_)
        ));
        assert!(matches!(
            SchemaDoc::parse(b"namespace kudo\nkeys { \"a::b\" string }\n").unwrap_err(),
            SchemaError::InvalidKey(_)
        ));
        assert!(matches!(
            SchemaDoc::parse(b"namespace kudo\nkeys { foo bogus }\n").unwrap_err(),
            SchemaError::UnknownType { .. }
        ));
    }
}
