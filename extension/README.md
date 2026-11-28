# jupy-chat (JupyterLab / JupyterLite extension)

Browser runner extension for **`jupy.chat`**: registers a JupyterLab or JupyterLite tab with a `jupychat-hub` server so chat clients can read, edit, and execute notebooks.

```text
ChatGPT / Claude / Gemini ──HTTPS MCP──▶ jupychat-hub ◀──WSS /run── this extension
                                                                       └─ NotebookActions
```

## Features

- **Split credentials & revocation**: pairing mints separate `runnerToken` and `mcpToken` credentials, masks the MCP URL by default, and provides **Rotate URL** and **Unpair** controls.
- **Pure-JS SHA-256 PoW**: works on both HTTPS sites and local HTTP LAN JupyterLab servers.
- **Native JupyterLab safety**: `executionMode` defaults to `auto-lite` — automatic inside browser-sandboxed JupyterLite, while prompting before `cell_run`, `notebook_run_all`, `file_write`, `file_delete`, or `file_move` in native JupyterLab.
- **Serialized job execution**: incoming jobs execute sequentially so concurrent MCP calls never race on the notebook model.
- **Ephemeral token option**: enable `ephemeralTokens` to keep tokens in `sessionStorage` instead of JupyterLab user-settings on disk.

## Build & Test

```sh
yarn install
yarn tsc --noEmit
yarn test
yarn build          # tsc + jupyter labextension build -> jupy_chat/labextension
```

For native JupyterLab installation:

```sh
pip install .
```

## Settings

Settings → **jupy.chat**:

| setting | default | description |
| --- | --- | --- |
| `hubUrl` | `https://jupy.chat` | Hub base URL (`PageConfig` `jupyChatUrl` / `mcpHubUrl` overrides default) |
| `pairId` / `runnerToken` / `mcpToken` | `""` | Managed by Pair / Rotate / Unpair |
| `autoConnect` | `true` | Reconnect automatically on startup |
| `executionMode` | `auto-lite` | `auto-lite`, `confirm`, or `auto` |
| `ephemeralTokens` | `false` | Store tokens in `sessionStorage` instead of settings on disk |
| `allowInsecureHub` | `false` | Allow `http://` hubs on non-loopback hosts |
| `logLimit` | `200` | Maximum activity log entries shown |
| `maxImageBytes` | `200000` | Downscale PNG/JPEG outputs larger than this |
