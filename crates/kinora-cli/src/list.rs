use std::collections::BTreeSet;
use std::path::Path;

use facet::Facet;
use kinora::hash::SHORTHASH_LEN;
use kinora::paths::kinora_root;
use kinora_index::{Index, IndexOptions};

use crate::common::{find_repo_root, CliError};

const INFRA_KINDS: &[&str] = &["root", "commit-archive"];

pub struct ListRunArgs {
    pub root: Option<String>,
}

#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct ListEntry {
    pub id: String,
    pub versions: Vec<String>,
    pub name: Option<String>,
    pub kind: String,
    pub roots: Vec<String>,
}

pub fn run_list(cwd: &Path, args: ListRunArgs) -> Result<Vec<ListEntry>, CliError> {
    let repo_root = find_repo_root(cwd)?;
    let kin_root = kinora_root(&repo_root);
    let index = Index::load(&kin_root, IndexOptions::default())?;
    Ok(collect_list_entries(&index, args.root.as_deref()))
}

pub fn collect_list_entries(index: &Index, root_filter: Option<&str>) -> Vec<ListEntry> {
    let owners = &index.root_metadata().owners;
    let all_ids: BTreeSet<String> = index
        .all_events()
        .into_iter()
        .map(|e| e.id.clone())
        .collect();
    let mut entries = Vec::new();

    for id in all_ids {
        let roots: Vec<String> = owners
            .get(&id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();

        if let Some(wanted) = root_filter
            && !roots.iter().any(|r| r == wanted)
        {
            continue;
        }

        let tips = index.tips(&id);
        if tips.is_empty() {
            continue;
        }

        let kind = tips
            .first()
            .map(|e| e.kind.clone())
            .unwrap_or_default();
        if INFRA_KINDS.contains(&kind.as_str()) {
            continue;
        }

        let versions: Vec<String> = tips
            .iter()
            .map(|e| e.version.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let name = tips
            .iter()
            .find_map(|e| e.metadata.get("name").cloned());

        entries.push(ListEntry {
            id,
            versions,
            name,
            kind,
            roots,
        });
    }

    entries
}

fn short(hex: &str) -> &str {
    &hex[..hex.len().min(SHORTHASH_LEN)]
}

pub fn format_list_human(entries: &[ListEntry]) -> String {
    let mut out = String::new();
    for entry in entries {
        let vers = entry
            .versions
            .iter()
            .map(|v| short(v))
            .collect::<Vec<_>>()
            .join(",");
        let name = entry.name.as_deref().unwrap_or("-");
        out.push_str(&format!(
            "{}  {}  {:<10}  {}\n",
            short(&entry.id),
            vers,
            entry.kind,
            name
        ));
    }
    out
}

pub fn format_list_json(entries: &[ListEntry]) -> String {
    facet_json::to_string(&entries.to_vec()).unwrap_or_else(|_| "[]".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kinora::commit::{commit_all, CommitParams};
    use kinora::init::init;
    use kinora::kino::{store_kino, StoreKinoParams};
    use kinora::paths::config_path;
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    fn repo_with_roots() -> TempDir {
        let tmp = TempDir::new().unwrap();
        init(tmp.path(), "https://example.com/x.git").unwrap();
        let kin_root = kinora_root(tmp.path());
        fs::write(
            config_path(&kin_root),
            "repo-url \"https://example.com/x.git\"\nroots {\n  inbox { policy \"never\" }\n  specs { policy \"never\" }\n  empty { policy \"never\" }\n}\n",
        )
        .unwrap();
        tmp
    }

    fn store_doc(tmp: &TempDir, name: &str, content: &[u8]) -> String {
        store_kino(
            &kinora_root(tmp.path()),
            StoreKinoParams {
                kind: "markdown".into(),
                content: content.to_vec(),
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:00:00Z".into(),
                metadata: BTreeMap::from([("name".into(), name.into())]),
                id: None,
                parents: vec![],
            },
        )
        .unwrap()
        .event
        .id
    }

    #[test]
    fn list_empty_root_returns_empty_without_error() {
        let tmp = repo_with_roots();
        let entries = run_list(
            tmp.path(),
            ListRunArgs {
                root: Some("empty".into()),
            },
        )
        .unwrap();
        assert!(entries.is_empty());
        assert_eq!(format_list_human(&entries), "");
        assert_eq!(format_list_json(&entries), "[]");
    }

    #[test]
    fn list_all_and_by_root_reports_id_version_name_kind() {
        let tmp = repo_with_roots();
        let id = store_doc(&tmp, "alpha", b"hello alpha");
        commit_all(
            &kinora_root(tmp.path()),
            CommitParams {
                author: "yj".into(),
                provenance: "test".into(),
                ts: "2026-04-18T10:01:00Z".into(),
            },
        )
        .unwrap();

        let all = run_list(tmp.path(), ListRunArgs { root: None }).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, id);
        assert_eq!(all[0].versions, vec![id.clone()]);
        assert_eq!(all[0].name.as_deref(), Some("alpha"));
        assert_eq!(all[0].kind, "markdown");
        assert_eq!(all[0].roots, vec!["inbox".to_owned()]);

        let inbox = run_list(
            tmp.path(),
            ListRunArgs {
                root: Some("inbox".into()),
            },
        )
        .unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].id, id);

        let specs = run_list(
            tmp.path(),
            ListRunArgs {
                root: Some("specs".into()),
            },
        )
        .unwrap();
        assert!(specs.is_empty());

        let human = format_list_human(&inbox);
        assert!(human.contains(&id[..8]));
        assert!(human.contains("markdown"));
        assert!(human.contains("alpha"));

        let json = format_list_json(&inbox);
        assert!(json.contains(&id));
        assert!(json.contains("\"alpha\""));
    }
}
