# velo-md

一个用 **Rust + GPUI + Ropey + Typst** 写的 50MB 级 Markdown 编辑器。
目标是「50MB 文档秒开、点击任意段落原地改源码、公式实时渲染」。

设计规格见 [`PLAN.md`](PLAN.md)，系统级约束见 [`AGENTS.md`](AGENTS.md)，
UI 视觉规格见 [`docs/ui-reference.html`](docs/ui-reference.html)。

---

## 现在能做什么

| 能力 | 状态 |
|---|---|
| 50MB / 50 万块文档秒开（`mmap` + 单趟索引） | ✅ 71.6–93.4ms |
| 块级虚拟滚动（只渲染视口内可见块） | ✅ |
| 点击任意块原地变源码卡片，`Esc` 写回 | ✅ |
| 写回只改 Rope 局部 + 修正块索引 | ✅ 中位数 < 1ms |
| 视口级 Markdown 富文本（标题/粗体/斜体/行内代码） | ✅ 控制符全隐藏 |
| 双主题（暗黑极客 / 暖白纸感） | ✅ |
| Typst 内存公式渲染（BGRA，无系统字体扫描） | ✅ 引擎 + 异步上屏 |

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
加载            71.6 ms（Windows） / 93.4 ms（macOS）  门禁 120ms
驻留内存        86.9 MiB                                门禁 150 MiB
单次块级写回    中位数 < 1ms（1000 次随机中英文/Emoji 改写）
富文本解析      30 个混合块 < 800µs
```

写回门禁的口径说明：GitHub 共享 Runner 上单次采样出现过 8.4ms 的调度停顿
（同一份代码在 Windows 上是 0.8ms），所以测试**先预热 10 次**再取 1000 次采样的
**中位数**作为门禁，`p50 / p99 / max` 全部打印在日志里。

## 已知限制

- 单文件上限 4 GiB（块偏移用 `usize`，未做 u32 压缩）。
- 公式渲染是异步的：首次出现的公式会先显示占位胶囊，几十毫秒后替换为位图。
- 尚未实现：块内富文本的行内光标编辑（当前是整块源码编辑）、公式双击放大浮层。
