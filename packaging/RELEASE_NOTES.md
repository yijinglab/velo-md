# Velo-MD {{TAG}}

> **Rust + GPUI + Ropey + Typst 0.13 原生构建的高性能流式 Markdown 创作工作台**
> 50MB 超大文档毫秒秒开 · 120Hz 满帧虚拟滚动 · 点击任意位置直接输入 · 行级编辑引擎 · 异步无阻塞原生对话框 · 原生矢量 PDF 导出 · Ed25519 签名与二进制差分更新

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

### 1. 彻底修复「另存为」崩溃与全量异步原生文件对话框
- **根治系统对话框重入闪退**：将全部 **10 处**原生文件/目录选择器（另存为、打开文件/文件夹、导入、导出 PDF/HTML/Typst/TXT、插入图片、自定义临时目录）迁移为非阻塞 `rfd::AsyncFileDialog` 异步任务并增加防重入互斥保护，彻底消除同步模态事件循环引发的 GPUI `RefCell` 重入崩溃；关闭标签/窗口时的未保存确认弹窗可平滑衔接异步另存为。
- **Windows 安全原子落盘**：重构 `Document::save_as` 与 PDF 导出为统一原子写入管线——生成唯一临时文件、落盘 `sync_all` 后显式释放文件句柄再重命名，内置父目录自动创建、目录路径防护、Windows 瞬时文件锁退避重试与异常清理，彻底避免 `ERROR_SHARING_VIOLATION` 与写盘中断风险。

### 2. 全链路软件稳定性深度加固
- **崩溃现场可追踪与 Panic 消除**：启动即注册全局 panic hook，异常时自动记录堆栈到 `<config_dir>/velo-md-crash.log`；消除文档并行打开线程与 Markdown 解析中的多处 `.unwrap()` / `.expect()` 潜在崩溃点。
- **后台异步解耦与并发竞态修复**：防抖自动保存、HTML/Typst/TXT 导出、打印与目录树刷新全面移至后台线程池；修复关闭窗口后文件监听定时器泄漏问题与图床异步上传期间切换标签页导致写回错文档的竞态。
- **UI 借用安全与越界自愈**：全部可见行几何缓存访问改用非 panic 的 `.try_borrow()` / `.try_borrow_mut()`；虚拟列表高度表增删越界自动触发全量重建自愈，并补齐编辑、选区与撤销栈边界防护。

### 3. 完整行级编辑操作与自然段落流（全 UTF-8 字符安全）
- **行级快捷键全家桶**：
  - `Alt + ↑ / ↓`：在多行区块内按行上下移位，到达块边界时无缝跨块移动；
  - `Alt + Shift + ↑ / ↓` / `Ctrl/Cmd + D`：一键复制当前行或选中的多行；
  - `Ctrl/Cmd + Shift + Backspace`：删除当前行（块为空时平滑落焦到相邻行）；
  - `Ctrl/Cmd + L`：选中当前行，连续按下逐行向下扩展选区；
  - `Ctrl/Cmd + J`：合并当前行与下一行（块尾时原子合并下一块）；
  - 无选区 `Ctrl/Cmd + C` / `Ctrl/Cmd + X`：直接复制 / 剪切当前行。
- **自然分段、无缝合并与行列定位**：标题/分割线末尾或内容后空行按 `Enter` 自动渲染上段并开启新行（代码块/公式围栏内自动保护）；行首 `Backspace` / 块尾 `Delete` 无缝删空块或单步可撤销地合并相邻块；多行块格式快捷键（`Ctrl+1..4`、`Ctrl+0`、引用、列表）仅作用于当前行/选区行；底部状态栏新增 `O(log N)` 实时 `Ln X, Col Y` 光标指示。

### 4. 鼠标点击任意位置直接输入，无需先建立区块
- **类 Word / Typora 随点随写**：画布空白区全面启用文本光标，点击任意行左右空白即直接落焦到该行起/止位置；点击文档末尾下方空白区会自动复用空末行或即时追加新行并开始输入，不再需要先手动点「插入区块」（同时完整保留四角上下插块按钮与安全分隔符插入）。
- **精准光标映射与预览态直打**：点击预览块或源码块内任意字符时，通过行内偏移映射算法将光标精准定位至对应的 Markdown 源码字节位置；预览态下直接敲击键盘即可立即进入编辑并键入字符。

<!-- UPDATER_SECTION_START -->
### 5. Ed25519 / Minisign 非对称签名与纯 Rust 二进制差分更新
- **官方公钥静态固化 + `.minisig` 自动签发**：四平台二进制内置官方 Ed25519 / Minisign 发布公钥（`RWQXxGTmw2au0sEy6/Rx/YfrrO9iEaPfg1s8f0gMSVfyVJFbDdzDBb0K`，Key ID `17c464e6c366aed2`），发布同步附带经 CI 严格自验签的 `update-manifest.json.minisig` 与 `SHA256SUMS.txt.minisig`，杜绝镜像或传输层篡改。
- **`VDELTA01` 二进制差分补丁**：基于纯 Rust `qbsdiff` 自动生成相对上一版本的 `.vdelta` 增量补丁（含源/目标双 SHA-256 核验与 200 MiB 硬上限），客户端更新优先下载极小差分包本地重建，异常无缝回退完整包。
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
| **Windows x64** | `49.1 ms` | `76.1 MiB` | `1.32 ms / 0.002 ms` | ✅ PASS |
| **macOS 12.3+ Universal2** | `52.0 ms` | `87.4 MiB` | `2.82 ms / 0.004 ms` | ✅ PASS |
| **Linux x86_64** | `48.3 ms` | `77.2 MiB` | `0.49 ms / 0.001 ms` | ✅ PASS |
| **Linux ARM64** | `56.2 ms` | `75.8 MiB` | `0.55 ms / 0.002 ms` | ✅ PASS |

**完整提交记录**：{{COMPARE_URL}}
