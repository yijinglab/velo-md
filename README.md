<p align="center">
  <img src="assets/logo.png" width="112" alt="Velo-MD Logo" />
</p>
<h1 align="center">Velo-MD</h1>

<p align="center">
  <strong>Rust 构建的高性能流式 Markdown 创作工作台</strong>
</p>

<p align="center">
  <strong>简体中文</strong> · <a href="README.en.md">English</a>
</p>

<p align="center">
  <a href="https://github.com/yijinglab/velo-md/releases"><img src="https://img.shields.io/github/v/release/yijinglab/velo-md?style=flat-square&color=6366F1&label=Release" alt="Release" /></a>
  <a href="https://github.com/yijinglab/velo-md/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/yijinglab/velo-md/ci.yml?branch=main&style=flat-square&label=CI%20%26%2050MB%20Gate" alt="CI Status" /></a>
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2B%20%7C%20macOS%2012.3%2B%20%7C%20Linux%20x64%2FARM64-10B981?style=flat-square" alt="Platform" />
  <img src="https://img.shields.io/badge/Engine-Rust%20%2B%20GPUI%20%2B%20Ropey%20%2B%20Typst%200.13-4F46E5?style=flat-square" alt="Engine" />
  <img src="https://img.shields.io/badge/License-Apache--2.0-64748B?style=flat-square" alt="License" />
</p>

---

**Velo-MD** 是一款由 **Rust + GPUI + Ropey + Typst 0.13** 原生驱动的高性能桌面 Markdown 编辑器（零 Electron / 零 Chromium / 零 Node.js），追求「**50MB 超大文档毫秒秒开、120Hz 满帧虚拟滚动、低阻力块级流式写作、出版级原生矢量 PDF 与 Typst 数学公式、纯 Rust 原生 Mermaid 图表、多标签工作区与 Ed25519 签名差分更新**」。

<p align="center">
  <img src="assets/demos/hero-flow.svg" width="900" alt="Velo-MD 50MB 秒开、实时公式预览与原生 Mermaid 演示" />
</p>

---

## 下载与安装

前往 [GitHub Releases](https://github.com/yijinglab/velo-md/releases) 下载对应平台的原生安装包或绿色便携版（零运行时依赖，开箱即用）：

| 平台与系统基线 | 发布包 | 安装与说明 |
|---|---|---|
| **Windows 10 (1903+) / 11 (x64)** | **`Velo-MD-Setup-x64.exe`**（标准安装包）<br>或 `velo-md.exe` / `Velo-MD-Windows.zip`（单文件绿色版） | DirectX 11 GPU 硬件加速；安装版自动创建开始菜单/桌面快捷方式并关联 `.md` 文档，绿色版免安装双击即用 |
| **macOS 12.3+ Monterey 及以上（Intel & M 系列）** | **`Velo-MD-macOS-universal.dmg`**（另提供 `arm64.dmg` / `x86_64.dmg` 与 `.zip`） | 原生 Universal2（`x86_64 + arm64`）Metal 硬件加速；打开 `.dmg` 将 `Velo-MD.app` 拖入 `Applications`；首次打开如遇 Gatekeeper 提示可执行 `xattr -cr /Applications/Velo-MD.app` |
| **Ubuntu 22.04+ / 24.04+ & Debian 12+（`x86_64` / `ARM64`）** | **`velo-md_<ver>_amd64.deb`** / **`velo-md_<ver>_arm64.deb`** | 原生 Wayland & X11 + Vulkan 硬件加速；执行 `sudo apt install ./velo-md_*_amd64.deb` 自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Arch Linux & 通用 Linux（`x86_64` / `aarch64`）** | **`Velo-MD-Linux-x86_64.tar.gz`** / **`aarch64.tar.gz`** + [`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD) | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system`；也可用 `packaging/arch/PKGBUILD` 执行 `makepkg -si` 构建原生 `pacman` 包 |

---

## 多标签工作区、命令面板与外部变更防冲突

<p align="center">
  <img src="assets/demos/workspace-palette.svg" width="900" alt="Velo-MD 多标签页、Ctrl+K 命令面板与跨文件全文搜索演示" />
</p>

---

## 出版级矢量 PDF、多云图床与 Ed25519 签名差分更新

<p align="center">
  <img src="assets/demos/pdf-cloud-update.svg" width="900" alt="Velo-MD 原生 Typst 矢量 PDF、多云图床与 Ed25519 差分更新演示" />
</p>

---

## 核心能力矩阵

| 模块 | 状态 | 核心能力说明 |
|---|---|---|
| **50MB 极速引擎 + 小文件亚毫秒直读** | ✅ | `<= 4 MiB` 中小文档单线程顺序直读零 `mmap` 抖动实现亚毫秒秒开；`> 4 MiB` 超大文档启用 `memmap2` + 单趟 SIMD 分块 + 并行 Rope 构建，50MB / 50.6 万块文档四平台实测 **47–88 ms** 完成加载与首屏渲染，驻留内存 `< 90 MiB`，全平台原生 GPU 硬件加速（Win DX11 / macOS Metal / Linux Vulkan） |
| **多标签工作区、自动保存与外部变更监听** | ✅ | 零拷贝切换多文档标签栏（`Ctrl+T` / `Ctrl+Tab` / `Ctrl+W`）；可配置防抖自动保存（`500–30000 ms`）；后台非阻塞 `mtime`/体积文件监听，外部修改自动弹出冲突横幅并暂停自动保存防止误覆盖；`.tmp -> sync_all -> rename` 原子落盘与关闭未保存保护 |
| **统一命令面板与跨文件全文搜索** | ✅ | `Ctrl/Cmd + K` 一键模糊搜索所有内置命令、当前文档大纲标题、工作区与最近文件（支持中英双语检索）；`Ctrl/Cmd + Shift + F` 多线程跨文件极速全文搜索并精准跳转至命中行块 |
| **低阻力流式写作与智能输入手感** | ✅ | 实时预览 / 可调宽分栏 / 无框纯源码 / 专注模式；紧凑低跳动原地编辑区内置 **实时 Typst 公式预览带**；智能 `Enter`（管道表头自动展开分割线与首行、任务/无序/有序列表与引用自动续写及空项退出）、`Tab`/`Shift+Tab` 列表缩进/反缩进、括号/引号/公式智能配对与选区包裹（`()[]{}"\`$*~`）、空对 `Backspace` 一键双删、`Alt+↑/↓` 原子整块上下移位 |
| **丰富技术文档语法与原生 Mermaid / 动图 / 表格** | ✅ | 完整支持 **GitHub Alerts**（`NOTE`/`TIP`/`IMPORTANT`/`WARNING`/`CAUTION`）、**YAML Frontmatter** 元数据卡片、可交互 **`<details><summary>`** 折叠块、**脚注**（`[^id]` 与定义）、**上下标**（`<sup>`/`<sub>`/`^sup^`/`~sub~`）；**纯 Rust 原生 Mermaid 矢量图引擎**（支持 `flowchart`/`sequenceDiagram`/`stateDiagram`/`pie`/`classDiagram`/`gantt`）；**原生 GPU GIF / 动态 WebP 动图播放**；**可视化表格编辑器**（增删行列/行排序/列对齐/逐格编辑） |
| **出版级原生矢量 PDF 导出** | ✅ | 内置 `typst-pdf 0.13` 管线，直接将 Markdown + MiTeX 0.2 公式 + 原生矢量 Mermaid + 本地/Data-URI 图片编译为含层次化目录书签（`/Outlines`）的无限缩放矢量 PDF，单条残缺公式自动降级绝不中断整篇导出，零浏览器/外部 CLI 依赖 |
| **代码块智能补全与多语言语法高亮** | ✅ | 输入 ```` ``` ```` / ```` ```lang ```` + `Enter` 自动闭合尾部并居中落光标；输入前缀自动弹出 50+ 语言补全浮层；纯 Rust 零依赖 8 大语言族深浅双主题高亮与 2,048 步细粒度单步原子撤销重做 |
| **中英双语 i18n 实时热切** | ✅ | 零外部依赖轻量双语系统（`zh-CN` / `en-US`），支持顶栏 `中文/EN` 按钮、状态栏、偏好设置工作台与命令面板四处一键即时热切换，无需重启，自动持久化至 `settings.json` |
| **多云图床直传（纯 Rust，零 OpenSSL）** | ✅ | 原生支持 **仅本地保存**、**GitHub 图床**、**腾讯云 COS**（XML V5 签名 + 可选网址后缀）、**阿里云 OSS / COS**（V1 HMAC + 可选网址后缀）、**自定义 Web 图床**（兼容 PicGo / LskyPro / Chevereto）；密钥掩码保护 + `1×1 PNG` 一键连通性测试 + 失败自动回退本地 |
| **Ed25519 非对称签名与二进制差分更新** | ✅ | 纯 Rust `ed25519-dalek`（`verify_strict`，兼容 Minisign `.minisig` / `RW...` 公钥）严格验签；纯 Rust `qbsdiff` 构建 `VDELTA01` 自校验双 SHA-256 二进制差分补丁（仅下载数 MB 差异，任意异常自动无缝回退全量包）；智能 GitHub / 中国大陆镜像自动切换与六层防劫持核验 |

---

## 三条不可突破的架构铁律

1. **零系统字体扫描**：公式引擎、Mermaid 图表与原生 PDF 导出统一复用全局 `OnceLock<SharedTypstResources>` 单例加载 `typst-assets` 内置字体，每次后台编译后调用 `comemo::evict(32)` 严控内存水位。
2. **BGRA，不是 RGBA**：GPUI 原生纹理格式为 BGRA，`typst_render::render` 传入 `(window.scale_factor() * 2.0)` 超采样后原地执行 `px.swap(0, 2)` 转换；单测与 `--headless-bench` 强制校验 `\textcolor{red}{E=mc^2}` 满足 `B==0 && G==0 && R==255`。
3. **单块 ≤ 4096 字节硬上限**：SIMD 分块扫描器除识别段落空行外，任何超过 `4096B` 的单块必须在窗口内最近 `\n` 或合法 UTF-8 字符边界 `(byte & 0xC0) != 0x80` 强制切块，并以 `⚡ HARD CHUNK CAP` 卡片安全渲染，彻底杜绝超长 Base64 拖垮 UI。

---

## 快捷键与交互指南

| 快捷键 / 操作 | 功能说明 |
|---|---|
| `Ctrl/Cmd + K` | 打开统一命令面板（模糊检索命令 / 当前大纲 / 工作区与最近文件） |
| `Ctrl/Cmd + Shift + F` | 工作区跨文件多线程全文搜索 |
| `Ctrl/Cmd + T` / `Ctrl + Tab` / `Ctrl + W` | 新建标签页 / 切换标签页 / 关闭当前标签页 |
| 单击段落 / `Esc` | 低阻力原地流式编辑（含实时 Typst 公式预览带） / 局部写回 Rope |
| 活跃块内 `Enter` | 智能展开管道表头、续写列表/任务/引用、空项自动退出 |
| `Tab` / `Shift + Tab` | 列表与任务项智能缩进/反缩进（或确认代码块语言补全） |
| `Alt + ↑` / `Alt + ↓` | 原子上下移动当前段落块（纳入 2,048 步撤销栈） |
| `Ctrl/Cmd + Enter` / `Ctrl/Cmd + Shift + Enter` | 在下方 / 上方新建并聚焦段落块 |
| `Ctrl/Cmd + V` | 粘贴剪贴板截图/图片自动落盘（或上传多云图床）并即时渲染 |
| 双击公式 / 图片 / 点击表格「编辑表格」 | 打开 2x Retina 公式灯箱 / 2400px 高清图片灯箱 / 可视化表格编辑器 |
| `Ctrl/Cmd + ,` / `Ctrl/Cmd + Shift + L` | 打开双栏「偏好设置」工作台 / 切换暗黑极客与暖白纸感主题 |
| `Ctrl/Cmd + /` / `Ctrl/Cmd + Shift + D` | 切换视图模式（实时预览 / 左右分栏 / 纯源码） |
| `Ctrl/Cmd + F` / `Ctrl/Cmd + H` | 当前文档内全文搜索 / 查找与批量替换 |
| `Ctrl/Cmd + S` / `Ctrl/Cmd + P` | 原子保存 / 浏览器打印预览（另可在文件菜单一键导出原生矢量 PDF） |
| `Ctrl/Cmd + Z` / `Ctrl/Cmd + Shift + Z` (`Y`) | 细粒度单步原子撤销 / 重做（块内与跨块统一每次一步） |
| `Ctrl/Cmd + \` / `Ctrl/Cmd + Shift + E` / `F1` | 折叠侧栏 / 专注模式 (Zen Mode) / 快捷键指南 |

---

## 项目模块结构

```text
build.rs                   编译期图标管线：预烘焙 256×256 BGRA 品牌图标 + Windows 多尺寸 .ico 与版本元数据
src/main.rs                应用入口：GUI + --gen-stress / --headless-bench / --make-delta / --sign-file 无头 CLI
src/document.rs            mmap + Ropey + 单趟 SIMD 分块（4096B 硬上限）+ 局部写回/原子块移位 + 实时大纲
src/markdown.rs            视口级富文本解析（Alerts / Frontmatter / Details / Footnotes / 上下标 / Mermaid）
src/mermaid.rs             纯 Rust 原生 Mermaid 解析与 Typst 0.13 矢量图渲染（6 大常用图类）
src/pdf_export.rs          出版级原生矢量 PDF 导出管线（Markdown + MiTeX + Mermaid -> Typst 0.13 -> typst-pdf）
src/typst_engine.rs        MiTeX 0.2 + Typst 0.13 内存公式/矢量图管线 + BGRA 2x 超采样 + OnceLock 字体册
src/image_engine.rs        Lookahead-3 渐进式图片引擎 + 128 MiB LRU + 原生 GPU GIF/WebP 多帧动图解码
src/workspace_search.rs    工作区多线程跨文件全文搜索、模糊评分器与磁盘 mtime/size 冲突指纹
src/delta.rs               纯 Rust VDELTA01 (qbsdiff) 二进制差分引擎 + Ed25519 / Minisign verify_strict 验签
src/updater.rs             防劫持安全更新引擎（Ed25519 签名校验 / 差分重建与全量回退 / 双源共识 / 大陆镜像）
src/i18n.rs                轻量零依赖中英双语（zh-CN / en-US）国际化模块
src/syntax.rs              纯 Rust 零依赖 50+ 语言补全词典与 8 大词法族深浅双主题语法高亮
src/uploader.rs            纯 Rust 多云图床引擎（GitHub / 腾讯云 COS V5 / 阿里云 OSS V1 / 自定义 Web API）
src/settings.rs            零依赖 RFC 8259 JSON 配置编解码（语言/主题/字体/自动保存/临时目录/多云图床）
src/editor_view/           16 个高内聚 UI 子模块（tabs / palette / smart_edit / table_editor / canvas / chrome 等）
packaging/                 Windows Inno Setup (.iss)、macOS DMG、Linux .deb / Arch PKGBUILD 与发布脚本
```

---

## 命令行与发布签名工具

```bash
# 启动桌面 GUI
velo-md [path/to/doc.md]

# 生成并运行 50MB 极限压测门禁（加载 + 首屏 + 内存 + Typst 冷/热 + BGRA 红通道）
velo-md --gen-stress 50MB_stress.md
velo-md --headless-bench 50MB_stress.md

# 生成与应用自校验 VDELTA01 二进制差分更新补丁
velo-md --make-delta old-velo-md.exe new-velo-md.exe patch.vdelta
velo-md --apply-delta old-velo-md.exe patch.vdelta rebuilt.exe

# 使用 Ed25519 / Minisign 为发布清单签名与严格验签
VELO_UPDATE_SIGNING_KEY="<64位Hex种子>" velo-md --sign-file update-manifest.json update-manifest.json.minisig
velo-md --verify-file update-manifest.json update-manifest.json.minisig "<RW...公钥>"
```

> **CI 自动签发配置**：在仓库 Settings 中配置 Secret `VELO_UPDATE_SIGNING_KEY`（32 字节 Ed25519 私钥种子）与 Variable `VELO_RELEASE_PUBKEY`（对应 `RW...` Minisign 或 64 位 Hex 公钥），打 `v*` Tag 发布时 GitHub Actions 将自动把公钥编译固定进二进制、基于上一版生成 `.vdelta` 差分补丁，并签发 `update-manifest.json.minisig` 与 `SHA256SUMS.txt.minisig`。

---

## 实测基准数据（GitHub Actions 四平台原生门禁）

```text
压测载荷        52,261,771 B（49.84 MiB）· 506,281 块 · 硬切 1,280 块
Windows x64     加载+首屏 55–78 ms · 驻留内存 76.1 MiB · 公式冷/热 3.35 / 0.004 ms -> PASS
macOS 12.3+     加载+首屏 55–86 ms · 驻留内存 87.4 MiB · 公式冷/热 0.91 / 0.002 ms -> PASS
Linux x86_64    加载+首屏 48–88 ms · 驻留内存 76.7 MiB · 公式冷/热 0.51 / 0.001 ms -> PASS
Linux ARM64     加载+首屏 47–58 ms · 驻留内存 75.5 MiB · 公式冷/热 0.57 / 0.002 ms -> PASS
单次块级写回    中位数 < 1 ms（1,000 次随机中英文/Emoji 改写）
BGRA 红通道     \textcolor{red}{E=mc^2} 校验 B==0 && G==0 && R==255 -> PASS
```

---

## 开源协议

本项目基于 [Apache-2.0](LICENSE) 协议开源。
