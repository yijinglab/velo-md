<p align="center">
  <img src="assets/logo.png" width="112" alt="Velo-MD Logo" />
</p>
<h1 align="center">Velo-MD</h1>

<p align="center">
  一个用 <strong>Rust + GPUI + Ropey + Typst</strong> 打造的 50MB 级高性能 Markdown 与数学公式编辑器
</p>

目标是「**50MB 文档秒开、120Hz 满帧滚动、点击任意段落原地改源码、印刷级公式毫秒渲染**」。

设计规格见 [`PLAN.md`](PLAN.md)，系统级约束见 [`AGENTS.md`](AGENTS.md)，
UI 视觉规格见 [`docs/ui-reference.html`](docs/ui-reference.html)。

---

## 核心能力矩阵

| 能力 | 状态 | 说明 |
|---|---|---|
| 50MB / 50 万块文档秒开（`mmap` + 并行 UTF-8 + 单趟 SIMD 索引） | ✅ | 75–93ms（门禁 120ms），驻留内存 < 90 MiB |
| 块级虚拟滚动 + 1:1 增量自适应行高 | ✅ | 大小文档统一多行排版，编辑/插块 O(1) 局部刷新行高与大纲 |
| 点击任意块原地切源码卡片，`Esc` 写回 / `Ctrl+Enter` 续写下块 | ✅ | 自适应高度编辑卡片，原生承接 Windows / macOS 中日韩 IME |
| 局部 Rope 写回 + 16B 连续偏移平移 + 4096B 硬上限二次切分 | ✅ | 第 30 万块 1,000 次随机中英文/Emoji 改写中位数 < 1ms |
| 块级撤销 / 重做（含拆分块与删除块的成组还原） | ✅ | 修订号精确脏标记，撤销回保存点自动变干净 |
| 原子保存（`.tmp` → `sync_all` → `rename`）+ 脏文档保护条 | ✅ | 崩溃不损原文件，切换文稿前非阻塞提示保存 / 放弃 / 取消 |
| 视口级多行富文本排版（`parse_rich_block` + 128 项 AST 缓存） | ✅ | H1–H6、原生折行 `StyledText`、列表、可点击任务框、GFM 表格、引用块、分割线 |
| 围栏代码块完整卡片 + 一键复制 | ✅ | 语言标签 + 行数统计 + 剪贴板写入与即时状态反馈 |
| Typst 内存异步公式引擎 + 主题感知 + `\textcolor` 带色公式 | ✅ | `OnceLock` 静态字体册、同步 LRU 零闪烁快路径、并发限流与滚屏防风暴 |
| 双击公式 / 点 `🔍 2x` 打开 2x Retina BGRA 放大灯箱 | ✅ | 4x 物理超采样锐度检验 + 一键复制 LaTeX / 跳转源码编辑 |
| 顶栏实时 240 帧 `p99` 性能探针 HUD | ✅ | 实时展示冷启动 Open、滚动 Frame `p99` (120Hz) 与 Typst Cold/LRU 耗时 |
| 双主题（暗黑极客 / 暖白纸感）+ 专注模式（Zen Mode） | ✅ | 欢迎页内置 4 入口（打开 / 新建 / 交互演示文稿 / 50MB 压测） |
| 侧栏大纲跳转 + 50MB 极速跳行（含 4096B 硬切区直达）+ 全文搜索 | ✅ | 大小写不敏感全文搜索，`Enter` / `Shift+Enter` 定位命中块 |
| 打 `v*` tag 自动发布双平台二进制 | ✅ | GitHub Actions `windows-latest` & `macos-latest` 矩阵自动构建 |

## 三条不可突破的红线

1. **零系统字体扫描。** 公式只通过全局 `OnceLock<SharedTypstResources>` 单例加载 `typst-assets` 内置字体，每次渲染后调用 `comemo::evict(32)` 控制缓存水位。
2. **BGRA，不是 RGBA。** GPUI 纹理格式为 BGRA，`typst_render::render` 传入 `(window.scale_factor() * 2.0)` 后原地执行 `px.swap(0, 2)`；单测与 `--headless-bench` 均校验纯红色字形与 `\textcolor{red}{E=mc^2}` 满足 `B==0 && G==0 && R==255`。
3. **单块 ≤ 4096 字节。** 超长无换行载荷（如 5MB 单行 Base64）在最近 `\n` 或合法 UTF-8 字符边界 `(byte & 0xC0) != 0x80` 强制切块，并以 `⚡ HARD CHUNK CAP` 卡片安全展示。

## 快捷键与交互指南

| 操作 | 效果 |
|---|---|
| 单击任意段落 / 预览态 `Enter` | 原地切换为源码编辑卡片 |
| `Esc` / 点击「完成」/ 点击画布空白 | 局部写回 Rope 并恢复预览态与全局焦点 |
| `Ctrl/Cmd + Enter` | 写回当前块并在下方无缝新建并聚焦下一段 |
| 双击公式 / 点击公式卡片 `🔍 2x` | 打开 2x Retina 高分屏 BGRA 放大灯箱 |
| 点击任务框 `☐` / `☑` | 原地切换任务完成状态（支持 `Ctrl/Cmd + Z` 撤销） |
| `↑` / `↓`（预览态） | 上下选中段落并平滑滚动 |
| `Ctrl/Cmd + F` | 打开全文搜索（`Enter` 下一处，`Shift+Enter` 上一处，`Esc` 关闭） |
| `Ctrl/Cmd + S` / `Shift + S` | 原子保存 / 另存为 |
| `Ctrl/Cmd + O` / `N` | 打开本地 Markdown / 新建空白文稿 |
| `Ctrl/Cmd + Z` / `Shift + Z` (`Y`) | 块级撤销 / 重做 |
| `Ctrl/Cmd + \` | 折叠 / 展开左侧大纲与压测跳行栏 |
| `Ctrl/Cmd + Shift + E` | 切换专注模式（Zen Mode） |
| `Ctrl/Cmd + Shift + L` | 切换暗黑极客 / 暖白纸感双主题 |
| `F1` / 顶栏 `?` | 打开快捷键速查表 |

## 模块结构

```
src/document.rs     mmap + Rope + 单趟 SIMD 分块 + 局部写回 + 增量行高估算 + 交互演示文稿
src/markdown.rs     视口级多行 Markdown 解析（parse_rich_block）+ CJK 感知行高估算器
src/typst_engine.rs LaTeX -> Typst（含 \textcolor）-> BGRA 位图 + 同步 LRU 查表 + OnceLock 字体册
src/editor_view.rs  标题栏 120Hz HUD / 滚动侧栏 / 虚拟列表多行富文本 / 2x 公式灯箱 / 欢迎页 / 状态栏
src/theme.rs        暗黑极客与暖白纸感双主题设计 token
src/stress_gen.rs   50MB 压力测试文档生成器（50 万段落 + 5,000 矩阵公式 + 5MB 无换行 Base64）
src/main.rs         GUI / --gen-stress / --headless-bench 三种运行模式
```

## 运行方式

```bash
# GUI（无参数进入欢迎启动台，可一键体验内置交互演示文稿或 50MB 压测）
cargo run --release
cargo run --release -- 50MB_stress.md

# 生成 50MB 压力测试文档
cargo run --release -- --gen-stress 50MB_stress.md

# 云端无头基准（CI 硬门禁：加载 + 首屏富文本 + 内存 + Typst 冷/热 + BGRA 红通道）
cargo run --release -- --headless-bench 50MB_stress.md
```

## 验收数字（GitHub Actions，windows-latest / macos-latest）

```
载荷            52,261,771 B（49.84 MiB）· 506,281 块 · 硬切 1,280 块
加载 + 首屏     75.1 ms / 76.1 ms                      门禁 120 ms
驻留内存        75.6 MiB / 87.6 MiB                     门禁 150 MiB
单次块级写回    中位数 < 1 ms（1000 次随机中英文/Emoji 改写）
富文本解析      30 个混合块中位数 < 800 µs
公式冷渲染      2.01 ms / 1.50 ms                       门禁 35 ms
公式缓存命中    0.024 ms / 0.066 ms                     门禁 0.5 ms
BGRA 红通道     \textcolor{red}{E=mc^2} 校验 B==0 && G==0 && R==255
```

## 已知边界

- 单文件上限 4 GiB（块偏移用 `usize`）。
- 编辑交互采用「块级整块源码卡片」（与 Typora / Notion 块模式一致），暂不做预览态行内光标。
- 性能单测在共享 CI Runner 上采用**预热 + 多轮取中位数**口径，日志中同步打印 `p50 / p99 / max`。
