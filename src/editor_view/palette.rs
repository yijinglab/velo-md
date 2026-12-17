//! 统一命令面板（`Ctrl/Cmd + K` / `Ctrl/Cmd + Shift + P`）与工作区跨文件极速全文搜索（`Ctrl/Cmd + Shift + F`）。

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
use crate::workspace_search::{self, WorkspaceSearchResult};

use super::helpers::*;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PaletteMode {
    /// 命令、当前大纲标题、工作区与最近文件综合快速跳转。
    All,
    /// 工作区跨文件多线程全文搜索。
    SearchWorkspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PaletteCommandId {
    NewTab,
    OpenFile,
    OpenFolder,
    Save,
    SaveAs,
    ReloadFromDisk,
    ToggleAutoSave,
    ViewLive,
    ViewSplit,
    ViewSource,
    ToggleDark,
    SwitchLanguage,
    ToggleZen,
    ToggleSidebar,
    ToggleToolbar,
    FindInDoc,
    ReplaceInDoc,
    WorkspaceSearch,
    ExportPdf,
    ExportHtml,
    ExportTypst,
    ExportTxt,
    PrintPreview,
    InsertLink,
    InsertImage,
    InsertTable,
    InsertCodeBlock,
    InsertMathBlock,
    DuplicateLine,
    DeleteLine,
    SelectLine,
    JoinLines,
    MoveLineUp,
    MoveLineDown,
    OpenSettings,
    CheckUpdates,
    LoadShowcase,
    LoadStress,
    ShowHelp,
    ShowAbout,
}

#[derive(Debug, Clone)]
pub(super) enum PaletteAction {
    Command(PaletteCommandId),
    OpenFile(PathBuf),
    JumpHeading(usize),
    JumpWorkspaceHit {
        path: PathBuf,
        block_ix: usize,
        line_no: usize,
    },
}

#[derive(Debug, Clone)]
pub(super) struct PaletteItem {
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) badge: &'static str,
    pub(super) shortcut: &'static str,
    pub(super) action: PaletteAction,
}

const PALETTE_COMMANDS: &[(PaletteCommandId, &str, &str, &str)] = &[
    (PaletteCommandId::NewTab, "新建空白标签页", "New blank tab", "Ctrl+T"),
    (PaletteCommandId::OpenFile, "打开本地 Markdown 文件", "Open file", "Ctrl+O"),
    (PaletteCommandId::OpenFolder, "打开工作区文件夹", "Open workspace folder", "Ctrl+Shift+O"),
    (PaletteCommandId::Save, "保存当前文档", "Atomic save", "Ctrl+S"),
    (PaletteCommandId::SaveAs, "另存为 Markdown", "Save as", "Ctrl+Shift+S"),
    (PaletteCommandId::ReloadFromDisk, "从磁盘重新加载当前文件", "Reload from disk", ""),
    (PaletteCommandId::ToggleAutoSave, "切换防抖自动保存开关", "Toggle auto-save", ""),
    (PaletteCommandId::WorkspaceSearch, "跨文件全文搜索（工作区）", "Search across files", "Ctrl+Shift+F"),
    (PaletteCommandId::FindInDoc, "当前文档内查找", "Find in document", "Ctrl+F"),
    (PaletteCommandId::ReplaceInDoc, "当前文档内查找并替换", "Find & replace", "Ctrl+H"),
    (PaletteCommandId::ViewLive, "视图：流式实时预览", "Live preview mode", "Ctrl+/"),
    (PaletteCommandId::ViewSplit, "视图：左右分栏对照", "Split side-by-side mode", "Ctrl+Shift+D"),
    (PaletteCommandId::ViewSource, "视图：无框纯源码直编", "Source code mode", "Ctrl+/"),
    (PaletteCommandId::ToggleDark, "切换暗黑极客 / 暖白纸感主题", "Toggle dark/light theme", "Ctrl+Shift+L"),
    (PaletteCommandId::SwitchLanguage, "切换界面语言（简体中文 / English）", "Switch UI language (ZH / EN)", ""),
    (PaletteCommandId::ToggleZen, "切换专注模式 (Zen Mode)", "Toggle Zen mode", "Ctrl+Shift+E"),
    (PaletteCommandId::ToggleSidebar, "折叠 / 展开左侧栏", "Toggle sidebar", "Ctrl+\\"),
    (PaletteCommandId::ToggleToolbar, "显示 / 隐藏快捷工具栏", "Toggle quick toolbar", "Ctrl+Shift+B"),
    (PaletteCommandId::InsertLink, "插入行内超链接", "Insert Markdown link", "Ctrl+Alt+K"),
    (PaletteCommandId::InsertImage, "插入本地图片", "Insert image file", "Ctrl+Shift+I"),
    (PaletteCommandId::InsertTable, "插入 Markdown 表格", "Insert GFM table", "Ctrl+Shift+T"),
    (PaletteCommandId::InsertCodeBlock, "插入代码块", "Insert fenced code block", "Ctrl+Shift+K"),
    (PaletteCommandId::InsertMathBlock, "插入块级数学公式", "Insert Typst/LaTeX math", "Ctrl+Shift+M"),
    (PaletteCommandId::MoveLineUp, "行操作：上移当前行 / 块", "Move current line / block up", "Alt+↑"),
    (PaletteCommandId::MoveLineDown, "行操作：下移当前行 / 块", "Move current line / block down", "Alt+↓"),
    (PaletteCommandId::DuplicateLine, "行操作：复制当前行", "Duplicate current line", "Ctrl+D"),
    (PaletteCommandId::DeleteLine, "行操作：删除当前行", "Delete current line", "Ctrl+Shift+Backspace"),
    (PaletteCommandId::SelectLine, "行操作：选中当前行", "Select current line", "Ctrl+L"),
    (PaletteCommandId::JoinLines, "行操作：合并下一行", "Join with next line", "Ctrl+J"),
    (PaletteCommandId::ExportPdf, "导出为出版级原生矢量 PDF (.pdf)", "Export native vector PDF via Typst", ""),
    (PaletteCommandId::ExportHtml, "导出为独立 HTML 网页", "Export standalone HTML", ""),
    (PaletteCommandId::ExportTypst, "导出为 Typst 排版源码 (.typ)", "Export Typst source", ""),
    (PaletteCommandId::ExportTxt, "导出为纯文本 (.txt)", "Export plain text", ""),
    (PaletteCommandId::PrintPreview, "系统浏览器打印预览", "Print preview", "Ctrl+P"),
    (PaletteCommandId::OpenSettings, "打开偏好设置工作台", "Open preferences", "Ctrl+,"),
    (PaletteCommandId::CheckUpdates, "检查软件更新", "Check for updates", ""),
    (PaletteCommandId::LoadShowcase, "载入交互演示文稿", "Open interactive showcase", ""),
    (PaletteCommandId::LoadStress, "运行 50MB 极限压测文档", "Open 50MB stress test", ""),
    (PaletteCommandId::ShowHelp, "查看快捷键与交互指南", "Keyboard shortcuts", "F1"),
    (PaletteCommandId::ShowAbout, "关于 Velo-MD", "About Velo-MD", ""),
];

impl EditorView {
    pub(super) fn open_palette(
        &mut self,
        mode: PaletteMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_menu = None;
        self.formula_modal = None;
        self.image_modal = None;
        self.help_open = false;
        self.about_open = false;
        self.settings_open = false;
        self.palette_open = true;
        self.palette_mode = mode;
        self.palette_selected = 0;
        self.palette_last_query.clear();
        self.palette_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        let handle = self.palette_input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        if mode == PaletteMode::All {
            self.rebuild_palette_items("");
        } else {
            self.palette_items.clear();
            self.ws_search_result = WorkspaceSearchResult::default();
            self.ws_search_loading = false;
        }
        cx.notify();
    }

    pub(super) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.palette_open {
            return;
        }
        self.palette_open = false;
        self.ws_search_gen = self.ws_search_gen.wrapping_add(1);
        self.ws_search_loading = false;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn switch_palette_mode(
        &mut self,
        mode: PaletteMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette_mode == mode {
            return;
        }
        self.palette_mode = mode;
        self.palette_selected = 0;
        let query = self.palette_input.read(cx).value().replace(['\n', '\r'], "");
        self.palette_last_query = query.clone();
        match mode {
            PaletteMode::All => {
                self.ws_search_loading = false;
                self.rebuild_palette_items(&query);
            }
            PaletteMode::SearchWorkspace => {
                self.palette_items.clear();
                self.trigger_workspace_search(query, cx);
            }
        }
        let handle = self.palette_input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_palette_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.palette_mode {
            PaletteMode::All => PaletteMode::SearchWorkspace,
            PaletteMode::SearchWorkspace => PaletteMode::All,
        };
        self.switch_palette_mode(next, window, cx);
    }

    pub(super) fn dedup_palette_key(&mut self) -> bool {
        let now = Instant::now();
        if let Some(prev) = self.palette_last_key_at {
            if now.saturating_duration_since(prev) < Duration::from_millis(24) {
                return true;
            }
        }
        self.palette_last_key_at = Some(now);
        false
    }

    pub(super) fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.palette_items.is_empty() {
            self.palette_selected = 0;
            return;
        }
        let len = self.palette_items.len() as isize;
        self.palette_selected = ((self.palette_selected as isize + delta).rem_euclid(len)) as usize;
        cx.notify();
    }

    pub(super) fn confirm_palette_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.palette_items.get(self.palette_selected).cloned() else {
            return;
        };
        self.execute_palette_item(item, window, cx);
    }

    /// 在 `render()` 中同步命令面板单行输入：清洗回车并按当前模式刷新模糊匹配或跨文件搜索。
    pub(super) fn sync_palette_input_in_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.palette_open {
            return;
        }
        let raw = self.palette_input.read(cx).value().to_string();
        if raw.contains('\n') || raw.contains('\r') {
            let cleaned = raw.replace(['\n', '\r'], "");
            self.palette_input
                .update(cx, |s, cx| s.set_value(cleaned.clone(), window, cx));
            if cleaned == self.palette_last_query {
                self.confirm_palette_selection(window, cx);
                return;
            }
            self.palette_last_query = cleaned.clone();
            self.on_palette_query_changed(cleaned, cx);
            return;
        }
        if raw != self.palette_last_query {
            self.palette_last_query = raw.clone();
            self.on_palette_query_changed(raw, cx);
        }
    }

    fn on_palette_query_changed(&mut self, query: String, cx: &mut Context<Self>) {
        self.palette_selected = 0;
        match self.palette_mode {
            PaletteMode::All => self.rebuild_palette_items(&query),
            PaletteMode::SearchWorkspace => self.trigger_workspace_search(query, cx),
        }
    }

    pub(super) fn rebuild_palette_items(&mut self, query: &str) {
        let mut scored: Vec<(i32, PaletteItem)> = Vec::with_capacity(64);
        let q = query.trim();

        let lang = self.lang();
        let is_en = lang == crate::settings::UiLang::EnUs;

        // 1. 内置命令（中英双语均可模糊检索）
        for &(id, title, sub, shortcut) in PALETTE_COMMANDS {
            let hay = format!("{title} {sub} {shortcut}");
            if let Some(score) = workspace_search::fuzzy_score(q, &hay) {
                scored.push((
                    score + 20,
                    PaletteItem {
                        title: if is_en { sub.to_owned() } else { title.to_owned() },
                        subtitle: if is_en { title.to_owned() } else { sub.to_owned() },
                        badge: if is_en { "Cmd" } else { "命令" },
                        shortcut,
                        action: PaletteAction::Command(id),
                    },
                ));
            }
        }

        // 2. 当前文档大纲标题（仅非欢迎态）
        if !self.welcome {
            for h in self.headings.iter().take(256) {
                let prefix = "#".repeat(h.level as usize);
                let hay = format!("{prefix} {}", h.title);
                if let Some(score) = workspace_search::fuzzy_score(q, &hay) {
                    if !q.is_empty() || scored.len() < 48 {
                        scored.push((
                            score + 10,
                            PaletteItem {
                                title: format!("{prefix} {}", h.title),
                                subtitle: crate::i18n::tr_owned(
                                    lang,
                                    format!("跳转至第 #{} 块", format_commas(h.block)),
                                    format!("Jump to block #{}", format_commas(h.block)),
                                ),
                                badge: if is_en { "Heading" } else { "大纲" },
                                shortcut: "",
                                action: PaletteAction::JumpHeading(h.block),
                            },
                        ));
                    }
                }
            }
        }

        // 3. 工作区文件与最近文件（去重）
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        for entry in &self.folder_entries {
            if entry.is_dir || !seen_paths.insert(entry.path.clone()) {
                continue;
            }
            let rel = self
                .workspace_folder
                .as_deref()
                .and_then(|r| entry.path.strip_prefix(r).ok())
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| entry.name.clone());
            if let Some(score) = workspace_search::fuzzy_score(q, &rel) {
                if !q.is_empty() || seen_paths.len() <= 16 {
                    scored.push((
                        score + 5,
                        PaletteItem {
                            title: entry.name.clone(),
                            subtitle: rel,
                            badge: if is_en { "File" } else { "工作区" },
                            shortcut: "",
                            action: PaletteAction::OpenFile(entry.path.clone()),
                        },
                    ));
                }
            }
        }

        for path in &self.recent_files {
            if !seen_paths.insert(path.clone()) {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Document")
                .to_owned();
            let full = path.to_string_lossy().into_owned();
            let hay = format!("{name} {full}");
            if let Some(score) = workspace_search::fuzzy_score(q, &hay) {
                scored.push((
                    score,
                    PaletteItem {
                        title: name,
                        subtitle: truncate(&full, 62),
                        badge: if is_en { "Recent" } else { "最近" },
                        shortcut: "",
                        action: PaletteAction::OpenFile(path.clone()),
                    },
                ));
            }
        }

        if !q.is_empty() {
            scored.sort_by(|a, b| b.0.cmp(&a.0));
        }
        scored.truncate(40);
        self.palette_items = scored.into_iter().map(|(_, item)| item).collect();
        if self.palette_selected >= self.palette_items.len() {
            self.palette_selected = 0;
        }
    }

    pub(super) fn trigger_workspace_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.ws_search_gen = self.ws_search_gen.wrapping_add(1);
        let my_gen = self.ws_search_gen;
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            self.ws_search_loading = false;
            self.ws_search_result = WorkspaceSearchResult::default();
            self.palette_items.clear();
            cx.notify();
            return;
        }

        self.ws_search_loading = true;
        let root = self.workspace_folder.clone();
        let mut extra: Vec<PathBuf> = self
            .tabs
            .iter()
            .filter_map(|t| t.path.clone())
            .collect();
        if let Some(cur) = self.doc.path() {
            extra.push(cur.to_path_buf());
        }
        extra.extend(self.recent_files.iter().cloned());

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            executor.timer(Duration::from_millis(120)).await;
            let still_valid = this
                .update(cx, |this, _cx| {
                    this.palette_open
                        && this.palette_mode == PaletteMode::SearchWorkspace
                        && this.ws_search_gen == my_gen
                })
                .unwrap_or(false);
            if !still_valid {
                return;
            }
            let res = executor
                .spawn(async move {
                    workspace_search::search_workspace(root.as_deref(), &extra, &trimmed, 120)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.ws_search_gen != my_gen {
                    return;
                }
                this.ws_search_loading = false;
                this.palette_items = res
                    .hits
                    .iter()
                    .map(|h| PaletteItem {
                        title: format!("{} : L{}", h.rel_path, h.line_no),
                        subtitle: h.snippet.clone(),
                        badge: "命中",
                        shortcut: "",
                        action: PaletteAction::JumpWorkspaceHit {
                            path: h.path.clone(),
                            block_ix: h.block_ix,
                            line_no: h.line_no,
                        },
                    })
                    .collect();
                this.ws_search_result = res;
                this.palette_selected = 0;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn execute_palette_item(
        &mut self,
        item: PaletteItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_palette(window, cx);
        match item.action {
            PaletteAction::Command(cmd) => self.run_palette_command(cmd, window, cx),
            PaletteAction::OpenFile(path) => {
                self.open_path_now(path, window, cx);
            }
            PaletteAction::JumpHeading(block) => {
                if !self.welcome {
                    self.jump_to_block(block, ScrollStrategy::Top, window, cx);
                }
            }
            PaletteAction::JumpWorkspaceHit {
                path,
                block_ix,
                line_no,
            } => {
                let already_active =
                    !self.welcome && self.doc.path().is_some_and(|p| p == path.as_path());
                if !already_active {
                    self.open_path_now(path, window, cx);
                }
                if !self.welcome && self.doc.block_count() > 0 {
                    let target = block_ix.min(self.doc.block_count() - 1);
                    self.jump_to_block(target, ScrollStrategy::Center, window, cx);
                    self.show_toast(format!("已定位至第 {line_no} 行（约第 #{} 块）", target), false);
                }
            }
        }
    }

    fn run_palette_command(
        &mut self,
        cmd: PaletteCommandId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd {
            PaletteCommandId::NewTab => self.new_tab(window, cx),
            PaletteCommandId::OpenFile => self.open_dialog_now(window, cx),
            PaletteCommandId::OpenFolder => self.open_folder_dialog(window, cx),
            PaletteCommandId::Save => {
                if !self.welcome {
                    self.save(window, cx);
                }
            }
            PaletteCommandId::SaveAs => {
                if !self.welcome {
                    self.save_as(window, cx);
                }
            }
            PaletteCommandId::ReloadFromDisk => {
                if !self.welcome {
                    self.reload_active_from_disk(window, cx);
                }
            }
            PaletteCommandId::ToggleAutoSave => {
                self.settings.auto_save_enabled = !self.settings.auto_save_enabled;
                let enabled = self.settings.auto_save_enabled;
                self.save_settings_with_toast(false, cx);
                self.show_toast(
                    if enabled {
                        format!(
                            "✓ 已开启防抖自动保存（{} ms）",
                            self.settings.auto_save_delay_ms
                        )
                    } else {
                        "已关闭自动保存（请使用 Ctrl+S 手动保存）".to_owned()
                    },
                    false,
                );
                cx.notify();
            }
            PaletteCommandId::WorkspaceSearch => {
                self.open_palette(PaletteMode::SearchWorkspace, window, cx);
            }
            PaletteCommandId::FindInDoc => {
                if !self.welcome {
                    self.open_search(false, window, cx);
                }
            }
            PaletteCommandId::ReplaceInDoc => {
                if !self.welcome {
                    self.open_search(true, window, cx);
                }
            }
            PaletteCommandId::ViewLive => {
                if !self.welcome {
                    self.set_view_mode(ViewMode::Live, window, cx);
                }
            }
            PaletteCommandId::ViewSplit => {
                if !self.welcome {
                    self.set_view_mode(ViewMode::Split, window, cx);
                }
            }
            PaletteCommandId::ViewSource => {
                if !self.welcome {
                    self.set_view_mode(ViewMode::Source, window, cx);
                }
            }
            PaletteCommandId::ToggleDark => self.set_dark_mode(!self.dark, cx),
            PaletteCommandId::SwitchLanguage => self.toggle_language(cx),
            PaletteCommandId::ToggleZen => {
                if !self.welcome {
                    self.zen_mode = !self.zen_mode;
                    cx.notify();
                }
            }
            PaletteCommandId::ToggleSidebar => {
                if !self.welcome {
                    self.zen_mode = false;
                    self.sidebar_open = !self.sidebar_open;
                    cx.notify();
                }
            }
            PaletteCommandId::ToggleToolbar => {
                if !self.welcome {
                    self.toolbar_open = !self.toolbar_open;
                    cx.notify();
                }
            }
            PaletteCommandId::InsertLink => {
                self.apply_inline_action(InlineFormat::Link, window, cx);
            }
            PaletteCommandId::InsertImage => self.insert_image_dialog(window, cx),
            PaletteCommandId::InsertTable => {
                self.apply_block_action(BlockFormat::Table, window, cx);
            }
            PaletteCommandId::InsertCodeBlock => {
                self.apply_block_action(BlockFormat::CodeBlock, window, cx);
            }
            PaletteCommandId::InsertMathBlock => {
                self.apply_block_action(BlockFormat::MathBlock, window, cx);
            }
            PaletteCommandId::DuplicateLine => {
                self.duplicate_active_lines(false, window, cx);
            }
            PaletteCommandId::DeleteLine => {
                self.delete_active_lines(window, cx);
            }
            PaletteCommandId::SelectLine => {
                self.select_active_line(window, cx);
            }
            PaletteCommandId::JoinLines => {
                self.join_active_lines(window, cx);
            }
            PaletteCommandId::MoveLineUp => {
                self.move_lines_or_block_vertical(-1, window, cx);
            }
            PaletteCommandId::MoveLineDown => {
                self.move_lines_or_block_vertical(1, window, cx);
            }
            PaletteCommandId::ExportPdf => self.export_pdf_dialog(window, cx),
            PaletteCommandId::ExportHtml => self.export_html_dialog(window, cx),
            PaletteCommandId::ExportTypst => self.export_typst_dialog(window, cx),
            PaletteCommandId::ExportTxt => self.export_txt_dialog(window, cx),
            PaletteCommandId::PrintPreview => self.print_document(window, cx),
            PaletteCommandId::OpenSettings => self.open_settings(window, cx),
            PaletteCommandId::CheckUpdates => {
                self.about_open = true;
                self.trigger_update_check(true, cx);
            }
            PaletteCommandId::LoadShowcase => self.load_showcase_now(window, cx),
            PaletteCommandId::LoadStress => self.load_stress_now(window, cx),
            PaletteCommandId::ShowHelp => {
                self.help_open = true;
                cx.notify();
            }
            PaletteCommandId::ShowAbout => {
                self.about_open = true;
                cx.notify();
            }
        }
    }

    pub(super) fn palette_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let is_ws = self.palette_mode == PaletteMode::SearchWorkspace;
        let total = self.palette_items.len();
        let sel = self.palette_selected.min(total.saturating_sub(1));

        // 视窗切片：最多展示 10 行，滚动随选中项自动跟随。
        const VISIBLE_ROWS: usize = 10;
        let win_start = if total <= VISIBLE_ROWS {
            0
        } else {
            sel.saturating_sub(VISIBLE_ROWS / 2)
                .min(total - VISIBLE_ROWS)
        };
        let win_end = (win_start + VISIBLE_ROWS).min(total);

        let lang = self.lang();
        let status_line = if is_ws {
            if self.ws_search_loading {
                self.tr("正在多线程扫描工作区文件…", "Scanning workspace files in parallel…")
                    .to_owned()
            } else if self.palette_last_query.trim().is_empty() {
                if let Some(dir) = self.workspace_folder.as_ref() {
                    let dir_name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("Folder");
                    crate::i18n::tr_owned(
                        lang,
                        format!("输入关键词搜索工作区「{dir_name}」与已打开文档（支持中英文与忽略大小写）"),
                        format!("Type to search workspace \"{dir_name}\" & open tabs (case-insensitive)"),
                    )
                } else {
                    self.tr(
                        "输入关键词搜索已打开标签页与最近文档（Ctrl+Shift+O 可打开工作区文件夹）",
                        "Type to search open tabs & recent files (Ctrl+Shift+O to open workspace folder)",
                    )
                    .to_owned()
                }
            } else {
                let r = &self.ws_search_result;
                crate::i18n::tr_owned(
                    lang,
                    format!(
                        "命中 {} 处（扫描 {} 个文件 · {:.1} ms{}）",
                        format_commas(r.total_hits),
                        r.files_scanned,
                        r.elapsed_ms,
                        if r.truncated { " · 已截断前 120 条" } else { "" }
                    ),
                    format!(
                        "{} matches ({} files · {:.1} ms{})",
                        format_commas(r.total_hits),
                        r.files_scanned,
                        r.elapsed_ms,
                        if r.truncated { " · top 120 shown" } else { "" }
                    ),
                )
            }
        } else {
            crate::i18n::tr_owned(
                lang,
                format!("共 {total} 条匹配 · ↑/↓ 选择 · Enter 执行 · Tab 切换跨文件搜索 · Esc 关闭"),
                format!("{total} results · ↑/↓ Select · Enter Run · Tab Workspace Search · Esc Close"),
            )
        };

        let mut list = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .p(px(6.0));

        if total == 0 {
            list = list.child(
                div()
                    .w_full()
                    .py(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(rgb(t.text_muted))
                    .child(if is_ws {
                        if self.palette_last_query.trim().is_empty() {
                            self.tr("输入关键词开始跨文件全文搜索", "Type a keyword to search across workspace files")
                        } else if self.ws_search_loading {
                            self.tr("检索中…", "Searching…")
                        } else {
                            self.tr("未找到匹配内容", "No matching content found")
                        }
                    } else {
                        self.tr("无匹配命令、大纲或文件", "No matching commands, headings, or files")
                    }),
            );
        } else {
            for idx in win_start..win_end {
                let item = &self.palette_items[idx];
                let is_sel = idx == sel;
                let item_click = item.clone();
                let (badge_fg, badge_bg) = match item.badge {
                    "命令" | "Cmd" => (t.accent_bar, t.accent_soft_bg),
                    "大纲" | "Heading" => (t.emerald, t.emerald_soft_bg),
                    "命中" | "Match" => (t.amber, t.amber_soft_bg),
                    _ => (t.text_secondary, t.bg_frame),
                };

                list = list.child(
                    div()
                        .id(("palette-row", idx))
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .bg(rgb(if is_sel {
                            t.accent_soft_bg
                        } else {
                            t.bg_elevated
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(rgb(if is_sel { t.accent_soft_bg } else { t.bg_hover }))
                        })
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.execute_palette_item(item_click.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(rgb(badge_bg))
                                        .text_size(px(9.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(badge_fg))
                                        .flex_shrink_0()
                                        .child(item.badge),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.0))
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .font_weight(if is_sel {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .text_color(rgb(t.text_primary))
                                                .child(truncate(&item.title, 58)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(rgb(t.text_muted))
                                                .child(truncate(&item.subtitle, 76)),
                                        ),
                                ),
                        )
                        .child(if !item.shortcut.is_empty() {
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(rgb(t.bg_frame))
                                .border_1()
                                .border_color(rgb(t.border_hairline))
                                .text_size(px(9.5))
                                .text_color(rgb(t.text_secondary))
                                .flex_shrink_0()
                                .child(item.shortcut)
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        }),
                );
            }
        }

        div()
            .id("palette-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .flex_col()
            .items_center()
            .pt(px(68.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.close_palette(window, cx);
            }))
            .child(
                div()
                    .id("palette-dialog")
                    .w(px(660.0))
                    .max_w(px(740.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 顶部模式切换胶囊
                    .child(
                        div()
                            .w_full()
                            .px(px(12.0))
                            .py(px(8.0))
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
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id("palette-tab-all")
                                            .px(px(10.0))
                                            .py(px(4.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(if !is_ws {
                                                t.accent_soft_bg
                                            } else {
                                                t.bg_frame
                                            }))
                                            .text_size(px(11.0))
                                            .font_weight(if !is_ws {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(if !is_ws {
                                                t.accent_bar
                                            } else {
                                                t.text_secondary
                                            }))
                                            .cursor_pointer()
                                            .on_click(cx.listener(
                                                |this, _ev: &ClickEvent, window, cx| {
                                                    this.switch_palette_mode(
                                                        PaletteMode::All,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child(self.tr("⌘K 命令 / 大纲 / 文件", "⌘K Commands / Outline / Files")),
                                    )
                                    .child(
                                        div()
                                            .id("palette-tab-ws")
                                            .px(px(10.0))
                                            .py(px(4.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(if is_ws {
                                                t.accent_soft_bg
                                            } else {
                                                t.bg_frame
                                            }))
                                            .text_size(px(11.0))
                                            .font_weight(if is_ws {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(if is_ws {
                                                t.accent_bar
                                            } else {
                                                t.text_secondary
                                            }))
                                            .cursor_pointer()
                                            .on_click(cx.listener(
                                                |this, _ev: &ClickEvent, window, cx| {
                                                    this.switch_palette_mode(
                                                        PaletteMode::SearchWorkspace,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child(self.tr("⇧⌘F 工作区跨文件搜索", "⇧⌘F Workspace Search")),
                                    ),
                            )
                            .child(
                                div()
                                    .id("palette-close-x")
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_muted))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.close_palette(window, cx);
                                    }))
                                    .child("Esc"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 自动聚焦单行输入框（捕获上下/回车/Tab/Esc，彻底避免换行污染）
                    .child(
                        div()
                            .w_full()
                            .px(px(12.0))
                            .py(px(9.0))
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .capture_action(cx.listener(
                                |this, _a: &MoveUp, _window, cx| {
                                    if !this.dedup_palette_key() {
                                        this.move_palette_selection(-1, cx);
                                    }
                                    cx.stop_propagation();
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _a: &MoveDown, _window, cx| {
                                    if !this.dedup_palette_key() {
                                        this.move_palette_selection(1, cx);
                                    }
                                    cx.stop_propagation();
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _a: &Enter, window, cx| {
                                    if !this.dedup_palette_key() {
                                        this.confirm_palette_selection(window, cx);
                                    }
                                    cx.stop_propagation();
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _a: &Escape, window, cx| {
                                    this.close_palette(window, cx);
                                    cx.stop_propagation();
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _a: &IndentInline, window, cx| {
                                    if !this.dedup_palette_key() {
                                        this.toggle_palette_mode(window, cx);
                                    }
                                    cx.stop_propagation();
                                },
                            ))
                            .capture_key_down(cx.listener(
                                |this, ev: &KeyDownEvent, window, cx| {
                                    let k = ev.keystroke.key.as_str();
                                    match k {
                                        "escape" => {
                                            this.close_palette(window, cx);
                                            cx.stop_propagation();
                                        }
                                        "up" => {
                                            if !this.dedup_palette_key() {
                                                this.move_palette_selection(-1, cx);
                                            }
                                            cx.stop_propagation();
                                        }
                                        "down" => {
                                            if !this.dedup_palette_key() {
                                                this.move_palette_selection(1, cx);
                                            }
                                            cx.stop_propagation();
                                        }
                                        "enter" => {
                                            if !this.dedup_palette_key() {
                                                this.confirm_palette_selection(window, cx);
                                            }
                                            cx.stop_propagation();
                                        }
                                        "tab" => {
                                            if !this.dedup_palette_key() {
                                                this.toggle_palette_mode(window, cx);
                                            }
                                            cx.stop_propagation();
                                        }
                                        _ => {}
                                    }
                                },
                            ))
                            .child(
                                Icon::new(IconName::Search)
                                    .small()
                                    .text_color(rgb(t.accent_bar)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .child(Textarea::new(&self.palette_input).h(px(28.0))),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 匹配结果列表
                    .child(list)
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 底部状态与统计条
                    .child(
                        div()
                            .w_full()
                            .px(px(12.0))
                            .py(px(6.0))
                            .bg(rgb(t.bg_frame))
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(status_line),
                    ),
            )
    }
}
