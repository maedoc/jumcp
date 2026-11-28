import asyncio
import glob
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import httpx
from playwright.async_api import async_playwright

REPO_ROOT = Path(__file__).resolve().parents[2]
LABEXT_SRC = REPO_ROOT / "extension" / "jupy_chat" / "labextension"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def find_hub_binary() -> Path:
    for profile in ("release", "debug"):
        cand = REPO_ROOT / "target" / profile / "jupychat-hub"
        if cand.exists():
            return cand
    raise FileNotFoundError("jupychat-hub binary not found; run cargo build first")


def find_cached_chromium() -> str | None:
    patterns = [
        str(Path.home() / "Library/Caches/ms-playwright/chromium-*/chrome-mac*/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"),
        str(Path.home() / "Library/Caches/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-mac*/chrome-headless-shell"),
        str(Path.home() / ".cache/ms-playwright/chromium-*/chrome-linux/chrome"),
    ]
    for pat in patterns:
        matches = sorted(glob.glob(pat), reverse=True)
        if matches:
            return matches[0]
    return None


async def wait_http_ready(client: httpx.AsyncClient, url: str, timeout: float = 45.0) -> None:
    deadline = time.monotonic() + timeout
    last_err = None
    while time.monotonic() < deadline:
        try:
            r = await client.get(url)
            if r.status_code < 500:
                return
        except Exception as exc:
            last_err = exc
        await asyncio.sleep(0.25)
    raise TimeoutError(f"service at {url} did not become ready: {last_err}")


async def mcp_rpc(client: httpx.AsyncClient, url: str, method: str, params: dict, req_id: int = 1) -> dict:
    resp = await client.post(
        url,
        json={"jsonrpc": "2.0", "id": req_id, "method": method, "params": params},
        timeout=30.0,
    )
    assert resp.status_code == 200, f"unexpected HTTP {resp.status_code}: {resp.text}"
    return resp.json()


async def run_e2e() -> None:
    assert LABEXT_SRC.exists(), f"missing built labextension at {LABEXT_SRC}"
    hub_bin = find_hub_binary()

    hub_port = free_port()
    metrics_port = free_port()
    jlab_port = free_port()
    hub_url = f"http://127.0.0.1:{hub_port}"
    jlab_url = f"http://127.0.0.1:{jlab_port}/lab"

    with tempfile.TemporaryDirectory(prefix="jupychat_pw_e2e_") as tmp_str:
        tmp = Path(tmp_str)
        cfg_dir = tmp / "jupyter_config"
        data_dir = tmp / "jupyter_data"
        settings_dir = tmp / "jupyter_settings"
        workspaces_dir = tmp / "jupyter_workspaces"
        work_dir = tmp / "work"
        for d in (cfg_dir / "labconfig", data_dir / "labextensions", settings_dir, workspaces_dir, work_dir):
            d.mkdir(parents=True, exist_ok=True)

        # Install the built federated extension into the isolated JUPYTER_DATA_DIR
        shutil.copytree(LABEXT_SRC, data_dir / "labextensions" / "jupy-chat")
        # Point JupyterLab PageConfig at our ephemeral hub port
        (cfg_dir / "labconfig" / "page_config.json").write_text(
            json.dumps({"jupyChatUrl": hub_url})
        )

        hub_proc = subprocess.Popen(
            [
                str(hub_bin),
                "--listen", f"127.0.0.1:{hub_port}",
                "--public-url", hub_url,
                "--database-url", f"sqlite://{tmp / 'jupychat.db'}",
                "--pow-bits", "10",
                "--pair-rate", "30",
                "--metrics-listen", f"127.0.0.1:{metrics_port}",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )

        jlab_env = os.environ.copy()
        jlab_env.update({
            "JUPYTER_CONFIG_DIR": str(cfg_dir),
            "JUPYTER_DATA_DIR": str(data_dir),
            "JUPYTERLAB_SETTINGS_DIR": str(settings_dir),
            "JUPYTERLAB_WORKSPACES_DIR": str(workspaces_dir),
        })
        jlab_proc = subprocess.Popen(
            [
                sys.executable, "-m", "jupyter", "lab",
                "--no-browser",
                "--ServerApp.ip=127.0.0.1",
                f"--ServerApp.port={jlab_port}",
                "--ServerApp.token=",
                "--ServerApp.password=",
                f"--ServerApp.root_dir={work_dir}",
                "--ServerApp.disable_check_xsrf=True",
            ],
            env=jlab_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )

        try:
            async with httpx.AsyncClient() as http:
                await wait_http_ready(http, f"{hub_url}/health", timeout=20.0)
                await wait_http_ready(http, jlab_url, timeout=45.0)

                async with async_playwright() as p:
                    try:
                        browser = await p.chromium.launch(headless=True)
                    except Exception:
                        exe = find_cached_chromium()
                        if not exe:
                            raise
                        browser = await p.chromium.launch(executable_path=exe, headless=True)

                    context = await browser.new_context(viewport={"width": 1440, "height": 900})
                    page = await context.new_page()
                    console_errors: list[str] = []
                    page.on("pageerror", lambda err: console_errors.append(f"pageerror: {err}"))

                    await page.goto(jlab_url, wait_until="domcontentloaded")

                    # Wait for the jupy.chat panel to activate
                    panel = page.locator("#jupy-chat")
                    await panel.wait_for(state="visible", timeout=45_000)

                    state_el = panel.locator(".jupy-chat-state")
                    await state_el.wait_for(state="visible")
                    assert (await state_el.text_content()) == "offline"

                    # Pair this tab (triggers /pair/challenge -> pure-JS PoW -> /pair -> WS auth -> hello)
                    await panel.get_by_role("button", name="Pair this tab").click()
                    await page.wait_for_function(
                        "() => document.querySelector('#jupy-chat .jupy-chat-state')?.textContent === 'connected'",
                        timeout=20_000,
                    )

                    # Masked URL toggle check
                    mcp_input = panel.locator(".jupy-chat-mcpurl")
                    assert (await mcp_input.get_attribute("type")) == "password"
                    await panel.get_by_role("button", name="Show").click()
                    assert (await mcp_input.get_attribute("type")) == "text"
                    mcp_url = await mcp_input.input_value()
                    assert mcp_url.startswith(f"{hub_url}/mcp/s1_"), f"unexpected mcp_url: {mcp_url}"
                    await panel.get_by_role("button", name="Hide").click()
                    assert (await mcp_input.get_attribute("type")) == "password"

                    # MCP initialize, tools/list, and site_info
                    init = await mcp_rpc(http, mcp_url, "initialize", {}, req_id=1)
                    assert init["result"]["serverInfo"]["name"] == "jupy.chat"

                    tlist = await mcp_rpc(http, mcp_url, "tools/list", {}, req_id=2)
                    tool_names = [t["name"] for t in tlist["result"]["tools"]]
                    assert "cell_run" in tool_names and "notebook_create" in tool_names

                    si = await mcp_rpc(http, mcp_url, "tools/call", {"name": "site_info", "arguments": {}}, req_id=3)
                    assert si["result"]["structuredContent"]["runner_online"] is True
                    assert si["result"]["structuredContent"]["pair_id"].startswith("s1_")

                    # Create notebook & insert cell (non-prompted operations)
                    nb = await mcp_rpc(
                        http,
                        mcp_url,
                        "tools/call",
                        {"name": "notebook_create", "arguments": {"path": "live_e2e.ipynb"}},
                        req_id=4,
                    )
                    assert nb["result"]["structuredContent"]["ok"] is True
                    cell_id = nb["result"]["structuredContent"]["cell_id"]
                    assert cell_id

                    ed = await mcp_rpc(
                        http,
                        mcp_url,
                        "tools/call",
                        {
                            "name": "cell_edit",
                            "arguments": {"cell_id": cell_id, "source": "x = 21 * 2\nprint(f'ANSWER={x}')"},
                        },
                        req_id=5,
                    )
                    assert ed["result"]["structuredContent"]["ok"] is True

                    # Native JupyterLab confirmation gate: Deny first
                    deny_task = asyncio.create_task(
                        mcp_rpc(
                            http,
                            mcp_url,
                            "tools/call",
                            {"name": "cell_run", "arguments": {"cell_id": cell_id, "_confirmationReason": "compute answer"}},
                            req_id=6,
                        )
                    )
                    dialog = page.locator(".jp-Dialog")
                    await dialog.wait_for(state="visible", timeout=15_000)
                    assert "compute answer" in (await dialog.text_content() or "")
                    await dialog.get_by_role("button", name="Deny").click()
                    denied = await deny_task
                    assert denied["result"]["isError"] is True
                    assert denied["result"]["structuredContent"]["error"]["code"] == "user_cancelled"

                    # Now Allow -> executes inside real ipykernel!
                    allow_task = asyncio.create_task(
                        mcp_rpc(
                            http,
                            mcp_url,
                            "tools/call",
                            {"name": "cell_run", "arguments": {"cell_id": cell_id}},
                            req_id=7,
                        )
                    )
                    await dialog.wait_for(state="visible", timeout=15_000)
                    await dialog.get_by_role("button", name="Allow").click()
                    ran = await allow_task
                    assert ran["result"].get("isError", False) is False, f"cell_run failed: {ran}"
                    assert "ANSWER=42" in ran["result"]["content"][0]["text"]

                    # notebook_read verifies cell & output
                    read_nb = await mcp_rpc(
                        http,
                        mcp_url,
                        "tools/call",
                        {"name": "notebook_read", "arguments": {}},
                        req_id=8,
                    )
                    assert read_nb["result"]["structuredContent"]["cells"][0]["execution_count"] == 1

                    # file_write overwrite + lines (end_line: 0) with confirmation prompts
                    fw1 = asyncio.create_task(
                        mcp_rpc(
                            http,
                            mcp_url,
                            "tools/call",
                            {"name": "file_write", "arguments": {"path": "notes.txt", "content": "line1\nline2"}},
                            req_id=9,
                        )
                    )
                    await dialog.wait_for(state="visible", timeout=15_000)
                    await dialog.get_by_role("button", name="Allow").click()
                    assert (await fw1)["result"]["structuredContent"]["ok"] is True

                    fw2 = asyncio.create_task(
                        mcp_rpc(
                            http,
                            mcp_url,
                            "tools/call",
                            {
                                "name": "file_write",
                                "arguments": {
                                    "path": "notes.txt",
                                    "mode": "lines",
                                    "start_line": 1,
                                    "end_line": 0,
                                    "content": "HEADER",
                                },
                            },
                            req_id=10,
                        )
                    )
                    await dialog.wait_for(state="visible", timeout=15_000)
                    await dialog.get_by_role("button", name="Allow").click()
                    assert (await fw2)["result"]["structuredContent"]["ok"] is True

                    fr = await mcp_rpc(
                        http,
                        mcp_url,
                        "tools/call",
                        {"name": "file_read", "arguments": {"path": "notes.txt"}},
                        req_id=11,
                    )
                    assert fr["result"]["structuredContent"]["content"] == "HEADER\nline1\nline2"

                    # file_delete('.') must be rejected cleanly
                    fdel = asyncio.create_task(
                        mcp_rpc(
                            http,
                            mcp_url,
                            "tools/call",
                            {"name": "file_delete", "arguments": {"path": ".", "recursive": True}},
                            req_id=12,
                        )
                    )
                    await dialog.wait_for(state="visible", timeout=15_000)
                    await dialog.get_by_role("button", name="Allow").click()
                    del_res = await fdel
                    assert del_res["result"]["isError"] is True
                    assert (work_dir / "notes.txt").exists()

                    # Reload page: must auto-reconnect AND preserve the full mcp_url (reload bug fix)
                    await page.reload(wait_until="domcontentloaded")
                    await panel.wait_for(state="visible", timeout=45_000)
                    await page.wait_for_function(
                        "() => document.querySelector('#jupy-chat .jupy-chat-state')?.textContent === 'connected'",
                        timeout=20_000,
                    )
                    reloaded_url = await mcp_input.input_value()
                    assert reloaded_url == mcp_url

                    # Rotate URL: old mcp_url -> 401, new mcp_url -> 200
                    await panel.get_by_role("button", name="Rotate URL").click()
                    await page.wait_for_function(
                        "(oldUrl) => { const el = document.querySelector('#jupy-chat .jupy-chat-mcpurl'); return el && el.value && el.value !== oldUrl; }",
                        arg=mcp_url,
                        timeout=15_000,
                    )
                    rotated_url = await mcp_input.input_value()
                    assert rotated_url != mcp_url

                    old_check = await http.post(mcp_url, json={"jsonrpc": "2.0", "id": 1, "method": "ping"})
                    assert old_check.status_code == 401
                    new_si = await mcp_rpc(http, rotated_url, "tools/call", {"name": "site_info", "arguments": {}}, req_id=13)
                    assert new_si["result"]["structuredContent"]["runner_online"] is True

                    # Unpair (Revoke): closes WS, empties URL, rotated_url -> 401
                    await panel.get_by_role("button", name="Unpair").click()
                    await page.wait_for_function(
                        "() => document.querySelector('#jupy-chat .jupy-chat-state')?.textContent === 'offline' && document.querySelector('#jupy-chat .jupy-chat-mcpurl')?.value === ''",
                        timeout=15_000,
                    )
                    revoked_check = await http.post(rotated_url, json={"jsonrpc": "2.0", "id": 1, "method": "ping"})
                    assert revoked_check.status_code == 401

                    # Metrics verification
                    metrics_txt = (await http.get(f"http://127.0.0.1:{metrics_port}/metrics")).text
                    assert "jupychat_pairs_created_total 1" in metrics_txt
                    assert "jupychat_pairs_rotated_total 1" in metrics_txt
                    assert "jupychat_pairs_revoked_total 1" in metrics_txt

                    assert not console_errors, f"browser pageerrors observed: {console_errors}"
                    await browser.close()

            # Graceful shutdown check on jupychat-hub
            hub_proc.send_signal(signal.SIGTERM)
            rc = hub_proc.wait(timeout=10)
            assert rc == 0, f"jupychat-hub exited with {rc}"
        finally:
            for proc in (jlab_proc, hub_proc):
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()


def test_live_jupyterlab_playwright_e2e() -> None:
    asyncio.run(run_e2e())
