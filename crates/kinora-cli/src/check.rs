use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use facet::Facet;
use kinora::hash::SHORTHASH_LEN;
use kinora::paths::kinora_root;
use kinora_index::{Diagnostic, EdgeScope, EdgeSource, EdgeTarget, Index, IndexOptions};

use crate::common::{find_repo_root, CliError};
use crate::links::edge_source_str;

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct CheckFinding {
    /// `"error"` or `"warning"`.
    pub severity: String,
    pub code: String,
    pub message: String,
    pub id: Option<String>,
    pub root: Option<String>,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub ok: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub findings: Vec<CheckFinding>,
}

impl CheckReport {
    pub fn has_errors(&self) -> bool {
        self.error_count > 0
    }
}

fn short(hex: &str) -> &str {
    &hex[..hex.len().min(SHORTHASH_LEN)]
}

pub fn run_check(cwd: &Path) -> Result<CheckReport, CliError> {
    let repo_root = find_repo_root(cwd)?;
    let kin_root = kinora_root(&repo_root);
    let index = Index::load(&kin_root, IndexOptions::default().with_content_refs(true))?;
    Ok(check_index(&index))
}

pub fn check_index(index: &Index) -> CheckReport {
    let mut findings: Vec<CheckFinding> = Vec::new();

    // 1. Index diagnostics (parse fallbacks, legacy CSV, missing blobs/roots,
    //    reserved link types, invalid link targets, kinograph parse errors, etc.).
    for diag in index.diagnostics() {
        match diag {
            Diagnostic::MissingRootVersions { root, versions } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "missing-root-versions".into(),
                message: format!(
                    "root `{root}` is missing {} ancestor root version(s): {}",
                    versions.len(),
                    versions.iter().map(|v| short(v)).collect::<Vec<_>>().join(", ")
                ),
                id: None,
                root: Some(root),
            }),
            Diagnostic::MissingBlob { hash, context } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "missing-blob".into(),
                message: format!("missing content blob {} ({context})", short(&hash)),
                id: None,
                root: None,
            }),
            Diagnostic::KinographParseError {
                id,
                version,
                reason,
            } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "kinograph-parse-error".into(),
                message: format!(
                    "kinograph {}@{} failed to parse: {reason}",
                    short(&id),
                    short(&version)
                ),
                id: Some(id),
                root: None,
            }),
            Diagnostic::ReservedLinkType {
                event_hash,
                edge_type,
                raw,
            } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "reserved-link-type".into(),
                message: format!(
                    "event {} uses reserved link type `{edge_type}` in `{raw}`",
                    short(&event_hash)
                ),
                id: index.event(&event_hash).map(|e| e.id.clone()),
                root: None,
            }),
            Diagnostic::InvalidLinkTarget { event_hash, raw } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "invalid-link-target".into(),
                message: format!(
                    "event {} has invalid link target `{raw}`",
                    short(&event_hash)
                ),
                id: index.event(&event_hash).map(|e| e.id.clone()),
                root: None,
            }),
            Diagnostic::ForeignSupersedes {
                from_id,
                target_id,
                subject,
            } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "foreign-supersedes".into(),
                message: format!(
                    "kino {} supersedes {} from a different subject (expected {})",
                    short(&from_id),
                    short(&target_id),
                    short(&subject)
                ),
                id: Some(from_id),
                root: None,
            }),
            Diagnostic::SupersedesCycle { subject, members } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "supersedes-cycle".into(),
                message: format!(
                    "supersedes cycle on subject {}: {}",
                    short(&subject),
                    members.iter().map(|m| short(m)).collect::<Vec<_>>().join(", ")
                ),
                id: Some(subject),
                root: None,
            }),
            Diagnostic::SchemaParseError {
                id,
                version,
                reason,
            } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "schema-parse-error".into(),
                message: format!(
                    "schema {}@{} failed to parse: {reason}",
                    short(&id),
                    short(&version)
                ),
                id: Some(id),
                root: None,
            }),
            Diagnostic::SchemaConflict {
                namespace: _,
                key: _,
                declared_types,
                reason,
            } => findings.push(CheckFinding {
                severity: "error".into(),
                code: "schema-conflict".into(),
                message: format!("{reason} (declared: {})", declared_types.join(" vs ")),
                id: None,
                root: None,
            }),
            Diagnostic::ParseFallback {
                event_hash,
                key,
                raw,
                reason,
            } => findings.push(CheckFinding {
                severity: "warning".into(),
                code: "parse-fallback".into(),
                message: format!(
                    "event {} metadata `{key}` fell back to string for `{raw}`: {reason}",
                    short(&event_hash)
                ),
                id: index.event(&event_hash).map(|e| e.id.clone()),
                root: None,
            }),
            Diagnostic::LegacyCsvList {
                event_hash,
                key,
                raw,
            } => findings.push(CheckFinding {
                severity: "warning".into(),
                code: "legacy-csv-list".into(),
                message: format!(
                    "event {} metadata `{key}` uses legacy CSV syntax `{raw}` (use styx sequence)",
                    short(&event_hash)
                ),
                id: index.event(&event_hash).map(|e| e.id.clone()),
                root: None,
            }),
            Diagnostic::NonUtcTime {
                event_hash,
                key,
                raw,
            } => findings.push(CheckFinding {
                severity: "warning".into(),
                code: "non-utc-time".into(),
                message: format!(
                    "event {} metadata `{key}` has non-UTC timestamp `{raw}`",
                    short(&event_hash)
                ),
                id: index.event(&event_hash).map(|e| e.id.clone()),
                root: None,
            }),
        }
    }

    // 2. Root-level disputes and incomplete roots.
    let root_meta = index.root_metadata();
    for ((root, kino_id), versions) in &root_meta.disputed {
        findings.push(CheckFinding {
            severity: "error".into(),
            code: "root-dispute".into(),
            message: format!(
                "root `{root}` has disputed versions for kino {}: {}",
                short(kino_id),
                versions.iter().map(|v| short(v)).collect::<Vec<_>>().join(", ")
            ),
            id: Some(kino_id.clone()),
            root: Some(root.clone()),
        });
    }
    for root in &root_meta.incomplete_roots {
        findings.push(CheckFinding {
            severity: "error".into(),
            code: "incomplete-root".into(),
            message: format!("root `{root}` is incomplete (could not fold all heads)"),
            id: None,
            root: Some(root.clone()),
        });
    }

    // 3. Dangling edges on current tips + contested heads + contested supersedes.
    let mut supersedes_children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut superseded_ids: BTreeSet<String> = BTreeSet::new();
    let all_ids: BTreeSet<String> = index
        .all_events()
        .into_iter()
        .map(|e| e.id.clone())
        .collect();

    for id in all_ids {
        let tips = index.tips(&id);
        let tip_versions: BTreeSet<&str> = tips.iter().map(|e| e.version.as_str()).collect();
        if tip_versions.len() > 1 {
            findings.push(CheckFinding {
                severity: "error".into(),
                code: "contested-heads".into(),
                message: format!(
                    "kino {} has {} concurrent heads: {}",
                    short(&id),
                    tip_versions.len(),
                    tip_versions.iter().map(|v| short(v)).collect::<Vec<_>>().join(", ")
                ),
                id: Some(id.clone()),
                root: None,
            });
        }

        for edge in index.edges_from_with_scope(&id, None, None, EdgeScope::Tip) {
            // Committed root kinographs only record the current head per kino,
            // so prior parent version hashes are normally absent from the
            // active event set after `kinora commit`. Skip `EdgeSource::Parent`
            // here and report dangling content, kinograph, and metadata refs.
            if edge.source != EdgeSource::Parent
                && let EdgeTarget::Unresolved(target_hash) = &edge.target
            {
                findings.push(CheckFinding {
                    severity: "error".into(),
                    code: "dangling-edge".into(),
                    message: format!(
                        "dangling {} `{}` edge from {} to unresolved {}",
                        edge_source_str(edge.source),
                        edge.edge_type,
                        short(&edge.from_id),
                        short(target_hash)
                    ),
                    id: Some(edge.from_id.clone()),
                    root: None,
                });
            }

            if edge.source == EdgeSource::Metadata
                && edge.edge_type == "supersedes"
                && let EdgeTarget::Identity(prev_id) = &edge.target
            {
                superseded_ids.insert(prev_id.clone());
                supersedes_children
                    .entry(prev_id.clone())
                    .or_default()
                    .insert(edge.from_id.clone());
            }
        }
    }

    // Contested supersedes: two or more distinct unsuperseded kinos that both
    // supersede the same predecessor without a merge record resolving them.
    for (prev_id, children) in &supersedes_children {
        let live_children: Vec<&String> = children
            .iter()
            .filter(|c| !superseded_ids.contains(*c))
            .collect();
        if live_children.len() > 1 {
            findings.push(CheckFinding {
                severity: "error".into(),
                code: "contested-supersedes".into(),
                message: format!(
                    "contested supersedes on {}: {} unsuperseded successors ({})",
                    short(prev_id),
                    live_children.len(),
                    live_children.iter().map(|c| short(c)).collect::<Vec<_>>().join(", ")
                ),
                id: Some(prev_id.clone()),
                root: None,
            });
        }
    }

    let error_count = findings.iter().filter(|f| f.severity == "error").count();
    let warning_count = findings.iter().filter(|f| f.severity == "warning").count();

    CheckReport {
        ok: error_count == 0,
        error_count,
        warning_count,
        findings,
    }
}

pub fn format_check_human(report: &CheckReport) -> String {
    let mut out = String::new();
    for f in &report.findings {
        out.push_str(&format!("{}: [{}] {}\n", f.severity, f.code, f.message));
    }
    if report.findings.is_empty() {
        out.push_str("ok: 0 errors, 0 warnings\n");
    } else {
        out.push_str(&format!(
            "summary: {} error(s), {} warning(s)\n",
            report.error_count, report.warning_count
        ));
    }
    out
}

pub fn format_check_json(report: &CheckReport) -> String {
    facet_json::to_string(report).unwrap_or_else(|_| {
        format!(
            "{{\"ok\":{},\"error_count\":{},\"warning_count\":{},\"findings\":[]}}",
            report.ok, report.error_count, report.warning_count
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kinora::init::init;
    use kinora::kino::{store_kino, StoreKinoParams};
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        init(tmp.path(), "https://example.com/x.git").unwrap();
        tmp
    }

    #[test]
    fn check_clean_repo_is_ok() {
        let tmp = repo();
        store_kino(
            &kinora_root(tmp.path()),
            StoreKinoParams {
                kind: "markdown".into(),
                content: b"clean doc".to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "clean".into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap();

        let report = run_check(tmp.path()).unwrap();
        assert!(report.ok);
        assert_eq!(report.error_count, 0);
        assert_eq!(report.warning_count, 0);
        assert!(format_check_human(&report).contains("ok: 0 errors, 0 warnings"));
    }

    #[test]
    fn check_warnings_only_still_ok() {
        let tmp = repo();
        store_kino(
            &kinora_root(tmp.path()),
            StoreKinoParams {
                kind: "markdown".into(),
                content: b"legacy tags".to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([
                    ("name".into(), "doc".into()),
                    ("tags".into(), "alpha,beta".into()),
                    ("draft".into(), "maybe".into()),
                ]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap();

        let report = run_check(tmp.path()).unwrap();
        assert!(report.ok, "warnings alone should keep ok=true: {report:?}");
        assert_eq!(report.error_count, 0);
        assert!(report.warning_count >= 2);
        assert!(report.findings.iter().any(|f| f.code == "legacy-csv-list"));
        assert!(report.findings.iter().any(|f| f.code == "parse-fallback"));
    }

    #[test]
    fn check_detects_dangling_edge_and_contested_supersedes() {
        let tmp = repo();
        let kin_root = kinora_root(tmp.path());
        let missing = "a".repeat(64);

        let base = store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "markdown".into(),
                content: format!("broken link kino://{missing}").into_bytes(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "base".into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap()
        .event
        .id;

        // Two unsuperseded records both superseding `base` -> contested supersedes.
        for label in ["branch-a", "branch-b"] {
            store_kino(
                &kin_root,
                StoreKinoParams {
                    kind: "markdown".into(),
                    content: label.as_bytes().to_vec(),
                    author: "yj".into(),
                    provenance: "test".into(),
                    ts: "2026-04-18T10:01:00Z".into(),
                    metadata: BTreeMap::from([("supersedes".into(), format!("({base})"))]),
                    id: None,
                    parents: vec![],
                },
            )
            .unwrap();
        }

        let report = run_check(tmp.path()).unwrap();
        assert!(!report.ok);
        assert!(report.has_errors());
        assert!(report.findings.iter().any(|f| f.code == "dangling-edge"));
        assert!(report
            .findings
            .iter()
            .any(|f| f.code == "contested-supersedes"));

        let json = format_check_json(&report);
        assert!(json.contains("\"ok\":false"));
        assert!(json.contains("\"dangling-edge\""));
        assert!(json.contains("\"contested-supersedes\""));
    }

    #[test]
    fn check_detects_contested_heads_on_forked_kino() {
        let tmp = repo();
        let kin_root = kinora_root(tmp.path());
        let base = store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "markdown".into(),
                content: b"v1".to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "forked".into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap();

        for (body, ts) in [("branch-1", "2026-04-18T10:01:00Z"), ("branch-2", "2026-04-18T10:02:00Z")] {
            store_kino(
                &kin_root,
                StoreKinoParams {
                    kind: "markdown".into(),
                    content: body.as_bytes().to_vec(),
                    author: "yj".into(),
                    provenance: "test".into(),
                    ts: ts.into(),
                    metadata: BTreeMap::from([("name".into(), "forked".into())]),
                    id: Some(base.event.id.clone()),
                    parents: vec![base.event.hash.clone()],
                },
            )
            .unwrap();
        }

        let report = run_check(tmp.path()).unwrap();
        assert!(!report.ok);
        assert!(report.findings.iter().any(|f| f.code == "contested-heads"));
    }

    #[test]
    fn check_reports_schema_conflict_as_error() {
        let tmp = repo();
        let kin_root = kinora_root(tmp.path());
        store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "schema".into(),
                content: b"namespace dup\nkeys {\n  x int\n}\n".to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "dup-a".into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap();
        store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "schema".into(),
                content: b"namespace dup\nkeys {\n  x bool\n}\n".to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:01:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "dup-b".into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap();

        let report = run_check(tmp.path()).unwrap();
        assert!(!report.ok);
        assert!(report.findings.iter().any(|f| f.code == "schema-conflict"));
    }
}
