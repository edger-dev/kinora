#![allow(clippy::unwrap_used, clippy::expect_used, reason = "integration tests")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use kinora::assign::{write_assign, AssignEvent};
use kinora::commit::{commit_root, CommitParams};
use kinora::hash::Hash;
use kinora::init::init;
use kinora::kino::{store_kino, StoreKinoParams};
use kinora::paths::{config_path, find_blob_path, kinora_root, roots_dir};
use kinora::root::{RootEntry, RootKinograph};
use kinora::roots::append_root_version;
use kinora::store::ContentStore;
use kinora_index::{
    Diagnostic, Direction, EdgeScope, EdgeSource, EdgeTarget, Index, IndexOptions, KeyType,
    LatestOne, Pred, PredScope, PredValue, ScalarType, StoreFingerprint, Walk, WalkEdge, WalkStop,
};
use tempfile::TempDir;

fn setup_store() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    init(tmp.path(), "https://example.com/test.git").unwrap();
    let root = kinora_root(tmp.path());
    (tmp, root)
}

fn put_kino(
    root: &Path,
    kind: &str,
    content: &[u8],
    ts: &str,
    metadata: BTreeMap<String, String>,
    id: Option<String>,
    parents: Vec<String>,
) -> kinora::event::Event {
    store_kino(
        root,
        StoreKinoParams {
            kind: kind.to_owned(),
            content: content.to_vec(),
            author: "tester".to_owned(),
            provenance: "unit-test".to_owned(),
            ts: ts.to_owned(),
            metadata,
            id,
            parents,
        },
    )
    .unwrap()
    .event
}

fn meta(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn duplicate_same_id_hash_births_are_preserved_for_claim_race() {
    let (_tmp, root) = setup_store();
    let claim_body = b"kudo claim\nitem: item-1\nattempt: 1\n";

    let a = put_kino(
        &root,
        "text",
        claim_body,
        "2026-12-14T10:00:00Z",
        meta(&[("kudo::kind", "claim"), ("kudo::lease", "lease-b")]),
        None,
        vec![],
    );
    let b = put_kino(
        &root,
        "text",
        claim_body,
        "2026-12-14T10:00:00Z",
        meta(&[("kudo::kind", "claim"), ("kudo::lease", "lease-a")]),
        None,
        vec![],
    );
    assert_eq!(a.id, b.id);
    assert_eq!(a.hash, b.hash);

    let idx = Index::load(&root, IndexOptions::default()).unwrap();
    let births = idx.birth(&a.id);
    assert_eq!(births.len(), 2, "both racing claim births must be preserved");
    assert_eq!(idx.versions(&a.id).len(), 2);
    assert_eq!(idx.version(&a.id, &a.hash).len(), 2);
    assert_eq!(idx.tips(&a.id).len(), 2);

    let winner = births
        .iter()
        .min_by(|x, y| x.metadata.get("kudo::lease").cmp(&y.metadata.get("kudo::lease")))
        .unwrap();
    assert_eq!(winner.metadata.get("kudo::lease").map(String::as_str), Some("lease-a"));
}

#[test]
fn scoped_predicates_birth_tip_any_and_accessors() {
    let (_tmp, root) = setup_store();
    let card = put_kino(
        &root,
        "markdown",
        b"<!-- kudo context 1 -->\n# My Context\n",
        "2026-12-14T10:00:00Z",
        meta(&[("kudo::kind", "context"), ("kudo::worktree", "lease")]),
        None,
        vec![],
    );
    let h1 = put_kino(
        &root,
        "markdown",
        b"<!-- kudo head 1 -->\nv1\n",
        "2026-12-14T10:01:00Z",
        meta(&[("kudo::kind", "head"), ("kudo::claim", "claim-1")]),
        Some(card.id.clone()),
        vec![card.hash.clone()],
    );
    let h2 = put_kino(
        &root,
        "markdown",
        b"<!-- kudo head 2 -->\nv2\n",
        "2026-12-14T10:02:00Z",
        meta(&[("kudo::kind", "head"), ("kudo::claim", "claim-2")]),
        Some(card.id.clone()),
        vec![h1.hash.clone()],
    );

    let idx = Index::load(&root, IndexOptions::default()).unwrap();

    // Tip scope does NOT see birth-only `kudo::kind=context`, Birth & Any do.
    let ctx_pred = Pred::eq("kudo::kind", "context");
    assert!(idx.query(&ctx_pred, PredScope::Tip).is_empty());
    let birth_matches = idx.query(&ctx_pred, PredScope::Birth);
    assert_eq!(birth_matches.len(), 1);
    assert_eq!(birth_matches[0].id, card.id);
    assert_eq!(idx.query(&ctx_pred, PredScope::Any).len(), 1);

    // Direct event/version accessors
    assert_eq!(idx.birth(&card.id).len(), 1);
    assert_eq!(idx.birth(&card.id)[0].ts, "2026-12-14T10:00:00Z");
    assert_eq!(idx.versions(&card.id).len(), 3);
    let h1_events = idx.version(&card.id, &h1.hash);
    assert_eq!(h1_events.len(), 1);
    assert_eq!(h1_events[0].metadata.get("kudo::claim").map(String::as_str), Some("claim-1"));
    assert!(idx.contains_version(&card.hash));
    assert!(idx.contains_version(&h1.hash));
    assert!(idx.contains_version(&h2.hash));
    assert!(!idx.contains_version(&"0".repeat(64)));

    // ID prefix lookup
    let prefix = &card.id[..8];
    assert_eq!(idx.id_prefix(prefix), vec![card.id.clone()]);
}

#[test]
fn typed_predicates_range_list_csv_fallback_and_parse_fallback() {
    let (_tmp, root) = setup_store();
    let e1 = put_kino(
        &root,
        "markdown",
        b"item 1",
        "2026-12-14T10:00:00Z",
        meta(&[
            ("name", "alpha-one"),
            ("tags", "(idea kinora)"),
            ("draft", "true"),
            ("kudo::priority", "10"),
            ("kudo::due", "2026-12-15T00:00:00Z"),
        ]),
        None,
        vec![],
    );
    let e2 = put_kino(
        &root,
        "markdown",
        b"item 2",
        "2026-12-14T10:01:00Z",
        meta(&[
            ("name", "beta-two"),
            ("tags", "legacy,csv"),
            ("draft", "false"),
            ("kudo::priority", "not-an-int"),
            ("kudo::due", "2026-12-20T00:00:00Z"),
        ]),
        None,
        vec![],
    );

    let opts = IndexOptions::default()
        .with_key_type("kudo::priority", KeyType::Scalar(ScalarType::Int))
        .with_key_type("kudo::due", KeyType::Scalar(ScalarType::Time));
    let idx = Index::load(&root, opts).unwrap();

    // `has`
    assert_eq!(idx.query(&Pred::has("draft"), PredScope::Tip).len(), 2);
    // `eq` on bool
    let drafts = idx.query(&Pred::eq("draft", true), PredScope::Tip);
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].id, e1.id);
    // `eq` on list (styx sequence + legacy CSV)
    assert_eq!(idx.query(&Pred::eq("tags", "kinora"), PredScope::Tip)[0].id, e1.id);
    assert_eq!(idx.query(&Pred::eq("tags", "csv"), PredScope::Tip)[0].id, e2.id);
    // `prefix`
    assert_eq!(idx.query(&Pred::prefix("name", "alpha-"), PredScope::Tip)[0].id, e1.id);
    // `range` [lo, hi) inclusive lower, exclusive upper
    assert_eq!(
        idx.query(&Pred::range("kudo::priority", Some(PredValue::Int(10)), Some(PredValue::Int(11))), PredScope::Tip).len(),
        1
    );
    assert!(
        idx.query(&Pred::range("kudo::priority", Some(PredValue::Int(0)), Some(PredValue::Int(10))), PredScope::Tip).is_empty(),
        "upper bound must be exclusive"
    );
    // Time range with open upper bound
    assert_eq!(
        idx.query(&Pred::range("kudo::due", Some(PredValue::Time("2026-12-16T00:00:00Z".into())), None), PredScope::Tip)[0].id,
        e2.id
    );
    // ParseFallback NEVER matches typed eq/range, even with string/int operands
    assert!(idx.query(&Pred::eq("kudo::priority", "not-an-int"), PredScope::Tip).is_empty());
    // Diagnostics recorded for both legacy CSV and parse fallback
    assert!(idx.diagnostics().iter().any(|d| matches!(d, Diagnostic::LegacyCsvList { key, .. } if key == "tags")));
    assert!(idx.diagnostics().iter().any(|d| matches!(d, Diagnostic::ParseFallback { key, .. } if key == "kudo::priority")));
}

#[test]
fn forks_preserve_all_tips_and_report_matching_tips() {
    let (_tmp, root) = setup_store();
    let v1 = put_kino(
        &root,
        "markdown",
        b"v1",
        "2026-12-14T10:00:00Z",
        meta(&[("name", "doc"), ("kudo::state", "open")]),
        None,
        vec![],
    );
    let left = put_kino(
        &root,
        "markdown",
        b"left",
        "2026-12-14T10:01:00Z",
        meta(&[("name", "doc-left"), ("kudo::state", "open")]),
        Some(v1.id.clone()),
        vec![v1.hash.clone()],
    );
    let right = put_kino(
        &root,
        "markdown",
        b"right",
        "2026-12-14T10:02:00Z",
        meta(&[("name", "doc-right"), ("kudo::state", "closed")]),
        Some(v1.id.clone()),
        vec![v1.hash.clone()],
    );

    let idx = Index::load(&root, IndexOptions::default()).unwrap();
    let tips = idx.tips(&v1.id);
    assert_eq!(tips.len(), 2);
    assert_eq!(tips[0].version, right.hash, "newest tip first");
    assert_eq!(tips[1].version, left.hash);

    // Predicate matches forked node and reports ONLY the matching tip
    let m = idx.query(&Pred::eq("kudo::state", "closed"), PredScope::Tip);
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].id, v1.id);
    assert_eq!(m[0].matched_events, vec![right.event_hash().unwrap().as_hex().to_owned()]);

    // name -> id resolves from tip versions
    assert_eq!(idx.name_to_ids("doc-left"), vec![v1.id.clone()]);
    assert_eq!(idx.name_to_ids("doc-right"), vec![v1.id.clone()]);
    assert!(idx.name_to_ids("doc").is_empty(), "superseded birth name is not a tip name");
}

#[test]
fn edges_metadata_kinograph_parent_lazy_content_and_dangling() {
    let (_tmp, root) = setup_store();
    let dangling_id = "ab".repeat(32);

    let target = put_kino(
        &root,
        "markdown",
        b"target doc",
        "2026-12-14T10:00:00Z",
        meta(&[("name", "target")]),
        None,
        vec![],
    );
    let src_v1 = put_kino(
        &root,
        "markdown",
        format!("old link kino://{}", dangling_id).as_bytes(),
        "2026-12-14T10:01:00Z",
        meta(&[
            ("links", &format!("(spec:{} {} parent:{})", target.id, dangling_id, target.id)),
            ("kudo::supports", &format!("({})", target.id)),
        ]),
        None,
        vec![],
    );
    let src_v2 = put_kino(
        &root,
        "markdown",
        format!("tip link kino://{}", target.id).as_bytes(),
        "2026-12-14T10:02:00Z",
        meta(&[("kudo::supports", &format!("({})", target.id))]),
        Some(src_v1.id.clone()),
        vec![src_v1.hash.clone()],
    );
    let kg = put_kino(
        &root,
        "kinograph",
        format!("{{id {}, pin {}}}\n{{id {}}}\n", target.id, target.hash, dangling_id).as_bytes(),
        "2026-12-14T10:03:00Z",
        meta(&[("name", "bundle")]),
        None,
        vec![],
    );

    let opts = IndexOptions::default()
        .with_key_type("kudo::supports", KeyType::List(ScalarType::Ref));
    let idx = Index::load(&root, opts).unwrap();

    // Content refs NOT loaded eagerly at load time
    assert!(!idx.content_refs_loaded());

    // Parent edge targets Version(src_v1.hash)
    let parent_edges = idx.edges_from(&src_v1.id, Some(EdgeSource::Parent), Some("parent"));
    assert_eq!(parent_edges.len(), 1);
    assert_eq!(parent_edges[0].from_version, src_v2.hash);
    assert_eq!(parent_edges[0].target, EdgeTarget::Version(src_v1.hash.clone()));

    // Default edges_from is tip-only: v1's `links` are NOT returned by default,
    // but ARE returned with EdgeScope::All!
    assert!(
        idx.edges_from(&src_v1.id, Some(EdgeSource::Metadata), Some("spec"))
            .is_empty(),
        "default edges_from must be tip-only"
    );
    let spec_edges =
        idx.edges_from_with_scope(&src_v1.id, Some(EdgeSource::Metadata), Some("spec"), EdgeScope::All);
    assert_eq!(spec_edges.len(), 1);
    assert_eq!(spec_edges[0].target, EdgeTarget::Identity(target.id.clone()));
    let dangling_links =
        idx.edges_from_with_scope(&src_v1.id, Some(EdgeSource::Metadata), Some("ref"), EdgeScope::All);
    assert_eq!(dangling_links.len(), 1);
    assert_eq!(dangling_links[0].target, EdgeTarget::Unresolved(dangling_id.clone()));
    // Reserved link type `parent:` in `links` produced diagnostic
    assert!(idx.diagnostics().iter().any(|d| matches!(d, Diagnostic::ReservedLinkType { edge_type, .. } if edge_type == "parent")));

    // Kinograph edges eager, pinned entry carries to_version
    let kg_edges = idx.edges_from(&kg.id, Some(EdgeSource::Kinograph), Some("entry"));
    assert_eq!(kg_edges.len(), 2);
    assert!(kg_edges.iter().any(|e| e.target == EdgeTarget::Identity(target.id.clone()) && e.to_version.as_deref() == Some(target.hash.as_str())));
    assert!(kg_edges.iter().any(|e| e.target == EdgeTarget::Unresolved(dangling_id.clone())));

    // Reverse lookup works for Unresolved targets too (1 tip kinograph edge; 2 with EdgeScope::All)
    assert_eq!(
        idx.edges_to(&dangling_id, Some(EdgeSource::Kinograph), None).len(),
        1
    );
    assert_eq!(
        idx.edges_to_with_scope(&dangling_id, None, None, EdgeScope::All).len(),
        2
    );

    // Querying EdgeSource::Content (or source=None above) lazily loaded tip-only `kino://` edges via OnceLock!
    assert!(idx.content_refs_loaded());
    let content_edges = idx.edges_from(&src_v1.id, Some(EdgeSource::Content), Some("ref"));
    assert_eq!(content_edges.len(), 1);
    assert_eq!(content_edges[0].target, EdgeTarget::Identity(target.id.clone()));
}

#[test]
fn supersedes_latest_per_subject_contested_and_resolved() {
    let (_tmp, root) = setup_store();
    let subj = put_kino(
        &root,
        "markdown",
        b"# Decision A",
        "2026-12-14T10:00:00Z",
        meta(&[("kudo::kind", "decision")]),
        None,
        vec![],
    );
    let s1 = put_kino(
        &root,
        "text",
        format!("status subject={} state=open", subj.id).as_bytes(),
        "2026-12-14T10:01:00Z",
        meta(&[("kudo::kind", "status"), ("kudo::subject", &subj.id), ("kudo::state", "open")]),
        None,
        vec![],
    );
    // Two concurrent status updates both supersede s1 -> contested
    let s2a = put_kino(
        &root,
        "text",
        format!("status subject={} supersedes={} state=decided", subj.id, s1.id).as_bytes(),
        "2026-12-14T10:02:00Z",
        meta(&[
            ("kudo::kind", "status"),
            ("kudo::subject", &subj.id),
            ("kudo::state", "decided"),
            ("supersedes", &format!("({})", s1.id)),
        ]),
        None,
        vec![],
    );
    let s2b = put_kino(
        &root,
        "text",
        format!("status subject={} supersedes={} state=blocked", subj.id, s1.id).as_bytes(),
        "2026-12-14T10:02:01Z",
        meta(&[
            ("kudo::kind", "status"),
            ("kudo::subject", &subj.id),
            ("kudo::state", "blocked"),
            ("supersedes", &format!("({})", s1.id)),
        ]),
        None,
        vec![],
    );

    let opts = IndexOptions::default()
        .with_key_type("kudo::subject", KeyType::Scalar(ScalarType::Ref));
    let idx = Index::load(&root, opts.clone()).unwrap();
    let pred = Pred::eq("kudo::kind", "status");

    let contested = idx.latest_one("kudo::subject", &subj.id, Some(&pred));
    match contested {
        LatestOne::Contested(ids) => {
            assert_eq!(ids.len(), 2);
            assert!(ids.contains(&s2a.id));
            assert!(ids.contains(&s2b.id));
        }
        other => panic!("expected Contested, got {other:?}"),
    }

    // Resolve contest by superseding both s2a and s2b
    let s3 = put_kino(
        &root,
        "text",
        format!("status subject={} supersedes={},{} state=decided", subj.id, s2a.id, s2b.id).as_bytes(),
        "2026-12-14T10:03:00Z",
        meta(&[
            ("kudo::kind", "status"),
            ("kudo::subject", &subj.id),
            ("kudo::state", "decided"),
            ("supersedes", &format!("({} {})", s2a.id, s2b.id)),
        ]),
        None,
        vec![],
    );

    let idx2 = Index::load(&root, opts).unwrap();
    assert_eq!(
        idx2.latest_one("kudo::subject", &subj.id, Some(&pred)),
        LatestOne::One(s3.id)
    );
}

#[test]
fn filtered_recursive_walk_case_map_worked_example() {
    let (_tmp, root) = setup_store();
    let case_root = put_kino(
        &root,
        "markdown",
        b"# Case C",
        "2026-12-14T10:00:00Z",
        meta(&[("kudo::kind", "case")]),
        None,
        vec![],
    );
    // Set case id = case_root.id on all nodes in the case
    let c = case_root.id.clone();
    let dec = put_kino(
        &root,
        "markdown",
        format!("Decision in case kino://{c}").as_bytes(),
        "2026-12-14T10:01:00Z",
        meta(&[("kudo::kind", "decision"), ("kudo::case", &c)]),
        None,
        vec![],
    );
    let claim = put_kino(
        &root,
        "markdown",
        b"Claim supporting decision",
        "2026-12-14T10:02:00Z",
        meta(&[
            ("kudo::kind", "claim"),
            ("kudo::case", &c),
            ("kudo::supports", &format!("({})", dec.id)),
        ]),
        None,
        vec![],
    );
    // An unrelated node outside case C that points to dec (must be excluded by node_where)
    let _other = put_kino(
        &root,
        "markdown",
        b"Outside claim",
        "2026-12-14T10:03:00Z",
        meta(&[
            ("kudo::kind", "claim"),
            ("kudo::case", "other-case"),
            ("kudo::supports", &format!("({})", dec.id)),
        ]),
        None,
        vec![],
    );

    let opts = IndexOptions::default()
        .with_content_refs(true)
        .with_key_type("kudo::supports", KeyType::List(ScalarType::Ref));
    let idx = Index::load(&root, opts).unwrap();

    // Seed from `dec`, walk `kudo::supports` incoming & `content ref` both within case C
    let res = idx.walk(&Walk {
        seeds: vec![dec.id.clone()],
        edges: vec![
            WalkEdge::new(EdgeSource::Metadata, "kudo::supports", Direction::Both),
            WalkEdge::new(EdgeSource::Content, "ref", Direction::Both),
        ],
        node_where: Some(Pred::eq("kudo::case", c.as_str())),
        scope: PredScope::Tip,
        edge_scope: EdgeScope::Tip,
        stop: WalkStop::max_depth(16),
    });
    let ids = res.ids();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&dec.id.as_str()));
    assert!(ids.contains(&claim.id.as_str()));
}

#[test]
fn disputed_root_entries_and_missing_versions_are_non_fatal() {
    let (_tmp, root) = setup_store();
    fs::write(
        config_path(&root),
        "repo-url \"https://example.com/test.git\"\nroots {\n  main { policy \"never\" }\n  other { policy \"never\" }\n}\n",
    )
    .unwrap();

    // Create a healthy kino in `other`
    let ok_kino = put_kino(&root, "markdown", b"healthy", "2026-12-14T10:00:00Z", meta(&[("name", "ok")]), None, vec![]);
    write_assign(
        &root,
        &AssignEvent {
            kino_id: ok_kino.id.clone(),
            target_root: "other".into(),
            supersedes: vec![],
            author: "tester".into(),
            ts: "2026-12-14T10:00:01Z".into(),
            provenance: "test".into(),
        },
    )
    .unwrap();
    commit_root(
        &root,
        "other",
        CommitParams {
            author: "tester".into(),
            provenance: "test".into(),
            ts: "2026-12-14T10:00:02Z".into(),
        },
    )
    .unwrap();

    // Manually construct two conflicting root heads for `main` sharing a genesis base
    let store = ContentStore::new(&root);
    let b1 = store.write("markdown", b"v1").unwrap();
    let b2a = store.write("markdown", b"v2a").unwrap();
    let b2b = store.write("markdown", b"v2b").unwrap();

    let base_entry = RootEntry::new(b1.as_hex(), b1.as_hex(), "markdown", meta(&[("name", "k")]), "2026-12-14T10:00:00Z");
    let genesis = RootKinograph::new_genesis(vec![base_entry], "2026-12-14T10:00:00Z".into(), "t".into(), "test".into()).unwrap();
    let genesis_bytes = genesis.to_styxl().unwrap().into_bytes();
    let genesis_hash = store.write("root", &genesis_bytes).unwrap();
    let _ = append_root_version(&root, "main", &genesis_bytes).unwrap();

    let head_a = RootKinograph::new_child(
        genesis.header.id.clone(),
        vec![genesis_hash.as_hex().to_owned()],
        vec![RootEntry::new(b1.as_hex(), b2a.as_hex(), "markdown", meta(&[("name", "k")]), "2026-12-14T10:01:00Z").with_parents(vec![b1.as_hex().to_owned()])],
        "2026-12-14T10:01:00Z".into(),
        "t".into(),
        "test".into(),
    );
    let head_a_bytes = head_a.to_styxl().unwrap().into_bytes();
    store.write("root", &head_a_bytes).unwrap();
    let _ = append_root_version(&root, "main", &head_a_bytes).unwrap();

    let head_b = RootKinograph::new_child(
        genesis.header.id.clone(),
        vec![genesis_hash.as_hex().to_owned()],
        vec![RootEntry::new(b1.as_hex(), b2b.as_hex(), "markdown", meta(&[("name", "k")]), "2026-12-14T10:02:00Z").with_parents(vec![b1.as_hex().to_owned()])],
        "2026-12-14T10:02:00Z".into(),
        "t".into(),
        "test".into(),
    );
    let head_b_bytes = head_b.to_styxl().unwrap().into_bytes();
    store.write("root", &head_b_bytes).unwrap();
    let _ = append_root_version(&root, "main", &head_b_bytes).unwrap();

    // Index loads cleanly and captures the fold_heads dispute
    let idx = Index::load(&root, IndexOptions::default()).unwrap();
    let dispute = idx.root_metadata().disputed.get(&("main".to_owned(), b1.as_hex().to_owned()));
    assert!(dispute.is_some(), "disputed entry must be recorded");
    assert_eq!(dispute.unwrap().len(), 2);
    assert!(idx.contains_id(&ok_kino.id));

    // Now delete the genesis root blob from store -> MissingVersions on `main`,
    // but `other` still loads cleanly, `main` falls back to the union of its
    // readable heads (so `b1` does NOT vanish and its fork is NOT hidden), and
    // restoring the genesis blob flips `is_fresh()` to `false`!
    let genesis_path = find_blob_path(&root, &genesis_hash).unwrap();
    let saved_genesis = fs::read(&genesis_path).unwrap();
    fs::remove_file(&genesis_path).unwrap();

    let idx_missing = Index::load(&root, IndexOptions::default()).unwrap();
    assert!(idx_missing.is_incomplete());
    assert!(idx_missing.root_metadata().incomplete_roots.contains("main"));
    assert!(idx_missing.diagnostics().iter().any(|d| matches!(d, Diagnostic::MissingRootVersions { root, .. } if root == "main")));
    assert!(idx_missing.contains_id(&ok_kino.id), "other healthy roots must still load");
    assert!(idx_missing.contains_id(b1.as_hex()), "kino held only by incomplete root must not vanish");
    assert_eq!(idx_missing.tips(b1.as_hex()).len(), 2, "fork in incomplete root must not be hidden");
    assert!(idx_missing.is_fresh().unwrap());

    // Restore the missing genesis blob -> is_fresh() must flip to false!
    fs::write(&genesis_path, saved_genesis).unwrap();
    assert!(!idx_missing.is_fresh().unwrap(), "restoring MissingVersions blob must flip is_fresh to false");
}

#[test]
fn fingerprint_tracks_staged_streams_legacy_aside_conflict_and_missing_blobs() {
    let (_tmp, root) = setup_store();
    let fp0 = StoreFingerprint::compute(&root).unwrap();

    // New staged event changes fingerprint
    let ev = put_kino(&root, "markdown", b"hello", "2026-12-14T10:00:00Z", meta(&[]), None, vec![]);
    let fp1 = StoreFingerprint::compute(&root).unwrap();
    assert_ne!(fp0, fp1);

    // Legacy pointer, .legacy aside, and ~branch conflict copy each change fingerprint
    fs::create_dir_all(roots_dir(&root)).unwrap();
    fs::write(roots_dir(&root).join("legacy"), "aa".repeat(32)).unwrap();
    let fp2 = StoreFingerprint::compute(&root).unwrap();
    assert_ne!(fp1, fp2);

    fs::write(roots_dir(&root).join(".legacy.legacy"), "bb".repeat(32)).unwrap();
    let fp3 = StoreFingerprint::compute(&root).unwrap();
    assert_ne!(fp2, fp3);

    fs::write(roots_dir(&root).join("legacy~theirs"), "cc".repeat(32)).unwrap();
    let fp4 = StoreFingerprint::compute(&root).unwrap();
    assert_ne!(fp3, fp4);

    // Clean up fake pointers and test incomplete-blob freshness invalidation
    fs::remove_file(roots_dir(&root).join("legacy")).unwrap();
    fs::remove_file(roots_dir(&root).join(".legacy.legacy")).unwrap();
    fs::remove_file(roots_dir(&root).join("legacy~theirs")).unwrap();

    let hash: Hash = ev.hash.parse().unwrap();
    let blob_path = find_blob_path(&root, &hash).unwrap();
    let saved_bytes = fs::read(&blob_path).unwrap();
    fs::remove_file(&blob_path).unwrap();

    let mut idx = Index::load(&root, IndexOptions::default().with_content_refs(true)).unwrap();
    assert!(idx.is_incomplete());
    assert!(idx.is_fresh().unwrap());

    // Restore missing blob without touching staged/ or roots/ -> is_fresh() becomes false!
    fs::write(&blob_path, saved_bytes).unwrap();
    assert!(!idx.is_fresh().unwrap(), "restored missing blob must invalidate index");
    assert!(idx.refresh_if_stale().unwrap());
    assert!(!idx.is_incomplete());
}

#[test]
fn supersedes_foreign_subject_cycle_and_dropped_in_newer_version() {
    let (_tmp, root) = setup_store();
    let subj_a = put_kino(&root, "markdown", b"# Subject A", "2026-12-14T10:00:00Z", meta(&[]), None, vec![]);
    let subj_b = put_kino(&root, "markdown", b"# Subject B", "2026-12-14T10:00:01Z", meta(&[]), None, vec![]);

    // 1. Foreign-subject supersedes: a record for subj_b tries to supersede subj_a's record.
    let rec_a = put_kino(
        &root,
        "text",
        format!("status subj={} v=1", subj_a.id).as_bytes(),
        "2026-12-14T10:01:00Z",
        meta(&[("kudo::kind", "status"), ("kudo::subject", &subj_a.id)]),
        None,
        vec![],
    );
    let _foreign = put_kino(
        &root,
        "text",
        format!("status subj={} foreign supersedes={}", subj_b.id, rec_a.id).as_bytes(),
        "2026-12-14T10:02:00Z",
        meta(&[
            ("kudo::kind", "status"),
            ("kudo::subject", &subj_b.id),
            ("supersedes", &format!("({})", rec_a.id)),
        ]),
        None,
        vec![],
    );

    // 2. Supersedes dropped in a newer version: rec_a2 v1 supersedes rec_a,
    //    then rec_a2 v2 drops `supersedes` -> rec_a is NOT superseded.
    let rec_a2_v1 = put_kino(
        &root,
        "text",
        format!("status subj={} a2 v1", subj_a.id).as_bytes(),
        "2026-12-14T10:03:00Z",
        meta(&[
            ("kudo::kind", "status"),
            ("kudo::subject", &subj_a.id),
            ("supersedes", &format!("({})", rec_a.id)),
        ]),
        None,
        vec![],
    );
    let _rec_a2_v2 = put_kino(
        &root,
        "text",
        format!("status subj={} a2 v2 no supersedes", subj_a.id).as_bytes(),
        "2026-12-14T10:04:00Z",
        meta(&[("kudo::kind", "status"), ("kudo::subject", &subj_a.id)]),
        Some(rec_a2_v1.id.clone()),
        vec![rec_a2_v1.hash.clone()],
    );

    let opts = IndexOptions::default()
        .with_key_type("kudo::subject", KeyType::Scalar(ScalarType::Ref));
    let idx = Index::load(&root, opts.clone()).unwrap();
    let pred = Pred::eq("kudo::kind", "status");

    // Both rec_a and rec_a2 are unsuperseded -> Contested([rec_a, rec_a2])
    match idx.latest_one("kudo::subject", &subj_a.id, Some(&pred)) {
        LatestOne::Contested(ids) => {
            assert_eq!(ids.len(), 2);
            assert!(ids.contains(&rec_a.id));
            assert!(ids.contains(&rec_a2_v1.id));
        }
        other => panic!("expected Contested (foreign + dropped supersedes must not suppress rec_a), got {other:?}"),
    }
    assert!(
        idx.diagnostics()
            .iter()
            .any(|d| matches!(d, Diagnostic::ForeignSupersedes { target_id, .. } if target_id == &rec_a.id)),
        "foreign-subject supersedes must emit diagnostic"
    );

    // 3. Supersedes cycle: c1 <-> c2 on subj_c -> Contested([c1, c2]) + SupersedesCycle diagnostic!
    let subj_c = put_kino(&root, "markdown", b"# Subject C", "2026-12-14T10:05:00Z", meta(&[]), None, vec![]);
    let body_c1 = format!("status subj={} cyc1", subj_c.id);
    let body_c2 = format!("status subj={} cyc2", subj_c.id);
    let id_c1 = Hash::of_content(body_c1.as_bytes()).as_hex().to_owned();
    let id_c2 = Hash::of_content(body_c2.as_bytes()).as_hex().to_owned();
    put_kino(
        &root,
        "text",
        body_c1.as_bytes(),
        "2026-12-14T10:06:00Z",
        meta(&[
            ("kudo::kind", "status"),
            ("kudo::subject", &subj_c.id),
            ("supersedes", &format!("({id_c2})")),
        ]),
        None,
        vec![],
    );
    put_kino(
        &root,
        "text",
        body_c2.as_bytes(),
        "2026-12-14T10:06:01Z",
        meta(&[
            ("kudo::kind", "status"),
            ("kudo::subject", &subj_c.id),
            ("supersedes", &format!("({id_c1})")),
        ]),
        None,
        vec![],
    );

    let idx2 = Index::load(&root, opts).unwrap();
    match idx2.latest_one("kudo::subject", &subj_c.id, Some(&pred)) {
        LatestOne::Contested(ids) => {
            assert_eq!(ids.len(), 2);
            assert!(ids.contains(&id_c1));
            assert!(ids.contains(&id_c2));
        }
        other => panic!("cycle must surface as Contested rather than None, got {other:?}"),
    }
    assert!(
        idx2.diagnostics()
            .iter()
            .any(|d| matches!(d, Diagnostic::SupersedesCycle { subject, .. } if subject == &subj_c.id)),
        "supersedes cycle must emit diagnostic"
    );

    // Repeated queries must NOT grow diagnostics().
    let _ = idx2.latest_per_subject("kudo::subject", &[subj_a.id.as_str(), subj_c.id.as_str()], Some(&pred));
    let count_before = idx2.diagnostics().len();
    assert_eq!(count_before, 2, "one ForeignSupersedes + one SupersedesCycle");
    for _ in 0..5 {
        let _ = idx2.latest_one("kudo::subject", &subj_c.id, Some(&pred));
        let _ = idx2.latest_per_subject("kudo::subject", &[subj_a.id.as_str(), subj_c.id.as_str()], Some(&pred));
    }
    assert_eq!(
        idx2.diagnostics().len(),
        count_before,
        "repeated latest_per_subject/latest_one calls must not duplicate diagnostics"
    );
}

#[test]
fn walk_parent_edges_incoming_only_stop_at_and_never_enqueues_unresolved() {
    let (_tmp, root) = setup_store();
    let missing_id = "cc".repeat(32);

    let a = put_kino(&root, "markdown", b"A", "2026-12-14T10:00:00Z", meta(&[("kudo::tag", "root")]), None, vec![]);
    let b = put_kino(
        &root,
        "markdown",
        b"B",
        "2026-12-14T10:01:00Z",
        meta(&[
            ("kudo::tag", "mid"),
            ("kudo::link", &format!("({} {})", a.id, missing_id)),
        ]),
        None,
        vec![],
    );
    let c = put_kino(
        &root,
        "markdown",
        b"C",
        "2026-12-14T10:02:00Z",
        meta(&[("kudo::tag", "leaf"), ("kudo::link", &format!("({})", b.id))]),
        None,
        vec![],
    );
    // Versioned kino with parent edge
    let v2 = put_kino(
        &root,
        "markdown",
        b"A v2",
        "2026-12-14T10:03:00Z",
        meta(&[("kudo::tag", "root")]),
        Some(a.id.clone()),
        vec![a.hash.clone()],
    );

    let opts = IndexOptions::default()
        .with_key_type("kudo::link", KeyType::List(ScalarType::Ref));
    let idx = Index::load(&root, opts).unwrap();

    // Outgoing from B never enqueues Unresolved(missing_id)
    let out_walk = idx.walk(&Walk {
        seeds: vec![b.id.clone()],
        edges: vec![WalkEdge::new(EdgeSource::Metadata, "kudo::link", Direction::Outgoing)],
        node_where: None,
        scope: PredScope::Tip,
        edge_scope: EdgeScope::Tip,
        stop: WalkStop::max_depth(4),
    });
    assert_eq!(out_walk.ids().len(), 2);
    assert!(out_walk.ids().contains(&b.id.as_str()));
    assert!(out_walk.ids().contains(&a.id.as_str()));
    assert!(!out_walk.ids().contains(&missing_id.as_str()));

    // Incoming-only walk from A reaches B and C
    let in_walk = idx.walk(&Walk {
        seeds: vec![a.id.clone()],
        edges: vec![WalkEdge::new(EdgeSource::Metadata, "kudo::link", Direction::Incoming)],
        node_where: None,
        scope: PredScope::Tip,
        edge_scope: EdgeScope::Tip,
        stop: WalkStop::max_depth(4),
    });
    assert_eq!(in_walk.ids().len(), 3);

    // stop_at: starting from A incoming, stop at `mid` -> includes A and B, does NOT expand to C
    let stopped = idx.walk(&Walk {
        seeds: vec![a.id.clone()],
        edges: vec![WalkEdge::new(EdgeSource::Metadata, "kudo::link", Direction::Incoming)],
        node_where: None,
        scope: PredScope::Tip,
        edge_scope: EdgeScope::Tip,
        stop: WalkStop::unbounded().with_stop_at(Pred::eq("kudo::tag", "mid")),
    });
    assert_eq!(stopped.ids().len(), 2);
    assert!(stopped.ids().contains(&a.id.as_str()));
    assert!(stopped.ids().contains(&b.id.as_str()));
    assert!(!stopped.ids().contains(&c.id.as_str()));

    // Walk over Parent edges maps Version target back to owning identity
    let parent_walk = idx.walk(&Walk {
        seeds: vec![v2.id.clone()],
        edges: vec![WalkEdge::new(EdgeSource::Parent, "parent", Direction::Outgoing)],
        node_where: None,
        scope: PredScope::Tip,
        edge_scope: EdgeScope::Tip,
        stop: WalkStop::max_depth(4),
    });
    assert_eq!(parent_walk.ids(), vec![a.id.as_str()]);

    // Separate in_edges_id vs in_edges_version (even though a.id == a.hash!)
    let id_in = idx.edges_to(&a.id, Some(EdgeSource::Metadata), Some("kudo::link"));
    assert_eq!(id_in.len(), 1);
    let ver_in = idx.edges_to(&a.hash, Some(EdgeSource::Parent), Some("parent"));
    assert_eq!(ver_in.len(), 1);
    assert_eq!(ver_in[0].from_version, v2.hash);
}

#[test]
fn three_valued_not_never_matches_parse_fallback() {
    let (_tmp, root) = setup_store();
    let good = put_kino(
        &root,
        "markdown",
        b"good",
        "2026-12-14T10:00:00Z",
        meta(&[("kudo::priority", "5")]),
        None,
        vec![],
    );
    let _bad = put_kino(
        &root,
        "markdown",
        b"bad",
        "2026-12-14T10:01:00Z",
        meta(&[("kudo::priority", "not-a-number")]),
        None,
        vec![],
    );

    let opts = IndexOptions::default()
        .with_key_type("kudo::priority", KeyType::Scalar(ScalarType::Int));
    let idx = Index::load(&root, opts).unwrap();

    // `not(eq(priority, 10))` matches `good` (5 != 10 -> not(False) = True),
    // and does NOT match `bad` (ParseFallback -> not(Unknown) = Unknown -> false).
    let res = idx.query(&Pred::not(Pred::eq("kudo::priority", 10i64)), PredScope::Tip);
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].id, good.id);
}

#[test]
fn time_eq_range_non_utc_undeclared_lex_and_open_lower_bound() {
    let (_tmp, root) = setup_store();
    let utc_ev = put_kino(
        &root,
        "markdown",
        b"utc",
        "2026-12-14T10:00:00Z",
        meta(&[
            ("kudo::due", "2026-12-14T10:00:00Z"),
            ("kudo::raw_ts", "2026-12-14T10:00:00Z"),
        ]),
        None,
        vec![],
    );
    let offset_ev = put_kino(
        &root,
        "markdown",
        b"offset",
        "2026-12-14T10:01:00Z",
        meta(&[
            // Same instant as 2026-12-14T10:00:00Z, written with +09:00 offset
            ("kudo::due", "2026-12-14T19:00:00+09:00"),
            ("kudo::raw_ts", "2026-12-15T00:00:00Z"),
        ]),
        None,
        vec![],
    );

    let opts = IndexOptions::default()
        .with_key_type("kudo::due", KeyType::Scalar(ScalarType::Time));
    let idx = Index::load(&root, opts).unwrap();

    // Non-UTC offset accepted with diagnostic
    assert!(
        idx.diagnostics()
            .iter()
            .any(|d| matches!(d, Diagnostic::NonUtcTime { key, .. } if key == "kudo::due")),
        "non-UTC offset must emit NonUtcTime diagnostic"
    );

    // Time eq compares parsed instants: both utc_ev and offset_ev match!
    let eq_res = idx.query(
        &Pred::eq("kudo::due", PredValue::Time("2026-12-14T10:00:00Z".into())),
        PredScope::Tip,
    );
    assert_eq!(eq_res.len(), 2);

    // Open lower bound: range(None, Some(hi))
    let open_lo = idx.query(
        &Pred::range(
            "kudo::due",
            None,
            Some(PredValue::Time("2026-12-14T10:00:01Z".into())),
        ),
        PredScope::Tip,
    );
    assert_eq!(open_lo.len(), 2);

    // Undeclared key (`kudo::raw_ts`) with Time operand compares lexicographically
    let lex_eq = idx.query(
        &Pred::eq("kudo::raw_ts", PredValue::Time("2026-12-14T10:00:00Z".into())),
        PredScope::Tip,
    );
    assert_eq!(lex_eq.len(), 1);
    assert_eq!(lex_eq[0].id, utc_ev.id);

    let lex_range = idx.query(
        &Pred::range(
            "kudo::raw_ts",
            None,
            Some(PredValue::Time("2026-12-15T00:00:00Z".into())),
        ),
        PredScope::Tip,
    );
    assert_eq!(lex_range.len(), 1);
    assert_eq!(lex_range[0].id, utc_ev.id);
    let _ = offset_ev;
}

#[test]
fn empty_ref_key_means_absent_with_no_diagnostic() {
    let (_tmp, root) = setup_store();
    let ev = put_kino(
        &root,
        "text",
        b"trace line",
        "2026-12-14T10:00:00Z",
        meta(&[("kudo::kind", "trace"), ("kudo::claim", "")]),
        None,
        vec![],
    );
    let opts = IndexOptions::default()
        .with_key_type("kudo::claim", KeyType::Scalar(ScalarType::Ref));
    let idx = Index::load(&root, opts).unwrap();

    assert!(
        idx.diagnostics().is_empty(),
        "empty ref key must not emit ParseFallback: {:?}",
        idx.diagnostics()
    );
    assert!(idx.edges_from(&ev.id, Some(EdgeSource::Metadata), Some("kudo::claim")).is_empty());
    assert!(idx.query(&Pred::has("kudo::claim"), PredScope::Tip).is_empty());
}

#[test]
fn ref_prefix_rejected_in_links_and_pinned_kinograph_unresolved() {
    let (_tmp, root) = setup_store();
    let target = put_kino(&root, "markdown", b"target", "2026-12-14T10:00:00Z", meta(&[]), None, vec![]);
    let missing_id = "dd".repeat(32);
    let missing_pin = "ee".repeat(32);

    let _bad_link = put_kino(
        &root,
        "markdown",
        b"bad link",
        "2026-12-14T10:01:00Z",
        meta(&[("links", &format!("(ref:{})", target.id))]),
        None,
        vec![],
    );
    let kg = put_kino(
        &root,
        "kinograph",
        format!("{{id {missing_id}, pin {missing_pin}}}\n").as_bytes(),
        "2026-12-14T10:02:00Z",
        meta(&[]),
        None,
        vec![],
    );

    let idx = Index::load(&root, IndexOptions::default()).unwrap();
    assert!(
        idx.diagnostics()
            .iter()
            .any(|d| matches!(d, Diagnostic::ReservedLinkType { edge_type, .. } if edge_type == "ref")),
        "explicit `ref:` prefix in links must be rejected"
    );
    let kg_edges = idx.edges_from(&kg.id, Some(EdgeSource::Kinograph), Some("entry"));
    assert_eq!(kg_edges.len(), 1);
    assert_eq!(kg_edges[0].target, EdgeTarget::Unresolved(missing_id));
    assert_eq!(kg_edges[0].to_version.as_deref(), Some(missing_pin.as_str()));
}

#[test]
fn staged_vs_root_precedence_and_parent_union_across_roots() {
    let (_tmp, root) = setup_store();
    let store = ContentStore::new(&root);

    // 1. Staged event wins over root entry for the same (id, version).
    let staged = put_kino(
        &root,
        "markdown",
        b"shared body",
        "2026-12-14T10:00:00Z",
        meta(&[("name", "staged-name")]),
        None,
        vec![],
    );
    let kg_root = RootKinograph::new_genesis(
        vec![RootEntry::new(
            &staged.id,
            &staged.hash,
            "markdown",
            meta(&[("name", "root-name")]),
            "2026-12-14T09:00:00Z",
        )],
        "2026-12-14T09:00:00Z".into(),
        "t".into(),
        "test".into(),
    )
    .unwrap();
    let kg_bytes = kg_root.to_styxl().unwrap().into_bytes();
    store.write("root", &kg_bytes).unwrap();
    append_root_version(&root, "r1", &kg_bytes).unwrap();

    // 2. Parent union across two roots for a committed-only (id, version).
    let b1 = store.write("markdown", b"union-v1").unwrap();
    let b2 = store.write("markdown", b"union-v2").unwrap();
    let b3 = store.write("markdown", b"union-v3").unwrap();
    let e_r2 = RootEntry::new(b1.as_hex(), b3.as_hex(), "markdown", meta(&[]), "2026-12-14T10:01:00Z")
        .with_parents(vec![b1.as_hex().to_owned()]);
    let e_r3 = RootEntry::new(b1.as_hex(), b3.as_hex(), "markdown", meta(&[]), "2026-12-14T10:01:00Z")
        .with_parents(vec![b2.as_hex().to_owned()]);
    for (rname, entry) in [("r2", e_r2), ("r3", e_r3)] {
        let kg = RootKinograph::new_genesis(vec![entry], "2026-12-14T10:01:00Z".into(), "t".into(), "test".into()).unwrap();
        let bytes = kg.to_styxl().unwrap().into_bytes();
        store.write("root", &bytes).unwrap();
        append_root_version(&root, rname, &bytes).unwrap();
    }

    let idx = Index::load(&root, IndexOptions::default()).unwrap();
    let evs = idx.version(&staged.id, &staged.hash);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].metadata.get("name").map(String::as_str), Some("staged-name"));

    let merged = idx.version(b1.as_hex(), b3.as_hex());
    assert_eq!(merged.len(), 1);
    assert!(merged[0].parents.contains(&b1.as_hex().to_owned()));
    assert!(merged[0].parents.contains(&b2.as_hex().to_owned()));
}

#[test]
fn loading_from_legacy_pointer_aside_and_conflict_copy() {
    let (_tmp, root) = setup_store();
    let store = ContentStore::new(&root);
    fs::create_dir_all(roots_dir(&root)).unwrap();

    let mut ids = Vec::new();
    for (fname, body) in [
        ("leg", b"from-legacy" as &[u8]),
        (".asi.legacy", b"from-aside"),
        ("conf~theirs", b"from-conflict"),
    ] {
        let h = store.write("markdown", body).unwrap();
        ids.push(h.as_hex().to_owned());
        let kg = RootKinograph::new_genesis(
            vec![RootEntry::new(h.as_hex(), h.as_hex(), "markdown", meta(&[]), "2026-12-14T10:00:00Z")],
            "2026-12-14T10:00:00Z".into(),
            "t".into(),
            "test".into(),
        )
        .unwrap();
        let bytes = kg.to_styxl().unwrap().into_bytes();
        let kg_hash = store.write("root", &bytes).unwrap();
        fs::write(roots_dir(&root).join(fname), kg_hash.as_hex()).unwrap();
    }

    let idx = Index::load(&root, IndexOptions::default()).unwrap();
    for id in &ids {
        assert!(idx.contains_id(id), "missing kino {id} from legacy/aside/conflict root");
    }
}

#[test]
fn single_bare_list_value_is_not_legacy_csv() {
    let (_tmp, root) = setup_store();

    let target = put_kino(&root, "markdown", b"target", "2026-12-14T10:00:00Z", meta(&[]), None, vec![]);
    let single = put_kino(
        &root,
        "markdown",
        b"single-bare",
        "2026-12-14T10:01:00Z",
        meta(&[
            ("tags", "design-principle"),
            ("links", &format!("blocks:{}", target.id)),
        ]),
        None,
        vec![],
    );
    let csv = put_kino(
        &root,
        "markdown",
        b"multi-csv",
        "2026-12-14T10:02:00Z",
        meta(&[("tags", "alpha,beta")]),
        None,
        vec![],
    );

    let idx = Index::load(&root, IndexOptions::default()).unwrap();

    // Single bare value parses as a 1-item list and matches `eq`, with NO LegacyCsvList diagnostic.
    let single_matches = idx.query(&Pred::eq("tags", "design-principle"), PredScope::Tip);
    assert_eq!(single_matches.len(), 1);
    assert_eq!(single_matches[0].id, single.id);

    let single_links = idx.edges_from(&single.id, Some(EdgeSource::Metadata), Some("blocks"));
    assert_eq!(single_links.len(), 1);
    assert_eq!(single_links[0].target, EdgeTarget::Identity(target.id.clone()));

    // Comma-separated value parses as a 2-item list AND emits LegacyCsvList.
    let csv_matches = idx.query(&Pred::eq("tags", "beta"), PredScope::Tip);
    assert_eq!(csv_matches.len(), 1);
    assert_eq!(csv_matches[0].id, csv.id);

    let csv_diags: Vec<_> = idx
        .diagnostics()
        .into_iter()
        .filter(|d| matches!(d, Diagnostic::LegacyCsvList { .. }))
        .collect();
    assert_eq!(
        csv_diags.len(),
        1,
        "only the comma-separated value should emit LegacyCsvList: {csv_diags:?}"
    );
    match &csv_diags[0] {
        Diagnostic::LegacyCsvList { raw, .. } => assert_eq!(raw, "alpha,beta"),
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn schema_kino_two_pass_load_types_fields_and_extracts_edges() {
    let (_tmp, root) = setup_store();

    let schema_body = br#"
namespace kudo
keys {
  kind        string
  context     ref
  supports    list<ref>
  attempt     int
  due         time
  check       bool
}
"#;
    put_kino(
        &root,
        "schema",
        schema_body,
        "2026-12-14T10:00:00Z",
        meta(&[("name", "kudo-schema")]),
        None,
        vec![],
    );

    let ctx = put_kino(
        &root,
        "markdown",
        b"context body",
        "2026-12-14T10:01:00Z",
        meta(&[("kudo::kind", "context")]),
        None,
        vec![],
    );
    let item = put_kino(
        &root,
        "markdown",
        b"item body",
        "2026-12-14T10:02:00Z",
        meta(&[
            ("kudo::kind", "item"),
            ("kudo::context", &ctx.id),
            ("kudo::supports", &format!("({})", ctx.id)),
            ("kudo::attempt", "12"),
            ("kudo::due", "2026-12-20T00:00:00Z"),
            ("kudo::check", "true"),
        ]),
        None,
        vec![],
    );

    // Commit so schema lands in `schemas` root and is read through root-entry API.
    kinora::commit::commit_all(
        &root,
        kinora::commit::CommitParams {
            author: "t".into(),
            provenance: "test".into(),
            ts: "2026-12-14T10:03:00Z".into(),
        },
    )
    .unwrap();

    // Load with EMPTY IndexOptions — all types come from the persisted schema kino!
    let idx = Index::load(&root, IndexOptions::default()).unwrap();
    assert!(idx.diagnostics().is_empty(), "diags: {:?}", idx.diagnostics());

    // Numeric range query proves `kudo::attempt` was typed as `int` (12 > 2, whereas lex "12" < "2").
    let hits = idx.query(
        &Pred::range("kudo::attempt", Some(PredValue::Int(2)), None),
        PredScope::Tip,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, item.id);

    // Metadata ref edges extracted from `kudo::context` and `kudo::supports`.
    let ctx_edges = idx.edges_from(&item.id, Some(EdgeSource::Metadata), Some("kudo::context"));
    assert_eq!(ctx_edges.len(), 1);
    assert_eq!(ctx_edges[0].target, EdgeTarget::Identity(ctx.id.clone()));

    let sup_edges = idx.edges_from(&item.id, Some(EdgeSource::Metadata), Some("kudo::supports"));
    assert_eq!(sup_edges.len(), 1);
    assert_eq!(sup_edges[0].target, EdgeTarget::Identity(ctx.id));
}

#[test]
fn schema_fork_and_multi_identity_conflicts_type_agreed_keys_and_fallback_disagreed() {
    let (_tmp, root) = setup_store();

    // Base schema kino forked into two heads: agree on `attempt: int`, disagree on `score` (int vs bool).
    let base = put_kino(
        &root,
        "schema",
        b"namespace ext\nkeys {\n  attempt int\n}\n",
        "2026-12-14T10:00:00Z",
        meta(&[("name", "ext-schema")]),
        None,
        vec![],
    );
    put_kino(
        &root,
        "schema",
        b"namespace ext\nkeys {\n  attempt int\n  score int\n}\n",
        "2026-12-14T10:01:00Z",
        meta(&[("name", "ext-schema")]),
        Some(base.id.clone()),
        vec![base.hash.clone()],
    );
    put_kino(
        &root,
        "schema",
        b"namespace ext\nkeys {\n  attempt int\n  score bool\n}\n",
        "2026-12-14T10:02:00Z",
        meta(&[("name", "ext-schema")]),
        Some(base.id.clone()),
        vec![base.hash.clone()],
    );

    // Two distinct identities claiming namespace `dup`, disagreeing on `flag`.
    put_kino(
        &root,
        "schema",
        b"namespace dup\nkeys {\n  shared int\n  flag bool\n}\n",
        "2026-12-14T10:03:00Z",
        meta(&[("name", "dup-a")]),
        None,
        vec![],
    );
    put_kino(
        &root,
        "schema",
        b"namespace dup\nkeys {\n  shared int\n  flag int\n}\n",
        "2026-12-14T10:04:00Z",
        meta(&[("name", "dup-b")]),
        None,
        vec![],
    );

    let doc = put_kino(
        &root,
        "markdown",
        b"doc",
        "2026-12-14T10:05:00Z",
        meta(&[
            ("ext::attempt", "10"),
            ("ext::score", "99"),
            ("dup::shared", "7"),
            ("dup::flag", "raw-string"),
        ]),
        None,
        vec![],
    );

    // IndexOptions also declares `ext::fallback_int` (fallback) and disagrees on `ext::attempt`.
    let opts = IndexOptions::default()
        .with_key_type("ext::fallback_int", KeyType::Scalar(ScalarType::Int))
        .with_key_type("ext::attempt", KeyType::Scalar(ScalarType::String));

    let idx = Index::load(&root, opts).unwrap();

    // Agreed key `ext::attempt` is typed as `int` (schema kino won over IndexOptions::String).
    let attempt_hits = idx.query(
        &Pred::range("ext::attempt", Some(PredValue::Int(5)), None),
        PredScope::Tip,
    );
    assert_eq!(attempt_hits.len(), 1);
    assert_eq!(attempt_hits[0].id, doc.id);

    // Disagreed key `ext::score` fell back to plain string (string eq matches, int range does not).
    let score_str = idx.query(&Pred::eq("ext::score", "99"), PredScope::Tip);
    assert_eq!(score_str.len(), 1);
    let score_int = idx.query(
        &Pred::range("ext::score", Some(PredValue::Int(1)), None),
        PredScope::Tip,
    );
    assert!(score_int.is_empty());

    // Agreed key `dup::shared` is typed as `int`; disagreed `dup::flag` stayed plain string.
    assert_eq!(
        idx.query(&Pred::eq("dup::shared", PredValue::Int(7)), PredScope::Tip).len(),
        1
    );
    assert_eq!(
        idx.query(&Pred::eq("dup::flag", "raw-string"), PredScope::Tip).len(),
        1
    );

    let conflicts: Vec<_> = idx
        .diagnostics()
        .into_iter()
        .filter_map(|d| match d {
            Diagnostic::SchemaConflict { key, .. } => Some(key),
            _ => None,
        })
        .collect();
    assert!(conflicts.contains(&"ext::score".to_owned()), "conflicts: {conflicts:?}");
    assert!(conflicts.contains(&"dup::flag".to_owned()), "conflicts: {conflicts:?}");
    assert!(conflicts.contains(&"ext::attempt".to_owned()), "conflicts: {conflicts:?}");
}
