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

<!-- UPDATER_SECTION_START -->
### 5. 内置防劫持安全更新中心与智能大陆镜像加速（正式随 Release 启用）
- **启动静默检测与一键更新**：启动后后台异步检测新版本并展示顶部非阻塞提示条，可在「关于 Velo-MD」随时手动检测或开关自动检测；本版本起正式随 Release 附带 `SHA256SUMS.txt` 与 `update-manifest.json`。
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
