use std::fs;
use std::io;
use std::path::Path;

use kinora::paths::{roots_dir, staged_dir, STAGED_EXT};

use crate::types::IndexError;

/// Exact fingerprint of a `.kinora/` store's indexable state.
///
/// Covers:
/// - all stream entry filenames under `.kinora/roots/<name>/<ts>-<hash>.styxl`
/// - bodies of all legacy pointers (`.kinora/roots/<name>`), interrupted-migration
///   aside copies (`.kinora/roots/.<name>.legacy`), and git merge-conflict copies
///   (`.kinora/roots/<name>~<branch>`)
/// - all staged event filenames from a sharded walk of `.kinora/staged/<ab>/*.jsonl`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StoreFingerprint(pub [u8; 32]);

impl StoreFingerprint {
    /// Compute the current store fingerprint for `kinora_root` (the `.kinora` dir).
    pub fn compute(kinora_root: &Path) -> Result<Self, IndexError> {
        let mut tokens: Vec<String> = Vec::new();
        collect_roots_tokens(kinora_root, &mut tokens)?;
        collect_staged_tokens(kinora_root, &mut tokens)?;
        tokens.sort();

        let mut hasher = blake3::Hasher::new();
        for tok in &tokens {
            hasher.update(tok.as_bytes());
            hasher.update(b"\0");
        }
        Ok(Self(*hasher.finalize().as_bytes()))
    }

    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for b in self.0 {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }
}

/// Mirror `kinora::roots`'s discovery rules: streams, legacy pointers,
/// `.<name>.legacy` aside copies, and `<name>~<branch>` conflict copies.
fn collect_roots_tokens(kinora_root: &Path, tokens: &mut Vec<String>) -> Result<(), IndexError> {
    let dir = roots_dir(kinora_root);
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let ft = entry.file_type()?;

        if name.starts_with('.') {
            if name.ends_with(".legacy") && ft.is_file() {
                let body = fs::read_to_string(entry.path())?;
                tokens.push(format!("R:aside:{name}:{}", body.trim_end_matches(['\r', '\n'])));
            }
            continue;
        }

        if ft.is_dir() {
            // Stream root directory: collect every stream entry filename.
            let sub = fs::read_dir(entry.path())?;
            for item in sub {
                let item = item?;
                if let Some(fname) = item.file_name().to_str() {
                    tokens.push(format!("R:stream:{name}/{fname}"));
                }
            }
        } else if ft.is_file() {
            // Legacy pointer (`roots/<name>`) or git conflict copy (`roots/<name>~<branch>`).
            let body = fs::read_to_string(entry.path())?;
            tokens.push(format!("R:ptr:{name}:{}", body.trim_end_matches(['\r', '\n'])));
        }
    }
    Ok(())
}

/// Sharded directory walk of `.kinora/staged/<ab>/*.jsonl`.
fn collect_staged_tokens(kinora_root: &Path, tokens: &mut Vec<String>) -> Result<(), IndexError> {
    let dir = staged_dir(kinora_root);
    let shards = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    for shard in shards {
        let shard = shard?;
        if !shard.file_type()?.is_dir() {
            continue;
        }
        let Some(shard_name) = shard.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        for entry in fs::read_dir(shard.path())? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some(STAGED_EXT) {
                continue;
            }
            if let Some(fname) = entry.file_name().to_str() {
                tokens.push(format!("S:{shard_name}/{fname}"));
            }
        }
    }
    Ok(())
}
