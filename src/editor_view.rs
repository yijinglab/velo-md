//! 桌面界面：标题栏 120Hz 遥测 HUD + 可折叠滚动侧栏 + 多行富文本虚拟列表画布 +
//! 2x Retina 公式灯箱 + 状态栏。
//!
//! 视觉规格对齐 `docs/ui-reference.html`（暗黑极客 / 暖白纸感双主题）。
//! 交互核心是块级无缝切换：
//! - 单击任意块 -> 原地变为带 Indigo 描边与左侧 3px 指示条的自适应源码卡片；
//! - 按 `Esc`、点击「完成」或点击画布空白处 -> 局部写回 `Rope` 并即时重排；
//! - 按 `Ctrl/Cmd + Enter` -> 写回当前块并在下方无缝新建并聚焦下一块；
//! - 双击公式或点 `2x` -> 打开 2x Retina BGRA 放大检验灯箱。

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::{v_virtual_list, VirtualListScrollHandle};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::*;
use lru::LruCache;

use crate::document::{Document, HeadingEntry};
use crate::markdown::{self, InlineItem, ListMarker, RichBlock, RichNode, SpanStyle};
use crate::theme::Theme;
use crate::typst_engine::{self, RenderedFormula};

const TITLEBAR_HEIGHT: f32 = 40.0;
const STATUSBAR_HEIGHT: f32 = 27.0;
const SIDEBAR_WIDTH: f32 = 252.0;
const COLUMN_WIDTH: f32 = 780.0;
const MAX_IN_FLIGHT_FORMULAS: usize = 8;
const FORMULA_VIEW_CACHE_CAP: usize = 1024;
const FRAME_RING_LEN: usize = 240;

/// 欢迎页四个入口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WelcomeAction {
    Open,
    New,
    Showcase,
    Stress,
}

/// 当存在未保存改动时，暂存待用户确认的操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAction {
    Open,
    New,
    Showcase,
    Stress,
    GoWelcome,
}

/// 已上传/封装给 GPUI 的公式位图及其逻辑显示尺寸。
#[derive(Clone)]
struct FormulaEntry {
    image: Arc<RenderImage>,
    logical_w: f32,
    logical_h: f32,
    pixel_w: u32,
    pixel_h: u32,
}

/// 2x Retina 公式放大灯箱状态。
struct FormulaModalState {
    block_ix: usize,
    latex: String,
    scale_factor: f32,
    loading: bool,
    entry: Option<FormulaEntry>,
    error: Option<String>,
    compile_ms: Option<f64>,
    cache_hit: bool,
}

pub struct EditorView {
    doc: Document,
    /// 每块的基础预览高度（逻辑像素），与 `doc.blocks` 等长，支持 O(1) 增量更新。
    base_heights: Vec<f32>,
    /// 传给 `v_virtual_list` 的精确行高表；渲染行严格复用该高度，保证 1:1 零错位。
    item_sizes: Rc<Vec<Size<Pixels>>>,
    active_block: Option<usize>,
    /// 预览态键盘选中块（方向键上下移动 + Enter 进入编辑）。
    selected_block: Option<usize>,
    input: Entity<TextareaState>,
    dark: bool,
    sidebar_tab: usize,
    sidebar_open: bool,
    zen_mode: bool,
    help_open: bool,
    /// 视口级 RichBlock AST 缓存（按 `(block_ix, doc.revision)` 命中，滚屏零重复解析）。
    parsed_cache: LruCache<(usize, usize), Arc<RichBlock>>,
    /// 公式缓存键 -> 已构造好的 `RenderImage` 与逻辑尺寸。
    formulas: HashMap<u64, FormulaEntry>,
    /// 渲染失败的公式 -> 错误信息（防止错误公式每帧重复派发打满 CPU）。
    formula_errors: HashMap<u64, String>,
    /// 正在后台渲染的公式键集合（配合并发上限防滚屏风暴）。
    pending: HashSet<u64>,
    /// 共享可见块区间 `(start, end)`，后台线程在编译前检查块是否已大幅滚出视口。
    visible_window: Arc<(AtomicUsize, AtomicUsize)>,
    /// 最近一次公式冷渲染与 LRU 命中耗时，供顶栏 HUD 实时展示。
    last_typst_cold_ms: Option<f64>,
    last_typst_warm_ms: Option<f64>,
    /// 最近一次渲染时的窗口缩放因子（默认 1.0）。
    last_scale_factor: f32,
    /// 240 帧环形缓冲区：记录 `EditorView::render` 主线程耗时（微秒），计算实时 p99。
    frame_times_us: [u32; FRAME_RING_LEN],
    frame_cursor: usize,
    frame_samples: usize,
    /// 双击公式块检测：刚单击激活含公式块时记录 `(block_ix, latex, Instant)`。
    last_math_activate: Option<(usize, String, Instant)>,
    /// 2x Retina 公式放大灯箱。
    formula_modal: Option<FormulaModalState>,
    /// 最近点击「复制代码」的块编号与时间戳，用于短时展示「已复制 ✓」。
    copied_code_block: Option<(usize, Instant)>,
    /// 轻量状态提示（保存成功 / 已复制 / 打开失败等），替代不可见的 `eprintln!`。
    toast: Option<(String, bool, Instant)>,
    /// 脏文档保护：存在未保存改动时先提示保存/放弃/取消。
    pending_action: Option<PendingAction>,
    /// 上一次同步给操作系统的窗口标题，避免每帧重复调用系统接口。
    last_window_title: String,
    /// 是否停在欢迎页。
    welcome: bool,
    /// 根节点焦点句柄，用于承接全局快捷键与方向键导航。
    focus_handle: FocusHandle,
    /// 虚拟列表滚动句柄，供大纲跳转、压测跳行与搜索结果定位使用。
    scroll_handle: VirtualListScrollHandle,
    /// 标题大纲。
    headings: Vec<HeadingEntry>,
    /// 全文搜索输入框。
    search_input: Entity<TextareaState>,
    search_open: bool,
    matches: Vec<usize>,
    match_set: HashSet<usize>,
    match_total_hits: usize,
    search_ms: f64,
    match_cursor: usize,
    last_query: String,
}

impl EditorView {
    pub fn new(doc: Option<Document>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let welcome = doc.is_none();
        let doc = doc.unwrap_or_else(|| Document::from_bytes(b"\n\n"));
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入 Markdown 正文、代码块或 $LaTeX$ 公式（Esc 完成，Ctrl+Enter 新建下一段）")
        });
        let search_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("全文搜索（支持忽略大小写，Enter 下一处 / Esc 关闭）")
        });
        let focus_handle = cx.focus_handle();
        let ast_cap = NonZeroUsize::new(128).unwrap_or(NonZeroUsize::MIN);

        let mut view = Self {
            doc,
            base_heights: Vec::new(),
            item_sizes: Rc::new(Vec::new()),
            active_block: None,
            selected_block: None,
            input,
            dark: true,
            sidebar_tab: 0,
            sidebar_open: true,
            zen_mode: false,
            help_open: false,
            parsed_cache: LruCache::new(ast_cap),
            formulas: HashMap::new(),
            formula_errors: HashMap::new(),
            pending: HashSet::new(),
            visible_window: Arc::new((AtomicUsize::new(0), AtomicUsize::new(40))),
            last_typst_cold_ms: None,
            last_typst_warm_ms: None,
            last_scale_factor: window.scale_factor().clamp(1.0, 4.0),
            frame_times_us: [0u32; FRAME_RING_LEN],
            frame_cursor: 0,
            frame_samples: 0,
            last_math_activate: None,
            formula_modal: None,
            copied_code_block: None,
            toast: None,
            pending_action: None,
            last_window_title: String::new(),
            welcome,
            focus_handle,
            scroll_handle: VirtualListScrollHandle::new(),
            headings: Vec::new(),
            search_input,
            search_open: false,
            matches: Vec::new(),
            match_set: HashSet::new(),
            match_total_hits: 0,
            search_ms: 0.0,
            match_cursor: 0,
            last_query: String::new(),
        };
        view.headings = view.doc.headings(512);
        view.rebuild_all_heights();
        view.focus_handle.focus(window, cx);
        view
    }

    // ------------------------------------------------------------ 状态反馈与遥测

    fn show_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), is_error, Instant::now()));
    }

    fn active_toast(&self) -> Option<(&str, bool)> {
        let (msg, is_error, at) = self.toast.as_ref()?;
        if at.elapsed() < Duration::from_secs(4) {
            Some((msg.as_str(), *is_error))
        } else {
            None
        }
    }

    fn record_frame_us(&mut self, us: u32) {
        self.frame_times_us[self.frame_cursor] = us;
        self.frame_cursor = (self.frame_cursor + 1) % FRAME_RING_LEN;
        if self.frame_samples < FRAME_RING_LEN {
            self.frame_samples += 1;
        }
    }

    fn frame_p99_ms(&self) -> f64 {
        let n = self.frame_samples;
        if n == 0 {
            return 0.0;
        }
        let mut buf = [0u32; FRAME_RING_LEN];
        buf[..n].copy_from_slice(&self.frame_times_us[..n]);
        let slice = &mut buf[..n];
        slice.sort_unstable();
        let idx = ((n - 1) * 99) / 100;
        slice[idx] as f64 / 1000.0
    }

    fn sync_window_title(&mut self, window: &mut Window) {
        let desired = if self.welcome {
            "Velo-MD — High-Throughput Markdown & Typst Studio".to_owned()
        } else {
            let name = self
                .doc
                .path()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("未命名文稿.md");
            if self.doc.is_dirty() {
                format!("● {name} — Velo-MD")
            } else {
                format!("{name} — Velo-MD")
            }
        };
        if self.last_window_title != desired {
            window.set_window_title(&desired);
            self.last_window_title = desired;
        }
    }

    // ------------------------------------------------------------ 文件操作与脏保护

    /// 需要替换当前文档的操作统一走脏检查：未修改直接执行，已修改弹出顶部确认条。
    fn request_action(&mut self, action: PendingAction, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_active_block(Some(window), cx);
        if !self.welcome && self.doc.is_dirty() {
            self.pending_action = Some(action);
            cx.notify();
            return;
        }
        self.execute_action(action, window, cx);
    }

    fn execute_action(&mut self, action: PendingAction, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_action = None;
        match action {
            PendingAction::Open => self.open_dialog_now(window, cx),
            PendingAction::New => self.new_document_now(window, cx),
            PendingAction::Showcase => self.load_showcase_now(window, cx),
            PendingAction::Stress => self.load_stress_now(window, cx),
            PendingAction::GoWelcome => {
                self.welcome = true;
                self.active_block = None;
                self.formula_modal = None;
                self.help_open = false;
                self.search_open = false;
                cx.notify();
            }
        }
    }

    fn open_dialog_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = rfd::FileDialog::new()
            .add_filter("Markdown", &["md", "markdown", "txt"])
            .pick_file();
        let Some(path) = picked else {
            return;
        };
        match Document::open(&path) {
            Ok(doc) => {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("文档")
                    .to_owned();
                let ms = doc.stats.total_ms;
                let blocks = doc.block_count();
                self.replace_document(doc, window, cx);
                self.show_toast(
                    format!("已打开 {name}（{} 块 · {:.1}ms）", format_commas(blocks), ms),
                    false,
                );
            }
            Err(err) => {
                self.show_toast(format!("打开失败: {err}"), true);
                cx.notify();
            }
        }
    }

    /// 用新文档替换当前文档，并重置所有派生状态。
    fn replace_document(&mut self, doc: Document, window: &mut Window, cx: &mut Context<Self>) {
        self.doc = doc;
        self.active_block = None;
        self.selected_block = if self.doc.block_count() > 0 { Some(0) } else { None };
        self.welcome = false;
        self.formula_modal = None;
        self.pending_action = None;
        self.parsed_cache.clear();
        self.formulas.clear();
        self.formula_errors.clear();
        self.pending.clear();
        self.matches.clear();
        self.match_set.clear();
        self.match_total_hits = 0;
        self.match_cursor = 0;
        self.last_query.clear();
        self.visible_window.0.store(0, Ordering::Relaxed);
        self.visible_window.1.store(40, Ordering::Relaxed);
        self.headings = self.doc.headings(512);
        self.rebuild_all_heights();
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 新建空白文稿并立即激活第 0 块，让用户开箱就能直接打字。
    fn new_document_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
        self.activate_block(0, window, cx);
        self.show_toast("已新建空白文稿 — 直接输入 Markdown，Esc 完成渲染", false);
    }

    /// 打开内置交互功能演示文档。
    fn load_showcase_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let doc = Document::showcase_document();
        self.replace_document(doc, window, cx);
        self.show_toast("已载入交互演示文稿 — 可点击任务框、复制代码或双击公式 2x 放大", false);
    }

    /// 生成并加载 50MB 压测文档（内置体验）。
    fn load_stress_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = std::env::temp_dir().join("velo-md-50mb-stress.md");
        if let Err(err) = crate::stress_gen::generate(&path) {
            self.show_toast(format!("生成 50MB 压测文档失败: {err}"), true);
            cx.notify();
            return;
        }
        match Document::open(&path) {
            Ok(doc) => {
                let ms = doc.stats.total_ms;
                let blocks = doc.block_count();
                self.replace_document(doc, window, cx);
                self.sidebar_tab = 1;
                self.show_toast(
                    format!(
                        "50MB 压测已就绪：{} 块 · 加载 {:.1}ms（可切换右侧栏极速跳行）",
                        format_commas(blocks),
                        ms
                    ),
                    false,
                );
            }
            Err(err) => {
                self.show_toast(format!("打开压测文档失败: {err}"), true);
                cx.notify();
            }
        }
    }

    /// 保存：有路径直接原子写回，没有路径走另存为。返回是否成功落盘。
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.commit_active_block(Some(window), cx);
        if self.doc.path().is_none() {
            return self.save_as(window, cx);
        }
        match self.doc.save() {
            Ok(()) => {
                let name = self
                    .doc
                    .path()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("文档")
                    .to_owned();
                self.show_toast(format!("✓ 已原子保存至 {name}"), false);
                cx.notify();
                true
            }
            Err(err) => {
                self.show_toast(format!("保存失败: {err}"), true);
                cx.notify();
                false
            }
        }
    }

    /// 另存为。返回是否成功落盘。
    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.commit_active_block(Some(window), cx);
        let default_name = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("untitled.md");
        let picked = rfd::FileDialog::new()
            .add_filter("Markdown", &["md", "markdown"])
            .set_file_name(default_name)
            .save_file();
        let Some(path) = picked else {
            return false;
        };
        match self.doc.save_as(&path) {
            Ok(()) => {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("文档")
                    .to_owned();
                self.show_toast(format!("✓ 已另存为 {name}"), false);
                cx.notify();
                true
            }
            Err(err) => {
                self.show_toast(format!("另存为失败: {err}"), true);
                cx.notify();
                false
            }
        }
    }

    // ------------------------------------------------------------ 增量行高与 AST 缓存

    fn rebuild_all_heights(&mut self) {
        self.base_heights = self.doc.estimate_all_heights();
        let active = self.active_block;
        let mut sizes = Vec::with_capacity(self.base_heights.len());
        for (i, &base_h) in self.base_heights.iter().enumerate() {
            let h = if Some(i) == active {
                self.active_height_for(i, base_h)
            } else {
                base_h
            };
            sizes.push(Size::new(px(0.0), px(h)));
        }
        self.item_sizes = Rc::new(sizes);
    }

    fn active_height_for(&self, ix: usize, base_h: f32) -> f32 {
        let text = self.doc.edit_text(ix);
        let lines = text.lines().count().max(1);
        ((lines as f32) * 21.0 + 92.0)
            .clamp(140.0, 440.0)
            .max(base_h)
    }

    fn set_item_height(&mut self, ix: usize, height: f32) {
        let sizes = Rc::make_mut(&mut self.item_sizes);
        if let Some(slot) = sizes.get_mut(ix) {
            slot.height = px(height);
        }
    }

    /// 局部更新被编辑/插入/删除区间的行高表，避免在 50 万块文档上全表重算。
    fn splice_heights(&mut self, ix: usize, old_count: usize, new_count: usize) {
        let mut new_base = Vec::with_capacity(new_count);
        let mut new_sizes = Vec::with_capacity(new_count);
        for k in 0..new_count {
            let h = self.doc.estimate_single_height(ix + k);
            new_base.push(h);
            new_sizes.push(Size::new(px(0.0), px(h)));
        }
        let end = (ix + old_count).min(self.base_heights.len());
        self.base_heights.splice(ix..end, new_base);
        let sizes = Rc::make_mut(&mut self.item_sizes);
        let size_end = (ix + old_count).min(sizes.len());
        sizes.splice(ix..size_end, new_sizes);
    }

    /// 获取或解析单块的 RichBlock（按 `(ix, revision)` 走视口级 128 项 LRU 缓存）。
    fn rich_block_for(&mut self, ix: usize) -> Arc<RichBlock> {
        let key = (ix, self.doc.revision);
        if let Some(cached) = self.parsed_cache.get(&key) {
            return cached.clone();
        }
        let text = self.doc.block_text(ix);
        let parsed = Arc::new(markdown::parse_rich_block(&text));
        self.parsed_cache.put(key, parsed.clone());
        parsed
    }

    // ------------------------------------------------------------ 块级编辑与操作

    fn activate_block(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.doc.block_count() {
            return;
        }
        if self.active_block == Some(ix) {
            return;
        }
        self.commit_active_block(None, cx);
        if ix >= self.doc.block_count() {
            return;
        }

        let text = self.doc.edit_text(ix);
        // 若该块含公式，记录激活瞬间，用于识别用户对公式块的快速双击 -> 2x 灯箱。
        self.last_math_activate = first_latex_in_text(&text).map(|latex| (ix, latex, Instant::now()));

        let base_h = self.base_heights.get(ix).copied().unwrap_or(38.0);
        let lines = text.lines().count().max(1);
        let active_h = ((lines as f32) * 21.0 + 92.0)
            .clamp(140.0, 440.0)
            .max(base_h);

        // 用 `&mut *window` 重借用，避免 `&mut Window` 被闭包移走。
        self.input
            .update(cx, |state, cx| state.set_value(text, &mut *window, cx));

        self.active_block = Some(ix);
        self.selected_block = Some(ix);
        self.set_item_height(ix, active_h);

        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    /// 写回当前激活块，保留该块原有的空行分隔符；完成后按需恢复根节点焦点。
    fn commit_active_block(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) -> Option<usize> {
        let ix = self.active_block.take()?;

        let value = self.input.read(cx).value().to_string();
        let raw = self.doc.block_text(ix);
        let body = raw.trim_end_matches(&['\n', '\r'][..]);
        let separator = &raw[body.len()..];
        let new_text = if separator.is_empty() {
            format!("{value}\n\n")
        } else {
            format!("{value}{separator}")
        };

        let old_has_hash = raw.contains('#');
        let new_has_hash = new_text.contains('#');

        if let Some(edit) = self.doc.replace_block(ix, &new_text) {
            self.splice_heights(ix, 1, edit.new_blocks);
            self.parsed_cache.clear();
            if old_has_hash || new_has_hash {
                self.headings = self.doc.headings(512);
            } else if edit.new_blocks != 1 {
                let delta = edit.new_blocks as isize - 1;
                for h in &mut self.headings {
                    if h.block > ix {
                        h.block = h.block.saturating_add_signed(delta);
                    }
                }
            }
            // 若提交后的块包含公式，尝试同步测一次 LRU 命中耗时，实时反馈到顶栏 HUD。
            if let Some(latex) = first_latex_in_text(&new_text) {
                let display = new_text.contains("$$");
                if let Some(hit) = typst_engine::lookup_cached(
                    &latex,
                    display,
                    self.last_scale_factor,
                    self.dark,
                ) {
                    self.last_typst_warm_ms = Some(hit.compile_ms);
                }
            }
            let landed = if edit.new_blocks == 0 {
                ix.saturating_sub(1)
            } else {
                ix + edit.new_blocks - 1
            };
            self.selected_block = Some(landed.min(self.doc.block_count().saturating_sub(1)));
        } else {
            // 极端兜底：恢复旧高度。
            let h = self.base_heights.get(ix).copied().unwrap_or(38.0);
            self.set_item_height(ix, h);
        }

        if let Some(w) = window {
            self.focus_handle.focus(w, cx);
        }
        cx.notify();
        Some(ix)
    }

    /// 在 `after` 之后插入新段落块并立即进入编辑态。
    fn insert_and_edit_after(
        &mut self,
        after: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let base_anchor = if self.active_block.is_some() {
            self.commit_active_block(None, cx).or(after)
        } else {
            after
        };
        let new_ix = self.doc.insert_block_after(base_anchor, "");
        self.splice_heights(new_ix, 0, 1);
        self.parsed_cache.clear();
        for h in &mut self.headings {
            if h.block >= new_ix {
                h.block += 1;
            }
        }
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
        self.activate_block(new_ix, window, cx);
    }

    /// 删除当前激活块（支持 `Ctrl+Z` 完整撤销）。
    fn delete_active_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.active_block.take() else {
            return;
        };
        let had_hash = self.doc.block_text(ix).contains('#');
        let before_count = self.doc.block_count();
        if let Some(edit) = self.doc.delete_block(ix) {
            if before_count <= 1 {
                self.splice_heights(0, 1, edit.new_blocks);
            } else {
                self.splice_heights(ix, 1, edit.new_blocks);
            }
            self.parsed_cache.clear();
            if had_hash {
                self.headings = self.doc.headings(512);
            } else if before_count > 1 {
                self.headings.retain(|h| h.block != ix);
                for h in &mut self.headings {
                    if h.block > ix {
                        h.block -= 1;
                    }
                }
            }
            self.selected_block = Some(ix.min(self.doc.block_count().saturating_sub(1)));
            self.show_toast("已删除段落块（按 Ctrl/Cmd+Z 可撤销）", false);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 直接点击任务复选框切换 `- [ ]` / `- [x]`，不打断预览流。
    fn toggle_task(&mut self, ix: usize, ordinal: usize, cx: &mut Context<Self>) {
        if self.doc.toggle_task_in_block(ix, ordinal) {
            self.parsed_cache.clear();
            let h = self.doc.estimate_single_height(ix);
            if let Some(slot) = self.base_heights.get_mut(ix) {
                *slot = h;
            }
            self.set_item_height(ix, h);
            cx.notify();
        }
    }

    /// 历史操作（撤销 / 重做）后刷新派生状态。
    fn refresh_after_history(&mut self, cx: &mut Context<Self>) {
        self.active_block = None;
        self.parsed_cache.clear();
        self.headings = self.doc.headings(512);
        self.rebuild_all_heights();
        cx.notify();
    }

    // ------------------------------------------------------------ 搜索与导航

    fn run_search(&mut self, query: &str) {
        self.last_query = query.to_owned();
        let (hits, total, ms) = self.doc.search_blocks(query, 5_000);
        self.match_set = hits.iter().copied().collect();
        self.matches = hits;
        self.match_total_hits = total;
        self.search_ms = ms;
        self.match_cursor = 0;
        if let Some(&first_block) = self.matches.first() {
            self.selected_block = Some(first_block);
            self.scroll_handle
                .scroll_to_item(first_block, ScrollStrategy::Center);
        }
    }

    fn goto_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len() as isize;
        let next = ((self.match_cursor as isize + delta) % len + len) % len;
        self.match_cursor = next as usize;
        let block = self.matches[self.match_cursor];
        self.selected_block = Some(block);
        self.scroll_handle
            .scroll_to_item(block, ScrollStrategy::Center);
        cx.notify();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = false;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn jump_to_block(&mut self, block: usize, strategy: ScrollStrategy, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.doc.block_count();
        if count == 0 {
            return;
        }
        self.commit_active_block(None, cx);
        let target = block.min(count - 1);
        self.selected_block = Some(target);
        self.scroll_handle.scroll_to_item(target, strategy);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    // ------------------------------------------------------------ 全局快捷键

    fn handle_shortcut(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = ev.keystroke.key.as_str();
        let m = &ev.keystroke.modifiers;
        let cmd = m.control || m.platform;

        // 1) 浮层优先响应 Esc。
        if key == "escape" {
            if self.formula_modal.is_some() {
                self.formula_modal = None;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.help_open {
                self.help_open = false;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.pending_action.is_some() {
                self.pending_action = None;
                cx.notify();
                return;
            }
            if self.search_open {
                self.close_search(window, cx);
                return;
            }
            if self.active_block.is_some() {
                self.commit_active_block(Some(window), cx);
                return;
            }
        }

        if key == "f1" {
            self.help_open = !self.help_open;
            cx.notify();
            return;
        }

        // 2) 组合快捷键（macOS Cmd / Windows+Linux Ctrl）。
        if cmd {
            match (key, m.shift) {
                ("s", false) => {
                    if !self.welcome {
                        self.save(window, cx);
                    }
                }
                ("s", true) => {
                    if !self.welcome {
                        self.save_as(window, cx);
                    }
                }
                ("o", _) => self.request_action(PendingAction::Open, window, cx),
                ("n", _) => self.request_action(PendingAction::New, window, cx),
                ("z", false) => {
                    if !self.welcome && self.active_block.is_none() && self.doc.undo() {
                        self.refresh_after_history(cx);
                        self.show_toast("已撤销上一步修改", false);
                    }
                }
                ("z", true) | ("y", false) => {
                    if !self.welcome && self.active_block.is_none() && self.doc.redo() {
                        self.refresh_after_history(cx);
                        self.show_toast("已重做修改", false);
                    }
                }
                ("l", true) => {
                    self.dark = !self.dark;
                    cx.notify();
                }
                ("e", true) => {
                    if !self.welcome {
                        self.zen_mode = !self.zen_mode;
                        cx.notify();
                    }
                }
                ("\\", _) => {
                    if !self.welcome {
                        self.zen_mode = false;
                        self.sidebar_open = !self.sidebar_open;
                        cx.notify();
                    }
                }
                ("f", _) => {
                    if !self.welcome {
                        self.search_open = true;
                        let handle = self.search_input.read(cx).focus_handle(cx);
                        handle.focus(window, cx);
                        cx.notify();
                    }
                }
                ("enter", _) => {
                    if !self.welcome {
                        let anchor = self.active_block.or(self.selected_block);
                        self.insert_and_edit_after(anchor, window, cx);
                    }
                }
                _ => {}
            }
            return;
        }

        // 3) 预览态方向键选块 + Enter 快速编辑。
        if !self.welcome
            && self.active_block.is_none()
            && !self.search_open
            && self.formula_modal.is_none()
            && !self.help_open
        {
            let count = self.doc.block_count();
            if count == 0 {
                return;
            }
            match key {
                "down" => {
                    let next = self
                        .selected_block
                        .map(|i| (i + 1).min(count - 1))
                        .unwrap_or(0);
                    self.selected_block = Some(next);
                    self.scroll_handle
                        .scroll_to_item(next, ScrollStrategy::Center);
                    cx.notify();
                }
                "up" => {
                    let prev = self
                        .selected_block
                        .map(|i| i.saturating_sub(1))
                        .unwrap_or(0);
                    self.selected_block = Some(prev);
                    self.scroll_handle
                        .scroll_to_item(prev, ScrollStrategy::Center);
                    cx.notify();
                }
                "enter" => {
                    let target = self.selected_block.unwrap_or(0).min(count - 1);
                    self.activate_block(target, window, cx);
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------ 公式异步引擎与 2x 灯箱

    /// 同步查缓存 -> 未命中则按并发上限异步派发到 `background_executor`。
    fn ensure_formula(
        &mut self,
        block_ix: usize,
        latex: String,
        display: bool,
        scale_factor: f32,
        is_dark: bool,
        standalone_display: bool,
        cx: &mut Context<Self>,
    ) {
        let key = typst_engine::formula_key(&latex, display, scale_factor, is_dark);
        if self.formulas.contains_key(&key)
            || self.formula_errors.contains_key(&key)
            || self.pending.contains(&key)
        {
            return;
        }

        // 1) 同步快路径：直接命中全局 LRU，零占位符闪烁。
        if let Some(hit) = typst_engine::lookup_cached(&latex, display, scale_factor, is_dark) {
            if let Some(entry) = to_formula_entry(&hit, scale_factor, display) {
                self.last_typst_warm_ms = Some(hit.compile_ms);
                self.insert_formula_entry(key, entry.clone());
                if standalone_display {
                    self.maybe_expand_math_block_height(block_ix, entry.logical_h);
                }
                return;
            }
        }

        // 2) 并发上限保护，防止快速拖拽滚动条时打爆后台线程池。
        if self.pending.len() >= MAX_IN_FLIGHT_FORMULAS {
            return;
        }
        self.pending.insert(key);

        let executor = cx.background_executor().clone();
        let visible_window = self.visible_window.clone();
        cx.spawn(async move |this, cx| {
            let rendered = executor
                .spawn(async move {
                    // 滚屏代际保护：开编前检查块是否已滚出当前视口太远。
                    let v_start = visible_window.0.load(Ordering::Relaxed);
                    let v_end = visible_window.1.load(Ordering::Relaxed);
                    let near_viewport = block_ix >= v_start.saturating_sub(24)
                        && block_ix <= v_end.saturating_add(24);
                    if !near_viewport {
                        return None;
                    }
                    Some(typst_engine::render_formula(
                        &latex,
                        display,
                        scale_factor,
                        is_dark,
                    ))
                })
                .await;

            this.update(cx, |this, cx| {
                this.pending.remove(&key);
                match rendered {
                    Some(Ok(formula)) => {
                        if formula.cache_hit {
                            this.last_typst_warm_ms = Some(formula.compile_ms);
                        } else {
                            this.last_typst_cold_ms = Some(formula.compile_ms);
                        }
                        if let Some(entry) = to_formula_entry(&formula, scale_factor, display) {
                            let lh = entry.logical_h;
                            this.insert_formula_entry(key, entry);
                            if standalone_display && this.active_block != Some(block_ix) {
                                this.maybe_expand_math_block_height(block_ix, lh);
                            }
                        }
                        cx.notify();
                    }
                    Some(Err(message)) => {
                        this.formula_errors.insert(key, message);
                        cx.notify();
                    }
                    // 已滚出视口被主动跳过：若空出了并发槽位，触发重绘让当前视口公式接棒。
                    None => {
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn insert_formula_entry(&mut self, key: u64, entry: FormulaEntry) {
        if self.formulas.len() >= FORMULA_VIEW_CACHE_CAP {
            self.formulas.clear();
        }
        self.formulas.insert(key, entry);
    }

    /// 块级矩阵公式渲染完成后，若实际高度大于估算值，动态调高该块行高避免裁切。
    fn maybe_expand_math_block_height(&mut self, block_ix: usize, logical_h: f32) {
        let needed = (logical_h + 44.0).clamp(84.0, 440.0);
        if let Some(base_h) = self.base_heights.get_mut(block_ix) {
            if needed > *base_h + 4.0 {
                *base_h = needed;
                self.set_item_height(block_ix, needed);
            }
        }
    }

    /// 打开 2x Retina BGRA 公式放大灯箱：按 `scale_factor * 2.0`（即 4x 物理超采样）光栅化。
    fn open_formula_modal(
        &mut self,
        block_ix: usize,
        latex: String,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        let modal_scale = (scale_factor * 2.0).clamp(2.0, 8.0);
        let is_dark = self.dark;

        // 先尝试同步查缓存，命中则 0 延迟首帧呈现 2x 大图。
        if let Some(hit) = typst_engine::lookup_cached(&latex, true, modal_scale, is_dark) {
            if let Some(entry) = to_modal_formula_entry(&hit, modal_scale) {
                self.last_typst_warm_ms = Some(hit.compile_ms);
                self.formula_modal = Some(FormulaModalState {
                    block_ix,
                    latex,
                    scale_factor,
                    loading: false,
                    entry: Some(entry),
                    error: None,
                    compile_ms: Some(hit.compile_ms),
                    cache_hit: true,
                });
                cx.notify();
                return;
            }
        }

        self.formula_modal = Some(FormulaModalState {
            block_ix,
            latex: latex.clone(),
            scale_factor,
            loading: true,
            entry: None,
            error: None,
            compile_ms: None,
            cache_hit: false,
        });
        cx.notify();

        let executor = cx.background_executor().clone();
        let target_latex = latex.clone();
        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    typst_engine::render_formula(&latex, true, modal_scale, is_dark)
                })
                .await;

            this.update(cx, |this, cx| {
                let Some(modal) = this.formula_modal.as_mut() else {
                    return;
                };
                if modal.latex != target_latex {
                    return;
                }
                modal.loading = false;
                match res {
                    Ok(formula) => {
                        modal.compile_ms = Some(formula.compile_ms);
                        modal.cache_hit = formula.cache_hit;
                        if formula.cache_hit {
                            this.last_typst_warm_ms = Some(formula.compile_ms);
                        } else {
                            this.last_typst_cold_ms = Some(formula.compile_ms);
                        }
                        modal.entry = to_modal_formula_entry(&formula, modal_scale);
                    }
                    Err(err) => {
                        modal.error = Some(err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn theme(&self) -> Theme {
        if self.dark {
            Theme::dark()
        } else {
            Theme::light()
        }
    }

    // ---------------------------------------------------------------- 欢迎页

    fn welcome_card(
        &self,
        badge: &'static str,
        title: &'static str,
        desc: &'static str,
        primary: bool,
        action: WelcomeAction,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let key = match action {
            WelcomeAction::Open => 0usize,
            WelcomeAction::New => 1,
            WelcomeAction::Showcase => 2,
            WelcomeAction::Stress => 3,
        };
        let (bg, border, title_fg, desc_fg) = if primary {
            (t.accent, t.accent_bar, 0xFFFF_FFFF, 0xE0E7_FF)
        } else {
            (t.bg_elevated, t.border_subtle, t.text_primary, t.text_muted)
        };

        div()
            .id(("welcome-btn", key))
            .w(px(210.0))
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(bg))
            .cursor_pointer()
            .hover(move |s| {
                if primary {
                    s.bg(rgb(t.accent_bar))
                } else {
                    s.bg(rgb(t.bg_hover))
                }
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| match action {
                WelcomeAction::Open => this.open_dialog_now(window, cx),
                WelcomeAction::New => this.new_document_now(window, cx),
                WelcomeAction::Showcase => this.load_showcase_now(window, cx),
                WelcomeAction::Stress => this.load_stress_now(window, cx),
            }))
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if primary { 0xE0E7_FF } else { t.accent_bar }))
                    .child(badge),
            )
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(title_fg))
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(desc_fg))
                    .child(desc),
            )
    }

    fn welcome_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_canvas))
            // 顶部极简主题栏
            .child(
                div()
                    .h(px(TITLEBAR_HEIGHT))
                    .w_full()
                    .px(px(16.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .bg(rgb(t.bg_frame))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.accent))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .child("V"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child("Velo-MD"),
                            ),
                    )
                    .child(
                        div()
                            .id("welcome-theme-toggle")
                            .h(px(24.0))
                            .px(px(10.0))
                            .flex()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_secondary))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.dark = !this.dark;
                                cx.notify();
                            }))
                            .child(if self.dark { "☀ 暖白纸感" } else { "☾ 暗黑极客" }),
                    ),
            )
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            // 主视觉启动台
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(10.0))
                    .px(px(24.0))
                    .child(
                        div()
                            .w(px(52.0))
                            .h(px(52.0))
                            .rounded(px(14.0))
                            .bg(rgb(t.accent))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(26.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xFFFF_FFFF))
                            .child("V"),
                    )
                    .child(
                        div()
                            .mt(px(4.0))
                            .text_size(px(30.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Velo-MD"),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(rgb(t.text_secondary))
                            .child("Rust · GPUI · Ropey · Typst — 50MB 级流式 Markdown 与公式创作工作台"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .mt(px(2.0))
                            .child(pill_badge("50MB 秒开 < 100ms", t.emerald, t.emerald_soft_bg))
                            .child(pill_badge("120Hz 虚拟滚动", t.accent_bar, t.accent_soft_bg))
                            .child(pill_badge("BGRA8 2x Typst 公式", t.amber, t.amber_soft_bg)),
                    )
                    .child(
                        div()
                            .mt(px(22.0))
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .justify_center()
                            .gap(px(12.0))
                            .child(self.welcome_card(
                                "CTRL+O",
                                "打开 Markdown 文稿",
                                "零拷贝 mmap 加载本地 .md / .txt",
                                true,
                                WelcomeAction::Open,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "CTRL+N",
                                "新建空白文稿",
                                "立即聚焦编辑块，支持实时公式",
                                false,
                                WelcomeAction::New,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "SHOWCASE",
                                "打开交互演示文稿",
                                "体验表格、任务框、代码复制与 2x 公式",
                                false,
                                WelcomeAction::Showcase,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "BENCHMARK",
                                "50MB 极限压测",
                                "生成 50 万段 + 5000 矩阵 + 5MB Base64",
                                false,
                                WelcomeAction::Stress,
                                t,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .mt(px(24.0))
                            .px(px(16.0))
                            .py(px(10.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .justify_center()
                            .gap(px(16.0))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_muted))
                            .child("单击段落 → 源码卡片")
                            .child("Esc → 写回重排")
                            .child("Ctrl+Enter → 下方插块")
                            .child("双击公式 → 2x Retina 放大")
                            .child("Ctrl+F → 全文搜索")
                            .child("Ctrl+Shift+E → 专注模式"),
                    ),
            )
    }

    // ---------------------------------------------------------------- 标题栏与 HUD

    fn bar_button(
        &self,
        label: &'static str,
        which: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("bar-btn", which))
            .h(px(24.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .rounded(px(5.0))
            .text_size(px(11.5))
            .text_color(rgb(t.text_secondary))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| match which {
                0 => this.request_action(PendingAction::Open, window, cx),
                1 => {
                    let _ = this.save(window, cx);
                }
                2 => {
                    let _ = this.save_as(window, cx);
                }
                3 => this.request_action(PendingAction::New, window, cx),
                4 => {
                    let anchor = this.active_block.or(this.selected_block);
                    this.insert_and_edit_after(anchor, window, cx);
                }
                5 => {
                    this.search_open = !this.search_open;
                    if this.search_open {
                        let handle = this.search_input.read(cx).focus_handle(cx);
                        handle.focus(window, cx);
                    } else {
                        this.focus_handle.focus(window, cx);
                    }
                    cx.notify();
                }
                _ => this.request_action(PendingAction::GoWelcome, window, cx),
            }))
            .child(label)
    }

    fn telemetry_hud(&self, t: Theme) -> impl IntoElement {
        let open_ms = self.doc.stats.total_ms;
        let p99 = self.frame_p99_ms();
        let p99_ok = p99 < 4.5;
        let typst_text = match (self.last_typst_cold_ms, self.last_typst_warm_ms) {
            (Some(c), Some(w)) => format!("Cold {c:.1}ms · LRU {w:.2}ms"),
            (Some(c), None) => format!("Cold {c:.1}ms"),
            (None, Some(w)) => format!("LRU {w:.2}ms"),
            (None, None) => "Ready".to_owned(),
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(25.0))
            .px(px(11.0))
            .rounded(px(12.5))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .bg(rgb(t.bg_canvas))
            .child(
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded(px(3.0))
                    .bg(rgb(t.emerald)),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child("Open"),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.emerald))
                    .child(format!("{open_ms:.1}ms")),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child("p99"),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if p99_ok { t.text_primary } else { t.amber }))
                    .child(format!("{p99:.2}ms")),
            )
            .child(
                div()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(rgb(if p99_ok {
                        t.emerald_soft_bg
                    } else {
                        t.amber_soft_bg
                    }))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if p99_ok { t.emerald } else { t.amber }))
                    .child("120Hz"),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child("Typst"),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.accent_bar))
                    .child(typst_text),
            )
    }

    fn titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let file_label = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "未命名文稿.md".to_string());

        div()
            .h(px(TITLEBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(12.0))
            .bg(rgb(t.bg_frame))
            .child(
                div()
                    .id("sidebar-toggle")
                    .h(px(24.0))
                    .w(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .text_size(px(13.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.zen_mode = false;
                        this.sidebar_open = !this.sidebar_open;
                        cx.notify();
                    }))
                    .child("◧"),
            )
            .child(
                div()
                    .id("brand-home")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(4.0))
                    .py(px(2.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                        this.request_action(PendingAction::GoWelcome, window, cx);
                    }))
                    .child(
                        div()
                            .w(px(19.0))
                            .h(px(19.0))
                            .rounded(px(5.0))
                            .bg(rgb(t.accent))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xFFFF_FFFF))
                            .child("V"),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Velo-MD"),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child("/"),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(t.text_primary))
                    .child(truncate(&file_label, 24)),
            )
            .child(if self.doc.is_dirty() {
                div()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(rgb(t.amber_soft_bg))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.amber))
                    .child("● 未保存")
            } else {
                div()
            })
            .child(div().w(px(6.0)))
            .child(self.bar_button("打开", 0, t, cx))
            .child(self.bar_button("新建", 3, t, cx))
            .child(self.bar_button("保存", 1, t, cx))
            .child(self.bar_button("另存为", 2, t, cx))
            .child(self.bar_button("+ 插块", 4, t, cx))
            .child(self.bar_button("搜索", 5, t, cx))
            .child(div().flex_1())
            .child(if self.zen_mode {
                div().into_any_element()
            } else {
                self.telemetry_hud(t).into_any_element()
            })
            .child(div().w(px(4.0)))
            // Zen 专注模式
            .child(
                div()
                    .id("zen-toggle")
                    .h(px(24.0))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(if self.zen_mode {
                        t.accent
                    } else {
                        t.border_hairline
                    }))
                    .bg(rgb(if self.zen_mode {
                        t.accent_soft_bg
                    } else {
                        t.bg_elevated
                    }))
                    .text_size(px(11.0))
                    .text_color(rgb(if self.zen_mode {
                        t.accent_bar
                    } else {
                        t.text_secondary
                    }))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.zen_mode = !this.zen_mode;
                        cx.notify();
                    }))
                    .child(if self.zen_mode { "退出专注" } else { "专注" }),
            )
            // 快捷键帮助
            .child(
                div()
                    .id("help-toggle")
                    .h(px(24.0))
                    .w(px(24.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(if self.help_open {
                        t.accent
                    } else {
                        t.border_hairline
                    }))
                    .bg(rgb(t.bg_elevated))
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.help_open = !this.help_open;
                        cx.notify();
                    }))
                    .child("?"),
            )
            // 主题切换
            .child(
                div()
                    .id("theme-toggle")
                    .h(px(24.0))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_elevated))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.dark = !this.dark;
                        cx.notify();
                    }))
                    .child(if self.dark { "☀ 暖白" } else { "☾ 暗黑" }),
            )
    }

    // ---------------------------------------------------------------- 脏文档确认条与搜索条

    fn dirty_confirm_bar(&self, action: PendingAction, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        div()
            .h(px(36.0))
            .w_full()
            .px(px(14.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .bg(rgb(t.amber_soft_bg))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.amber))
                    .child("⚠ 当前文稿存在未保存的修改，是否先原子保存？"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .id("dirty-save-continue")
                    .h(px(24.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .rounded(px(5.0))
                    .bg(rgb(t.accent))
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xFFFF_FFFF))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                        if this.save(window, cx) {
                            this.execute_action(action, window, cx);
                        }
                    }))
                    .child("保存并继续"),
            )
            .child(
                div()
                    .id("dirty-discard-continue")
                    .h(px(24.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .rounded(px(5.0))
                    .bg(rgb(t.danger_bg))
                    .text_size(px(11.0))
                    .text_color(rgb(t.danger))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                        this.execute_action(action, window, cx);
                    }))
                    .child("放弃修改"),
            )
            .child(
                div()
                    .id("dirty-cancel")
                    .h(px(24.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .rounded(px(5.0))
                    .bg(rgb(t.bg_elevated))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.pending_action = None;
                        cx.notify();
                    }))
                    .child("取消"),
            )
    }

    fn search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let total_blocks = self.matches.len();
        let current = if total_blocks == 0 {
            0
        } else {
            self.match_cursor + 1
        };
        let summary = if self.last_query.is_empty() {
            "输入关键词搜索（忽略大小写）".to_owned()
        } else if total_blocks == 0 {
            format!("0 命中 · {:.1}ms", self.search_ms)
        } else {
            format!(
                "{current} / {total_blocks} 块 · {} 处 · {:.1}ms",
                format_commas(self.match_total_hits),
                self.search_ms
            )
        };

        div()
            .h(px(38.0))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .bg(rgb(t.bg_sidebar))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                if key == "escape" {
                    this.close_search(window, cx);
                } else if key == "enter" {
                    let delta = if ev.keystroke.modifiers.shift { -1 } else { 1 };
                    this.goto_match(delta, cx);
                }
            }))
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.accent_bar))
                    .child("搜索"),
            )
            .child(
                div()
                    .flex_1()
                    .child(Textarea::new(&self.search_input).h(px(28.0))),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(summary),
            )
            .child(self.nav_button("↑", -1, t, cx))
            .child(self.nav_button("↓", 1, t, cx))
            .child(
                div()
                    .id("search-close")
                    .w(px(22.0))
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_muted))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                        this.close_search(window, cx);
                    }))
                    .child("✕"),
            )
    }

    fn nav_button(
        &self,
        label: &'static str,
        delta: isize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let which = usize::from(delta > 0);
        div()
            .id(("search-nav", which))
            .w(px(22.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .text_size(px(11.0))
            .text_color(rgb(t.text_secondary))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.goto_match(delta, cx);
            }))
            .child(label)
    }

    // ------------------------------------------------------------------ 侧栏

    fn tab_button(
        &self,
        label: &'static str,
        index: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.sidebar_tab == index;
        div()
            .id(("tab", index))
            .flex_1()
            .h(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .text_size(px(11.0))
            .font_weight(if selected {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(rgb(if selected {
                t.text_primary
            } else {
                t.text_muted
            }))
            .bg(rgb(if selected {
                t.bg_elevated
            } else {
                t.bg_frame
            }))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.sidebar_tab = index;
                cx.notify();
            }))
            .child(label)
    }

    fn jump_card(
        &self,
        id_num: usize,
        title: String,
        subtitle: &'static str,
        block: usize,
        accent_color: u32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("jump-card", id_num))
            .p(px(8.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .bg(rgb(t.bg_canvas))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                this.jump_to_block(block, ScrollStrategy::Top, window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_size(px(10.5))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(accent_color))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_color(rgb(t.text_muted))
                            .child(format!("#{}", format_commas(block))),
                    ),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_secondary))
                    .child(subtitle),
            )
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let tab = self.sidebar_tab;
        let block_count = self.doc.block_count();

        let mut list = div()
            .id("sidebar-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .px(px(10.0))
            .pb(px(10.0));

        if tab == 0 {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(3.0))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_muted))
                    .child(format!("DOCUMENT OUTLINE ({})", self.headings.len())),
            );
            if self.headings.is_empty() {
                list = list.child(
                    div()
                        .px(px(6.0))
                        .py(px(10.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_canvas))
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_muted))
                        .child("当前文档没有 # 标题，可在「跳行与指标」中按比例快速定位。"),
                );
            }
            for (n, heading) in self.headings.iter().enumerate().take(256) {
                let indent = 6.0 + f32::from(heading.level.saturating_sub(1)) * 10.0;
                let block = heading.block;
                let title = truncate(&heading.title, 22);
                let is_h1 = heading.level == 1;
                let is_current = self.selected_block == Some(block);
                list = list.child(
                    div()
                        .id(("toc", n))
                        .h(px(25.0))
                        .pl(px(indent))
                        .pr(px(6.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .rounded(px(5.0))
                        .bg(rgb(if is_current {
                            t.accent_soft_bg
                        } else {
                            t.bg_sidebar
                        }))
                        .text_size(px(if is_h1 { 12.0 } else { 11.5 }))
                        .font_weight(if is_h1 {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(rgb(if is_current {
                            t.accent_bar
                        } else if is_h1 {
                            t.text_primary
                        } else {
                            t.text_secondary
                        }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            this.jump_to_block(block, ScrollStrategy::Top, window, cx);
                        }))
                        .child(title)
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(rgb(t.text_muted))
                                .child(format!("#{block}")),
                        ),
                );
            }
        } else {
            let stats = self.doc.stats;
            let hard = self.doc.hard_splits.iter().filter(|h| **h).count();
            let last = block_count.saturating_sub(1);

            list = list
                .child(
                    div()
                        .px(px(2.0))
                        .py(px(3.0))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child("VIRTUALLIST INSTANT SEEK"),
                )
                .child(self.jump_card(
                    0,
                    "文档头部 · 0%".to_owned(),
                    "秒达首块概览区",
                    0,
                    t.accent_bar,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    1,
                    "四分之一 · 25%".to_owned(),
                    "快速跳至前中段",
                    last / 4,
                    t.emerald,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    2,
                    "文档中段 · 50%".to_owned(),
                    "检验大文档中段零卡顿编辑",
                    last / 2,
                    t.accent_bar,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    3,
                    "文档尾部 · 100%".to_owned(),
                    "零延迟触底",
                    last,
                    t.emerald,
                    t,
                    cx,
                ));

            if let Some(first_hard) = self.doc.first_hard_split_block() {
                list = list.child(self.jump_card(
                    4,
                    "⚡ 4096B 硬切区".to_owned(),
                    "直达首个超长无换行切块",
                    first_hard,
                    t.amber,
                    t,
                    cx,
                ));
            }

            list = list.child(
                div()
                    .mt(px(8.0))
                    .px(px(2.0))
                    .py(px(3.0))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_muted))
                    .child("ENGINE TELEMETRY"),
            );

            let size_str = if stats.file_bytes >= 1024 * 1024 {
                format!("{:.2} MiB", stats.file_bytes as f64 / 1048576.0)
            } else {
                format!("{:.1} KiB", stats.file_bytes as f64 / 1024.0)
            };
            for (k, v) in [
                ("文件大小", size_str),
                ("段落块数", format_commas(block_count)),
                ("4096B 硬切", format_commas(hard)),
                ("大纲标题", format_commas(self.headings.len())),
                ("mmap / 索引", format!("{:.1} / {:.1} ms", stats.mmap_ms, stats.index_ms)),
                ("Rope 构建", format!("{:.1} ms", stats.rope_ms)),
                ("总加载耗时", format!("{:.1} ms", stats.total_ms)),
                (
                    "公式 LRU 池",
                    format!("{} / 1024", typst_engine::cached_count()),
                ),
            ] {
                list = list.child(
                    div()
                        .h(px(22.0))
                        .px(px(4.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .child(div().text_color(rgb(t.text_muted)).child(k))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child(v),
                        ),
                );
            }
        }

        div()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_sidebar))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(3.0))
                    .p(px(3.0))
                    .m(px(10.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_frame))
                    .child(self.tab_button("文档大纲", 0, t, cx))
                    .child(self.tab_button("跳行与指标", 1, t, cx)),
            )
            .child(list)
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            // 底部架构规格卡片
            .child(
                div()
                    .p(px(10.0))
                    .bg(rgb(t.bg_frame))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(spec_kv("Rope Chunks", format_commas(block_count), t.text_primary, t))
                    .child(spec_kv("Hard Cap", "4,096 Bytes".to_owned(), t.amber, t))
                    .child(spec_kv("FontBook", "OnceLock Static".to_owned(), t.emerald, t))
                    .child(spec_kv(
                        "Pixel Format",
                        format!("BGRA8 · {:.1}x", self.last_scale_factor * 2.0),
                        t.accent_bar,
                        t,
                    )),
            )
    }

    // ------------------------------------------------------------------ 画布与多行富文本渲染

    fn canvas(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let entity = cx.entity();
        let item_sizes = self.item_sizes.clone();

        div()
            .id("canvas-backdrop")
            .flex_1()
            .h_full()
            .bg(rgb(t.bg_canvas))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                // 点击 780px 栏宽之外的画布留白区 -> 立即提交当前激活块。
                if this.active_block.is_some() {
                    this.commit_active_block(Some(window), cx);
                }
            }))
            .child(
                v_virtual_list(
                    entity,
                    "velo-md-blocks",
                    item_sizes,
                    move |this: &mut Self,
                          range: Range<usize>,
                          window: &mut Window,
                          cx: &mut Context<Self>| {
                        let t = this.theme();
                        let scale_factor = window.scale_factor().clamp(1.0, 4.0);
                        this.last_scale_factor = scale_factor;
                        this.visible_window.0.store(range.start, Ordering::Relaxed);
                        this.visible_window.1.store(range.end, Ordering::Relaxed);

                        let current_match_block = this.matches.get(this.match_cursor).copied();

                        range
                            .map(|ix| {
                                let active = this.active_block == Some(ix);
                                let row_height = this
                                    .item_sizes
                                    .get(ix)
                                    .map(|s| s.height)
                                    .unwrap_or(px(38.0));

                                let inner: AnyElement = if active {
                                    this.render_active_block(ix, t, cx)
                                } else {
                                    this.render_preview_block(
                                        ix,
                                        scale_factor,
                                        current_match_block,
                                        t,
                                        cx,
                                    )
                                };

                                div()
                                    .h(row_height)
                                    .w_full()
                                    .flex()
                                    .justify_center()
                                    .px(px(16.0))
                                    .child(
                                        div()
                                            .w(px(COLUMN_WIDTH))
                                            .max_w_full()
                                            .h_full()
                                            .child(inner),
                                    )
                                    .into_any_element()
                            })
                            .collect::<Vec<_>>()
                    },
                )
                .track_scroll(&self.scroll_handle),
            )
    }

    /// 渲染激活态源码编辑卡片：自适应高度 + Indigo 指示条 + 快捷动作按钮。
    fn render_active_block(
        &self,
        ix: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (start, end) = self
            .doc
            .blocks
            .get(ix)
            .map(|b| (b.start, b.end))
            .unwrap_or((0, 0));
        let byte_len = end.saturating_sub(start);
        let base_h = self.base_heights.get(ix).copied().unwrap_or(140.0);
        let textarea_h = (self.active_height_for(ix, base_h) - 56.0).max(76.0);

        div()
            .id(("active-card", ix))
            .w_full()
            .h_full()
            .py(px(4.0))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                // 识别对公式块的快速双击：刚单击进入编辑态 < 340ms 内再次点击 -> 切到 2x 灯箱。
                if let Some((math_ix, latex, at)) = this.last_math_activate.clone() {
                    if math_ix == ix
                        && (ev.click_count() >= 2 || at.elapsed() < Duration::from_millis(340))
                    {
                        this.last_math_activate = None;
                        let sf = window.scale_factor().clamp(1.0, 4.0);
                        this.commit_active_block(Some(window), cx);
                        this.open_formula_modal(ix, latex, sf, cx);
                    }
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let cmd = ev.keystroke.modifiers.control || ev.keystroke.modifiers.platform;
                if key == "escape" {
                    this.commit_active_block(Some(window), cx);
                } else if key == "enter" && cmd {
                    let committed = this.commit_active_block(None, cx);
                    this.insert_and_edit_after(committed, window, cx);
                }
            }))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .p(px(10.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .bg(rgb(t.bg_active_block))
                    .child(
                        div()
                            .w(px(3.0))
                            .h_full()
                            .rounded(px(2.0))
                            .bg(rgb(t.accent_bar)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            // 卡片顶栏：块坐标 + 操作按钮
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.accent))
                                                    .text_size(px(9.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xFFFF_FFFF))
                                                    .child(format!("RAW · #{}", format_commas(ix))),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(rgb(t.text_muted))
                                                    .child(format!(
                                                        "bytes {}..{} ({}B)",
                                                        format_commas(start),
                                                        format_commas(end),
                                                        format_commas(byte_len)
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .id(("active-insert", ix))
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.bg_elevated))
                                                    .border_1()
                                                    .border_color(rgb(t.border_hairline))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_secondary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            let committed =
                                                                this.commit_active_block(None, cx);
                                                            this.insert_and_edit_after(
                                                                committed, window, cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("+ 下方插块"),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-delete", ix))
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.danger_bg))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.danger))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.delete_active_block(window, cx);
                                                        },
                                                    ))
                                                    .child("删除"),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-done", ix))
                                                    .px(px(8.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.accent_soft_bg))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.accent_bar))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.commit_active_block(
                                                                Some(window),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("完成 (Esc)"),
                                            ),
                                    ),
                            )
                            // 原生多行输入区（承接 Windows/macOS IME）
                            .child(Textarea::new(&self.input).h(px(textarea_h))),
                    ),
            )
            .into_any_element()
    }

    /// 渲染预览态富文本块：走视口 AST 缓存，零 Input 开销。
    fn render_preview_block(
        &mut self,
        ix: usize,
        scale_factor: f32,
        current_match_block: Option<usize>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_hard_split = self.doc.hard_splits.get(ix).copied().unwrap_or(false);
        let is_current_match = current_match_block == Some(ix);
        let is_search_hit = self.search_open && self.match_set.contains(&ix);
        let is_selected = self.selected_block == Some(ix);

        let border_color = if is_current_match {
            t.accent
        } else if is_search_hit {
            t.amber
        } else if is_selected {
            t.border_subtle
        } else {
            t.bg_canvas
        };

        let mut container = div()
            .id(("row", ix))
            .w_full()
            .h_full()
            .px(px(12.0))
            .py(px(6.0))
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(4.0))
            .overflow_hidden()
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(border_color))
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.activate_block(ix, window, cx);
            }));

        // 4096B 硬截断分块专属防崩卡片（对齐 ui-reference.html）
        if is_hard_split {
            let snippet = truncate(&self.doc.row_text(ix), 190);
            let byte_len = self.doc.blocks.get(ix).map(|b| b.len()).unwrap_or(0);
            return container
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(pill_badge(
                            "⚡ HARD CHUNK CAP (4,096B UTF-8 BOUNDARY SPLIT)",
                            t.amber,
                            t.amber_soft_bg,
                        ))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(t.text_muted))
                                .child(format!("#{} · {} B · 点击展开源码", format_commas(ix), byte_len)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_code_card))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .text_size(px(11.5))
                        .line_height(px(17.5))
                        .text_color(rgb(t.text_secondary))
                        .child(snippet),
                )
                .into_any_element();
        }

        let block = self.rich_block_for(ix);
        if block.nodes.is_empty() {
            return container
                .child(
                    div()
                        .text_size(px(13.0))
                        .italic()
                        .text_color(rgb(t.text_muted))
                        .child("空白段落 — 点击输入 Markdown 正文、代码块或 $LaTeX$ 公式…"),
                )
                .into_any_element();
        }

        let is_single_math =
            block.nodes.len() == 1 && matches!(block.nodes.first(), Some(RichNode::DisplayMath { .. }));

        for (node_idx, node) in block.nodes.iter().enumerate() {
            let el = self.render_rich_node(
                ix,
                node_idx,
                node,
                scale_factor,
                is_single_math,
                t,
                cx,
            );
            container = container.child(el);
        }

        container.into_any_element()
    }

    fn render_rich_node(
        &mut self,
        ix: usize,
        node_idx: usize,
        node: &RichNode,
        scale_factor: f32,
        is_single_math: bool,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            RichNode::Heading { level, content } => {
                let (size, line_h, color) = match *level {
                    1 => (23.0, 31.0, t.text_primary),
                    2 => (19.0, 26.0, t.text_primary),
                    3 => (16.5, 23.0, t.text_primary),
                    4 => (14.5, 21.0, t.text_primary),
                    5 => (13.5, 20.0, t.text_secondary),
                    _ => (12.5, 19.0, t.text_muted),
                };
                let mut h = div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(self.render_inline_items(
                        ix,
                        node_idx,
                        content,
                        size,
                        line_h,
                        FontWeight::BOLD,
                        color,
                        scale_factor,
                        t,
                        cx,
                    ));
                if *level <= 2 {
                    h = h.child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
                }
                h.into_any_element()
            }
            RichNode::Paragraph { content } => self
                .render_inline_items(
                    ix,
                    node_idx,
                    content,
                    14.5,
                    22.5,
                    FontWeight::NORMAL,
                    t.text_primary,
                    scale_factor,
                    t,
                    cx,
                )
                .into_any_element(),
            RichNode::Quote { lines } => {
                let mut body = div().flex_1().min_w_0().flex().flex_col().gap(px(4.0));
                for (li, line) in lines.iter().enumerate() {
                    body = body.child(self.render_inline_items(
                        ix,
                        (node_idx << 4) ^ li,
                        line,
                        13.5,
                        21.5,
                        FontWeight::NORMAL,
                        t.text_secondary,
                        scale_factor,
                        t,
                        cx,
                    ));
                }
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(t.bg_quote))
                    .child(
                        div()
                            .w(px(3.0))
                            .rounded(px(2.0))
                            .bg(rgb(t.accent_bar)),
                    )
                    .child(body)
                    .into_any_element()
            }
            RichNode::List { items } => {
                let mut col = div().w_full().flex().flex_col().gap(px(4.0));
                for (li, item) in items.iter().enumerate() {
                    let indent = f32::from(item.depth) * 18.0;
                    let marker_el: AnyElement = match item.marker {
                        ListMarker::Bullet(depth) => div()
                            .w(px(16.0))
                            .pt(px(1.0))
                            .text_size(px(13.0))
                            .text_color(rgb(t.accent_bar))
                            .child(if depth == 0 { "•" } else { "◦" })
                            .into_any_element(),
                        ListMarker::Ordered(n) => div()
                            .min_w(px(20.0))
                            .pt(px(1.0))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_muted))
                            .child(format!("{n}."))
                            .into_any_element(),
                        ListMarker::Task { checked, ordinal } => {
                            let uid = (ix << 8) ^ ordinal;
                            div()
                                .id(("task-chk", uid))
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.0))
                                .text_size(px(14.0))
                                .text_color(rgb(if checked { t.emerald } else { t.text_muted }))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_elevated)))
                                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_task(ix, ordinal, cx);
                                }))
                                .child(if checked { "☑" } else { "☐" })
                                .into_any_element()
                        }
                    };

                    let item_color = match item.marker {
                        ListMarker::Task { checked: true, .. } => t.text_muted,
                        _ => t.text_primary,
                    };
                    let content_el = self.render_inline_items(
                        ix,
                        (node_idx << 6) ^ li,
                        &item.content,
                        14.0,
                        22.0,
                        FontWeight::NORMAL,
                        item_color,
                        scale_factor,
                        t,
                        cx,
                    );
                    col = col.child(
                        div()
                            .w_full()
                            .pl(px(indent))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(6.0))
                            .child(marker_el)
                            .child(div().flex_1().min_w_0().child(content_el)),
                    );
                }
                col.into_any_element()
            }
            RichNode::CodeBlock { lang, code } => {
                let label = if lang.is_empty() { "plain" } else { lang.as_str() };
                let line_count = code.lines().count().max(1);
                let is_copied = self
                    .copied_code_block
                    .is_some_and(|(b, at)| b == ix && at.elapsed() < Duration::from_secs(2));
                let copy_payload = code.clone();
                let copy_uid = (ix << 4) ^ node_idx;

                div()
                    .w_full()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_code_card))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(28.0))
                            .px(px(10.0))
                            .bg(rgb(t.bg_code_header))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.accent_bar))
                                            .child(label.to_owned()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!("{line_count} 行")),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("copy-code", copy_uid))
                                    .h(px(20.0))
                                    .px(px(8.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.0))
                                    .bg(rgb(if is_copied {
                                        t.emerald_soft_bg
                                    } else {
                                        t.bg_elevated
                                    }))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(if is_copied {
                                        t.emerald
                                    } else {
                                        t.text_secondary
                                    }))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_payload.clone(),
                                            ));
                                            this.copied_code_block = Some((ix, Instant::now()));
                                            this.show_toast("✓ 已复制代码块到剪贴板", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child(if is_copied { "✓ 已复制" } else { "复制代码" }),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .w_full()
                            .px(px(12.0))
                            .py(px(9.0))
                            .text_size(px(12.0))
                            .line_height(px(18.5))
                            .text_color(rgb(t.text_primary))
                            .child(code.clone()),
                    )
                    .into_any_element()
            }
            RichNode::DisplayMath { latex } => {
                let is_dark = self.dark;
                self.ensure_formula(
                    ix,
                    latex.clone(),
                    true,
                    scale_factor,
                    is_dark,
                    is_single_math,
                    cx,
                );
                let key = typst_engine::formula_key(latex, true, scale_factor, is_dark);
                let entry = self.formulas.get(&key).cloned();
                let err = self.formula_errors.get(&key).cloned();
                self.render_display_math_card(
                    ix,
                    node_idx,
                    latex,
                    scale_factor,
                    entry.as_ref(),
                    err.as_ref(),
                    t,
                    cx,
                )
            }
            RichNode::Table { headers, rows } => {
                let mut tbl = div()
                    .w_full()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .overflow_hidden()
                    .flex()
                    .flex_col();

                if !headers.is_empty() {
                    let mut hrow = div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .bg(rgb(t.bg_table_header));
                    for (ci, cell) in headers.iter().enumerate() {
                        hrow = hrow.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .py(px(6.0))
                                .child(self.render_inline_items(
                                    ix,
                                    (node_idx << 8) ^ ci,
                                    cell,
                                    12.5,
                                    18.0,
                                    FontWeight::SEMIBOLD,
                                    t.text_primary,
                                    scale_factor,
                                    t,
                                    cx,
                                )),
                        );
                    }
                    tbl = tbl.child(hrow);
                }

                for (ri, row) in rows.iter().enumerate() {
                    tbl = tbl.child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
                    let row_bg = if ri % 2 == 1 {
                        t.bg_table_alt
                    } else {
                        t.bg_canvas
                    };
                    let mut rdiv = div().w_full().flex().flex_row().bg(rgb(row_bg));
                    for (ci, cell) in row.iter().enumerate() {
                        rdiv = rdiv.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .py(px(5.5))
                                .child(self.render_inline_items(
                                    ix,
                                    (node_idx << 8) ^ ((ri + 1) << 4) ^ ci,
                                    cell,
                                    12.5,
                                    18.5,
                                    FontWeight::NORMAL,
                                    t.text_secondary,
                                    scale_factor,
                                    t,
                                    cx,
                                )),
                        );
                    }
                    tbl = tbl.child(rdiv);
                }
                tbl.into_any_element()
            }
            RichNode::Rule => div()
                .w_full()
                .py(px(8.0))
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_subtle)))
                .into_any_element(),
        }
    }

    /// 渲染一段行内元素：
    /// - 无行内公式时合并为单个 `StyledText::with_highlights`，走 GPUI 原生整段自动换行；
    /// - 含行内公式时用 `flex_wrap` 混排（并将长文本按词/字边界切块，确保围绕公式平滑折行）。
    #[allow(clippy::too_many_arguments)]
    fn render_inline_items(
        &mut self,
        ix: usize,
        sub_seed: usize,
        items: &[InlineItem],
        base_size: f32,
        line_h: f32,
        base_weight: FontWeight,
        base_color: u32,
        scale_factor: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_math = items
            .iter()
            .any(|item| matches!(item, InlineItem::Math { .. }));

        if !has_math {
            let mut full_text = String::new();
            let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
            for item in items {
                if let InlineItem::Text { text, style } = item {
                    let start = full_text.len();
                    full_text.push_str(text);
                    let end = full_text.len();
                    if start < end {
                        if let Some(hl) = span_highlight(*style, base_weight, t) {
                            highlights.push((start..end, hl));
                        }
                    }
                }
            }
            let styled = if highlights.is_empty() {
                StyledText::new(full_text)
            } else {
                StyledText::new(full_text).with_highlights(highlights)
            };
            return div()
                .w_full()
                .text_size(px(base_size))
                .line_height(px(line_h))
                .font_weight(base_weight)
                .text_color(rgb(base_color))
                .child(styled)
                .into_any_element();
        }

        // 含行内公式的段落：使用 flex_wrap 混排，并切分长文本防止单块过宽撑破折行。
        let mut flow = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_y(px(3.0));

        for (item_i, item) in items.iter().enumerate() {
            match item {
                InlineItem::Text { text, style } => {
                    for chunk in split_wrap_chunks(text, 22) {
                        flow = flow.child(render_inline_text_span(
                            chunk,
                            *style,
                            base_size,
                            base_weight,
                            base_color,
                            t,
                        ));
                    }
                }
                InlineItem::Math { latex, display } => {
                    let is_dark = self.dark;
                    self.ensure_formula(
                        ix,
                        latex.clone(),
                        *display,
                        scale_factor,
                        is_dark,
                        false,
                        cx,
                    );
                    let key = typst_engine::formula_key(latex, *display, scale_factor, is_dark);
                    let entry = self.formulas.get(&key).cloned();
                    let err = self.formula_errors.get(&key).cloned();
                    let zoom_latex = latex.clone();
                    let uid = (ix << 10) ^ (sub_seed << 4) ^ item_i;

                    let math_el: AnyElement = if let Some(entry) = entry {
                        div()
                            .id(("inline-math", uid))
                            .px(px(3.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.accent_soft_bg)))
                            .on_click(cx.listener(
                                move |this, ev: &ClickEvent, window, cx| {
                                    if ev.click_count() >= 2 || ev.modifiers().shift {
                                        cx.stop_propagation();
                                        let sf = window.scale_factor().clamp(1.0, 4.0);
                                        this.open_formula_modal(ix, zoom_latex.clone(), sf, cx);
                                    }
                                },
                            ))
                            .child(
                                img(entry.image)
                                    .w(px(entry.logical_w))
                                    .h(px(entry.logical_h)),
                            )
                            .into_any_element()
                    } else if let Some(message) = err {
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(rgb(t.danger_bg))
                            .text_size(px(11.0))
                            .text_color(rgb(t.danger))
                            .child(format!("⚠ {latex} ({message})"))
                            .into_any_element()
                    } else {
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(rgb(t.bg_math_card))
                            .text_size(px(12.0))
                            .text_color(rgb(t.accent_bar))
                            .child(format!("${latex}$"))
                            .into_any_element()
                    };
                    flow = flow.child(math_el);
                }
            }
        }
        flow.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_display_math_card(
        &self,
        ix: usize,
        node_idx: usize,
        latex: &str,
        scale_factor: f32,
        entry: Option<&FormulaEntry>,
        error: Option<&String>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(message) = error {
            return div()
                .w_full()
                .p(px(12.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(t.danger))
                .bg(rgb(t.danger_bg))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.danger))
                        .child(format!("⚠ Typst / MiTeX 语法降级保护（零 Panic）— {message}")),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_primary))
                        .child(format!("$${latex}$$")),
                )
                .into_any_element();
        }

        let uid = (ix << 6) ^ node_idx;
        let zoom_latex = latex.to_owned();
        let copy_latex = latex.to_owned();

        let body: AnyElement = if let Some(entry) = entry {
            img(entry.image.clone())
                .w(px(entry.logical_w))
                .h(px(entry.logical_h))
                .into_any_element()
        } else {
            div()
                .py(px(12.0))
                .text_size(px(12.5))
                .text_color(rgb(t.accent_bar))
                .child(format!("∑ 正在编译公式… {latex}"))
                .into_any_element()
        };

        div()
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .bg(rgb(t.bg_math_card))
            .flex()
            .flex_col()
            .gap(px(4.0))
            // 卡片右上角工具胶囊：一键 2x 放大 & 复制 LaTeX
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(t.text_muted))
                            .child(if let Some(e) = entry {
                                format!(
                                    "Typst · BGRA8 · {}×{}px",
                                    e.pixel_w, e.pixel_h
                                )
                            } else {
                                "Typst Async Queue".to_owned()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id(("math-copy", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_latex.clone(),
                                            ));
                                            this.show_toast("✓ 已复制 LaTeX 源码", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child("复制"),
                            )
                            .child(
                                div()
                                    .id(("math-zoom", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.accent_soft_bg))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            this.open_formula_modal(
                                                ix,
                                                zoom_latex.clone(),
                                                scale_factor,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child("🔍 2x 放大"),
                            ),
                    ),
            )
            // 公式主体居中展示
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py(px(4.0))
                    .child(body),
            )
            .into_any_element()
    }

    // ---------------------------------------------------------------- 2x 公式灯箱与帮助浮层

    fn formula_modal_overlay(&self, modal: &FormulaModalState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let copy_latex = modal.latex.clone();
        let edit_ix = modal.block_ix;
        let timing_label = match (modal.compile_ms, modal.cache_hit) {
            (Some(ms), true) => format!("LRU Hit · {ms:.3}ms"),
            (Some(ms), false) => format!("Cold 4x · {ms:.2}ms"),
            (None, _) => "Rendering…".to_owned(),
        };
        let stage_body: AnyElement = if modal.loading {
            div()
                .text_size(px(13.0))
                .text_color(rgb(t.accent_bar))
                .child("正在以 4x 超采样光栅化高分公式…")
                .into_any_element()
        } else if let Some(err) = &modal.error {
            div()
                .p(px(12.0))
                .rounded(px(6.0))
                .bg(rgb(t.danger_bg))
                .text_size(px(12.0))
                .text_color(rgb(t.danger))
                .child(format!("渲染失败: {err}"))
                .into_any_element()
        } else if let Some(entry) = &modal.entry {
            img(entry.image.clone())
                .w(px(entry.logical_w))
                .h(px(entry.logical_h))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .id("formula-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.formula_modal = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("formula-modal-card")
                    .w(px(680.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 顶栏
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(pill_badge(
                                        "BGRA8 VERIFIED · 2x RETINA",
                                        t.emerald,
                                        t.emerald_soft_bg,
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!(
                                                "scale {:.1}x · {timing_label}",
                                                modal.scale_factor * 4.0
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("modal-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .text_size(px(13.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        |this, _ev: &ClickEvent, window, cx| {
                                            this.formula_modal = None;
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        },
                                    ))
                                    .child("✕"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 高分预览舞台
                    .child(
                        div()
                            .w_full()
                            .min_h(px(200.0))
                            .p(px(28.0))
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(stage_body),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 底栏：源码 + 管线追踪 + 动作按钮
                    .child(
                        div()
                            .p(px(14.0))
                            .bg(rgb(t.bg_sidebar))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .p(px(8.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.bg_code_card))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_primary))
                                    .child(modal.latex.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(t.text_muted))
                                            .child("mitex → typst::compile → tiny_skia → px.swap(0, 2) · 零锯齿"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .id("modal-copy-latex")
                                                    .h(px(26.0))
                                                    .px(px(10.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(5.0))
                                                    .border_1()
                                                    .border_color(rgb(t.border_subtle))
                                                    .bg(rgb(t.bg_elevated))
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_primary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, _window, cx| {
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(
                                                                    copy_latex.clone(),
                                                                ),
                                                            );
                                                            this.show_toast("✓ 已复制 LaTeX 源码", false);
                                                            cx.notify();
                                                        },
                                                    ))
                                                    .child("复制 LaTeX"),
                                            )
                                            .child(
                                                div()
                                                    .id("modal-edit-block")
                                                    .h(px(26.0))
                                                    .px(px(10.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(5.0))
                                                    .bg(rgb(t.accent))
                                                    .text_size(px(11.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xFFFF_FFFF))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, window, cx| {
                                                            this.formula_modal = None;
                                                            this.activate_block(edit_ix, window, cx);
                                                        },
                                                    ))
                                                    .child("编辑源码"),
                                            ),
                                    ),
                            ),
                    ),
            )
    }

    fn help_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let rows = [
            ("单击段落 / Enter", "进入块级源码卡片（原生承接中日韩 IME）"),
            ("Esc / 点击画布空白", "写回 Rope 并即时渲染富文本与公式"),
            ("Ctrl / Cmd + Enter", "写回当前块并在下方无缝新建并聚焦下一段"),
            ("双击公式 / 点 🔍 2x", "打开 2x Retina 高分屏 BGRA 放大灯箱"),
            ("点击任务框 ☐ / ☑", "直接原地切换任务状态（支持撤销）"),
            ("↑ / ↓ 方向键（预览态）", "上下移动选中块并平滑滚动定位"),
            ("Ctrl / Cmd + F", "打开全文搜索条（Enter 下一处，Shift+Enter 上一处）"),
            ("Ctrl / Cmd + S / Shift+S", "原子保存（.tmp → sync_all → rename）/ 另存为"),
            ("Ctrl / Cmd + Z / Shift+Z", "块级撤销 / 重做（含拆分与删除块的成组还原）"),
            ("Ctrl / Cmd + \\", "折叠或展开左侧大纲与压测跳行栏"),
            ("Ctrl / Cmd + Shift + E", "进入或退出专注阅读/写作模式（Zen Mode）"),
            ("Ctrl / Cmd + Shift + L", "一键切换暗黑极客 / 暖白纸感双主题"),
        ];

        let mut body = div().p(px(16.0)).flex().flex_col().gap(px(7.0));
        for (k, v) in rows {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(rgb(t.bg_code_inline))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.accent_bar))
                            .child(k),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(t.text_secondary))
                            .child(v),
                    ),
            );
        }

        div()
            .id("help-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.help_open = false;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("help-modal-card")
                    .w(px(540.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child("Velo-MD 快捷键与交互指南 (F1)"),
                            )
                            .child(
                                div()
                                    .id("help-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .text_size(px(13.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        |this, _ev: &ClickEvent, window, cx| {
                                            this.help_open = false;
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        },
                                    ))
                                    .child("✕"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(body),
            )
    }

    // ---------------------------------------------------------------- 状态栏

    fn statusbar(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let (mode, mode_fg, mode_bg) = match self.active_block {
            Some(ix) => (
                format!("EDITING · #{}", format_commas(ix)),
                t.accent_bar,
                t.accent_soft_bg,
            ),
            None => ("PREVIEW · 120Hz".to_owned(), t.emerald, t.emerald_soft_bg),
        };
        let focus_ix = self.active_block.or(self.selected_block).unwrap_or(0);
        let range = self
            .doc
            .blocks
            .get(focus_ix)
            .copied()
            .map(|b| {
                format!(
                    "Offset {}..{} ({}B)",
                    format_commas(b.start),
                    format_commas(b.end),
                    format_commas(b.len())
                )
            })
            .unwrap_or_else(|| "—".to_string());

        let toast_el: AnyElement = if let Some((msg, is_err)) = self.active_toast() {
            div()
                .px(px(8.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(rgb(if is_err {
                    t.danger_bg
                } else {
                    t.emerald_soft_bg
                }))
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(if is_err { t.danger } else { t.emerald }))
                .child(msg.to_owned())
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .h(px(STATUSBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .bg(rgb(t.bg_frame))
            .child(
                div()
                    .px(px(7.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(rgb(mode_bg))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(mode_fg))
                    .child(mode),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(range),
            )
            .child(toast_el)
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!(
                        "Block #{} / {}",
                        format_commas(focus_ix),
                        format_commas(self.doc.block_count())
                    )),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!("LRU {}/1024", typst_engine::cached_count())),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!("撤销 {}", self.doc.history.depth())),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(if self.doc.is_dirty() {
                        t.amber
                    } else {
                        t.emerald
                    }))
                    .child(if self.doc.is_dirty() { "未保存" } else { "已保存" }),
            )
    }
}

impl Render for EditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_t0 = Instant::now();
        self.sync_window_title(window);

        let t = self.theme();
        let show_sidebar = self.sidebar_open && !self.zen_mode;

        // 搜索框单行化：清洗 Textarea 因按 Enter 插入的换行符并自动跳转下一处命中。
        if self.search_open {
            let raw_query = self.search_input.read(cx).value().to_string();
            if raw_query.contains('\n') || raw_query.contains('\r') {
                let cleaned = raw_query.replace(['\n', '\r'], "");
                self.search_input
                    .update(cx, |s, cx| s.set_value(cleaned.clone(), &mut *window, cx));
                if cleaned != self.last_query {
                    self.run_search(&cleaned);
                } else if !self.matches.is_empty() {
                    let len = self.matches.len();
                    self.match_cursor = (self.match_cursor + 1) % len;
                    let block = self.matches[self.match_cursor];
                    self.selected_block = Some(block);
                    self.scroll_handle
                        .scroll_to_item(block, ScrollStrategy::Center);
                }
            } else if raw_query != self.last_query {
                self.run_search(&raw_query);
            }
        }

        let root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_canvas))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_shortcut(ev, window, cx);
            }));

        if self.welcome {
            let view = root.child(self.welcome_view(cx));
            self.record_frame_us(render_t0.elapsed().as_micros() as u32);
            return view;
        }

        let main = if show_sidebar {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.sidebar(cx))
                .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                .child(self.canvas(cx))
        } else {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.canvas(cx))
        };

        let mut tree = root
            .child(self.titlebar(cx))
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));

        if let Some(action) = self.pending_action {
            tree = tree
                .child(self.dirty_confirm_bar(action, cx))
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }

        if self.search_open {
            tree = tree
                .child(self.search_bar(cx))
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }

        tree = tree
            .child(main)
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            .child(self.statusbar(cx));

        if let Some(modal) = self.formula_modal.as_ref() {
            tree = tree.child(self.formula_modal_overlay(modal, cx));
        } else if self.help_open {
            tree = tree.child(self.help_modal_overlay(cx));
        }

        self.record_frame_us(render_t0.elapsed().as_micros() as u32);
        tree
    }
}

// ---------------------------------------------------------------- 纯辅助函数

fn pill_badge(label: &'static str, fg: u32, bg: u32) -> impl IntoElement {
    div()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(rgb(bg))
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(fg))
        .child(label)
}

fn spec_kv(k: &'static str, v: String, value_color: u32, t: Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .text_size(px(10.5))
        .child(div().text_color(rgb(t.text_muted)).child(k))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(value_color))
                .child(v),
        )
}

/// 将 `SpanStyle` 转为 `StyledText` 的局部 `HighlightStyle`。
fn span_highlight(style: SpanStyle, base_weight: FontWeight, t: Theme) -> Option<HighlightStyle> {
    match style {
        SpanStyle::Text | SpanStyle::Heading(_) | SpanStyle::Quote => None,
        SpanStyle::Bold => Some(HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            color: Some(rgb(t.text_primary).into()),
            ..Default::default()
        }),
        SpanStyle::Italic => Some(HighlightStyle {
            font_style: Some(FontStyle::Italic),
            color: Some(rgb(t.text_secondary).into()),
            ..Default::default()
        }),
        SpanStyle::BoldItalic => Some(HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            font_style: Some(FontStyle::Italic),
            color: Some(rgb(t.text_primary).into()),
            ..Default::default()
        }),
        SpanStyle::Strike => Some(HighlightStyle {
            color: Some(rgb(t.text_muted).into()),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(rgb(t.text_muted).into()),
            }),
            ..Default::default()
        }),
        SpanStyle::Link => Some(HighlightStyle {
            color: Some(rgb(t.accent_bar).into()),
            font_weight: Some(base_weight),
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(rgb(t.accent_bar).into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        SpanStyle::Code | SpanStyle::CodeBlock => Some(HighlightStyle {
            color: Some(rgb(t.accent_bar).into()),
            background_color: Some(rgb(t.bg_code_inline).into()),
            ..Default::default()
        }),
        SpanStyle::Task(done) => Some(HighlightStyle {
            color: Some(rgb(if done { t.emerald } else { t.text_muted }).into()),
            ..Default::default()
        }),
    }
}

/// 用于含行内公式混排时的轻量文本 span。
fn render_inline_text_span(
    text: &str,
    style: SpanStyle,
    base_size: f32,
    base_weight: FontWeight,
    base_color: u32,
    t: Theme,
) -> AnyElement {
    let (size, weight, color, chip) = match style {
        SpanStyle::Bold => (base_size, FontWeight::BOLD, t.text_primary, false),
        SpanStyle::Italic => (base_size, base_weight, t.text_secondary, false),
        SpanStyle::BoldItalic => (base_size, FontWeight::BOLD, t.text_primary, false),
        SpanStyle::Strike => (base_size, base_weight, t.text_muted, false),
        SpanStyle::Link => (base_size, base_weight, t.accent_bar, false),
        SpanStyle::Code | SpanStyle::CodeBlock => {
            ((base_size - 1.5).max(11.0), FontWeight::NORMAL, t.accent_bar, true)
        }
        SpanStyle::Task(done) => (
            base_size,
            base_weight,
            if done { t.emerald } else { t.text_muted },
            false,
        ),
        SpanStyle::Text | SpanStyle::Heading(_) | SpanStyle::Quote => {
            (base_size, base_weight, base_color, false)
        }
    };

    let mut el = div()
        .text_size(px(size))
        .font_weight(weight)
        .text_color(rgb(color));
    if matches!(style, SpanStyle::Italic | SpanStyle::BoldItalic) {
        el = el.italic();
    }
    if matches!(style, SpanStyle::Strike) {
        el = el.line_through();
    }
    if chip {
        el = el
            .bg(rgb(t.bg_code_inline))
            .rounded(px(4.0))
            .px(px(4.0))
            .py(px(0.5));
    }
    el.child(text.to_owned()).into_any_element()
}

/// 将含行内公式段落的长文本按字符边界切分为适合 `flex_wrap` 的短片段，避免不折行溢出。
fn split_wrap_chunks(text: &str, max_chars: usize) -> Vec<&str> {
    if text.chars().count() <= max_chars {
        return vec![text];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut count = 0usize;
    let mut last_space: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            last_space = Some(idx + ch.len_utf8());
        }
        count += 1;
        if count >= max_chars {
            let cut = last_space
                .filter(|&s| s > start)
                .unwrap_or(idx + ch.len_utf8());
            out.push(&text[start..cut]);
            start = cut;
            count = 0;
            last_space = None;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// 把渲染好的 BGRA 位图包成 GPUI `RenderImage`，并按 2x 超采样换算自然逻辑像素尺寸。
///
/// GPUI 的纹理格式本身就是 BGRA；`RgbaImage` 在这里只当字节容器用，
/// **不要再做 R/B 交换**，否则会得到红蓝互换的「阿凡达蓝」。
fn to_formula_entry(
    formula: &RenderedFormula,
    scale_factor: f32,
    display: bool,
) -> Option<FormulaEntry> {
    let buffer =
        image::RgbaImage::from_raw(formula.width, formula.height, formula.bgra.clone())?;
    let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
    let divisor = (scale_factor * 2.0).max(1.0);
    // 13.5pt Typst 字号 × 1.18 与 14.5px 正文视觉比例自然对齐。
    let scale_pt_to_px = if display { 1.24 } else { 1.12 };
    let mut lw = (formula.width as f32 / divisor) * scale_pt_to_px;
    let mut lh = (formula.height as f32 / divisor) * scale_pt_to_px;

    let max_w = if display { COLUMN_WIDTH - 56.0 } else { 420.0 };
    if lw > max_w && lw > 0.0 {
        let ratio = max_w / lw;
        lw *= ratio;
        lh *= ratio;
    }
    if !display && lh > 36.0 {
        let ratio = 36.0 / lh;
        lw *= ratio;
        lh *= ratio;
    }
    Some(FormulaEntry {
        image,
        logical_w: lw.max(8.0),
        logical_h: lh.max(12.0),
        pixel_w: formula.width,
        pixel_h: formula.height,
    })
}

/// 2x 放大灯箱的位图尺寸封装（放大展示并保证不超出 620×340 舞台）。
fn to_modal_formula_entry(formula: &RenderedFormula, modal_scale: f32) -> Option<FormulaEntry> {
    let buffer =
        image::RgbaImage::from_raw(formula.width, formula.height, formula.bgra.clone())?;
    let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
    let divisor = (modal_scale * 2.0).max(1.0);
    let mut lw = (formula.width as f32 / divisor) * 2.15;
    let mut lh = (formula.height as f32 / divisor) * 2.15;
    if lw > 610.0 {
        let r = 610.0 / lw;
        lw *= r;
        lh *= r;
    }
    if lh > 320.0 {
        let r = 320.0 / lh;
        lw *= r;
        lh *= r;
    }
    Some(FormulaEntry {
        image,
        logical_w: lw.max(24.0),
        logical_h: lh.max(24.0),
        pixel_w: formula.width,
        pixel_h: formula.height,
    })
}

/// 提取文本中第一条 `$$...$$` 或 `$...$` 公式源码（供双击公式块与缓存测速用）。
fn first_latex_in_text(text: &str) -> Option<String> {
    if let Some(start) = text.find("$$") {
        let after = &text[start + 2..];
        if let Some(end) = after.find("$$") {
            let body = after[..end].trim();
            if !body.is_empty() {
                return Some(body.to_owned());
            }
        }
    }
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &text[i + 1..];
            if let Some(end) = rest.find('$') {
                let body = rest[..end].trim();
                if !body.is_empty() && !body.contains('\n') {
                    return Some(body.to_owned());
                }
            }
            break;
        }
        i += 1;
    }
    None
}

/// 千分位格式化（用于大文档块号与字节数展示）。
fn format_commas(n: usize) -> String {
    if n == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::with_capacity(20);
    let mut v = n;
    while v > 0 {
        digits.push(b'0' + (v % 10) as u8);
        v /= 10;
    }
    digits.reverse();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*d as char);
    }
    out
}

/// 按字符数截断，避免把 CJK 或 Emoji 切坏。
fn truncate(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars * 3);
    for (i, ch) in text.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
