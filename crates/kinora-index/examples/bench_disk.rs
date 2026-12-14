#![allow(clippy::unwrap_used, clippy::expect_used, reason = "benchmark example")]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use kinora::event::Event;
use kinora::hash::Hash;
use kinora::init::init;
use kinora::ledger::Ledger;
use kinora::paths::kinora_root;
use kinora::resolve::Resolver;
use kinora::root::{RootEntry, RootKinograph};
use kinora::roots::append_root_version;
use kinora::store::ContentStore;
use kinora_index::{
    Direction, EdgeScope, EdgeSource, Index, IndexOptions, KeyType, Pred, PredScope, ScalarType,
    StoreFingerprint, Walk, WalkEdge, WalkStop,
};
use tempfile::TempDir;

fn p50_us(mut samples: Vec<Duration>) -> f64 {
    samples.sort_unstable();
    samples[samples.len() / 2].as_secs_f64() * 1_000_000.0
}

fn bench_us<F, R>(iters: usize, mut f: F) -> (f64, R)
where
    F: FnMut() -> R,
{
    let mut samples = Vec::with_capacity(iters);
    let mut last = None;
    for _ in 0..iters {
        let t0 = Instant::now();
        let r = f();
        samples.push(t0.elapsed());
        last = Some(r);
    }
    (p50_us(samples), last.unwrap())
}

/// Exact replica of `kudo-context/src/store.rs` `View::load` for apples-to-apples comparison.
fn view_load_ms(kinora_dir: &Path) -> f64 {
    let t0 = Instant::now();
    let resolver = Resolver::load(kinora_dir).unwrap();
    let _by_id: HashMap<String, Vec<Event>> = resolver
        .identities()
        .iter()
        .map(|(id, identity)| (id.clone(), identity.events.clone()))
        .collect();
    t0.elapsed().as_secs_f64() * 1000.0
}

fn kudo_options(content_refs: bool) -> IndexOptions {
    IndexOptions::default()
        .with_content_refs(content_refs)
        .with_key_type("kudo::context", KeyType::Scalar(ScalarType::Ref))
        .with_key_type("kudo::item", KeyType::Scalar(ScalarType::Ref))
        .with_key_type("kudo::claim", KeyType::Scalar(ScalarType::Ref))
        .with_key_type("kudo::origin_id", KeyType::Scalar(ScalarType::Ref))
        .with_key_type("kudo::subject", KeyType::Scalar(ScalarType::Ref))
        .with_key_type("kudo::supports", KeyType::List(ScalarType::Ref))
}

fn build_synthetic_100k_on_disk() -> (TempDir, std::path::PathBuf, f64) {
    let t0 = Instant::now();
    let tmp = TempDir::new().unwrap();
    init(tmp.path(), "https://example.com/synth-100k.git").unwrap();
    let root = kinora_root(tmp.path());
    let store = ContentStore::new(&root);
    store.ensure_layout().unwrap();
    let ledger = Ledger::new(&root);
    ledger.ensure_layout().unwrap();

    // 100,000 committed entries in a root stream (realistic Kura/large-store layout)
    // plus 500 staged events (including supersedes chains and forks).
    let mut entries = Vec::with_capacity(100_000);
    let mut sample_ids = Vec::with_capacity(100);
    for i in 0..100_000u32 {
        let id = Hash::of_content(format!("synth-id-{i}").as_bytes())
            .as_hex()
            .to_owned();
        let ver = Hash::of_content(format!("synth-ver-{i}").as_bytes())
            .as_hex()
            .to_owned();
        if i < 100 {
            sample_ids.push(id.clone());
        }
        let mut metadata = BTreeMap::new();
        metadata.insert("name".to_owned(), format!("kino-{i}"));
        metadata.insert("kudo::kind".to_owned(), if i % 5 == 0 { "item" } else { "note" }.to_owned());
        let ctx_id = &sample_ids[(i as usize) % sample_ids.len()];
        metadata.insert("kudo::context".to_owned(), ctx_id.clone());
        if i > 0 {
            let target = &sample_ids[((i as usize) + 1) % sample_ids.len()];
            metadata.insert("kudo::supports".to_owned(), format!("({target})"));
        }
        entries.push(RootEntry::new(
            id,
            ver,
            "markdown",
            metadata,
            "2026-12-14T10:00:00Z",
        ));
    }

    let kg = RootKinograph::new_genesis(
        entries,
        "2026-12-14T10:00:00Z".into(),
        "bench".into(),
        "synthetic".into(),
    )
    .unwrap();
    let kg_bytes = kg.to_styxl().unwrap().into_bytes();
    store.write("root", &kg_bytes).unwrap();
    append_root_version(&root, "archive", &kg_bytes).unwrap();

    // Add 500 staged events: 100 subjects × 5-step supersedes chains
    for subj in sample_ids.iter().take(100) {
        let mut prev_id: Option<String> = None;
        for step in 0..5u32 {
            let body = format!("status subj={subj} step={step} prev={prev_id:?}");
            let h = Hash::of_content(body.as_bytes()).as_hex().to_owned();
            let mut metadata = BTreeMap::new();
            metadata.insert("kudo::kind".to_owned(), "status".to_owned());
            metadata.insert("kudo::subject".to_owned(), subj.clone());
            metadata.insert("kudo::state".to_owned(), format!("step-{step}"));
            if let Some(ref p) = prev_id {
                metadata.insert("supersedes".to_owned(), format!("({p})"));
            }
            let ev = Event::new_store(
                "text".into(),
                h.clone(),
                h.clone(),
                vec![],
                format!("2026-12-14T10:00:{step:02}Z"),
                "bench".into(),
                "synthetic".into(),
                metadata,
            );
            ledger.write_event(&ev).unwrap();
            prev_id = Some(h);
        }
    }

    let gen_ms = t0.elapsed().as_secs_f64() * 1000.0;
    (tmp, root, gen_ms)
}

fn bench_store(label: &str, kinora_dir: &Path, with_content_refs: bool) {
    let view_ms = view_load_ms(kinora_dir);

    let t0 = Instant::now();
    let idx = Index::load(kinora_dir, kudo_options(with_content_refs)).unwrap();
    let load_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (fp_us, _) = bench_us(21, || StoreFingerprint::compute(kinora_dir).unwrap());

    // Pick realistic probes from this store
    let all = idx.all_events();
    let probe_kind_ctx = all.iter().find_map(|e| {
        Some((
            e.metadata.get("kudo::kind")?.clone(),
            e.metadata.get("kudo::context")?.clone(),
        ))
    });
    let probe_id = all.first().map(|e| e.id.clone()).unwrap_or_default();
    let probe_name = all
        .iter()
        .find_map(|e| e.metadata.get("name").cloned())
        .unwrap_or_else(|| "missing".to_owned());
    let probe_subject = all
        .iter()
        .find_map(|e| e.metadata.get("kudo::subject").cloned())
        .unwrap_or_else(|| probe_id.clone());
    let probe_prefix = if probe_id.len() >= 8 {
        probe_id[..8].to_owned()
    } else {
        probe_id.clone()
    };

    let iters = 51;
    let q1_pred = match &probe_kind_ctx {
        Some((k, c)) => Pred::and(vec![
            Pred::eq("kudo::kind", k.as_str()),
            Pred::eq("kudo::context", c.as_str()),
        ]),
        None => Pred::has("name"),
    };
    let (q1_us, q1_r) = bench_us(iters, || idx.query(&q1_pred, PredScope::Tip));
    let (q2_us, q2_r) = bench_us(iters, || idx.edges_to(&probe_id, None, None));
    let (q3_tips_us, _) = bench_us(iters, || idx.tips(&probe_id));
    let status_pred = Pred::eq("kudo::kind", "status");
    let (q3_lat_us, _) = bench_us(iters, || {
        idx.latest_one("kudo::subject", &probe_subject, Some(&status_pred))
    });
    let (q4_name_us, _) = bench_us(iters, || idx.name_to_ids(&probe_name));
    let (q4_pref_us, _) = bench_us(iters, || idx.id_prefix(&probe_prefix));
    let walk = Walk {
        seeds: vec![probe_id.clone()],
        edges: vec![
            WalkEdge::new(EdgeSource::Metadata, "kudo::supports", Direction::Both),
            WalkEdge::new(EdgeSource::Content, "ref", Direction::Both),
        ],
        node_where: None,
        scope: PredScope::Tip,
        edge_scope: EdgeScope::Tip,
        stop: WalkStop::max_depth(4),
    };
    let (q5_us, q5_r) = bench_us(iters, || idx.walk(&walk));

    println!(
        "| {label:<18} | {:>6} | {:>6} | {:>8.2} ms | {:>8.2} ms | {:>8.2} ms | {:>7.1} µs (n={}) | {:>6.1} µs (n={}) | {:>6.1} µs | {:>6.1} µs | {:>6.1} µs | {:>6.1} µs | {:>7.1} µs (n={}) |",
        idx.identity_count(),
        idx.event_count(),
        view_ms,
        load_ms,
        fp_us / 1000.0,
        q1_us,
        q1_r.len(),
        q2_us,
        q2_r.len(),
        q3_tips_us,
        q3_lat_us,
        q4_name_us,
        q4_pref_us,
        q5_us,
        q5_r.nodes.len(),
    );
}

fn main() {
    println!(
        "| Store | Kinos | Events | View::load | Index::load | Fingerprint | Q1 pred | Q2 edges_to | Q3 tips | Q3 latest | Q4 name | Q4 prefix | Q5 walk |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");

    for (label, path, content_refs) in [
        ("kinora (no-blob)", "/home/yj/edger/kinora/.kinora", false),
        ("kinora (+refs)", "/home/yj/edger/kinora/.kinora", true),
        ("kudo (no-blob)", "/home/yj/edger/kudo/.kinora", false),
        ("kudo (+refs)", "/home/yj/edger/kudo/.kinora", true),
        ("kudo-context", "/home/yj/.local/state/kudo/contexts/.kinora", false),
    ] {
        let p = Path::new(path);
        if p.is_dir() {
            bench_store(label, p, content_refs);
        } else {
            eprintln!("Skipping {label}: {path} not found");
        }
    }

    let (_tmp, synth_root, gen_ms) = build_synthetic_100k_on_disk();
    eprintln!("Generated 100k synthetic store on disk in {gen_ms:.1} ms");
    bench_store("synth-100k (disk)", &synth_root, false);
    let _ = fs::metadata(&synth_root);
}
