use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use kinora::hash::Hash;
use kinora::paths::find_blob_path;

use crate::fingerprint::StoreFingerprint;
use crate::load::{extract_content_edges, load_store, LoadedStore};
use crate::pred::{eval_pred, Pred, PredMatch, PredScope, PredValue};
use crate::types::{
    Diagnostic, Edge, EdgeSource, EventHash, IndexError, IndexOptions, IndexedEvent, KinoId,
    LatestOne, RootMetadata, TypedValue, VersionHash,
};
use crate::walk::{Direction, Walk, WalkResult};

/// Pluggable backend trait for `kinora-index`.
pub trait IndexBackend {
    fn from_loaded(loaded: LoadedStore) -> Self;
    fn add_content_edges(&mut self, edges: Vec<Edge>);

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
    ) -> Vec<&Edge>;
    fn edges_to(
        &self,
        target: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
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

    // Root metadata & diagnostics
    fn root_metadata(&self) -> &RootMetadata;
    fn diagnostics(&self) -> &[Diagnostic];
    fn add_diagnostics(&mut self, diags: Vec<Diagnostic>);
    fn known_ids(&self) -> HashSet<KinoId>;
}

/// Default in-memory Rust-maps backend.
pub struct MemBackend {
    events: HashMap<EventHash, IndexedEvent>,
    typed_meta: HashMap<EventHash, BTreeMap<String, TypedValue>>,
    by_id: BTreeMap<KinoId, Vec<EventHash>>,
    tips_by_id: HashMap<KinoId, Vec<EventHash>>,
    births_by_id: HashMap<KinoId, Vec<EventHash>>,
    by_version: HashMap<VersionHash, Vec<EventHash>>,
    name_to_ids: HashMap<String, BTreeSet<KinoId>>,
    /// Inverted index for fast exact-match predicates: `(key, raw_or_elem_value) -> event_hashes`.
    eq_index: HashMap<(String, String), Vec<EventHash>>,
    out_edges: HashMap<KinoId, Vec<Edge>>,
    in_edges: HashMap<String, Vec<Edge>>,
    root_meta: RootMetadata,
    diagnostics: Vec<Diagnostic>,
}

impl MemBackend {
    fn index_edges(&mut self, edges: Vec<Edge>) {
        for edge in edges {
            let target_key = edge.target.as_str().to_owned();
            self.out_edges
                .entry(edge.from_id.clone())
                .or_default()
                .push(edge.clone());
            self.in_edges.entry(target_key).or_default().push(edge);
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
                let val_str = pred_value_index_key(value)?;
                Some(
                    self.eq_index
                        .get(&(key.clone(), val_str))
                        .map(|v| v.iter().collect())
                        .unwrap_or_default(),
                )
            }
            Pred::And(preds) => {
                // Pick the smallest indexed conjunct as the candidate set.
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

    fn is_superseded_record(&self, record_id: &str) -> bool {
        self.in_edges.get(record_id).is_some_and(|edges| {
            edges
                .iter()
                .any(|e| e.source == EdgeSource::Metadata && e.edge_type == "supersedes")
        })
    }
}

fn pred_value_index_key(pv: &PredValue) -> Option<String> {
    match pv {
        PredValue::String(s) | PredValue::Time(s) | PredValue::Ref(s) => Some(s.clone()),
        PredValue::Int(n) => Some(n.to_string()),
        PredValue::Bool(b) => Some(if *b { "true" } else { "false" }.to_owned()),
    }
}

fn index_typed_value(
    key: &str,
    tv: &TypedValue,
    eh: &EventHash,
    eq_index: &mut HashMap<(String, String), Vec<EventHash>>,
) {
    match tv {
        TypedValue::String(s) | TypedValue::Time(s) | TypedValue::Ref(s) => {
            eq_index
                .entry((key.to_owned(), s.clone()))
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

        let mut backend = Self {
            events,
            typed_meta: loaded.typed_meta,
            by_id,
            tips_by_id,
            births_by_id,
            by_version,
            name_to_ids,
            eq_index,
            out_edges: HashMap::new(),
            in_edges: HashMap::new(),
            root_meta: loaded.root_meta,
            diagnostics: loaded.diagnostics,
        };
        backend.index_edges(loaded.edges);
        backend
    }

    fn add_content_edges(&mut self, edges: Vec<Edge>) {
        self.index_edges(edges);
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
    ) -> Vec<&Edge> {
        self.out_edges
            .get(id)
            .map(|edges| {
                edges
                    .iter()
                    .filter(|e| source.is_none_or(|s| e.source == s))
                    .filter(|e| edge_type.is_none_or(|t| e.edge_type == t))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn edges_to(
        &self,
        target: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
    ) -> Vec<&Edge> {
        self.in_edges
            .get(target)
            .map(|edges| {
                edges
                    .iter()
                    .filter(|e| source.is_none_or(|s| e.source == s))
                    .filter(|e| edge_type.is_none_or(|t| e.edge_type == t))
                    .collect()
            })
            .unwrap_or_default()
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
            let mut records: BTreeSet<KinoId> = BTreeSet::new();
            // Use eq_index for O(k) lookup of records targeting this subject.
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
                    if !self.is_superseded_record(&ev.id) {
                        records.insert(ev.id.clone());
                    }
                }
            }
            if !records.is_empty() {
                out.insert(subject.to_owned(), records.into_iter().collect());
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
                    for edge in self.edges_from(&node_id, Some(we.source), Some(&we.edge_type)) {
                        neighbors.push(edge.target.as_str().to_owned());
                    }
                }
                if matches!(we.direction, Direction::Incoming | Direction::Both) {
                    for edge in self.edges_to(&node_id, Some(we.source), Some(&we.edge_type)) {
                        neighbors.push(edge.from_id.clone());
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

    fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    fn add_diagnostics(&mut self, diags: Vec<Diagnostic>) {
        self.diagnostics.extend(diags);
    }

    fn known_ids(&self) -> HashSet<KinoId> {
        self.by_id.keys().cloned().collect()
    }
}

/// Derived, rebuildable index over one `.kinora/` store.
pub struct Index<B: IndexBackend = MemBackend> {
    kinora_root: PathBuf,
    options: IndexOptions,
    fingerprint: StoreFingerprint,
    backend: B,
    missing_blobs: Vec<VersionHash>,
    content_refs_loaded: bool,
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
        let missing_blobs = loaded.missing_blobs.clone();
        let content_refs_loaded = loaded.content_refs_loaded;
        let backend = B::from_loaded(loaded);
        Ok(Self {
            kinora_root,
            options,
            fingerprint,
            backend,
            missing_blobs,
            content_refs_loaded,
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
        !self.missing_blobs.is_empty() || !self.backend.root_metadata().incomplete_roots.is_empty()
    }

    /// Check whether this index still matches the on-disk store.
    /// Returns `false` if the fingerprint changed OR if any previously-missing
    /// blob has since appeared on disk.
    pub fn is_fresh(&self) -> Result<bool, IndexError> {
        if StoreFingerprint::compute(&self.kinora_root)? != self.fingerprint {
            return Ok(false);
        }
        for hex in &self.missing_blobs {
            if let Ok(hash) = Hash::from_str(hex)
                && find_blob_path(&self.kinora_root, &hash).is_some()
            {
                return Ok(false);
            }
        }
        Ok(true)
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

    /// Lazily load tip-only `kino://` content edges if they were not loaded
    /// during initial build. No-op if already loaded.
    pub fn ensure_content_refs(&mut self) -> Result<(), IndexError> {
        if self.content_refs_loaded {
            return Ok(());
        }
        let all: Vec<IndexedEvent> = self.backend.all_events().into_iter().cloned().collect();
        let known_ids = self.backend.known_ids();
        let mut diags = Vec::new();
        let (edges, missing) =
            extract_content_edges(&self.kinora_root, &all, &known_ids, &mut diags)?;
        self.backend.add_content_edges(edges);
        self.backend.add_diagnostics(diags);
        self.missing_blobs.extend(missing);
        self.content_refs_loaded = true;
        Ok(())
    }

    pub fn content_refs_loaded(&self) -> bool {
        self.content_refs_loaded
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

    pub fn edges_from(
        &self,
        id: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
    ) -> Vec<&Edge> {
        self.backend.edges_from(id, source, edge_type)
    }

    pub fn edges_to(
        &self,
        target: &str,
        source: Option<EdgeSource>,
        edge_type: Option<&str>,
    ) -> Vec<&Edge> {
        self.backend.edges_to(target, source, edge_type)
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

    pub fn diagnostics(&self) -> &[Diagnostic] {
        self.backend.diagnostics()
    }
}
