//! Derived, rebuildable in-memory index for a Kinora store (RFC-0007 Phase 1).
//!
//! Public API is intentionally free of `facet` types (RFC-0006 cross-component
//! boundary rule).

pub mod backend;
pub mod fingerprint;
pub mod load;
pub mod parse;
pub mod pred;
pub mod types;
pub mod walk;

pub use backend::{Index, IndexBackend, MemBackend};
pub use fingerprint::StoreFingerprint;
pub use pred::{Pred, PredMatch, PredScope, PredValue};
pub use types::{
    Diagnostic, Edge, EdgeSource, EdgeTarget, EventHash, IndexError, IndexOptions, IndexedEvent,
    KeyType, KinoId, LatestOne, LinkItem, RootMetadata, ScalarType, TypedValue, VersionHash,
};
pub use walk::{Direction, Walk, WalkEdge, WalkResult, WalkStop};
