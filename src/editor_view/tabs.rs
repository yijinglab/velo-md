//! 多标签页工作区、防抖自动保存与外部文件变更监听。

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
use crate::workspace_search::DiskStamp;

use super::helpers::*;
use super::*;

pub(super) const TABBAR_HEIGHT: f32 = 31.0;
/// 自动保存体积保护阈值（8 MiB）：超大压测文档不触发后台自动落盘，避免磁盘 I/O 抖动。
pub(super) const AUTO_SAVE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 单个打开文档标签页的休眠快照。
/// 当前激活标签页的 `Document` 永远存放在 `EditorView.doc` 中（`doc: None`），
/// 切换标签页时零拷贝 `std::mem::replace` 换入换出。
pub(super) struct TabEntry {
    pub(super) id: u64,
    pub(super) title: String,
    pub(super) path: Option<PathBuf>,
    pub(super) doc: Option<Document>,
    pub(super) suggested_save_name: Option<String>,
    pub(super) disk_stamp: Option<DiskStamp>,
    pub(super) external_change: bool,
    pub(super) selected_block: Option<usize>,
    pub(super) scroll_anchor_block: usize,
    pub(super) dirty_cached: bool,
}

impl EditorView {
    pub(super) fn next_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1).max(1);
        id
    }

    pub(super) fn tab_title_for(doc: &Document, suggested: Option<&str>) -> String {
        doc.path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .or_else(|| suggested.map(str::to_owned))
            .unwrap_or_else(|| "未命名文稿.md".to_owned())
    }

    /// 确保非欢迎态下 `tabs` 至少包含当前激活文档，并同步标题、路径与脏标记。
    pub(super) fn sync_active_tab_meta(&mut self, cx: &App) {
        if self.welcome {
            return;
        }
        let title = Self::tab_title_for(&self.doc, self.suggested_save_name.as_deref());
        let path = self.doc.path().map(PathBuf::from);
        let dirty = self.has_unsaved_changes(cx);
        if self.tabs.is_empty() {
            let id = self.next_tab_id();
            self.tabs.push(TabEntry {
                id,
                title,
                path,
                doc: None,
                suggested_save_name: self.suggested_save_name.clone(),
                disk_stamp: self.doc_disk_stamp,
                external_change: self.external_change_detected,
                selected_block: self.selected_block,
                scroll_anchor_block: self.visible_window.0.load(Ordering::Relaxed),
                dirty_cached: dirty,
            });
            self.active_tab = 0;
            return;
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.title = title;
            tab.path = path;
            tab.suggested_save_name = self.suggested_save_name.clone();
            tab.disk_stamp = self.doc_disk_stamp;
            tab.external_change = self.external_change_detected;
            tab.selected_block = self.selected_block;
            tab.scroll_anchor_block = self.visible_window.0.load(Ordering::Relaxed);
            tab.dirty_cached = dirty;
        }
    }

    /// 检查所有已打开标签页中是否存在未保存改动（含当前激活块草稿）。
    pub(super) fn any_tab_unsaved(&self, cx: &App) -> bool {
        if self.has_unsaved_changes(cx) {
            return true;
        }
        self.tabs
            .iter()
            .enumerate()
            .any(|(i, tab)| i != self.active_tab && tab.dirty_cached)
    }

    /// 判断当前激活标签页是否是尚未写入内容的空白未命名页（打开文件时可直接复用而非多开一个空标签）。
    pub(super) fn active_tab_is_pristine_empty(&self, cx: &App) -> bool {
        if self.welcome {
            return true;
        }
        self.doc.path().is_none()
            && self.suggested_save_name.is_none()
            && !self.has_unsaved_changes(cx)
            && self.doc.byte_len() <= 4
            && self.doc.block_count() <= 1
    }

    /// 按文件路径查找已打开的标签页索引。
    pub(super) fn find_open_tab_by_path(&self, path: &std::path::Path) -> Option<usize> {
        if !self.welcome && self.doc.path().is_some_and(|p| p == path) {
            return Some(self.active_tab);
        }
        self.tabs
            .iter()
            .position(|tab| tab.path.as_deref() == Some(path))
    }

    /// 将当前激活文档打包存入 `self.tabs[self.active_tab]`，为切换到其他标签页做准备。
    pub(super) fn stash_active_tab(&mut self, cx: &mut Context<Self>) {
        if self.welcome {
            return;
        }
        self.commit_active_block(None, cx);
        self.sync_active_tab_meta(cx);
        let placeholder = Document::from_bytes(b"\n\n");
        let current_doc = std::mem::replace(&mut self.doc, placeholder);
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.dirty_cached = current_doc.is_dirty();
            tab.doc = Some(current_doc);
        }
    }

    /// 切换到指定标签页并恢复其滚动位置与磁盘指纹。
    pub(super) fn switch_to_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.tabs.len() {
            return;
        }
        if !self.welcome && idx == self.active_tab {
            cx.notify();
            return;
        }
        if !self.welcome {
            self.stash_active_tab(cx);
        }
        self.active_tab = idx;
        let (doc, suggested, stamp, ext_changed, sel_block, scroll_anchor) = {
            let tab = &mut self.tabs[idx];
            (
                tab.doc.take().unwrap_or_else(|| Document::from_bytes(b"\n\n")),
                tab.suggested_save_name.clone(),
                tab.disk_stamp,
                tab.external_change,
                tab.selected_block,
                tab.scroll_anchor_block,
            )
        };
        self.suggested_save_name = suggested;
        self.replace_document_keep_tabs(doc, window, cx);
        self.doc_disk_stamp = stamp.or_else(|| self.doc.path().and_then(DiskStamp::capture));
        self.external_change_detected = ext_changed;
        self.autosave_last_rev = self.doc.revision;
        self.autosave_gen = self.autosave_gen.wrapping_add(1);
        if let Some(sel) = sel_block {
            if sel < self.doc.block_count() {
                self.selected_block = Some(sel);
            }
        }
        if scroll_anchor > 0 && scroll_anchor < self.doc.block_count() {
            self.scroll_handle
                .scroll_to_item(scroll_anchor, ScrollStrategy::Top);
        }
        self.sync_active_tab_meta(cx);
        cx.notify();
    }

    /// 在新标签页打开文档（若同路径已打开则直接激活该标签；若当前为空白空标签则原地复用）。
    pub(super) fn open_doc_in_tab(
        &mut self,
        doc: Document,
        suggested: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing_idx) = doc.path().and_then(|p| self.find_open_tab_by_path(p)) {
            self.switch_to_tab(existing_idx, window, cx);
            return;
        }

        let reuse_current = self.welcome || self.active_tab_is_pristine_empty(cx);
        if !reuse_current {
            self.stash_active_tab(cx);
            let id = self.next_tab_id();
            let title = Self::tab_title_for(&doc, suggested.as_deref());
            let path = doc.path().map(PathBuf::from);
            let stamp = path.as_deref().and_then(DiskStamp::capture);
            self.tabs.push(TabEntry {
                id,
                title,
                path,
                doc: None,
                suggested_save_name: suggested.clone(),
                disk_stamp: stamp,
                external_change: false,
                selected_block: Some(0),
                scroll_anchor_block: 0,
                dirty_cached: doc.is_dirty(),
            });
            self.active_tab = self.tabs.len() - 1;
        } else if self.tabs.is_empty() {
            let id = self.next_tab_id();
            let title = Self::tab_title_for(&doc, suggested.as_deref());
            let path = doc.path().map(PathBuf::from);
            let stamp = path.as_deref().and_then(DiskStamp::capture);
            self.tabs.push(TabEntry {
                id,
                title,
                path,
                doc: None,
                suggested_save_name: suggested.clone(),
                disk_stamp: stamp,
                external_change: false,
                selected_block: Some(0),
                scroll_anchor_block: 0,
                dirty_cached: doc.is_dirty(),
            });
            self.active_tab = 0;
        }

        self.suggested_save_name = suggested;
        self.replace_document_keep_tabs(doc, window, cx);
        self.refresh_disk_stamp_from_active();
        self.sync_active_tab_meta(cx);
    }

    /// `Ctrl/Cmd + T` 新建空白标签页并立即激活首块可输入。
    pub(super) fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        let doc = Document::from_bytes(b"\n\n");
        if self.welcome {
            self.tabs.clear();
            self.open_doc_in_tab(doc, None, window, cx);
        } else {
            self.stash_active_tab(cx);
            let id = self.next_tab_id();
            self.tabs.push(TabEntry {
                id,
                title: "未命名文稿.md".to_owned(),
                path: None,
                doc: None,
                suggested_save_name: None,
                disk_stamp: None,
                external_change: false,
                selected_block: Some(0),
                scroll_anchor_block: 0,
                dirty_cached: false,
            });
            self.active_tab = self.tabs.len() - 1;
            self.suggested_save_name = None;
            self.replace_document_keep_tabs(doc, window, cx);
            self.refresh_disk_stamp_from_active();
            self.sync_active_tab_meta(cx);
        }
        self.activate_block(0, window, cx);
        self.show_toast("已新建空白标签页", false);
    }

    /// 请求关闭指定标签页（若有未保存改动则先切换过去并弹出确认弹窗）。
    pub(super) fn request_close_tab(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.welcome || idx >= self.tabs.len() {
            return;
        }
        self.open_menu = None;
        if idx == self.active_tab {
            self.commit_active_block(Some(window), cx);
        }
        let is_dirty = if idx == self.active_tab {
            self.has_unsaved_changes(cx)
        } else {
            self.tabs.get(idx).is_some_and(|t| t.dirty_cached)
        };
        if is_dirty {
            if idx != self.active_tab {
                self.switch_to_tab(idx, window, cx);
            }
            self.pending_action = Some(PendingAction::CloseTab(idx));
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        self.close_tab_now(idx, window, cx);
    }

    /// 直接关闭指定标签页（已确认不保存或无未保存改动）。
    pub(super) fn close_tab_now(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if idx >= self.tabs.len() {
            return;
        }
        if self.tabs.len() <= 1 {
            self.tabs.clear();
            self.active_tab = 0;
            self.doc = Document::from_bytes(b"\n\n");
            self.doc_disk_stamp = None;
            self.external_change_detected = false;
            self.execute_action(PendingAction::GoWelcome, window, cx);
            return;
        }

        if idx == self.active_tab {
            self.tabs.remove(idx);
            let next_idx = idx.min(self.tabs.len() - 1);
            self.active_tab = next_idx;
            let (doc, suggested, stamp, ext_changed, sel_block, scroll_anchor) = {
                let tab = &mut self.tabs[next_idx];
                (
                    tab.doc.take().unwrap_or_else(|| Document::from_bytes(b"\n\n")),
                    tab.suggested_save_name.clone(),
                    tab.disk_stamp,
                    tab.external_change,
                    tab.selected_block,
                    tab.scroll_anchor_block,
                )
            };
            self.suggested_save_name = suggested;
            self.replace_document_keep_tabs(doc, window, cx);
            self.doc_disk_stamp = stamp.or_else(|| self.doc.path().and_then(DiskStamp::capture));
            self.external_change_detected = ext_changed;
            self.autosave_last_rev = self.doc.revision;
            if let Some(sel) = sel_block {
                if sel < self.doc.block_count() {
                    self.selected_block = Some(sel);
                }
            }
            if scroll_anchor > 0 && scroll_anchor < self.doc.block_count() {
                self.scroll_handle
                    .scroll_to_item(scroll_anchor, ScrollStrategy::Top);
            }
            self.sync_active_tab_meta(cx);
        } else {
            self.tabs.remove(idx);
            if idx < self.active_tab {
                self.active_tab -= 1;
            }
        }
        cx.notify();
    }

    /// 向前/向后循环切换标签页（`Ctrl+Tab` / `Ctrl+Shift+Tab`）。
    pub(super) fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.welcome || self.tabs.len() <= 1 {
            return;
        }
        let len = self.tabs.len() as isize;
        let next = ((self.active_tab as isize + delta).rem_euclid(len)) as usize;
        self.switch_to_tab(next, window, cx);
    }

    // ------------------------------------------------------------ 磁盘指纹、外部变更监听与防抖自动保存

    pub(super) fn refresh_disk_stamp_from_active(&mut self) {
        self.doc_disk_stamp = self.doc.path().and_then(DiskStamp::capture);
        self.external_change_detected = false;
        self.autosave_last_rev = self.doc.revision;
        self.autosave_gen = self.autosave_gen.wrapping_add(1);
    }

    /// 启动低开销后台文件变更检测任务：每 2.2s 在后台线程池执行 `fs::metadata` 对比，主线程 0 阻塞。
    pub(super) fn start_background_file_watcher(&mut self, cx: &mut Context<Self>) {
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(2200)).await;
                let probe = match this.update(cx, |this, _cx| {
                    if this.welcome || this.external_change_detected || this.file_dialog_open {
                        return None;
                    }
                    let path = this.doc.path()?.to_path_buf();
                    let stamp = this.doc_disk_stamp?;
                    Some((path, stamp))
                }) {
                    Ok(v) => v,
                    // 窗口与视图实体已销毁：立即退出后台循环，杜绝定时器泄漏。
                    Err(_) => break,
                };
                let Some((path, stamp)) = probe else {
                    continue;
                };
                let check_path = path.clone();
                let changed = executor
                    .spawn(async move { stamp.differs_from_disk(&check_path) })
                    .await;
                if changed {
                    let keep = this
                        .update(cx, |this, cx| {
                            if !this.welcome
                                && this.doc.path().is_some_and(|p| p == path.as_path())
                                && this.doc_disk_stamp == Some(stamp)
                            {
                                this.external_change_detected = true;
                                this.autosave_gen = this.autosave_gen.wrapping_add(1);
                                cx.notify();
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !keep {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// 检测到外部修改后重新从磁盘加载当前文档。
    pub(super) fn reload_active_from_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.doc.path().map(PathBuf::from) else {
            return;
        };
        match Document::open(&path) {
            Ok(doc) => {
                let anchor = self.visible_window.0.load(Ordering::Relaxed);
                self.replace_document_keep_tabs(doc, window, cx);
                self.refresh_disk_stamp_from_active();
                if anchor > 0 && anchor < self.doc.block_count() {
                    self.scroll_handle.scroll_to_item(anchor, ScrollStrategy::Top);
                }
                self.sync_active_tab_meta(cx);
                self.show_toast("✓ 已从磁盘重新加载最新内容", false);
                cx.notify();
            }
            Err(err) => {
                self.show_toast(format!("重新加载失败: {err}"), true);
                cx.notify();
            }
        }
    }

    /// 在 `render` 中低开销观察文档修订号变化并触发防抖自动保存（后台原子落盘，零阻塞 120Hz 主线程）。
    pub(super) fn tick_autosave_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.welcome
            || self.file_dialog_open
            || !self.settings.auto_save_enabled
            || self.external_change_detected
            || self.doc.path().is_none()
            || !self.doc.is_dirty()
            || self.doc.byte_len() > AUTO_SAVE_MAX_BYTES
        {
            return;
        }
        if self.doc.revision == self.autosave_last_rev {
            return;
        }
        self.autosave_last_rev = self.doc.revision;
        self.autosave_gen = self.autosave_gen.wrapping_add(1);
        let my_gen = self.autosave_gen;
        let delay_ms = self.settings.auto_save_delay_ms.clamp(500, 30_000) as u64;
        let expected_path = self.doc.path().map(PathBuf::from);
        let executor = cx.background_executor().clone();

        cx.spawn(async move |this, cx| {
            executor.timer(Duration::from_millis(delay_ms)).await;
            let snapshot = match this.update(cx, |this, _cx| {
                if this.autosave_gen != my_gen
                    || this.welcome
                    || this.file_dialog_open
                    || !this.settings.auto_save_enabled
                    || this.external_change_detected
                    || !this.doc.is_dirty()
                    || this.doc.byte_len() > AUTO_SAVE_MAX_BYTES
                {
                    return None;
                }
                if this.doc.path().map(PathBuf::from) != expected_path {
                    return None;
                }
                let path = this.doc.path()?.to_path_buf();
                let stamp = this.doc_disk_stamp;
                let rev = this.doc.revision;
                let bytes = this.doc.rope.to_string().into_bytes();
                Some((path, stamp, rev, bytes))
            }) {
                Ok(v) => v,
                Err(_) => return,
            };
            let Some((path, stamp, rev, bytes)) = snapshot else {
                return;
            };

            let write_path = path.clone();
            enum AutosaveOutcome {
                ExternalConflict,
                Saved(Option<DiskStamp>),
                Failed,
            }
            let outcome = executor
                .spawn(async move {
                    // 落盘前在后台复核磁盘指纹：若防抖窗口内已被外部编辑器修改，立即中止自动保存防覆盖！
                    if let Some(st) = stamp {
                        if st.differs_from_disk(&write_path) {
                            return AutosaveOutcome::ExternalConflict;
                        }
                    }
                    match crate::document::write_bytes_atomically(&write_path, &bytes) {
                        Ok(()) => AutosaveOutcome::Saved(DiskStamp::capture(&write_path)),
                        Err(_) => AutosaveOutcome::Failed,
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.welcome || this.doc.path().map(PathBuf::from) != Some(path) {
                    return;
                }
                match outcome {
                    AutosaveOutcome::ExternalConflict => {
                        this.external_change_detected = true;
                        cx.notify();
                    }
                    AutosaveOutcome::Saved(new_stamp) => {
                        if let Some(st) = new_stamp {
                            this.doc_disk_stamp = Some(st);
                        }
                        if this.doc.revision == rev {
                            this.doc.saved_revision = rev;
                        }
                        this.last_autosave_at = Some(Instant::now());
                        this.sync_active_tab_meta(cx);
                        cx.notify();
                    }
                    AutosaveOutcome::Failed => {}
                }
            });
        })
        .detach();
    }

    // ------------------------------------------------------------ 标签栏与外部修改横幅 UI

    pub(super) fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let tab_count = self.tabs.len();

        let mut bar = div()
            .id("workspace-tab-bar")
            .h(px(TABBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .px(px(8.0))
            .bg(rgb(t.bg_sidebar));

        let mut tabs_strip = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .overflow_hidden();

        for (idx, tab) in self.tabs.iter().enumerate() {
            let active = idx == self.active_tab;
            let dirty = if active {
                self.has_unsaved_changes(cx)
            } else {
                tab.dirty_cached
            };
            let ext_warn = if active {
                self.external_change_detected
            } else {
                tab.external_change
            };
            let title_display = truncate(&tab.title, 22);
            let tab_id = tab.id;

            let item = div()
                .id(("doc-tab", tab_id as usize))
                .h(px(25.0))
                .max_w(px(210.0))
                .min_w(px(84.0))
                .px(px(9.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(if active {
                    if ext_warn {
                        t.amber
                    } else {
                        t.accent
                    }
                } else {
                    t.border_hairline
                }))
                .bg(rgb(if active { t.bg_canvas } else { t.bg_frame }))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(rgb(t.bg_hover))
                    }
                })
                .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                    this.switch_to_tab(idx, window, cx);
                }))
                .child(if ext_warn {
                    div()
                        .w(px(6.0))
                        .h(px(6.0))
                        .rounded(px(3.0))
                        .bg(rgb(t.amber))
                        .flex_shrink_0()
                        .into_any_element()
                } else if dirty {
                    div()
                        .w(px(6.0))
                        .h(px(6.0))
                        .rounded(px(3.0))
                        .bg(rgb(t.accent_bar))
                        .flex_shrink_0()
                        .into_any_element()
                } else {
                    div()
                        .w(px(5.0))
                        .h(px(5.0))
                        .rounded(px(2.5))
                        .bg(rgb(if active { t.emerald } else { t.border_subtle }))
                        .flex_shrink_0()
                        .into_any_element()
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_size(px(11.0))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(rgb(if active {
                            t.text_primary
                        } else {
                            t.text_secondary
                        }))
                        .child(title_display),
                )
                .child(
                    div()
                        .id(("doc-tab-close", tab_id as usize))
                        .w(px(16.0))
                        .h(px(16.0))
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_muted))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.danger_bg)).text_color(rgb(t.danger)))
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.request_close_tab(idx, window, cx);
                        }))
                        .child("×"),
                );

            tabs_strip = tabs_strip.child(item);
        }

        // `+` 新建标签页按钮
        tabs_strip = tabs_strip.child(
            div()
                .id("tab-bar-new-btn")
                .w(px(24.0))
                .h(px(24.0))
                .mb(px(2.0))
                .ml(px(2.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(rgb(t.text_secondary))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)).text_color(rgb(t.text_primary)))
                .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                    let hint = this.tr("新建标签页 (Ctrl+T)", "New Tab (Ctrl+T)");
                    this.hovered_hint = if *hovered { Some(hint) } else { None };
                    cx.notify();
                }))
                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                    this.new_tab(window, cx);
                }))
                .child("+"),
        );

        bar = bar.child(tabs_strip);

        // 右侧轻量统计与 Ctrl+K 快捷入口
        bar = bar
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(t.text_muted))
                    .px(px(6.0))
                    .child(crate::i18n::tr_owned(
                        self.lang(),
                        format!("{tab_count} 个标签"),
                        if tab_count == 1 {
                            "1 tab".to_owned()
                        } else {
                            format!("{tab_count} tabs")
                        },
                    )),
            )
            .child(
                div()
                    .id("tab-bar-palette-btn")
                    .h(px(21.0))
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_elevated))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(10.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)).text_color(rgb(t.text_primary)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                        this.open_palette(PaletteMode::All, window, cx);
                    }))
                    .child(self.tr("命令 / 跨文件搜索", "Commands & Search"))
                    .child(
                        div()
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .bg(rgb(t.bg_frame))
                            .text_size(px(9.0))
                            .text_color(rgb(t.accent_bar))
                            .child("Ctrl+K"),
                    ),
            );

        bar
    }

    /// 检测到外部程序修改磁盘文件时的非破坏性提醒横幅。
    pub(super) fn external_change_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.external_change_detected || self.welcome {
            return None;
        }
        let t = self.theme();
        let name = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("当前文档")
            .to_owned();

        Some(
            div()
                .id("external-change-banner")
                .w_full()
                .h(px(34.0))
                .px(px(14.0))
                .bg(rgb(t.amber_soft_bg))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(rgb(t.amber))
                                .text_size(px(9.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0x111318))
                                .child(self.tr("外部变更", "External Change")),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgb(t.text_primary))
                                .child(crate::i18n::tr_owned(
                                    self.lang(),
                                    format!("「{name}」已被外部程序修改，已自动暂停自动保存以防止覆盖。"),
                                    format!("\"{name}\" changed on disk. Auto-save paused to prevent overwrite."),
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
                                .id("ext-reload-btn")
                                .h(px(23.0))
                                .px(px(9.0))
                                .rounded(px(5.0))
                                .bg(rgb(t.accent))
                                .flex()
                                .items_center()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                    this.reload_active_from_disk(window, cx);
                                }))
                                .child(self.tr("重新加载磁盘版本", "Reload from Disk")),
                        )
                        .child(
                            div()
                                .id("ext-keep-save-btn")
                                .h(px(23.0))
                                .px(px(9.0))
                                .rounded(px(5.0))
                                .bg(rgb(t.bg_elevated))
                                .border_1()
                                .border_color(rgb(t.border_subtle))
                                .flex()
                                .items_center()
                                .text_size(px(10.5))
                                .text_color(rgb(t.text_primary))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                    this.external_change_detected = false;
                                    this.save(window, cx);
                                }))
                                .child(self.tr("保留当前并覆盖保存", "Keep Mine & Save")),
                        )
                        .child(
                            div()
                                .id("ext-dismiss-btn")
                                .h(px(23.0))
                                .px(px(7.0))
                                .rounded(px(5.0))
                                .flex()
                                .items_center()
                                .text_size(px(10.5))
                                .text_color(rgb(t.text_secondary))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.refresh_disk_stamp_from_active();
                                    cx.notify();
                                }))
                                .child(self.tr("忽略", "Dismiss")),
                        ),
                )
                .into_any_element(),
        )
    }
}
