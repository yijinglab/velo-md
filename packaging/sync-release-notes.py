#!/usr/bin/env python3
"""Render Chinese GitHub Release notes + platform download guide, and sync live Releases via `gh`."""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys
import tempfile

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
TEMPLATE_PATH = REPO_ROOT / "packaging" / "RELEASE_NOTES.md"

HISTORICAL_NOTES: dict[str, str] = {
    "v1.0.1": """# Velo-MD v1.0.1

> **Rust + GPUI + Ropey + Typst 原生构建的高性能流式 Markdown 编辑器**

---

## 📥 下载选型指南

| 操作系统 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / 11（64 位 x64）** | `velo-md.exe` 或 `Velo-MD-Windows.zip` | 单文件绿色可执行程序（DirectX 11 硬件加速），免安装双击即用；浏览器拦截直下 `.exe` 时可选 `.zip` |
| **macOS（Apple Silicon / M 系列）** | `Velo-MD-macOS.zip` | 解压后将 `Velo-MD.app` 拖入「应用程序」；首次打开如遇 Gatekeeper 提示请执行 `xattr -cr /Applications/Velo-MD.app` |

> 💡 如需 **macOS Intel + M 系列通用包（macOS 12.3+）** 或 **Ubuntu / Debian / Arch Linux（x86_64 & ARM64）** 安装包，请前往最新的 [Release V1.1.0](https://github.com/yijinglab/velo-md/releases/tag/v1.1.0)。

---

## ✨ v1.0.1 更新内容

- **修复左侧大纲与目录树滚动条无法拖拽的问题**：为左侧栏（文件树 / 文档大纲 / 跳行与指标）补齐独立的窗口捕获期 125Hz 节流拖拽与悬停高亮反馈，长文档大纲可平滑拖住滚动。
- **跨平台版本构建**：Windows x64 与 macOS 均通过 50MB 超大文档加载、内存与 Typst BGRA 公式门禁验收。

**完整提交记录**：https://github.com/yijinglab/velo-md/compare/v1.0...v1.0.1
""",
    "v1.0": """# Velo-MD v1.0

> **Velo-MD 首个正式版 — Rust + GPUI + Ropey + Typst 高性能流式 Markdown 创作工作台**

---

## 📥 下载选型指南

| 操作系统 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / 11（64 位 x64）** | `velo-md.exe` 或 `Velo-MD-Windows.zip` | 单文件绿色可执行程序（DirectX 11 硬件加速），免安装双击即用；浏览器拦截直下 `.exe` 时可选 `.zip` |
| **macOS（Apple Silicon / M 系列）** | `Velo-MD-macOS.zip` | 解压后将 `Velo-MD.app` 拖入「应用程序」；首次打开如遇 Gatekeeper 提示请执行 `xattr -cr /Applications/Velo-MD.app` |

> 💡 如需 **macOS Intel + M 系列通用包（macOS 12.3+）** 或 **Ubuntu / Debian / Arch Linux（x86_64 & ARM64）** 安装包，请前往最新的 [Release V1.1.0](https://github.com/yijinglab/velo-md/releases/tag/v1.1.0)。

---

## ✨ v1.0 核心特性

- **50MB 极速引擎**：`memmap2` + 单趟 SIMD 分块（4096B 硬上限）+ Ropey 文本底座 + 120Hz 虚拟列表。
- **流式块级写作与印刷级公式**：内置 MiTeX 0.2 + Typst 0.13 内存公式管线与 2x Retina 放大灯箱，零系统字体扫描。
- **本地与网络图片引擎**：支持直接粘贴截图/图片、渐进解码缓存与 2400px 高清灯箱。
- **双栏偏好设置与多云图床**：支持自定义字体/字号/字重/行高/段距、自定义临时目录，以及 GitHub、腾讯云 COS、阿里云 OSS/COS（含网址后缀）和自定义 Web 图床。

**完整提交记录**：https://github.com/yijinglab/velo-md/commits/v1.0
""",
}


def render_release_notes(
    tag: str,
    has_updater: bool,
    repo: str = "yijinglab/velo-md",
    prev_tag: str | None = None,
) -> str:
    if tag in HISTORICAL_NOTES:
        return HISTORICAL_NOTES[tag]

    version = tag[1:] if tag.startswith(("v", "V")) else tag
    tpl = TEMPLATE_PATH.read_text(encoding="utf-8")

    if not has_updater:
        # Remove the in-app updater section cleanly for releases built prior to commit 287a98a
        tpl = re.sub(
            r"<!-- UPDATER_SECTION_START -->.*?<!-- UPDATER_SECTION_END -->\n*",
            "",
            tpl,
            flags=re.S,
        )
        # Renumber section 4 -> section 3 so numbering stays contiguous
        tpl = tpl.replace("### 4. 侧栏大纲交互、双栏偏好设置与多云图床", "### 3. 侧栏大纲交互、双栏偏好设置与多云图床")
        tpl = tpl.replace("<!-- MANIFEST_NOTE -->", "")
    else:
        tpl = tpl.replace("<!-- UPDATER_SECTION_START -->\n", "")
        tpl = tpl.replace("<!-- UPDATER_SECTION_END -->\n", "")
        tpl = tpl.replace(
            "<!-- MANIFEST_NOTE -->",
            "，且本次发布同步附带 `SHA256SUMS.txt` 与 `update-manifest.json` 供内置安全更新器自动核验",
        )

    if prev_tag:
        compare_url = f"https://github.com/{repo}/compare/{prev_tag}...{tag}"
    elif tag == "v1.1.0":
        compare_url = f"https://github.com/{repo}/compare/v1.0.1...v1.1.0"
    else:
        compare_url = f"https://github.com/{repo}/releases/tag/{tag}"

    return (
        tpl.replace("{{TAG}}", tag)
        .replace("{{VERSION}}", version)
        .replace("{{COMPARE_URL}}", compare_url)
    )


def sync_existing_github_releases(repo: str) -> None:
    proc = subprocess.run(
        ["gh", "api", f"repos/{repo}/releases"],
        check=True,
        capture_output=True,
        text=True,
    )
    releases = json.loads(proc.stdout)
    tags_sorted = [r["tag_name"] for r in releases if r.get("tag_name")]
    print(f"Found {len(releases)} GitHub releases: {tags_sorted}")

    for idx, rel in enumerate(releases):
        tag = rel.get("tag_name", "")
        if not tag:
            continue
        asset_names = {a.get("name", "") for a in rel.get("assets", [])}
        has_updater = "update-manifest.json" in asset_names or "SHA256SUMS.txt" in asset_names
        prev_tag = tags_sorted[idx + 1] if idx + 1 < len(tags_sorted) else None

        if tag in HISTORICAL_NOTES or tag.startswith("v1.1") or has_updater:
            rendered = render_release_notes(
                tag=tag,
                has_updater=has_updater,
                repo=repo,
                prev_tag=prev_tag,
            )
            current_body = (rel.get("body") or "").strip()
            if current_body == rendered.strip():
                print(f"[skip] {tag} release notes already up to date.")
                continue

            with tempfile.NamedTemporaryFile("w", suffix=".md", delete=False, encoding="utf-8") as f:
                f.write(rendered)
                notes_file = f.name

            try:
                subprocess.run(
                    ["gh", "release", "edit", tag, "--repo", repo, "--notes-file", notes_file],
                    check=True,
                )
                print(f"[updated] {tag} (has_updater={has_updater})")
            finally:
                pathlib.Path(notes_file).unlink(missing_ok=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="Render or sync Velo-MD GitHub Release notes.")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_render = sub.add_parser("render")
    p_render.add_argument("tag")
    p_render.add_argument("output")
    p_render.add_argument("--has-updater", choices=["true", "false"], default="true")
    p_render.add_argument("--repo", default="yijinglab/velo-md")
    p_render.add_argument("--prev-tag", default=None)

    p_sync = sub.add_parser("sync")
    p_sync.add_argument("--repo", default="yijinglab/velo-md")

    args = parser.parse_args()
    if args.cmd == "render":
        text = render_release_notes(
            tag=args.tag,
            has_updater=(args.has_updater == "true"),
            repo=args.repo,
            prev_tag=args.prev_tag,
        )
        out = pathlib.Path(args.output)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(text, encoding="utf-8")
        print(f"Rendered release notes for {args.tag} -> {out} ({len(text)} chars)")
        return 0

    if args.cmd == "sync":
        sync_existing_github_releases(args.repo)
        return 0

    return 1


if __name__ == "__main__":
    sys.exit(main())
