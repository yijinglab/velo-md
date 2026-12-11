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

### 1. 全平台原生支持与 GPU 硬件加速基线升级
- **macOS 12.3+ (Monterey 及以上) 全系列兼容**：正式提供 Apple Silicon（M1–M4）与 Intel 原生双架构 Universal2 打包及独立单架构精简包，内置 `LSMinimumSystemVersion = 12.3`、自动显卡切换与 `.md` 文档关联。
- **Ubuntu / Debian / Arch Linux（`x86_64` & `ARM64`）原生发行**：基于 `glibc 2.35` 基线原生构建 Wayland + X11 + Vulkan 桌面端，提供标准 `.deb` 安装包、跨发行版便携 `.tar.gz`（含一键安装脚本与 `.desktop` 图标）及 Arch `PKGBUILD`。
- **Windows 10 (1903+) / 11**：DirectX 11 硬件加速渲染，内嵌多尺寸高清应用图标与版本元数据。

### 2. 纯源码无框直编与全模式跨块方向键游走
- **源码模式原样直编**：切换至源码视图后直接按纯文本原样显示并原地无框编辑，无需弹出块级编辑框，0px 跳动、点击即落光标。
- **全模式跨块方向键导航**：支持在实时预览、分栏、纯源码三种视图下使用 `↑` / `↓` / `←` / `→` 跨块无缝游走，精准识别软折行视觉首末行并记忆水平列宽，原生兼容中/日/韩 IME 输入法组合态。

<!-- UPDATER_SECTION_START -->
### 3. 内置防劫持安全更新中心与智能大陆镜像加速
- **启动自动检测与非阻塞提示**：启动后后台异步静默检测新版本（离线与已是最新零打扰），发现已校验新版本时在顶部展示非阻塞更新条，并可在「关于 Velo-MD」随时手动检测或开关自动检测。
- **GitHub + 中国大陆镜像预设与慢速自动切换**：内置 `GitHub 官方直连` 与预设中国大陆加速镜像（`EdgeOne 专线` / `GHFast 独立源` / `GH-Proxy 主干`）；「智能自动」模式下检测 GitHub 超过 `2.5s` 或下载速率低于 `128 KB/s` 自动无缝切换大陆镜像加速。
- **严格防劫持六层校验**：强制 HTTPS 与硬编码官方仓库/镜像主机白名单，本地重构规范化下载地址（忽略未信任跳转链接）；强制官方源或双独立运营方镜像源 SHA-256 交叉一致、二进制魔数头与流式 FIPS 180-4 SHA-256 常量时间校验，不匹配立即销毁临时包并触发安全拦截告警；Windows 便携版支持二次复验后原子自替换重启。
<!-- UPDATER_SECTION_END -->

### 4. 侧栏大纲交互、双栏偏好设置与多云图床
- **左侧大纲与目录树滚动条可拖拽**：修复侧栏与大纲滚动条无法拖拽的问题，升级为窗口捕获期 125Hz 节流拖拽与悬停高亮。
- **大纲自动折行与精准解析**：修复左侧大纲长标题拥挤与偶发未加载问题，支持多行折行、实时融合编辑态草稿标题并过滤代码块 `#` 注释。
- **双栏「偏好设置」工作台（`Ctrl/Cmd + ,`）**：支持暗黑极客 / 暖白纸感双主题、自定义字体/字号/字重/行间距/段间距、自定义临时目录与缓存清理。
- **纯 Rust 多云图床与远程图片加载**：修复网络图片加载并完善本地/远程渐进解码缓存；原生支持 **GitHub 图床**、**腾讯云 COS**（含可选网址后缀）、**阿里云 OSS/COS**（含可选网址后缀）与 **自定义 Web 图床**（API 地址 / POST 参数 / JSON 路径 / 请求头 / 自定义请求体）。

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
