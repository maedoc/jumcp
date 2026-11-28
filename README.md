# jupy.chat

Connect any **JupyterLab**, **JupyterLite**, or local CLI workspace to AI chat clients (ChatGPT, Claude, Gemini, Cursor, Claude Code) via MCP (Model Context Protocol) over HTTPS + WebSocket.

Compute always stays in your browser tab or local workstation; **`jupychat-hub`** is a thin, high-density Rust relay that authenticates pairs, advertises MCP tools, and routes JSON-RPC calls over an outbound WebSocket.

---

## Architecture

```text
                        HTTPS POST /mcp/{pair} (or /mcp/{pair}/{mcp_token})
Chat Client ───────────────────────────────────────────────────────────────────▶ Caddy (TLS)
                                                                                     │
                                                                             HTTP / X-Real-IP
                                                                                     ▼
Browser (jupy-chat) ◀────────── WSS /run?pair={pair} ──────────▶ jupychat-hub (Rust / axum)
  └─ JupyterLab / JupyterLite       (auth: runner_token)          ├─ DashMap<pair_id, PairSession>
                                                                  │    ├─ actor WS writers + Ping/Pong
CLI (jupychat run)  ◀────────── WSS /run?pair={pair} ──────────┘  │    └─ byte-bounded job LRU (RAM)
  └─ workspace + opt-in exec                                      ├─ PairGuard (atomic PoW + CIDR rate)
                                                                  ├─ moka read-through cache
                                                                  └─ sqlx (SQLite WAL / PostgreSQL)
```

### Workspace Components

| Path | Role |
| --- | --- |
| `crates/jupychat-wire` | Shared wire frame enums (`RunnerToHub`, `HubToRunner`), MCP JSON-RPC types, `jupyter_tools()` / `cli_tools()` / `local_tools()` schemas, SHA-256 PoW, UTF-8-safe truncation, and content normalization. |
| `crates/jupychat-hub` | Single-binary `axum` + `tokio` + `sqlx` + `moka` relay server. Owns `/pair*`, `/run`, `/mcp/*`, `/health`, and optional internal `/metrics`. |
| `crates/jupychat-cli` | `jupychat` CLI client and opt-in workspace runner (`file_*`, `grep`, `find`, and gated `exec`/`bash`). |
| `extension/` | `jupy-chat` federated JupyterLab 4 / JupyterLite extension (TypeScript + `pyproject.toml` via `hatch-jupyter-builder`). |
| `tests/e2e/` | Live Playwright E2E test suite driving `jupychat-hub`, JupyterLab 4, `ipykernel`, and headless Chromium. |

### Wire Contract & Relay Internals

- **Runner → Hub frames:** `auth` (with `runner_token`, `label`, `profile`: `jupyter` \| `cli` \| `custom`, and optional dynamic `tools`), `result`, `progress`, `cancel`.
- **Hub → Runner frames:** `hello` (enqueued before the runner becomes dispatchable so jobs never overtake `hello`), `job`, `cancel`.
- **Split credentials:** `POST /pair` mints a shard-prefixed `pair_id` (`<shard>_<16hex>`) and two distinct 32-byte tokens stored only as SHA-256 hashes (constant-time verified via `subtle::ConstantTimeEq`):
  - `runner_token` authenticates `/run`, `POST /pair/rotate`, and `POST /pair/revoke`. It is never placed in the MCP URL.
  - `mcp_token` authenticates `/mcp/{pair}` (Bearer) or `/mcp/{pair}/{mcp_token}` (path). A leaked MCP URL cannot connect a rogue runner.
- **Per-pair concurrency & memory bounds:**
  - Each active pair gets an isolated `PairSession` inside a `DashMap`, eliminating global job-lock contention and cross-tenant eviction.
  - Each WebSocket connection is split into a reader task and a dedicated writer actor consuming from a bounded `mpsc` channel, sending `Ping` every 30s (70s pong timeout) and closing with `1001 GoingAway` on `SIGTERM`/`SIGINT`.
  - Finished job payloads (`stdout`, images) stay strictly in RAM (never persisted to SQLite/Postgres), expire after 5 minutes, and are bounded both per-pair (50 jobs) and globally (`--max-job-cache-bytes`, default 256 MiB). `job.args` are dropped immediately upon dispatch.
  - `job_result`, `job_cancel`, runner `result`/`cancel` frames, and `idempotency_key` lookups are all strictly scoped to `pair_id`.
- **Dynamic tool profiles:** Default pairs expose the 21 JupyterLab tools (`site_info`, `notebook_*`, `cell_*`, `notebook_figures`, `kernel_restart`, `job_*`, `file_*`). When a `jupychat` CLI runner connects with `profile: "cli"`, `tools/list` dynamically switches to `local_tools()` + the CLI runner's advertised workspace tools (`file_*`, `grep`, `find`, and `exec`/`bash` only when `--allow-exec` is active).

### HTTP Endpoints

| Method | Path | Auth | Notes |
| --- | --- | --- | --- |
| `GET` | `/health` | none | Liveness JSON `{ok, now, service}` |
| `POST` | `/pair/challenge` | CIDR rate limit | `{bits}` → `{nonce, bits, expires}` |
| `POST` | `/pair` | PoW + CIDR rate limit | `{label, nonce, solution}` → `{pair_id, runner_token, mcp_token, mcp_url, mcp_url_bearer, runner_ws, runner_url}` |
| `POST` | `/pair/rotate` | `Bearer <runner_token>` | Rotates `mcp_token` in DB + `moka` cache without disconnecting runners |
| `POST` | `/pair/revoke` | `Bearer <runner_token>` | Revokes pair in DB + cache and closes runner WebSockets (`4004`) |
| `POST` | `/mcp/{pair}` or `/mcp/{pair}/{mcp_token}` | `mcp_token` | Stateless MCP JSON-RPC 2.0 (`initialize`, `ping`, `tools/list`, `tools/call`) |
| `GET` | `/run?pair={pair}` | `runner_token` in first WS frame | Runner WebSocket (max frame size enforced) |
| `GET` | `/metrics` | internal listener (`--metrics-listen`) | Prometheus counters, gauges, and job duration buckets |

---

## Usage

### 1. Browser Extension (`jupy-chat` in JupyterLab / JupyterLite)

Install into a Python/JupyterLab environment (or copy `extension/jupy_chat/labextension` into JupyterLite):

```sh
cd extension
yarn install
yarn build          # tsc + jupyter labextension build -> jupy_chat/labextension
pip install .       # installs federated labextension for native JupyterLab
```

1. Open JupyterLab or JupyterLite; the **jupy.chat** panel opens in the right sidebar.
2. Click **Pair this tab**. The extension solves the hub's SHA-256 PoW challenge (pure-JS, works on both HTTPS and HTTP LAN origins), saves credentials, and connects the runner WebSocket.
3. Click **Copy** (or **Show** to inspect the masked `mcp_url`) and paste it into your chat client's custom MCP connector.
4. Use **Rotate URL** anytime to invalidate a leaked MCP URL without interrupting your open notebook tab, or **Unpair** to revoke the pair on the hub.

**Key Extension Settings** (Settings → **jupy.chat**, see [extension/README.md](file:///Users/duke/src/jlab-mcp-otg/extension/README.md)):

| Setting | Default | Notes |
| --- | --- | --- |
| `hubUrl` | `https://jupy.chat` | Overridable by `PageConfig` `jupyChatUrl` (or `mcpHubUrl`) when no user override is set |
| `executionMode` | `auto-lite` | `auto-lite` runs automatically in sandboxed JupyterLite and prompts with **Allow / Deny** before `cell_run`, `notebook_run_all`, `file_write`, `file_delete`, or `file_move` in native JupyterLab; `confirm` always prompts; `auto` never prompts |
| `ephemeralTokens` | `false` | Stores `pairId`/`runnerToken`/`mcpToken` in browser `sessionStorage` instead of writing to `~/.jupyter/lab/user-settings` |
| `allowInsecureHub` | `false` | Enforces `https://` for all non-loopback hubs unless explicitly enabled |

### 2. Connecting Chat Clients

- **URL-token clients (ChatGPT, Claude.ai, Gemini custom connectors):** paste `mcp_url` (`https://<hub>/mcp/<pair_id>/<mcp_token>`).
- **Bearer-capable clients (Cursor, Claude Code, scripts):** use `mcp_url_bearer` (`https://<hub>/mcp/<pair_id>`) with header `Authorization: Bearer <mcp_token>`.

### 3. CLI Client & Opt-In Runner (`jupychat`)

Build the CLI:

```sh
cargo build --release -p jupychat-cli
# binary at target/release/jupychat
```

Commands (credentials stored at `~/.config/jupy-chat/credentials.json` with mode `0600`; override with `--config`):

```sh
# Pair with a hub (solves PoW and stores split credentials)
jupychat pair --hub https://jupy.chat --label my-workstation

# Check /health + site_info
jupychat status

# One-shot MCP tool call
jupychat call file_list '{"path": "."}'

# Rotate mcp_token or revoke the pair
jupychat rotate
jupychat revoke

# Run a persistent workspace runner (exec/bash disabled by default)
jupychat run --dir ./workspace

# Opt-in to local command execution (scrubbed env, timeout + process-group kill)
jupychat run --dir ./workspace --allow-exec --pass-env VIRTUAL_ENV --exec-timeout 120
```

See [docs/cli-spec.md](file:///Users/duke/src/jlab-mcp-otg/docs/cli-spec.md) for the full CLI security specification.

---

## Deployment

### Single-Node Self-Hosted or Public Relay

#### 1. Build & Run `jupychat-hub`

```sh
cargo build --release -p jupychat-hub
./target/release/jupychat-hub \
  --listen 127.0.0.1:8787 \
  --public-url https://jupy.chat \
  --database-url sqlite:///var/lib/jupychat/jupychat.db \
  --pow-bits 18 \
  --pair-rate 6 \
  --metrics-listen 127.0.0.1:9090
```

#### Configuration Flags & Environment Variables

| Flag | Env Var | Default | Meaning |
| --- | --- | --- | --- |
| `--listen` | `JUPYCHAT_LISTEN` | `127.0.0.1:8787` | HTTP/WebSocket bind address |
| `--public-url` | `JUPYCHAT_PUBLIC_URL` | `http://<listen>` | Canonical external URL used to construct `mcp_url` / `runner_ws` (ignores untrusted `Host` / `X-Forwarded-Proto`) |
| `--database-url` | `JUPYCHAT_DATABASE_URL` | `sqlite://jupychat.db` | `sqlite://...` (WAL mode + `synchronous=NORMAL`) or `postgres://...` |
| `--shard-id` | `JUPYCHAT_SHARD_ID` | `s1` | Shard prefix embedded in `pair_id` (`<shard>_<hex>`) |
| `--pow-bits` | `JUPYCHAT_POW_BITS` | `15` | SHA-256 leading zero bits for `POST /pair` (`0` disables, max `24`) |
| `--pair-rate` | `JUPYCHAT_PAIR_RATE` | `6` | Max `/pair` requests/hour per `/24` (IPv4) or `/64` (IPv6) bucket (`0` disables) |
| `--challenge-rate` | `JUPYCHAT_CHALLENGE_RATE` | `60` | Max `/pair/challenge` requests/hour per CIDR bucket (`0` disables) |
| `--pair-ttl` | `JUPYCHAT_PAIR_TTL` | `86400` | Seconds before an unclaimed pair is swept |
| `--claimed-ttl` | `JUPYCHAT_CLAIMED_TTL` | `2592000` | Seconds of inactivity before a claimed pair is swept (`0` disables) |
| `--trusted-proxies` | `JUPYCHAT_TRUSTED_PROXIES` | `127.0.0.1/32,::1/128` | CIDRs trusted to supply `X-Real-IP` / `X-Forwarded-For` |
| `--cors-origins` | `JUPYCHAT_CORS_ORIGINS` | `*` | Allowed CORS origins (comma-separated list or `*`) |
| `--metrics-listen` | `JUPYCHAT_METRICS_LISTEN` | *(disabled)* | Optional internal bind address for Prometheus `/metrics` |
| `--runner-url` | `JUPYCHAT_RUNNER_URL` | *(empty)* | Runner landing page URL returned by `site_info` |
| `--max-ws-frame-bytes` | `JUPYCHAT_MAX_WS_FRAME_BYTES` | `8388608` | Maximum WebSocket frame size (8 MiB) |
| `--max-job-cache-bytes` | `JUPYCHAT_MAX_JOB_CACHE_BYTES` | `268435456` | Global RAM budget for finished job outputs (256 MiB) |

#### 2. Recommended `systemd` Unit

```ini
[Unit]
Description=jupy.chat MCP Relay Hub
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=jupychat
Group=jupychat
StateDirectory=jupychat
ExecStart=/usr/local/bin/jupychat-hub \
  --listen 127.0.0.1:8787 \
  --public-url https://jupy.chat \
  --database-url sqlite:///var/lib/jupychat/jupychat.db \
  --pow-bits 18 \
  --pair-rate 6 \
  --metrics-listen 127.0.0.1:9090
Restart=on-failure
RestartSec=2s
TimeoutStopSec=15s
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
```

For continuous SQLite backups to S3/R2, pair `/var/lib/jupychat/jupychat.db` with **Litestream**.

#### 3. Recommended Caddyfile (TLS, Body Limits, & Token Log Redaction)

`jupychat-hub` speaks plain HTTP on loopback; terminate TLS at Caddy, pass `X-Real-IP`, enforce route body limits, disable HTTP timeouts on `/run`, and **redact `/mcp/` secrets from access logs**:

```caddy
jupy.chat {
    log {
        output file /var/log/caddy/jupy.chat.log
        format filter {
            wrap json
            fields {
                request>uri replace /mcp/ /mcp/[REDACTED]
            }
        }
    }

    @pair {
        path /pair /pair/*
        method POST
    }
    handle @pair {
        request_body {
            max_size 16KiB
        }
        reverse_proxy 127.0.0.1:8787 {
            header_up X-Real-IP {remote_host}
        }
    }

    @mcp {
        path /mcp/*
    }
    handle @mcp {
        request_body {
            max_size 4MiB
        }
        reverse_proxy 127.0.0.1:8787 {
            header_up X-Real-IP {remote_host}
        }
    }

    handle {
        reverse_proxy 127.0.0.1:8787 {
            header_up X-Real-IP {remote_host}
            transport http {
                read_timeout  0
                write_timeout 0
            }
        }
    }
}
```

### Multi-Node / High-Availability Scaling

1. Run **PostgreSQL** (`--database-url postgres://...`) for shared pair persistence across nodes (`sqlx` automatically runs the PostgreSQL migrations).
2. Give each node a unique `--shard-id` (e.g. `eu1`, `eu2`, `us1`), which prefixes every minted `pair_id` (`eu1_<hex>`).
3. Route both `/mcp/{pair}*` and `/run?pair={pair}` by the `pair_id` prefix at your edge proxy (Caddy/HAProxy/Fly `fly-replay`) so both the chat client and the runner WebSocket land on the exact node holding that socket without needing a separate pub/sub broker.

### Security & Trust Model

- **Relay visibility:** Hosted web chat connectors require plain HTTPS MCP JSON-RPC, so `jupychat-hub` sees MCP requests and responses in memory while in flight. It never logs tokens, arguments, or cell outputs, drops `job.args` immediately after dispatch, never writes job payloads to SQLite/Postgres, and sets `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, and `Referrer-Policy: no-referrer` on all responses.
- **Self-hosting:** Sensitive or regulated workloads should self-host `jupychat-hub` behind Caddy so traffic stays within your own network.
- **CLI runner hardening:** `file_*`, `grep`, and `find` canonicalize paths to prevent traversal and symlink escapes (and refuse root deletion). `exec` and `bash` are disabled unless `--allow-exec` is explicitly set, clear all non-allowlisted environment variables, cap captured output, and terminate the entire process group (`SIGTERM` → 2s grace → `SIGKILL`) on timeout or `job_cancel`.

---

## Development & Testing

### Rust Tests, Lints & Release Build

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --release
```

### Extension Typecheck, Unit Tests & Packaging

```sh
cd extension
yarn install
yarn tsc --noEmit
yarn test
yarn build:lib
uv run --no-project --with 'jupyterlab>=4.3,<5' jupyter labextension build .
```

### Live Playwright E2E Test

Runs `target/release/jupychat-hub`, an isolated JupyterLab 4 + `ipykernel` server, and headless Chromium end-to-end (covering pairing, PoW, masked URL UX, native confirmation `Deny`/`Allow`, live Python kernel execution, `file_write` `lines` mode, root-delete rejection, reload persistence, URL rotation, unpair/revoke `4004`, Prometheus `/metrics`, and `SIGTERM` graceful shutdown):

```sh
uv run --no-project \
  --with 'jupyterlab>=4.3,<5' \
  --with ipykernel \
  --with playwright \
  --with httpx \
  --with pytest \
  pytest tests/e2e/test_playwright_e2e.py -v
```
