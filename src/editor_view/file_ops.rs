//! 文件读写、导入导出、剪贴板粘贴、拖放与云端图床上传。

#![allow(unused_imports)]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::{v_virtual_list, VirtualListScrollHandle};
use gpui_kit::component::input::{
    Enter, Escape, IndentInline, Input, InputState, MoveDown, MoveLeft, MoveRight, MoveUp, Paste,
    Redo, Textarea, TextareaState, Undo,
};
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::component::{Icon, IconName, Sizable};
use gpui_kit::*;
use lru::LruCache;

use crate::document::{Document, HeadingEntry};
use crate::file_io::{self, FolderEntry};
use crate::formatting::{self, BlockFormat, BlockOutcome, InlineFormat};
use crate::image_engine::{self, DecodedImage, ImageMeta, ImageQuality, ImageSource};
use crate::markdown::{self, InlineItem, ListMarker, RichBlock, RichNode, SpanStyle};
use crate::settings::{self, AppSettings, ChinaMirrorId, ImageBedProvider, UpdateChannelMode};
use crate::syntax;
use crate::theme::Theme;
use crate::typst_engine::{self, RenderedFormula};
use crate::updater::{self, DownloadProgress, UpdateCheckOutcome, VerifiedUpdateInfo};
use crate::uploader;


use super::helpers::*;
use super::*;

impl EditorView {
    pub fn new(doc: Option<Document>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let welcome = doc.is_none();
        let doc = doc.unwrap_or_else(|| Document::from_bytes(b"\n\n"));
        updater::cleanup_stale_self_update_backup();
        let app_settings = AppSettings::load();
        let initial_dark = app_settings.dark_mode;
        KitTheme::change(
            if initial_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            None,
            cx,
        );
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入 Markdown 正文、代码块或 $LaTeX$ 公式（Esc 完成，Ctrl+Enter 新建下一段）")
        });
        let search_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("全文搜索（支持忽略大小写，Enter 下一处 / Esc 关闭）")
        });
        let replace_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("替换为…")
        });
        let palette_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入命令、标题、文件名，或按 Tab 切换跨文件全文搜索…")
        });
        let table_cell_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("编辑当前单元格内容（支持行内 Markdown 与 $公式$）…")
        });
        let settings_inputs = build_settings_inputs(&app_settings, window, cx);
        let initial_bed_tab = match app_settings.image_bed_provider {
            ImageBedProvider::TencentCos => 1,
            ImageBedProvider::AliyunOss => 2,
            ImageBedProvider::CustomWeb => 3,
            _ => 0,
        };
        let focus_handle = cx.focus_handle();
        let ast_cap = NonZeroUsize::new(128).unwrap_or(NonZeroUsize::MIN);
        let img_cap = NonZeroUsize::new(IMAGE_VIEW_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);
        let mut recent_files = file_io::load_recent_files();
        if let Some(p) = doc.path() {
            file_io::push_recent_file(&mut recent_files, p);
        }

        let mut view = Self {
            app_icon: load_app_icon(),
            doc,
            base_heights: Vec::new(),
            item_sizes: Rc::new(Vec::new()),
            active_block: None,
            selected_block: None,
            input,
            dark: initial_dark,
            sidebar_tab: 1,
            sidebar_open: true,
            zen_mode: false,
            help_open: false,
            about_open: false,
            open_menu: None,
            view_mode: ViewMode::Live,
            toolbar_open: true,
            hovered_hint: None,
            workspace_folder: None,
            expanded_dirs: HashSet::new(),
            folder_entries: Vec::new(),
            recent_files,
            suggested_save_name: None,
            parsed_cache: LruCache::new(ast_cap),
            formulas: HashMap::new(),
            formula_errors: HashMap::new(),
            pending: HashSet::new(),
            images: LruCache::new(img_cap),
            image_metas: HashMap::new(),
            image_errors: HashMap::new(),
            pending_images: HashSet::new(),
            last_image_prefetch_anchor: None,
            lookahead_image_targets: Vec::new(),
            prefetch_horizon_block: Arc::new(AtomicUsize::new(40)),
            image_modal: None,
            visible_window: Arc::new((AtomicUsize::new(0), AtomicUsize::new(40))),
            last_typst_cold_ms: None,
            last_typst_warm_ms: None,
            last_scale_factor: window.scale_factor().clamp(1.0, 4.0),
            last_preview_content_w: COLUMN_WIDTH - 26.0,
            last_source_content_w: SOURCE_COLUMN_WIDTH - 24.0,
            last_split_left_w: 360.0,
            split_ratio: 0.50,
            split_divider_hovered: false,
            frame_times_us: [0u32; FRAME_RING_LEN],
            frame_cursor: 0,
            frame_samples: 0,
            last_image_paste_at: None,
            last_cross_block_nav_at: None,
            vertical_goal_x: None,
            formula_modal: None,
            copied_code_block: None,
            copied_table_block: None,
            canvas_selection: None,
            drag_select: None,
            drag_select_flag: Rc::new(Cell::new(false)),
            drag_select_gen: 0,
            source_active_flag: Rc::new(Cell::new(false)),
            suppress_click_activate_until: None,
            visible_row_bounds: Rc::new(RefCell::new(Vec::with_capacity(64))),
            current_preview_sel: None,
            preview_text_cursor: 0,
            active_history: None,
            fence_popup: None,
            dismissed_fence_key: None,
            last_key_intercept_at: None,
            toast: None,
            pending_action: None,
            file_dialog_open: false,
            allow_close_without_prompt: false,
            last_window_title: String::new(),
            welcome,
            focus_handle,
            scroll_handle: VirtualListScrollHandle::new(),
            sidebar_scroll: ScrollHandle::new(),
            scrollbar_drag: None,
            scrollbar_dragging_flag: Rc::new(Cell::new(false)),
            scrollbar_drag_gen: 0,
            scrollbar_hovered: false,
            sidebar_scrollbar_hovered: false,
            headings: Vec::new(),
            search_input,
            replace_input,
            search_open: false,
            replace_open: false,
            matches: Vec::new(),
            match_set: HashSet::new(),
            match_total_hits: 0,
            search_ms: 0.0,
            match_cursor: 0,
            last_query: String::new(),
            settings: app_settings,
            settings_open: false,
            settings_tab: 0,
            settings_bed_tab: initial_bed_tab,
            settings_inputs,
            settings_test_status: None,
            settings_test_url: None,
            settings_testing_bed: false,
            settings_cache_stats: (0, 0),
            update_state: UpdateUiState::Idle,
            update_banner_visible: false,
            update_banner_dismissed: false,
            update_check_gen: 0,
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 1,
            doc_disk_stamp: None,
            external_change_detected: false,
            autosave_gen: 0,
            autosave_last_rev: 0,
            last_autosave_at: None,
            palette_open: false,
            palette_mode: PaletteMode::All,
            palette_input,
            palette_last_query: String::new(),
            palette_items: Vec::new(),
            palette_selected: 0,
            palette_last_key_at: None,
            ws_search_gen: 0,
            ws_search_loading: false,
            ws_search_result: crate::workspace_search::WorkspaceSearchResult::default(),
            expanded_details: HashSet::new(),
            table_editor: None,
            table_cell_input,
        };
        view.refresh_disk_stamp_from_active();
        view.sync_active_tab_meta(cx);
        view.refresh_headings();
        view.rebuild_all_heights();
        view.focus_handle.focus(window, cx);
        view.start_background_file_watcher(cx);
        if view.settings.auto_check_updates {
            view.trigger_update_check(false, cx);
        }
        view
    }

    /// 刷新左侧大纲缓存。
    pub(super) fn refresh_headings(&mut self) {
        self.headings = self.doc.headings(MAX_OUTLINE_HEADINGS);
    }

    /// 在块写回/插入/删除后更新大纲：常规文档（<= 1 万块）全量重扫以杜绝索引漂移；
    /// 50MB 级超大文档在未涉及标题标记时走 O(H) 增量平移。
    pub(super) fn refresh_headings_after_edit(
        &mut self,
        ix: usize,
        old_count: usize,
        new_count: usize,
        maybe_changed: bool,
    ) {
        if self.doc.block_count() <= 10_000 || maybe_changed {
            self.refresh_headings();
            return;
        }
        let delta = new_count as isize - old_count as isize;
        if delta == 0 {
            return;
        }
        if new_count == 0 && old_count > 0 {
            self.headings.retain(|h| h.block < ix || h.block >= ix + old_count);
        }
        for h in &mut self.headings {
            if h.block >= ix + old_count {
                h.block = h.block.saturating_add_signed(delta);
            }
        }
    }

    // ------------------------------------------------------------ 状态反馈与遥测

    pub(super) fn show_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), is_error, Instant::now()));
    }

    pub(super) fn active_toast(&self) -> Option<(&str, bool)> {
        let (msg, is_error, at) = self.toast.as_ref()?;
        if at.elapsed() < Duration::from_secs(4) {
            Some((msg.as_str(), *is_error))
        } else {
            None
        }
    }

    pub(super) fn record_frame_us(&mut self, us: u32) {
        self.frame_times_us[self.frame_cursor] = us;
        self.frame_cursor = (self.frame_cursor + 1) % FRAME_RING_LEN;
        if self.frame_samples < FRAME_RING_LEN {
            self.frame_samples += 1;
        }
    }

    pub(super) fn frame_p99_ms(&self) -> f64 {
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

    /// 检测当前窗口是否存在未保存修改（涵盖已写入文档的脏修订与当前激活块内尚未按 Esc 提交的实时草稿）。
    pub(super) fn has_unsaved_changes(&self, cx: &App) -> bool {
        if self.welcome {
            return false;
        }
        if self.doc.is_dirty() {
            return true;
        }
        if let Some(ix) = self.active_block {
            if ix < self.doc.block_count() {
                let live = self.input.read(cx).value();
                let saved_body = self.doc.edit_text(ix);
                if live.as_ref() != saved_body {
                    return true;
                }
            }
        }
        false
    }

    /// 操作系统窗口关闭拦截（点击标题栏 `×`、`Alt+F4`、macOS 红点等）：
    /// - 无未保存改动（或已确认关闭）时返回 `true` 允许直接关闭；
    /// - 存在未保存改动（含激活块内尚未提交草稿）时提交草稿、弹出居中确认框并返回 `false` 阻止关闭。
    pub fn handle_window_should_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.allow_close_without_prompt {
            return true;
        }
        if !self.any_tab_unsaved(cx) {
            return true;
        }
        self.open_menu = None;
        self.commit_active_block(Some(window), cx);
        // 若当前激活页干净但其他标签页有未保存改动，先切到第一个脏标签页提示用户。
        if !self.has_unsaved_changes(cx) {
            if let Some(dirty_idx) = self
                .tabs
                .iter()
                .enumerate()
                .find(|(i, t)| *i != self.active_tab && t.dirty_cached)
                .map(|(i, _)| i)
            {
                self.switch_to_tab(dirty_idx, window, cx);
            }
        }
        self.pending_action = Some(PendingAction::CloseWindow);
        self.focus_handle.focus(window, cx);
        cx.notify();
        false
    }

    pub(super) fn sync_window_title(&mut self, window: &mut Window, cx: &App) {
        let desired = if self.welcome {
            "Velo-MD — High-Throughput Markdown & Typst Studio".to_owned()
        } else {
            let name = self
                .doc
                .path()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("未命名文稿.md");
            if self.has_unsaved_changes(cx) {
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

    // ------------------------------------------------------------ 文件操作、工作区与导入导出

    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.open_menu.is_some() {
            self.open_menu = None;
            cx.notify();
        }
    }

    /// 需要替换当前文档或关闭窗口/退出应用的操作统一走脏检查：未修改直接执行，已修改弹出居中确认弹窗。
    pub(super) fn request_action(&mut self, action: PendingAction, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        self.commit_active_block(Some(window), cx);
        // 多标签页模式下，打开/导入/新建不会覆盖当前未保存文档，直接在新标签页打开即可。
        let needs_dirty_guard = matches!(
            action,
            PendingAction::GoWelcome
                | PendingAction::CloseTab(_)
                | PendingAction::CloseWindow
                | PendingAction::QuitApp
        );
        if needs_dirty_guard && !self.welcome && self.any_tab_unsaved(cx) {
            if matches!(action, PendingAction::CloseWindow | PendingAction::QuitApp)
                && !self.has_unsaved_changes(cx)
            {
                if let Some(dirty_idx) = self
                    .tabs
                    .iter()
                    .enumerate()
                    .find(|(i, t)| *i != self.active_tab && t.dirty_cached)
                    .map(|(i, _)| i)
                {
                    self.switch_to_tab(dirty_idx, window, cx);
                }
            }
            self.pending_action = Some(action);
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        self.execute_action(action, window, cx);
    }

    pub(super) fn execute_action(&mut self, action: PendingAction, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_action = None;
        match action {
            PendingAction::Open => self.open_dialog_now(window, cx),
            PendingAction::OpenPath(path) => self.open_path_now(path, window, cx),
            PendingAction::Import => self.import_dialog_now(window, cx),
            PendingAction::New => self.new_tab(window, cx),
            PendingAction::CloseTab(idx) => self.close_tab_now(idx, window, cx),
            PendingAction::GoWelcome => {
                self.tabs.clear();
                self.active_tab = 0;
                self.doc_disk_stamp = None;
                self.external_change_detected = false;
                self.welcome = true;
                self.active_block = None;
                self.formula_modal = None;
                self.image_modal = None;
                self.help_open = false;
                self.about_open = false;
                self.search_open = false;
                self.replace_open = false;
                self.open_menu = None;
                self.clear_scrollbar_drag();
                self.clear_canvas_selection();
                cx.notify();
            }
            PendingAction::CloseWindow => {
                self.allow_close_without_prompt = true;
                if cx.windows().len() <= 1 {
                    cx.quit();
                } else {
                    window.remove_window();
                }
            }
            PendingAction::QuitApp => {
                self.allow_close_without_prompt = true;
                cx.quit();
            }
        }
    }

    /// 申请原生文件对话框互斥锁，杜绝连续点击或连按快捷键叠开多个系统对话框。
    pub(super) fn begin_file_dialog(&mut self, cx: &mut Context<Self>) -> bool {
        if self.file_dialog_open {
            return false;
        }
        self.file_dialog_open = true;
        cx.notify();
        true
    }

    pub(super) fn open_dialog_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if !self.begin_file_dialog(cx) {
            return;
        }
        let start_dir = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .or_else(|| self.workspace_folder.clone().filter(|p| p.is_dir()));
        cx.spawn_in(window, async move |this, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .set_title("打开 Markdown 文稿")
                .add_filter("Markdown & 文本", &["md", "markdown", "mdown", "mkd", "txt"]);
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.pick_file().await.map(|h| h.path().to_path_buf());
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_dialog_open = false;
                if let Some(path) = picked {
                    this.open_path_now(path, window, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn open_path_now(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if file_io::is_native_markdown_file(&path) {
            match Document::open(&path) {
                Ok(doc) => {
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("文档")
                        .to_owned();
                    let ms = doc.stats.total_ms;
                    let blocks = doc.block_count();
                    file_io::push_recent_file_in_memory(&mut self.recent_files, &path);
                    let recent_snapshot = self.recent_files.clone();
                    cx.background_executor()
                        .spawn(async move {
                            file_io::persist_recent_files(&recent_snapshot);
                        })
                        .detach();
                    self.suggested_save_name = None;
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
        } else {
            self.import_path_now(path, window, cx);
        }
    }

    /// 打开本地文件夹并在左侧「文件」页签展示目录树。
    pub(super) fn open_folder_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if !self.begin_file_dialog(cx) {
            return;
        }
        let start_dir = self.workspace_folder.clone().filter(|p| p.is_dir());
        cx.spawn_in(window, async move |this, cx| {
            let mut dialog = rfd::AsyncFileDialog::new().set_title("打开工作区文件夹");
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.pick_folder().await.map(|h| h.path().to_path_buf());
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_dialog_open = false;
                if let Some(dir) = picked {
                    this.set_workspace_folder(dir, window, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn set_workspace_folder(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let folder_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("工作区")
            .to_owned();
        self.expanded_dirs.clear();
        self.folder_entries = file_io::scan_workspace_folder(&dir, &self.expanded_dirs, 2000);
        self.workspace_folder = Some(dir);
        self.sidebar_open = true;
        self.sidebar_tab = 0;
        self.sidebar_scroll.set_offset(Point::new(px(0.0), px(0.0)));
        self.zen_mode = false;

        // 若停留在欢迎页，优先自动打开根目录首篇 Markdown，否则进入空白画布以便立刻浏览左侧文件树。
        if self.welcome {
            let first_md = self
                .folder_entries
                .iter()
                .find(|e| !e.is_dir && file_io::is_native_markdown_file(&e.path))
                .map(|e| e.path.clone());
            if let Some(md_path) = first_md {
                self.open_path_now(md_path, window, cx);
            } else {
                self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
            }
        }
        self.show_toast(
            format!(
                "已打开文件夹 {folder_name}（{} 项）",
                format_commas(self.folder_entries.len())
            ),
            false,
        );
        self.schedule_sidebar_layout_sync(cx);
        cx.notify();
    }

    pub(super) fn refresh_folder_tree(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.workspace_folder.clone() {
            self.folder_entries = file_io::scan_workspace_folder(&root, &self.expanded_dirs, 2000);
            self.schedule_sidebar_layout_sync(cx);
            cx.notify();
        }
    }

    /// 异步刷新工作区目录树（保存/另存为/粘贴落盘后后台扫描，不阻塞 120Hz 主线程）。
    pub(super) fn refresh_folder_tree_async(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace_folder.clone() else {
            return;
        };
        let expanded = self.expanded_dirs.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let root_for_cmp = root.clone();
            let entries = executor
                .spawn(async move { file_io::scan_workspace_folder(&root, &expanded, 2000) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.workspace_folder.as_ref() == Some(&root_for_cmp) {
                    this.folder_entries = entries;
                    this.schedule_sidebar_layout_sync(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn toggle_folder_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.expanded_dirs.remove(&dir) {
            self.expanded_dirs.insert(dir);
        }
        self.refresh_folder_tree(cx);
    }

    /// 新建独立桌面窗口。
    pub(super) fn new_window(&mut self, cx: &mut Context<Self>) {
        self.open_menu = None;
        crate::spawn_editor_window(None, cx);
        self.show_toast("✓ 已打开新的 Velo-MD 窗口", false);
        cx.notify();
    }

    /// 导入外部文件（HTML / CSV / TSV / LaTeX / 源码 / 纯文本）为未保存的 Markdown 文稿。
    pub(super) fn import_dialog_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if !self.begin_file_dialog(cx) {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("导入文件为 Markdown")
                .add_filter(
                    "支持导入格式 (HTML / CSV / TSV / LaTeX / 代码 / TXT)",
                    &[
                        "html", "htm", "csv", "tsv", "tex", "txt", "rs", "py", "js", "ts", "json",
                        "toml", "yaml", "yml", "c", "cpp", "go", "java", "sql", "sh",
                    ],
                )
                .pick_file()
                .await
                .map(|h| h.path().to_path_buf());
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_dialog_open = false;
                if let Some(path) = picked {
                    this.import_path_now(path, window, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn import_path_now(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match file_io::import_to_markdown(&path) {
            Ok((md, suggested)) => {
                let mut doc = Document::from_bytes(md.as_bytes());
                // 标记为未保存新文稿，确保按 Ctrl+S 走另存为 .md 而不会误覆写原导入文件。
                doc.revision = 1;
                doc.saved_revision = 0;
                self.suggested_save_name = Some(suggested.clone());
                self.replace_document(doc, window, cx);
                self.show_toast(
                    format!("✓ 已导入并转换为 Markdown（建议另存为 {suggested}）"),
                    false,
                );
            }
            Err(err) => {
                self.show_toast(format!("导入失败: {err}"), true);
                cx.notify();
            }
        }
    }

    pub(super) fn export_stem(&self) -> String {
        if let Some(stem) = self
            .doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
        {
            return stem.to_owned();
        }
        if let Some(name) = &self.suggested_save_name {
            return name.trim_end_matches(".md").to_owned();
        }
        "velo-md-document".to_owned()
    }

    pub(super) fn export_pdf_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || !self.begin_file_dialog(cx) {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let stem = self.export_stem();
        let default_name = sanitize_dialog_file_name(&format!("{stem}.pdf"), "export.pdf");
        let start_dir = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .or_else(|| self.workspace_folder.clone().filter(|p| p.is_dir()));
        let raw_bytes = self.doc.rope.to_string().into_bytes();
        let doc_path = self.doc.path().map(PathBuf::from);
        let title = stem;
        let executor = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .set_title("导出为原生矢量 PDF (Typst 引擎)")
                .add_filter("PDF 文档", &["pdf"])
                .set_file_name(default_name.as_str());
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.save_file().await.map(|h| h.path().to_path_buf());
            let Some(out_path) = picked else {
                let _ = this.update_in(cx, |this, _window, cx| {
                    this.file_dialog_open = false;
                    cx.notify();
                });
                return;
            };
            let out_name = out_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("export.pdf")
                .to_owned();
            let toast_name = out_name.clone();
            let _ = this.update_in(cx, |this, _window, cx| {
                this.file_dialog_open = false;
                this.show_toast(
                    format!("正在通过 Typst 引擎生成矢量 PDF：{toast_name}…"),
                    false,
                );
                cx.notify();
            });

            let res = executor
                .spawn(async move {
                    let mut snap = Document::from_bytes(&raw_bytes);
                    snap.path = doc_path;
                    crate::pdf_export::export_pdf(&snap, &out_path, &title)
                })
                .await;

            let _ = this.update_in(cx, |this, _window, cx| {
                match res {
                    Ok(stats) => {
                        this.show_toast(
                            format!(
                                "✓ 已导出矢量 PDF 至 {out_name}（{} 页 · {} · {:.0} ms）",
                                stats.pages,
                                format_compact_bytes(stats.bytes),
                                stats.elapsed_ms
                            ),
                            false,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("导出 PDF 失败: {err}"), true);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn export_html_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || !self.begin_file_dialog(cx) {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let stem = self.export_stem();
        let default_name = sanitize_dialog_file_name(&format!("{stem}.html"), "export.html");
        let start_dir = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .or_else(|| self.workspace_folder.clone().filter(|p| p.is_dir()));
        let raw_bytes = self.doc.rope.to_string().into_bytes();
        let doc_path = self.doc.path().map(PathBuf::from);
        let title = stem;
        let executor = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .set_title("导出为自包含 HTML（含离线 Typst 公式）")
                .add_filter("HTML 网页", &["html", "htm"])
                .set_file_name(default_name.as_str());
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.save_file().await.map(|h| h.path().to_path_buf());
            let Some(out_path) = picked else {
                let _ = this.update_in(cx, |this, _window, cx| {
                    this.file_dialog_open = false;
                    cx.notify();
                });
                return;
            };
            let name = out_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("export.html")
                .to_owned();
            let _ = this.update_in(cx, |this, _window, cx| {
                this.file_dialog_open = false;
                this.show_toast(format!("正在导出 HTML：{name}…"), false);
                cx.notify();
            });
            let res = executor
                .spawn(async move {
                    let mut snap = Document::from_bytes(&raw_bytes);
                    snap.path = doc_path;
                    file_io::export_html(&snap, &out_path, &title, false)
                })
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                match res {
                    Ok(()) => this.show_toast(format!("✓ 已导出 HTML 至 {name}"), false),
                    Err(err) => this.show_toast(format!("导出 HTML 失败: {err}"), true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn export_typst_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || !self.begin_file_dialog(cx) {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let stem = self.export_stem();
        let default_name = sanitize_dialog_file_name(&format!("{stem}.typ"), "export.typ");
        let start_dir = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .or_else(|| self.workspace_folder.clone().filter(|p| p.is_dir()));
        let raw_bytes = self.doc.rope.to_string().into_bytes();
        let doc_path = self.doc.path().map(PathBuf::from);
        let executor = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .set_title("导出为 Typst 源码")
                .add_filter("Typst 源码", &["typ"])
                .set_file_name(default_name.as_str());
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.save_file().await.map(|h| h.path().to_path_buf());
            let Some(out_path) = picked else {
                let _ = this.update_in(cx, |this, _window, cx| {
                    this.file_dialog_open = false;
                    cx.notify();
                });
                return;
            };
            let name = out_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("export.typ")
                .to_owned();
            let _ = this.update_in(cx, |this, _window, cx| {
                this.file_dialog_open = false;
                cx.notify();
            });
            let res = executor
                .spawn(async move {
                    let mut snap = Document::from_bytes(&raw_bytes);
                    snap.path = doc_path;
                    file_io::export_typst(&snap, &out_path)
                })
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                match res {
                    Ok(()) => this.show_toast(format!("✓ 已导出 Typst 源码至 {name}"), false),
                    Err(err) => this.show_toast(format!("导出 Typst 失败: {err}"), true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn export_txt_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || !self.begin_file_dialog(cx) {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let stem = self.export_stem();
        let default_name = sanitize_dialog_file_name(&format!("{stem}.txt"), "export.txt");
        let start_dir = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .or_else(|| self.workspace_folder.clone().filter(|p| p.is_dir()));
        let raw_bytes = self.doc.rope.to_string().into_bytes();
        let doc_path = self.doc.path().map(PathBuf::from);
        let executor = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .set_title("导出为纯文本")
                .add_filter("纯文本", &["txt"])
                .set_file_name(default_name.as_str());
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.save_file().await.map(|h| h.path().to_path_buf());
            let Some(out_path) = picked else {
                let _ = this.update_in(cx, |this, _window, cx| {
                    this.file_dialog_open = false;
                    cx.notify();
                });
                return;
            };
            let name = out_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("export.txt")
                .to_owned();
            let _ = this.update_in(cx, |this, _window, cx| {
                this.file_dialog_open = false;
                cx.notify();
            });
            let res = executor
                .spawn(async move {
                    let mut snap = Document::from_bytes(&raw_bytes);
                    snap.path = doc_path;
                    file_io::export_plain_text(&snap, &out_path)
                })
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                match res {
                    Ok(()) => this.show_toast(format!("✓ 已导出纯文本至 {name}"), false),
                    Err(err) => this.show_toast(format!("导出纯文本失败: {err}"), true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 生成带 A4 `@media print` 样式与离线 4x Typst 公式的打印预览页并调起系统打印 / 另存为 PDF。
    pub(super) fn print_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let title = self.export_stem();
        let preview_path = settings::effective_temp_dir().join("velo-md-print-preview.html");
        let raw_bytes = self.doc.rope.to_string().into_bytes();
        let doc_path = self.doc.path().map(PathBuf::from);
        self.show_toast("正在生成印刷级打印预览…", false);
        cx.notify();

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    let mut snap = Document::from_bytes(&raw_bytes);
                    snap.path = doc_path;
                    file_io::export_html(&snap, &preview_path, &title, true)?;
                    file_io::launch_in_system_browser(&preview_path).map_err(|e| {
                        std::io::Error::other(format!("打印预览已生成，但无法自动打开浏览器: {e}"))
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => this.show_toast(
                        "✓ 已生成印刷级打印预览并调起系统打印（支持另存为 PDF）",
                        false,
                    ),
                    Err(err) => this.show_toast(format!("生成打印预览失败: {err}"), true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 选择本地图片并插入 Markdown 图片语法（优先相对路径）。
    pub(super) fn insert_image_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || !self.begin_file_dialog(cx) {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("选择要插入的图片")
                .add_filter(
                    "图片文件",
                    &["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "tif", "tiff"],
                )
                .pick_file()
                .await
                .map(|h| h.path().to_path_buf());
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_dialog_open = false;
                let Some(img_path) = picked else {
                    cx.notify();
                    return;
                };
                let (alt, url) = file_io::format_local_image_markdown_link(
                    &img_path,
                    this.doc.path(),
                    this.workspace_folder.as_deref(),
                );
                let uploads = vec![PendingUploadItem {
                    local_markdown_url: url.clone(),
                    local_file_path: img_path,
                }];
                this.insert_pasted_images(vec![(alt, url)], None, uploads, window, cx);
            });
        })
        .detach();
    }

    /// 从剪贴板项提取所有可粘贴的图片（优先级：位图数据 -> 复制的本地图片文件 -> Data URI -> 可选单行图片路径）。
    pub(super) fn collect_pasted_images_from_item(
        &self,
        item: &ClipboardItem,
        allow_plain_path: bool,
    ) -> Result<(Vec<(String, String)>, Option<String>, Vec<PendingUploadItem>), String> {
        let doc_path = self.doc.path();
        let ws_dir = self.workspace_folder.as_deref();
        let mut images: Vec<(String, String)> = Vec::new();
        let mut uploads: Vec<PendingUploadItem> = Vec::new();
        let mut saved_dir_hint: Option<String> = None;

        // 1) 系统截图 / 浏览器「复制图像」写入的原始位图（ClipboardEntry::Image）
        for entry in item.entries() {
            if let ClipboardEntry::Image(img) = entry {
                let bytes = img.bytes();
                if bytes.is_empty() {
                    continue;
                }
                let (raw_ext, transcode_to_png) = match img.format() {
                    gpui_kit::ImageFormat::Png => ("png", false),
                    gpui_kit::ImageFormat::Jpeg => ("jpg", false),
                    gpui_kit::ImageFormat::Webp => ("webp", false),
                    gpui_kit::ImageFormat::Gif => ("gif", false),
                    gpui_kit::ImageFormat::Svg => ("svg", false),
                    gpui_kit::ImageFormat::Bmp => ("bmp", true),
                    _ => ("png", true),
                };
                let saved = file_io::save_pasted_image(
                    bytes,
                    raw_ext,
                    transcode_to_png,
                    doc_path,
                    ws_dir,
                )
                .map_err(|err| format!("保存剪贴板图片失败: {err}"))?;
                if saved_dir_hint.is_none() {
                    saved_dir_hint = saved
                        .saved_path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        .map(str::to_owned);
                }
                uploads.push(PendingUploadItem {
                    local_markdown_url: saved.markdown_url.clone(),
                    local_file_path: saved.saved_path,
                });
                images.push((saved.alt, saved.markdown_url));
            }
        }
        if !images.is_empty() {
            return Ok((images, saved_dir_hint, uploads));
        }

        // 2) 资源管理器 / Finder 复制的本地图片文件（ClipboardEntry::ExternalPaths）
        for entry in item.entries() {
            if let ClipboardEntry::ExternalPaths(ext_paths) = entry {
                for path in ext_paths.paths() {
                    if path.is_file() && file_io::is_supported_image_file(path) {
                        let (alt, url) =
                            file_io::format_local_image_markdown_link(path, doc_path, ws_dir);
                        uploads.push(PendingUploadItem {
                            local_markdown_url: url.clone(),
                            local_file_path: path.clone(),
                        });
                        images.push((alt, url));
                    }
                }
            }
        }
        if !images.is_empty() {
            return Ok((images, None, uploads));
        }

        // 3) 内联 `data:image/...;base64,...` 文本直接落盘为本地图片文件，避免超长 Base64 污染正文
        if let Some(text) = item.text() {
            let trimmed = text.trim();
            if let Some((ext, bytes)) = image_engine::parse_data_uri_image(trimmed) {
                let transcode = matches!(ext, "bmp" | "tiff");
                let saved =
                    file_io::save_pasted_image(&bytes, ext, transcode, doc_path, ws_dir)
                        .map_err(|err| format!("保存 Data URI 图片失败: {err}"))?;
                let hint = saved
                    .saved_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
                let upload = PendingUploadItem {
                    local_markdown_url: saved.markdown_url.clone(),
                    local_file_path: saved.saved_path,
                };
                return Ok((vec![(saved.alt, saved.markdown_url)], hint, vec![upload]));
            }

            // 4) 仅在预览态 / 显式粘贴图片时，识别剪贴板里的单行本地图片路径
            if allow_plain_path
                && !trimmed.is_empty()
                && !trimmed.contains('\n')
                && !trimmed.contains('\r')
            {
                let unquoted = unquote_local_image_path(trimmed);
                let candidate = PathBuf::from(unquoted);
                let resolved = if candidate.is_file() {
                    Some(candidate)
                } else if unquoted.contains("%20") {
                    let decoded = PathBuf::from(unquoted.replace("%20", " "));
                    decoded.is_file().then_some(decoded)
                } else {
                    None
                };
                if let Some(path) = resolved {
                    if file_io::is_supported_image_file(&path) {
                        let (alt, url) =
                            file_io::format_local_image_markdown_link(&path, doc_path, ws_dir);
                        let upload = PendingUploadItem {
                            local_markdown_url: url.clone(),
                            local_file_path: path,
                        };
                        return Ok((vec![(alt, url)], None, vec![upload]));
                    }
                }
            }
        }

        Ok((Vec::new(), None, Vec::new()))
    }

    /// 将一张或多张已准备好的 `(alt, markdown_url)` 图片插入当前文档并即时触发渲染；
    /// 若已启用云端图床（GitHub / 腾讯云 COS / 阿里云 OSS），后台异步上传并在完成后无缝替换为云端链接。
    pub(super) fn insert_pasted_images(
        &mut self,
        images: Vec<(String, String)>,
        saved_dir_hint: Option<String>,
        uploads: Vec<PendingUploadItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if images.is_empty() {
            return;
        }
        self.open_menu = None;
        if self.welcome {
            self.suggested_save_name = None;
            self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
        }

        let snippets: Vec<String> = images
            .iter()
            .map(|(alt, url)| format!("![{alt}]({url})"))
            .collect();
        let payload = snippets.join("\n\n");
        let cloud_enabled =
            self.settings.image_bed_provider != ImageBedProvider::Local && !uploads.is_empty();

        let toast_msg = if images.len() == 1 {
            if let Some(dir) = saved_dir_hint.as_deref() {
                format!("✓ 已粘贴图片：{}（已保存至 {dir}）", images[0].0)
            } else {
                format!("✓ 已插入图片：{}", images[0].0)
            }
        } else if let Some(dir) = saved_dir_hint.as_deref() {
            format!("✓ 已粘贴 {} 张图片（已保存至 {dir}）", images.len())
        } else {
            format!("✓ 已插入 {} 张图片", images.len())
        };

        if let Some(ix) = self.active_block {
            let cur_val = self.input.read(cx).value().to_string();
            if cur_val.trim().is_empty() && self.view_mode == ViewMode::Live {
                // 空块 + 流式模式：写入后直接提交渲染，用户粘贴截图立刻所见即所得。
                self.input
                    .update(cx, |state, cx| state.set_value(payload, &mut *window, cx));
                self.commit_active_block(Some(window), cx);
                let landed = self.selected_block.unwrap_or(ix);
                self.scroll_handle
                    .scroll_to_item(landed, ScrollStrategy::Center);
            } else {
                self.input
                    .update(cx, |state, cx| state.replace(payload, &mut *window, cx));
                if cloud_enabled {
                    // 已启用图床时先写回文档并渲染，确保后台上传完成后能精准回写替换云端 URL。
                    self.commit_active_block(Some(window), cx);
                } else {
                    let next_val = self.input.read(cx).value().to_string();
                    let lines = next_val.lines().count().max(1);
                    let base_h = self.base_heights.get(ix).copied().unwrap_or(140.0);
                    let active_h = ((lines as f32) * 21.0 + 96.0)
                        .clamp(140.0, 620.0)
                        .max(base_h.min(620.0));
                    self.set_item_height(ix, active_h);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                }
            }
        } else if self.doc.block_count() > 0 {
            let target = self
                .selected_block
                .unwrap_or_else(|| self.doc.block_count().saturating_sub(1))
                .min(self.doc.block_count().saturating_sub(1));
            if self.doc.edit_text(target).trim().is_empty() {
                self.commit_block_body(target, &payload, cx);
                self.selected_block = Some(target);
                self.scroll_handle
                    .scroll_to_item(target, ScrollStrategy::Center);
            } else {
                let (new_ix, inserted) = self.doc.insert_blocks_after(Some(target), &payload);
                self.splice_heights(new_ix, 0, inserted);
                self.parsed_cache.clear();
                self.refresh_headings_after_edit(new_ix, 0, inserted, false);
                let last_ix = (new_ix + inserted.saturating_sub(1))
                    .min(self.doc.block_count().saturating_sub(1));
                self.selected_block = Some(last_ix);
                self.scroll_handle
                    .scroll_to_item(new_ix, ScrollStrategy::Center);
            }
        }

        if saved_dir_hint.is_some() {
            self.refresh_folder_tree_async(cx);
        }
        self.show_toast(toast_msg, false);
        if cloud_enabled {
            self.spawn_cloud_uploads(uploads, cx);
        }
        cx.notify();
    }

    /// 后台异步上传图片到当前配置的图床；上传成功后预热本地远程缓存并无感替换文档链接，失败保留本地图片。
    pub(super) fn spawn_cloud_uploads(&mut self, items: Vec<PendingUploadItem>, cx: &mut Context<Self>) {
        if items.is_empty() || self.settings.image_bed_provider == ImageBedProvider::Local {
            return;
        }
        let target_tab_id = self.tabs.get(self.active_tab).map(|t| t.id);
        let settings_snap = self.settings.clone();
        let provider_label = settings_snap.image_bed_provider.label();
        self.show_toast(
            format!("☁ 正在上传 {} 张图片至 {provider_label} …", items.len()),
            false,
        );
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let outcomes: Vec<(String, Result<String, String>)> = executor
                .spawn(async move {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let ext = item
                            .local_file_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("png")
                            .to_owned();
                        let res = std::fs::read(&item.local_file_path)
                            .map_err(|e| format!("读取本地图片失败: {e}"))
                            .and_then(|bytes| {
                                let url =
                                    uploader::upload_image_bytes(&settings_snap, &ext, &bytes)?;
                                // 预写入远程图片磁盘缓存：替换链接后 0ms 直出、不重复下载！
                                image_engine::seed_remote_cache(&url, &bytes);
                                Ok(url)
                            });
                        out.push((item.local_markdown_url, res));
                    }
                    out
                })
                .await;

            this.update(cx, |this, cx| {
                let mut ok_count = 0usize;
                let mut last_url = String::new();
                let mut first_err: Option<String> = None;

                let is_same_active_tab = !this.welcome
                    && (target_tab_id.is_none()
                        || this.tabs.get(this.active_tab).map(|t| t.id) == target_tab_id);

                let replace_in_doc = |doc: &mut Document, needle: &str, repl: &str| {
                    let (hits, _, _) = doc.search_blocks(needle, 256);
                    for &b_ix in hits.iter().rev() {
                        let raw = doc.block_text(b_ix);
                        let updated = raw.replace(needle, repl);
                        if updated != raw {
                            let _ = doc.replace_block(b_ix, &updated);
                        }
                    }
                };

                for (local_url, res) in outcomes {
                    match res {
                        Ok(remote_url) => {
                            let needle = format!("]({local_url})");
                            let repl = format!("]({remote_url})");
                            if is_same_active_tab {
                                replace_in_doc(&mut this.doc, &needle, &repl);
                            } else if let Some(tid) = target_tab_id {
                                if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == tid) {
                                    if let Some(stashed) = tab.doc.as_mut() {
                                        replace_in_doc(stashed, &needle, &repl);
                                        tab.dirty_cached = stashed.is_dirty();
                                    }
                                }
                            }
                            ok_count += 1;
                            last_url = remote_url;
                        }
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }

                if ok_count > 0 && is_same_active_tab {
                    if this.active_block.is_some_and(|ix| ix >= this.doc.block_count()) {
                        this.active_block = None;
                        this.active_history = None;
                    }
                    this.parsed_cache.clear();
                    this.rebuild_all_heights();
                }

                if let Some(err) = first_err {
                    if ok_count > 0 {
                        this.show_toast(
                            format!(
                                "⚠ 已上传 {ok_count} 张至 {provider_label}，部分失败（已保留本地图）: {err}"
                            ),
                            true,
                        );
                    } else {
                        this.show_toast(
                            format!("⚠ {provider_label} 上传失败（已保留本地图片）: {err}"),
                            true,
                        );
                    }
                } else if ok_count == 1 {
                    this.show_toast(
                        format!("✓ 已上传至 {provider_label}：{}", truncate(&last_url, 64)),
                        false,
                    );
                } else if ok_count > 1 {
                    this.show_toast(
                        format!("✓ 已成功上传 {ok_count} 张图片至 {provider_label}"),
                        false,
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 尝试在源码编辑卡片内拦截剪贴板粘贴（供 `Paste` action / `capture_key_down` / 冒泡兜底调用）：
    /// 1) 剪贴板含图片时直接落盘并插入渲染；
    /// 2) 流式模式下，若当前编辑块为空且粘贴的是多段/结构化 Markdown（含标题、列表、表格、分割线等），
    ///    直接写入并提交渲染，避免几百行 Markdown 挤在未提交的原始输入框里；
    /// 3) 其余纯文本仍交由 `Textarea` 原生粘贴。
    /// Linux（Wayland / X11）剪贴板截图兜底落盘与上传（兼容 `wl-paste` / `xclip`）。
    #[cfg(target_os = "linux")]
    pub(super) fn try_paste_linux_external_clipboard_image(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(png_bytes) = file_io::read_linux_clipboard_image_png() else {
            return false;
        };
        let doc_path = self.doc.path();
        let ws_dir = self.workspace_folder.as_deref();
        match file_io::save_pasted_image(&png_bytes, "png", false, doc_path, ws_dir) {
            Ok(saved) => {
                let hint = saved
                    .saved_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
                let upload = PendingUploadItem {
                    local_markdown_url: saved.markdown_url.clone(),
                    local_file_path: saved.saved_path,
                };
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(
                    vec![(saved.alt, saved.markdown_url)],
                    hint,
                    vec![upload],
                    window,
                    cx,
                );
                true
            }
            Err(err) => {
                self.last_image_paste_at = Some(Instant::now());
                self.show_toast(format!("保存剪贴板图片失败: {err}"), true);
                cx.notify();
                true
            }
        }
    }

    pub(super) fn try_intercept_active_paste(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(at) = self.last_image_paste_at {
            if at.elapsed() < Duration::from_millis(80) {
                return true;
            }
        }
        let Some(item) = cx.read_from_clipboard() else {
            #[cfg(target_os = "linux")]
            if self.try_paste_linux_external_clipboard_image(window, cx) {
                return true;
            }
            return false;
        };
        match self.collect_pasted_images_from_item(&item, false) {
            Ok((images, hint, uploads)) if !images.is_empty() => {
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(images, hint, uploads, window, cx);
                return true;
            }
            Ok(_) => {}
            Err(err) => {
                self.last_image_paste_at = Some(Instant::now());
                self.show_toast(err, true);
                cx.notify();
                return true;
            }
        }
        #[cfg(target_os = "linux")]
        if item.text().is_none() && self.try_paste_linux_external_clipboard_image(window, cx) {
            return true;
        }

        if let Some(ix) = self.active_block {
            if self.view_mode == ViewMode::Live
                && self.input.read(cx).value().trim().is_empty()
            {
                if let Some(raw_text) = item.text() {
                    let normalized = formatting::normalize_standalone_display_math(
                        &raw_text.replace("\r\n", "\n").replace('\r', "\n"),
                    );
                    if is_structured_multiline_markdown(&normalized) {
                        self.last_image_paste_at = Some(Instant::now());
                        let end_pos = normalized.len();
                        self.input.update(cx, |state, cx| {
                            state.set_value(normalized.clone(), &mut *window, cx);
                        });
                        self.record_active_discrete_step(normalized, end_pos);
                        self.commit_active_block(Some(window), cx);
                        self.selected_block =
                            Some(ix.min(self.doc.block_count().saturating_sub(1)));
                        self.scroll_handle
                            .scroll_to_item(ix, ScrollStrategy::Top);
                        self.show_toast(
                            "✓ 已粘贴并渲染 Markdown 内容（单击任意段落可编辑源码，Ctrl+Z 撤销）",
                            false,
                        );
                        cx.notify();
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 通用剪贴板粘贴（预览态 Ctrl/Cmd+V、Shift+Insert、菜单「粘贴 / 粘贴剪贴板图片」）：
    /// 优先识别图片（含单行本地图片路径），否则按纯文本 / Markdown 段落粘贴。
    pub(super) fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if let Some(at) = self.last_image_paste_at {
            if at.elapsed() < Duration::from_millis(80) {
                return;
            }
        }
        let Some(item) = cx.read_from_clipboard() else {
            #[cfg(target_os = "linux")]
            if self.try_paste_linux_external_clipboard_image(window, cx) {
                return;
            }
            self.show_toast("剪贴板为空", false);
            cx.notify();
            return;
        };
        match self.collect_pasted_images_from_item(&item, self.active_block.is_none()) {
            Ok((images, hint, uploads)) if !images.is_empty() => {
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(images, hint, uploads, window, cx);
                return;
            }
            Ok(_) => {}
            Err(err) => {
                self.last_image_paste_at = Some(Instant::now());
                self.show_toast(err, true);
                cx.notify();
                return;
            }
        }

        let Some(raw_text) = item.text() else {
            #[cfg(target_os = "linux")]
            let _ = self.try_paste_linux_external_clipboard_image(window, cx);
            return;
        };
        let normalized = formatting::normalize_standalone_display_math(
            &raw_text.replace("\r\n", "\n").replace('\r', "\n"),
        );
        if normalized.is_empty() {
            return;
        }
        if self.welcome {
            self.suggested_save_name = None;
            self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
        }

        if let Some(ix) = self.active_block {
            if self.view_mode == ViewMode::Live
                && self.input.read(cx).value().trim().is_empty()
                && is_structured_multiline_markdown(&normalized)
            {
                self.last_image_paste_at = Some(Instant::now());
                let end_pos = normalized.len();
                self.input.update(cx, |state, cx| {
                    state.set_value(normalized.clone(), &mut *window, cx);
                });
                self.record_active_discrete_step(normalized, end_pos);
                self.commit_active_block(Some(window), cx);
                self.selected_block = Some(ix.min(self.doc.block_count().saturating_sub(1)));
                self.scroll_handle.scroll_to_item(ix, ScrollStrategy::Top);
                self.show_toast("✓ 已粘贴并渲染 Markdown 内容", false);
                cx.notify();
                return;
            }
            self.sync_active_draft_history(cx);
            self.input
                .update(cx, |state, cx| state.replace(normalized, &mut *window, cx));
            let next_val = self.input.read(cx).value().to_string();
            let next_cur = self.input.read(cx).cursor();
            self.record_active_discrete_step(next_val.clone(), next_cur);
            let lines = next_val.lines().count().max(1);
            let base_h = self.base_heights.get(ix).copied().unwrap_or(172.0);
            let active_h = if self.view_mode == ViewMode::Source {
                self.source_editor_and_row_height(ix, &next_val, self.last_source_content_w)
                    .1
            } else {
                ((lines as f32) * 21.0 + 124.0)
                    .clamp(172.0, 650.0)
                    .max(base_h.min(650.0))
            };
            self.set_item_height(ix, active_h);
            let handle = self.input.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            cx.notify();
            return;
        }

        if self.doc.block_count() == 0 {
            return;
        }
        let target = self
            .selected_block
            .unwrap_or_else(|| self.doc.block_count().saturating_sub(1))
            .min(self.doc.block_count().saturating_sub(1));
        let scroll_strategy = if normalized.contains('\n') {
            ScrollStrategy::Top
        } else {
            ScrollStrategy::Center
        };
        if self.doc.edit_text(target).trim().is_empty() {
            self.commit_block_body(target, &normalized, cx);
            self.selected_block = Some(target);
            self.scroll_handle.scroll_to_item(target, scroll_strategy);
        } else {
            let maybe_heading = text_may_contain_heading(&normalized);
            let (new_ix, inserted) = self.doc.insert_blocks_after(Some(target), &normalized);
            self.splice_heights(new_ix, 0, inserted);
            self.parsed_cache.clear();
            self.refresh_headings_after_edit(new_ix, 0, inserted, maybe_heading);
            let landed = if inserted > 1 {
                new_ix
            } else {
                (new_ix + inserted.saturating_sub(1))
                    .min(self.doc.block_count().saturating_sub(1))
            };
            self.selected_block = Some(landed);
            self.scroll_handle.scroll_to_item(new_ix, scroll_strategy);
        }
        self.show_toast("✓ 已从剪贴板粘贴内容", false);
        cx.notify();
    }

    /// 菜单「格式 -> 从剪贴板粘贴图片」专用入口：若剪贴板无图片则给出明确引导提示。
    pub(super) fn paste_image_from_clipboard_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        let Some(item) = cx.read_from_clipboard() else {
            #[cfg(target_os = "linux")]
            if self.try_paste_linux_external_clipboard_image(window, cx) {
                return;
            }
            self.show_toast("剪贴板为空，请先截图或复制图片文件", false);
            cx.notify();
            return;
        };
        match self.collect_pasted_images_from_item(&item, true) {
            Ok((images, hint, uploads)) if !images.is_empty() => {
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(images, hint, uploads, window, cx);
            }
            Ok(_) => {
                #[cfg(target_os = "linux")]
                if self.try_paste_linux_external_clipboard_image(window, cx) {
                    return;
                }
                self.show_toast(
                    "剪贴板中未检测到图片（可直接截图或复制图片文件后按 Ctrl+V）",
                    false,
                );
                cx.notify();
            }
            Err(err) => {
                self.show_toast(err, true);
                cx.notify();
            }
        }
    }

    /// 处理拖放到窗口的外部文件 / 文件夹：图片直接嵌入，文件夹打开到侧栏，其余文档打开/导入。
    pub(super) fn handle_dropped_paths(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let all = paths.paths();
        if all.is_empty() {
            return;
        }
        let doc_path = self.doc.path();
        let ws_dir = self.workspace_folder.as_deref();
        let mut images = Vec::new();
        let mut uploads = Vec::new();
        for p in all {
            if p.is_file() && file_io::is_supported_image_file(p) {
                let (alt, url) = file_io::format_local_image_markdown_link(p, doc_path, ws_dir);
                uploads.push(PendingUploadItem {
                    local_markdown_url: url.clone(),
                    local_file_path: p.clone(),
                });
                images.push((alt, url));
            }
        }
        if !images.is_empty() {
            self.insert_pasted_images(images, None, uploads, window, cx);
            return;
        }
        let first = &all[0];
        if first.is_dir() {
            self.set_workspace_folder(first.clone(), window, cx);
        } else if first.is_file() {
            self.request_action(PendingAction::OpenPath(first.clone()), window, cx);
        }
    }

    /// 用新文档替换当前激活标签页的文档（供标签切换与内部初始化使用，保留 `self.tabs`）。
    pub(super) fn replace_document_keep_tabs(&mut self, doc: Document, window: &mut Window, cx: &mut Context<Self>) {
        self.doc = doc;
        self.active_block = None;
        self.selected_block = if self.doc.block_count() > 0 { Some(0) } else { None };
        self.welcome = false;
        self.formula_modal = None;
        self.image_modal = None;
        self.table_editor = None;
        self.expanded_details.clear();
        self.pending_action = None;
        self.allow_close_without_prompt = false;
        self.open_menu = None;
        self.clear_scrollbar_drag();
        self.clear_canvas_selection();
        self.active_history = None;
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        if let Ok(mut bounds) = self.visible_row_bounds.try_borrow_mut() {
            bounds.clear();
        }
        self.parsed_cache.clear();
        self.formulas.clear();
        self.formula_errors.clear();
        self.pending.clear();
        self.image_errors.clear();
        self.pending_images.clear();
        self.last_image_prefetch_anchor = None;
        self.lookahead_image_targets.clear();
        self.prefetch_horizon_block.store(40, Ordering::Relaxed);
        self.matches.clear();
        self.match_set.clear();
        self.match_total_hits = 0;
        self.match_cursor = 0;
        self.last_query.clear();
        self.visible_window.0.store(0, Ordering::Relaxed);
        self.visible_window.1.store(40, Ordering::Relaxed);
        self.refresh_headings();
        self.rebuild_all_heights();
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 在多标签页工作区中打开新文档（复用空白标签页或新建标签页）。
    pub(super) fn replace_document(&mut self, doc: Document, window: &mut Window, cx: &mut Context<Self>) {
        let suggested = self.suggested_save_name.clone();
        self.open_doc_in_tab(doc, suggested, window, cx);
    }

    /// 新建空白文稿并立即激活第 0 块，让用户开箱就能直接打字。
    pub(super) fn new_document_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.suggested_save_name = None;
        self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
        self.activate_block(0, window, cx);
        self.show_toast("已新建空白文稿 — 直接输入 Markdown，Esc 完成渲染", false);
    }

    /// 打开内置交互功能演示文档。
    pub(super) fn load_showcase_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.suggested_save_name = None;
        let doc = Document::showcase_document();
        self.replace_document(doc, window, cx);
        self.show_toast("已载入交互演示文稿 — 可点击任务框、复制代码或双击公式 2x 放大", false);
    }

    /// 生成并加载 50MB 压测文档（内置体验）。
    pub(super) fn load_stress_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = settings::effective_temp_dir().join("velo-md-50mb-stress.md");
        if let Err(err) = crate::stress_gen::generate(&path) {
            self.show_toast(format!("生成 50MB 压测文档失败: {err}"), true);
            cx.notify();
            return;
        }
        match Document::open(&path) {
            Ok(doc) => {
                let ms = doc.stats.total_ms;
                let blocks = doc.block_count();
                self.suggested_save_name = None;
                self.replace_document(doc, window, cx);
                self.sidebar_tab = 2;
                self.sidebar_scroll.set_offset(Point::new(px(0.0), px(0.0)));
                self.show_toast(
                    format!(
                        "50MB 压测已就绪：{} 块 · 加载 {:.1}ms（可切换左侧栏「指标」极速跳行）",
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

    /// 保存：有路径直接原子写回，没有路径异步调起「另存为」对话框。
    pub(super) fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_with_continuation(None, window, cx);
    }

    /// 保存并在成功落盘后可选执行后续待确认动作（如关闭标签页 / 关闭窗口 / 退出应用）。
    pub(super) fn save_with_continuation(
        &mut self,
        after_save: Option<PendingAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_menu = None;
        let resume_source = if after_save.is_none() && self.view_mode == ViewMode::Source {
            self.active_block.map(|_| self.input.read(cx).cursor())
        } else {
            None
        };
        self.commit_active_block(Some(window), cx);
        if self.doc.path().is_none() {
            self.save_as_with_continuation(after_save, window, cx);
            return;
        }
        match self.doc.save() {
            Ok(()) => {
                self.refresh_disk_stamp_from_active();
                self.last_autosave_at = None;
                self.sync_active_tab_meta(cx);
                let name = self
                    .doc
                    .path()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("文档")
                    .to_owned();
                if let Some(cur) = resume_source {
                    if self.doc.block_count() > 0 {
                        let target = self
                            .selected_block
                            .unwrap_or(0)
                            .min(self.doc.block_count() - 1);
                        self.activate_block_with_cursor(target, Some(cur), window, cx);
                    }
                }
                self.show_toast(format!("✓ 已原子保存至 {name}"), false);
                if let Some(action) = after_save {
                    self.execute_action(action, window, cx);
                } else {
                    cx.notify();
                }
            }
            Err(err) => {
                self.show_toast(format!("保存失败: {err}"), true);
                cx.notify();
            }
        }
    }

    /// 异步另存为：彻底避免同步阻塞对话框在 GPUI 回调栈上重入主窗口消息循环导致 `RefCell` 崩溃。
    pub(super) fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_as_with_continuation(None, window, cx);
    }

    pub(super) fn save_as_with_continuation(
        &mut self,
        after_save: Option<PendingAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_menu = None;
        if self.welcome || !self.begin_file_dialog(cx) {
            return;
        }
        // 关闭脏文档确认弹窗，避免原生另存为期间界面被遮罩锁定。
        if after_save.is_some() {
            self.pending_action = None;
        }
        let resume_source = if after_save.is_none() && self.view_mode == ViewMode::Source {
            self.active_block.map(|_| self.input.read(cx).cursor())
        } else {
            None
        };
        self.commit_active_block(Some(window), cx);
        let raw_default = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .or_else(|| self.suggested_save_name.clone())
            .unwrap_or_else(|| "untitled.md".to_owned());
        let default_name = sanitize_dialog_file_name(&raw_default, "untitled.md");
        let start_dir = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .or_else(|| self.workspace_folder.clone().filter(|p| p.is_dir()));
        let expected_tab_id = self.tabs.get(self.active_tab).map(|t| t.id);

        cx.spawn_in(window, async move |this, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .set_title("另存为 Markdown")
                .add_filter("Markdown", &["md", "markdown"])
                .add_filter("纯文本", &["txt"])
                .set_file_name(default_name.as_str());
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.save_file().await.map(|h| h.path().to_path_buf());
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_dialog_open = false;
                let Some(raw_path) = picked else {
                    cx.notify();
                    return;
                };
                let path = ensure_markdown_extension(raw_path);
                // 若用户在另存为期间切换了标签页，先切回原标签页确保保存的是同一份文稿。
                if let Some(tid) = expected_tab_id {
                    if this.tabs.get(this.active_tab).map(|t| t.id) != Some(tid) {
                        if let Some(orig_idx) = this.tabs.iter().position(|t| t.id == tid) {
                            this.switch_to_tab(orig_idx, window, cx);
                        }
                    }
                }
                this.commit_active_block(Some(window), cx);
                match this.doc.save_as(&path) {
                    Ok(()) => {
                        this.refresh_disk_stamp_from_active();
                        this.last_autosave_at = None;
                        file_io::push_recent_file_in_memory(&mut this.recent_files, &path);
                        let recent_snapshot = this.recent_files.clone();
                        cx.background_executor()
                            .spawn(async move {
                                file_io::persist_recent_files(&recent_snapshot);
                            })
                            .detach();
                        this.suggested_save_name = None;
                        this.sync_active_tab_meta(cx);
                        this.refresh_folder_tree_async(cx);
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("文档")
                            .to_owned();
                        if let Some(cur) = resume_source {
                            if this.doc.block_count() > 0 {
                                let target = this
                                    .selected_block
                                    .unwrap_or(0)
                                    .min(this.doc.block_count() - 1);
                                this.activate_block_with_cursor(target, Some(cur), window, cx);
                            }
                        }
                        this.show_toast(format!("✓ 已另存为 {name}"), false);
                        if let Some(action) = after_save {
                            this.execute_action(action, window, cx);
                        } else {
                            cx.notify();
                        }
                    }
                    Err(err) => {
                        this.show_toast(format!("另存为失败: {err}"), true);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 切换三态视图模式（源码 / 分栏 / 流式）并按需提交草稿、重算行高与自动进入源码直编。
    pub(super) fn set_view_mode(&mut self, mode: ViewMode, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.view_mode == mode {
            cx.notify();
            return;
        }
        let anchor = self.active_block.or(self.selected_block);
        self.commit_active_block(Some(window), cx);
        self.clear_canvas_selection();
        self.clear_scrollbar_drag();
        self.vertical_goal_x = None;
        self.view_mode = mode;
        self.last_source_content_w = self.source_content_width(window);
        self.last_preview_content_w = self.preview_content_width(window);
        if mode == ViewMode::Split {
            let (_, left_w, _, _, _) = self.split_pane_metrics(window);
            self.last_split_left_w = left_w;
        }
        self.rebuild_all_heights();
        if mode == ViewMode::Source && !self.welcome && self.doc.block_count() > 0 {
            let target = anchor
                .unwrap_or_else(|| self.visible_window.0.load(Ordering::Relaxed))
                .min(self.doc.block_count() - 1);
            self.activate_block_with_cursor(target, Some(0), window, cx);
        } else {
            cx.notify();
        }
    }

}
