# jumcp (JupyterLab / JupyterLite extension)

Browser runner extension for **`jumcp.xyz`**: registers a JupyterLab or JupyterLite tab with a `jumcp-hub` server so chat clients can read, edit, and execute notebooks.

```text
ChatGPT / Claude / Gemini ──HTTPS MCP──▶ jumcp-hub ◀──WSS /run── this extension
                                                                   └─ NotebookActions
```

## Features

- **Split credentials & revocation**: pairing mints separate `runnerToken` and `mcpToken` credentials, masks the MCP URL by default, and provides **Rotate URL** and **Unpair** controls.
- **Pure-JS SHA-256 PoW**: works on both HTTPS sites and local HTTP LAN JupyterLab servers.
- **Native JupyterLab safety**: `executionMode` defaults to `auto-lite` — automatic inside browser-sandboxed JupyterLite, while prompting before `cell_run`, `notebook_run_all`, `file_write`, `file_delete`, or `file_move` in native JupyterLab.
- **Serialized job execution**: incoming jobs execute sequentially so concurrent MCP calls never race on the notebook model.
- **Ephemeral token option**: enable `ephemeralTokens` to keep tokens in `sessionStorage` instead of JupyterLab user-settings on disk.

## Install

Install the prebuilt wheel into any JupyterLab 4 environment (no Node.js required):

```sh
pip install --extra-index-url https://maedoc.github.io/jumcp/simple/ jumcp
```

## Build & Test

```sh
yarn install
yarn tsc --noEmit
yarn test
yarn build          # tsc + jupyter labextension build -> jumcp/labextension
```

For local source installation into native JupyterLab:

```sh
pip install .
```

## Settings

Settings → **jumcp.xyz**:

| setting | default | description |
| --- | --- | --- |
| `hubUrl` | `https://jumcp.xyz` | Hub base URL (`PageConfig` `jumcpUrl` / `jupyChatUrl` / `mcpHubUrl` overrides default) |
| `pairId` / `runnerToken` / `mcpToken` | `""` | Managed by Pair / Rotate / Unpair |
| `autoConnect` | `true` | Reconnect automatically on startup |
| `executionMode` | `auto-lite` | `auto-lite`, `confirm`, or `auto` |
| `ephemeralTokens` | `false` | Store tokens in `sessionStorage` instead of settings on disk |
| `allowInsecureHub` | `false` | Allow `http://` hubs on non-loopback hosts |
| `logLimit` | `200` | Maximum activity log entries shown |
| `maxImageBytes` | `200000` | Downscale PNG/JPEG outputs larger than this |
