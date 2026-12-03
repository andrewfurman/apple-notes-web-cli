//! Private incremental CloudKit sync cache for `apple-notes-web-cli`.
//! Stores per-zone `syncToken` plus cached folders and notes with 0600 permissions
//! so repeat commands only pull incremental deltas from iCloud.

use crate::icloud::{NoteFolder, NoteItem};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncCache {
    pub version: u32,
    #[serde(default)]
    pub sync_tokens: BTreeMap<String, String>,
    #[serde(default)]
    pub folders: BTreeMap<String, NoteFolder>,
    #[serde(default)]
    pub notes: BTreeMap<String, NoteItem>,
}

pub fn default_cache_path() -> PathBuf {
    let base = dirs::cache_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("apple-notes-web-cli").join("sync-cache.json")
}

pub fn load_cache(path: &Path) -> SyncCache {
    if !path.is_file() {
        return SyncCache {
            version: 1,
            ..Default::default()
        };
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|c: &SyncCache| c.version == 1)
        .unwrap_or(SyncCache {
            version: 1,
            ..Default::default()
        })
}

pub fn save_cache(path: &Path, cache: &SyncCache) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(json) = serde_json::to_string(cache) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, path);
        }
    }
}
