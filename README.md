<p align="center">
  <img src="assets/logo.png" width="112" alt="Velo-MD Logo" />
</p>
<h1 align="center">Velo-MD v1.1.2</h1>

<p align="center">
  <strong>Rust 构建的高性能流式 Markdown 创作工作台</strong>
</p>

<p align="center">
  <a href="https://github.com/yijinglab/velo-md/releases"><img src="https://img.shields.io/badge/Release-V1.1.2-6366F1?style=flat-square" alt="Release V1.1.2" /></a>
  <a href="https://github.com/yijinglab/velo-md/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/yijinglab/velo-md/ci.yml?branch=main&style=flat-square&label=CI%20%26%2050MB%20Gate" alt="CI Status" /></a>
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2B%20%7C%20macOS%2012.3%2B%20%7C%20Linux%20x64%2FARM64-10B981?style=flat-square" alt="Platform" />
  <img src="https://img.shields.io/badge/Engine-Rust%20%2B%20GPUI%20%2B%20Ropey%20%2B%20Typst-4F46E5?style=flat-square" alt="Engine" />
  <img src="https://img.shields.io/badge/License-Apache--2.0-64748B?style=flat-square" alt="License" />
</p>

---

**Velo-MD** 是一款由 **Rust + GPUI + Ropey + Typst** 原生驱动的高性能桌面 Markdown 编辑器，追求「**50MB 超大文档毫秒秒开、120Hz 满帧虚拟滚动、所见即所得块级流式写作、印刷级数学公式渲染、全场景本地与云端图床一体化**」。

---

## 下载与安装（Release V1.1.2）

前往 [GitHub Releases](https://github.com/yijinglab/velo-md/releases) 下载对应平台的预编译发布包（零运行时依赖，开箱即用）：

| 平台与系统基线 | 发布包 | 安装与说明 |
|---|---|---|
| **Windows 10 (1903+) / 11 (x64)** | `Velo-MD-Windows.zip` / `velo-md.exe` | 单文件绿色可执行程序（DirectX 11 硬件加速），内嵌高清应用图标与版本元数据，双击直接运行 |
| **macOS 12.3+ Monterey 及以上（Intel & M 系列通用）** | `Velo-MD-macOS-universal.zip`（另提供 `arm64` / `x86_64` 单架构包） | 原生 Universal2（`x86_64 + arm64`）`Velo-MD.app`（Metal 硬件加速，含 ad-hoc 签名），拖入 `/Applications` 使用；首次打开如遇 Gatekeeper 提示可执行 `xattr -cr /Applications/Velo-MD.app` |
| **Ubuntu 22.04+ / 24.04+ & Debian 12+（`x86_64` / `ARM64`）** | `velo-md_<ver>_amd64.deb` / `velo-md_<ver>_arm64.deb` | 原生 Wayland & X11 + Vulkan 硬件加速；执行 `sudo apt install ./velo-md_*_amd64.deb`（ARM64 用 `arm64.deb`）自动补全运行库并注册桌面图标与 `.md` 文件关联 |
| **Arch Linux & Arch Linux ARM（`x86_64` / `aarch64`）** | `Velo-MD-Linux-x86_64.tar.gz` / `Velo-MD-Linux-aarch64.tar.gz` + [`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD) | 解压后运行 `./install.sh`（用户级 `~/.local`，免 root）或 `sudo ./install.sh --system`；也可用 `packaging/arch/PKGBUILD` 执行 `makepkg -si` 构建原生 `pacman` 包 |

---

## v1.1.2 核心能力矩阵

| 模块 | 状态 | 核心能力说明 |
|---|---|---|
| **50MB 极速引擎 + 小文件亚毫秒直读** | ✅ | `<= 4 MiB` 中小文档单线程顺序直读零 `mmap` / 零线程锁抖动实现亚毫秒首次秒开；`> 4 MiB` 超大文档启用 `memmap2` + 单趟 SIMD 分块 + 并行 Rope 构建，50MB / 50 万块文档四平台实测 **48–58 ms** 完成加载与首屏渲染，驻留内存 `< 90 MiB`，全链路原生 GPU 硬件加速（Win DX11 / macOS Metal / Linux Vulkan） |
| **三视图流式工作台** | ✅ | 支持 **实时预览（Live）**、**左右分栏（Split，中间分栏线可拖拽调宽、双击重置 50:50）**、**无框纯源码直编（Source）** 三模式切换（`Ctrl/Cmd + /`）与专注模式（Zen Mode） |
| **原地块级编辑、拖拽选区与跨块游走** | ✅ | 流式/分栏/源码全模式支持鼠标拖拽单块划词与跨块连选（带悬浮复制/删除条）；编辑卡片支持上下双向插块（`+ 上方插块` / `+ 下方插块`、`Ctrl+Shift+Enter` / `Ctrl+Enter`）、四角分区（右上实时展示格式标签与字节/字数/行数）及原生双击选词；非编辑态表格右上角一键「复制表格」；全模式支持 `↑`/`↓`/`←`/`→` 跨块游走 |
| **代码块智能补全与多语言语法高亮** | ✅ | 输入 ```` ``` ```` / ```` ```lang ```` + `Enter` 自动闭合尾部 ```` ``` ```` 并将光标置于中间空行；输入 ```` ```b ```` 等前缀弹出 50+ 语言智能补全浮层（`↑`/`↓` 选择、`Enter`/`Tab`/点击确认、`Esc` 关闭）；纯 Rust 零依赖 8 大语言族深浅双主题语法高亮与代码块头部彩色语言标识，与拖拽划词无缝叠加 |
| **细粒度单步原子撤销与重做** | ✅ | 块内与跨块统一 2,048 步原子撤销栈，按词/标点/换行/删除/IME 上屏/粘贴/自动闭合拆步，每次 `Ctrl/Cmd+Z` / `Ctrl/Cmd+Y` 严格仅回退/重做一步并精准追踪保存点 |
| **原生菜单栏与格式工具栏** | ✅ | 统一顶部菜单（文件 / 编辑 / 段落 / 格式 / 视图 / 帮助）、可折叠快捷格式化工具栏、多窗口新建、导入文本/HTML、导出 HTML 与一键浏览器打印预览（`Ctrl+P`） |
| **工作区文件树与实时大纲** | ✅ | 左侧三页签侧栏：**多级文件夹树**（`Ctrl+Shift+O`，最高 1,200 项不挤压、首帧显现滚动条）、**多行自动折行大纲**（兼容 ATX `#` / Setext `===`/`---` / UTF-8 BOM / 过滤 YAML Frontmatter 与代码块 `#` 注释 / 编辑态实时融合草稿标题）、**性能遥测与极速跳行**；侧栏配备可悬停高亮与 125Hz 跨区拖拽滚动条 |
| **渐进式本地与网络图片引擎** | ✅ | 支持本地路径（含中文/空格/`file://`）、`data:image` Base64 及远程 `http://` / `https://` / `//` 网络图片；零解码头探测防抖动、128px→原图双阶段渐进解码、Lookahead-3 预取、32 槽单飞磁盘缓存与双击 2400px 灯箱；支持 `Ctrl+V` 直接粘贴截图/图片与拖拽插入 |
| **印刷级 Typst 数学公式** | ✅ | 输入 `$$` + `Enter` 自动闭合为标准三行 `"$$\n\n$$"` 并将光标置于中间行；内置完整 MiTeX 0.2 运行时作用域，支持 `$...$`、`$$...$$`、`\[...\]`、`\(...\)` 与 `` ```math ``，主题感知与 `\textcolor` 带色公式，双击 / `2x` 打开 4x 超采样 Retina 放大灯箱 |
| **双栏「偏好设置」工作台** | ✅ | 快捷键 `Ctrl/Cmd + ,` 呼出：可视化双主题切换（暗黑极客 / 暖白纸感）、自定义字体（8 款字体标本卡 + 本机任意字体）、字号（11–26px）、字重（300–700）、行高（1.15×–2.40×）、段距（0–32px）实时样张预览、自定义临时/缓存目录与磁盘缓存一键清理 |
| **多云图床直传（纯 Rust）** | ✅ | 零 OpenSSL 依赖，原生支持 **仅本地保存**、**GitHub 图床**、**腾讯云 COS**（XML V5 签名 + 可选数据万象「网址后缀」）、**阿里云 OSS / COS**（V1 HMAC 签名 + 可选图片处理「网址后缀」）、**自定义 Web 图床**（API 地址 / POST 参数 / 可选 JSON 路径 / 请求头 / 自定义请求体）；支持密钥掩码保护与 `1×1 PNG` 一键连通性测试 |
| **原子保存与未保存关闭保护** | ✅ | `.tmp` → `sync_all` → `rename` 原子落盘防损坏、关闭窗口/退出应用拦截并置顶居中提醒未保存修改（含当前激活块未提交草稿）、全文查找与批量替换（`Ctrl+F` / `Ctrl+H`） |
| **120Hz 滚动条与性能 HUD** | ✅ | 顶栏 240 帧 `p99` 实时性能探针 + 捕获期 120Hz 节流拖拽滚动条，50 万块文档自由拖拽零卡顿 |
| **防劫持安全更新中心** | ✅ | 启动异步静默检测并顶部提示更新；「关于」内置通道切换（智能自动 / GitHub 官方 / 中国大陆镜像加速），检测 GitHub 过慢（`>2.5s` 或下载 `<128 KB/s`）自动换大陆镜像，强制官方源或双独立源 SHA-256 交叉核验 + 二进制文件头校验 |

---

## 多云图床与偏好设置

通过顶栏设置图标、`文件 → 设置...` 或快捷键 **`Ctrl + ,`（macOS：`Cmd + ,`）** 即可打开双栏「偏好设置」工作台，所有配置自动原子持久化至本机 `settings.json`：

- **外观与排版**：暗黑极客 / 暖白纸感双主题即时联动全局控件与输入框；自定义字体、字号、字重、行间距与段间距即时重算虚拟列表行高。
- **存储与缓存**：可自定义临时与缓存根目录（用于远程图片磁盘缓存、未保存文档剪贴板图片、打印临时页与压测缓存），实时查看缓存占用并一键清理。
- **云端图床**（粘贴 / 拖入 / 插入图片时后台静默上传并预热本地缓存无感替换外链，失败自动保留本地图片）：
  - **GitHub 图床**：基于 Contents REST API，支持自定义域名及 `{owner}/{repo}/{branch}/{path}` 模板（如 jsDelivr）。
  - **腾讯云 COS**：纯 Rust XML API V5 签名，自动规范化 Bucket/Region，支持自定义加速域名与可选「**网址后缀**」（如 `?imageMogr2/format/webp`、`!watermark`）。
  - **阿里云 OSS (COS)**：纯 Rust OSS V1 HMAC-SHA1 签名，自动规范化 Endpoint，支持自定义加速域名与可选「**网址后缀**」（如 `?x-oss-process=image/format,webp`、`!watermark`）。
  - **自定义 Web 图床**：兼容 PicGo `web-uploader`、兰空图床（LskyPro）、Chevereto、EasyImages、Cloudflare ImgBed 等任意 HTTP POST 接口；支持填写 **API 地址**、**POST 参数名**，以及可选的 **JSON 路径**（如 `data.links.url` / `0.src`，留空自动识别并补全相对路径）、**请求头**（JSON 或 `Key: Value`）、**自定义请求体**（附加 Multipart 表单字段或 `{base64}` / `{data_uri}` / `{filename}` 模板）。

---

## 三条不可突破的架构铁律

1. **零系统字体扫描**：公式引擎仅通过全局 `OnceLock<SharedTypstResources>` 单例加载 `typst-assets` 内置字体，每次后台渲染后调用 `comemo::evict(32)` 严控内存水位。
2. **BGRA，不是 RGBA**：GPUI 原生纹理格式为 BGRA，`typst_render::render` 传入 `(window.scale_factor() * 2.0)` 超采样后原地执行 `px.swap(0, 2)` 转换；单测与 `--headless-bench` 强制校验 `\textcolor{red}{E=mc^2}` 满足 `B==0 && G==0 && R==255`。
3. **单块 ≤ 4096 字节硬上限**：SIMD 分块扫描器除识别段落空行外，任何超过 `4096B` 的单块必须在窗口内最近 `\n` 或合法 UTF-8 字符边界 `(byte & 0xC0) != 0x80` 强制切块，并以 `⚡ HARD CHUNK CAP` 卡片安全渲染，彻底杜绝超长 Base64 拖垮 UI。

---

## 快捷键与交互指南

| 快捷键 / 操作 | 功能说明 |
|---|---|
| 单击段落 / 预览态 `Enter` | 原地切换为源码编辑卡片 |
| `Esc` / 点击「完成」/ 点击画布空白 | 局部写回 Rope 并恢复富文本预览 |
| `Ctrl/Cmd + Enter` | 写回当前块并在下方新建并聚焦下一段 |
| `Ctrl/Cmd + V` | 剪贴板含截图/图片文件时直接落盘（或上传图床）并渲染；含多段/表格 Markdown 时即时分块渲染 |
| 双击公式或图片 | 打开 2x Retina 公式灯箱 / 2400px 高清图片灯箱 |
| 点击任务框 `☐` / `☑` | 原地切换待办状态（支持撤销） |
| `Ctrl/Cmd + ,` | 打开 / 关闭「偏好设置」工作台 |
| `Ctrl/Cmd + /` | 切换视图模式（实时预览 / 左右分栏 / 纯源码） |
| `Ctrl/Cmd + F` / `Ctrl/Cmd + H` | 全文搜索 / 全文查找与批量替换 |
| `Ctrl/Cmd + O` / `Ctrl/Cmd + Shift + O` | 打开 Markdown 文件 / 打开本地文件夹工作区 |
| `Ctrl/Cmd + N` / `Ctrl/Cmd + Shift + N` | 新建空白文稿 / 新建独立窗口 |
| `Ctrl/Cmd + S` / `Ctrl/Cmd + Shift + S` | 原子保存 / 另存为 |
| `Ctrl/Cmd + P` | 导出并打开系统浏览器打印预览 |
| `Ctrl/Cmd + Z` / `Ctrl/Cmd + Shift + Z` (`Y`) | 单步原子撤销 / 重做（块内与跨块统一每次一步） |
| `Ctrl/Cmd + B` / `I` / `K` / `` ` `` | 行内加粗 / 斜体 / 链接 / 行内代码 |
| `Ctrl/Cmd + \` | 折叠 / 展开左侧栏（文件树 / 大纲 / 指标） |
| `Ctrl/Cmd + Shift + E` | 切换专注模式（Zen Mode） |
| `Ctrl/Cmd + Shift + L` | 切换暗黑极客 / 暖白纸感双主题 |
| `F1` | 打开快捷键与交互指南 |

---

## 项目模块结构

```text
build.rs            编译期图标管线：预烘焙 256×256 BGRA 品牌图标 + Windows 多尺寸 .ico 与版本元数据
src/main.rs         应用入口：GUI / --gen-stress / --headless-bench 三种运行模式
src/document.rs     mmap + Rope + 单趟 SIMD 分块（4096B 硬上限）+ 局部写回 + 实时大纲解析 + 交互演示文稿
src/markdown.rs     视口级多行 Markdown 解析（parse_rich_block）+ 自定义排版度量与 CJK 行高估算器
src/syntax.rs       纯 Rust 零依赖 50+ 语言补全词典与 8 大词法族深浅双主题代码语法高亮引擎
src/typst_engine.rs MiTeX 0.2 + Typst 0.13 内存公式管线 + BGRA 2x 超采样 + 同步 LRU + OnceLock 字体册
src/image_engine.rs Lookahead-3 渐进式图片引擎（本地 / Data URI / 远程 ureq 单飞磁盘缓存）+ 128 MiB LRU
src/uploader.rs     纯 Rust 多云图床引擎（GitHub / 腾讯云 COS V5 / 阿里云 OSS V1 / 自定义 Web API）
src/updater.rs      纯 Rust 防劫持安全更新引擎（FIPS 180-4 SHA-256 / 双独立源交叉核验 / 智能大陆镜像自动切换）
src/settings.rs     零依赖 RFC 8259 JSON 配置编解码、原子持久化与全局线程安全临时目录管理
src/file_io.rs      原生文件/文件夹选择、最近文件、剪贴板图片落盘、HTML/文本导入导出与打印预览
src/formatting.rs   块级与行内 Markdown 快捷格式化引擎
src/editor_view.rs  主窗口工作台：菜单栏 / 工具栏 / 120Hz HUD / 侧栏 / 虚拟列表 / 双栏设置 / 灯箱 / 状态栏
src/theme.rs        暗黑极客与暖白纸感双主题设计 Token
src/stress_gen.rs   50MB 压力测试文档生成器（50 万段落 + 5,000 公式 + 5MB 无换行 Base64）
```

---

## 从源码运行与压测

```bash
# 启动桌面 GUI（无参数进入欢迎启动台，可一键体验演示文稿或 50MB 压测）
cargo run --release
cargo run --release -- path/to/doc.md

# 生成 50MB 压力测试文档
cargo run --release -- --gen-stress 50MB_stress.md

# 运行无头 50MB 基准门禁（加载 + 首屏富文本 + 内存 + Typst 冷/热 + BGRA 红通道）
cargo run --release -- --headless-bench 50MB_stress.md
```

---

## 实测基准数据（GitHub Actions `v1.1.2`，四平台原生实测）

```text
压测载荷        52,261,771 B（49.84 MiB）· 506,281 块 · 硬切 1,280 块
Windows x64     加载+首屏 55.1 ms · 驻留内存 76.1 MiB · 公式冷/热 3.35 / 0.004 ms -> PASS
macOS 12.3+ U2  加载+首屏 55.5 ms · 驻留内存 87.1 MiB · 公式冷/热 0.91 / 0.002 ms -> PASS
Linux x86_64    加载+首屏 48.3 ms · 驻留内存 76.5 MiB · 公式冷/热 0.51 / 0.001 ms -> PASS
Linux ARM64     加载+首屏 58.4 ms · 驻留内存 75.3 MiB · 公式冷/热 0.57 / 0.002 ms -> PASS
单次块级写回    中位数 < 1 ms（1,000 次随机中英文/Emoji 改写）
BGRA 红通道     \textcolor{red}{E=mc^2} 校验 B==0 && G==0 && R==255 -> PASS
```

---

## 开源协议

本项目基于 [Apache-2.0](LICENSE) 协议开源。
