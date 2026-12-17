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
    "v1.2.1": """# Velo-MD v1.2.1

> **Rust + GPUI + Ropey + Typst 0.13 原生构建的高性能流式 Markdown 创作工作台**
> 50MB 超大文档毫秒秒开 · 120Hz 满帧虚拟滚动 · 原生矢量 PDF 导出 · 纯 Rust Mermaid 图表 · 多标签与 Ctrl+K 命令面板 · 中英双语热切 · Ed25519 签名与二进制差分更新

---

## 📥 全平台下载选型指南（对应版本怎么选？）

请按您的**操作系统与芯片架构**直接选择对应安装包（均为零运行时依赖原生构建，开箱即用）：

| 操作系统与芯片架构 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / Windows 11（64 位 x64）** | **`Velo-MD-Setup-x64.exe`**（标准安装版）<br>或 `velo-md.exe` / `Velo-MD-Windows.zip`（单文件绿色版） | DirectX 11 GPU 硬件加速；标准安装版自动创建开始菜单/桌面快捷方式并关联 `.md`/`.markdown` 文件；绿色版免安装双击即用 |
| **macOS 12.3+ Monterey 及以上（M1 / M2 / M3 / M4 芯片 Mac）** | **`Velo-MD-macOS-arm64.dmg`**（推荐）<br>或 `Velo-MD-macOS-arm64.zip` / `Velo-MD-macOS-universal.dmg` | 纯 Apple Silicon 原生包体积更小、Metal 硬件加速；打开 `.dmg` 将 `Velo-MD.app` 拖入 `Applications` |
| **macOS 12.3+ Monterey 及以上（Intel 芯片 Mac）** | **`Velo-MD-macOS-x86_64.dmg`**（推荐）<br>或 `Velo-MD-macOS-x86_64.zip` / `Velo-MD-macOS-universal.dmg` | 纯 Intel 原生包体积更小；打开 `.dmg` 将 `Velo-MD.app` 拖入 `Applications` |
| **macOS 12.3+（不确定芯片型号 / 跨机型通用）** | **`Velo-MD-macOS-universal.dmg`** / `.zip` | Universal2 单包同时内含 `arm64 + x86_64` 双架构，Intel 与 M 系列 Mac 均可原生运行 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+、Mint、Deepin/UOS（x86_64 电脑）** | **`velo-md_1.2.1_amd64.deb`** | 执行 `sudo apt install ./velo-md_1.2.1_amd64.deb`，自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+（ARM64 / 树莓派 4/5 等）** | **`velo-md_1.2.1_arm64.deb`** | 执行 `sudo apt install ./velo-md_1.2.1_arm64.deb`，原生 Wayland & X11 + Vulkan 硬件加速 |
| **Arch Linux / Manjaro / Fedora / openSUSE 等通用 Linux（x86_64）** | **`Velo-MD-Linux-x86_64.tar.gz`** | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system` |
| **Arch Linux ARM / Asahi Linux 等通用 Linux（ARM64 / aarch64）** | **`Velo-MD-Linux-aarch64.tar.gz`** | 解压后运行 `./install.sh` 即可安装桌面快捷方式与 `.md` 关联 |

---

## ✨ v1.2.1 核心更新

- **正式启用 Ed25519 / Minisign 非对称签名与官方公钥静态固化**：四平台二进制内置官方 Ed25519 发布公钥（`RWQXxGTmw2au0sEy6/Rx/YfrrO9iEaPfg1s8f0gMSVfyVJFbDdzDBb0K`，Key ID `17c464e6c366aed2`），发布同步附带经 CI 严格自验签的 `update-manifest.json.minisig` 与 `SHA256SUMS.txt.minisig`；
- **`VDELTA01` 纯 Rust 二进制差分补丁**：自动生成相对上一版本的 `.vdelta` 增量补丁，客户端更新优先下载极小差分包本地重建，异常无缝回退完整包；
- **完整继承 v1.2.0 全部核心特性**：多标签工作区、自动保存与冲突检测、原生 Typst 矢量 PDF 导出、纯 Rust Mermaid、动图播放、可视化表格编辑器、中英双语热切与全平台原生安装包。

**完整提交记录**：https://github.com/yijinglab/velo-md/compare/v1.2.0...v1.2.1
""",
    "v1.2.0": """# Velo-MD v1.2.0

> **Rust + GPUI + Ropey + Typst 0.13 原生构建的高性能流式 Markdown 创作工作台**
> 50MB 超大文档毫秒秒开 · 120Hz 满帧虚拟滚动 · 原生矢量 PDF 导出 · 纯 Rust Mermaid 图表 · 多标签与 Ctrl+K 命令面板 · 中英双语热切 · 二进制差分更新

---

## 📥 全平台下载选型指南（对应版本怎么选？）

请按您的**操作系统与芯片架构**直接选择对应安装包（均为零运行时依赖原生构建，开箱即用）：

| 操作系统与芯片架构 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / Windows 11（64 位 x64）** | **`Velo-MD-Setup-x64.exe`**（标准安装版）<br>或 `velo-md.exe` / `Velo-MD-Windows.zip`（单文件绿色版） | DirectX 11 GPU 硬件加速；标准安装版自动创建开始菜单/桌面快捷方式并关联 `.md`/`.markdown` 文件；绿色版免安装双击即用 |
| **macOS 12.3+ Monterey 及以上（M1 / M2 / M3 / M4 芯片 Mac）** | **`Velo-MD-macOS-arm64.dmg`**（推荐）<br>或 `Velo-MD-macOS-arm64.zip` / `Velo-MD-macOS-universal.dmg` | 纯 Apple Silicon 原生包体积更小、Metal 硬件加速；打开 `.dmg` 将 `Velo-MD.app` 拖入 `Applications` |
| **macOS 12.3+ Monterey 及以上（Intel 芯片 Mac）** | **`Velo-MD-macOS-x86_64.dmg`**（推荐）<br>或 `Velo-MD-macOS-x86_64.zip` / `Velo-MD-macOS-universal.dmg` | 纯 Intel 原生包体积更小；打开 `.dmg` 将 `Velo-MD.app` 拖入 `Applications` |
| **macOS 12.3+（不确定芯片型号 / 跨机型通用）** | **`Velo-MD-macOS-universal.dmg`** / `.zip` | Universal2 单包同时内含 `arm64 + x86_64` 双架构，Intel 与 M 系列 Mac 均可原生运行 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+、Mint、Deepin/UOS（x86_64 电脑）** | **`velo-md_1.2.0_amd64.deb`** | 执行 `sudo apt install ./velo-md_1.2.0_amd64.deb`，自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+（ARM64 / 树莓派 4/5 等）** | **`velo-md_1.2.0_arm64.deb`** | 执行 `sudo apt install ./velo-md_1.2.0_arm64.deb`，原生 Wayland & X11 + Vulkan 硬件加速 |
| **Arch Linux / Manjaro / Fedora / openSUSE 等通用 Linux（x86_64）** | **`Velo-MD-Linux-x86_64.tar.gz`** | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system` |
| **Arch Linux ARM / Asahi Linux 等通用 Linux（ARM64 / aarch64）** | **`Velo-MD-Linux-aarch64.tar.gz`** | 解压后运行 `./install.sh` 即可安装桌面快捷方式与 `.md` 关联 |

---

## ✨ v1.2.0 核心重磅更新

- **多标签工作区、防抖自动保存、外部变更防覆盖与 `Ctrl+K` 命令面板 / `Ctrl+Shift+F` 跨文件全文搜索**；
- **出版级原生矢量 PDF 导出**（基于 Typst 0.13 + `typst-pdf`，零浏览器/外部 CLI 依赖，含目录书签与矢量公式/Mermaid）；
- **丰富技术文档语法与媒体升级**：GitHub Alerts、YAML Frontmatter 卡片、`<details><summary>` 折叠块、脚注与上下标、纯 Rust 原生 Mermaid（6 大图类）、原生 GPU 多帧 GIF/WebP 动图播放与可视化表格编辑器；
- **低阻力流式编辑与智能输入手感**：紧凑原地编辑区 + 实时公式预览带、智能 `Enter` / `Tab` / 自动配对与选区包裹 / 空对双删 / `Alt+↑/↓` 原子移块；
- **轻量中英双语 `i18n` 热切、macOS `.dmg` 与 Windows Inno Setup 安装包、二进制差分更新（`v1.1.2 → v1.2.0` 仅 `2.46 MiB`）**。

**完整提交记录**：https://github.com/yijinglab/velo-md/compare/v1.1.2...v1.2.0
""",
    "v1.1.2": """# Velo-MD v1.1.2

> **Rust + GPUI + Ropey + Typst 原生构建的高性能流式 Markdown 创作工作台**
> 50MB 超大文档毫秒秒开 · 120Hz 满帧虚拟滚动 · 全平台 GPU 硬件加速 · 印刷级 Typst 数学公式 · 多云图床一体化

---

## 📥 全平台下载选型指南（对应版本怎么选？）

请按您的**操作系统与芯片架构**直接选择对应安装包（均为零运行时依赖原生构建，开箱即用）：

| 操作系统与芯片架构 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / Windows 11（64 位 x64）** | `velo-md.exe` 或 `Velo-MD-Windows.zip` | 两者程序完全相同（DirectX 11 GPU 硬件加速单文件绿色版，免安装双击即用）；若浏览器拦截直下 `.exe` 可下载 `.zip` 解压运行 |
| **macOS 12.3+ Monterey 及以上（M1 / M2 / M3 / M4 芯片 Mac）** | **`Velo-MD-macOS-arm64.zip`**（推荐）<br>或 `Velo-MD-macOS-universal.zip` | 纯 Apple Silicon 原生包体积更小、Metal 硬件加速；解压后将 `Velo-MD.app` 拖入「应用程序」 |
| **macOS 12.3+ Monterey 及以上（Intel 芯片 Mac）** | **`Velo-MD-macOS-x86_64.zip`**（推荐）<br>或 `Velo-MD-macOS-universal.zip` | 纯 Intel 原生包体积更小；解压后将 `Velo-MD.app` 拖入「应用程序」 |
| **macOS 12.3+（不确定芯片型号 / 跨机型通用）** | **`Velo-MD-macOS-universal.zip`** | Universal2 单包同时内含 `arm64 + x86_64` 双架构，Intel 与 M 系列 Mac 均可直接原生运行 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+、Mint、Deepin/UOS（x86_64 电脑）** | **`velo-md_1.1.2_amd64.deb`** | 执行 `sudo apt install ./velo-md_1.1.2_amd64.deb`，自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+（ARM64 / 树莓派 4/5 等）** | **`velo-md_1.1.2_arm64.deb`** | 执行 `sudo apt install ./velo-md_1.1.2_arm64.deb`，原生 Wayland & X11 + Vulkan 硬件加速 |
| **Arch Linux / Manjaro / Fedora / openSUSE 等通用 Linux（x86_64）** | **`Velo-MD-Linux-x86_64.tar.gz`** | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system`；Arch 用户亦可用仓库 `packaging/arch/PKGBUILD` 执行 `makepkg -si` |
| **Arch Linux ARM / Asahi Linux 等通用 Linux（ARM64 / aarch64）** | **`Velo-MD-Linux-aarch64.tar.gz`** | 解压后运行 `./install.sh` 即可安装桌面快捷方式与 `.md` 关联 |

### 首次启动小贴士
- **Windows**：若出现 SmartScreen 未知发布者提示，点击「更多信息 → 仍要运行」即可。
- **macOS**：当前应用采用 ad-hoc 本地签名（未付费公证），拖入 `/Applications` 后首次打开如遇 Gatekeeper 提示「已损坏或无法验证开发者」，在终端执行一次即可正常使用：
  ```
  xattr -cr /Applications/Velo-MD.app
  ```
- **Linux**：支持 Wayland 与 X11 双后端（Vulkan 硬件加速）；在 Wayland/X11 下剪贴板图片粘贴建议安装 `wl-clipboard` 或 `xclip`。

---

## ✨ 本次版本核心更新内容

### 1. 细粒度单步原子撤销 / 重做（每次仅撤销一步）
- **告别整块一次性回滚**：重构激活编辑块与文档历史栈（`ActiveBlockHistory` + `Document::replace_block_with_steps`，容量提升至 `2,048` 步），自动按单词、标点、换行、删除、IME 上屏、粘贴与围栏自动闭合拆分为独立原子操作步。
- **块内与跨块无缝衔接**：无论在区块内连续编辑，还是切块/按 `Esc` 提交之后，通过 `Ctrl/Cmd+Z`、`Ctrl/Cmd+Y` / `Ctrl/Cmd+Shift+Z`、工具栏或编辑菜单均严格**每次只撤销或重做一步**，且回退至保存点时自动恢复「已保存」状态。

### 2. 代码块自动闭合、50+ 语言智能补全浮层与多语言语法高亮
- **自动闭合尾部标记**：输入 ```` ``` ```` + `Enter` 或 ```` ```代码类型 ```` + `Enter` 时自动补全尾部闭合 ```` ``` ````，并将光标精准停在首尾标记之间的中间空行等待输入。
- **实时语言前缀补全浮层**：输入 ```` ``` ```` 或 ```` ```b ```` 等前缀自动弹出顶层语言候选浮层，支持 `↑`/`↓` 选择、`Enter`/`Tab`/点击确认及 `Esc` 收起。
- **全新零依赖多语言语法高亮引擎**：内置 50+ 常见语言词典与 8 大词法族差异化深浅双主题高亮。

### 3. 公式块自动闭合与标准三行源码规范化
- **公式块一键自动闭合**：输入 `$$` + `Enter` 自动补全尾部闭合标记生成 `"$$\n\n$$"`，光标停在中间空行等待输入公式。
- **标准三行源码形态**：独立单行 `$$...$$` 统一规范化为 `"$$\n公式内容\n$$"`，完整支持含空行的多行对齐公式解析。

### 4. 修复左侧文件夹工作区展开挤压与无滚动条 BUG
- 修复展开多层目录后文件项被压缩且右侧无滚动条的问题，支持最高 `1,200` 项稳定行高展示与折叠回钳。

### 5. 彻底消除首次打开小 `.md` 文件长尾卡顿
- `<= 4 MiB` 中小文件采用单线程顺序直读快路径（零 `mmap` / 零线程创建），消除 Windows Defender 实时节扫描与对话框锁竞争导致的数百毫秒卡顿。

### 6. 内置防劫持安全更新中心与智能大陆镜像加速
- 随 Release 附带 `SHA256SUMS.txt` 与 `update-manifest.json`，支持 GitHub 官方与大陆加速镜像自动切换及六层防劫持校验。

**完整提交记录**：https://github.com/yijinglab/velo-md/compare/v1.1.1...v1.1.2
""",
    "v1.1.1": """# Velo-MD v1.1.1

> **Rust + GPUI + Ropey + Typst 原生构建的高性能流式 Markdown 创作工作台**
> 50MB 超大文档毫秒秒开 · 120Hz 满帧虚拟滚动 · 全平台 GPU 硬件加速 · 印刷级 Typst 数学公式 · 多云图床一体化

---

## 📥 全平台下载选型指南（对应版本怎么选？）

请按您的**操作系统与芯片架构**直接选择对应安装包（均为零运行时依赖原生构建，开箱即用）：

| 操作系统与芯片架构 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / Windows 11（64 位 x64）** | `velo-md.exe` 或 `Velo-MD-Windows.zip` | 两者程序完全相同（DirectX 11 GPU 硬件加速单文件绿色版，免安装双击即用）；若浏览器拦截直下 `.exe` 可下载 `.zip` 解压运行 |
| **macOS 12.3+ Monterey 及以上（M1 / M2 / M3 / M4 芯片 Mac）** | **`Velo-MD-macOS-arm64.zip`**（推荐）<br>或 `Velo-MD-macOS-universal.zip` | 纯 Apple Silicon 原生包体积更小、Metal 硬件加速；解压后将 `Velo-MD.app` 拖入「应用程序」 |
| **macOS 12.3+ Monterey 及以上（Intel 芯片 Mac）** | **`Velo-MD-macOS-x86_64.zip`**（推荐）<br>或 `Velo-MD-macOS-universal.zip` | 纯 Intel 原生包体积更小；解压后将 `Velo-MD.app` 拖入「应用程序」 |
| **macOS 12.3+（不确定芯片型号 / 跨机型通用）** | **`Velo-MD-macOS-universal.zip`** | Universal2 单包同时内含 `arm64 + x86_64` 双架构，Intel 与 M 系列 Mac 均可直接原生运行 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+、Mint、Deepin/UOS（x86_64 电脑）** | **`velo-md_1.1.1_amd64.deb`** | 执行 `sudo apt install ./velo-md_1.1.1_amd64.deb`，自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+（ARM64 / 树莓派 4/5 等）** | **`velo-md_1.1.1_arm64.deb`** | 执行 `sudo apt install ./velo-md_1.1.1_arm64.deb`，原生 Wayland & X11 + Vulkan 硬件加速 |
| **Arch Linux / Manjaro / Fedora / openSUSE 等通用 Linux（x86_64）** | **`Velo-MD-Linux-x86_64.tar.gz`** | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system`；Arch 用户亦可用仓库 `packaging/arch/PKGBUILD` 执行 `makepkg -si` |
| **Arch Linux ARM / Asahi Linux 等通用 Linux（ARM64 / aarch64）** | **`Velo-MD-Linux-aarch64.tar.gz`** | 解压后运行 `./install.sh` 即可安装桌面快捷方式与 `.md` 关联 |

### 首次启动小贴士
- **Windows**：若出现 SmartScreen 未知发布者提示，点击「更多信息 → 仍要运行」即可。
- **macOS**：当前应用采用 ad-hoc 本地签名（未付费公证），拖入 `/Applications` 后首次打开如遇 Gatekeeper 提示「已损坏或无法验证开发者」，在终端执行一次即可正常使用：
  ```
  xattr -cr /Applications/Velo-MD.app
  ```
- **Linux**：支持 Wayland 与 X11 双后端（Vulkan 硬件加速）；在 Wayland/X11 下剪贴板图片粘贴建议安装 `wl-clipboard` 或 `xclip`。

---

## ✨ 本次版本核心更新内容

### 1. 全模式鼠标拖拽划词与跨块选区
- **流式视图 / 分栏双窗格拖拽选区**：修复此前流式视图下直接拖动鼠标无法选中文字的问题，现可在实时预览与分栏左右窗格中按住鼠标左键自由拖拽完成**单块内字符级划词**与**跨块连选**（覆盖段落、标题、列表、引用、代码块、表格单元格与公式块），拖近画布上下边缘时平滑自动滚动。
- **纯源码模式跨块连选升级**：保留块内 `Textarea` 原生划词体验，鼠标拖出当前区块边界时无缝升级为多块连选。
- **悬浮操作条与全套快捷键**：选中后右上角弹出快捷条（`复制 (Ctrl+C)` / `复制 Markdown` / `删除` / `✕`），同时支持 `Ctrl/Cmd+C`、`Ctrl/Cmd+Shift+C`、`Ctrl/Cmd+X`、`Ctrl/Cmd+A`、`Shift+Click`、`Delete/Backspace` 与单次 `Ctrl+Z` 整段撤销。

### 2. 编辑卡片四角布局、上下双向插块与双击选词修复
- **区块上下均可插块**：新增**上方插块**能力（`+ 上方插块` 按钮、`Ctrl/Cmd+Shift+Enter`、「编辑 → 在上方插入新段落」），与下方插块（`+ 下方插块`、`Ctrl/Cmd+Enter`）协同覆盖全场景写作流。
- **清晰四角分区布局**：编辑卡片**左上角**整合 `+ 上方插块`、`删除`、`完成 (Esc)`；**左下角**放置 `+ 下方插块`；**右上角**实时展示当前块的 **Markdown 格式标签**（如 `H1 标题` / `表格` / `代码块` / `公式块` / `任务列表` / `正文段落`）与 **区块大小信息**（`#块号 · 字节数 · 字数 · 行数`）。
- **修复编辑态双击选词异常**：移除编辑区块时双击被 2x 公式灯箱强行抢占的逻辑，双击回归日常原生选词习惯；非编辑态仍保留显式 `🔍 2x 放大` 按钮与行内公式双击放大。

### 3. 非编辑态「复制表格」与双栏分栏线自由拖拽调宽
- **表格一键复制**：非编辑预览视图下，GFM 表格卡片新增顶部工具栏，左侧标注行列规格，**右上角显示「复制表格」**（含 `✓ 已复制` 反馈，完整保留原表格对齐与行内 Markdown 标记）。
- **双栏模式可调宽度**：左右分栏模式新增可拖拽中间分栏线（`col-resize` 光标、悬停高亮与拖拽实时 `XX% : YY%` 比例气泡，支持 `22% ~ 78%` 自由调节，**双击分栏线一键重置为 `50% : 50%`**，松手自动同步两栏折行与行高）。

### 4. 修复关闭软件 / 窗口无未保存提醒的 BUG
- **全入口关闭拦截**：接入操作系统窗口关闭回调（标题栏 `×`、`Alt+F4`、macOS 红点）并统一接管 `Ctrl/Cmd+Q` 与「文件 → 退出 Velo-MD」。
- **涵盖未提交草稿与置顶确认框**：实时检测已提交修改与当前激活编辑块尚未按 `Esc` 提交的草稿（同步联动窗口标题 `●` 与状态栏「未保存」标识），关闭前在最高层级弹出居中确认框（`保存并退出` / `不保存直接退出` / `取消 (Esc)`），未命名文稿在保存弹窗中点取消不会误退出丢稿。

### 5. 内置防劫持安全更新中心与智能大陆镜像加速（正式随 Release 启用）
- **启动静默检测与一键更新**：启动后后台异步检测新版本并展示顶部非阻塞提示条，可在「关于 Velo-MD」随时手动检测或开关自动检测；本版本起正式随 Release 附带 `SHA256SUMS.txt` 与 `update-manifest.json`。
- **GitHub + 中国大陆镜像自动切换**：预设 `GitHub 官方直连` 与中国大陆加速镜像（`EdgeOne 专线` / `GHFast 独立源` / `GH-Proxy 主干`），检测 GitHub 超过 `2.5s` 或下载慢于 `128 KB/s` 自动切换加速镜像。
- **六层防劫持校验**：HTTPS 主机白名单、本地规范化 URL 重构、官方源或双独立镜像源 SHA-256 交叉一致、二进制魔数头与流式 FIPS 180-4 SHA-256 校验，校验失败立即销毁临时包并告警；Windows 便携版支持二次复验后原子自替换重启。

---

## 🛡 安装包完整性与防劫持校验

- GitHub Releases 页面每个文件右侧均附带官方服务端计算的 `sha256:` 摘要，且本次发布同步附带 `SHA256SUMS.txt` 与 `update-manifest.json` 供内置安全更新器自动核验，下载后可自行核对文件哈希确保未被篡改：
  - **Windows (PowerShell)**：`Get-FileHash .\\velo-md.exe -Algorithm SHA256`
  - **macOS**：`shasum -a 256 Velo-MD-macOS-*.zip`
  - **Linux**：`sha256sum velo-md_*`

---

## 📊 四平台 50MB 压测基准实测（GitHub Actions 原生门禁）

| 平台 | 50MB 加载 + 首屏（门禁 `< 120 ms`） | 驻留内存（门禁 `< 150 MiB`） | 公式冷/热渲染 | 门禁结果 |
|---|---|---|---|---|
| **Windows x64** | `55–68 ms` | `76.1 MiB` | `0.9–3.3 ms / 0.002 ms` | ✅ PASS |
| **macOS 12.3+ Universal2** | `55–69 ms` | `87.1 MiB` | `0.9–1.1 ms / 0.002 ms` | ✅ PASS |
| **Linux x86_64** | `48–67 ms` | `76.5 MiB` | `0.5–0.6 ms / 0.002 ms` | ✅ PASS |
| **Linux ARM64** | `54–58 ms` | `75.1 MiB` | `0.5–0.6 ms / 0.002 ms` | ✅ PASS |

**完整提交记录**：https://github.com/yijinglab/velo-md/compare/v1.1.0...v1.1.1
""",
    "v1.1.0": """# Velo-MD v1.1.0

> **Rust + GPUI + Ropey + Typst 原生构建的高性能流式 Markdown 创作工作台**
> 50MB 超大文档毫秒秒开 · 120Hz 满帧虚拟滚动 · 全平台 GPU 硬件加速 · 印刷级 Typst 数学公式 · 多云图床一体化

---

## 📥 全平台下载选型指南（对应版本怎么选？）

请按您的**操作系统与芯片架构**直接选择对应安装包（均为零运行时依赖原生构建，开箱即用）：

| 操作系统与芯片架构 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / Windows 11（64 位 x64）** | `velo-md.exe` 或 `Velo-MD-Windows.zip` | 两者程序完全相同（DirectX 11 GPU 硬件加速单文件绿色版，免安装双击即用）；若浏览器拦截直下 `.exe` 可下载 `.zip` 解压运行 |
| **macOS 12.3+ Monterey 及以上（M1 / M2 / M3 / M4 芯片 Mac）** | **`Velo-MD-macOS-arm64.zip`**（推荐）<br>或 `Velo-MD-macOS-universal.zip` | 纯 Apple Silicon 原生包体积更小、Metal 硬件加速；解压后将 `Velo-MD.app` 拖入「应用程序」 |
| **macOS 12.3+ Monterey 及以上（Intel 芯片 Mac）** | **`Velo-MD-macOS-x86_64.zip`**（推荐）<br>或 `Velo-MD-macOS-universal.zip` | 纯 Intel 原生包体积更小；解压后将 `Velo-MD.app` 拖入「应用程序」 |
| **macOS 12.3+（不确定芯片型号 / 跨机型通用）** | **`Velo-MD-macOS-universal.zip`** | Universal2 单包同时内含 `arm64 + x86_64` 双架构，Intel 与 M 系列 Mac 均可直接原生运行 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+、Mint、Deepin/UOS（x86_64 电脑）** | **`velo-md_1.1.0_amd64.deb`** | 执行 `sudo apt install ./velo-md_1.1.0_amd64.deb`，自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+（ARM64 / 树莓派 4/5 等）** | **`velo-md_1.1.0_arm64.deb`** | 执行 `sudo apt install ./velo-md_1.1.0_arm64.deb`，原生 Wayland & X11 + Vulkan 硬件加速 |
| **Arch Linux / Manjaro / Fedora / openSUSE 等通用 Linux（x86_64）** | **`Velo-MD-Linux-x86_64.tar.gz`** | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system`；Arch 用户亦可用仓库 `packaging/arch/PKGBUILD` 执行 `makepkg -si` |
| **Arch Linux ARM / Asahi Linux 等通用 Linux（ARM64 / aarch64）** | **`Velo-MD-Linux-aarch64.tar.gz`** | 解压后运行 `./install.sh` 即可安装桌面快捷方式与 `.md` 关联 |

> 💡 如需体验**全模式鼠标拖拽划词与跨块选区、区块上下插块与四角布局、一键复制表格、双栏分栏线拖拽调宽、关闭未保存提醒及内置安全更新器**，推荐直接升级至 [最新 Release 版本](https://github.com/yijinglab/velo-md/releases/latest)。

---

## ✨ v1.1.0 核心更新内容

### 1. 全平台原生支持与 GPU 硬件加速基线升级
- **macOS 12.3+ (Monterey 及以上) 全系列兼容**：正式提供 Apple Silicon（M1–M4）与 Intel 原生双架构 Universal2 打包及独立单架构精简包，内置 `LSMinimumSystemVersion = 12.3`、自动显卡切换与 `.md` 文档关联。
- **Ubuntu / Debian / Arch Linux（`x86_64` & `ARM64`）原生发行**：基于 `glibc 2.35` 基线原生构建 Wayland + X11 + Vulkan 桌面端，提供标准 `.deb` 安装包、跨发行版便携 `.tar.gz` 及 Arch `PKGBUILD`。
- **Windows 10 (1903+) / 11**：DirectX 11 硬件加速渲染，内嵌多尺寸高清应用图标与版本元数据。

### 2. 纯源码无框直编与全模式跨块方向键游走
- **源码模式原样直编**：切换至源码视图后直接按纯文本原样显示并原地无框编辑，无需弹出块级编辑框，0px 跳动、点击即落光标。
- **全模式跨块方向键导航**：支持在实时预览、分栏、纯源码三种视图下使用 `↑` / `↓` / `←` / `→` 跨块无缝游走，精准识别软折行视觉首末行并记忆水平列宽。

### 3. 侧栏大纲交互、双栏偏好设置与多云图床
- **左侧大纲与目录树滚动条可拖拽**：修复侧栏与大纲滚动条无法拖拽的问题，升级为窗口捕获期 125Hz 节流拖拽与悬停高亮。
- **大纲自动折行与精准解析**：修复左侧大纲长标题拥挤与偶发未加载问题，支持多行折行、实时融合编辑态草稿标题并过滤代码块 `#` 注释。
- **双栏「偏好设置」工作台与纯 Rust 多云图床**：支持自定义字体/字号/字重/行高/段距、自定义临时目录，以及 GitHub、腾讯云 COS、阿里云 OSS/COS（含可选网址后缀）与自定义 Web 图床。

**完整提交记录**：https://github.com/yijinglab/velo-md/compare/v1.0.1...v1.1.0
""",
    "v1.0.1": """# Velo-MD v1.0.1

> **Rust + GPUI + Ropey + Typst 原生构建的高性能流式 Markdown 编辑器**

---

## 📥 下载选型指南

| 操作系统 | 推荐下载的文件 | 说明与安装方式 |
|---|---|---|
| **Windows 10 (1903+) / 11（64 位 x64）** | `velo-md.exe` 或 `Velo-MD-Windows.zip` | 单文件绿色可执行程序（DirectX 11 硬件加速），免安装双击即用；浏览器拦截直下 `.exe` 时可选 `.zip` |
| **macOS（Apple Silicon / M 系列）** | `Velo-MD-macOS.zip` | 解压后将 `Velo-MD.app` 拖入「应用程序」；首次打开如遇 Gatekeeper 提示请执行 `xattr -cr /Applications/Velo-MD.app` |

> 💡 如需 **macOS Intel + M 系列通用包（macOS 12.3+）**、**Ubuntu / Debian / Arch Linux（x86_64 & ARM64）** 安装包及最新交互升级，请前往 [最新 Release 版本](https://github.com/yijinglab/velo-md/releases/latest)。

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

> 💡 如需 **macOS Intel + M 系列通用包（macOS 12.3+）**、**Ubuntu / Debian / Arch Linux（x86_64 & ARM64）** 安装包及最新交互升级，请前往 [最新 Release 版本](https://github.com/yijinglab/velo-md/releases/latest)。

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
        tpl = tpl.replace("<!-- MANIFEST_NOTE -->", "")
    else:
        tpl = tpl.replace("<!-- UPDATER_SECTION_START -->\n", "")
        tpl = tpl.replace("<!-- UPDATER_SECTION_END -->\n", "")
        tpl = tpl.replace(
            "<!-- MANIFEST_NOTE -->",
            "，且本次发布同步附带 `SHA256SUMS.txt` 与 `update-manifest.json` 供内置安全更新器自动核验",
        )

    if prev_tag is None:
        # Infer previous release tag automatically from git tags when invoked without --prev-tag
        try:
            proc = subprocess.run(
                ["git", "tag", "--list", "v*", "--sort=-version:refname"],
                cwd=str(REPO_ROOT),
                check=False,
                capture_output=True,
                text=True,
            )
            tags = [t.strip() for t in proc.stdout.splitlines() if t.strip()]
            if tag in tags:
                i = tags.index(tag)
                if i + 1 < len(tags):
                    prev_tag = tags[i + 1]
            elif tags:
                prev_tag = tags[0]
        except Exception:
            prev_tag = None

    if prev_tag:
        compare_url = f"https://github.com/{repo}/compare/{prev_tag}...{tag}"
    elif tag == "v1.2.2":
        compare_url = f"https://github.com/{repo}/compare/v1.2.1...v1.2.2"
    elif tag == "v1.2.1":
        compare_url = f"https://github.com/{repo}/compare/v1.2.0...v1.2.1"
    elif tag == "v1.2.0":
        compare_url = f"https://github.com/{repo}/compare/v1.1.2...v1.2.0"
    elif tag == "v1.1.2":
        compare_url = f"https://github.com/{repo}/compare/v1.1.1...v1.1.2"
    elif tag == "v1.1.1":
        compare_url = f"https://github.com/{repo}/compare/v1.1.0...v1.1.1"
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

        if tag in HISTORICAL_NOTES or tag.startswith(("v1.1", "v1.2")) or has_updater:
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
