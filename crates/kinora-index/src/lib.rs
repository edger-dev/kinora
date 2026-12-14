//! Derived, rebuildable in-memory index for a Kinora store (RFC-0007 Phase 1).
//!
//! Public API is intentionally free of `facet` types (RFC-0006 cross-component
//! boundary rule).
//!
//! ## Three-valued logic for parse-fallback values
//!
//! Metadata values that fail to parse into their key's declared type are
//! preserved as [`TypedValue::ParseFallback`] and reported via
//! [`Diagnostic::ParseFallback`]. Predicate evaluation uses Kleene
//! three-valued logic (`True`, `False`, `Unknown`):
//!
//! - Any typed comparison (`eq`, `range`, `prefix`) on a `ParseFallback` value
//!   evaluates to `Unknown`.
//! - `not(Unknown) = Unknown`, `and(False, Unknown) = False`,
//!   `and(True, Unknown) = Unknown`, `or(True, Unknown) = True`,
//!   `or(False, Unknown) = Unknown`.
//! - Only `True` matches a query; `Unknown` does not match, so `Pred::not(...)`
//!   never matches parse-fallback values.

pub mod backend;
pub mod fingerprint;
pub mod load;
pub mod parse;
pub mod pred;
pub mod types;
pub mod walk;

pub use backend::{Index, IndexBackend, MemBackend};
pub use fingerprint::StoreFingerprint;
pub use pred::{Pred, PredMatch, PredScope, PredValue, TriBool};
pub use types::{
    Diagnostic, Edge, EdgeScope, EdgeSource, EdgeTarget, EventHash, IndexError, IndexOptions,
    IndexedEvent, KeyType, KinoId, LatestOne, LinkItem, RootMetadata, ScalarType, TypedValue,
    VersionHash,
};
pub use walk::{Direction, Walk, WalkEdge, WalkResult, WalkStop};
