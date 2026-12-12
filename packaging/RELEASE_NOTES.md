# Velo-MD {{TAG}}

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
| **Ubuntu 22.04+ / 24.04+、Debian 12+、Mint、Deepin/UOS（x86_64 电脑）** | **`velo-md_{{VERSION}}_amd64.deb`** | 执行 `sudo apt install ./velo-md_{{VERSION}}_amd64.deb`，自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Ubuntu 22.04+ / 24.04+、Debian 12+（ARM64 / 树莓派 4/5 等）** | **`velo-md_{{VERSION}}_arm64.deb`** | 执行 `sudo apt install ./velo-md_{{VERSION}}_arm64.deb`，原生 Wayland & X11 + Vulkan 硬件加速 |
| **Arch Linux / Manjaro / Fedora / openSUSE 等通用 Linux（x86_64）** | **`Velo-MD-Linux-x86_64.tar.gz`** | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system`；Arch 用户亦可用仓库 `packaging/arch/PKGBUILD` 执行 `makepkg -si` |
| **Arch Linux ARM / Asahi Linux 等通用 Linux（ARM64 / aarch64）** | **`Velo-MD-Linux-aarch64.tar.gz`** | 解压后运行 `./install.sh` 即可安装桌面快捷方式与 `.md` 关联 |

### 首次启动小贴士
- **Windows**：若出现 SmartScreen 未知发布者提示，点击「更多信息 → 仍要运行」即可。
- **macOS**：当前应用采用 ad-hoc 本地签名（未付费公证），拖入 `/Applications` 后首次打开如遇 Gatekeeper 提示「已损坏或无法验证开发者」，在终端执行一次即可正常使用：
  ```bash
  xattr -cr /Applications/Velo-MD.app
  ```
- **Linux**：支持 Wayland 与 X11 双后端（Vulkan 硬件加速）；在 Wayland/X11 下剪贴板图片粘贴建议安装 `wl-clipboard` 或 `xclip`。

---

## ✨ 本次版本核心更新内容

### 1. 细粒度单步原子撤销 / 重做（每次仅撤销一步）
- **告别整块一次性回滚**：重构激活编辑块与文档历史栈（`ActiveBlockHistory` + `Document::replace_block_with_steps`，容量提升至 `2,048` 步），自动按单词、标点、换行、删除、IME 上屏、粘贴与围栏自动闭合拆分为独立原子操作步。
- **块内与跨块无缝衔接**：无论在区块内连续编辑，还是切块/按 `Esc` 提交之后，通过 `Ctrl/Cmd+Z`、`Ctrl/Cmd+Y` / `Ctrl/Cmd+Shift+Z`、工具栏或编辑菜单均严格**每次只撤销或重做一步**，且回退至保存点时自动恢复「已保存」状态。

### 2. 代码块自动闭合、50+ 语言智能补全浮层与多语言语法高亮
- **自动闭合尾部标记**：输入 ```` ``` ```` + `Enter` 或 ```` ```代码类型 ```` + `Enter` 时自动补全尾部闭合 ```` ``` ````，并将光标精准停在首尾标记之间的中间空行等待输入（已闭合代码块与闭合围栏行不重复补全）。
- **实时语言前缀补全浮层**：输入 ```` ``` ```` 或 ```` ```b ```` 等前缀自动识别并弹出顶层语言候选浮层（如输入 ```` ```b ```` 优先提供 `bash`、`bat`、`bibtex`、`bicep`、`brainfuck` 等），支持 `↑` / `↓` 方向键选择、`Enter` / `Tab` / 鼠标点击确认及 `Esc` 收起。
- **全新零依赖多语言语法高亮引擎**：内置 50+ 常见语言词典与 8 大词法族差异化深浅双主题高亮（Rust、C/C++/Java/Go/Kotlin/Swift/C#/Zig、JS/TS/JSX/TSX/Vue、Python/Ruby/Lua、Bash/Shell/PowerShell/Dockerfile、JSON/YAML/TOML、HTML/XML、CSS/SCSS、SQL、Diff 等），代码块头部新增语言专属色点与规范名称，并与鼠标拖拽划词选区高亮无冲突叠加。

### 3. 公式块自动闭合与标准三行源码规范化
- **公式块一键自动闭合**：输入 `$$` + `Enter` 自动补全尾部闭合标记生成 `"$$\n\n$$"`，光标停在中间空行等待输入公式（代码块内部不误触发）。
- **标准三行源码形态**：内置演示文稿、菜单/工具栏插入公式块、粘贴与编辑提交的独立单行 `$$...$$` 统一规范化为 `"$$\n公式内容\n$$"`；空白公式块展示友好占位提示，完整支持含空行的多行对齐公式解析。

### 4. 修复左侧文件夹工作区展开挤压与无滚动条 BUG
- **修复目录树挤压裁切**：修复打开工作区文件夹并展开多层目录后，文件项被 Flexbox 纵向压缩挤在一起且右侧不显示滚动条的严重 BUG；目录树支持展示多达 `1,200` 项，行高稳定保持 `25px` 且单行自适应截断不折行。
- **零延迟滚动条与折叠回钳**：展开目录首帧即刻显现可拖拽/可滚轮侧栏滚动条，折叠深目录后自动回钳滚动偏移，杜绝悬空留白。

### 5. 彻底消除首次打开小 `.md` 文件数百~上千 ms 的长尾卡顿
- **中小文件直读快路径**：`<= 4 MiB` 的 Markdown 文档与本地图片改为直接复用已打开句柄顺序读取并在当前线程完成单趟索引与 `Rope` 构建（零 `Mmap::map`、零 `CreateThread`），彻底规避 Windows 首次 `CreateFileMappingW` 触发 Defender 节同步扫描以及文件对话框后争抢 `LdrpLoaderLock` 导致的数百至上千毫秒卡顿；`> 4 MiB` 超大文档（含 50MB 压测）完整保留 `mmap` + 多线程并行极速管线。
- **异步持久化与零争抢启动**：最近文件列表改为内存即时更新 + 后台线程池异步落盘，并跳过易阻塞的 Windows UNC 网络路径；启动静默更新检测延后至 `5s` 后执行。

<!-- UPDATER_SECTION_START -->
### 6. 内置防劫持安全更新中心与智能大陆镜像加速
- **启动静默检测与一键更新**：启动后后台异步检测新版本并展示顶部非阻塞提示条，可在「关于 Velo-MD」随时手动检测或开关自动检测；本版本随 Release 附带 `SHA256SUMS.txt` 与 `update-manifest.json`。
- **GitHub + 中国大陆镜像自动切换**：预设 `GitHub 官方直连` 与中国大陆加速镜像（`EdgeOne 专线` / `GHFast 独立源` / `GH-Proxy 主干`），检测 GitHub 超过 `2.5s` 或下载慢于 `128 KB/s` 自动切换加速镜像。
- **六层防劫持校验**：HTTPS 主机白名单、本地规范化 URL 重构、官方源或双独立镜像源 SHA-256 交叉一致、二进制魔数头与流式 FIPS 180-4 SHA-256 校验，校验失败立即销毁临时包并告警；Windows 便携版支持二次复验后原子自替换重启。
<!-- UPDATER_SECTION_END -->

---

## 🛡 安装包完整性与防劫持校验

- GitHub Releases 页面每个文件右侧均附带官方服务端计算的 `sha256:` 摘要<!-- MANIFEST_NOTE -->，下载后可自行核对文件哈希确保未被篡改：
  - **Windows (PowerShell)**：`Get-FileHash .\velo-md.exe -Algorithm SHA256`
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

**完整提交记录**：{{COMPARE_URL}}
