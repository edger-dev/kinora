use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};

use kinora::hash::Hash;
use kinora::paths::find_blob_path;

use crate::fingerprint::StoreFingerprint;
use crate::load::{extract_content_edges, load_store, ContentEdgesData, LoadedStore};
use crate::pred::{eval_pred, Pred, PredMatch, PredScope, PredValue};
use crate::types::{
    Diagnostic, Edge, EdgeScope, EdgeSource, EdgeTarget, EventHash, IndexError, IndexOptions,
    IndexedEvent, KinoId, LatestOne, RootMetadata, TypedValue, VersionHash,
};
use crate::walk::{Direction, Walk, WalkResult};

/// Pluggable backend trait for `kinora-index`.
pub trait IndexBackend {
    fn from_loaded(loaded: LoadedStore) -> Self;
    fn ensure_content_refs(&self) -> Result<(), IndexError>;
    fn content_refs_loaded(&self) -> bool;

    // Event & identity accessors
    fn event(&self, event_hash: &str) -> Option<&IndexedEvent>;
    fn all_events(&self) -> Vec<&IndexedEvent>;
    fn birth(&self, id: &str) -> Vec<&IndexedEvent>;
    fn versions(&self, id: &str) -> Vec<&IndexedEvent>;
    fn version(&self, id: &str, version_hash: &str) -> Vec<&IndexedEvent>;
    fn tips(&self, id: &str) -> Vec<&IndexedEvent>;
    fn contains_id(&self, id: &str) -> bool;
    fn contains_version(&self, version_hash: &str) -> bool;
    fn id_prefix(&self, prefix: &str) -> Vec<KinoId>;
    fn identity_count(&self) -> usize;
    fn event_count(&self) -> usize;

    // Core queries
    fn query(&self, pred: &Pred, scope: PredScope) -> Vec<PredMatch>;
    fn edges_from(
        &self,
        id: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
        scope: EdgeScope,
    ) -> Vec<&Edge>;
    fn edges_to(
        &self,
        target: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
        scope: EdgeScope,
    ) -> Vec<&Edge>;
    fn name_to_ids(&self, name: &str) -> Vec<KinoId>;
    fn latest_per_subject(
        &self,
        subject_key: &str,
        subjects: &[&str],
        where_pred: Option<&Pred>,
    ) -> BTreeMap<KinoId, Vec<KinoId>>;
    fn latest_one(
        &self,
        subject_key: &str,
        subject: &str,
        where_pred: Option<&Pred>,
    ) -> LatestOne;
    fn walk(&self, walk: &Walk) -> WalkResult;

    // Root metadata, missing blobs & diagnostics
    fn root_metadata(&self) -> &RootMetadata;
    fn diagnostics(&self) -> Vec<Diagnostic>;
    fn missing_blobs(&self) -> Vec<VersionHash>;
}

struct ContentEdgeMaps {
    out_edges: HashMap<KinoId, Vec<Edge>>,
    in_edges: HashMap<KinoId, Vec<Edge>>,
    diagnostics: Vec<Diagnostic>,
    missing_blobs: Vec<VersionHash>,
}

impl ContentEdgeMaps {
    fn from_data(data: ContentEdgesData) -> Self {
        let mut out_edges: HashMap<KinoId, Vec<Edge>> = HashMap::new();
        let mut in_edges: HashMap<KinoId, Vec<Edge>> = HashMap::new();
        for edge in data.edges {
            let target_key = edge.target.as_str().to_owned();
            out_edges
                .entry(edge.from_id.clone())
                .or_default()
                .push(edge.clone());
            in_edges.entry(target_key).or_default().push(edge);
        }
        Self {
            out_edges,
            in_edges,
            diagnostics: data.diagnostics,
            missing_blobs: data.missing_blobs,
        }
    }
}

/// Default in-memory Rust-maps backend.
pub struct MemBackend {
    kinora_root: PathBuf,
    events: HashMap<EventHash, IndexedEvent>,
    typed_meta: HashMap<EventHash, BTreeMap<String, TypedValue>>,
    by_id: BTreeMap<KinoId, Vec<EventHash>>,
    tips_by_id: HashMap<KinoId, Vec<EventHash>>,
    births_by_id: HashMap<KinoId, Vec<EventHash>>,
    by_version: HashMap<VersionHash, Vec<EventHash>>,
    name_to_ids: HashMap<String, BTreeSet<KinoId>>,
    /// Inverted index for fast exact-match predicates: `(key, canonical_value) -> event_hashes`.
    eq_index: HashMap<(String, String), Vec<EventHash>>,
    out_edges: HashMap<KinoId, Vec<Edge>>,
    /// Reverse edges targeting an identity (`Identity` or `Unresolved`), kept
    /// separate from `in_edges_version` because a kino's id equals its birth version hash.
    in_edges_id: HashMap<KinoId, Vec<Edge>>,
    /// Reverse edges targeting a version (`Version` or `Parent`-source `Unresolved`).
    in_edges_version: HashMap<VersionHash, Vec<Edge>>,
    /// Lazily-computed tip-only `kino://` content edges (`OnceLock`).
    content_edges: OnceLock<ContentEdgeMaps>,
    root_meta: RootMetadata,
    diagnostics: Vec<Diagnostic>,
    /// Diagnostics emitted during queries (e.g. `ForeignSupersedes`, `SupersedesCycle`).
    query_diagnostics: Mutex<Vec<Diagnostic>>,
    missing_blobs: Vec<VersionHash>,
}

impl MemBackend {
    fn index_edges(&mut self, edges: Vec<Edge>) {
        for edge in edges {
            let target_key = edge.target.as_str().to_owned();
            self.out_edges
                .entry(edge.from_id.clone())
                .or_default()
                .push(edge.clone());
            match (&edge.target, edge.source) {
                (EdgeTarget::Version(_), _) | (EdgeTarget::Unresolved(_), EdgeSource::Parent) => {
                    self.in_edges_version
                        .entry(target_key)
                        .or_default()
                        .push(edge);
                }
                _ => {
                    self.in_edges_id.entry(target_key).or_default().push(edge);
                }
            }
        }
    }

    fn get_or_load_content_edges(&self) -> &ContentEdgeMaps {
        self.content_edges.get_or_init(|| {
            let all: Vec<IndexedEvent> = self.events.values().cloned().collect();
            let known_ids: HashSet<KinoId> = self.by_id.keys().cloned().collect();
            let mut diags = Vec::new();
            match extract_content_edges(&self.kinora_root, &all, &known_ids, &mut diags) {
                Ok((edges, missing)) => ContentEdgeMaps::from_data(ContentEdgesData {
                    edges,
                    diagnostics: diags,
                    missing_blobs: missing,
                }),
                Err(_) => ContentEdgeMaps::from_data(ContentEdgesData {
                    edges: Vec::new(),
                    diagnostics: diags,
                    missing_blobs: Vec::new(),
                }),
            }
        })
    }

    fn record_query_diagnostic(&self, diag: Diagnostic) {
        let mut guard = self
            .query_diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.contains(&diag) {
            guard.push(diag);
        }
    }

    fn events_for_scope(&self, id: &str, scope: PredScope) -> &[EventHash] {
        match scope {
            PredScope::Tip => self.tips_by_id.get(id).map(Vec::as_slice).unwrap_or(&[]),
            PredScope::Birth => self.births_by_id.get(id).map(Vec::as_slice).unwrap_or(&[]),
            PredScope::Any => self.by_id.get(id).map(Vec::as_slice).unwrap_or(&[]),
        }
    }

    fn eval_node_pred(&self, id: &str, pred: &Pred, scope: PredScope) -> Vec<EventHash> {
        let mut matched = Vec::new();
        for eh in self.events_for_scope(id, scope) {
            if let Some(tm) = self.typed_meta.get(eh)
                && eval_pred(pred, tm)
            {
                matched.push(eh.clone());
            }
        }
        matched
    }

    /// Narrow candidate event hashes using `eq_index` when possible.
    fn candidate_events(&self, pred: &Pred) -> Option<Vec<&EventHash>> {
        match pred {
            Pred::Eq { key, value } => {
                let keys = pred_value_index_keys(value);
                if keys.is_empty() {
                    return None;
                }
                let mut out = Vec::new();
                for val_str in keys {
                    if let Some(v) = self.eq_index.get(&(key.clone(), val_str)) {
                        out.extend(v.iter());
                    }
                }
                Some(out)
            }
            Pred::And(preds) => {
                let mut best: Option<Vec<&EventHash>> = None;
                for p in preds {
                    if let Some(cands) = self.candidate_events(p)
                        && best.as_ref().is_none_or(|b| cands.len() < b.len())
                    {
                        best = Some(cands);
                    }
                }
                best
            }
            _ => None,
        }
    }

    fn edge_matches_scope(edge: &Edge, scope: EdgeScope) -> bool {
        match scope {
            EdgeScope::Tip => edge.from_is_tip,
            EdgeScope::All => true,
        }
    }
}

fn pred_value_index_keys(pv: &PredValue) -> Vec<String> {
    match pv {
        PredValue::String(s) | PredValue::Ref(s) => {
            let mut keys = vec![s.clone()];
            // A string operand compared against a declared Time key matches its
            // canonical UTC instant in `eq_index`.
            if let Ok(ts) = s.trim().parse::<jiff::Timestamp>() {
                let canon = ts.to_string();
                if canon != *s {
                    keys.push(canon);
                }
            }
            keys
        }
        PredValue::Time(s) => {
            let mut keys = vec![s.clone()];
            if let Ok(ts) = s.trim().parse::<jiff::Timestamp>() {
                let canon = ts.to_string();
                if canon != *s {
                    keys.push(canon);
                }
            }
            keys
        }
        PredValue::Int(n) => vec![n.to_string()],
        PredValue::Bool(b) => vec![if *b { "true" } else { "false" }.to_owned()],
    }
}

fn index_typed_value(
    key: &str,
    tv: &TypedValue,
    eh: &EventHash,
    eq_index: &mut HashMap<(String, String), Vec<EventHash>>,
) {
    match tv {
        TypedValue::String(s) | TypedValue::Ref(s) => {
            eq_index
                .entry((key.to_owned(), s.clone()))
                .or_default()
                .push(eh.clone());
        }
        TypedValue::Time { canonical, .. } => {
            eq_index
                .entry((key.to_owned(), canonical.clone()))
                .or_default()
                .push(eh.clone());
        }
        TypedValue::Int(n) => {
            eq_index
                .entry((key.to_owned(), n.to_string()))
                .or_default()
                .push(eh.clone());
        }
        TypedValue::Bool(b) => {
            eq_index
                .entry((key.to_owned(), if *b { "true" } else { "false" }.to_owned()))
                .or_default()
                .push(eh.clone());
        }
        TypedValue::List(items) => {
            for item in items {
                index_typed_value(key, item, eh, eq_index);
            }
        }
        TypedValue::Links(items) => {
            for item in items {
                eq_index
                    .entry((key.to_owned(), item.target.clone()))
                    .or_default()
                    .push(eh.clone());
            }
        }
        TypedValue::ParseFallback(_) => {}
    }
}

impl IndexBackend for MemBackend {
    fn from_loaded(loaded: LoadedStore) -> Self {
        let mut events: HashMap<EventHash, IndexedEvent> =
            HashMap::with_capacity(loaded.events.len());
        let mut by_id: BTreeMap<KinoId, Vec<EventHash>> = BTreeMap::new();
        let mut tips_by_id: HashMap<KinoId, Vec<EventHash>> = HashMap::new();
        let mut births_by_id: HashMap<KinoId, Vec<EventHash>> = HashMap::new();
        let mut by_version: HashMap<VersionHash, Vec<EventHash>> = HashMap::new();
        let mut name_to_ids: HashMap<String, BTreeSet<KinoId>> = HashMap::new();
        let mut eq_index: HashMap<(String, String), Vec<EventHash>> = HashMap::new();

        for ev in loaded.events {
            let eh = ev.event_hash.clone();
            by_id.entry(ev.id.clone()).or_default().push(eh.clone());
            if ev.is_tip {
                tips_by_id
                    .entry(ev.id.clone())
                    .or_default()
                    .push(eh.clone());
                if let Some(name) = ev.metadata.get("name")
                    && !name.is_empty()
                {
                    name_to_ids
                        .entry(name.clone())
                        .or_default()
                        .insert(ev.id.clone());
                }
            }
            if ev.is_birth {
                births_by_id
                    .entry(ev.id.clone())
                    .or_default()
                    .push(eh.clone());
            }
            by_version
                .entry(ev.version.clone())
                .or_default()
                .push(eh.clone());
            if let Some(tm) = loaded.typed_meta.get(&eh) {
                for (k, tv) in tm {
                    index_typed_value(k, tv, &eh, &mut eq_index);
                }
            }
            events.insert(eh, ev);
        }

        // Sort tips newest first (by ts desc, then version asc, then event_hash asc).
        for tip_list in tips_by_id.values_mut() {
            tip_list.sort_by(|a, b| {
                let ea = events.get(a);
                let eb = events.get(b);
                match (ea, eb) {
                    (Some(ea), Some(eb)) => eb
                        .ts
                        .cmp(&ea.ts)
                        .then_with(|| ea.version.cmp(&eb.version))
                        .then_with(|| a.cmp(b)),
                    _ => a.cmp(b),
                }
            });
        }

        let content_edges = OnceLock::new();
        if let Some(initial) = loaded.initial_content_edges {
            let _ = content_edges.set(ContentEdgeMaps::from_data(initial));
        }

        let mut backend = Self {
            kinora_root: loaded.kinora_root,
            events,
            typed_meta: loaded.typed_meta,
            by_id,
            tips_by_id,
            births_by_id,
            by_version,
            name_to_ids,
            eq_index,
            out_edges: HashMap::new(),
            in_edges_id: HashMap::new(),
            in_edges_version: HashMap::new(),
            content_edges,
            root_meta: loaded.root_meta,
            diagnostics: loaded.diagnostics,
            query_diagnostics: Mutex::new(Vec::new()),
            missing_blobs: loaded.missing_blobs,
        };
        backend.index_edges(loaded.edges);
        backend
    }

    fn ensure_content_refs(&self) -> Result<(), IndexError> {
        if self.content_edges.get().is_some() {
            return Ok(());
        }
        let all: Vec<IndexedEvent> = self.events.values().cloned().collect();
        let known_ids: HashSet<KinoId> = self.by_id.keys().cloned().collect();
        let mut diags = Vec::new();
        let (edges, missing) =
            extract_content_edges(&self.kinora_root, &all, &known_ids, &mut diags)?;
        let _ = self.content_edges.set(ContentEdgeMaps::from_data(ContentEdgesData {
            edges,
            diagnostics: diags,
            missing_blobs: missing,
        }));
        Ok(())
    }

    fn content_refs_loaded(&self) -> bool {
        self.content_edges.get().is_some()
    }

    fn event(&self, event_hash: &str) -> Option<&IndexedEvent> {
        self.events.get(event_hash)
    }

    fn all_events(&self) -> Vec<&IndexedEvent> {
        self.events.values().collect()
    }

    fn birth(&self, id: &str) -> Vec<&IndexedEvent> {
        self.births_by_id
            .get(id)
            .map(|hashes| hashes.iter().filter_map(|h| self.events.get(h)).collect())
            .unwrap_or_default()
    }

    fn versions(&self, id: &str) -> Vec<&IndexedEvent> {
        self.by_id
            .get(id)
            .map(|hashes| hashes.iter().filter_map(|h| self.events.get(h)).collect())
            .unwrap_or_default()
    }

    fn version(&self, id: &str, version_hash: &str) -> Vec<&IndexedEvent> {
        self.by_version
            .get(version_hash)
            .map(|hashes| {
                hashes
                    .iter()
                    .filter_map(|h| self.events.get(h))
                    .filter(|e| e.id == id)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn tips(&self, id: &str) -> Vec<&IndexedEvent> {
        self.tips_by_id
            .get(id)
            .map(|hashes| hashes.iter().filter_map(|h| self.events.get(h)).collect())
            .unwrap_or_default()
    }

    fn contains_id(&self, id: &str) -> bool {
        self.by_id.contains_key(id)
    }

    fn contains_version(&self, version_hash: &str) -> bool {
        self.by_version.contains_key(version_hash)
    }

    fn id_prefix(&self, prefix: &str) -> Vec<KinoId> {
        if prefix.is_empty() {
            return Vec::new();
        }
        self.by_id
            .range(prefix.to_owned()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone())
            .collect()
    }

    fn identity_count(&self) -> usize {
        self.by_id.len()
    }

    fn event_count(&self) -> usize {
        self.events.len()
    }

    fn query(&self, pred: &Pred, scope: PredScope) -> Vec<PredMatch> {
        if let Some(cands) = self.candidate_events(pred) {
            let mut matched_by_id: BTreeMap<KinoId, Vec<EventHash>> = BTreeMap::new();
            for eh in cands {
                let Some(ev) = self.events.get(eh) else {
                    continue;
                };
                let in_scope = match scope {
                    PredScope::Tip => ev.is_tip,
                    PredScope::Birth => ev.is_birth,
                    PredScope::Any => true,
                };
                if !in_scope {
                    continue;
                }
                if let Some(tm) = self.typed_meta.get(eh)
                    && eval_pred(pred, tm)
                {
                    let list = matched_by_id.entry(ev.id.clone()).or_default();
                    if !list.contains(eh) {
                        list.push(eh.clone());
                    }
                }
            }
            return matched_by_id
                .into_iter()
                .map(|(id, matched_events)| PredMatch { id, matched_events })
                .collect();
        }

        let mut out = Vec::new();
        for id in self.by_id.keys() {
            let matched_events = self.eval_node_pred(id, pred, scope);
            if !matched_events.is_empty() {
                out.push(PredMatch {
                    id: id.clone(),
                    matched_events,
                });
            }
        }
        out
    }

    fn edges_from(
        &self,
        id: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
        scope: EdgeScope,
    ) -> Vec<&Edge> {
        let mut out = Vec::new();
        if source != Some(EdgeSource::Content)
            && let Some(edges) = self.out_edges.get(id)
        {
            out.extend(
                edges
                    .iter()
                    .filter(|e| Self::edge_matches_scope(e, scope))
                    .filter(|e| source.is_none_or(|s| e.source == s))
                    .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
            );
        }
        if matches!(source, None | Some(EdgeSource::Content)) {
            let cmap = self.get_or_load_content_edges();
            if let Some(edges) = cmap.out_edges.get(id) {
                out.extend(
                    edges
                        .iter()
                        .filter(|e| Self::edge_matches_scope(e, scope))
                        .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
                );
            }
        }
        out
    }

    fn edges_to(
        &self,
        target: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
        scope: EdgeScope,
    ) -> Vec<&Edge> {
        let mut out = Vec::new();
        match source {
            Some(EdgeSource::Parent) => {
                if let Some(edges) = self.in_edges_version.get(target) {
                    out.extend(
                        edges
                            .iter()
                            .filter(|e| Self::edge_matches_scope(e, scope))
                            .filter(|e| e.source == EdgeSource::Parent)
                            .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
                    );
                }
            }
            Some(EdgeSource::Content) => {
                let cmap = self.get_or_load_content_edges();
                if let Some(edges) = cmap.in_edges.get(target) {
                    out.extend(
                        edges
                            .iter()
                            .filter(|e| Self::edge_matches_scope(e, scope))
                            .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
                    );
                }
            }
            Some(s) => {
                if let Some(edges) = self.in_edges_id.get(target) {
                    out.extend(
                        edges
                            .iter()
                            .filter(|e| Self::edge_matches_scope(e, scope))
                            .filter(|e| e.source == s)
                            .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
                    );
                }
            }
            None => {
                if let Some(edges) = self.in_edges_id.get(target) {
                    out.extend(
                        edges
                            .iter()
                            .filter(|e| Self::edge_matches_scope(e, scope))
                            .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
                    );
                }
                if let Some(edges) = self.in_edges_version.get(target) {
                    out.extend(
                        edges
                            .iter()
                            .filter(|e| Self::edge_matches_scope(e, scope))
                            .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
                    );
                }
                let cmap = self.get_or_load_content_edges();
                if let Some(edges) = cmap.in_edges.get(target) {
                    out.extend(
                        edges
                            .iter()
                            .filter(|e| Self::edge_matches_scope(e, scope))
                            .filter(|e| edge_type.is_none_or(|t| e.edge_type == t)),
                    );
                }
            }
        }
        out
    }

    fn name_to_ids(&self, name: &str) -> Vec<KinoId> {
        self.name_to_ids
            .get(name)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn latest_per_subject(
        &self,
        subject_key: &str,
        subjects: &[&str],
        where_pred: Option<&Pred>,
    ) -> BTreeMap<KinoId, Vec<KinoId>> {
        let mut out: BTreeMap<KinoId, Vec<KinoId>> = BTreeMap::new();
        for &subject in subjects {
            // 1. Gather all candidate record identities whose tip matches
            //    `subject_key == subject` AND `where_pred`.
            let mut candidates: BTreeSet<KinoId> = BTreeSet::new();
            let mut candidate_tip_versions: HashMap<KinoId, HashSet<VersionHash>> = HashMap::new();
            if let Some(cands) = self.eq_index.get(&(subject_key.to_owned(), subject.to_owned())) {
                for eh in cands {
                    let Some(ev) = self.events.get(eh) else {
                        continue;
                    };
                    if !ev.is_tip {
                        continue;
                    }
                    if let Some(pred) = where_pred
                        && !self
                            .typed_meta
                            .get(eh)
                            .is_some_and(|tm| eval_pred(pred, tm))
                    {
                        continue;
                    }
                    candidates.insert(ev.id.clone());
                    candidate_tip_versions
                        .entry(ev.id.clone())
                        .or_default()
                        .insert(ev.version.clone());
                }
            }
            if candidates.is_empty() {
                continue;
            }

            // 2. Count only `supersedes` edges whose `from_version` is a matching
            //    tip of a SAME-SUBJECT candidate. Foreign-subject `supersedes`
            //    edges are ignored and reported as diagnostics.
            let mut superseded: HashSet<KinoId> = HashSet::new();
            let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();

            for cand_id in &candidates {
                if let Some(edges) = self.in_edges_id.get(cand_id) {
                    for edge in edges {
                        if edge.source != EdgeSource::Metadata
                            || edge.edge_type != "supersedes"
                            || !edge.from_is_tip
                        {
                            continue;
                        }
                        let valid_same_subject = candidate_tip_versions
                            .get(&edge.from_id)
                            .is_some_and(|vers| vers.contains(&edge.from_version));
                        if valid_same_subject {
                            superseded.insert(cand_id.clone());
                            adj.entry(edge.from_id.as_str())
                                .or_default()
                                .push(cand_id.as_str());
                        } else {
                            self.record_query_diagnostic(Diagnostic::ForeignSupersedes {
                                from_id: edge.from_id.clone(),
                                target_id: cand_id.clone(),
                                subject: subject.to_owned(),
                            });
                        }
                    }
                }
            }

            // Detect any cycle in the same-subject supersedes graph.
            let cycle_members = find_cycle_members(&candidates, &adj);
            if !cycle_members.is_empty() {
                self.record_query_diagnostic(Diagnostic::SupersedesCycle {
                    subject: subject.to_owned(),
                    members: cycle_members.clone(),
                });
            }

            let mut latest: Vec<KinoId> = candidates
                .iter()
                .filter(|id| !superseded.contains(*id))
                .cloned()
                .collect();

            // If every candidate was superseded (pure cycle), surface the cycle
            // members so `latest_one` reports `Contested` rather than `None`.
            if latest.is_empty() && !cycle_members.is_empty() {
                latest = cycle_members;
            }

            if !latest.is_empty() {
                out.insert(subject.to_owned(), latest);
            }
        }
        out
    }

    fn latest_one(
        &self,
        subject_key: &str,
        subject: &str,
        where_pred: Option<&Pred>,
    ) -> LatestOne {
        let mut map = self.latest_per_subject(subject_key, &[subject], where_pred);
        match map.remove(subject) {
            None => LatestOne::None,
            Some(mut list) if list.len() == 1 => match list.pop() {
                Some(id) => LatestOne::One(id),
                None => LatestOne::None,
            },
            Some(list) if list.is_empty() => LatestOne::None,
            Some(list) => LatestOne::Contested(list),
        }
    }

    fn walk(&self, walk: &Walk) -> WalkResult {
        let mut visited: HashSet<KinoId> = HashSet::new();
        let mut queue: VecDeque<(KinoId, usize)> = VecDeque::new();
        let mut nodes: Vec<PredMatch> = Vec::new();

        for seed in &walk.seeds {
            if visited.insert(seed.clone()) {
                queue.push_back((seed.clone(), 0));
            }
        }

        while let Some((node_id, depth)) = queue.pop_front() {
            let matched_events = match &walk.node_where {
                Some(pred) => self.eval_node_pred(&node_id, pred, walk.scope),
                None => self.events_for_scope(&node_id, walk.scope).to_vec(),
            };
            if walk.node_where.is_some() && matched_events.is_empty() {
                continue;
            }
            nodes.push(PredMatch {
                id: node_id.clone(),
                matched_events,
            });

            if let Some(stop_pred) = &walk.stop.stop_at
                && !self.eval_node_pred(&node_id, stop_pred, walk.scope).is_empty()
            {
                continue;
            }
            if walk.stop.max_depth.is_some_and(|max| depth >= max) {
                continue;
            }

            let mut neighbors: Vec<KinoId> = Vec::new();
            for we in &walk.edges {
                if matches!(we.direction, Direction::Outgoing | Direction::Both) {
                    for edge in self.edges_from(
                        &node_id,
                        Some(we.source),
                        Some(&we.edge_type),
                        walk.edge_scope,
                    ) {
                        match &edge.target {
                            EdgeTarget::Identity(id) => neighbors.push(id.clone()),
                            EdgeTarget::Version(ver) => {
                                if let Some(ev_hashes) = self.by_version.get(ver) {
                                    for eh in ev_hashes {
                                        if let Some(ev) = self.events.get(eh) {
                                            neighbors.push(ev.id.clone());
                                        }
                                    }
                                }
                            }
                            EdgeTarget::Unresolved(_) => {}
                        }
                    }
                }
                if matches!(we.direction, Direction::Incoming | Direction::Both) {
                    if we.source == EdgeSource::Parent {
                        // Parent edges target versions; check incoming parent edges
                        // for every version belonging to `node_id`.
                        if let Some(ev_hashes) = self.by_id.get(&node_id) {
                            let mut seen_vers: HashSet<&str> = HashSet::new();
                            for eh in ev_hashes {
                                if let Some(ev) = self.events.get(eh)
                                    && seen_vers.insert(ev.version.as_str())
                                {
                                    for edge in self.edges_to(
                                        &ev.version,
                                        Some(EdgeSource::Parent),
                                        Some(&we.edge_type),
                                        walk.edge_scope,
                                    ) {
                                        neighbors.push(edge.from_id.clone());
                                    }
                                }
                            }
                        }
                    } else {
                        for edge in self.edges_to(
                            &node_id,
                            Some(we.source),
                            Some(&we.edge_type),
                            walk.edge_scope,
                        ) {
                            neighbors.push(edge.from_id.clone());
                        }
                    }
                }
            }
            for next in neighbors {
                if visited.insert(next.clone()) {
                    queue.push_back((next, depth + 1));
                }
            }
        }

        WalkResult { nodes }
    }

    fn root_metadata(&self) -> &RootMetadata {
        &self.root_meta
    }

    fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut out = self.diagnostics.clone();
        if let Some(cmap) = self.content_edges.get() {
            out.extend(cmap.diagnostics.iter().cloned());
        }
        let guard = self
            .query_diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        out.extend(guard.iter().cloned());
        out
    }

    fn missing_blobs(&self) -> Vec<VersionHash> {
        let mut out = self.missing_blobs.clone();
        if let Some(cmap) = self.content_edges.get() {
            out.extend(cmap.missing_blobs.iter().cloned());
        }
        out
    }
}

/// Find all nodes in `candidates` that participate in a directed cycle in `adj`.
fn find_cycle_members(
    candidates: &BTreeSet<KinoId>,
    adj: &HashMap<&str, Vec<&str>>,
) -> Vec<KinoId> {
    // A node `u` is on a cycle iff `u` can reach itself via >= 1 step in `adj`.
    let mut members = Vec::new();
    for start in candidates {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut stack: Vec<&str> = adj
            .get(start.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .to_vec();
        while let Some(cur) = stack.pop() {
            if cur == start.as_str() {
                members.push(start.clone());
                break;
            }
            if seen.insert(cur)
                && let Some(nexts) = adj.get(cur)
            {
                stack.extend(nexts.iter().copied());
            }
        }
    }
    members
}

/// Derived, rebuildable index over one `.kinora/` store.
pub struct Index<B: IndexBackend = MemBackend> {
    kinora_root: PathBuf,
    options: IndexOptions,
    fingerprint: StoreFingerprint,
    backend: B,
}

impl Index<MemBackend> {
    /// Load a fresh in-memory index from `kinora_root` (the `.kinora` directory).
    pub fn load(
        kinora_root: impl Into<PathBuf>,
        options: IndexOptions,
    ) -> Result<Self, IndexError> {
        Self::load_with_backend(kinora_root, options)
    }
}

impl<B: IndexBackend> Index<B> {
    pub fn load_with_backend(
        kinora_root: impl Into<PathBuf>,
        options: IndexOptions,
    ) -> Result<Self, IndexError> {
        let kinora_root = kinora_root.into();
        let fingerprint = StoreFingerprint::compute(&kinora_root)?;
        let loaded = load_store(&kinora_root, &options)?;
        let backend = B::from_loaded(loaded);
        Ok(Self {
            kinora_root,
            options,
            fingerprint,
            backend,
        })
    }

    pub fn kinora_root(&self) -> &Path {
        &self.kinora_root
    }

    pub fn fingerprint(&self) -> StoreFingerprint {
        self.fingerprint
    }

    /// True if any root had `MissingVersions` or any referenced blob was missing.
    pub fn is_incomplete(&self) -> bool {
        !self.backend.missing_blobs().is_empty()
            || !self.backend.root_metadata().incomplete_roots.is_empty()
    }

    /// Check whether this index matches a precomputed `StoreFingerprint` and
    /// whether any previously-missing blob has since appeared on disk.
    /// Useful when callers compute `StoreFingerprint::compute` outside a lock.
    pub fn matches_fingerprint(&self, current: StoreFingerprint) -> bool {
        if current != self.fingerprint {
            return false;
        }
        for hex in self.backend.missing_blobs() {
            if let Ok(hash) = Hash::from_str(&hex)
                && find_blob_path(&self.kinora_root, &hash).is_some()
            {
                return false;
            }
        }
        true
    }

    /// Check whether this index still matches the on-disk store.
    /// Returns `false` if the fingerprint changed OR if any previously-missing
    /// blob has since appeared on disk.
    pub fn is_fresh(&self) -> Result<bool, IndexError> {
        let current = StoreFingerprint::compute(&self.kinora_root)?;
        Ok(self.matches_fingerprint(current))
    }

    /// Re-check freshness and rebuild in place if stale. Returns `true` if rebuilt.
    pub fn refresh_if_stale(&mut self) -> Result<bool, IndexError> {
        if self.is_fresh()? {
            return Ok(false);
        }
        let fresh = Self::load_with_backend(self.kinora_root.clone(), self.options.clone())?;
        *self = fresh;
        Ok(true)
    }

    /// Explicitly preload tip-only `kino://` content edges. No-op if already loaded.
    /// (Queries over `EdgeSource::Content` or `source = None` also load them
    /// lazily via `OnceLock`.)
    pub fn ensure_content_refs(&self) -> Result<(), IndexError> {
        self.backend.ensure_content_refs()
    }

    pub fn content_refs_loaded(&self) -> bool {
        self.backend.content_refs_loaded()
    }

    // Delegated query & accessor API

    pub fn event(&self, event_hash: &str) -> Option<&IndexedEvent> {
        self.backend.event(event_hash)
    }

    pub fn all_events(&self) -> Vec<&IndexedEvent> {
        self.backend.all_events()
    }

    pub fn birth(&self, id: &str) -> Vec<&IndexedEvent> {
        self.backend.birth(id)
    }

    pub fn versions(&self, id: &str) -> Vec<&IndexedEvent> {
        self.backend.versions(id)
    }

    pub fn version(&self, id: &str, version_hash: &str) -> Vec<&IndexedEvent> {
        self.backend.version(id, version_hash)
    }

    pub fn tips(&self, id: &str) -> Vec<&IndexedEvent> {
        self.backend.tips(id)
    }

    pub fn contains_id(&self, id: &str) -> bool {
        self.backend.contains_id(id)
    }

    pub fn contains_version(&self, version_hash: &str) -> bool {
        self.backend.contains_version(version_hash)
    }

    pub fn id_prefix(&self, prefix: &str) -> Vec<KinoId> {
        self.backend.id_prefix(prefix)
    }

    pub fn identity_count(&self) -> usize {
        self.backend.identity_count()
    }

    pub fn event_count(&self) -> usize {
        self.backend.event_count()
    }

    pub fn query(&self, pred: &Pred, scope: PredScope) -> Vec<PredMatch> {
        self.backend.query(pred, scope)
    }

    /// Outgoing edges from `id` (defaults to `EdgeScope::Tip`: edges whose
    /// `from_version` is an unsuperseded tip of `id`).
    pub fn edges_from(
        &self,
        id: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
    ) -> Vec<&Edge> {
        self.backend
            .edges_from(id, source, edge_type, EdgeScope::Tip)
    }

    /// Outgoing edges from `id` with explicit `EdgeScope` (`Tip` or `All`).
    pub fn edges_from_with_scope(
        &self,
        id: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
        scope: EdgeScope,
    ) -> Vec<&Edge> {
        self.backend.edges_from(id, source, edge_type, scope)
    }

    /// Incoming edges targeting `target` (defaults to `EdgeScope::Tip`).
    pub fn edges_to(
        &self,
        target: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
    ) -> Vec<&Edge> {
        self.backend
            .edges_to(target, source, edge_type, EdgeScope::Tip)
    }

    /// Incoming edges targeting `target` with explicit `EdgeScope` (`Tip` or `All`).
    pub fn edges_to_with_scope(
        &self,
        target: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
        scope: EdgeScope,
    ) -> Vec<&Edge> {
        self.backend.edges_to(target, source, edge_type, scope)
    }

    pub fn name_to_ids(&self, name: &str) -> Vec<KinoId> {
        self.backend.name_to_ids(name)
    }

    pub fn latest_per_subject(
        &self,
        subject_key: &str,
        subjects: &[&str],
        where_pred: Option<&Pred>,
    ) -> BTreeMap<KinoId, Vec<KinoId>> {
        self.backend
            .latest_per_subject(subject_key, subjects, where_pred)
    }

    pub fn latest_one(
        &self,
        subject_key: &str,
        subject: &str,
        where_pred: Option<&Pred>,
    ) -> LatestOne {
        self.backend.latest_one(subject_key, subject, where_pred)
    }

    pub fn walk(&self, walk: &Walk) -> WalkResult {
        self.backend.walk(walk)
    }

    pub fn root_metadata(&self) -> &RootMetadata {
        self.backend.root_metadata()
    }

    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.backend.diagnostics()
    }
}
