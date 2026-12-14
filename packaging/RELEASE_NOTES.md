# Velo-MD {{TAG}}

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
| **Ubuntu 22.04+ / 24.04+、Debian 12+、Mint、Deepin/UOS（x86_64 电脑）** | **`velo-md_{{VERSION}}_amd64.deb`** | 执行 `sudo apt install ./velo-md_{{VERSION}}_amd64.deb`，自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+（ARM64 / 树莓派 4/5 等）** | **`velo-md_{{VERSION}}_arm64.deb`** | 执行 `sudo apt install ./velo-md_{{VERSION}}_arm64.deb`，原生 Wayland & X11 + Vulkan 硬件加速 |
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

## ✨ {{TAG}} 核心重磅更新

### 1. 多标签工作区、防抖自动保存、外部变更防覆盖与 `Ctrl+K` 命令面板
- **零拷贝多标签页工作区**：支持多文档标签页切换（`Ctrl/Cmd+T` 新建、`Ctrl+Tab` 循环切换、`Ctrl/Cmd+W` 安全关闭），各标签独立保留文档、滚动位置与未保存状态。
- **防抖自动保存与外部变更监听**：可在「偏好设置」开关并调节防抖延迟（`500–30000 ms`）；后台非阻塞监听磁盘 `mtime`/大小变化，外部编辑器改动文件时自动暂停自动保存并弹出顶部冲突提醒条（一键「重新加载磁盘版本」或「保留当前并覆盖保存」）。
- **统一命令面板 & 跨文件全文搜索**：`Ctrl/Cmd+K` 模糊检索所有内置命令、当前大纲标题、工作区与最近文件（中英文均可检索）；`Ctrl/Cmd+Shift+F` 多线程扫描工作区全文并精准跳行定位。

### 2. 出版级原生矢量 PDF 导出（Typst 0.13 + `typst-pdf`）
- **零浏览器 / 零外部 CLI 直出矢量 PDF**：在「文件 → 导出为矢量 PDF (.pdf)...」或命令面板中一键导出，直接复用全局 `OnceLock` Typst 0.13 + MiTeX 0.2 引擎，输出含层次化 PDF 目录书签（`/Outlines`）、无限缩放矢量数学公式与矢量 Mermaid 图表，自动内嵌本地与 Data-URI PNG/JPG/GIF 图片；单条残缺公式自动降级为代码样式，绝不中断整篇文档导出。

### 3. 丰富技术文档语法、纯 Rust 原生 Mermaid、动图播放与可视化表格编辑器
- **补全技术文档语法短板**：完整支持 **GitHub Alerts**（`NOTE` / `TIP` / `IMPORTANT` / `WARNING` / `CAUTION`）、**YAML Frontmatter** 元数据视觉卡片、可交互展开/折叠的 **`<details><summary>`** 披露块、**脚注**（`[^id]` 与定义）以及 **上下标**（`<sup>`/`<sub>`、`^sup^`/`~sub~`）。
- **纯 Rust 原生 Mermaid 图表引擎**：零 JS/WebView 依赖，原生解析并编译渲染 `flowchart`/`graph`、`sequenceDiagram`、`stateDiagram(-v2)`、`pie`、`classDiagram`、`gantt` 六大常用图表。
- **原生 GPU 动图与可视化表格编辑器**：支持多帧 **GIF / 动态 WebP** 流畅播放；预览态表格右上角新增「编辑表格」按钮，支持可视化逐格编辑、增删行列、行上下移动与列对齐切换。

### 4. 低阻力流式编辑与智能输入手感升级
- **紧凑原地编辑区 + 实时公式预览带**：大幅收紧激活态编辑框跳动，编辑含 `$...$` / `$$...$$` 段落时实时展示 Typst 2x 公式预览条与语法提示。
- **智能续写与快捷排布**：管道表头行按 `Enter` 自动展开分割线与首数据行；任务/无序/有序列表与引用自动续写及空项自动退出；`Tab`/`Shift+Tab` 列表缩进/反缩进；括号/引号/公式/行内标记智能配对与选区包裹（`()[]{}"\`$*~`）及空对 `Backspace` 一键双删；`Alt+↑/↓` 原子整块上下移位（纳入 2,048 步撤销栈）。

### 5. 轻量中英双语 `i18n`、原生安装包与双语社区文档
- **零依赖中英双语实时热切**：支持在顶栏 `中文/EN`、底部状态栏、偏好设置工作台与命令面板一键切换简体中文 / English，立即生效并持久化至 `settings.json`。
- **原生桌面安装包**：正式新增 **macOS `.dmg` 磁盘镜像**（内置 `/Applications` 拖拽安装软链）与 **Windows Inno Setup 安装程序 `Velo-MD-Setup-x64.exe`**。
- **社区国际化**：新增完整英文文档 `README.en.md` 与 3 张自包含交互演示动画 SVG。

<!-- UPDATER_SECTION_START -->
### 6. 正式启用 Ed25519 / Minisign 非对称签名与纯 Rust 二进制差分更新
- **官方公钥静态固化 + `.minisig` 自动签发**：本版本起四平台二进制均已内置官方 Ed25519 / Minisign 发布公钥（`RWQXxGTmw2au0sEy6/Rx/YfrrO9iEaPfg1s8f0gMSVfyVJFbDdzDBb0K`，Key ID `17c464e6c366aed2`），发布同步附带经 CI 严格自验签的 `update-manifest.json.minisig` 与 `SHA256SUMS.txt.minisig`，更新器调用 `VerifyingKey::verify_strict` 杜绝任何镜像或传输层篡改。
- **`VDELTA01` 二进制差分补丁**：基于纯 Rust `qbsdiff` 自动生成相对上一版本的 `.vdelta` 增量补丁（含源/目标双 SHA-256 严格核验与 200 MiB 硬上限），客户端更新时优先下载极小差分包本地重建，任意异常无缝回退完整包下载。
<!-- UPDATER_SECTION_END -->

---

## 🛡 安装包完整性、Ed25519 签名与防劫持校验

- 本次发布同步附带 `SHA256SUMS.txt`、`update-manifest.json` 及其 Ed25519 / Minisign 签名文件（`SHA256SUMS.txt.minisig`、`update-manifest.json.minisig`），官方发布公钥为：
  ```text
  RWQXxGTmw2au0sEy6/Rx/YfrrO9iEaPfg1s8f0gMSVfyVJFbDdzDBb0K
  ```
- 离线验签示例：
  ```bash
  velo-md --verify-file update-manifest.json update-manifest.json.minisig RWQXxGTmw2au0sEy6/Rx/YfrrO9iEaPfg1s8f0gMSVfyVJFbDdzDBb0K
  ```
- 哈希校验（同步见 GitHub Releases 文件右侧官方 `sha256:` 摘要<!-- MANIFEST_NOTE -->）：
  - **Windows (PowerShell)**：`Get-FileHash .\Velo-MD-Setup-x64.exe -Algorithm SHA256`
  - **macOS**：`shasum -a 256 Velo-MD-macOS-*.dmg`
  - **Linux**：`sha256sum velo-md_*`

---

## 📊 四平台 50MB 压测基准实测（GitHub Actions 原生门禁）

| 平台 | 50MB 加载 + 首屏（门禁 `< 120 ms`） | 驻留内存（门禁 `< 150 MiB`） | 公式冷/热渲染 | 门禁结果 |
|---|---|---|---|---|
| **Windows x64** | `55–78 ms` | `76.1 MiB` | `0.9–3.3 ms / 0.004 ms` | ✅ PASS |
| **macOS 12.3+ Universal2** | `55–86 ms` | `87.4 MiB` | `0.9–1.1 ms / 0.002 ms` | ✅ PASS |
| **Linux x86_64** | `48–88 ms` | `76.7 MiB` | `0.5–0.6 ms / 0.001 ms` | ✅ PASS |
| **Linux ARM64** | `47–58 ms` | `75.5 MiB` | `0.5–0.6 ms / 0.002 ms` | ✅ PASS |

**完整提交记录**：{{COMPARE_URL}}
