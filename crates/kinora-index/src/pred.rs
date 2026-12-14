use std::collections::BTreeMap;

use crate::types::{EventHash, KinoId, TypedValue};

/// Which events of an identity a metadata predicate evaluates against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PredScope {
    /// Evaluate against each unsuperseded tip (default). On a fork, the
    /// identity matches if any tip matches, and the matched tip(s) are reported.
    #[default]
    Tip,
    /// Evaluate against birth event(s) (`id == version && parents.is_empty()`).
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

/// Kleene three-valued logic for predicate evaluation with `ParseFallback` values.
///
/// Any typed comparison on a `ParseFallback` value yields `Unknown`, and
/// `not(Unknown) == Unknown` (which does not match), so `not` never matches
/// parse-fallback values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriBool {
    True,
    False,
    Unknown,
}

impl TriBool {
    fn from_bool(b: bool) -> Self {
        if b {
            TriBool::True
        } else {
            TriBool::False
        }
    }

    fn not(self) -> Self {
        match self {
            TriBool::True => TriBool::False,
            TriBool::False => TriBool::True,
            TriBool::Unknown => TriBool::Unknown,
        }
    }
}

/// Evaluate `pred` against one event's parsed metadata map using three-valued
/// logic; returns `true` iff the final result is `TriBool::True`.
pub fn eval_pred(pred: &Pred, typed_meta: &BTreeMap<String, TypedValue>) -> bool {
    matches!(eval_pred_tri(pred, typed_meta), TriBool::True)
}

pub fn eval_pred_tri(pred: &Pred, typed_meta: &BTreeMap<String, TypedValue>) -> TriBool {
    match pred {
        Pred::Has { key } => TriBool::from_bool(typed_meta.contains_key(key)),
        Pred::Eq { key, value } => match typed_meta.get(key) {
            None => TriBool::False,
            Some(tv) => typed_eq(tv, value),
        },
        Pred::Range { key, lo, hi } => match typed_meta.get(key) {
            None => TriBool::False,
            Some(tv) => typed_range(tv, lo.as_ref(), hi.as_ref()),
        },
        Pred::Prefix { key, prefix } => match typed_meta.get(key) {
            None => TriBool::False,
            Some(tv) => typed_prefix(tv, prefix),
        },
        Pred::And(preds) => {
            let mut saw_unknown = false;
            for p in preds {
                match eval_pred_tri(p, typed_meta) {
                    TriBool::False => return TriBool::False,
                    TriBool::Unknown => saw_unknown = true,
                    TriBool::True => {}
                }
            }
            if saw_unknown {
                TriBool::Unknown
            } else {
                TriBool::True
            }
        }
        Pred::Or(preds) => {
            let mut saw_unknown = false;
            for p in preds {
                match eval_pred_tri(p, typed_meta) {
                    TriBool::True => return TriBool::True,
                    TriBool::Unknown => saw_unknown = true,
                    TriBool::False => {}
                }
            }
            if saw_unknown {
                TriBool::Unknown
            } else {
                TriBool::False
            }
        }
        Pred::Not(inner) => eval_pred_tri(inner, typed_meta).not(),
    }
}

fn typed_eq(tv: &TypedValue, pv: &PredValue) -> TriBool {
    match (tv, pv) {
        (TypedValue::ParseFallback(_), _) => TriBool::Unknown,
        // Undeclared key (String) with Time operand: lexicographical comparison per RFC.
        (TypedValue::String(a), PredValue::String(b) | PredValue::Time(b)) => {
            TriBool::from_bool(a == b)
        }
        // Declared Time key: compare parsed instants.
        (TypedValue::Time { nanos, .. }, PredValue::Time(b) | PredValue::String(b)) => {
            match b.trim().parse::<jiff::Timestamp>() {
                Ok(bt) => TriBool::from_bool(*nanos == bt.as_nanosecond()),
                Err(_) => TriBool::False,
            }
        }
        (TypedValue::Int(a), PredValue::Int(b)) => TriBool::from_bool(a == b),
        (TypedValue::Bool(a), PredValue::Bool(b)) => TriBool::from_bool(a == b),
        (TypedValue::Ref(a), PredValue::Ref(b) | PredValue::String(b)) => {
            TriBool::from_bool(a == b)
        }
        // `eq` on a list-typed key = membership.
        (TypedValue::List(items), target) => {
            let mut saw_unknown = false;
            for item in items {
                match typed_eq(item, target) {
                    TriBool::True => return TriBool::True,
                    TriBool::Unknown => saw_unknown = true,
                    TriBool::False => {}
                }
            }
            if saw_unknown {
                TriBool::Unknown
            } else {
                TriBool::False
            }
        }
        (TypedValue::Links(items), PredValue::Ref(id) | PredValue::String(id)) => {
            TriBool::from_bool(items.iter().any(|item| item.target == *id))
        }
        _ => TriBool::False,
    }
}

fn typed_range(tv: &TypedValue, lo: Option<&PredValue>, hi: Option<&PredValue>) -> TriBool {
    match tv {
        TypedValue::ParseFallback(_) => TriBool::Unknown,
        TypedValue::Bool(_) | TypedValue::List(_) | TypedValue::Links(_) => TriBool::False,
        TypedValue::Int(v) => {
            let lo_ok = match lo {
                None => true,
                Some(PredValue::Int(l)) => v >= l,
                Some(_) => return TriBool::False,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::Int(h)) => v < h,
                Some(_) => return TriBool::False,
            };
            TriBool::from_bool(lo_ok && hi_ok)
        }
        TypedValue::Time { nanos, .. } => {
            let lo_ok = match lo {
                None => true,
                Some(PredValue::Time(l) | PredValue::String(l)) => {
                    let Ok(lt) = l.trim().parse::<jiff::Timestamp>() else {
                        return TriBool::False;
                    };
                    *nanos >= lt.as_nanosecond()
                }
                Some(_) => return TriBool::False,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::Time(h) | PredValue::String(h)) => {
                    let Ok(ht) = h.trim().parse::<jiff::Timestamp>() else {
                        return TriBool::False;
                    };
                    *nanos < ht.as_nanosecond()
                }
                Some(_) => return TriBool::False,
            };
            TriBool::from_bool(lo_ok && hi_ok)
        }
        // Undeclared key (String): Time operand compares lexicographically per RFC.
        TypedValue::String(v) => {
            let lo_ok = match lo {
                None => true,
                Some(PredValue::String(l) | PredValue::Time(l)) => v.as_str() >= l.as_str(),
                Some(_) => return TriBool::False,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::String(h) | PredValue::Time(h)) => v.as_str() < h.as_str(),
                Some(_) => return TriBool::False,
            };
            TriBool::from_bool(lo_ok && hi_ok)
        }
        TypedValue::Ref(v) => {
            let lo_ok = match lo {
                None => true,
                Some(PredValue::Ref(l) | PredValue::String(l)) => v.as_str() >= l.as_str(),
                Some(_) => return TriBool::False,
            };
            let hi_ok = match hi {
                None => true,
                Some(PredValue::Ref(h) | PredValue::String(h)) => v.as_str() < h.as_str(),
                Some(_) => return TriBool::False,
            };
            TriBool::from_bool(lo_ok && hi_ok)
        }
    }
}

fn typed_prefix(tv: &TypedValue, prefix: &str) -> TriBool {
    match tv {
        TypedValue::ParseFallback(_) => TriBool::Unknown,
        TypedValue::String(s) | TypedValue::Ref(s) => TriBool::from_bool(s.starts_with(prefix)),
        TypedValue::Time { raw, .. } => TriBool::from_bool(raw.starts_with(prefix)),
        TypedValue::List(items) => {
            let mut saw_unknown = false;
            for item in items {
                match typed_prefix(item, prefix) {
                    TriBool::True => return TriBool::True,
                    TriBool::Unknown => saw_unknown = true,
                    TriBool::False => {}
                }
            }
            if saw_unknown {
                TriBool::Unknown
            } else {
                TriBool::False
            }
        }
        _ => TriBool::False,
    }
}
