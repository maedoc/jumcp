use serde_json::{json, Map, Value};

use crate::protocol::ToolDefinition;

pub const INSTRUCTIONS: &str = "Drives a JupyterLab or JupyterLite notebook (or CLI workspace) via jupy.chat. \
Call site_info once at the start: it reports runner_online, the default kernel, and the open notebook. \
Calls are synchronous unless the result has status 'running'; then poll job_result with the job_id. \
Before editing or running an existing cell, call notebook_read for the full cell list (stable cell ids; indices shift). \
Images arrive as MCP image blocks; if you cannot see them, call notebook_figures for a text summary of the matplotlib axes. \
Write calls accept an optional idempotency_key: retrying the same key within 10 minutes does not execute twice. \
Large stdout is saved under _mcp/<notebook>/ and can be paged with file_read offset; file_stat reports .npy shape/dtype; \
file_write supports overwrite/append/replace/lines.";

fn ann(read_only: bool, destructive: bool, idempotent: bool, open_world: bool) -> Value {
    let mut m = Map::new();
    if read_only {
        m.insert("readOnlyHint".into(), Value::Bool(true));
    }
    if destructive {
        m.insert("destructiveHint".into(), Value::Bool(true));
    }
    if idempotent {
        m.insert("idempotentHint".into(), Value::Bool(true));
    }
    if open_world {
        m.insert("openWorldHint".into(), Value::Bool(true));
    }
    Value::Object(m)
}

fn schema(props: Vec<(&str, Value)>, required: Vec<&str>) -> Value {
    let mut map = Map::new();
    for (k, v) in props {
        map.insert(k.to_string(), v);
    }
    map.insert(
        "_confirmationReason".to_string(),
        json!({
            "type": "string",
            "description": "Optional. Some clients attach a confirmation reason to write/exec tools; it is accepted uniformly and displayed in runner logs."
        }),
    );
    json!({
        "type": "object",
        "properties": map,
        "required": required,
    })
}

fn idem_prop() -> (&'static str, Value) {
    (
        "idempotency_key",
        json!({
            "type": "string",
            "description": "Optional. A retry with the same key within 10 minutes returns the original result instead of executing again."
        }),
    )
}

fn str_prop(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

fn int_prop(desc: &str, min: i64, max: i64) -> Value {
    json!({ "type": "integer", "description": desc, "minimum": min, "maximum": max })
}

fn bool_prop(desc: &str) -> Value {
    json!({ "type": "boolean", "description": desc })
}

/// Tools always handled locally by the hub (never forwarded as opaque runner jobs).
pub fn local_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "site_info".into(),
            title: "Runner status".into(),
            description: "Use this first. Reports whether the runner is online, the default kernel and available kernels, the open notebook, and the hub limits.".into(),
            input_schema: schema(vec![], vec![]),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "job_result".into(),
            title: "Job result".into(),
            description: "Use this to fetch the result of a job that returned status 'running'. Returns status 'running' until the runner finishes.".into(),
            input_schema: schema(
                vec![
                    ("job_id", str_prop("Job id returned by a 'running' result.")),
                    ("wait_ms", int_prop("Long-poll for up to this long; default 15000.", 0, 25_000)),
                ],
                vec!["job_id"],
            ),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "job_cancel".into(),
            title: "Cancel job".into(),
            description: "Use this to abandon a running job. The runner may keep computing until the cell finishes or the kernel/process is stopped.".into(),
            input_schema: schema(
                vec![("job_id", str_prop("Job id to cancel."))],
                vec!["job_id"],
            ),
            annotations: Some(ann(false, true, false, false)),
            run_wait: false,
        },
    ]
}

fn shared_file_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "file_list".into(),
            title: "List files".into(),
            description: "Use this to list files in the runner's workspace (not just notebooks).".into(),
            input_schema: schema(
                vec![("path", str_prop("Directory path; defaults to the workspace root."))],
                vec![],
            ),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "file_read".into(),
            title: "Read file".into(),
            description: "Use this to read a text file from the runner's workspace. The body is returned as text and also as structuredContent.content. Binary files are returned base64-encoded with encoding='base64'.".into(),
            input_schema: schema(
                vec![
                    ("path", str_prop("File path.")),
                    ("max_chars", int_prop("Default 20000.", 100, 200_000)),
                    ("offset", int_prop("Character offset for paging through large files; the result includes next_offset.", 0, 1_i64 << 40)),
                    ("encoding", json!({"type": "string", "enum": ["auto", "text", "base64"], "description": "auto (default) picks base64 for known binary extensions; force it for other binaries."})),
                ],
                vec!["path"],
            ),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "file_write".into(),
            title: "Write file".into(),
            description: "Use this to create or edit a text file. mode='overwrite' (default) replaces it; 'append' adds to the end; 'replace' applies edits:[{old_text,new_text,replace_all?}]; 'lines' replaces start_line..end_line with content (end_line = start_line-1 inserts before start_line).".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("path", str_prop("File path.")),
                    ("content", str_prop("New content; replacement text for replace/lines modes.")),
                    ("mode", json!({"type": "string", "enum": ["overwrite", "append", "replace", "lines"], "description": "Default overwrite."})),
                    ("edits", json!({
                        "type": "array",
                        "description": "For mode='replace'.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": {"type": "string", "description": "Text to find."},
                                "new_text": {"type": "string", "description": "Replacement text."},
                                "replace_all": {"type": "boolean"}
                            },
                            "required": ["old_text", "new_text"]
                        }
                    })),
                    ("start_line", int_prop("For mode='lines' (1-based).", 1, 1_i64 << 30)),
                    ("end_line", int_prop("For mode='lines', inclusive; end_line = start_line-1 inserts before start_line.", 0, 1_i64 << 30)),
                ],
                vec!["path"],
            ),
            annotations: Some(ann(false, true, false, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "file_stat".into(),
            title: "File metadata".into(),
            description: "Use this before reading a data file: returns type, size, format, and for .npy the dtype/shape/fortran_order, for .ipynb the cell count.".into(),
            input_schema: schema(vec![("path", str_prop("File path."))], vec!["path"]),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "file_delete".into(),
            title: "Delete file".into(),
            description: "Use this to remove a file or directory. Directories must be empty unless recursive=true.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("path", str_prop("File or directory path.")),
                    ("recursive", bool_prop("Delete directory contents too.")),
                ],
                vec!["path"],
            ),
            annotations: Some(ann(false, true, false, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "file_move".into(),
            title: "Move or rename".into(),
            description: "Use this to move or rename a file or directory.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("from", str_prop("Source path.")),
                    ("to", str_prop("Destination path.")),
                ],
                vec!["from", "to"],
            ),
            annotations: Some(ann(false, true, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "file_mkdir".into(),
            title: "Create directory".into(),
            description: "Use this to create a directory (idempotent, like mkdir -p).".into(),
            input_schema: schema(
                vec![idem_prop(), ("path", str_prop("Directory path."))],
                vec!["path"],
            ),
            annotations: Some(ann(false, false, true, false)),
            run_wait: false,
        },
    ]
}

/// Complete default tool registry for JupyterLab / JupyterLite runners.
pub fn jupyter_tools() -> Vec<ToolDefinition> {
    let mut tools = local_tools();
    tools.extend(vec![
        ToolDefinition {
            name: "notebook_list".into(),
            title: "List notebooks".into(),
            description: "Use this to see what notebooks and files exist in the runner's workspace before opening or creating one.".into(),
            input_schema: schema(vec![], vec![]),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "notebook_read".into(),
            title: "Read notebook".into(),
            description: "Use this before any surgical edit of an existing notebook, and whenever the user may have changed it. Returns every cell with a stable cell_id, type, source, execution state and (optionally) outputs.".into(),
            input_schema: schema(
                vec![
                    ("path", str_prop("Notebook path; defaults to the active notebook.")),
                    ("include_outputs", bool_prop("Include cell outputs (default true). Set false for a cheap cell list.")),
                    ("max_cell_chars", int_prop("Per-cell source cap, default 6000.", 500, 60_000)),
                    ("max_chars", int_prop("Total output text cap, default 8000.", 500, 60_000)),
                    ("max_images", int_prop("How many stored figure outputs to attach (default 4).", 0, 8)),
                ],
                vec![],
            ),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "notebook_create".into(),
            title: "Create notebook".into(),
            description: "Use this when the user wants a new notebook. Creates and opens it, starts the kernel, and returns the empty cell's cell_id.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("path", str_prop("e.g. demo.ipynb")),
                    ("kernel", str_prop("Kernel name; defaults to site_info.default_kernel.")),
                    ("if_exists", json!({"type": "string", "enum": ["open", "error"], "description": "Default 'open': reuse an existing notebook. 'error' returns code already_exists."})),
                ],
                vec![],
            ),
            annotations: Some(ann(false, false, false, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "notebook_open".into(),
            title: "Open notebook".into(),
            description: "Use this to bring an existing notebook to the foreground so the user can see it. Opens (or reveals) the tab and starts its kernel if needed.".into(),
            input_schema: schema(
                vec![idem_prop(), ("path", str_prop("Notebook path, e.g. demo.ipynb"))],
                vec!["path"],
            ),
            annotations: Some(ann(false, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "cell_insert".into(),
            title: "Insert cell".into(),
            description: "Use this to add a code or markdown cell. Returns the stable cell_id; use that id for every later edit or run.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("source", str_prop("Cell source")),
                    ("cell_type", json!({"type": "string", "enum": ["code", "markdown"]})),
                    ("index", int_prop("Insert position; default appends.", 0, 1_i64 << 30)),
                    ("notebook", str_prop("Notebook path; defaults to the active notebook.")),
                ],
                vec!["source"],
            ),
            annotations: Some(ann(false, false, false, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "cell_edit".into(),
            title: "Edit cell".into(),
            description: "Use this to replace a cell's source after reading the notebook. Address the cell by cell_id, not by index.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("cell_id", str_prop("Stable cell id from notebook_read.")),
                    ("source", str_prop("Replacement cell source")),
                ],
                vec!["cell_id", "source"],
            ),
            annotations: Some(ann(false, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "cell_delete".into(),
            title: "Delete cell".into(),
            description: "Use this to remove a cell by cell_id.".into(),
            input_schema: schema(
                vec![idem_prop(), ("cell_id", str_prop("Stable cell id from notebook_read."))],
                vec!["cell_id"],
            ),
            annotations: Some(ann(false, true, false, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "cell_move".into(),
            title: "Move cell".into(),
            description: "Use this to reorder cells. Address the cell by cell_id.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("cell_id", str_prop("Stable cell id from notebook_read.")),
                    ("index", int_prop("New position.", 0, 1_i64 << 30)),
                ],
                vec!["cell_id", "index"],
            ),
            annotations: Some(ann(false, false, false, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "cell_run".into(),
            title: "Run cell".into(),
            description: "Use this to execute one code cell and get its outputs (text and image blocks). Usually returns synchronously; a cell still running after wait_ms returns status 'running' with a job_id, then poll job_result.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("cell_id", str_prop("Stable cell id from notebook_read.")),
                    ("wait_ms", int_prop("Inline wait before returning a job_id; 0 returns immediately.", 0, 120_000)),
                ],
                vec!["cell_id"],
            ),
            annotations: Some(ann(false, true, false, true)),
            run_wait: true,
        },
        ToolDefinition {
            name: "notebook_run_all".into(),
            title: "Run all cells".into(),
            description: "Use this only when the notebook is meant to be executed top to bottom; it is slower and stops at the first error. Returns a summary (and the errors) or a job_id.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("path", str_prop("Notebook path; defaults to the active notebook.")),
                    ("wait_ms", int_prop("Inline wait before returning a job_id; 0 returns immediately.", 0, 120_000)),
                ],
                vec![],
            ),
            annotations: Some(ann(false, true, false, true)),
            run_wait: true,
        },
        ToolDefinition {
            name: "notebook_figures".into(),
            title: "Summarise figures".into(),
            description: "Use this when image outputs are not visible to you, or to verify a plot numerically. Returns a text summary of the matplotlib figures currently alive in the kernel.".into(),
            input_schema: schema(vec![], vec![]),
            annotations: Some(ann(true, false, true, false)),
            run_wait: false,
        },
        ToolDefinition {
            name: "kernel_restart".into(),
            title: "Restart kernel".into(),
            description: "Use this when the kernel is hung, out of memory, or a cell is looping. All Python state is lost; the notebook cells remain.".into(),
            input_schema: schema(vec![idem_prop()], vec![]),
            annotations: Some(ann(false, true, false, false)),
            run_wait: false,
        },
    ]);
    tools.extend(shared_file_tools());
    tools
}

/// Tools advertised by the `jupychat` CLI runner (excluding hub-local tools).
pub fn cli_tools(allow_exec: bool) -> Vec<ToolDefinition> {
    let mut tools = shared_file_tools();
    tools.push(ToolDefinition {
        name: "grep".into(),
        title: "Search file contents".into(),
        description: "Search text files in the CLI workspace using a regular expression.".into(),
        input_schema: schema(
            vec![
                ("pattern", str_prop("Regular expression to match.")),
                ("path", str_prop("Relative directory or file path (defaults to workspace root).")),
                ("glob", str_prop("Optional filename glob filter, e.g. *.py.")),
                ("max_matches", int_prop("Maximum matching lines to return (default 100).", 1, 1_000)),
            ],
            vec!["pattern"],
        ),
        annotations: Some(ann(true, false, true, false)),
        run_wait: false,
    });
    tools.push(ToolDefinition {
        name: "find".into(),
        title: "Find files".into(),
        description: "Walk the CLI workspace and list paths matching a glob pattern.".into(),
        input_schema: schema(
            vec![
                ("glob", str_prop("Glob pattern (default *).")),
                ("path", str_prop("Relative directory to walk (defaults to workspace root).")),
                ("max_results", int_prop("Maximum paths to return (default 200).", 1, 2_000)),
            ],
            vec![],
        ),
        annotations: Some(ann(true, false, true, false)),
        run_wait: false,
    });

    if allow_exec {
        tools.push(ToolDefinition {
            name: "exec".into(),
            title: "Execute command".into(),
            description: "Execute a command directly (argv without a shell) inside the CLI workspace.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("argv", json!({"type": "array", "items": {"type": "string"}, "description": "Program and arguments."})),
                    ("cwd", str_prop("Optional relative working directory inside the workspace.")),
                    ("wait_ms", int_prop("Inline wait before returning job_id; 0 returns immediately.", 0, 120_000)),
                ],
                vec!["argv"],
            ),
            annotations: Some(ann(false, true, false, true)),
            run_wait: true,
        });
        tools.push(ToolDefinition {
            name: "bash".into(),
            title: "Run shell command".into(),
            description: "Execute a command via bash -c (or sh -c) inside the CLI workspace.".into(),
            input_schema: schema(
                vec![
                    idem_prop(),
                    ("command", str_prop("Shell command line to run.")),
                    ("cwd", str_prop("Optional relative working directory inside the workspace.")),
                    ("wait_ms", int_prop("Inline wait before returning job_id; 0 returns immediately.", 0, 120_000)),
                ],
                vec!["command"],
            ),
            annotations: Some(ann(false, true, false, true)),
            run_wait: true,
        });
    }
    tools
}
