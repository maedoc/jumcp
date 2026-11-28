use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use globset::Glob;
use jupychat_wire::{JobError, RunnerToHub};
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::sandbox::Workspace;

const SAFE_ENV_KEYS: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TERM", "TMPDIR", "TZ",
];

#[derive(Debug)]
pub struct ToolExecution {
    pub ok: bool,
    pub content: Vec<Value>,
    pub structured: Option<Map<String, Value>>,
    pub error: Option<JobError>,
}

impl ToolExecution {
    fn ok(text: impl Into<String>, structured: Value) -> Self {
        let map = structured.as_object().cloned();
        Self {
            ok: true,
            content: vec![json!({ "type": "text", "text": text.into() })],
            structured: map,
            error: None,
        }
    }

    fn err(err: JobError) -> Self {
        let text = match &err.hint {
            Some(h) if !h.is_empty() => format!("{}\n{}", err.message, h),
            _ => err.message.clone(),
        };
        Self {
            ok: false,
            content: vec![json!({ "type": "text", "text": text })],
            structured: None,
            error: Some(err),
        }
    }
}

#[derive(Clone)]
pub struct ToolExecutor {
    pub workspace: Workspace,
    pub allow_exec: bool,
    pub pass_env: Vec<String>,
    pub exec_timeout: Duration,
    pub max_output_bytes: usize,
}

impl ToolExecutor {
    pub async fn execute(
        &self,
        job_id: &str,
        kind: &str,
        args: &Map<String, Value>,
        progress_tx: Option<mpsc::Sender<RunnerToHub>>,
        cancel: CancellationToken,
    ) -> ToolExecution {
        match kind {
            "site_info" => ToolExecution::ok(
                format!(
                    "workspace: {}\nallow_exec: {}",
                    self.workspace.root().display(),
                    self.allow_exec
                ),
                json!({
                    "workspace": self.workspace.root().display().to_string(),
                    "allow_exec": self.allow_exec,
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                }),
            ),
            "file_list" => self.file_list(args),
            "file_read" => self.file_read(args),
            "file_write" => self.file_write(args),
            "file_stat" => self.file_stat(args),
            "file_delete" => self.file_delete(args),
            "file_move" => self.file_move(args),
            "file_mkdir" => self.file_mkdir(args),
            "grep" => self.grep(args),
            "find" => self.find(args),
            "exec" => self.run_exec(job_id, args, false, progress_tx, cancel).await,
            "bash" => self.run_exec(job_id, args, true, progress_tx, cancel).await,
            other => ToolExecution::err(JobError::new(
                "unknown_tool",
                format!("unsupported tool in CLI runner: {other}"),
            )),
        }
    }

    fn file_list(&self, args: &Map<String, Value>) -> ToolExecution {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
        let dir = match self.workspace.resolve_existing(raw, true) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            return ToolExecution::err(JobError::new("not_found", format!("cannot list {raw}")));
        };
        let mut entries = Vec::new();
        let mut lines = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let rel = self.workspace.relative_display(&path);
            let name = entry.file_name().to_string_lossy().to_string();
            let meta = entry.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let kind = if is_dir { "directory" } else { "file" };
            let size = if is_dir {
                Value::Null
            } else {
                meta.map(|m| json!(m.len())).unwrap_or(Value::Null)
            };
            lines.push(format!("{} {rel}", if is_dir { "dir " } else { "file" }));
            entries.push(json!({ "name": name, "path": rel, "type": kind, "size": size }));
        }
        lines.sort();
        let text = if lines.is_empty() {
            "(empty)".to_string()
        } else {
            lines.join("\n")
        };
        ToolExecution::ok(text, json!({ "path": raw, "entries": entries }))
    }

    fn file_read(&self, args: &Map<String, Value>) -> ToolExecution {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
        if raw.is_empty() {
            return ToolExecution::err(JobError::new("invalid_argument", "missing path"));
        }
        let target = match self.workspace.resolve_existing(raw, false) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .unwrap_or(20_000)
            .clamp(100, 200_000) as usize;
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let enc_req = args
            .get("encoding")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let binary_ext = is_binary_ext(raw);
        let as_base64 = enc_req == "base64" || (enc_req == "auto" && binary_ext);

        let Ok(bytes) = std::fs::read(&target) else {
            return ToolExecution::err(JobError::new("not_found", format!("could not read {raw}")));
        };
        let size = bytes.len();
        let text = if as_base64 {
            base64_encode(&bytes)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };

        let chars: Vec<char> = text.chars().collect();
        let total_chars = chars.len();
        let start = offset.min(total_chars);
        let end = (start + max_chars).min(total_chars);
        let body: String = chars[start..end].iter().collect();
        let next = (end < total_chars).then_some(end);

        let display = if body.is_empty() {
            if total_chars > 0 {
                format!("(offset {offset} is past the end; {total_chars} chars total)")
            } else {
                "(empty file)".to_string()
            }
        } else {
            body.clone()
        };

        ToolExecution::ok(
            display,
            json!({
                "path": raw,
                "offset": offset,
                "chars": total_chars,
                "size": size,
                "encoding": if as_base64 { "base64" } else { "utf8" },
                "truncated": next.is_some(),
                "next_offset": next,
                "content": body,
            }),
        )
    }

    fn file_write(&self, args: &Map<String, Value>) -> ToolExecution {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
        if raw.is_empty() {
            return ToolExecution::err(JobError::new("invalid_argument", "missing path"));
        }
        let target = match self.workspace.resolve_for_write(raw) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("overwrite");
        let payload = args
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if let Some(parent) = target.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return ToolExecution::err(JobError::new("io_error", e.to_string()));
            }
        }

        if mode == "overwrite" {
            if let Err(e) = std::fs::write(&target, &payload) {
                return ToolExecution::err(JobError::new("io_error", e.to_string()));
            }
            return ToolExecution::ok(
                format!("wrote {raw}"),
                json!({
                    "path": raw,
                    "mode": mode,
                    "chars": payload.chars().count(),
                    "lines": payload.split('\n').count(),
                }),
            );
        }

        if !matches!(mode, "append" | "replace" | "lines") {
            return ToolExecution::err(JobError::new(
                "invalid_argument",
                format!("unknown mode: {mode}"),
            ));
        }

        let mut text = std::fs::read_to_string(&target).unwrap_or_default();
        let mut extra = Map::new();

        match mode {
            "append" => text.push_str(&payload),
            "replace" => {
                let Some(edits) = args.get("edits").and_then(Value::as_array) else {
                    return ToolExecution::err(JobError::new(
                        "invalid_argument",
                        "replace mode needs edits",
                    ));
                };
                if edits.is_empty() {
                    return ToolExecution::err(JobError::new(
                        "invalid_argument",
                        "replace mode needs edits",
                    ));
                }
                for (i, edit) in edits.iter().enumerate() {
                    let old_t = edit.get("old_text").and_then(Value::as_str).unwrap_or("");
                    let new_t = edit.get("new_text").and_then(Value::as_str).unwrap_or("");
                    if old_t.is_empty() {
                        return ToolExecution::err(JobError::new(
                            "invalid_argument",
                            format!("edit {i}: old_text is empty"),
                        ));
                    }
                    if !text.contains(old_t) {
                        return ToolExecution::err(JobError::new(
                            "patch_failed",
                            format!("edit {i}: old_text not found in {raw}"),
                        ));
                    }
                    let replace_all = edit
                        .get("replace_all")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if replace_all {
                        text = text.replace(old_t, new_t);
                    } else {
                        text = text.replacen(old_t, new_t, 1);
                    }
                }
                extra.insert("edits".into(), json!(edits.len()));
            }
            "lines" => {
                let start = args
                    .get("start_line")
                    .and_then(Value::as_i64)
                    .unwrap_or(1)
                    .max(1) as usize;
                let end_raw = args
                    .get("end_line")
                    .and_then(Value::as_i64)
                    .unwrap_or(start as i64);
                let end = end_raw.max((start as i64) - 1);

                let mut lines: Vec<&str> = text.split('\n').collect();
                if start > lines.len() + 1 {
                    return ToolExecution::err(JobError::new(
                        "invalid_argument",
                        format!("start_line {start} is past the end ({} lines)", lines.len()),
                    ));
                }
                let del_count = if end < start as i64 {
                    0
                } else {
                    ((end as usize) - start + 1).min(lines.len().saturating_sub(start - 1))
                };
                let replacement: Vec<&str> = payload.split('\n').collect();
                lines.splice((start - 1)..(start - 1 + del_count), replacement);
                text = lines.join("\n");
                extra.insert("start_line".into(), json!(start));
                extra.insert("end_line".into(), json!(end));
            }
            _ => unreachable!(),
        }

        if let Err(e) = std::fs::write(&target, &text) {
            return ToolExecution::err(JobError::new("io_error", e.to_string()));
        }
        let mut s = json!({
            "path": raw,
            "mode": mode,
            "chars": text.chars().count(),
            "lines": text.split('\n').count(),
        });
        if let Some(obj) = s.as_object_mut() {
            for (k, v) in extra {
                obj.insert(k, v);
            }
        }
        ToolExecution::ok(format!("wrote {raw} ({mode})"), s)
    }

    fn file_stat(&self, args: &Map<String, Value>) -> ToolExecution {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
        if raw.is_empty() {
            return ToolExecution::err(JobError::new("invalid_argument", "missing path"));
        }
        let target = match self.workspace.resolve_existing(raw, false) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let Ok(meta) = std::fs::metadata(&target) else {
            return ToolExecution::err(JobError::new("not_found", format!("not found: {raw}")));
        };
        let mut info = json!({
            "path": raw,
            "type": if meta.is_dir() { "directory" } else { "file" },
            "size": meta.len(),
        });
        if raw.to_ascii_lowercase().ends_with(".npy") {
            if let Some(npy) = read_npy_header(&target) {
                info["npy"] = npy;
            }
        }
        ToolExecution::ok(
            serde_json::to_string_pretty(&info).unwrap_or_default(),
            json!({ "stat": info }),
        )
    }

    fn file_delete(&self, args: &Map<String, Value>) -> ToolExecution {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
        let target = match self.workspace.resolve_existing(raw, false) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let recursive = args.get("recursive").and_then(Value::as_bool).unwrap_or(false);
        let res = if target.is_dir() {
            if recursive {
                std::fs::remove_dir_all(&target)
            } else {
                std::fs::remove_dir(&target)
            }
        } else {
            std::fs::remove_file(&target)
        };
        match res {
            Ok(()) => ToolExecution::ok(format!("deleted {raw}"), json!({ "path": raw, "deleted": true })),
            Err(e) => ToolExecution::err(JobError::new("delete_failed", e.to_string())),
        }
    }

    fn file_move(&self, args: &Map<String, Value>) -> ToolExecution {
        let from_raw = args.get("from").and_then(Value::as_str).unwrap_or("");
        let to_raw = args.get("to").and_then(Value::as_str).unwrap_or("");
        if from_raw.is_empty() || to_raw.is_empty() {
            return ToolExecution::err(JobError::new("invalid_argument", "missing from/to"));
        }
        let from = match self.workspace.resolve_existing(from_raw, false) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let to = match self.workspace.resolve_for_write(to_raw) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        if to.exists() {
            return ToolExecution::err(JobError::new(
                "already_exists",
                format!("destination exists: {to_raw}"),
            ));
        }
        if let Some(parent) = to.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::rename(&from, &to) {
            Ok(()) => ToolExecution::ok(
                format!("moved {from_raw} -> {to_raw}"),
                json!({ "from": from_raw, "to": to_raw }),
            ),
            Err(e) => ToolExecution::err(JobError::new("io_error", e.to_string())),
        }
    }

    fn file_mkdir(&self, args: &Map<String, Value>) -> ToolExecution {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
        let target = match self.workspace.resolve_for_write(raw) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        if target.exists() {
            return ToolExecution::ok(
                format!("{raw} already exists"),
                json!({ "path": raw, "created": false }),
            );
        }
        match std::fs::create_dir_all(&target) {
            Ok(()) => ToolExecution::ok(
                format!("created {raw}"),
                json!({ "path": raw, "created": true }),
            ),
            Err(e) => ToolExecution::err(JobError::new("io_error", e.to_string())),
        }
    }

    fn grep(&self, args: &Map<String, Value>) -> ToolExecution {
        let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
        if pattern.is_empty() {
            return ToolExecution::err(JobError::new("invalid_argument", "missing pattern"));
        }
        let Ok(re) = Regex::new(pattern) else {
            return ToolExecution::err(JobError::new("invalid_argument", "invalid regex pattern"));
        };
        let raw_dir = args.get("path").and_then(Value::as_str).unwrap_or("");
        let base = match self.workspace.resolve_existing(raw_dir, true) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let glob_matcher = args
            .get("glob")
            .and_then(Value::as_str)
            .and_then(|g| Glob::new(g).ok())
            .map(|g| g.compile_matcher());
        let max_matches = args
            .get("max_matches")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 1_000) as usize;

        let mut matches = Vec::new();
        let mut lines = Vec::new();
        for entry in WalkDir::new(&base).follow_links(false).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if let Some(m) = &glob_matcher {
                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !m.is_match(name) {
                    continue;
                }
            }
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            if bytes.len() > 2 * 1024 * 1024 || bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let rel = self.workspace.relative_display(path);
            for (idx, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    let lineno = idx + 1;
                    lines.push(format!("{rel}:{lineno}: {line}"));
                    matches.push(json!({ "path": rel, "line": lineno, "text": line }));
                    if matches.len() >= max_matches {
                        break;
                    }
                }
            }
            if matches.len() >= max_matches {
                break;
            }
        }
        let text = if lines.is_empty() {
            "(no matches)".to_string()
        } else {
            lines.join("\n")
        };
        ToolExecution::ok(text, json!({ "matches": matches }))
    }

    fn find(&self, args: &Map<String, Value>) -> ToolExecution {
        let raw_dir = args.get("path").and_then(Value::as_str).unwrap_or("");
        let base = match self.workspace.resolve_existing(raw_dir, true) {
            Ok(p) => p,
            Err(e) => return ToolExecution::err(e),
        };
        let pattern = args.get("glob").and_then(Value::as_str).unwrap_or("*");
        let Ok(glob) = Glob::new(pattern) else {
            return ToolExecution::err(JobError::new("invalid_argument", "invalid glob pattern"));
        };
        let matcher = glob.compile_matcher();
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(200)
            .clamp(1, 2_000) as usize;

        let mut paths = Vec::new();
        for entry in WalkDir::new(&base).follow_links(false).into_iter().flatten() {
            let rel = self.workspace.relative_display(entry.path());
            if rel.is_empty() {
                continue;
            }
            let name = entry
                .path()
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if matcher.is_match(&rel) || matcher.is_match(name) {
                paths.push(rel);
                if paths.len() >= max_results {
                    break;
                }
            }
        }
        paths.sort();
        let text = if paths.is_empty() {
            "(no matches)".to_string()
        } else {
            paths.join("\n")
        };
        ToolExecution::ok(text, json!({ "paths": paths }))
    }

    async fn run_exec(
        &self,
        job_id: &str,
        args: &Map<String, Value>,
        shell: bool,
        progress_tx: Option<mpsc::Sender<RunnerToHub>>,
        cancel: CancellationToken,
    ) -> ToolExecution {
        if !self.allow_exec {
            return ToolExecution::err(JobError::with_hint(
                "exec_disabled",
                "command execution is disabled on this runner",
                "restart `jupychat run` with --allow-exec to opt in",
            ));
        }

        let cwd = match args.get("cwd").and_then(Value::as_str) {
            Some(c) if !c.is_empty() => match self.workspace.resolve_existing(c, true) {
                Ok(p) => p,
                Err(e) => return ToolExecution::err(e),
            },
            _ => self.workspace.root().to_path_buf(),
        };

        let mut cmd = if shell {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if command.is_empty() {
                return ToolExecution::err(JobError::new("invalid_argument", "missing command"));
            }
            let shell_bin = if Path::new("/bin/bash").exists() {
                "bash"
            } else {
                "sh"
            };
            let mut c = Command::new(shell_bin);
            c.arg("-c").arg(command);
            c
        } else {
            let argv: Vec<String> = args
                .get("argv")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if argv.is_empty() {
                return ToolExecution::err(JobError::new(
                    "invalid_argument",
                    "argv must be a non-empty string array",
                ));
            }
            let mut c = Command::new(&argv[0]);
            if argv.len() > 1 {
                c.args(&argv[1..]);
            }
            c
        };

        cmd.current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear();

        for key in SAFE_ENV_KEYS {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        for key in &self.pass_env {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }

        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return ToolExecution::err(JobError::new("exec_failed", e.to_string())),
        };

        let child_pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let cap = self.max_output_bytes;
        let out_buf = Arc::new(tokio::sync::Mutex::new(CappedBuffer::new(cap)));

        let read_stream = |stream_name: &'static str,
                           mut reader: Option<tokio::process::ChildStdout>,
                           buf: Arc<tokio::sync::Mutex<CappedBuffer>>,
                           ptx: Option<mpsc::Sender<RunnerToHub>>,
                           jid: String| async move {
            let Some(ref mut r) = reader else { return };
            let mut chunk = [0u8; 4096];
            while let Ok(n) = r.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]).into_owned();
                buf.lock().await.push(&chunk[..n]);
                if let Some(tx) = &ptx {
                    let _ = tx.try_send(RunnerToHub::Progress {
                        id: jid.clone(),
                        stream: Some(stream_name.into()),
                        text: Some(text),
                    });
                }
            }
        };

        let read_err = |mut reader: Option<tokio::process::ChildStderr>,
                        buf: Arc<tokio::sync::Mutex<CappedBuffer>>,
                        ptx: Option<mpsc::Sender<RunnerToHub>>,
                        jid: String| async move {
            let Some(ref mut r) = reader else { return };
            let mut chunk = [0u8; 4096];
            while let Ok(n) = r.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]).into_owned();
                buf.lock().await.push(&chunk[..n]);
                if let Some(tx) = &ptx {
                    let _ = tx.try_send(RunnerToHub::Progress {
                        id: jid.clone(),
                        stream: Some("stderr".into()),
                        text: Some(text),
                    });
                }
            }
        };

        let jid = job_id.to_string();
        let h_out = tokio::spawn(read_stream(
            "stdout",
            stdout,
            Arc::clone(&out_buf),
            progress_tx.clone(),
            jid.clone(),
        ));
        let h_err = tokio::spawn(read_err(
            stderr,
            Arc::clone(&out_buf),
            progress_tx,
            jid,
        ));

        let wait_res = tokio::select! {
            status = child.wait() => Ok(status),
            _ = tokio::time::sleep(self.exec_timeout) => Err("timeout"),
            _ = cancel.cancelled() => Err("cancelled"),
        };

        let exit_code = match wait_res {
            Ok(Ok(status)) => status.code().unwrap_or(-1),
            Ok(Err(e)) => {
                return ToolExecution::err(JobError::new("exec_failed", e.to_string()));
            }
            Err(reason) => {
                kill_process_group(&mut child, child_pid).await;
                let _ = h_out.await;
                let _ = h_err.await;
                let captured = out_buf.lock().await.render();
                return ToolExecution {
                    ok: false,
                    content: vec![json!({
                        "type": "text",
                        "text": format!("process {reason}\n{captured}")
                    })],
                    structured: json!({ "reason": reason }).as_object().cloned(),
                    error: Some(JobError::new(reason, format!("command {reason}"))),
                };
            }
        };

        let _ = h_out.await;
        let _ = h_err.await;
        let captured = out_buf.lock().await.render();
        let ok = exit_code == 0;
        let text = if captured.is_empty() {
            format!("(exit {exit_code})")
        } else {
            captured
        };
        ToolExecution {
            ok,
            content: vec![json!({ "type": "text", "text": text })],
            structured: json!({ "exit_code": exit_code }).as_object().cloned(),
            error: (!ok).then(|| JobError::new("exec_nonzero", format!("exit code {exit_code}"))),
        }
    }
}

struct CappedBuffer {
    buf: Vec<u8>,
    cap: usize,
    truncated: usize,
}

impl CappedBuffer {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            truncated: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        let avail = self.cap.saturating_sub(self.buf.len());
        if avail > 0 {
            let take = avail.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            self.truncated += data.len() - take;
        } else {
            self.truncated += data.len();
        }
    }

    fn render(&self) -> String {
        let mut s = String::from_utf8_lossy(&self.buf).into_owned();
        if self.truncated > 0 {
            s.push_str(&format!("\n…[{} output bytes omitted]", self.truncated));
        }
        s
    }
}

async fn kill_process_group(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let pgid = -(pid as libc::pid_t);
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_ok()
        {
            return;
        }
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
        let _ = child.wait().await;
        return;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn read_npy_header(path: &Path) -> Option<Value> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 8192];
    f.seek(SeekFrom::Start(0)).ok()?;
    let n = f.read(&mut head).ok()?;
    let head = &head[..n];
    if head.len() < 10 || head[0] != 0x93 || &head[1..6] != b"NUMPY" {
        return None;
    }
    let major = head[6];
    let (offset, len) = if major == 1 {
        (10usize, u16::from_le_bytes([head[8], head[9]]) as usize)
    } else if head.len() >= 12 {
        (
            12usize,
            u32::from_le_bytes([head[8], head[9], head[10], head[11]]) as usize,
        )
    } else {
        return None;
    };
    let end = (offset + len).min(head.len());
    let header = std::str::from_utf8(&head[offset..end]).ok()?;
    let dtype = Regex::new(r"'descr':\s*'([^']+)'")
        .ok()?
        .captures(header)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    let fortran = Regex::new(r"'fortran_order':\s*(True|False)")
        .ok()?
        .captures(header)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str() == "True")
        .unwrap_or(false);
    let shape: Vec<u64> = Regex::new(r"'shape':\s*\(([^)]*)\)")
        .ok()?
        .captures(header)
        .and_then(|c| c.get(1))
        .map(|m| {
            m.as_str()
                .split(',')
                .filter_map(|p| p.trim().parse::<u64>().ok())
                .collect()
        })
        .unwrap_or_default();

    Some(json!({
        "dtype": dtype,
        "shape": shape,
        "fortran_order": fortran,
        "header_bytes": len,
    }))
}

fn is_binary_ext(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".pdf", ".zip", ".gz", ".npy", ".npz", ".h5",
        ".hdf5", ".so", ".wasm", ".nbc", ".nbi", ".pkl", ".parquet", ".mat",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_tools_grep_find_and_exec_security() {
        let base = std::env::temp_dir().join(format!("jupychat_tools_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let ws = Workspace::new(&base).unwrap();

        let ex_no_exec = ToolExecutor {
            workspace: ws.clone(),
            allow_exec: false,
            pass_env: vec![],
            exec_timeout: Duration::from_secs(5),
            max_output_bytes: 16_384,
        };

        // Write lines + insert before line 1 (end_line: 0)
        let w1 = ex_no_exec
            .execute(
                "j1",
                "file_write",
                json!({"path": "a.txt", "content": "line1\nline2"}).as_object().unwrap(),
                None,
                CancellationToken::new(),
            )
            .await;
        assert!(w1.ok);

        let w2 = ex_no_exec
            .execute(
                "j2",
                "file_write",
                json!({"path": "a.txt", "mode": "lines", "start_line": 1, "end_line": 0, "content": "header"})
                    .as_object()
                    .unwrap(),
                None,
                CancellationToken::new(),
            )
            .await;
        assert!(w2.ok);
        assert_eq!(
            std::fs::read_to_string(base.join("a.txt")).unwrap(),
            "header\nline1\nline2"
        );

        // grep
        let gr = ex_no_exec
            .execute(
                "j3",
                "grep",
                json!({"pattern": "line[0-9]"}).as_object().unwrap(),
                None,
                CancellationToken::new(),
            )
            .await;
        assert!(gr.ok);
        assert_eq!(gr.structured.unwrap()["matches"].as_array().unwrap().len(), 2);

        // exec disabled by default
        let denied = ex_no_exec
            .execute(
                "j4",
                "exec",
                json!({"argv": ["echo", "hi"]}).as_object().unwrap(),
                None,
                CancellationToken::new(),
            )
            .await;
        assert!(!denied.ok);
        assert_eq!(denied.error.unwrap().code, "exec_disabled");

        // exec enabled scrubs non-allowlisted env vars
        std::env::set_var("JUPYCHAT_TEST_SECRET", "supersecret");
        let ex_yes = ToolExecutor {
            allow_exec: true,
            exec_timeout: Duration::from_millis(200),
            ..ex_no_exec
        };
        let env_check = ex_yes
            .execute(
                "j5",
                "bash",
                json!({"command": "echo \"S=${JUPYCHAT_TEST_SECRET:-none}\""})
                    .as_object()
                    .unwrap(),
                None,
                CancellationToken::new(),
            )
            .await;
        assert!(env_check.ok);
        assert_eq!(env_check.content[0]["text"], "S=none\n");

        // Timeout kills long command
        let timed_out = ex_yes
            .execute(
                "j6",
                "bash",
                json!({"command": "sleep 5"}).as_object().unwrap(),
                None,
                CancellationToken::new(),
            )
            .await;
        assert!(!timed_out.ok);
        assert_eq!(timed_out.error.unwrap().code, "timeout");

        let _ = std::fs::remove_dir_all(&base);
    }
}
