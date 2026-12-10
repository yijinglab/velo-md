//! 桌面界面：标题栏 HUD + 可折叠侧栏 + 虚拟列表画布 + 状态栏。
//!
//! 视觉规格来自 `docs/ui-reference.html`（暗黑极客 / 暖白纸感双主题）。
//! 交互核心是块级无缝切换：
//! - 点击任意块 -> 原地变为带 Indigo 描边与左侧 3px 指示条的源码卡片；
//! - 按 `Esc` 或点击其他块 -> 写回 `Rope` 并重新渲染（见 `Document::replace_block`）。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::{v_virtual_list, VirtualListScrollHandle};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::*;

use crate::document::{Document, HeadingEntry};
use crate::markdown::{self, Segment, SpanStyle};
use crate::theme::Theme;
use crate::typst_engine::{self, RenderedFormula};

/// 欢迎页三个入口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WelcomeAction {
    Open,
    New,
    Stress,
}

const TITLEBAR_HEIGHT: f32 = 38.0;
const STATUSBAR_HEIGHT: f32 = 26.0;
const SIDEBAR_WIDTH: f32 = 248.0;
const COLUMN_WIDTH: f32 = 780.0;
const ROW_HEIGHT: f32 = 24.0;
const ACTIVE_ROW_HEIGHT: f32 = 96.0;
/// 超过该块数就退回固定行高，保证 50MB 文档的加载与写回吞吐。
const DETAILED_HEIGHT_LIMIT: usize = 20_000;

pub struct EditorView {
    doc: Document,
    item_sizes: Rc<Vec<Size<Pixels>>>,
    active_block: Option<usize>,
    input: Entity<TextareaState>,
    dark: bool,
    sidebar_tab: usize,
    sidebar_open: bool,
    /// 公式哈希 -> 已渲染好的位图。
    formulas: HashMap<u64, Arc<RenderImage>>,
    /// 渲染失败的公式 -> 错误信息。**必须记住失败**，否则每帧都会重新派发，
    /// 错误公式会把 CPU 打满（这是 v1.0 修掉的一个真实 P0）。
    formula_errors: HashMap<u64, String>,
    /// 正在后台渲染的公式哈希，避免重复派发。
    pending: HashSet<u64>,
    /// 视口代际：可见范围一变就自增，用于丢弃过期的公式渲染结果。
    epoch: u64,
    /// 上一次渲染的可见块范围。
    last_visible: (usize, usize),
    /// 是否停在欢迎页。
    welcome: bool,
    /// 根节点焦点句柄，用于承接全局快捷键。
    focus_handle: FocusHandle,
    /// 虚拟列表滚动句柄，供大纲跳转与搜索结果定位使用。
    scroll_handle: VirtualListScrollHandle,
    /// 标题大纲（打开文档时扫一次）。
    headings: Vec<HeadingEntry>,
    /// 全文搜索输入框。
    search_input: Entity<TextareaState>,
    /// 搜索条是否展开。
    search_open: bool,
    /// 命中块索引（去重后）。
    matches: Vec<usize>,
    /// 当前定位到第几个命中。
    match_cursor: usize,
    /// 上一次的查询串，用于判断是否需要重跑搜索。
    last_query: String,
}

impl EditorView {
    pub fn new(doc: Option<Document>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let welcome = doc.is_none();
        let doc = doc.unwrap_or_else(|| Document::from_bytes(b"\n\n"));
        let input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("编辑当前块，按 Esc 写回"));
        let search_input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("全文搜索…"));
        let focus_handle = cx.focus_handle();

        let mut view = Self {
            doc,
            item_sizes: Rc::new(Vec::new()),
            active_block: None,
            input,
            dark: true,
            sidebar_tab: 0,
            sidebar_open: true,
            formulas: HashMap::new(),
            formula_errors: HashMap::new(),
            pending: HashSet::new(),
            epoch: 0,
            last_visible: (usize::MAX, usize::MAX),
            welcome,
            focus_handle,
            scroll_handle: VirtualListScrollHandle::new(),
            headings: Vec::new(),
            search_input,
            search_open: false,
            matches: Vec::new(),
            match_cursor: 0,
            last_query: String::new(),
        };
        let headings = view.doc.headings(512);
        view.headings = headings;
        view.rebuild_sizes();
        view
    }

    // ------------------------------------------------------------ 文件操作

    /// 打开文件选择器并加载。
    fn open_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = rfd::FileDialog::new()
            .add_filter("Markdown", &["md", "markdown", "txt"])
            .pick_file();
        let Some(path) = picked else {
            return;
        };
        match Document::open(&path) {
            Ok(doc) => self.replace_document(doc, window, cx),
            Err(err) => eprintln!("[velo-md] 打开失败: {err}"),
        }
    }

    /// 用新文档替换当前文档，并重置所有派生状态。
    fn replace_document(&mut self, doc: Document, window: &mut Window, cx: &mut Context<Self>) {
        self.doc = doc;
        self.active_block = None;
        self.welcome = false;
        self.formulas.clear();
        self.formula_errors.clear();
        self.pending.clear();
        self.epoch = 0;
        self.last_visible = (usize::MAX, usize::MAX);
        let headings = self.doc.headings(512);
        self.headings = headings;
        self.rebuild_sizes();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 新建空白文稿。
    fn new_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
    }

    /// 生成并加载 50MB 压测文档（内置体验）。
    fn load_stress(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = std::env::temp_dir().join("velo-md-50mb-stress.md");
        if let Err(err) = crate::stress_gen::generate(&path) {
            eprintln!("[velo-md] 生成压测文档失败: {err}");
            return;
        }
        match Document::open(&path) {
            Ok(doc) => self.replace_document(doc, window, cx),
            Err(err) => eprintln!("[velo-md] 打开压测文档失败: {err}"),
        }
    }

    /// 保存：有路径直接原子写回，没有路径走另存为。
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 先落盘当前正在编辑的块，否则会丢掉未提交的改动。
        self.commit_active_block(cx);
        if self.doc.path().is_none() {
            self.save_as(window, cx);
            return;
        }
        if let Err(err) = self.doc.save() {
            eprintln!("[velo-md] 保存失败: {err}");
        }
        cx.notify();
    }

    /// 另存为。
    fn save_as(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.commit_active_block(cx);
        let picked = rfd::FileDialog::new()
            .add_filter("Markdown", &["md", "markdown"])
            .set_file_name("untitled.md")
            .save_file();
        let Some(path) = picked else {
            return;
        };
        if let Err(err) = self.doc.save_as(&path) {
            eprintln!("[velo-md] 另存为失败: {err}");
        }
        cx.notify();
    }

    /// 全文搜索：整篇 Rope 转成字节串后用 `memmem` 扫，命中偏移二分定位到块。
    ///
    /// 50MB 文档一次 `to_string()` + 扫描在百毫秒量级，属于可接受的交互延迟；
    /// 命中块去重后最多保留 5000 条，避免极端输入把内存撑爆。
    fn run_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().to_string();
        self.last_query = query.clone();
        let (hits, _total, _ms) = self.doc.search_blocks(&query, 5000);
        self.matches = hits;
        self.match_cursor = 0;
    }

    /// 跳到第 `n` 个命中（环绕）。
    fn goto_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len() as isize;
        let next = ((self.match_cursor as isize + delta) % len + len) % len;
        self.match_cursor = next as usize;
        let block = self.matches[self.match_cursor];
        self.scroll_handle.scroll_to_item(block, ScrollStrategy::Center);
        cx.notify();
    }

    fn search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let total = self.matches.len();
        let current = if total == 0 { 0 } else { self.match_cursor + 1 };

        div()
            .h(px(36.0))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .bg(rgb(t.bg_sidebar))
            .child(
                div()
                    .flex_1()
                    .child(Textarea::new(&self.search_input).h(px(28.0))),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!("{current} / {total} matches")),
            )
            .child(self.nav_button("↑", -1, t, cx))
            .child(self.nav_button("↓", 1, t, cx))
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
            .text_size(px(11.0))
            .text_color(rgb(t.text_secondary))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.goto_match(delta, cx);
            }))
            .child(label)
    }

    /// 历史操作后刷新派生状态（大纲、行高、画布）。
    fn refresh_after_history(&mut self, cx: &mut Context<Self>) {
        self.active_block = None;
        let headings = self.doc.headings(512);
        self.headings = headings;
        self.rebuild_sizes();
        cx.notify();
    }

    /// 全局快捷键。
    fn handle_shortcut(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = ev.keystroke.key.as_str();

        // Esc 关搜索条（无修饰键，必须放在 cmd 判断之前）。
        if key == "escape" && self.search_open {
            self.search_open = false;
            cx.notify();
            return;
        }

        let m = &ev.keystroke.modifiers;
        // macOS 用 Cmd（platform），Windows/Linux 用 Ctrl。
        let cmd = m.control || m.platform;
        if !cmd {
            return;
        }

        match (key, m.shift) {
            ("s", false) => self.save(window, cx),
            ("s", true) => self.save_as(window, cx),
            ("o", _) => self.open_dialog(window, cx),
            ("n", _) => self.new_document(window, cx),
            ("z", false) => {
                // 正在编辑块时让 Textarea 自己处理撤销，避免两套历史打架。
                if self.active_block.is_none() && self.doc.undo() {
                    self.refresh_after_history(cx);
                }
            }
            ("z", true) | ("y", false) => {
                if self.active_block.is_none() && self.doc.redo() {
                    self.refresh_after_history(cx);
                }
            }
            ("l", true) => {
                self.dark = !self.dark;
                cx.notify();
            }
            ("\\", _) => {
                self.sidebar_open = !self.sidebar_open;
                cx.notify();
            }
            ("f", _) => {
                self.search_open = true;
                let handle = self.search_input.read(cx).focus_handle(cx);
                handle.focus(window, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    /// 把一条公式丢到后台线程渲染，完成后回主线程更新。
    ///
    /// 后台只搬 `Vec<u8>`（`BackgroundExecutor::spawn` 要求 `Send + 'static`），
    /// `Arc<RenderImage>` 在主线程构造，避免跨线程碰 GPUI 类型。
    fn ensure_formula(
        &mut self,
        hash: u64,
        latex: String,
        display: bool,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) {
        let key = typst_engine::cache_key(hash, is_dark);
        if self.formulas.contains_key(&key)
            || self.formula_errors.contains_key(&key)
            || !self.pending.insert(key)
        {
            return;
        }

        // `background_executor()` 返回的是引用，必须 clone 成 owned 才能被
        // `'static` 的后台任务捕获。
        let executor = cx.background_executor().clone();
        let epoch = self.epoch;
        cx.spawn(async move |this, cx| {
            let rendered = executor
                .spawn(async move {
                    typst_engine::render_formula(&latex, display, 1.0, is_dark)
                })
                .await;

            this.update(cx, |this, cx| {
                this.pending.remove(&key);
                // 视口代际已前进 -> 这条公式早已滚出屏幕，丢弃结果，
                // 避免快速滚屏时一堆陈旧编译抢当前可见屏的 CPU。
                if this.epoch != epoch {
                    return;
                }
                match rendered {
                    Ok(formula) => {
                        if let Some(image) = to_render_image(&formula) {
                            this.formulas.insert(key, image);
                        }
                    }
                    // 记住失败：否则下一帧会再次派发，错误公式直接打满 CPU。
                    Err(message) => {
                        this.formula_errors.insert(key, message);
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

    fn rebuild_sizes(&mut self) {
        let active = self.active_block;
        let count = self.doc.block_count();
        // 小文档按内容估算高度，多行代码块/列表/表格才有地方展开；
        // 超大文档仍用固定行高，避免初始化时逐块扫 50MB 把加载门禁顶穿。
        let detailed = count <= DETAILED_HEIGHT_LIMIT;

        let mut sizes = Vec::with_capacity(count);
        for i in 0..count {
            let height = if Some(i) == active {
                ACTIVE_ROW_HEIGHT
            } else if detailed {
                let block = self.doc.blocks[i];
                let slice = self.doc.rope.byte_slice(block.start..block.end);
                match slice.as_str() {
                    Some(text) => markdown::estimate_block_height(text.as_bytes()),
                    None => markdown::estimate_block_height(slice.to_string().as_bytes()),
                }
            } else {
                ROW_HEIGHT
            };
            sizes.push(Size::new(px(0.0), px(height)));
        }
        self.item_sizes = Rc::new(sizes);
    }

    fn activate_block(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_block == Some(ix) || ix >= self.doc.block_count() {
            return;
        }
        self.commit_active_block(cx);

        let text = self.doc.edit_text(ix);
        // 用 `&mut *window` 重借用，否则 `&mut Window` 会被闭包移走。
        self.input
            .update(cx, |state, cx| state.set_value(text, &mut *window, cx));

        self.active_block = Some(ix);
        self.rebuild_sizes();
        // 先取 owned 的 FocusHandle，避免 `read(cx)` 的临时借用与 `&mut App` 打架。
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    /// 写回当前激活块，保留该块原有的空行分隔符。
    fn commit_active_block(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.active_block.take() else {
            return;
        };

        let value = self.input.read(cx).value().to_string();
        let raw = self.doc.block_text(ix);
        let body = raw.trim_end_matches(&['\n', '\r'][..]);
        let separator = &raw[body.len()..];
        let new_text = if separator.is_empty() {
            format!("{value}\n\n")
        } else {
            format!("{value}{separator}")
        };

        let _ = self.doc.replace_block(ix, &new_text);
        // 写回可能改变块数（超 4096B 二次切分），行高表与大纲都要重建。
        let headings = self.doc.headings(512);
        self.headings = headings;
        self.rebuild_sizes();
        cx.notify();
    }

    // ---------------------------------------------------------------- 欢迎页

    fn welcome_button(
        &self,
        label: &'static str,
        primary: bool,
        action: WelcomeAction,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let key = match action {
            WelcomeAction::Open => 0usize,
            WelcomeAction::New => 1,
            WelcomeAction::Stress => 2,
        };
        let (bg, fg) = if primary {
            (t.accent, 0xFFFF_FFFF)
        } else {
            (t.bg_elevated, t.text_primary)
        };

        div()
            .id(("welcome-btn", key))
            .h(px(34.0))
            .px(px(16.0))
            .flex()
            .items_center()
            .rounded(px(7.0))
            .bg(rgb(bg))
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(fg))
            .cursor_pointer()
            .hover(move |s| {
                if primary {
                    s.bg(rgb(t.accent_bar))
                } else {
                    s.bg(rgb(t.bg_hover))
                }
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| match action {
                WelcomeAction::Open => this.open_dialog(window, cx),
                WelcomeAction::New => this.new_document(window, cx),
                WelcomeAction::Stress => this.load_stress(window, cx),
            }))
            .child(label)
    }

    fn welcome_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .bg(rgb(t.bg_canvas))
            .child(
                div()
                    .text_size(px(30.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(t.text_primary))
                    .child("velo-md"),
            )
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(t.text_secondary))
                    .child("Rust · GPUI · Rope · Typst"),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(t.text_muted))
                    .child("50MB / 50 万块 · 点击任意段落秒切源码 · 公式毫秒级渲染"),
            )
            .child(
                div()
                    .mt(px(22.0))
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .child(self.welcome_button(
                        "打开 Markdown 文件",
                        true,
                        WelcomeAction::Open,
                        t,
                        cx,
                    ))
                    .child(self.welcome_button(
                        "新建空白文稿",
                        false,
                        WelcomeAction::New,
                        t,
                        cx,
                    ))
                    .child(self.welcome_button(
                        "生成并加载 50MB 压测",
                        false,
                        WelcomeAction::Stress,
                        t,
                        cx,
                    )),
            )
            .child(
                div()
                    .mt(px(18.0))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_muted))
                    .child("Ctrl/Cmd+O 打开 · Ctrl/Cmd+N 新建 · Ctrl/Cmd+S 保存"),
            )
    }

    // ---------------------------------------------------------------- 标题栏

    fn bar_button(
        &self,
        label: &'static str,
        which: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("bar-btn", which))
            .h(px(22.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .rounded(px(5.0))
            .text_size(px(11.0))
            .text_color(rgb(t.text_secondary))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| match which {
                0 => this.open_dialog(window, cx),
                1 => this.save(window, cx),
                _ => this.new_document(window, cx),
            }))
            .child(label)
    }

    fn titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let stats = self.doc.stats;
        let file_label = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "未命名文稿".to_string());

        div()
            .h(px(TITLEBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .bg(rgb(t.bg_frame))
            .child(
                div()
                    .id("sidebar-toggle")
                    .h(px(22.0))
                    .w(px(24.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .text_size(px(13.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.sidebar_open = !this.sidebar_open;
                        cx.notify();
                    }))
                    .child("◧"),
            )
            .child(
                div()
                    .ml(px(4.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_primary))
                    .child("VELO-MD"),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child(file_label),
            )
            .child(if self.doc.is_dirty() {
                div()
                    .text_size(px(9.0))
                    .text_color(rgb(t.amber))
                    .child("●")
            } else {
                div()
            })
            .child(div().w(px(8.0)))
            .child(self.bar_button("打开", 0, t, cx))
            .child(self.bar_button("保存", 1, t, cx))
            .child(self.bar_button("新建", 2, t, cx))
            .child(div().flex_1())
            // 实时性能探针 HUD
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(22.0))
                    .px(px(10.0))
                    .rounded(px(11.0))
                    .bg(rgb(t.bg_elevated))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_muted))
                            .child("索引"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child(format!("{:.1}ms", stats.index_ms)),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_muted))
                            .child("Rope"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child(format!("{:.1}ms", stats.rope_ms)),
                    ),
            )
            // 主题切换
            .child(
                div()
                    .h(px(22.0))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .bg(rgb(t.bg_elevated))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(t.bg_hover)))
                    .id("theme-toggle")
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.dark = !this.dark;
                        cx.notify();
                    }))
                    .child(if self.dark { "暖白" } else { "暗黑" }),
            )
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
            .flex_1()
            .h(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .text_size(px(11.0))
            .text_color(rgb(if selected { t.text_primary } else { t.text_muted }))
            .bg(if selected {
                rgb(t.bg_elevated)
            } else {
                rgb(t.bg_sidebar)
            })
            .cursor_pointer()
            .id(("tab", index))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.sidebar_tab = index;
                cx.notify();
            }))
            .child(label)
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let tab = self.sidebar_tab;

        let mut list = div().flex().flex_col().gap(px(2.0)).px(px(10.0)).pt(px(8.0));
        if tab == 0 {
            if self.headings.is_empty() {
                list = list.child(
                    div()
                        .px(px(4.0))
                        .py(px(8.0))
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_muted))
                        .child("（文档里还没有 # 标题）"),
                );
            }
            for (n, heading) in self.headings.iter().enumerate().take(200) {
                let indent = f32::from(heading.level.saturating_sub(1)) * 10.0;
                let block = heading.block;
                let title = truncate(&heading.title, 26);
                list = list.child(
                    div()
                        .id(("toc", n))
                        .h(px(22.0))
                        .pl(px(indent))
                        .flex()
                        .items_center()
                        .rounded(px(4.0))
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_secondary))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                            this.scroll_handle
                                .scroll_to_item(block, ScrollStrategy::Top);
                            this.active_block = None;
                            cx.notify();
                        }))
                        .child(title),
                );
            }
        } else {
            let stats = self.doc.stats;
            let hard = self.doc.hard_splits.iter().filter(|h| **h).count();
            for (k, v) in [
                ("文件大小", format!("{:.2} MiB", stats.file_bytes as f64 / 1048576.0)),
                ("块数", format!("{}", self.doc.block_count())),
                ("硬切块", format!("{hard}")),
                ("mmap", format!("{:.1} ms", stats.mmap_ms)),
                ("索引", format!("{:.1} ms", stats.index_ms)),
                ("Rope", format!("{:.1} ms", stats.rope_ms)),
                ("总加载", format!("{:.1} ms", stats.total_ms)),
            ] {
                list = list.child(
                    div()
                        .h(px(22.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .child(div().text_color(rgb(t.text_muted)).child(k))
                        .child(div().text_color(rgb(t.text_primary)).child(v)),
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
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_hover))
                    .child(self.tab_button("大纲", 0, t, cx))
                    .child(self.tab_button("压测", 1, t, cx)),
            )
            .child(list)
            .child(div().flex_1())
            .child(
                div()
                    .m(px(10.0))
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(rgb(t.bg_elevated))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child("ARCHITECTURE"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_primary))
                            .child("gpui_component::v_virtual_list"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_primary))
                            .child("Entity<TextareaState>"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.accent_bar))
                            .child("Rope · memchr · 4096B"),
                    ),
            )
    }

    // ------------------------------------------------------------------ 画布

    fn canvas(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let entity = cx.entity();
        let item_sizes = self.item_sizes.clone();

        div()
            .flex_1()
            .h_full()
            .bg(rgb(t.bg_canvas))
            .child(v_virtual_list(
                entity,
                "velo-md-blocks",
                item_sizes,
                move |this: &mut Self,
                      range: Range<usize>,
                      _window: &mut Window,
                      cx: &mut Context<Self>| {
                    let t = this.theme();
                    // 可见范围变化即推进代际：滚走的公式渲染结果会被丢弃。
                    let visible = (range.start, range.end);
                    if this.last_visible != visible {
                        this.last_visible = visible;
                        this.epoch = this.epoch.wrapping_add(1);
                    }
                    range
                        .map(|ix| {
                            let active = this.active_block == Some(ix);
                            let (start, end) = this
                                .doc
                                .blocks
                                .get(ix)
                                .map(|b| (b.start, b.end))
                                .unwrap_or((0, 0));

                            let inner: AnyElement = if active {
                                // 编辑态：Indigo 描边 + 左侧 3px 指示条 + 字节区间
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .w_full()
                                    .h_full()
                                    .p(px(8.0))
                                    .rounded(px(8.0))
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
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.0))
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.accent_bar))
                                                    .child(format!(
                                                        "#{ix} · bytes {start}..{end}"
                                                    )),
                                            )
                                            .child(
                                                Textarea::new(&this.input)
                                                    .h(px(ACTIVE_ROW_HEIGHT - 44.0)),
                                            ),
                                    )
                                    .on_key_down(cx.listener(
                                        |this, ev: &KeyDownEvent, _window, cx| {
                                            if ev.keystroke.key == "escape" {
                                                this.commit_active_block(cx);
                                            }
                                        },
                                    ))
                                    .into_any_element()
                            } else {
                                // 预览态：只解析视口内可见块，Markdown 控制符全部隐藏
                                let segments = markdown::parse_block(&this.doc.block_text(ix));
                                let mut row = div()
                                    .h_full()
                                    .w_full()
                                    .px(px(10.0))
                                    .flex()
                                    .items_center()
                                    .overflow_hidden()
                                    .rounded(px(6.0))
                                    .hover(|s| s.bg(rgb(t.bg_hover)))
                                    .cursor_pointer()
                                    .id(("row", ix))
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, window, cx| {
                                            this.activate_block(ix, window, cx);
                                        },
                                    ));
                                for seg in &segments {
                                    let element = match seg {
                                        Segment::Math {
                                            hash,
                                            latex,
                                            display,
                                        } => {
                                            let is_dark = this.dark;
                                            this.ensure_formula(
                                                *hash,
                                                latex.clone(),
                                                *display,
                                                is_dark,
                                                cx,
                                            );
                                            let key = typst_engine::cache_key(*hash, is_dark);
                                            render_math(
                                                this.formulas.get(&key),
                                                this.formula_errors.get(&key),
                                                latex,
                                                *display,
                                                t,
                                            )
                                        }
                                        _ => render_segment(seg, t),
                                    };
                                    row = row.child(element);
                                }
                                row.into_any_element()
                            };

                            let row_height = if active {
                                ACTIVE_ROW_HEIGHT
                            } else {
                                ROW_HEIGHT
                            };

                            div()
                                .h(px(row_height))
                                .w_full()
                                .flex()
                                .justify_center()
                                .child(div().w(px(COLUMN_WIDTH)).child(inner))
                                .into_any_element()
                        })
                        .collect::<Vec<_>>()
                },
            )
            .track_scroll(&self.scroll_handle))
    }

    // ---------------------------------------------------------------- 状态栏

    fn statusbar(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let (mode, color) = match self.active_block {
            Some(_) => ("EDIT", t.amber),
            None => ("PREVIEW", t.emerald),
        };
        let range = self
            .active_block
            .and_then(|ix| self.doc.blocks.get(ix).copied())
            .map(|b| format!("bytes {}..{}", b.start, b.end))
            .unwrap_or_else(|| "—".to_string());

        div()
            .h(px(STATUSBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .px(px(12.0))
            .bg(rgb(t.bg_frame))
            .child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(color))
                    .child(mode),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(range),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!(
                        "Block #{} / {}",
                        self.active_block.unwrap_or(0),
                        self.doc.block_count()
                    )),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!("撤销 {} 步", self.doc.history.depth())),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(if self.doc.is_dirty() { t.amber } else { t.emerald }))
                    .child(if self.doc.is_dirty() { "未保存" } else { "已保存" }),
            )
    }
}

impl Render for EditorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let sidebar_open = self.sidebar_open;

        // 查询串变了就重跑搜索（用状态比对代替订阅回调，减少同步点）。
        if self.search_open {
            let query = self.search_input.read(cx).value().to_string();
            if query != self.last_query {
                self.last_query = query;
                self.run_search(cx);
            }
        }

        // 根节点持有焦点，全局快捷键（保存/打开/撤销/主题）才能收到事件。
        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_canvas))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_shortcut(ev, window, cx);
            }));

        if self.welcome {
            return root.child(self.welcome_view(cx));
        }

        let main = if sidebar_open {
            div()
                .flex_1()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.sidebar(cx))
                .child(self.canvas(cx))
        } else {
            div()
                .flex_1()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.canvas(cx))
        };

        root.child(self.titlebar(cx))
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            .child(if self.search_open {
                self.search_bar(cx).into_any_element()
            } else {
                div().into_any_element()
            })
            .child(main)
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            .child(self.statusbar(cx))
    }
}

/// 把渲染好的 BGRA 位图包成 GPUI 可绘制的图像。
///
/// GPUI 的纹理格式本身就是 BGRA；`RgbaImage` 在这里只当字节容器用，
/// **不要再做 R/B 交换**，否则会得到红蓝互换的「阿凡达蓝」。
fn to_render_image(formula: &RenderedFormula) -> Option<Arc<RenderImage>> {
    let buffer =
        image::RgbaImage::from_raw(formula.width, formula.height, formula.bgra.clone())?;
    Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

/// 渲染一个公式片段：已渲染好就上屏；失败显示浅红降级胶囊；否则占位。
fn render_math(
    image: Option<&Arc<RenderImage>>,
    error: Option<&String>,
    latex: &str,
    display: bool,
    t: Theme,
) -> AnyElement {
    if let Some(image) = image {
        return img(image.clone())
            .h(px(if display { 26.0 } else { 16.0 }))
            .into_any_element();
    }
    if let Some(message) = error {
        return div()
            .px(px(6.0))
            .py(px(1.0))
            .rounded(px(4.0))
            .bg(rgb(t.danger_bg))
            .text_size(px(11.0))
            .text_color(rgb(t.danger))
            .child(format!("⚠ {latex} — {message}"))
            .into_any_element();
    }
    div()
        .px(px(5.0))
        .rounded(px(4.0))
        .bg(rgb(t.bg_math_card))
        .text_size(px(12.0))
        .text_color(rgb(t.accent_bar))
        .child(if display {
            format!("∑ {latex}")
        } else {
            format!("${latex}$")
        })
        .into_any_element()
}

/// 把一个解析片段渲染成 gpui 元素。
fn render_segment(seg: &Segment, t: Theme) -> AnyElement {
    match seg {
        Segment::Styled { text, style } => {
            let (size, weight, color, chip) = match style {
                SpanStyle::Heading(n) => (
                    13.0 + f32::from(6u8.saturating_sub(*n)) * 1.2,
                    FontWeight::BOLD,
                    t.text_primary,
                    false,
                ),
                SpanStyle::Bold => (13.0, FontWeight::BOLD, t.text_primary, false),
                SpanStyle::Italic => (13.0, FontWeight::NORMAL, t.text_secondary, false),
                SpanStyle::BoldItalic => (13.0, FontWeight::BOLD, t.text_secondary, false),
                SpanStyle::Strike => (13.0, FontWeight::NORMAL, t.text_muted, false),
                SpanStyle::Link => (13.0, FontWeight::NORMAL, t.accent_bar, false),
                SpanStyle::Quote => (13.0, FontWeight::NORMAL, t.text_secondary, false),
                SpanStyle::Code => (12.0, FontWeight::NORMAL, t.accent_bar, true),
                SpanStyle::CodeBlock => (12.0, FontWeight::NORMAL, t.text_secondary, true),
                SpanStyle::Task(done) => (
                    13.0,
                    FontWeight::NORMAL,
                    if *done { t.emerald } else { t.text_muted },
                    false,
                ),
                SpanStyle::Text => (13.0, FontWeight::NORMAL, t.text_primary, false),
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
                el = el.bg(rgb(t.bg_code_inline)).rounded(px(3.0)).px(px(3.0));
            }
            el.child(text.clone()).into_any_element()
        }
        Segment::Math {
            latex, display, ..
        } => div()
            .px(px(5.0))
            .rounded(px(4.0))
            .bg(rgb(t.bg_math_card))
            .text_size(px(12.0))
            .text_color(rgb(t.accent_bar))
            .child(if *display {
                format!("∑ {latex}")
            } else {
                format!("${latex}$")
            })
            .into_any_element(),
        // 围栏代码块：小文档下按估算行高展开完整代码。
        Segment::CodeBlock { lang, code } => {
            let label = if lang.is_empty() { "code" } else { lang.as_str() };
            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(rgb(t.bg_code_inline))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(rgb(t.accent_bar))
                        .child(format!("⟨{label}⟩")),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_secondary))
                        .child(code.clone()),
                )
                .into_any_element()
        }
        Segment::Rule => div()
            .h(px(1.0))
            .w_full()
            .bg(rgb(t.border_subtle))
            .into_any_element(),
    }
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
