# `jumcp` — Rust CLI Client & Opt-In Runner

Status: implemented in `crates/jumcp-cli`.

## Goals

- Pair with `jumcp-hub` via `/pair/challenge` + `/pair` (PoW + CIDR rate limit), saving split credentials (`runner_token`, `mcp_token`) to `~/.config/jumcp/credentials.json` (`0600`).
- Speak stateless MCP JSON-RPC 2.0 (`Authorization: Bearer <mcp_token>`) to `/mcp/{pair}` for `status`, `call`, `rotate`, and `revoke`.
- Run as a persistent WebSocket runner (`jumcp run`) on `/run?pair=` using `runner_token`, advertising `profile: "cli"` and its dynamic tool list.

## Layout

- `crates/jumcp-wire`: shared wire frames, MCP JSON-RPC types, PoW, and `cli_tools(allow_exec)`.
- `crates/jumcp-cli`:
  - `src/main.rs`: `clap` CLI (`pair`, `status`, `call`, `rotate`, `revoke`, `run`).
  - `src/creds.rs`: `0600` credential store.
  - `src/sandbox.rs`: canonicalizing, symlink-safe workspace containment (`--dir`).
  - `src/tools.rs`: `file_*`, `grep`, `find`, and opt-in `exec` / `bash`.
  - `src/runner.rs`: WebSocket client with jittered reconnect and per-job cancellation.

## Security Model

- `file_*`, `grep`, and `find` are confined to `--dir` (rejecting `..`, absolute paths, root deletion, and symlink escapes).
- `exec` and `bash` are disabled unless `--allow-exec` is explicitly passed.
- When `--allow-exec` is enabled:
  - Child environment is cleared (`env_clear()`) and populated only with safe baseline vars (`PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_ALL`, `TERM`, `TMPDIR`, `TZ`) plus explicit `--pass-env <KEY>` flags.
  - Each process runs in its own process group (`setpgid(0, 0)`), streams `progress` frames capped at `--max-output-bytes`, and is killed (`SIGTERM` → 2s grace → `SIGKILL` to `-pgid`) on `--exec-timeout` or `job_cancel`.

## Commands

```sh
jumcp pair --hub https://jumcp.xyz --label mycli
jumcp status
jumcp call file_list '{"path": "."}'
jumcp rotate
jumcp revoke
jumcp run --dir . [--allow-exec] [--pass-env VIRTUAL_ENV] [--exec-timeout 120]
```
