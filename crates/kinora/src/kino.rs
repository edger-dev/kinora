use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::event::{Event, EventError};
use crate::hash::Hash;
use crate::ledger::{Ledger, LedgerError};
use crate::resolve::{ResolveError, Resolver};
use crate::store::{ContentStore, StoreError};
use crate::validate::{self, ValidationError};

#[derive(Debug, thiserror::Error)]
pub enum StoreKinoError {
    #[error("store-kino io error: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[error(transparent)]
    Event(#[from] EventError),
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    #[error(".kinora/ not found at {}; run `kinora init` first", .path.display())]
    KinoraMissing { path: PathBuf },
    #[error("--parents requires --id: cannot infer identity from parents without walking the ledger DAG")]
    ParentsWithoutId,
}

/// Inputs for storing a new kino version (birth or version event).
///
/// A birth event is recorded when `id` is `None` *and* `parents` is empty;
/// id and hash are then both set to `BLAKE3(content)`. Otherwise it's a
/// version event and `id` must be provided — the caller is responsible for
/// linking to the correct identity.
#[derive(Debug, Clone)]
pub struct StoreKinoParams {
    pub kind: String,
    pub content: Vec<u8>,
    pub author: String,
    pub provenance: String,
    pub ts: String,
    pub metadata: BTreeMap<String, String>,
    pub id: Option<String>,
    pub parents: Vec<String>,
}

#[derive(Debug)]
pub struct StoredKino {
    pub event: Event,
    /// Shorthash of the event hash (first 8 hex chars). Under the staged-ledger
    /// layout (kinora-xi21) every event lives in its own file keyed by the
    /// event hash, so this is really the event shorthash. The field name is
    /// kept through one release for programmatic back-compat (kinora-6395);
    /// the CLI no longer surfaces the "lineage" wording.
    pub lineage: String,
    /// True iff this event's staged-ledger file did not already exist — i.e.
    /// this call introduced a new event. Idempotent re-stores return false.
    /// Retained under the `was_new_lineage` name for back-compat with
    /// programmatic callers; semantically now "was a new event".
    pub was_new_lineage: bool,
}

/// Write `params.content` to the content store (deduped) and record the
/// corresponding event in the staged ledger (`.kinora/staged/<ab>/<event-hash>.jsonl`).
/// Idempotent at the event-hash level: re-storing the same logical event
/// is a no-op on disk and returns `was_new_lineage=false`.
#[fastrace::trace]
pub fn store_kino(
    kinora_root: &Path,
    params: StoreKinoParams,
) -> Result<StoredKino, StoreKinoError> {
    if !kinora_root.exists() {
        return Err(StoreKinoError::KinoraMissing { path: kinora_root.to_path_buf() });
    }
    let store = ContentStore::new(kinora_root);
    store.ensure_layout()?;
    let ledger = Ledger::new(kinora_root);
    ledger.ensure_layout()?;

    let hash = store.write(&params.kind, &params.content)?;
    let hash_hex: String = hash.as_hex().into();

    let id = match params.id {
        Some(explicit) => explicit,
        None => {
            if !params.parents.is_empty() {
                // Version event without explicit id — disallow: we can't infer
                // identity from parents without walking the ledger DAG, and
                // mistakenly birthing-from-parents would silently detach.
                return Err(StoreKinoError::ParentsWithoutId);
            }
            hash_hex.clone()
        }
    };

    let event = Event {
        event_kind: crate::event::EVENT_KIND_STORE.to_owned(),
        kind: params.kind,
        id,
        hash: hash_hex,
        parents: params.parents,
        ts: params.ts,
        author: params.author,
        provenance: params.provenance,
        metadata: params.metadata,
    };

    validate::validate_event_shape(&event)?;
    validate::validate_parents_exist(&store, &event)?;

    let (event_hash, was_new_lineage) = ledger.write_event(&event)?;
    let lineage = event_hash.shorthash().to_owned();

    Ok(StoredKino { event, lineage, was_new_lineage })
}

/// Idempotent store helper (RFC-0007 Phase 3): compares the candidate content
/// hash, kind, and metadata map against the identity's sole current head and
/// writes only when they differ.
///
/// - For a birth (`id: None, parents: []`), the candidate identity is
///   `BLAKE3(content)`. If that identity already exists with a single head
///   matching `(hash, kind, metadata)`, returns `was_new_lineage: false`
///   without writing a duplicate staged birth event with a fresh `ts`.
/// - For an existing identity (`id: Some(id)`), if the identity has a single
///   current head matching `(hash, kind, metadata)`, returns
///   `was_new_lineage: false` without hitting `SelfParenting` or leaking a
///   staged event. If it differs and `params.parents` is empty, chains onto
///   the sole current head automatically.
#[fastrace::trace]
pub fn store_if_changed(
    kinora_root: &Path,
    mut params: StoreKinoParams,
) -> Result<StoredKino, StoreKinoError> {
    if !kinora_root.exists() {
        return Err(StoreKinoError::KinoraMissing {
            path: kinora_root.to_path_buf(),
        });
    }
    if params.id.is_none() && !params.parents.is_empty() {
        return Err(StoreKinoError::ParentsWithoutId);
    }

    let content_hash = Hash::of_content(&params.content);
    let content_hex = content_hash.as_hex().to_owned();
    let target_id = params
        .id
        .clone()
        .unwrap_or_else(|| content_hex.clone());

    let resolver = Resolver::load(kinora_root)?;
    if let Some(identity) = resolver.identities().get(&target_id)
        && identity.heads.len() == 1
    {
        let head = &identity.heads[0];
        if head.hash == content_hex
            && head.kind == params.kind
            && head.metadata == params.metadata
        {
            let lineage = head.event_hash()?.shorthash().to_owned();
            return Ok(StoredKino {
                event: head.clone(),
                lineage,
                was_new_lineage: false,
            });
        }
        if params.id.is_some() && params.parents.is_empty() {
            params.parents = vec![head.hash.clone()];
        }
    }

    store_kino(kinora_root, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Hash;
    use crate::init::init;
    use crate::paths::{find_blob_path, kinora_root};
    use std::str::FromStr;
    use tempfile::TempDir;

    fn setup() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        init(tmp.path(), "https://example.com/x.git").unwrap();
        let root = kinora_root(tmp.path());
        (tmp, root)
    }

    fn params(kind: &str, content: &[u8]) -> StoreKinoParams {
        StoreKinoParams {
            kind: kind.into(),
            content: content.to_vec(),
            author: "yj".into(),
            provenance: "test".into(),
            ts: "2026-04-18T10:00:00Z".into(),
            metadata: BTreeMap::from([("name".into(), "doc".into())]),
            id: None,
            parents: vec![],
        }
    }

    #[test]
    fn birth_event_creates_blob_and_mints_lineage() {
        let (_tmp, root) = setup();
        let stored = store_kino(&root, params("markdown", b"hello world")).unwrap();
        assert!(stored.was_new_lineage);
        assert_eq!(stored.event.id, stored.event.hash);
        assert!(stored.event.parents.is_empty());
        let hash = Hash::from_str(&stored.event.hash).unwrap();
        assert!(find_blob_path(&root, &hash).is_some());
    }

    #[test]
    fn each_store_creates_a_distinct_staged_event_file() {
        // Under the staged-ledger layout each event lives in its own file. Two
        // stores of different content produce two distinct event files, and
        // both events should be readable via `read_all_events`.
        let (_tmp, root) = setup();
        let first = store_kino(&root, params("markdown", b"a")).unwrap();
        let second = store_kino(&root, params("markdown", b"b")).unwrap();
        assert!(first.was_new_lineage);
        assert!(second.was_new_lineage);
        assert_ne!(first.lineage, second.lineage);
        let events = Ledger::new(&root).read_all_events().unwrap();
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn re_storing_the_same_event_is_idempotent_on_disk() {
        let (_tmp, root) = setup();
        let first = store_kino(&root, params("markdown", b"dup")).unwrap();
        let second = store_kino(&root, params("markdown", b"dup")).unwrap();
        assert!(first.was_new_lineage);
        assert!(!second.was_new_lineage, "same event twice should not be new");
        assert_eq!(first.event, second.event);
        assert_eq!(first.lineage, second.lineage);
        let events = Ledger::new(&root).read_all_events().unwrap();
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn version_event_requires_parents_to_exist() {
        let (_tmp, root) = setup();
        let birth = store_kino(&root, params("markdown", b"v1")).unwrap();

        let mut p = params("markdown", b"v2");
        p.id = Some(birth.event.id.clone());
        p.parents = vec![birth.event.hash.clone()];
        let version = store_kino(&root, p).unwrap();
        assert_eq!(version.event.id, birth.event.id);
        assert_ne!(version.event.hash, birth.event.hash);
        assert_eq!(version.event.parents, vec![birth.event.hash]);
    }

    #[test]
    fn version_event_rejects_missing_parent() {
        let (_tmp, root) = setup();
        let birth = store_kino(&root, params("markdown", b"v1")).unwrap();

        let mut p = params("markdown", b"v2");
        p.id = Some(birth.event.id.clone());
        p.parents = vec![Hash::of_content(b"never-stored").as_hex().into()];
        let err = store_kino(&root, p).unwrap_err();
        assert!(matches!(
            err,
            StoreKinoError::Validation(ValidationError::ParentNotInStore { .. })
        ));
    }

    #[test]
    fn parents_without_id_rejected() {
        let (_tmp, root) = setup();
        let birth = store_kino(&root, params("markdown", b"v1")).unwrap();

        let mut p = params("markdown", b"v2");
        p.parents = vec![birth.event.hash.clone()];
        let err = store_kino(&root, p).unwrap_err();
        assert!(matches!(err, StoreKinoError::ParentsWithoutId));
    }

    #[test]
    fn unknown_bare_kind_rejected() {
        let (_tmp, root) = setup();
        let err = store_kino(&root, params("random", b"x")).unwrap_err();
        assert!(matches!(
            err,
            StoreKinoError::Validation(ValidationError::Namespace(_))
        ));
    }

    #[test]
    fn unknown_bare_metadata_key_rejected() {
        let (_tmp, root) = setup();
        let mut p = params("markdown", b"x");
        p.metadata.insert("weird".into(), "v".into());
        let err = store_kino(&root, p).unwrap_err();
        assert!(matches!(
            err,
            StoreKinoError::Validation(ValidationError::Namespace(_))
        ));
    }

    #[test]
    fn dedupe_skips_blob_rewrite_but_still_records_distinct_events() {
        let (_tmp, root) = setup();
        let first = store_kino(&root, params("markdown", b"same")).unwrap();
        let hash = Hash::from_str(&first.event.hash).unwrap();
        let blob_path = find_blob_path(&root, &hash).unwrap();
        let mtime_before = std::fs::metadata(&blob_path).unwrap().modified().unwrap();

        // Same content, different `ts` → different logical event → different
        // event hash → separate file. The content blob is deduped, but each
        // event lives in its own staged file.
        let mut p = params("markdown", b"same");
        p.ts = "2026-04-18T10:00:01Z".into();
        let _second = store_kino(&root, p).unwrap();

        let mtime_after = std::fs::metadata(&blob_path).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after, "blob rewritten");
        let events = Ledger::new(&root).read_all_events().unwrap();
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn kinora_missing_errors_clearly() {
        let tmp = TempDir::new().unwrap();
        // No init — no .kinora/
        let root = kinora_root(tmp.path());
        let err = store_kino(&root, params("markdown", b"x")).unwrap_err();
        assert!(matches!(err, StoreKinoError::KinoraMissing { .. }));
    }

    #[test]
    fn store_if_changed_birth_with_fresh_ts_does_not_leak_staged_event() {
        let (_tmp, root) = setup();
        let first = store_if_changed(&root, params("markdown", b"same")).unwrap();
        assert!(first.was_new_lineage);

        let mut p2 = params("markdown", b"same");
        p2.ts = "2026-04-18T10:05:00Z".into();
        let second = store_if_changed(&root, p2).unwrap();
        assert!(!second.was_new_lineage);
        assert_eq!(second.event.id, first.event.id);
        assert_eq!(second.event.ts, first.event.ts);

        let events = Ledger::new(&root).read_all_events().unwrap();
        assert_eq!(events.len(), 1, "must not leak duplicate staged birth event");
    }

    #[test]
    fn store_if_changed_version_noop_avoids_self_parenting_and_writes_on_diff() {
        let (_tmp, root) = setup();
        let birth = store_if_changed(&root, params("markdown", b"v1")).unwrap();
        assert!(birth.was_new_lineage);

        // Unchanged version update with explicit id + parents -> no-op, no SelfParenting error.
        let mut noop = params("markdown", b"v1");
        noop.id = Some(birth.event.id.clone());
        noop.parents = vec![birth.event.hash.clone()];
        noop.ts = "2026-04-18T10:01:00Z".into();
        let res = store_if_changed(&root, noop).unwrap();
        assert!(!res.was_new_lineage);
        assert_eq!(Ledger::new(&root).read_all_events().unwrap().len(), 1);

        // Changed content with id only (empty parents) -> chains onto sole head.
        let mut update = params("markdown", b"v2");
        update.id = Some(birth.event.id.clone());
        update.ts = "2026-04-18T10:02:00Z".into();
        let v2 = store_if_changed(&root, update).unwrap();
        assert!(v2.was_new_lineage);
        assert_eq!(v2.event.parents, vec![birth.event.hash]);
        assert_eq!(Ledger::new(&root).read_all_events().unwrap().len(), 2);
    }
}
