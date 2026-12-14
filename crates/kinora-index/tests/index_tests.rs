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
    Diagnostic, Direction, EdgeSource, EdgeTarget, Index, IndexOptions, KeyType, LatestOne, Pred,
    PredScope, PredValue, ScalarType, StoreFingerprint, Walk, WalkEdge, WalkStop,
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
    let mut idx = Index::load(&root, opts).unwrap();

    // Content refs NOT loaded by default
    assert!(!idx.content_refs_loaded());
    assert!(idx.edges_from(&src_v1.id, Some(EdgeSource::Content), None).is_empty());

    // Parent edge targets Version(src_v1.hash)
    let parent_edges = idx.edges_from(&src_v1.id, Some(EdgeSource::Parent), Some("parent"));
    assert_eq!(parent_edges.len(), 1);
    assert_eq!(parent_edges[0].from_version, src_v2.hash);
    assert_eq!(parent_edges[0].target, EdgeTarget::Version(src_v1.hash.clone()));

    // Metadata edges from ALL events (v1 had `links`, both v1 and v2 had `kudo::supports`)
    let spec_edges = idx.edges_from(&src_v1.id, Some(EdgeSource::Metadata), Some("spec"));
    assert_eq!(spec_edges.len(), 1);
    assert_eq!(spec_edges[0].target, EdgeTarget::Identity(target.id.clone()));
    let dangling_links = idx.edges_from(&src_v1.id, Some(EdgeSource::Metadata), Some("ref"));
    assert_eq!(dangling_links.len(), 1);
    assert_eq!(dangling_links[0].target, EdgeTarget::Unresolved(dangling_id.clone()));
    // Reserved link type `parent:` in `links` produced diagnostic
    assert!(idx.diagnostics().iter().any(|d| matches!(d, Diagnostic::ReservedLinkType { edge_type, .. } if edge_type == "parent")));

    // Kinograph edges eager, pinned entry carries to_version
    let kg_edges = idx.edges_from(&kg.id, Some(EdgeSource::Kinograph), Some("entry"));
    assert_eq!(kg_edges.len(), 2);
    assert!(kg_edges.iter().any(|e| e.target == EdgeTarget::Identity(target.id.clone()) && e.to_version.as_deref() == Some(target.hash.as_str())));
    assert!(kg_edges.iter().any(|e| e.target == EdgeTarget::Unresolved(dangling_id.clone())));

    // Reverse lookup works for Unresolved targets too
    assert_eq!(idx.edges_to(&dangling_id, None, None).len(), 2);

    // Lazy content refs load tip-only `kino://` edges (v2 has target.id, NOT v1's dangling_id)
    idx.ensure_content_refs().unwrap();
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
    // but `other` still loads cleanly and `main` is marked incomplete!
    let genesis_path = find_blob_path(&root, &genesis_hash).unwrap();
    fs::remove_file(genesis_path).unwrap();

    let idx_missing = Index::load(&root, IndexOptions::default()).unwrap();
    assert!(idx_missing.is_incomplete());
    assert!(idx_missing.root_metadata().incomplete_roots.contains("main"));
    assert!(idx_missing.diagnostics().iter().any(|d| matches!(d, Diagnostic::MissingRootVersions { root, .. } if root == "main")));
    assert!(idx_missing.contains_id(&ok_kino.id), "other healthy roots must still load");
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
