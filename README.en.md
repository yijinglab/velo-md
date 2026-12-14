<p align="center">
  <img src="assets/logo.png" width="112" alt="Velo-MD Logo" />
</p>
<h1 align="center">Velo-MD</h1>

<p align="center">
  <strong>High-Performance Native Rust Markdown Studio — Built with GPUI, Ropey &amp; Typst</strong>
</p>

<p align="center">
  <a href="README.md">简体中文</a> · <strong>English</strong>
</p>

<p align="center">
  <a href="https://github.com/yijinglab/velo-md/releases"><img src="https://img.shields.io/github/v/release/yijinglab/velo-md?style=flat-square&color=6366F1&label=Release" alt="Latest Release" /></a>
  <a href="https://github.com/yijinglab/velo-md/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/yijinglab/velo-md/ci.yml?branch=main&style=flat-square&label=CI%20%26%2050MB%20Gate" alt="CI Status" /></a>
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2B%20%7C%20macOS%2012.3%2B%20%7C%20Linux%20x64%2FARM64-10B981?style=flat-square" alt="Platforms" />
  <img src="https://img.shields.io/badge/Engine-Rust%20%2B%20GPUI%20%2B%20Ropey%20%2B%20Typst%200.13-4F46E5?style=flat-square" alt="Engine" />
  <img src="https://img.shields.io/badge/License-Apache--2.0-64748B?style=flat-square" alt="License" />
</p>

---

**Velo-MD** is a 100% native desktop Markdown studio written in **Rust + GPUI + Ropey + Typst 0.13**. No Electron, no Chromium, no Node.js — engineered for **sub-60ms 50MB file opening, 120Hz virtualized scrolling, low-friction inline editing, publication-grade vector math &amp; PDF export, native pure-Rust Mermaid diagrams, multi-tab workspace productivity, and Ed25519-signed binary delta updates**.

<p align="center">
  <img src="assets/demos/hero-flow.svg" width="900" alt="Velo-MD 50MB Instant Open, Live Typst Math &amp; Native Mermaid Demo" />
</p>

---

## Download &amp; Install

Grab prebuilt zero-dependency binaries or native installers from [GitHub Releases](https://github.com/yijinglab/velo-md/releases):

| Platform &amp; Baseline | Package | Installation Notes |
|---|---|---|
| **Windows 10 (1903+) / 11 (x64)** | **`Velo-MD-Setup-x64.exe`** (Installer)<br>or `velo-md.exe` / `Velo-MD-Windows.zip` (Portable) | Native DirectX 11 GPU acceleration. Run the Inno Setup installer for Start Menu/Desktop shortcuts &amp; `.md` file association, or run the single-file portable executable directly |
| **macOS 12.3+ Monterey+ (Apple Silicon &amp; Intel)** | **`Velo-MD-macOS-universal.dmg`** (or `arm64.dmg` / `x86_64.dmg` / `.zip`) | Native Metal GPU acceleration (`arm64` + `x86_64` Universal2). Open `.dmg` and drag `Velo-MD.app` into `/Applications`. On first launch (ad-hoc signed), run `xattr -cr /Applications/Velo-MD.app` if prompted by Gatekeeper |
| **Ubuntu 22.04+ / Debian 12+ (`x86_64` / `ARM64`)** | **`velo-md_<ver>_amd64.deb`** / **`velo-md_<ver>_arm64.deb`** | Native Wayland &amp; X11 + Vulkan acceleration. Install via `sudo apt install ./velo-md_*_amd64.deb` (auto-registers desktop icon &amp; `.md` MIME types) |
| **Arch Linux &amp; Generic Linux (`x86_64` / `aarch64`)** | **`Velo-MD-Linux-x86_64.tar.gz`** / **`aarch64.tar.gz`** + [`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD) | Extract and run `./install.sh` (`~/.local`, rootless) or `sudo ./install.sh --system`, or build a native `pacman` package with `makepkg -si` |

---

## Multi-Tab Workspace, Command Palette &amp; Conflict Safety

<p align="center">
  <img src="assets/demos/workspace-palette.svg" width="900" alt="Velo-MD Multi-Tab Workspace, Command Palette Ctrl+K &amp; External Change Guard" />
</p>

---

## Publishing, Multi-Cloud Image Hosting &amp; Signed Delta Updates

<p align="center">
  <img src="assets/demos/pdf-cloud-update.svg" width="900" alt="Velo-MD Native Vector PDF, Multi-Cloud Image Bed &amp; Ed25519 Signed Delta Updater" />
</p>

---

## Feature Matrix

| Area | Highlights |
|---|---|
| **50MB Instant Engine** | Direct sequential read (`<= 4 MiB`) for sub-millisecond small-file open; `memmap2` + single-pass SIMD chunking (`4096B` hard UTF-8 cap) + parallel `Ropey` construction for giant files. Opens **50MB / 506k blocks in 48–58 ms** at `< 90 MiB` RSS across all 4 platforms |
| **Three View Modes &amp; Smart Typing Ergonomics** | **Live Preview**, **Resizable Split View** (`22%–78%`, double-click divider to reset), **Frameless Source Mode**, and **Zen Mode**. Low-friction inline active editing with **live Typst math preview strip**, smart `Enter` (auto-expands GFM pipe table headers, continues/exits lists, tasks &amp; quotes), `Tab`/`Shift+Tab` list indent/outdent, auto-pairing &amp; selection wrapping (`()[]{}"\`$*~`), smart Backspace pair deletion, and `Alt+↑/↓` atomic block move |
| **Multi-Tab Workspace &amp; Document Safety** | Zero-copy multi-tab bar (`Ctrl+T` / `Ctrl+Tab` / `Ctrl+W`), debounced auto-save (`500–30000 ms`, configurable in Preferences), background external file change watcher (`mtime`/size conflict banner pausing auto-save to prevent overwrites), atomic `.tmp -> sync_all -> rename` saves, and unsaved close protection |
| **Command Palette &amp; Global Workspace Search** | `Ctrl/Cmd+K` unified fuzzy Command Palette (commands, current outline headings, workspace &amp; recent files — searchable in both English &amp; Chinese) and `Ctrl/Cmd+Shift+F` parallel multi-file full-text search across the workspace |
| **Rich Technical Markdown &amp; Native Diagrams** | **GitHub Alerts** (`> [!NOTE]` / `TIP` / `IMPORTANT` / `WARNING` / `CAUTION`), **YAML Frontmatter** visual metadata card, interactive **`<details><summary>`** disclosure blocks, **Footnotes** (`[^id]` &amp; `[^id]: ...`), **Superscript / Subscript** (`<sup>`, `<sub>`, `^sup^`, `~sub~`), **pure-Rust Mermaid diagrams** (`flowchart`/`graph`, `sequenceDiagram`, `stateDiagram`, `pie`, `classDiagram`, `gantt` rendered natively via Typst 0.13), and an interactive **Visual Table Editor** (`+Row`/`+Col`/reorder/alignment/cell editing) |
| **Publication-Grade Vector PDF &amp; Typst Math** | Native **Vector PDF Export** (`typst-pdf 0.13`) directly from Markdown + MiTeX 0.2 math + native vector Mermaid + embedded local/Data-URI PNG/JPG/GIF images + PDF `/Outlines` bookmarks — zero external browser or CLI needed, with graceful per-formula degradation. Plus 2x supersampled Retina math lightbox |
| **Progressive Media &amp; Animated GIF/WebP** | Local files, Data URIs, and remote HTTPS images (32-slot singleflight disk cache, 128 MiB LRU, Lookahead-3 prefetch, 2400px lightbox) plus native GPU **multi-frame animated GIF &amp; WebP playback** |
| **Multi-Cloud Image Hosting (Pure Rust)** | Zero OpenSSL (`rustls`). Built-in **Local**, **GitHub Contents API**, **Tencent COS (XML V5)**, **Aliyun OSS (V1 HMAC)**, and **Custom Web API** (PicGo / LskyPro / Chevereto compatible) with 1-click connectivity test &amp; automatic local fallback |
| **Lightweight Bilingual i18n (`zh-CN` / `en-US`)** | Zero-dependency live Chinese/English UI toggle right from the menubar (`EN`/`中文`), status bar, Preferences Studio, or Command Palette — instant hot switch with zero restart |
| **Ed25519 Signed &amp; Binary Delta Updater** | Pure-Rust **Ed25519 / Minisign** strict signature verification (`ed25519-dalek::VerifyingKey::verify_strict`), **`VDELTA01` (`qbsdiff`) binary delta updates** with dual base/target SHA-256 verification and automatic full-package fallback, HTTPS host allowlist, binary magic header inspection, and automatic China mirror acceleration |

---

## Three Non-Negotiable Architecture Iron Laws

1. **Zero System Font Scanning**: Typst math, Mermaid diagrams, and PDF export exclusively use a global `OnceLock<SharedTypstResources>` singleton backed by `typst-assets` embedded fonts, calling `comemo::evict(32)` after every compile.
2. **BGRA8 with 2x Supersampling**: `typst_render::render` renders at `window.scale_factor() * 2.0` and converts RGBA to GPUI's native BGRA in-place (`px.swap(0, 2)`), enforced in CI with `\textcolor{red}{E=mc^2}` (`B==0 && G==0 && R==255`).
3. **4096-Byte Hard Chunk Cap**: The SIMD chunk scanner guarantees no block exceeds `4096` bytes, splitting at the nearest `\n` or valid UTF-8 boundary (`(byte & 0xC0) != 0x80`) so 5MB unbroken Base64 blobs never stall UI layout.

---

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl/Cmd + K` | Unified Command Palette (commands / headings / files) |
| `Ctrl/Cmd + Shift + F` | Cross-file Workspace Full-Text Search |
| `Ctrl/Cmd + T` / `Ctrl + Tab` / `Ctrl + W` | New tab / cycle tabs / close tab |
| Click block / `Esc` | Inline edit block / commit &amp; return to preview |
| `Enter` (in active block) | Smart table header expansion, list/task/quote continuation &amp; empty exit |
| `Tab` / `Shift + Tab` | Indent / outdent list items (or confirm code fence language popup) |
| `Alt + ↑` / `Alt + ↓` | Move current block up / down atomically (with undo) |
| `Ctrl/Cmd + Enter` / `Ctrl/Cmd + Shift + Enter` | Insert new block below / above |
| `Ctrl/Cmd + /` / `Ctrl/Cmd + Shift + D` | Cycle view modes / Split View |
| `Ctrl/Cmd + F` / `Ctrl/Cmd + H` | Find / Find &amp; Replace in document |
| `Ctrl/Cmd + ,` / `Ctrl/Cmd + Shift + L` | Open Preferences / Toggle Dark &amp; Light theme |
| `Ctrl/Cmd + Z` / `Ctrl/Cmd + Shift + Z` (`Y`) | Fine-grained single-step Undo / Redo (2,048 steps) |
| `Ctrl/Cmd + \` / `Ctrl/Cmd + Shift + E` | Toggle Sidebar / Toggle Zen Mode |
| `F1` | Keyboard Shortcuts &amp; Guide |

---

## Headless CLI Tools (Benchmarks, Delta Patches &amp; Ed25519 Signing)

```bash
# Launch desktop GUI
velo-md [path/to/doc.md]

# Generate & run 50MB red-team benchmark gate
velo-md --gen-stress 50MB_stress.md
velo-md --headless-bench 50MB_stress.md

# Build & apply self-verifying VDELTA01 binary delta patches
velo-md --make-delta old-velo-md.exe new-velo-md.exe patch.vdelta
velo-md --apply-delta old-velo-md.exe patch.vdelta rebuilt.exe

# Sign & verify release manifests with Ed25519 / Minisign (strict verification)
VELO_UPDATE_SIGNING_KEY="<64-hex-seed>" velo-md --sign-file update-manifest.json update-manifest.json.minisig
velo-md --verify-file update-manifest.json update-manifest.json.minisig "<RW...-pubkey>"
```

> **Maintainer CI Signing Setup**: Configure repository secret `VELO_UPDATE_SIGNING_KEY` (32-byte Ed25519 seed in hex/base64) and repository variable `VELO_RELEASE_PUBKEY` (corresponding `RW...` Minisign or 64-hex public key). GitHub Actions automatically compiles the pinned public key into binaries, generates `.vdelta` delta patches against the previous release, and signs `update-manifest.json` + `SHA256SUMS.txt`.

---

## Module Architecture

```text
src/main.rs                Entrypoint: GUI + --gen-stress / --headless-bench / --make-delta / --sign-file CLI
src/document.rs            mmap + Ropey + single-pass SIMD chunker (4096B cap) + atomic swap/undo + TOC
src/markdown.rs            Rich Markdown AST (Alerts, Frontmatter, Details, Footnotes, sup/sub, Mermaid)
src/mermaid.rs             Pure-Rust Mermaid parser & Typst 0.13 vector diagram emitter (6 diagram types)
src/pdf_export.rs          Native Typst 0.13 -> typst-pdf vector PDF exporter with outlines & image embedding
src/typst_engine.rs        OnceLock FontBook + MiTeX 0.2 + Typst 0.13 BGRA 2x supersampling & snippet cache
src/image_engine.rs        Progressive local/Data-URI/remote image decoder + animated GIF/WebP playback
src/workspace_search.rs    Parallel workspace full-text search, fuzzy scoring & disk mtime/size stamp
src/delta.rs               Pure-Rust VDELTA01 (qbsdiff) binary delta engine + Ed25519/Minisign verify_strict
src/updater.rs             Anti-hijack updater: Ed25519 verification, delta patching, dual-source consensus
src/i18n.rs                Lightweight zero-dependency zh-CN / en-US localization layer
src/syntax.rs              Zero-dep 50+ language code fence autocomplete & 8-family syntax highlighter
src/uploader.rs            Pure-Rust multi-cloud image uploader (GitHub / COS / OSS / Custom Web)
src/settings.rs            Zero-dep RFC 8259 JSON config persistence (language, theme, font, auto-save, beds)
src/editor_view/           16 clean UI submodules (tabs, palette, smart_edit, table_editor, canvas, chrome, ...)
```

---

## Four-Platform 50MB Benchmark Gate (GitHub Actions Native Runners)

```text
Workload         52,261,771 B (49.84 MiB) · 506,281 blocks · 1,280 hard-cap chunks
Windows x64      Load+FirstScreen 55–78 ms · RSS 76.1 MiB · Typst cold/warm 3.3 / 0.004 ms -> PASS
macOS 12.3+      Load+FirstScreen 55–86 ms · RSS 87.4 MiB · Typst cold/warm 0.9 / 0.002 ms -> PASS
Linux x86_64     Load+FirstScreen 48–88 ms · RSS 76.7 MiB · Typst cold/warm 0.5 / 0.001 ms -> PASS
Linux ARM64      Load+FirstScreen 47–58 ms · RSS 75.5 MiB · Typst cold/warm 0.6 / 0.002 ms -> PASS
BGRA Red Gate    \textcolor{red}{E=mc^2} verified B==0 && G==0 && R==255 -> PASS
```

---

## License

Licensed under the [Apache-2.0 License](LICENSE).
