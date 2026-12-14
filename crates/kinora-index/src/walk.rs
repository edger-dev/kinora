use crate::pred::{Pred, PredMatch, PredScope};
use crate::types::{EdgeScope, EdgeSource, KinoId};

/// Direction to traverse an edge during a recursive walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Outgoing,
    Incoming,
    Both,
}

/// One allowed edge filter in a recursive walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkEdge {
    pub source: EdgeSource,
    pub edge_type: String,
    pub direction: Direction,
}

impl WalkEdge {
    pub fn new(source: EdgeSource, edge_type: impl Into<String>, direction: Direction) -> Self {
        Self {
            source,
            edge_type: edge_type.into(),
            direction,
        }
    }
}

/// Stop condition for a recursive walk (cycle guard is always active).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkStop {
    /// Maximum hop distance from seeds (`None` = unbounded).
    pub max_depth: Option<usize>,
    /// Optional predicate: when a visited node satisfies `stop_at`, it is
    /// included in the result (if it also matches `node_where`), and traversal
    /// does not expand past it.
    pub stop_at: Option<Pred>,
}

impl WalkStop {
    pub fn max_depth(depth: usize) -> Self {
        Self {
            max_depth: Some(depth),
            stop_at: None,
        }
    }

    pub fn unbounded() -> Self {
        Self {
            max_depth: None,
            stop_at: None,
        }
    }

    pub fn with_stop_at(mut self, pred: Pred) -> Self {
        self.stop_at = Some(pred);
        self
    }
}

/// Specification for Core Query 5 (filtered recursive walk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Walk {
    pub seeds: Vec<KinoId>,
    pub edges: Vec<WalkEdge>,
    /// Optional predicate filtering which visited nodes are kept and expanded.
    pub node_where: Option<Pred>,
    /// Predicate scope for `node_where` and `stop.stop_at` (defaults to `Tip`).
    pub scope: PredScope,
    /// Which source versions contribute edges (defaults to `EdgeScope::Tip`).
    pub edge_scope: EdgeScope,
    pub stop: WalkStop,
}

/// Result of a filtered recursive walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkResult {
    pub nodes: Vec<PredMatch>,
}

impl WalkResult {
    pub fn ids(&self) -> Vec<&str> {
        self.nodes.iter().map(|m| m.id.as_str()).collect()
    }
}
