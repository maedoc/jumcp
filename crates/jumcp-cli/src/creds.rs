use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub hub_url: String,
    pub pair_id: String,
    pub runner_token: String,
    pub mcp_token: String,
    pub mcp_url: String,
    pub mcp_url_bearer: String,
    pub runner_ws: String,
}

pub fn default_config_path() -> anyhow::Result<PathBuf> {
    let base = dirs::config_dir().context("cannot determine config directory")?;
    Ok(base.join("jumcp").join("credentials.json"))
}

pub fn load(path: &Path) -> anyhow::Result<Credentials> {
    let data = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read credentials at {}", path.display()))?;
    let creds: Credentials = serde_json::from_str(&data)?;
    Ok(creds)
}

pub fn save(path: &Path, creds: &Credentials) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let body = serde_json::to_string_pretty(creds)?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, body)?;
    }
    Ok(())
}
