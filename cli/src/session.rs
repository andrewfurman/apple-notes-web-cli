//! Private on-disk session storage for `apple-notes-web-cli`.
//! Sessions are stored with 0600 permissions under `~/.config/apple-notes-web-cli/session.json`.

use crate::cookies::StoredCookie;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFile {
    pub version: u32,
    pub updated_at: String,
    #[serde(default)]
    pub setup_url: Option<String>,
    #[serde(default)]
    pub ckdatabasews_url: Option<String>,
    #[serde(default)]
    pub apple_id: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub dsid: Option<String>,
    pub cookies: Vec<StoredCookie>,
}

pub fn default_session_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("apple-notes-web-cli").join("session.json")
}

pub fn load_session(path: &Path) -> Result<SessionFile> {
    if !path.is_file() {
        bail!(
            "no saved session at {}; sign in with: apple-notes-web-cli auth cookies cookies.txt",
            path.display()
        );
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read session file {}", path.display()))?;
    let session: SessionFile = serde_json::from_str(&raw)
        .with_context(|| format!("invalid session JSON in {}", path.display()))?;
    Ok(session)
}

pub fn save_session(path: &Path, session: &SessionFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let json = serde_json::to_string_pretty(session)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)
        .with_context(|| format!("failed to write temporary session file {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
        .with_context(|| format!("failed to replace session file {}", path.display()))?;
    Ok(())
}

pub fn delete_session(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    std::fs::remove_file(path)
        .with_context(|| format!("failed to remove session file {}", path.display()))?;
    Ok(true)
}
