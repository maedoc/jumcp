use std::path::{Component, Path, PathBuf};

use jumcp_wire::JobError;

#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(dir: &Path) -> anyhow::Result<Self> {
        let root = std::fs::canonicalize(dir)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn relative_display(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    }

    /// Resolve an existing file or directory inside the workspace, blocking symlink escapes.
    pub fn resolve_existing(&self, raw: &str, allow_root: bool) -> Result<PathBuf, JobError> {
        let rel = normalize_rel(raw, allow_root)?;
        let candidate = self.root.join(&rel);
        let canon = std::fs::canonicalize(&candidate).map_err(|_| {
            JobError::with_hint(
                "not_found",
                format!("path not found: {raw}"),
                "call file_list to inspect the workspace",
            )
        })?;
        if !canon.starts_with(&self.root) {
            return Err(JobError::new(
                "forbidden",
                format!("path escapes workspace root: {raw}"),
            ));
        }
        if !allow_root && canon == self.root {
            return Err(JobError::new(
                "forbidden",
                format!("cannot operate on workspace root: {raw}"),
            ));
        }
        Ok(canon)
    }

    /// Resolve a target path for deletion without following a final symlink (so deleting a
    /// symlink unlinks the symlink itself rather than deleting its target).
    pub fn resolve_for_delete(&self, raw: &str) -> Result<PathBuf, JobError> {
        let rel = normalize_rel(raw, false)?;
        let candidate = self.root.join(&rel);
        let meta = std::fs::symlink_metadata(&candidate).map_err(|_| {
            JobError::with_hint(
                "not_found",
                format!("path not found: {raw}"),
                "call file_list to inspect the workspace",
            )
        })?;
        if meta.file_type().is_symlink() {
            let parent = candidate.parent().ok_or_else(|| {
                JobError::new("forbidden", format!("cannot operate on workspace root: {raw}"))
            })?;
            let canon_parent = std::fs::canonicalize(parent).map_err(|e| {
                JobError::new("io_error", format!("cannot resolve path {raw}: {e}"))
            })?;
            if !canon_parent.starts_with(&self.root) {
                return Err(JobError::new(
                    "forbidden",
                    format!("path escapes workspace root: {raw}"),
                ));
            }
            let name = candidate.file_name().ok_or_else(|| {
                JobError::new("forbidden", format!("invalid path: {raw}"))
            })?;
            return Ok(canon_parent.join(name));
        }
        self.resolve_existing(raw, false)
    }

    /// Resolve a target path for writing/mkdir/move destination, verifying no ancestor or
    /// dangling symlink escapes root.
    pub fn resolve_for_write(&self, raw: &str) -> Result<PathBuf, JobError> {
        let rel = normalize_rel(raw, false)?;
        let candidate = self.root.join(&rel);

        // Walk up using symlink_metadata (lstat) so dangling symlinks are detected and never
        // followed into arbitrary paths outside the workspace.
        let mut probe = candidate.as_path();
        let mut suffix_parts = Vec::new();
        loop {
            if let Ok(meta) = std::fs::symlink_metadata(probe) {
                if meta.file_type().is_symlink() {
                    return Err(JobError::new(
                        "forbidden",
                        format!("refusing to write through symlink: {raw}"),
                    ));
                }
                let canon_ancestor = std::fs::canonicalize(probe).map_err(|e| {
                    JobError::new("io_error", format!("cannot resolve path {raw}: {e}"))
                })?;
                if !canon_ancestor.starts_with(&self.root) {
                    return Err(JobError::new(
                        "forbidden",
                        format!("path escapes workspace root: {raw}"),
                    ));
                }
                let mut out = canon_ancestor;
                for part in suffix_parts.into_iter().rev() {
                    out.push(part);
                }
                if out == self.root {
                    return Err(JobError::new(
                        "forbidden",
                        format!("cannot operate on workspace root: {raw}"),
                    ));
                }
                return Ok(out);
            }
            let Some(name) = probe.file_name() else {
                break;
            };
            suffix_parts.push(name.to_os_string());
            let Some(parent) = probe.parent() else {
                break;
            };
            probe = parent;
        }
        Err(JobError::new("forbidden", format!("invalid path: {raw}")))
    }
}

pub fn normalize_rel(raw: &str, allow_root: bool) -> Result<PathBuf, JobError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
        if allow_root {
            return Ok(PathBuf::new());
        }
        return Err(JobError::new(
            "invalid_argument",
            "path must refer to an entry inside the workspace",
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(JobError::new(
            "forbidden",
            "absolute paths are not allowed; pass a workspace-relative path",
        ));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(JobError::new(
                    "forbidden",
                    format!("path traversal is not allowed: {raw}"),
                ));
            }
        }
    }
    if out.as_os_str().is_empty() && !allow_root {
        return Err(JobError::new(
            "invalid_argument",
            "path must refer to an entry inside the workspace",
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_traversal_and_root_delete_and_symlinks() {
        let base = std::env::temp_dir().join(format!("jumcp_sb_{}", std::process::id()));
        let ws_dir = base.join("ws");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();

        let ws = Workspace::new(&ws_dir).unwrap();
        assert!(ws.resolve_existing(".", false).is_err());
        assert!(ws.resolve_existing("../outside/secret.txt", false).is_err());
        assert!(ws.resolve_for_write("/etc/passwd").is_err());
        assert!(ws.resolve_for_write("../escape.txt").is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, ws_dir.join("link_out")).unwrap();
            let err = ws.resolve_existing("link_out/secret.txt", false).unwrap_err();
            assert_eq!(err.code, "forbidden");
            let err_w = ws.resolve_for_write("link_out/new.txt").unwrap_err();
            assert_eq!(err_w.code, "forbidden");

            // Dangling symlink pointing outside workspace must be rejected on write
            std::os::unix::fs::symlink(outside.join("dangling_new.txt"), ws_dir.join("dangling")).unwrap();
            let err_d = ws.resolve_for_write("dangling").unwrap_err();
            assert_eq!(err_d.code, "forbidden");

            // Self-symlink pointing to workspace root must be rejected when allow_root=false
            std::os::unix::fs::symlink(&ws_dir, ws_dir.join("self_root")).unwrap();
            let err_r = ws.resolve_existing("self_root", false).unwrap_err();
            assert_eq!(err_r.code, "forbidden");
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
