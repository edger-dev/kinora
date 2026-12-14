use std::path::Path;

use facet::Facet;
use kinora::hash::SHORTHASH_LEN;
use kinora::paths::kinora_root;
use kinora::resolve::ResolveError;
use kinora_index::{Edge, EdgeScope, EdgeSource, EdgeTarget, Index, IndexOptions};

use crate::common::{find_repo_root, CliError};
use crate::resolve::{looks_like_hash, resolve_name_in_index};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDirection {
    Outgoing,
    Incoming,
}

pub struct LinksRunArgs {
    pub target: String,
    pub source: Option<String>,
    pub edge_type: Option<String>,
    pub history: bool,
    pub direction: LinkDirection,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct LinkEntryJson {
    pub from_id: String,
    pub from_version: String,
    pub from_is_tip: bool,
    pub source: String,
    pub edge_type: String,
    pub target_kind: String,
    pub target: String,
    pub to_version: Option<String>,
    pub from_name: Option<String>,
    pub target_name: Option<String>,
}

pub fn parse_edge_source(s: &str) -> Result<EdgeSource, CliError> {
    match s {
        "content" => Ok(EdgeSource::Content),
        "kinograph" => Ok(EdgeSource::Kinograph),
        "metadata" => Ok(EdgeSource::Metadata),
        "parent" => Ok(EdgeSource::Parent),
        other => Err(CliError::InvalidEdgeSource {
            got: other.to_owned(),
        }),
    }
}

pub fn edge_source_str(source: EdgeSource) -> &'static str {
    match source {
        EdgeSource::Content => "content",
        EdgeSource::Kinograph => "kinograph",
        EdgeSource::Metadata => "metadata",
        EdgeSource::Parent => "parent",
    }
}

pub fn run_links(cwd: &Path, args: LinksRunArgs) -> Result<Vec<LinkEntryJson>, CliError> {
    let repo_root = find_repo_root(cwd)?;
    let kin_root = kinora_root(&repo_root);
    let source = match args.source.as_deref() {
        Some(s) => Some(parse_edge_source(s)?),
        None => None,
    };
    let scope = if args.history {
        EdgeScope::All
    } else {
        EdgeScope::Tip
    };

    let index = Index::load(&kin_root, IndexOptions::default())?;

    let target_id = if looks_like_hash(&args.target) {
        if args.direction == LinkDirection::Outgoing && !index.contains_id(&args.target) {
            return Err(CliError::Resolve(ResolveError::NotFound {
                query: args.target,
            }));
        }
        args.target.clone()
    } else {
        resolve_name_in_index(&index, &args.target)?
    };

    let mut edges: Vec<&Edge> = match args.direction {
        LinkDirection::Outgoing => index.edges_from_with_scope(
            &target_id,
            source,
            args.edge_type.as_deref(),
            scope,
        ),
        LinkDirection::Incoming => index.edges_to_with_scope(
            &target_id,
            source,
            args.edge_type.as_deref(),
            scope,
        ),
    };

    edges.sort_by(|a, b| {
        (
            a.source,
            a.edge_type.as_str(),
            a.from_id.as_str(),
            a.from_version.as_str(),
            a.target.as_str(),
            a.to_version.as_deref(),
        )
            .cmp(&(
                b.source,
                b.edge_type.as_str(),
                b.from_id.as_str(),
                b.from_version.as_str(),
                b.target.as_str(),
                b.to_version.as_deref(),
            ))
    });

    Ok(edges
        .into_iter()
        .map(|edge| {
            let (target_kind, target_hash, target_name) = match &edge.target {
                EdgeTarget::Identity(id) => ("identity", id.clone(), tip_name(&index, id)),
                EdgeTarget::Version(v) => ("version", v.clone(), None),
                EdgeTarget::Unresolved(h) => ("unresolved", h.clone(), None),
            };
            let from_name = tip_name(&index, &edge.from_id);
            LinkEntryJson {
                from_id: edge.from_id.clone(),
                from_version: edge.from_version.clone(),
                from_is_tip: edge.from_is_tip,
                source: edge_source_str(edge.source).to_owned(),
                edge_type: edge.edge_type.clone(),
                target_kind: target_kind.to_owned(),
                target: target_hash,
                to_version: edge.to_version.clone(),
                from_name,
                target_name,
            }
        })
        .collect())
}

fn tip_name(index: &Index, id: &str) -> Option<String> {
    index
        .tips(id)
        .into_iter()
        .find_map(|e| e.metadata.get("name").cloned())
}

fn short(hex: &str) -> &str {
    &hex[..hex.len().min(SHORTHASH_LEN)]
}

pub fn format_links_human(entries: &[LinkEntryJson], direction: LinkDirection) -> String {
    let mut out = String::new();
    for entry in entries {
        let pin = entry
            .to_version
            .as_deref()
            .map(|v| format!("@{}", short(v)))
            .unwrap_or_default();
        let hist = if entry.from_is_tip {
            String::new()
        } else {
            format!(" [from {}]", short(&entry.from_version))
        };
        match direction {
            LinkDirection::Outgoing => {
                let status = if entry.target_kind == "unresolved" {
                    "(unresolved) "
                } else {
                    ""
                };
                let name = entry
                    .target_name
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "{:<9}  {:<12}  -> {}{}{}{}{}\n",
                    entry.source,
                    entry.edge_type,
                    status,
                    short(&entry.target),
                    pin,
                    name,
                    hist
                ));
            }
            LinkDirection::Incoming => {
                let name = entry
                    .from_name
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "{:<9}  {:<12}  <- {}{}{}{}\n",
                    entry.source,
                    entry.edge_type,
                    short(&entry.from_id),
                    name,
                    pin,
                    hist
                ));
            }
        }
    }
    out
}

pub fn format_links_json(entries: &[LinkEntryJson]) -> String {
    facet_json::to_string(&entries.to_vec()).unwrap_or_else(|_| "[]".to_owned())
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
    fn links_and_backlinks_filter_by_source_type_and_history() {
        let tmp = repo();
        let kin_root = kinora_root(tmp.path());

        let target = store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "markdown".into(),
                content: b"target body".to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "target".into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap()
        .event
        .id;

        // Birth version of `src` has a metadata `links` edge (`blocks:<target>`).
        let src_v1 = store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "markdown".into(),
                content: b"v1 without content ref".to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:01:00Z".into(),
                metadata: BTreeMap::from([
                    ("name".into(), "src".into()),
                    ("links".into(), format!("(blocks:{target})")),
                ]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap();

        // v2 of `src` drops the `links` metadata and adds a `kino://` content ref.
        store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "markdown".into(),
                content: format!("see kino://{target}").into_bytes(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:02:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "src".into())]),
                id: Some(src_v1.event.id.clone()),
                parents: vec![src_v1.event.hash.clone()],
            },
        )
        .unwrap();

        // Tip-only outgoing links from `src` (resolved by name): content ref + parent edge.
        let tip_content = run_links(
            tmp.path(),
            LinksRunArgs {
                target: "src".into(),
                source: Some("content".into()),
                edge_type: None,
                history: false,
                direction: LinkDirection::Outgoing,
            },
        )
        .unwrap();
        assert_eq!(tip_content.len(), 1);
        assert_eq!(tip_content[0].edge_type, "ref");
        assert_eq!(tip_content[0].target, target);
        assert_eq!(tip_content[0].target_name.as_deref(), Some("target"));

        // Tip-only metadata `blocks` link is gone on v2.
        let tip_blocks = run_links(
            tmp.path(),
            LinksRunArgs {
                target: "src".into(),
                source: Some("metadata".into()),
                edge_type: Some("blocks".into()),
                history: false,
                direction: LinkDirection::Outgoing,
            },
        )
        .unwrap();
        assert!(tip_blocks.is_empty());

        // With --history, v1's metadata `blocks` link appears.
        let hist_blocks = run_links(
            tmp.path(),
            LinksRunArgs {
                target: "src".into(),
                source: Some("metadata".into()),
                edge_type: Some("blocks".into()),
                history: true,
                direction: LinkDirection::Outgoing,
            },
        )
        .unwrap();
        assert_eq!(hist_blocks.len(), 1);
        assert!(!hist_blocks[0].from_is_tip);
        assert_eq!(hist_blocks[0].target, target);

        // Backlinks to `target` by name (tip-only): finds content ref from `src`.
        let back = run_links(
            tmp.path(),
            LinksRunArgs {
                target: "target".into(),
                source: None,
                edge_type: None,
                history: false,
                direction: LinkDirection::Incoming,
            },
        )
        .unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].source, "content");
        assert_eq!(back[0].from_id, src_v1.event.id);
        assert_eq!(back[0].from_name.as_deref(), Some("src"));

        // Backlinks with --history finds both content ref and historical metadata `blocks`.
        let back_hist = run_links(
            tmp.path(),
            LinksRunArgs {
                target: "target".into(),
                source: None,
                edge_type: None,
                history: true,
                direction: LinkDirection::Incoming,
            },
        )
        .unwrap();
        assert_eq!(back_hist.len(), 2);

        let json = format_links_json(&back_hist);
        assert!(json.contains("\"blocks\""));
        assert!(json.contains("\"content\""));
    }

    #[test]
    fn links_rejects_invalid_source() {
        let tmp = repo();
        let err = run_links(
            tmp.path(),
            LinksRunArgs {
                target: "nonexistent".into(),
                source: Some("bogus".into()),
                edge_type: None,
                history: false,
                direction: LinkDirection::Outgoing,
            },
        )
        .unwrap_err();
        assert!(matches!(err, CliError::InvalidEdgeSource { .. }));
    }

    #[test]
    fn backlinks_finds_incoming_edges_to_unresolved_hash() {
        let tmp = repo();
        let kin_root = kinora_root(tmp.path());
        let missing = "b".repeat(64);
        let src = store_kino(
            &kin_root,
            StoreKinoParams {
                kind: "markdown".into(),
                content: format!("dangling kino://{missing}").into_bytes(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([("name".into(), "caller".into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap()
        .event
        .id;

        let back = run_links(
            tmp.path(),
            LinksRunArgs {
                target: missing,
                source: None,
                edge_type: None,
                history: false,
                direction: LinkDirection::Incoming,
            },
        )
        .unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].from_id, src);
        assert_eq!(back[0].target_kind, "unresolved");
    }
}
