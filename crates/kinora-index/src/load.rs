use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use kinora::event::Event;
use kinora::hash::Hash;
use kinora::kinograph::Kinograph;
use kinora::ledger::Ledger;
use kinora::root::RootKinograph;
use kinora::roots::{fold_heads, root_heads, root_names, RootHistory, RootsError};
use kinora::schema::{SchemaDoc, SCHEMA_KIND};
use kinora::store::{ContentStore, StoreError};

use crate::parse::{effective_key_type, extract_kino_urls, parse_metadata_value};
use crate::types::{
    Diagnostic, Edge, EdgeSource, EdgeTarget, EventHash, IndexError, IndexOptions, IndexedEvent,
    KeyType, KinoId, RootMetadata, TypedValue, VersionHash,
};

/// Preloaded or lazily-computed content (`kino://`) edge state.
#[derive(Debug, Default)]
pub struct ContentEdgesData {
    pub edges: Vec<Edge>,
    pub diagnostics: Vec<Diagnostic>,
    pub missing_blobs: Vec<VersionHash>,
}

/// Intermediate loaded representation passed to a backend for indexing.
pub struct LoadedStore {
    pub kinora_root: PathBuf,
    pub events: Vec<IndexedEvent>,
    pub typed_meta: HashMap<EventHash, BTreeMap<String, TypedValue>>,
    pub edges: Vec<Edge>,
    pub root_meta: RootMetadata,
    pub diagnostics: Vec<Diagnostic>,
    pub missing_blobs: Vec<VersionHash>,
    /// `Some` when `options.index_content_refs` was `true`; `None` when deferred
    /// to lazy `OnceLock` loading on first content-edge query.
    pub initial_content_edges: Option<ContentEdgesData>,
}

/// Load a store directly from `Ledger` + `kinora::roots::*`, preserving every
/// staged event (keyed by `event_hash`), root ownership, `fold_heads` disputes,
/// and non-fatal diagnostics.
pub fn load_store(kinora_root: &Path, options: &IndexOptions) -> Result<LoadedStore, IndexError> {
    let ledger = Ledger::new(kinora_root);
    let store = ContentStore::new(kinora_root);

    let mut seen_event_hashes: HashSet<EventHash> = HashSet::new();
    let mut raw_events: Vec<(EventHash, Event)> = Vec::new();
    let mut staged_pairs: HashSet<(KinoId, VersionHash)> = HashSet::new();

    // 1. Read all staged store events, deduped by event_hash (preserving
    //    duplicate same-(id, hash) births with different metadata).
    for event in ledger.read_all_events()? {
        if !event.is_store_event() {
            continue;
        }
        let eh = event.event_hash()?.as_hex().to_owned();
        if !seen_event_hashes.insert(eh.clone()) {
            continue;
        }
        staged_pairs.insert((event.id.clone(), event.hash.clone()));
        raw_events.push((eh, event));
    }

    // 2. Walk committed roots directly via `kinora::roots::*`.
    let mut root_meta = RootMetadata::default();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut missing_blobs: Vec<VersionHash> = Vec::new();
    let mut synth_events: Vec<Event> = Vec::new();
    let mut synth_loc: HashMap<(KinoId, VersionHash), usize> = HashMap::new();

    for root_name in root_names(kinora_root)? {
        let heads = root_heads(kinora_root, &root_name)?;
        if heads.is_empty() {
            continue;
        }
        let mut kinographs: Vec<RootKinograph> = Vec::new();
        if heads.len() > 1 {
            match RootHistory::walk(kinora_root, &heads) {
                Ok(history) => {
                    let mut priors = Vec::with_capacity(heads.len());
                    for head in &heads {
                        match read_blob_opt(&store, head)? {
                            Some(bytes) => priors.push(RootKinograph::parse(&bytes)?),
                            None => {
                                let hex = head.as_hex().to_owned();
                                diagnostics.push(Diagnostic::MissingBlob {
                                    hash: hex.clone(),
                                    context: format!("root head of `{root_name}`"),
                                });
                                missing_blobs.push(hex);
                                root_meta.incomplete_roots.insert(root_name.clone());
                            }
                        }
                    }
                    let (folded, disputed) = fold_heads(&priors, &history);
                    for (kino_id, versions) in &disputed {
                        root_meta
                            .disputed
                            .insert((root_name.clone(), kino_id.clone()), versions.clone());
                    }
                    if let Some(f) = folded {
                        kinographs.push(f);
                    }
                    for mut prior in priors {
                        prior.entries.retain(|e| disputed.contains_key(&e.id));
                        if !prior.entries.is_empty() {
                            kinographs.push(prior);
                        }
                    }
                }
                Err(RootsError::MissingVersions { versions }) => {
                    // Record missing versions in both diagnostics and missing_blobs
                    // so `is_fresh()` flips false once they arrive, mark the root
                    // incomplete (disputes unknown), and fall back to unioning
                    // entries from every readable head so kinos held only by this
                    // root do not vanish and forks are not hidden.
                    missing_blobs.extend(versions.iter().cloned());
                    diagnostics.push(Diagnostic::MissingRootVersions {
                        root: root_name.clone(),
                        versions,
                    });
                    root_meta.incomplete_roots.insert(root_name.clone());
                    for head in &heads {
                        match read_blob_opt(&store, head)? {
                            Some(bytes) => kinographs.push(RootKinograph::parse(&bytes)?),
                            None => {
                                let hex = head.as_hex().to_owned();
                                diagnostics.push(Diagnostic::MissingBlob {
                                    hash: hex.clone(),
                                    context: format!("root head of `{root_name}`"),
                                });
                                missing_blobs.push(hex);
                            }
                        }
                    }
                }
                Err(other) => return Err(IndexError::Roots(other)),
            }
        } else if let Some(head) = heads.first() {
            match read_blob_opt(&store, head)? {
                Some(bytes) => kinographs.push(RootKinograph::parse(&bytes)?),
                None => {
                    let hex = head.as_hex().to_owned();
                    diagnostics.push(Diagnostic::MissingBlob {
                        hash: hex.clone(),
                        context: format!("root head of `{root_name}`"),
                    });
                    missing_blobs.push(hex);
                    root_meta.incomplete_roots.insert(root_name.clone());
                }
            }
        }

        for kg in kinographs {
            for re in kg.entries {
                root_meta
                    .owners
                    .entry(re.id.clone())
                    .or_default()
                    .insert(root_name.clone());
                let key = (re.id.clone(), re.version.clone());
                if staged_pairs.contains(&key) {
                    continue;
                }
                if let Some(&idx) = synth_loc.get(&key) {
                    let existing = &mut synth_events[idx];
                    for p in re.parents {
                        if !existing.parents.contains(&p) {
                            existing.parents.push(p);
                        }
                    }
                    continue;
                }
                let synth = Event::new_store(
                    re.kind,
                    re.id,
                    re.version,
                    re.parents,
                    re.head_ts,
                    String::new(),
                    String::new(),
                    re.metadata,
                );
                synth_loc.insert(key, synth_events.len());
                synth_events.push(synth);
            }
        }
    }

    for synth in synth_events {
        let eh = synth.event_hash()?.as_hex().to_owned();
        if seen_event_hashes.insert(eh.clone()) {
            raw_events.push((eh, synth));
        }
    }

    // 3. Compute per-identity tip status and known ids/versions.
    let mut referenced_by_id: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut known_ids: HashSet<KinoId> = HashSet::with_capacity(raw_events.len());
    let mut known_versions: HashSet<VersionHash> = HashSet::with_capacity(raw_events.len());

    for (_, ev) in &raw_events {
        known_ids.insert(ev.id.clone());
        known_versions.insert(ev.hash.clone());
        if !ev.parents.is_empty() {
            let entry = referenced_by_id.entry(ev.id.as_str()).or_default();
            for p in &ev.parents {
                entry.insert(p.as_str());
            }
        }
    }

    let mut events: Vec<IndexedEvent> = Vec::with_capacity(raw_events.len());
    for (event_hash, ev) in &raw_events {
        let is_birth = ev.is_birth();
        let is_tip = referenced_by_id
            .get(ev.id.as_str())
            .is_none_or(|refs| !refs.contains(ev.hash.as_str()));
        events.push(IndexedEvent {
            event_hash: event_hash.clone(),
            id: ev.id.clone(),
            version: ev.hash.clone(),
            kind: ev.kind.clone(),
            parents: ev.parents.clone(),
            ts: ev.ts.clone(),
            author: ev.author.clone(),
            provenance: ev.provenance.clone(),
            metadata: ev.metadata.clone(),
            is_birth,
            is_tip,
        });
    }

    // Pass 1: Read `kind == "schema"` tip kinos through the loaded root/staged
    // event set and assemble the active key-type map (with programmatic
    // `options.key_types` as fallback and schema kinos winning on overlap).
    let effective_key_types = resolve_schema_key_types(
        &store,
        &events,
        &options.key_types,
        &mut diagnostics,
        &mut missing_blobs,
    )?;

    // Pass 2: Parse typed metadata + eagerly extract Parent, Metadata, and Kinograph edges.
    let mut typed_meta: HashMap<EventHash, BTreeMap<String, TypedValue>> =
        HashMap::with_capacity(events.len());
    let mut edges: Vec<Edge> = Vec::new();

    for ev in &events {
        // Parent edges (target = Version or Unresolved).
        for p in &ev.parents {
            let target = if known_versions.contains(p) {
                EdgeTarget::Version(p.clone())
            } else {
                EdgeTarget::Unresolved(p.clone())
            };
            edges.push(Edge {
                from_id: ev.id.clone(),
                from_version: ev.version.clone(),
                from_is_tip: ev.is_tip,
                edge_type: "parent".to_owned(),
                target,
                to_version: None,
                source: EdgeSource::Parent,
            });
        }

        // Typed metadata + metadata ref edges.
        let mut parsed_map: BTreeMap<String, TypedValue> = BTreeMap::new();
        for (k, raw_v) in &ev.metadata {
            let ty = effective_key_type(k, &effective_key_types);
            if let Some(tv) =
                parse_metadata_value(&ev.event_hash, k, raw_v, ty, &mut diagnostics)
            {
                collect_metadata_edges(ev, k, &tv, &known_ids, &mut edges);
                parsed_map.insert(k.clone(), tv);
            }
        }
        typed_meta.insert(ev.event_hash.clone(), parsed_map);

        // Kinograph edges (eager across all kinograph events).
        if ev.kind == "kinograph"
            && let Ok(hash) = Hash::from_str(&ev.version)
        {
            match read_blob_opt(&store, &hash)? {
                Some(bytes) => match Kinograph::parse(&bytes) {
                    Ok(kg) => {
                        for entry in kg.entries {
                            let target = if known_ids.contains(&entry.id) {
                                EdgeTarget::Identity(entry.id)
                            } else {
                                EdgeTarget::Unresolved(entry.id)
                            };
                            let to_version = (!entry.pin.is_empty()).then_some(entry.pin);
                            edges.push(Edge {
                                from_id: ev.id.clone(),
                                from_version: ev.version.clone(),
                                from_is_tip: ev.is_tip,
                                edge_type: "entry".to_owned(),
                                target,
                                to_version,
                                source: EdgeSource::Kinograph,
                            });
                        }
                    }
                    Err(err) => {
                        diagnostics.push(Diagnostic::KinographParseError {
                            id: ev.id.clone(),
                            version: ev.version.clone(),
                            reason: err.to_string(),
                        });
                    }
                },
                None => {
                    diagnostics.push(Diagnostic::MissingBlob {
                        hash: ev.version.clone(),
                        context: format!("kinograph {}", ev.id),
                    });
                    missing_blobs.push(ev.version.clone());
                }
            }
        }
    }

    // 5. Optional eager content (`kino://`) edges from tip markdown blobs.
    let initial_content_edges = if options.index_content_refs {
        let mut c_diags = Vec::new();
        let (c_edges, c_missing) =
            extract_content_edges(kinora_root, &events, &known_ids, &mut c_diags)?;
        Some(ContentEdgesData {
            edges: c_edges,
            diagnostics: c_diags,
            missing_blobs: c_missing,
        })
    } else {
        None
    };

    Ok(LoadedStore {
        kinora_root: kinora_root.to_path_buf(),
        events,
        typed_meta,
        edges,
        root_meta,
        diagnostics,
        missing_blobs,
        initial_content_edges,
    })
}

/// Extract tip-only `kino://<64hex>` content edges from markdown blobs.
pub fn extract_content_edges(
    kinora_root: &Path,
    events: &[IndexedEvent],
    known_ids: &HashSet<KinoId>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(Vec<Edge>, Vec<VersionHash>), IndexError> {
    let store = ContentStore::new(kinora_root);
    let mut edges = Vec::new();
    let mut missing = Vec::new();
    let mut seen_tip_blobs: HashSet<(&str, &str)> = HashSet::new();

    for ev in events {
        if !ev.is_tip || ev.kind != "markdown" {
            continue;
        }
        if !seen_tip_blobs.insert((ev.id.as_str(), ev.version.as_str())) {
            continue;
        }
        let Ok(hash) = Hash::from_str(&ev.version) else {
            continue;
        };
        match read_blob_opt(&store, &hash)? {
            Some(bytes) => {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    let mut seen_targets: HashSet<String> = HashSet::new();
                    for target_id in extract_kino_urls(text) {
                        if !seen_targets.insert(target_id.clone()) {
                            continue;
                        }
                        let target = if known_ids.contains(&target_id) {
                            EdgeTarget::Identity(target_id)
                        } else {
                            EdgeTarget::Unresolved(target_id)
                        };
                        edges.push(Edge {
                            from_id: ev.id.clone(),
                            from_version: ev.version.clone(),
                            from_is_tip: true,
                            edge_type: "ref".to_owned(),
                            target,
                            to_version: None,
                            source: EdgeSource::Content,
                        });
                    }
                }
            }
            None => {
                diagnostics.push(Diagnostic::MissingBlob {
                    hash: ev.version.clone(),
                    context: format!("markdown tip {}", ev.id),
                });
                missing.push(ev.version.clone());
            }
        }
    }
    Ok((edges, missing))
}

fn collect_metadata_edges(
    ev: &IndexedEvent,
    key: &str,
    tv: &TypedValue,
    known_ids: &HashSet<KinoId>,
    edges: &mut Vec<Edge>,
) {
    match tv {
        TypedValue::Ref(id) => {
            let target = if known_ids.contains(id) {
                EdgeTarget::Identity(id.clone())
            } else {
                EdgeTarget::Unresolved(id.clone())
            };
            edges.push(Edge {
                from_id: ev.id.clone(),
                from_version: ev.version.clone(),
                from_is_tip: ev.is_tip,
                edge_type: key.to_owned(),
                target,
                to_version: None,
                source: EdgeSource::Metadata,
            });
        }
        TypedValue::List(items) => {
            for item in items {
                if let TypedValue::Ref(id) = item {
                    let target = if known_ids.contains(id) {
                        EdgeTarget::Identity(id.clone())
                    } else {
                        EdgeTarget::Unresolved(id.clone())
                    };
                    edges.push(Edge {
                        from_id: ev.id.clone(),
                        from_version: ev.version.clone(),
                        from_is_tip: ev.is_tip,
                        edge_type: key.to_owned(),
                        target,
                        to_version: None,
                        source: EdgeSource::Metadata,
                    });
                }
            }
        }
        TypedValue::Links(items) => {
            for item in items {
                let target = if known_ids.contains(&item.target) {
                    EdgeTarget::Identity(item.target.clone())
                } else {
                    EdgeTarget::Unresolved(item.target.clone())
                };
                edges.push(Edge {
                    from_id: ev.id.clone(),
                    from_version: ev.version.clone(),
                    from_is_tip: ev.is_tip,
                    edge_type: item.edge_type.clone(),
                    target,
                    to_version: None,
                    source: EdgeSource::Metadata,
                });
            }
        }
        _ => {}
    }
}

/// Pass 1 of index load: parse active `kind == "schema"` tip kinos and merge
/// with programmatic `IndexOptions::key_types` (schema kinos win on overlap;
/// conflicts fall back to `string` with a `Diagnostic::SchemaConflict`).
fn resolve_schema_key_types(
    store: &ContentStore,
    events: &[IndexedEvent],
    fallback_key_types: &BTreeMap<String, KeyType>,
    diagnostics: &mut Vec<Diagnostic>,
    missing_blobs: &mut Vec<VersionHash>,
) -> Result<BTreeMap<String, KeyType>, IndexError> {
    type SchemaTip = (KinoId, VersionHash, BTreeMap<String, KeyType>);
    // Deduplicate tips by `(id, version)` in case duplicate staged births exist.
    let mut seen_tips: HashSet<(&str, &str)> = HashSet::new();
    // `namespace -> Vec<SchemaTip>`
    let mut by_namespace: BTreeMap<String, Vec<SchemaTip>> = BTreeMap::new();

    for ev in events {
        if !ev.is_tip || ev.kind != SCHEMA_KIND {
            continue;
        }
        if !seen_tips.insert((ev.id.as_str(), ev.version.as_str())) {
            continue;
        }
        let Ok(hash) = Hash::from_str(&ev.version) else {
            continue;
        };
        let Some(bytes) = read_blob_opt(store, &hash)? else {
            diagnostics.push(Diagnostic::MissingBlob {
                hash: ev.version.clone(),
                context: format!("schema kino {}@{}", ev.id, ev.version),
            });
            missing_blobs.push(ev.version.clone());
            continue;
        };
        let doc = match SchemaDoc::parse(&bytes) {
            Ok(d) => d,
            Err(e) => {
                diagnostics.push(Diagnostic::SchemaParseError {
                    id: ev.id.clone(),
                    version: ev.version.clone(),
                    reason: e.to_string(),
                });
                continue;
            }
        };
        let mut parsed_keys: BTreeMap<String, KeyType> = BTreeMap::new();
        for (local_key, ty_str) in &doc.keys {
            if let Some(kt) = KeyType::from_type_name(ty_str) {
                parsed_keys.insert(local_key.clone(), kt);
            }
        }
        by_namespace
            .entry(doc.namespace)
            .or_default()
            .push((ev.id.clone(), ev.version.clone(), parsed_keys));
    }

    let mut effective: BTreeMap<String, KeyType> = BTreeMap::new();
    let mut conflicted: BTreeSet<String> = BTreeSet::new();

    for (namespace, tips) in &by_namespace {
        let mut all_local_keys: BTreeSet<&str> = BTreeSet::new();
        for (_, _, keys) in tips {
            for k in keys.keys() {
                all_local_keys.insert(k.as_str());
            }
        }

        for local_key in all_local_keys {
            let full_key = format!("{namespace}::{local_key}");
            if tips.len() == 1 {
                if let Some(&ty) = tips[0].2.get(local_key) {
                    effective.insert(full_key, ty);
                }
                continue;
            }

            let per_tip: Vec<Option<KeyType>> = tips
                .iter()
                .map(|(_, _, keys)| keys.get(local_key).copied())
                .collect();
            let first = per_tip[0];
            if let Some(agreed) = first
                && per_tip.iter().all(|t| *t == Some(agreed))
            {
                effective.insert(full_key, agreed);
            } else {
                conflicted.insert(full_key.clone());
                let declared_types: Vec<String> = per_tip
                    .iter()
                    .map(|t| {
                        t.map(|kt| kt.type_name().to_owned())
                            .unwrap_or_else(|| "<absent>".to_owned())
                    })
                    .collect();
                let distinct_ids: BTreeSet<&str> =
                    tips.iter().map(|(id, _, _)| id.as_str()).collect();
                let reason = if distinct_ids.len() > 1 {
                    format!(
                        "{} schema identities claim namespace `{namespace}` and disagree on `{full_key}`",
                        distinct_ids.len()
                    )
                } else {
                    format!(
                        "schema kino for namespace `{namespace}` is forked ({} heads) and heads disagree on `{full_key}`",
                        tips.len()
                    )
                };
                diagnostics.push(Diagnostic::SchemaConflict {
                    namespace: namespace.clone(),
                    key: full_key,
                    declared_types,
                    reason,
                });
            }
        }
    }

    // Merge programmatic `IndexOptions::key_types` as fallback; schema kinos win
    // where both exist, emitting a diagnostic on disagreement. Bare keys cannot
    // be overridden (enforced by `effective_key_type`).
    for (k, &opt_ty) in fallback_key_types {
        if !k.contains("::") {
            continue;
        }
        if conflicted.contains(k) {
            continue;
        }
        if let Some(&schema_ty) = effective.get(k) {
            if schema_ty != opt_ty {
                let ns = k.split_once("::").map(|(ns, _)| ns).unwrap_or("");
                diagnostics.push(Diagnostic::SchemaConflict {
                    namespace: ns.to_owned(),
                    key: k.clone(),
                    declared_types: vec![
                        schema_ty.type_name().to_owned(),
                        opt_ty.type_name().to_owned(),
                    ],
                    reason: format!(
                        "schema kino declares `{k}` as `{}` while IndexOptions declared `{}` (schema kino wins)",
                        schema_ty.type_name(),
                        opt_ty.type_name()
                    ),
                });
            }
        } else {
            effective.insert(k.clone(), opt_ty);
        }
    }

    Ok(effective)
}

fn read_blob_opt(store: &ContentStore, hash: &Hash) -> Result<Option<Vec<u8>>, IndexError> {
    match store.read(hash) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(StoreError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(other) => Err(IndexError::Store(other)),
    }
}
