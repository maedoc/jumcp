#!/usr/bin/env python3
"""Build a PEP 503 static Python package index (plus landing page) for GitHub Pages."""

from __future__ import annotations

import argparse
import hashlib
import html
import re
import shutil
import sys
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from html.parser import HTMLParser
from pathlib import Path


DIST_SUFFIXES = (".whl", ".tar.gz")


def normalize_name(name: str) -> str:
    return re.sub(r"[-_.]+", "-", name).lower()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_dist_name(filename: str) -> str:
    if filename.endswith(".whl"):
        return normalize_name(filename.split("-", 1)[0])
    if filename.endswith(".tar.gz"):
        stem = filename[: -len(".tar.gz")]
        # sdist format: {name}-{version}
        return normalize_name(stem.rsplit("-", 1)[0])
    raise ValueError(f"unsupported distribution filename: {filename}")


def read_requires_python(path: Path) -> str:
    if path.suffix == ".whl":
        with zipfile.ZipFile(path) as zf:
            for member in zf.namelist():
                if member.endswith(".dist-info/METADATA"):
                    text = zf.read(member).decode("utf-8", errors="replace")
                    for line in text.splitlines():
                        if not line.strip():
                            break
                        if line.lower().startswith("requires-python:"):
                            return line.split(":", 1)[1].strip()
    return ">=3.9"


class _AnchorParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.links: list[tuple[str, str]] = []
        self._href: str | None = None
        self._text: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag.lower() == "a":
            attr_map = dict(attrs)
            self._href = attr_map.get("href")
            self._text = []

    def handle_data(self, data: str) -> None:
        if self._href is not None:
            self._text.append(data)

    def handle_endtag(self, tag: str) -> None:
        if tag.lower() == "a" and self._href is not None:
            self.links.append((self._href, "".join(self._text).strip()))
            self._href = None
            self._text = []


def _fetch_text(url: str, timeout: float = 15.0) -> str | None:
    req = urllib.request.Request(url, headers={"User-Agent": "jumcp-pages-index-builder"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.read().decode("utf-8", errors="replace")
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        print(f"note: skipping preserve from {url}: {exc}", file=sys.stderr)
        return None


def preserve_existing_packages(simple_url: str, packages_dir: Path, keep_names: set[str]) -> None:
    root_url = simple_url.rstrip("/") + "/"
    root_html = _fetch_text(root_url)
    if not root_html:
        return
    root_parser = _AnchorParser()
    root_parser.feed(root_html)

    for href, _ in root_parser.links:
        proj_url = urllib.parse.urljoin(root_url, href)
        proj_html = _fetch_text(proj_url)
        if not proj_html:
            continue
        proj_parser = _AnchorParser()
        proj_parser.feed(proj_html)
        for pkg_href, _ in proj_parser.links:
            parsed = urllib.parse.urlsplit(urllib.parse.urljoin(proj_url, pkg_href))
            filename = Path(parsed.path).name
            if not filename.endswith(DIST_SUFFIXES) or filename in keep_names:
                continue
            expected_sha = None
            if parsed.fragment.startswith("sha256="):
                expected_sha = parsed.fragment.split("=", 1)[1].lower()
            download_url = urllib.parse.urlunsplit(
                (parsed.scheme, parsed.netloc, parsed.path, parsed.query, "")
            )
            dest = packages_dir / filename
            req = urllib.request.Request(
                download_url, headers={"User-Agent": "jumcp-pages-index-builder"}
            )
            try:
                with urllib.request.urlopen(req, timeout=30.0) as resp:
                    data = resp.read()
            except (urllib.error.URLError, TimeoutError, OSError) as exc:
                print(f"note: could not preserve {filename}: {exc}", file=sys.stderr)
                continue
            actual_sha = hashlib.sha256(data).hexdigest()
            if expected_sha and actual_sha != expected_sha:
                print(
                    f"warning: sha256 mismatch preserving {filename}; skipping",
                    file=sys.stderr,
                )
                continue
            dest.write_bytes(data)
            print(f"preserved {filename} ({actual_sha[:12]}...)")


def build_index(
    dist_dir: Path,
    out_dir: Path,
    base_url: str,
    preserve_from: str | None = None,
) -> None:
    dist_files = sorted(
        p for p in dist_dir.iterdir() if p.is_file() and p.name.endswith(DIST_SUFFIXES)
    )
    if not dist_files:
        raise SystemExit(f"no .whl or .tar.gz distributions found in {dist_dir}")

    if out_dir.exists():
        shutil.rmtree(out_dir)
    packages_dir = out_dir / "packages"
    simple_dir = out_dir / "simple"
    packages_dir.mkdir(parents=True, exist_ok=True)
    simple_dir.mkdir(parents=True, exist_ok=True)

    new_names: set[str] = set()
    for src in dist_files:
        shutil.copy2(src, packages_dir / src.name)
        new_names.add(src.name)

    if preserve_from:
        preserve_existing_packages(preserve_from, packages_dir, new_names)

    by_project: dict[str, list[tuple[Path, str, str]]] = {}
    for pkg in sorted(packages_dir.iterdir()):
        if not pkg.is_file() or not pkg.name.endswith(DIST_SUFFIXES):
            continue
        proj = parse_dist_name(pkg.name)
        digest = sha256_file(pkg)
        req_py = read_requires_python(pkg)
        by_project.setdefault(proj, []).append((pkg, digest, req_py))

    # .nojekyll ensures GitHub Pages serves files verbatim
    (out_dir / ".nojekyll").write_text("", encoding="utf-8")

    # /simple/index.html (PEP 503 root)
    root_links = "\n    ".join(
        f'<a href="{html.escape(proj)}/">{html.escape(proj)}</a>'
        for proj in sorted(by_project)
    )
    (simple_dir / "index.html").write_text(
        f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="pypi:repository-version" content="1.0">
  <title>Simple Index</title>
</head>
<body>
  {root_links}
</body>
</html>
""",
        encoding="utf-8",
    )

    # /simple/<project>/index.html (PEP 503 per-project)
    for proj, items in sorted(by_project.items()):
        proj_dir = simple_dir / proj
        proj_dir.mkdir(parents=True, exist_ok=True)
        anchors = []
        for pkg, digest, req_py in items:
            href = f"../../packages/{urllib.parse.quote(pkg.name)}#sha256={digest}"
            req_attr = f' data-requires-python="{html.escape(req_py)}"' if req_py else ""
            anchors.append(
                f'  <a href="{html.escape(href)}"{req_attr}>{html.escape(pkg.name)}</a><br>'
            )
        (proj_dir / "index.html").write_text(
            f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="pypi:repository-version" content="1.0">
  <title>Links for {html.escape(proj)}</title>
</head>
<body>
  <h1>Links for {html.escape(proj)}</h1>
{chr(10).join(anchors)}
</body>
</html>
""",
            encoding="utf-8",
        )

    # Human-friendly landing page at /index.html
    clean_base = base_url.rstrip("/")
    simple_url = f"{clean_base}/simple/"
    rows = []
    for proj, items in sorted(by_project.items()):
        for pkg, digest, _ in items:
            href = f"packages/{urllib.parse.quote(pkg.name)}"
            rows.append(
                f"<tr><td><a href=\"{html.escape(href)}\">{html.escape(pkg.name)}</a></td>"
                f"<td><code>{digest}</code></td></tr>"
            )

    (out_dir / "index.html").write_text(
        f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>jumcp — Python Package Index</title>
  <style>
    body {{ font-family: system-ui, -apple-system, sans-serif; max-width: 820px; margin: 2.5rem auto; padding: 0 1rem; line-height: 1.5; color: #1f2328; }}
    pre {{ background: #f6f8fa; padding: 0.9rem 1rem; border-radius: 6px; overflow-x: auto; }}
    code {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.9em; }}
    table {{ border-collapse: collapse; width: 100%; margin-top: 1rem; font-size: 0.9rem; }}
    th, td {{ text-align: left; padding: 0.45rem 0.6rem; border-bottom: 1px solid #d0d7de; word-break: break-all; }}
    a {{ color: #0969da; }}
  </style>
</head>
<body>
  <h1>jumcp Python Package Index</h1>
  <p>Prebuilt JupyterLab 4 / JupyterLite extension wheels for <a href="https://jumcp.xyz">jumcp.xyz</a> (<a href="https://github.com/maedoc/jumcp">GitHub</a>).</p>

  <h2>Install with pip</h2>
  <pre><code>pip install --extra-index-url {html.escape(simple_url)} jumcp</code></pre>

  <h2>Install with uv</h2>
  <pre><code>uv pip install --extra-index-url {html.escape(simple_url)} jumcp</code></pre>

  <h2>PEP 503 Simple Index</h2>
  <p><a href="simple/">{html.escape(simple_url)}</a></p>

  <h2>Available Distributions</h2>
  <table>
    <thead><tr><th>File</th><th>SHA-256</th></tr></thead>
    <tbody>
      {"".join(rows)}
    </tbody>
  </table>
</body>
</html>
""",
        encoding="utf-8",
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dist", type=Path, required=True, help="Directory with .whl / .tar.gz files")
    parser.add_argument("--out", type=Path, required=True, help="Output site directory")
    parser.add_argument(
        "--base-url",
        default="https://maedoc.github.io/jumcp",
        help="Canonical GitHub Pages base URL",
    )
    parser.add_argument(
        "--preserve-from",
        default=None,
        help="Optional existing PEP 503 /simple/ URL to carry forward older versions",
    )
    args = parser.parse_args()
    build_index(args.dist, args.out, args.base_url, args.preserve_from)


if __name__ == "__main__":
    main()
