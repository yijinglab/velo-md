//! 左侧三页签侧边栏（文件树 / 实时大纲 / 跳行与遥测）。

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
    pub(super) fn nav_button(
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

    pub(super) fn tab_button(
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
                if index == 1 {
                    this.refresh_headings();
                }
                if this.sidebar_tab != index {
                    this.sidebar_tab = index;
                    if this.is_sidebar_scrollbar_dragging() {
                        this.clear_scrollbar_drag();
                    }
                    this.sidebar_scroll.set_offset(Point::new(px(0.0), px(0.0)));
                    this.schedule_sidebar_layout_sync(cx);
                    cx.notify();
                } else if index == 1 {
                    cx.notify();
                }
            }))
            .child(label)
    }

    pub(super) fn jump_card(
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
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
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
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .text_size(px(10.5))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(accent_color))
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(t.text_muted))
                            .child(format!("#{}", format_commas(block))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_secondary))
                    .child(subtitle),
            )
    }

    pub(super) fn sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let tab = self.sidebar_tab;
        let block_count = self.doc.block_count();

        let list = div()
            .id("sidebar-scroll")
            .w_full()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .on_scroll(cx.listener(|_this, _ev, _window, cx| {
                cx.notify();
            }))
            .flex()
            .flex_col()
            .pl(px(10.0))
            .pr(px(13.0))
            .pb(px(10.0));

        // 独立 `flex_shrink_0()` 内容列：确保 Taffy/Flexbox 绝不压缩带 `overflow_hidden` 的文件树行高，
        // 展开任意深度目录均可自然撑出滚动溢出并由侧栏滚动条接管。
        let mut content = div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(3.0));

        if tab == 0 {
            let folder_title = self
                .workspace_folder
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .map(|s| truncate(s, 12))
                .unwrap_or_else(|| self.tr("未打开文件夹", "No Folder Open").to_owned());

            content = content.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .px(px(4.0))
                    .py(px(3.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child(format!("WORKSPACE · {folder_title}")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id("sidebar-open-folder-btn")
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(9.5))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.open_folder_dialog(window, cx);
                                    }))
                                    .child("打开"),
                            )
                            .child(
                                div()
                                    .id("sidebar-refresh-folder-btn")
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(9.5))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.refresh_folder_tree(cx);
                                    }))
                                    .child("刷新"),
                            ),
                    ),
            );

            if self.workspace_folder.is_none() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .p(px(10.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .bg(rgb(t.bg_canvas))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(px(11.0))
                                .line_height(px(16.5))
                                .text_color(rgb(t.text_muted))
                                .child("尚未打开本地文件夹。打开工作区目录后，可在此快速浏览并切换所有 Markdown 文档。"),
                        )
                        .child(
                            div()
                                .id("sidebar-pick-folder-cta")
                                .w_full()
                                .min_w_0()
                                .flex_shrink_0()
                                .overflow_hidden()
                                .h(px(28.0))
                                .px(px(8.0))
                                .rounded(px(5.0))
                                .bg(rgb(t.accent))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                    this.open_folder_dialog(window, cx);
                                }))
                                .child("打开文件夹 (Ctrl+Shift+O)"),
                        ),
                );
            } else if self.folder_entries.is_empty() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .px(px(8.0))
                        .py(px(10.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_canvas))
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_muted))
                        .child("该文件夹下暂无 Markdown / 文本文件。"),
                );
            } else {
                let current_path = self.doc.path().map(PathBuf::from);
                let shown_count = self.folder_entries.len().min(SIDEBAR_TREE_RENDER_CAP);
                for (ei, entry) in self.folder_entries.iter().enumerate().take(shown_count) {
                    let indent = 6.0 + (entry.depth as f32) * 12.0;
                    let path_clone = entry.path.clone();
                    let is_dir = entry.is_dir;
                    let is_expanded = is_dir && self.expanded_dirs.contains(&entry.path);
                    let is_current = !is_dir && current_path.as_ref() == Some(&entry.path);
                    let max_name_chars = 30usize.saturating_sub(entry.depth * 2).max(14);
                    let label = truncate(&entry.name, max_name_chars);

                    let icon_el: AnyElement = if is_dir {
                        Icon::new(if is_expanded {
                            IconName::FolderOpen
                        } else {
                            IconName::FolderClosed
                        })
                        .xsmall()
                        .text_color(rgb(t.amber))
                        .into_any_element()
                    } else {
                        Icon::new(IconName::FileText)
                            .xsmall()
                            .text_color(rgb(if is_current {
                                t.accent_bar
                            } else {
                                t.text_muted
                            }))
                            .into_any_element()
                    };

                    content = content.child(
                        div()
                            .id(("tree-entry", ei))
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .overflow_hidden()
                            .h(px(25.0))
                            .pl(px(indent))
                            .pr(px(6.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .rounded(px(5.0))
                            .bg(rgb(if is_current {
                                t.accent_soft_bg
                            } else {
                                t.bg_sidebar
                            }))
                            .text_size(px(11.5))
                            .font_weight(if is_current || is_dir {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if is_current {
                                t.accent_bar
                            } else if is_dir {
                                t.text_primary
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                                if is_dir {
                                    this.toggle_folder_dir(path_clone.clone(), cx);
                                } else {
                                    this.request_action(
                                        PendingAction::OpenPath(path_clone.clone()),
                                        window,
                                        cx,
                                    );
                                }
                            }))
                            .child(if is_dir {
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .child(
                                        Icon::new(if is_expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .xsmall()
                                        .text_color(rgb(t.text_muted)),
                                    )
                                    .into_any_element()
                            } else {
                                div().w(px(10.0)).flex_shrink_0().into_any_element()
                            })
                            .child(div().flex_shrink_0().flex().items_center().child(icon_el))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(label),
                            ),
                    );
                }
                if self.folder_entries.len() > shown_count {
                    content = content.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .h(px(22.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(format!(
                                "… 已显示前 {} / {} 项",
                                format_commas(shown_count),
                                format_commas(self.folder_entries.len())
                            )),
                    );
                }
            }

            if !self.recent_files.is_empty() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .mt(px(10.0))
                        .px(px(4.0))
                        .py(px(3.0))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child("RECENT FILES"),
                );
                for (ri, rpath) in self.recent_files.iter().take(6).enumerate() {
                    let rname = rpath
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("文档")
                        .to_owned();
                    let target = rpath.clone();
                    content = content.child(
                        div()
                            .id(("recent-sb", ri))
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .overflow_hidden()
                            .h(px(24.0))
                            .px(px(6.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(5.0))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_secondary))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                                this.request_action(
                                    PendingAction::OpenPath(target.clone()),
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div().flex_shrink_0().flex().items_center().child(
                                    Icon::new(IconName::FileText)
                                        .xsmall()
                                        .text_color(rgb(t.text_muted)),
                                ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(truncate(&rname, 24)),
                            ),
                    );
                }
            }
        } else if tab == 1 {
            // 实时融合激活编辑块尚未提交的草稿标题，保证键入 `# 标题` 即刻显示在大纲中。
            let display_headings: Vec<HeadingEntry> = if let Some(active_ix) = self.active_block {
                let draft = self.input.read(cx).value().to_string();
                let mut draft_heads = Vec::new();
                Document::extract_headings_from_str(
                    &draft,
                    active_ix,
                    active_ix == 0,
                    &mut draft_heads,
                    64,
                );
                let mut merged = Vec::with_capacity(self.headings.len() + draft_heads.len());
                let mut inserted = false;
                for h in &self.headings {
                    if h.block == active_ix {
                        if !inserted {
                            merged.extend(draft_heads.iter().cloned());
                            inserted = true;
                        }
                        continue;
                    }
                    if !inserted && h.block > active_ix {
                        merged.extend(draft_heads.iter().cloned());
                        inserted = true;
                    }
                    merged.push(h.clone());
                }
                if !inserted {
                    merged.extend(draft_heads);
                }
                merged
            } else {
                self.headings.clone()
            };

            let focus_ix = self.active_block.or(self.selected_block);
            let active_toc_n =
                focus_ix.and_then(|fix| display_headings.iter().rposition(|h| h.block <= fix));

            content = content.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .overflow_hidden()
                    .px(px(6.0))
                    .py(px(4.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child(format!("DOCUMENT OUTLINE ({})", display_headings.len())),
                    )
                    .child(
                        div()
                            .id("outline-refresh-btn")
                            .px(px(5.0))
                            .py(px(1.5))
                            .rounded(px(4.0))
                            .bg(rgb(t.bg_elevated))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .text_size(px(9.5))
                            .text_color(rgb(t.text_secondary))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.refresh_headings();
                                cx.notify();
                            }))
                            .child(self.tr("刷新", "Refresh")),
                    ),
            );
            if display_headings.is_empty() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .px(px(8.0))
                        .py(px(10.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_canvas))
                        .text_size(px(11.0))
                        .line_height(px(16.5))
                        .text_color(rgb(t.text_muted))
                        .child(self.tr(
                            "当前文档暂无 # 或 Setext 标题，可在「指标」页签中按比例快速定位。",
                            "No # or Setext headings yet. Use the Metrics tab for instant percentage seek.",
                        )),
                );
            } else {
                let mut toc_col = div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0));
                for (n, heading) in display_headings.iter().enumerate().take(1024) {
                    let indent = 6.0 + f32::from(heading.level.saturating_sub(1).min(4)) * 9.0;
                    let block = heading.block;
                    let title = truncate(&heading.title, 140);
                    let is_h1 = heading.level == 1;
                    let is_h2 = heading.level == 2;
                    let is_current = active_toc_n == Some(n);
                    let text_sz = if is_h1 {
                        12.5
                    } else if is_h2 {
                        12.0
                    } else {
                        11.5
                    };
                    let text_lh = if is_h1 { 18.5 } else { 17.5 };
                    let dot_color = if is_current {
                        t.accent_bar
                    } else if is_h1 {
                        t.text_primary
                    } else {
                        t.border_subtle
                    };

                    toc_col = toc_col.child(
                        div()
                            .id(("toc", n))
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .py(px(5.5))
                            .pl(px(indent))
                            .pr(px(8.0))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(6.0))
                            .rounded(px(6.0))
                            .bg(rgb(if is_current {
                                t.accent_soft_bg
                            } else {
                                t.bg_sidebar
                            }))
                            .font_weight(if is_h1 || is_current {
                                FontWeight::SEMIBOLD
                            } else if is_h2 {
                                FontWeight::MEDIUM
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
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(if is_current { 3.0 } else { 4.0 }))
                                    .h(px(if is_current { 12.0 } else { 4.0 }))
                                    .mt(px(if is_current { 3.0 } else { 6.5 }))
                                    .rounded(px(2.0))
                                    .bg(rgb(dot_color)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(text_sz))
                                    .line_height(px(text_lh))
                                    .child(StyledText::new(title)),
                            ),
                    );
                }
                content = content.child(toc_col);
            }
        } else {
            let stats = self.doc.stats;
            let hard = self.doc.hard_splits.iter().filter(|h| **h).count();
            let last = block_count.saturating_sub(1);

            content = content
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .px(px(2.0))
                        .py(px(3.0))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child("VIRTUALLIST INSTANT SEEK"),
                )
                .child(self.jump_card(
                    0,
                    self.tr("文档头部 · 0%", "Document Top · 0%").to_owned(),
                    self.tr("秒达首块概览区", "Jump to opening block"),
                    0,
                    t.accent_bar,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    1,
                    self.tr("四分之一 · 25%", "Quarter · 25%").to_owned(),
                    self.tr("快速跳至前中段", "Seek to first quarter"),
                    last / 4,
                    t.emerald,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    2,
                    self.tr("文档中段 · 50%", "Midpoint · 50%").to_owned(),
                    self.tr("检验大文档中段零卡顿编辑", "Test zero-jank midpoint editing"),
                    last / 2,
                    t.accent_bar,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    3,
                    self.tr("文档尾部 · 100%", "Document End · 100%").to_owned(),
                    self.tr("零延迟触底", "Instant seek to bottom"),
                    last,
                    t.emerald,
                    t,
                    cx,
                ));

            if let Some(first_hard) = self.doc.first_hard_split_block() {
                content = content.child(self.jump_card(
                    4,
                    self.tr("⚡ 4096B 硬切区", "⚡ 4096B Hard Cap").to_owned(),
                    self.tr("直达首个超长无换行切块", "Jump to first unbroken hard split"),
                    first_hard,
                    t.amber,
                    t,
                    cx,
                ));
            }

            content = content.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .overflow_hidden()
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
                (self.tr("文件大小", "File Size"), size_str),
                (self.tr("段落块数", "Blocks"), format_commas(block_count)),
                (self.tr("4096B 硬切", "4096B Caps"), format_commas(hard)),
                (self.tr("大纲标题", "Headings"), format_commas(self.headings.len())),
                (
                    self.tr("读取 / 索引", "Read / Index"),
                    format!("{:.1} / {:.1} ms", stats.mmap_ms, stats.index_ms),
                ),
                (self.tr("Rope 构建", "Rope Build"), format!("{:.1} ms", stats.rope_ms)),
                (self.tr("总加载耗时", "Total Open"), format!("{:.1} ms", stats.total_ms)),
                (
                    self.tr("公式 LRU 池", "Math LRU"),
                    format!("{} / 1024", typst_engine::cached_count()),
                ),
            ] {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .h(px(22.0))
                        .px(px(4.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .text_size(px(11.0))
                        .child(div().flex_shrink_0().text_color(rgb(t.text_muted)).child(k))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child(v),
                        ),
                );
            }
        }

        let list = list.child(content);

        // 统一使用单一稳定相对定位容器 + 悬浮细滚动条，结合首帧估算兜底确保展开目录当帧即刻显现滚动条。
        let (_, view_h) = self.sidebar_viewport_metrics(window);
        let (_, _, show_sb_scrollbar) = self.sidebar_scrollbar_thumb_metrics(view_h);
        let mut sb_body = div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(list);

        if show_sb_scrollbar {
            sb_body = sb_body.child(self.sidebar_scrollbar(view_h, t, cx));
        }

        div()
            .w(px(SIDEBAR_WIDTH))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_sidebar))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .gap(px(3.0))
                    .p(px(3.0))
                    .m(px(10.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_frame))
                    .child(self.tab_button(self.tr("文件", "Files"), 0, t, cx))
                    .child(self.tab_button(self.tr("大纲", "Outline"), 1, t, cx))
                    .child(self.tab_button(self.tr("指标", "Metrics"), 2, t, cx)),
            )
            .child(sb_body)
            .child(div().flex_shrink_0().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            // 底部架构规格卡片
            .child(
                div()
                    .flex_shrink_0()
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

}
