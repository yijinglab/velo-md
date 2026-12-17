//! 快捷格式应用、文本排版度量与虚拟列表行高计算。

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
    // ------------------------------------------------------------ 快捷格式与块级排版操作

    pub(super) fn apply_inline_action(&mut self, fmt: InlineFormat, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || self.doc.block_count() == 0 {
            return;
        }
        if self.active_block.is_some() {
            self.sync_active_draft_history(cx);
            let val = self.input.read(cx).value().to_string();
            let sel = self.input.read(cx).selected_range();
            let s = formatting::clamp_char_boundary(&val, sel.start);
            let e = formatting::clamp_char_boundary(&val, sel.end).max(s);
            if s == e && matches!(fmt, InlineFormat::Clear) {
                let cleaned = formatting::strip_inline_markers(&val);
                self.input
                    .update(cx, |state, cx| state.set_value(cleaned, &mut *window, cx));
            } else {
                let rep = formatting::inline_replacement_for_selection(&val[s..e], fmt);
                self.input
                    .update(cx, |state, cx| state.replace(rep, &mut *window, cx));
            }
            let next_val = self.input.read(cx).value().to_string();
            let next_cur = self.input.read(cx).cursor();
            self.record_active_discrete_step(next_val, next_cur);
            let handle = self.input.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            cx.notify();
            return;
        }

        let target = self
            .selected_block
            .unwrap_or(0)
            .min(self.doc.block_count().saturating_sub(1));
        if matches!(fmt, InlineFormat::Clear) {
            let body = self.doc.edit_text(target);
            let cleaned = formatting::strip_inline_markers(&body);
            self.commit_block_body(target, &cleaned, cx);
            self.show_toast("✓ 已清除当前块行内格式标记", false);
            return;
        }

        self.activate_block(target, window, cx);
        let rep = formatting::inline_replacement_for_selection("", fmt);
        self.input
            .update(cx, |state, cx| state.replace(rep, &mut *window, cx));
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn apply_block_action(&mut self, fmt: BlockFormat, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || self.doc.block_count() == 0 {
            return;
        }
        if let Some(ix) = self.active_block {
            self.sync_active_draft_history(cx);
            let (body, sel) = {
                let state = self.input.read(cx);
                (state.value().to_string(), state.selected_range())
            };
            if let Some((next, next_sel)) = apply_line_block_format_if_multiline(&body, sel, fmt) {
                self.input.update(cx, |state, cx| {
                    state.set_value(next.clone(), &mut *window, cx);
                    state.set_selected_range(next_sel.clone(), cx);
                });
                self.record_active_discrete_step(next.clone(), next_sel.end);
                self.update_active_row_height_for_text(ix, &next);
                let handle = self.input.read(cx).focus_handle(cx);
                handle.focus(window, cx);
                cx.notify();
                return;
            }
            match formatting::apply_block_format(&body, fmt) {
                BlockOutcome::ModifyCurrent(next) => {
                    let active_h = if self.view_mode == ViewMode::Source {
                        self.source_editor_and_row_height(ix, &next, self.last_source_content_w).1
                    } else {
                        let lines = next.split('\n').count().max(1);
                        let base_h = self.base_heights.get(ix).copied().unwrap_or(172.0);
                        ((lines as f32) * 21.0 + 124.0)
                            .clamp(172.0, 650.0)
                            .max(base_h.min(650.0))
                    };
                    let next_cur = next.len();
                    self.input
                        .update(cx, |state, cx| state.set_value(next.clone(), &mut *window, cx));
                    self.record_active_discrete_step(next, next_cur);
                    self.set_item_height(ix, active_h);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                    cx.notify();
                }
                BlockOutcome::InsertNew(tpl) => {
                    let committed = self.commit_active_block(None, cx);
                    self.insert_template_after(committed, &tpl, fmt != BlockFormat::HorizontalRule, window, cx);
                }
            }
            return;
        }

        let target = self
            .selected_block
            .unwrap_or(0)
            .min(self.doc.block_count().saturating_sub(1));
        let body = self.doc.edit_text(target);
        let was_empty = body.trim().is_empty();
        match formatting::apply_block_format(&body, fmt) {
            BlockOutcome::ModifyCurrent(next) => {
                self.commit_block_body(target, &next, cx);
                if was_empty
                    && matches!(
                        fmt,
                        BlockFormat::CodeBlock | BlockFormat::MathBlock | BlockFormat::Table
                    )
                {
                    self.activate_block(target, window, cx);
                }
            }
            BlockOutcome::InsertNew(tpl) => {
                self.insert_template_after(
                    Some(target),
                    &tpl,
                    fmt != BlockFormat::HorizontalRule,
                    window,
                    cx,
                );
            }
        }
    }

    pub(super) fn insert_template_after(
        &mut self,
        after: Option<usize>,
        tpl: &str,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_ix = self.doc.insert_block_after(after, tpl);
        self.splice_heights(new_ix, 0, 1);
        self.parsed_cache.clear();
        self.refresh_headings_after_edit(new_ix, 0, 1, text_may_contain_heading(tpl));
        self.selected_block = Some(new_ix);
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
        if activate {
            self.activate_block(new_ix, window, cx);
        } else {
            cx.notify();
        }
    }

    /// 直接把新正文写回第 `ix` 块（保留原有空行分隔符并增量更新行高与大纲）。
    pub(super) fn commit_block_body(&mut self, ix: usize, new_body: &str, cx: &mut Context<Self>) {
        if ix >= self.doc.block_count() {
            return;
        }
        let raw = self.doc.block_text(ix);
        let body = raw.trim_end_matches(&['\n', '\r'][..]);
        let separator = &raw[body.len()..];
        let new_text = if separator.is_empty() {
            format!("{new_body}\n\n")
        } else {
            format!("{new_body}{separator}")
        };
        let maybe_heading =
            text_may_contain_heading(&raw) || text_may_contain_heading(&new_text);
        if let Some(edit) = self.doc.replace_block(ix, &new_text) {
            self.splice_heights(ix, 1, edit.new_blocks);
            self.parsed_cache.clear();
            self.refresh_headings_after_edit(ix, 1, edit.new_blocks, maybe_heading);
            cx.notify();
        }
    }

    // ------------------------------------------------------------ 增量行高与 AST 缓存

    /// 纯源码模式字号与行高（与用户自定义排版字号联动）。
    pub(super) fn source_metrics(&self) -> (f32, f32) {
        let tm = self.settings.typography_metrics();
        let font_px = (tm.body_size() - 0.5).clamp(12.0, 25.0);
        let line_h = (font_px * 1.56).round().max(19.0);
        (font_px, line_h)
    }

    /// 计算纯源码模式居中栏内部可用文本宽度（逻辑像素）。
    pub(super) fn source_content_width(&self, window: &Window) -> f32 {
        let win_w = window.viewport_size().width.as_f32();
        let sidebar_w = if self.sidebar_open && !self.zen_mode {
            SIDEBAR_WIDTH + 1.0
        } else {
            0.0
        };
        let canvas_w = (win_w - sidebar_w - 16.0).max(260.0);
        let col_outer = (canvas_w - 32.0).clamp(220.0, SOURCE_COLUMN_WIDTH);
        (col_outer - 24.0).max(160.0)
    }

    /// 纯源码模式下块尾视觉留白：4096B 硬切续块零缝隙衔接，普通空行分块保留自然段距。
    pub(super) fn source_trailing_gap(&self, ix: usize) -> f32 {
        if self.doc.hard_splits.get(ix).copied().unwrap_or(false) {
            0.0
        } else {
            (self.source_metrics().1 * 0.72).round()
        }
    }

    pub(super) fn char_visual_width(ch: char, font_px: f32) -> f32 {
        if ch == '\t' {
            font_px * 2.4
        } else if ch.is_ascii() {
            font_px * 0.60
        } else {
            font_px * 1.05
        }
    }

    /// 将文本按硬换行与视觉软折行切分为有效 UTF-8 字节区间（保留末尾 `\n` 产生的空行）。
    pub(super) fn source_visual_lines(text: &str, avail_w: f32, font_px: f32) -> Vec<Range<usize>> {
        let eff_w = (avail_w * 0.94).max(48.0);
        let mut out = Vec::new();
        let mut line_start = 0usize;
        for raw_line in text.split('\n') {
            let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let line_end = line_start + trimmed.len();
            if trimmed.is_empty() {
                out.push(line_start..line_end);
            } else {
                let mut row_start = line_start;
                let mut cur_w = 0.0f32;
                for (rel_off, ch) in trimmed.char_indices() {
                    let ch_w = Self::char_visual_width(ch, font_px);
                    if cur_w + ch_w > eff_w && cur_w > 0.0 {
                        let split_at = line_start + rel_off;
                        out.push(row_start..split_at);
                        row_start = split_at;
                        cur_w = ch_w;
                    } else {
                        cur_w += ch_w;
                    }
                }
                out.push(row_start..line_end);
            }
            line_start += raw_line.len() + 1;
        }
        if out.is_empty() {
            out.push(0..0);
        }
        out
    }

    pub(super) fn visual_width_of_slice(slice: &str, font_px: f32) -> f32 {
        slice
            .chars()
            .filter(|&c| c != '\r' && c != '\n')
            .map(|c| Self::char_visual_width(c, font_px))
            .sum()
    }

    /// 给定目标视觉行与水平像素偏移 `target_x`，定位最接近的合法 UTF-8 字符边界字节偏移。
    pub(super) fn byte_offset_at_visual_x(
        text: &str,
        row: Range<usize>,
        target_x: f32,
        font_px: f32,
    ) -> usize {
        let start = formatting::clamp_char_boundary(text, row.start.min(text.len()));
        let end = formatting::clamp_char_boundary(text, row.end.min(text.len())).max(start);
        if target_x <= 0.5 || start == end {
            return start;
        }
        let mut acc_w = 0.0f32;
        for (rel_off, ch) in text[start..end].char_indices() {
            let ch_w = Self::char_visual_width(ch, font_px);
            if acc_w + ch_w * 0.5 >= target_x {
                return start + rel_off;
            }
            acc_w += ch_w;
        }
        end
    }

    pub(super) fn visual_row_for_cursor(vlines: &[Range<usize>], cursor: usize) -> usize {
        for (idx, r) in vlines.iter().enumerate() {
            if cursor < r.end {
                return idx;
            }
            if cursor == r.end {
                if idx + 1 == vlines.len() || vlines[idx + 1].start > r.end {
                    return idx;
                }
            }
        }
        vlines.len().saturating_sub(1)
    }

    /// 计算纯源码模式下单块的 `(文本区高度, 整行含段距高度)`，非激活态与激活态共享同一套几何公式实现 0px 跳动。
    pub(super) fn source_editor_and_row_height(&self, ix: usize, text: &str, avail_w: f32) -> (f32, f32) {
        let (font_px, line_h) = self.source_metrics();
        let vrows = Self::source_visual_lines(text, avail_w, font_px).len().max(1);
        let editor_h = (vrows as f32) * line_h + 6.0;
        let gap = self.source_trailing_gap(ix);
        let row_h = (editor_h + gap).clamp(line_h + 6.0, 4800.0);
        (editor_h, row_h)
    }

    pub(super) fn maybe_sync_source_block_height(&mut self, ix: usize, body: &str, source_w: f32) -> bool {
        if self.active_block == Some(ix) || self.view_mode != ViewMode::Source {
            return false;
        }
        let (_, target_h) = self.source_editor_and_row_height(ix, body, source_w);
        let current = self
            .item_sizes
            .get(ix)
            .map(|s| s.height.as_f32())
            .unwrap_or(0.0);
        if (target_h - current).abs() > 1.5 {
            self.set_item_height(ix, target_h);
            return true;
        }
        false
    }

    pub(super) fn display_height_for(&self, ix: usize, base_h: f32) -> f32 {
        match self.view_mode {
            ViewMode::Live => base_h,
            ViewMode::Split => (base_h * 1.18 + 14.0).max(52.0),
            ViewMode::Source => {
                if self.doc.block_count() <= 4096 {
                    let body = self.doc.edit_text(ix);
                    return self
                        .source_editor_and_row_height(ix, &body, self.last_source_content_w)
                        .1;
                }
                let (_, line_h) = self.source_metrics();
                let gap = self.source_trailing_gap(ix);
                let lines = self
                    .doc
                    .blocks
                    .get(ix)
                    .map(|b| (b.len() / 80).max(1))
                    .unwrap_or(1);
                ((lines as f32) * line_h + 6.0 + gap).clamp(line_h + 6.0, 4800.0)
            }
        }
    }

    pub(super) fn rebuild_all_heights(&mut self) {
        let tm = self.settings.typography_metrics();
        self.base_heights = self.doc.estimate_all_heights_with_metrics(tm);
        let active = self.active_block;
        let mut sizes = Vec::with_capacity(self.base_heights.len());
        for (i, &base_h) in self.base_heights.iter().enumerate() {
            let disp = self.display_height_for(i, base_h);
            let h = if Some(i) == active {
                self.active_height_for(i, disp)
            } else {
                disp
            };
            sizes.push(Size::new(px(0.0), px(h)));
        }
        self.item_sizes = Rc::new(sizes);
    }

    pub(super) fn active_height_for(&self, ix: usize, base_h: f32) -> f32 {
        let text = self.doc.edit_text(ix);
        if self.view_mode == ViewMode::Source {
            return self
                .source_editor_and_row_height(ix, &text, self.last_source_content_w)
                .1;
        }
        let lines = text.split('\n').count().max(1);
        ((lines as f32) * 21.0 + 124.0)
            .clamp(172.0, 650.0)
            .max(base_h.min(650.0))
    }

    /// 计算双栏模式下 `(backdrop_left, left_pane_w, right_pane_w, divider_left_in_backdrop, avail_panes_w)`。
    pub(super) fn split_pane_metrics(&self, window: &Window) -> (f32, f32, f32, f32, f32) {
        const ROW_PAD_X: f32 = 14.0;
        const DIVIDER_W: f32 = 12.0;
        let bounds = self.scroll_handle.base_handle().bounds();
        let (backdrop_left, backdrop_w) = if bounds.size.width.as_f32() > 100.0 {
            (bounds.origin.x.as_f32(), bounds.size.width.as_f32())
        } else {
            let win_w = window.viewport_size().width.as_f32();
            let sidebar_w = if self.sidebar_open && !self.zen_mode {
                SIDEBAR_WIDTH + 1.0
            } else {
                0.0
            };
            (sidebar_w, (win_w - sidebar_w - 16.0).max(260.0))
        };
        let avail = (backdrop_w - ROW_PAD_X * 2.0 - DIVIDER_W).max(200.0);
        let min_pane = 140.0f32.min(avail * 0.45);
        let ratio = self.split_ratio.clamp(0.22, 0.78);
        let left_pane_w = (avail * ratio)
            .round()
            .clamp(min_pane, (avail - min_pane).max(min_pane));
        let right_pane_w = (avail - left_pane_w).max(min_pane);
        let divider_left = ROW_PAD_X + left_pane_w;
        (backdrop_left, left_pane_w, right_pane_w, divider_left, avail)
    }

    /// 计算当前预览栏的实际内部排版宽度（逻辑像素），随窗口宽度、侧栏开关与分栏拖拽比例自适应。
    pub(super) fn preview_content_width(&self, window: &Window) -> f32 {
        match self.view_mode {
            ViewMode::Split => {
                let (_, _, right_pane_w, _, _) = self.split_pane_metrics(window);
                (right_pane_w - 26.0).max(120.0)
            }
            ViewMode::Live | ViewMode::Source => {
                let win_w = window.viewport_size().width.as_f32();
                let sidebar_w = if self.sidebar_open && !self.zen_mode {
                    SIDEBAR_WIDTH + 1.0
                } else {
                    0.0
                };
                let canvas_w = (win_w - sidebar_w - 16.0).max(260.0);
                let col_outer = (canvas_w - 32.0).clamp(220.0, COLUMN_WIDTH);
                (col_outer - 26.0).max(180.0)
            }
        }
    }

    pub(super) fn image_card_height(&self, src: &str, width_hint: Option<f32>) -> f32 {
        let (col_max_w, col_max_h) = self.image_column_limits();
        let scale_factor = self.last_scale_factor;
        let (_source, mkey, key, _target_px_w) = self.resolve_image_keys(src, scale_factor);
        if let Some(meta) = self.image_metas.get(&mkey) {
            let (_, lh) = image_engine::compute_logical_size(
                meta.orig_w,
                meta.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            lh + 58.0
        } else if let Some(entry) = self.images.peek(&key) {
            let (_, lh) = image_engine::compute_logical_size(
                entry.orig_w,
                entry.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            lh + 58.0
        } else if self.image_errors.contains_key(&key) {
            108.0
        } else {
            248.0
        }
    }

    /// 精确测量一段行内元素在 `avail_w` 逻辑像素宽度下的视觉折行数与附加图片/公式高度。
    pub(super) fn measure_inline_metrics(
        &self,
        items: &[InlineItem],
        avail_w: f32,
        font_px: f32,
        bold_base: bool,
    ) -> (usize, f32, bool) {
        if items.is_empty() {
            return (1, 0.0, false);
        }
        let eff_w = (avail_w * 0.88).max(36.0);
        let mut cur_w = 0.0f32;
        let mut lines = 1usize;
        let mut extra_h = 0.0f32;
        let mut has_img = false;
        let mut has_text = false;

        for item in items {
            match item {
                InlineItem::Text { text, style } => {
                    has_text = true;
                    let weight_factor = if bold_base
                        || matches!(
                            style,
                            SpanStyle::Bold | SpanStyle::BoldItalic | SpanStyle::Heading(_)
                        ) {
                        1.06
                    } else {
                        1.0
                    };
                    if matches!(style, SpanStyle::Code) {
                        cur_w += 8.0;
                    }
                    for ch in text.chars() {
                        if ch == '\n' {
                            lines += 1;
                            cur_w = 0.0;
                        } else if ch != '\r' {
                            let ch_w = if ch.is_ascii() {
                                font_px * 0.58
                            } else {
                                font_px * 1.04
                            } * weight_factor;
                            if cur_w + ch_w > eff_w && cur_w > 0.0 {
                                lines += 1;
                                cur_w = ch_w;
                            } else {
                                cur_w += ch_w;
                            }
                        }
                    }
                }
                InlineItem::Math { latex, display } => {
                    has_text = true;
                    let key =
                        typst_engine::formula_key(latex, *display, self.last_scale_factor, self.dark);
                    let (mw, mh) = if let Some(e) = self.formulas.get(&key) {
                        (e.logical_w + 10.0, e.logical_h + 4.0)
                    } else {
                        (
                            (latex.len() as f32 * 7.5 + 18.0).clamp(26.0, 260.0),
                            font_px * 1.4,
                        )
                    };
                    if cur_w + mw > eff_w && cur_w > 0.0 {
                        lines += 1;
                        cur_w = mw;
                    } else {
                        cur_w += mw;
                    }
                    if mh > font_px * 1.65 {
                        extra_h += (mh - font_px * 1.55).min(32.0);
                    }
                }
                InlineItem::Image {
                    src, width_hint, ..
                } => {
                    has_img = true;
                    extra_h += self.image_card_height(src, *width_hint) + 8.0;
                    if cur_w > 0.0 {
                        lines += 1;
                        cur_w = 0.0;
                    }
                }
            }
        }

        if !has_text && has_img {
            return (0, extra_h, true);
        }
        (lines.max(1), extra_h, has_img)
    }

    /// 按已解析的 `RichBlock` AST 与当前实际栏宽/排版设置精确计算块渲染高度，彻底杜绝多行表格/列表/混合块裁切。
    pub(super) fn compute_rich_block_height(&self, block: &RichBlock, content_w: f32) -> (f32, bool) {
        let tm = self.settings.typography_metrics();
        let pad_v = (tm.paragraph_gap * 0.5 + 3.0).clamp(2.0, 20.0);
        let node_gap = tm.paragraph_gap.clamp(2.0, 32.0);
        let mut total = pad_v * 2.0 + 6.0;
        let mut has_images = false;
        if block.nodes.len() > 1 {
            total += (block.nodes.len() - 1) as f32 * node_gap;
        }
        let body_sz = tm.body_size();
        let body_lh = tm.body_line_h();
        let (list_sz, list_lh) = tm.list_metrics();
        let (quote_sz, quote_lh) = tm.quote_metrics();
        let (tbl_sz, tbl_lh) = tm.table_metrics();

        for (node_idx, node) in block.nodes.iter().enumerate() {
            match node {
                RichNode::Heading { level, content } => {
                    let (size, line_h) = tm.heading_metrics(*level);
                    let (lines, extra, img) =
                        self.measure_inline_metrics(content, content_w, size, true);
                    has_images |= img;
                    let underline = if *level <= 2 { 8.0 } else { 2.0 };
                    total += lines as f32 * line_h + underline + extra;
                }
                RichNode::Paragraph { content } => {
                    let (lines, extra, img) =
                        self.measure_inline_metrics(content, content_w, body_sz, false);
                    has_images |= img;
                    total += lines as f32 * body_lh + 2.0 + extra;
                }
                RichNode::List { items } => {
                    let mut list_h = (items.len().saturating_sub(1) as f32) * 5.0;
                    for item in items {
                        let indent = f32::from(item.depth) * 18.0 + 28.0;
                        let item_w = (content_w - indent).max(64.0);
                        let (lines, extra, img) =
                            self.measure_inline_metrics(&item.content, item_w, list_sz, false);
                        has_images |= img;
                        let text_h = if lines == 0 && img {
                            0.0
                        } else {
                            (lines as f32 * list_lh).max(list_lh)
                        };
                        list_h += text_h + extra;
                    }
                    total += list_h + 4.0;
                }
                RichNode::Quote { lines } => {
                    let quote_w = (content_w - 33.0).max(64.0);
                    let mut q_h = 16.0 + (lines.len().saturating_sub(1) as f32) * 4.0;
                    for line in lines {
                        let (l_count, extra, img) =
                            self.measure_inline_metrics(line, quote_w, quote_sz, false);
                        has_images |= img;
                        q_h += l_count as f32 * quote_lh + extra;
                    }
                    total += q_h;
                }
                RichNode::Table { headers, rows } => {
                    let col_count = headers
                        .len()
                        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                        .max(1);
                    let cell_w = ((content_w - (col_count + 1) as f32) / col_count as f32 - 20.0)
                        .max(36.0);
                    // 含表格顶部工具栏（28px）+ 1px 底部分割线 + 边框余量（6px）。
                    let mut tbl_h = 35.0f32;
                    let hdr_lh = (tbl_lh - 0.5).max(16.0);
                    if !headers.is_empty() {
                        let mut row_h = (hdr_lh + 12.0).max(30.0);
                        for cell in headers {
                            let (l_count, extra, img) =
                                self.measure_inline_metrics(cell, cell_w, tbl_sz, true);
                            has_images |= img;
                            row_h = row_h.max(l_count as f32 * hdr_lh + 13.0 + extra);
                        }
                        tbl_h += row_h;
                    }
                    for (ri, row) in rows.iter().enumerate() {
                        let mut row_h = (tbl_lh + 11.0).max(29.5);
                        for cell in row {
                            let (l_count, extra, img) =
                                self.measure_inline_metrics(cell, cell_w, tbl_sz, false);
                            has_images |= img;
                            row_h = row_h.max(l_count as f32 * tbl_lh + 12.0 + extra);
                        }
                        if !headers.is_empty() || ri > 0 {
                            tbl_h += 1.0;
                        }
                        tbl_h += row_h;
                    }
                    total += tbl_h;
                }
                RichNode::CodeBlock { code, .. } => {
                    let code_w = (content_w - 26.0).max(80.0);
                    let chars_per_line = ((code_w / 7.4).floor() as usize).max(12);
                    let mut visual_lines = 0usize;
                    for line in code.lines() {
                        visual_lines += line.chars().count().div_ceil(chars_per_line).max(1);
                    }
                    total += (visual_lines.max(1) as f32 * 18.5 + 50.0).clamp(76.0, 4800.0);
                }
                RichNode::DisplayMath { latex } => {
                    let key =
                        typst_engine::formula_key(latex, true, self.last_scale_factor, self.dark);
                    let mh = self
                        .formulas
                        .get(&key)
                        .map(|e| (e.logical_h + 44.0).clamp(84.0, 440.0))
                        .unwrap_or(104.0);
                    total += mh;
                }
                RichNode::Image {
                    src, width_hint, ..
                } => {
                    has_images = true;
                    total += self.image_card_height(src, *width_hint);
                }
                RichNode::Rule => {
                    total += 18.0;
                }
                RichNode::Alert { lines, .. } => {
                    let quote_w = (content_w - 36.0).max(64.0);
                    let mut a_h = 40.0 + (lines.len().saturating_sub(1) as f32) * 4.0;
                    for line in lines {
                        let (l_count, extra, img) =
                            self.measure_inline_metrics(line, quote_w, quote_sz, false);
                        has_images |= img;
                        a_h += l_count as f32 * quote_lh + extra;
                    }
                    total += a_h;
                }
                RichNode::Details { body_lines, .. } => {
                    let is_open = self.expanded_details.contains(&(0, node_idx))
                        || self.expanded_details.iter().any(|&(_, ni)| ni == node_idx);
                    if is_open {
                        let body_h = (body_lines.len().max(1) as f32) * body_lh + 18.0;
                        total += 42.0 + body_h;
                    } else {
                        total += 42.0;
                    }
                }
                RichNode::Frontmatter { entries } => {
                    let rows = entries.len().div_ceil(2).max(1);
                    total += 38.0 + (rows as f32) * 26.0 + 12.0;
                }
                RichNode::FootnoteDef { content, .. } => {
                    let (lines, extra, img) =
                        self.measure_inline_metrics(content, (content_w - 48.0).max(80.0), quote_sz, false);
                    has_images |= img;
                    total += lines as f32 * quote_lh + 14.0 + extra;
                }
                RichNode::Mermaid { code } => {
                    let key =
                        crate::mermaid::mermaid_key(code, self.last_scale_factor, self.dark);
                    let mh = self
                        .formulas
                        .get(&key)
                        .map(|e| (e.logical_h + 62.0).clamp(110.0, 680.0))
                        .unwrap_or(168.0);
                    total += mh;
                }
            }
        }

        (total.clamp(28.0, 4800.0), has_images)
    }

    /// 视口级 AST 精确行高自校准：涵盖多行 GFM 表格、嵌套列表、混合节点块、代码块、公式与 0-CLS 图片。
    pub(super) fn maybe_sync_rich_block_height(
        &mut self,
        ix: usize,
        block: &RichBlock,
        content_w: f32,
    ) -> bool {
        if self.active_block == Some(ix) || self.view_mode == ViewMode::Source {
            return false;
        }
        let (mut target_h, has_images) = self.compute_rich_block_height(block, content_w);
        if self.view_mode == ViewMode::Split {
            let raw = self.doc.edit_text(ix);
            let src_w = (self.last_split_left_w - 66.0).max(80.0);
            let src_lines: usize = raw
                .lines()
                .map(|l| {
                    let mut ascii = 0usize;
                    let mut non_ascii = 0usize;
                    for ch in l.chars() {
                        if ch.is_ascii() {
                            ascii += 1;
                        } else {
                            non_ascii += 1;
                        }
                    }
                    let w = (non_ascii as f32) * 13.0 + (ascii as f32) * 7.5;
                    ((w / (src_w * 0.92).max(36.0)).ceil() as usize).max(1)
                })
                .sum::<usize>()
                .max(1);
            let src_h = (src_lines as f32 * 19.0 + 30.0).clamp(52.0, 4800.0);
            target_h = target_h.max(src_h);
        }
        let current = self
            .item_sizes
            .get(ix)
            .map(|s| s.height.as_f32())
            .unwrap_or(0.0);
        let should_update = if has_images {
            (target_h - current).abs() > 6.0
        } else {
            target_h > current + 3.0 || current > target_h + 32.0
        };
        if should_update {
            if self.view_mode == ViewMode::Live {
                if let Some(slot) = self.base_heights.get_mut(ix) {
                    *slot = target_h;
                }
            }
            self.set_item_height(ix, target_h);
            return true;
        }
        false
    }

    pub(super) fn set_item_height(&mut self, ix: usize, height: f32) {
        let sizes = Rc::make_mut(&mut self.item_sizes);
        if let Some(slot) = sizes.get_mut(ix) {
            slot.height = px(height);
        }
    }

    /// 局部更新被编辑/插入/删除区间的行高表，避免在 50 万块文档上全表重算。
    /// 若检测到长度漂移则自动全表自愈重算，杜绝虚拟列表越界 panic。
    pub(super) fn splice_heights(&mut self, ix: usize, old_count: usize, new_count: usize) {
        let tm = self.settings.typography_metrics();
        let mut new_base = Vec::with_capacity(new_count);
        let mut new_sizes = Vec::with_capacity(new_count);
        for k in 0..new_count {
            let h = self.doc.estimate_single_height_with_metrics(ix + k, tm);
            let disp = self.display_height_for(ix + k, h);
            new_base.push(h);
            new_sizes.push(Size::new(px(0.0), px(disp)));
        }
        let base_start = ix.min(self.base_heights.len());
        let base_end = base_start.saturating_add(old_count).min(self.base_heights.len());
        self.base_heights.splice(base_start..base_end, new_base);
        let sizes = Rc::make_mut(&mut self.item_sizes);
        let size_start = ix.min(sizes.len());
        let size_end = size_start.saturating_add(old_count).min(sizes.len());
        sizes.splice(size_start..size_end, new_sizes);
        if self.base_heights.len() != self.doc.block_count()
            || self.item_sizes.len() != self.doc.block_count()
        {
            self.rebuild_all_heights();
        }
    }

    /// 获取或解析单块的 RichBlock（按 `(ix, revision)` 走视口级 128 项 LRU 缓存）。
    ///
    /// 对于超过 4096B 硬上限切分出的大围栏代码块续块（不含开头的 ```` ``` ````），
    /// 自动还原为 `RichNode::CodeBlock`，防止大代码块后半段退化为普通正文。
    pub(super) fn rich_block_for(&mut self, ix: usize) -> Arc<RichBlock> {
        let key = (ix, self.doc.revision);
        if let Some(cached) = self.parsed_cache.get(&key) {
            return cached.clone();
        }
        let text = self.doc.block_text(ix);
        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let parsed = if is_code_chunk && !starts_with_fence_marker(&text) {
            let code = strip_trailing_closing_fence(&text);
            Arc::new(RichBlock {
                nodes: vec![RichNode::CodeBlock {
                    lang: "code (续)".to_owned(),
                    code,
                }],
            })
        } else if !is_code_chunk
            && ix > 0
            && self.doc.hard_splits.get(ix - 1).copied().unwrap_or(false)
        {
            let prev_cols = self
                .parsed_cache
                .peek(&(ix - 1, self.doc.revision))
                .and_then(|prev| {
                    prev.nodes.last().and_then(|n| match n {
                        RichNode::Table { headers, rows } => {
                            let c = headers
                                .len()
                                .max(rows.first().map(|r| r.len()).unwrap_or(0));
                            (c > 0).then_some(c)
                        }
                        _ => None,
                    })
                });
            if let Some(cont_tbl) = markdown::parse_headless_table_continuation(&text, prev_cols) {
                Arc::new(cont_tbl)
            } else {
                Arc::new(markdown::parse_rich_block(&text))
            }
        } else {
            Arc::new(markdown::parse_rich_block(&text))
        };
        self.parsed_cache.put(key, parsed.clone());
        parsed
    }

}
