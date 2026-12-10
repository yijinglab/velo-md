# velo-md

一个用 **Rust + GPUI + Ropey + Typst** 写的 50MB 级 Markdown 编辑器。
目标是「50MB 文档秒开、点击任意段落原地改源码、公式实时渲染」。

设计规格见 [`PLAN.md`](PLAN.md)，系统级约束见 [`AGENTS.md`](AGENTS.md)，
UI 视觉规格见 [`docs/ui-reference.html`](docs/ui-reference.html)。

---

## 现在能做什么

| 能力 | 状态 |
|---|---|
| 50MB / 50 万块文档秒开（`mmap` + 单趟索引） | ✅ 80.6–93.4ms |
| 块级虚拟滚动（只渲染视口内可见块） | ✅ |
| 点击任意块原地变源码卡片，`Esc` 写回 | ✅ |
| 写回只改 Rope 局部 + 修正块索引 | ✅ 中位数 < 1ms |
| 块级撤销 / 重做（含拆分块的成组还原） | ✅ `Document::undo/redo` |
| 原子保存（`.tmp` → `sync_all` → `rename`）+ 脏标记 | ✅ |
| 视口级 Markdown 富文本 | ✅ 标题/粗斜体/删除线/链接/引用/任务框/分割线/代码块 |
| 双主题（暗黑极客 / 暖白纸感） | ✅ |
| Typst 内存公式渲染 + 主题感知配色 | ✅ 异步上屏，缓存键含主题 |
| 滚屏代际防风暴（丢弃已滚走的编译结果） | ✅ |
| 打 `v*` tag 自动发布两平台二进制 | ✅ CI `release` job |

## 三条不能破的红线

1. **不扫描系统字体。** 公式只用 `typst-assets` 内置字体，通过 `OnceLock` 单例加载。
2. **BGRA，不是 RGBA。** GPUI 的纹理格式就是 BGRA。写错通道会得到「阿凡达蓝」——
   `src/typst_engine.rs` 里有一条像素级单测专门盯这件事（红色字形必须 `B==0 && R==255`）。
3. **单块 ≤ 4096 字节。** 超长行（比如整行 Base64）必须被强制切分，且切点必须落在
   UTF-8 字符边界上，否则 `Rope` 会 panic。

## 模块

```
src/document.rs     mmap + Rope + 分块索引 + 块级局部写回
src/markdown.rs     视口级 Markdown 解析（pulldown-cmark，样式由标签栈推导）
src/typst_engine.rs LaTeX -> Typst -> 位图（BGRA），LRU 缓存 + 全局字体单例
src/editor_view.rs  标题栏 HUD / 侧栏 / 虚拟列表 / 状态栏 / 块级切换
src/theme.rs        暗黑与暖白两套设计 token
src/stress_gen.rs   50MB 压力文档生成器
src/main.rs         三种运行模式
```

## 运行

```bash
# GUI（无参数则用内置演示文档）
cargo run --release
cargo run --release -- 50MB_stress.md

# 生成 50MB 压力测试文档
cargo run --release -- --gen-stress 50MB_stress.md

# 无头基准（CI 门禁用）
cargo run --release -- --headless-bench 50MB_stress.md
```

## 验收数字（GitHub Actions，windows-latest / macos-latest）

```
载荷            52,261,771 B（49.84 MiB）· 506,281 块 · 硬切 1,280 块
加载            75.1 ms / 76.1 ms                      门禁 120 ms
驻留内存        75.6 MiB / 87.6 MiB                     门禁 150 MiB
单次块级写回    中位数 < 1 ms（1000 次随机中英文/Emoji 改写）
富文本解析      30 个混合块中位数 < 800 µs
公式冷渲染      2.01 ms / 1.50 ms                       门禁 35 ms
公式缓存命中    0.024 ms / 0.066 ms                     门禁 0.5 ms
```

写回与解析门禁的口径说明：GitHub 共享 Runner 上单次采样出现过 8.4ms 的调度停顿
（同一份代码在 Windows 上是 0.8ms），所以这两条测试**先预热**再取 1000 次采样的
**中位数**作为门禁，`p50 / p99 / max` 全部打印在日志里。

## 已知限制

- **尚未实现**（v1.0 规划里的剩余项，不是主干能力）：
  - 多行块级排版模型（`parse_rich_block`）与按内容估算行高；
    当前所有块统一固定行高，因此围栏代码块只显示 `⟨lang⟩ 首行` 摘要，
    表格与多行引用会被压成一行
  - 围栏代码块的完整卡片与「一键复制」
  - 公式双击 2x 放大灯箱
  - 顶栏 240 帧真实 p99 帧耗时 HUD（当前展示的是加载耗时）
  - `--headless-bench` 里的 Typst 冷渲染 / 缓存命中断言
- 单文件上限 4 GiB（块偏移用 `usize`，未做 u32 压缩）。
- 公式渲染是异步的：首次出现的公式会先显示占位胶囊，几十毫秒后替换为位图；
  渲染失败会记入错误缓存并显示浅红降级胶囊，不会重复派发。
- 块内是「整块源码编辑」，没有行内光标。
- 性能门禁的度量口径：共享 Runner 单次采样抖动可达 8ms，因此写回与富文本解析
  两条门禁都采用**预热 + 多轮取中位数**，并在日志里打印 `p50 / p99 / max`。
