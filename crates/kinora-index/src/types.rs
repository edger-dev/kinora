use std::collections::{BTreeMap, BTreeSet};
use std::io;

use kinora::event::EventError;
use kinora::ledger::LedgerError;
use kinora::root::RootError;
use kinora::roots::RootsError;
use kinora::store::StoreError;

pub type KinoId = String;
pub type VersionHash = String;
pub type EventHash = String;

/// Scalar type for typed metadata values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarType {
    String,
    Time,
    Int,
    Bool,
    Ref,
}

/// Declared type for a metadata key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyType {
    Scalar(ScalarType),
    List(ScalarType),
    Links,
}

impl KeyType {
    /// Parse a schema type name (`string`, `time`, `int`, `bool`, `ref`, `links`,
    /// `list<string>`, `list<time>`, `list<int>`, `list<bool>`, `list<ref>`).
    pub fn from_type_name(s: &str) -> Option<Self> {
        match s {
            "string" => Some(Self::Scalar(ScalarType::String)),
            "time" => Some(Self::Scalar(ScalarType::Time)),
            "int" => Some(Self::Scalar(ScalarType::Int)),
            "bool" => Some(Self::Scalar(ScalarType::Bool)),
            "ref" => Some(Self::Scalar(ScalarType::Ref)),
            "links" => Some(Self::Links),
            "list<string>" => Some(Self::List(ScalarType::String)),
            "list<time>" => Some(Self::List(ScalarType::Time)),
            "list<int>" => Some(Self::List(ScalarType::Int)),
            "list<bool>" => Some(Self::List(ScalarType::Bool)),
            "list<ref>" => Some(Self::List(ScalarType::Ref)),
            _ => None,
        }
    }

    pub fn type_name(self) -> &'static str {
        match self {
            Self::Scalar(ScalarType::String) => "string",
            Self::Scalar(ScalarType::Time) => "time",
            Self::Scalar(ScalarType::Int) => "int",
            Self::Scalar(ScalarType::Bool) => "bool",
            Self::Scalar(ScalarType::Ref) => "ref",
            Self::Links => "links",
            Self::List(ScalarType::String) => "list<string>",
            Self::List(ScalarType::Time) => "list<time>",
            Self::List(ScalarType::Int) => "list<int>",
            Self::List(ScalarType::Bool) => "list<bool>",
            Self::List(ScalarType::Ref) => "list<ref>",
        }
    }
}

/// One typed reference item inside a `links` metadata value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LinkItem {
    pub edge_type: String,
    pub target: KinoId,
}

/// Parsed metadata value according to its declared `KeyType`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypedValue {
    String(String),
    /// Parsed RFC 3339 timestamp: raw string preserved alongside UTC instant
    /// in nanoseconds since Unix epoch for instant equality and range ordering.
    Time {
        raw: String,
        nanos: i128,
        canonical: String,
    },
    Int(i64),
    Bool(bool),
    Ref(KinoId),
    List(Vec<TypedValue>),
    Links(Vec<LinkItem>),
    /// Value failed to parse into its declared type; preserved as raw string.
    /// Typed comparisons evaluate to `Unknown` under three-valued logic so
    /// neither the predicate nor `not(pred)` matches fallback values.
    ParseFallback(String),
}

/// Configuration for building an index.
#[derive(Debug, Clone, Default)]
pub struct IndexOptions {
    /// Preload `kino://<64hex>` content edges from tip markdown blobs at load
    /// time. Default `false` (content edges are computed lazily on first
    /// content-edge query via `OnceLock`, or eagerly via `ensure_content_refs`).
    pub index_content_refs: bool,
    /// Programmatic key-type declarations for extension namespaces (Phase 1).
    /// Reserved bare keys are fixed in code and cannot be overridden.
    pub key_types: BTreeMap<String, KeyType>,
}

impl IndexOptions {
    pub fn with_content_refs(mut self, enabled: bool) -> Self {
        self.index_content_refs = enabled;
        self
    }

    pub fn with_key_type(mut self, key: impl Into<String>, ty: KeyType) -> Self {
        self.key_types.insert(key.into(), ty);
        self
    }
}

/// One indexed store event (staged or synthesized from a committed root).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedEvent {
    pub event_hash: EventHash,
    pub id: KinoId,
    pub version: VersionHash,
    pub kind: String,
    pub parents: Vec<VersionHash>,
    pub ts: String,
    pub author: String,
    pub provenance: String,
    pub metadata: BTreeMap<String, String>,
    /// True iff `id == version && parents.is_empty()` (matches `Event::is_birth`).
    pub is_birth: bool,
    /// True iff no other event of the same identity lists `version` in `parents`.
    pub is_tip: bool,
}

/// Source of a normalized graph edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EdgeSource {
    Content,
    Kinograph,
    Metadata,
    Parent,
}

/// Which source versions contribute edges in `edges_from`, `edges_to`, and `walk`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EdgeScope {
    /// Only edges whose `from_version` is a tip of `from_id` (default).
    #[default]
    Tip,
    /// Include edges from historical (non-tip) versions as well.
    All,
}

/// Target of a normalized graph edge.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EdgeTarget {
    Identity(KinoId),
    Version(VersionHash),
    Unresolved(String),
}

impl EdgeTarget {
    /// The underlying 64-hex hash/id string, regardless of resolution state.
    pub fn as_str(&self) -> &str {
        match self {
            EdgeTarget::Identity(id) => id.as_str(),
            EdgeTarget::Version(v) => v.as_str(),
            EdgeTarget::Unresolved(h) => h.as_str(),
        }
    }

    pub fn is_unresolved(&self) -> bool {
        matches!(self, EdgeTarget::Unresolved(_))
    }
}

/// Normalized graph edge across content, kinograph, metadata, and parent sources.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Edge {
    pub from_id: KinoId,
    pub from_version: VersionHash,
    /// True iff `from_version` is an unsuperseded tip of `from_id`.
    pub from_is_tip: bool,
    pub edge_type: String,
    pub target: EdgeTarget,
    /// Set for pinned kinograph entries.
    pub to_version: Option<VersionHash>,
    pub source: EdgeSource,
}

/// Result of `latest_one` for a subject's write-once state records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestOne {
    None,
    One(KinoId),
    Contested(Vec<KinoId>),
}

/// Non-fatal diagnostics collected during index load or query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Diagnostic {
    MissingRootVersions {
        root: String,
        versions: Vec<String>,
    },
    MissingBlob {
        hash: VersionHash,
        context: String,
    },
    ParseFallback {
        event_hash: EventHash,
        key: String,
        raw: String,
        reason: String,
    },
    NonUtcTime {
        event_hash: EventHash,
        key: String,
        raw: String,
    },
    LegacyCsvList {
        event_hash: EventHash,
        key: String,
        raw: String,
    },
    ReservedLinkType {
        event_hash: EventHash,
        edge_type: String,
        raw: String,
    },
    InvalidLinkTarget {
        event_hash: EventHash,
        raw: String,
    },
    KinographParseError {
        id: KinoId,
        version: VersionHash,
        reason: String,
    },
    ForeignSupersedes {
        from_id: KinoId,
        target_id: KinoId,
        subject: KinoId,
    },
    SupersedesCycle {
        subject: KinoId,
        members: Vec<KinoId>,
    },
    SchemaParseError {
        id: KinoId,
        version: VersionHash,
        reason: String,
    },
    SchemaConflict {
        namespace: String,
        key: String,
        declared_types: Vec<String>,
        reason: String,
    },
}

/// Summary of root-level ownership and disputes captured at load time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootMetadata {
    /// `kino_id -> roots` that hold it (normally size 1).
    pub owners: BTreeMap<KinoId, BTreeSet<String>>,
    /// `(root_name, kino_id) -> disputed version hashes` from `fold_heads`.
    pub disputed: BTreeMap<(String, KinoId), Vec<VersionHash>>,
    /// Roots that could not be folded due to `RootsError::MissingVersions`
    /// (entries were still unioned from readable heads, disputes unknown).
    pub incomplete_roots: BTreeSet<String>,
}

/// Errors that abort index loading or fingerprinting.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("index i/o: {0}")]
    Io(#[from] io::Error),
    #[error("index ledger: {0}")]
    Ledger(#[from] LedgerError),
    #[error("index store: {0}")]
    Store(#[from] StoreError),
    #[error("index root: {0}")]
    Root(#[from] RootError),
    #[error("index roots: {0}")]
    Roots(#[from] RootsError),
    #[error("index event: {0}")]
    Event(#[from] EventError),
}
