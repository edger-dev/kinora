use std::collections::BTreeMap;

use crate::types::{EventHash, KinoId, TypedValue};

/// Which events of an identity a metadata predicate evaluates against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PredScope {
    /// Evaluate against each unsuperseded tip (default). On a fork, the
    /// identity matches if any tip matches, and the matched tip(s) are reported.
    #[default]
    Tip,
    /// Evaluate against birth event(s) (`parents.is_empty()`).
    Birth,
    /// Evaluate against any event of the identity.
    Any,
}

/// Typed value operand for metadata predicates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PredValue {
    String(String),
    Time(String),
    Int(i64),
    Bool(bool),
    Ref(KinoId),
}

impl From<&str> for PredValue {
    fn from(s: &str) -> Self {
        PredValue::String(s.to_owned())
    }
}

impl From<String> for PredValue {
    fn from(s: String) -> Self {
        PredValue::String(s)
    }
}

impl From<i64> for PredValue {
    fn from(n: i64) -> Self {
        PredValue::Int(n)
    }
}

impl From<bool> for PredValue {
    fn from(b: bool) -> Self {
        PredValue::Bool(b)
    }
}

/// Metadata predicate AST (refining kinora spec `3b5a71c6`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pred {
    /// Scalar equality; on a list-typed key, list membership.
    Eq { key: String, value: PredValue },
    /// Half-open range `[lo, hi)` (inclusive lower, exclusive upper); either
    /// bound may be open (`None`).
    Range {
        key: String,
        lo: Option<PredValue>,
        hi: Option<PredValue>,
    },
    /// String prefix match.
    Prefix { key: String, prefix: String },
    /// Key existence on the event's metadata map.
    Has { key: String },
    And(Vec<Pred>),
    Or(Vec<Pred>),
    Not(Box<Pred>),
}

impl Pred {
    pub fn eq(key: impl Into<String>, value: impl Into<PredValue>) -> Self {
        Pred::Eq {
            key: key.into(),
            value: value.into(),
        }
    }

    pub fn range(
        key: impl Into<String>,
        lo: Option<PredValue>,
        hi: Option<PredValue>,
    ) -> Self {
        Pred::Range {
            key: key.into(),
            lo,
            hi,
        }
    }

    pub fn prefix(key: impl Into<String>, prefix: impl Into<String>) -> Self {
        Pred::Prefix {
            key: key.into(),
            prefix: prefix.into(),
        }
    }

    pub fn has(key: impl Into<String>) -> Self {
        Pred::Has { key: key.into() }
    }

    pub fn and(preds: Vec<Pred>) -> Self {
        Pred::And(preds)
    }

    pub fn or(preds: Vec<Pred>) -> Self {
        Pred::Or(preds)
    }

    #[allow(
        clippy::should_implement_trait,
        reason = "predicate combinator DSL alongside and/or"
    )]
    pub fn not(pred: Pred) -> Self {
        Pred::Not(Box::new(pred))
    }
}

/// Result of a predicate query for one matching identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredMatch {
    pub id: KinoId,
    /// Event hashes (within the requested scope) that satisfied the predicate.
    pub matched_events: Vec<EventHash>,
}

/// Evaluate `pred` against one event's parsed metadata map.
pub fn eval_pred(pred: &Pred, typed_meta: &BTreeMap<String, TypedValue>) -> bool {
    match pred {
        Pred::Has { key } => typed_meta.contains_key(key),
        Pred::Eq { key, value } => typed_meta
            .get(key)
            .is_some_and(|tv| typed_eq(tv, value)),
        Pred::Range { key, lo, hi } => typed_meta
            .get(key)
            .is_some_and(|tv| typed_range(tv, lo.as_ref(), hi.as_ref())),
        Pred::Prefix { key, prefix } => typed_meta
            .get(key)
            .is_some_and(|tv| typed_prefix(tv, prefix)),
        Pred::And(preds) => preds.iter().all(|p| eval_pred(p, typed_meta)),
        Pred::Or(preds) => preds.iter().any(|p| eval_pred(p, typed_meta)),
        Pred::Not(inner) => !eval_pred(inner, typed_meta),
    }
}

fn typed_eq(tv: &TypedValue, pv: &PredValue) -> bool {
    match (tv, pv) {
        // ParseFallback NEVER matches typed comparisons.
        (TypedValue::ParseFallback(_), _) => false,
        (TypedValue::String(a), PredValue::String(b)) => a == b,
        (TypedValue::Time(a), PredValue::Time(b) | PredValue::String(b)) => a == b,
        (TypedValue::Int(a), PredValue::Int(b)) => a == b,
        (TypedValue::Bool(a), PredValue::Bool(b)) => a == b,
        (TypedValue::Ref(a), PredValue::Ref(b) | PredValue::String(b)) => a == b,
        // `eq` on a list-typed key = membership.
        (TypedValue::List(items), target) => items.iter().any(|item| typed_eq(item, target)),
        (TypedValue::Links(items), PredValue::Ref(id) | PredValue::String(id)) => {
            items.iter().any(|item| item.target == *id)
        }
        _ => false,
    }
}

fn typed_range(tv: &TypedValue, lo: Option<&PredValue>, hi: Option<&PredValue>) -> bool {
    match tv {
        TypedValue::ParseFallback(_) | TypedValue::Bool(_) | TypedValue::List(_) | TypedValue::Links(_) => {
            false
        }
        TypedValue::Int(v) => {
            let lo_ok = match lo {
                None => true,
                Some(PredValue::Int(l)) => v >= l,
                Some(_) => return false,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::Int(h)) => v < h,
                Some(_) => return false,
            };
            lo_ok && hi_ok
        }
        TypedValue::Time(v) => {
            let Ok(vt) = v.parse::<jiff::Timestamp>() else {
                return false;
            };
            let lo_ok = match lo {
                None => true,
                Some(PredValue::Time(l) | PredValue::String(l)) => {
                    let Ok(lt) = l.parse::<jiff::Timestamp>() else {
                        return false;
                    };
                    vt >= lt
                }
                Some(_) => return false,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::Time(h) | PredValue::String(h)) => {
                    let Ok(ht) = h.parse::<jiff::Timestamp>() else {
                        return false;
                    };
                    vt < ht
                }
                Some(_) => return false,
            };
            lo_ok && hi_ok
        }
        TypedValue::String(v) => {
            let lo_ok = match lo {
                None => true,
                Some(PredValue::String(l)) => v.as_str() >= l.as_str(),
                Some(_) => return false,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::String(h)) => v.as_str() < h.as_str(),
                Some(_) => return false,
            };
            lo_ok && hi_ok
        }
        TypedValue::Ref(v) => {
            let lo_ok = match lo {
                None => true,
                Some(PredValue::Ref(l) | PredValue::String(l)) => v.as_str() >= l.as_str(),
                Some(_) => return false,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::Ref(h) | PredValue::String(h)) => v.as_str() < h.as_str(),
                Some(_) => return false,
            };
            lo_ok && hi_ok
        }
    }
}

fn typed_prefix(tv: &TypedValue, prefix: &str) -> bool {
    match tv {
        TypedValue::ParseFallback(_) => false,
        TypedValue::String(s) | TypedValue::Time(s) | TypedValue::Ref(s) => s.starts_with(prefix),
        TypedValue::List(items) => items.iter().any(|item| typed_prefix(item, prefix)),
        _ => false,
    }
}
