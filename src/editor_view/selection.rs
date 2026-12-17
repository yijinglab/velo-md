//! 120Hz 滚动条拖拽、分栏线调节与跨模式文本拖拽选区。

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
    // ------------------------------------------------------------------ 画布、右侧滚动条与多行富文本渲染

    /// 计算主画布在窗口坐标系中的 `(top_y, viewport_height)`，供右侧滚动条点击与拖拽精确映射。
    pub(super) fn canvas_viewport_metrics(&self, window: &Window) -> (f32, f32) {
        let bounds = self.scroll_handle.base_handle().bounds();
        let measured_h = bounds.size.height.as_f32();
        if measured_h > 40.0 {
            return (bounds.origin.y.as_f32(), measured_h);
        }
        let mut top = MENUBAR_HEIGHT + 1.0;
        if self.toolbar_open && !self.zen_mode {
            top += TOOLBAR_HEIGHT + 1.0;
        }
        if !self.zen_mode && !self.tabs.is_empty() {
            top += TABBAR_HEIGHT + 1.0;
        }
        if self.external_change_detected {
            top += 35.0;
        }
        if self.search_open {
            top += if self.replace_open { 75.0 } else { 41.0 };
        }
        let bottom = STATUSBAR_HEIGHT + 1.0;
        let win_h = window.viewport_size().height.as_f32();
        let h = (win_h - top - bottom).max(80.0);
        (top, h)
    }

    /// 计算右侧滚动条滑块的 `(thumb_top, thumb_height, scrollable)`。
    pub(super) fn scrollbar_thumb_metrics(&self, track_h: f32) -> (f32, f32, bool) {
        let base = self.scroll_handle.base_handle();
        let max_y = base.max_offset().y.as_f32().max(0.0);
        let cur_y = (-base.offset().y.as_f32()).clamp(0.0, max_y);
        let pad = 4.0f32;
        let rail_h = (track_h - pad * 2.0).max(28.0);

        let effective_max = if max_y > 0.5 {
            max_y
        } else if self.doc.block_count() <= 2048 {
            let total_h: f32 = self.item_sizes.iter().map(|s| s.height.as_f32()).sum();
            (total_h - track_h).max(0.0)
        } else {
            ((self.doc.block_count() as f32) * 48.0 - track_h).max(0.0)
        };

        if effective_max <= 1.0 {
            return (pad, rail_h, false);
        }

        let content_h = track_h + effective_max;
        let thumb_h = ((track_h / content_h) * rail_h).clamp(36.0, rail_h);
        let ratio = if max_y > 0.5 {
            (cur_y / max_y).clamp(0.0, 1.0)
        } else {
            let v_start = self.visible_window.0.load(Ordering::Relaxed);
            let denom = self.doc.block_count().saturating_sub(1).max(1) as f32;
            (v_start as f32 / denom).clamp(0.0, 1.0)
        };
        let travel = (rail_h - thumb_h).max(0.0);
        (pad + ratio * travel, thumb_h, true)
    }

    /// 按像素增量平滑滚动主画布（供滚动条轨道滚轮转发与 PageUp/PageDown 复用）。
    pub(super) fn scroll_canvas_by_pixels(&mut self, delta_y: f32) {
        let base = self.scroll_handle.base_handle();
        let max_y = base.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            let next_y = (base.offset().y.as_f32() + delta_y).clamp(-max_y, 0.0);
            base.set_offset(Point::new(px(0.0), px(next_y)));
        }
    }

    /// 按 `[0.0, 1.0]` 比例将画布滚动到目标位置（支持 50 万块极速拖拽与小文档亚像素平滑定位）。
    pub(super) fn scroll_canvas_to_ratio(&mut self, ratio: f32) {
        let clamped = ratio.clamp(0.0, 1.0);
        let base = self.scroll_handle.base_handle();
        let max_y = base.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            base.set_offset(Point::new(px(0.0), px(-(clamped * max_y))));
        } else if self.doc.block_count() > 1 {
            let last = self.doc.block_count() - 1;
            let target = ((clamped * last as f32).round() as usize).min(last);
            let strategy = if clamped >= 0.995 {
                ScrollStrategy::Bottom
            } else {
                ScrollStrategy::Top
            };
            self.scroll_handle.scroll_to_item(target, strategy);
        }
    }

    /// 计算左侧边栏滚动区在窗口坐标系中的 `(top_y, viewport_height)`，供大纲/文件树滚动条拖拽映射。
    pub(super) fn sidebar_viewport_metrics(&self, window: &Window) -> (f32, f32) {
        let bounds = self.sidebar_scroll.bounds();
        let measured_h = bounds.size.height.as_f32();
        if measured_h > 40.0 {
            return (bounds.origin.y.as_f32(), measured_h);
        }
        let (canvas_top, canvas_h) = self.canvas_viewport_metrics(window);
        let sb_top = canvas_top + 52.0;
        let sb_h = (canvas_h - 148.0).max(80.0);
        (sb_top, sb_h)
    }

    pub(super) fn estimated_sidebar_content_height(&self) -> f32 {
        estimate_sidebar_tab_content_height(
            self.sidebar_tab,
            self.workspace_folder.is_some(),
            self.folder_entries.len(),
            self.recent_files.len(),
            self.headings.len(),
            self.doc.first_hard_split_block().is_some(),
        )
    }

    pub(super) fn clamp_sidebar_scroll_offset(&self) {
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        let cur = self.sidebar_scroll.offset().y.as_f32();
        let clamped = cur.clamp(-max_y, 0.0);
        if (clamped - cur).abs() > 0.5 {
            self.sidebar_scroll
                .set_offset(Point::new(px(0.0), px(clamped)));
        }
    }

    /// 目录展开/折叠或切页签后在下一帧排版完成后校准侧栏滚动偏移与滑块尺寸。
    pub(super) fn schedule_sidebar_layout_sync(&self, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(Duration::from_millis(16));
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                this.clamp_sidebar_scroll_offset();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 计算左侧边栏滚动条滑块的 `(thumb_top, thumb_height, scrollable)`。
    pub(super) fn sidebar_scrollbar_thumb_metrics(&self, track_h: f32) -> (f32, f32, bool) {
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        let pad = 4.0f32;
        let rail_h = (track_h - pad * 2.0).max(24.0);
        let effective_max = if max_y > 0.5 {
            max_y
        } else {
            (self.estimated_sidebar_content_height() - track_h).max(0.0)
        };
        if effective_max <= 1.0 {
            return (pad, rail_h, false);
        }
        let cur_y = (-self.sidebar_scroll.offset().y.as_f32()).clamp(0.0, effective_max);
        let thumb_h = ((track_h / (track_h + effective_max)) * rail_h).clamp(24.0, rail_h);
        let ratio = (cur_y / effective_max).clamp(0.0, 1.0);
        let travel = (rail_h - thumb_h).max(0.0);
        (pad + ratio * travel, thumb_h, true)
    }

    /// 按像素增量滚动左侧边栏（供侧栏滚动条轨道滚轮转发使用）。
    pub(super) fn scroll_sidebar_by_pixels(&mut self, delta_y: f32) {
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            let next_y = (self.sidebar_scroll.offset().y.as_f32() + delta_y).clamp(-max_y, 0.0);
            self.sidebar_scroll.set_offset(Point::new(px(0.0), px(next_y)));
        }
    }

    /// 按 `[0.0, 1.0]` 比例将左侧边栏（大纲 / 文件树 / 指标）滚动到目标位置。
    pub(super) fn scroll_sidebar_to_ratio(&mut self, ratio: f32) {
        let clamped = ratio.clamp(0.0, 1.0);
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            self.sidebar_scroll
                .set_offset(Point::new(px(0.0), px(-(clamped * max_y))));
        }
    }

    pub(super) fn is_canvas_scrollbar_dragging(&self) -> bool {
        matches!(
            self.scrollbar_drag,
            Some(d) if d.target == ScrollbarTarget::Canvas
        )
    }

    pub(super) fn is_sidebar_scrollbar_dragging(&self) -> bool {
        matches!(
            self.scrollbar_drag,
            Some(d) if d.target == ScrollbarTarget::Sidebar
        )
    }

    pub(super) fn is_split_divider_dragging(&self) -> bool {
        matches!(
            self.scrollbar_drag,
            Some(d) if d.target == ScrollbarTarget::SplitDivider
        )
    }

    pub(super) fn is_drag_selecting(&self) -> bool {
        self.drag_select.is_some_and(|d| d.promoted)
    }

    pub(super) fn clear_drag_select(&mut self) {
        self.drag_select = None;
        self.drag_select_flag.set(false);
        self.drag_select_gen = self.drag_select_gen.wrapping_add(1);
    }

    pub(super) fn clear_canvas_selection(&mut self) {
        self.canvas_selection = None;
        self.clear_drag_select();
    }

    pub(super) fn should_suppress_click_activate(&self) -> bool {
        self.suppress_click_activate_until
            .is_some_and(|until| Instant::now() < until)
    }

    pub(super) fn start_drag_select(
        &mut self,
        anchor: CanvasSelectionPoint,
        source_pane: bool,
        mx: f32,
        my: f32,
        deferred_source_multi: bool,
    ) {
        self.drag_select_gen = self.drag_select_gen.wrapping_add(1);
        let generation = self.drag_select_gen;
        let now = Instant::now();
        self.drag_select = Some(DragSelectState {
            anchor,
            source_pane,
            start_x: mx,
            start_y: my,
            last_x: mx,
            last_y: my,
            promoted: false,
            deferred_source_multi,
            last_notify: now,
            last_autoscroll: now,
            trailing_scheduled: false,
            generation,
        });
        self.drag_select_flag.set(true);
    }

    pub(super) fn request_coalesced_select_notify(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.drag_select.as_mut() else {
            return;
        };
        const SELECT_FRAME_INTERVAL: Duration = Duration::from_millis(8);
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(drag.last_notify);
        if elapsed >= SELECT_FRAME_INTERVAL {
            drag.last_notify = now;
            drag.trailing_scheduled = false;
            cx.notify();
            return;
        }
        if drag.trailing_scheduled {
            return;
        }
        drag.trailing_scheduled = true;
        let generation = drag.generation;
        let delay = SELECT_FRAME_INTERVAL - elapsed;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            executor.timer(delay).await;
            this.update(cx, |this, cx| {
                let Some(d) = this.drag_select.as_mut() else {
                    return;
                };
                if d.generation != generation || !d.trailing_scheduled {
                    return;
                }
                d.trailing_scheduled = false;
                d.last_notify = Instant::now();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn block_selection_byte_range(
        &self,
        ix: usize,
        source_pane: bool,
        text: &str,
    ) -> Option<Range<usize>> {
        let sel = self.canvas_selection?;
        if sel.source_pane != source_pane || sel.is_empty() {
            return None;
        }
        let (start, end) = sel.ordered();
        if ix < start.block_ix || ix > end.block_ix {
            return None;
        }
        let len = text.len();
        let s = if ix == start.block_ix {
            formatting::clamp_char_boundary(text, start.offset.min(len))
        } else {
            0
        };
        let e = if ix == end.block_ix {
            formatting::clamp_char_boundary(text, end.offset.min(len))
        } else {
            len
        };
        (s < e).then_some(s..e)
    }

    pub(super) fn is_block_in_canvas_selection(&self, ix: usize, source_pane: bool) -> bool {
        let Some(sel) = self.canvas_selection else {
            return false;
        };
        if sel.source_pane != source_pane || sel.is_empty() {
            return false;
        }
        let (start, end) = sel.ordered();
        ix >= start.block_ix && ix <= end.block_ix
    }

    pub(super) fn block_plain_text_for_selection(&mut self, ix: usize, source_pane: bool) -> String {
        if ix >= self.doc.block_count() {
            return String::new();
        }
        if source_pane {
            return self.doc.edit_text(ix);
        }
        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let is_hard_split = self.doc.hard_splits.get(ix).copied().unwrap_or(false)
            && !is_code_chunk
            && markdown::is_unbroken_hard_chunk(self.doc.block_text(ix).as_bytes());
        if is_hard_split {
            return truncate(&self.doc.row_text(ix), 190);
        }
        let block = self.rich_block_for(ix);
        collect_rich_block_plain_text(&block)
    }

    pub(super) fn map_pointer_to_block_offset(
        &mut self,
        ix: usize,
        source_pane: bool,
        mx: f32,
        my: f32,
        box_x: f32,
        box_y: f32,
        box_w: f32,
        box_h: f32,
    ) -> usize {
        if ix >= self.doc.block_count() {
            return 0;
        }
        if source_pane {
            let text = self.doc.edit_text(ix);
            if text.is_empty() {
                return 0;
            }
            if my < box_y {
                return 0;
            }
            if my > box_y + box_h {
                return text.len();
            }
            let (font_px, line_h, pad_x, pad_top, avail_w) = if self.view_mode == ViewMode::Source {
                let (fp, lh) = self.source_metrics();
                (fp, lh, 12.0, 3.0, (box_w - 24.0).max(60.0))
            } else {
                (12.5, 19.0, 56.0, 10.0, (box_w - 66.0).max(60.0))
            };
            let local_x = (mx - box_x - pad_x).max(0.0);
            let local_y = (my - box_y - pad_top).max(0.0);
            let vlines = Self::source_visual_lines(&text, avail_w, font_px);
            if local_y >= (vlines.len() as f32) * line_h {
                return text.len();
            }
            let row_idx = ((local_y / line_h.max(1.0)).floor() as usize)
                .min(vlines.len().saturating_sub(1));
            return Self::byte_offset_at_visual_x(&text, vlines[row_idx].clone(), local_x, font_px);
        }

        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let is_hard_split = self.doc.hard_splits.get(ix).copied().unwrap_or(false)
            && !is_code_chunk
            && markdown::is_unbroken_hard_chunk(self.doc.block_text(ix).as_bytes());
        if is_hard_split {
            let snippet = truncate(&self.doc.row_text(ix), 190);
            if my < box_y {
                return 0;
            }
            if my > box_y + box_h {
                return snippet.len();
            }
            let frac = ((mx - box_x - 20.0) / (box_w - 40.0).max(20.0)).clamp(0.0, 1.0);
            return formatting::clamp_char_boundary(
                &snippet,
                ((snippet.len() as f32) * frac) as usize,
            );
        }

        let block = self.rich_block_for(ix);
        let plain = collect_rich_block_plain_text(&block);
        if plain.is_empty() {
            return 0;
        }
        if my < box_y {
            return 0;
        }
        if my > box_y + box_h {
            return plain.len();
        }

        let tm = self.settings.typography_metrics();
        let pad_v = (tm.paragraph_gap * 0.5 + 3.0).clamp(2.0, 20.0);

        // 单一表格块：按行列网格精准映射指针到单元格内字节偏移，避免把横向多列误当纵向行。
        if block.nodes.len() == 1 {
            if let Some(RichNode::Table { headers, rows }) = block.nodes.first() {
                let col_count = headers
                    .len()
                    .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                    .max(1);
                let total_rows = (rows.len() + usize::from(!headers.is_empty())).max(1);
                let body_top = box_y + pad_v + 29.0;
                let body_h = (box_h - pad_v * 2.0 - 29.0).max(24.0);
                let row_idx = (((my - body_top) / body_h).clamp(0.0, 0.9999) * total_rows as f32)
                    .floor() as usize;
                let row_idx = row_idx.min(total_rows - 1);
                let table_w = (box_w - 24.0).max(60.0);
                let col_w = (table_w / col_count as f32).max(24.0);
                let rel_x = (mx - box_x - 12.0).clamp(0.0, table_w);
                let col_idx = ((rel_x / col_w).floor() as usize).min(col_count - 1);
                let cell_local_x = (rel_x - col_idx as f32 * col_w - 10.0).max(0.0);
                let (tbl_sz, _) = tm.table_metrics();

                let mut line_start = 0usize;
                for (ri, line) in plain.split('\n').enumerate() {
                    if ri == row_idx {
                        let mut cell_start = line_start;
                        for (ci, cell_str) in line.split('\t').enumerate() {
                            if ci == col_idx {
                                let cell_end = cell_start + cell_str.len();
                                return Self::byte_offset_at_visual_x(
                                    &plain,
                                    cell_start..cell_end,
                                    cell_local_x,
                                    tbl_sz,
                                );
                            }
                            cell_start += cell_str.len() + 1;
                        }
                        return line_start + line.len();
                    }
                    line_start += line.len() + 1;
                }
                return plain.len();
            }
        }

        let (font_px, line_h, pad_x, pad_top) = match block.nodes.first() {
            Some(RichNode::Heading { level, .. }) if block.nodes.len() == 1 => {
                let (sz, lh) = tm.heading_metrics(*level);
                (sz, lh, 12.0, pad_v)
            }
            Some(RichNode::CodeBlock { .. }) if block.nodes.len() == 1 => {
                (12.0, 18.5, 24.0, pad_v + 38.0)
            }
            Some(RichNode::Quote { .. }) if block.nodes.len() == 1 => {
                let (sz, lh) = tm.quote_metrics();
                (sz, lh, 35.0, pad_v + 8.0)
            }
            Some(RichNode::List { .. }) if block.nodes.len() == 1 => {
                let (sz, lh) = tm.list_metrics();
                (sz, lh, 34.0, pad_v)
            }
            _ => (tm.body_size(), tm.body_line_h(), 12.0, pad_v),
        };

        let avail_w = (box_w - pad_x - 12.0).max(60.0);
        let local_x = (mx - box_x - pad_x).max(0.0);
        let local_y = (my - box_y - pad_top).max(0.0);
        let vlines = Self::source_visual_lines(&plain, avail_w, font_px);
        if local_y >= (vlines.len() as f32) * line_h {
            return plain.len();
        }
        let row_idx = ((local_y / line_h.max(1.0)).floor() as usize)
            .min(vlines.len().saturating_sub(1));
        Self::byte_offset_at_visual_x(&plain, vlines[row_idx].clone(), local_x, font_px)
    }

    pub(super) fn resolve_pointer_to_selection_point(
        &mut self,
        source_pane: bool,
        mx: f32,
        my: f32,
    ) -> Option<CanvasSelectionPoint> {
        let boxes: Vec<RowHitBox> = self
            .visible_row_bounds
            .try_borrow()
            .map(|list| {
                list.iter()
                    .copied()
                    .filter(|b| b.source_pane == source_pane)
                    .collect()
            })
            .unwrap_or_default();
        if boxes.is_empty() {
            return None;
        }
        // 1) 直接命中某行垂直区间
        if let Some(hit) = boxes.iter().find(|b| my >= b.y && my <= b.y + b.h) {
            let off = self.map_pointer_to_block_offset(
                hit.ix,
                source_pane,
                mx,
                my,
                hit.x,
                hit.y,
                hit.w,
                hit.h,
            );
            return Some(CanvasSelectionPoint {
                block_ix: hit.ix,
                offset: off,
            });
        }
        // 2) 越出视口上边界 -> 锁定最上方可见块开头；越出下边界 -> 锁定最下方可见块末尾
        let top = boxes
            .iter()
            .copied()
            .min_by(|a, b| a.y.total_cmp(&b.y))?;
        let bot = boxes
            .iter()
            .copied()
            .max_by(|a, b| (a.y + a.h).total_cmp(&(b.y + b.h)))?;
        if my < top.y {
            return Some(CanvasSelectionPoint {
                block_ix: top.ix,
                offset: 0,
            });
        }
        if my > bot.y + bot.h {
            let end_len = self.block_plain_text_for_selection(bot.ix, source_pane).len();
            return Some(CanvasSelectionPoint {
                block_ix: bot.ix,
                offset: end_len,
            });
        }
        // 3) 落在相邻行极小缝隙内 -> 选距离最近的一行
        let nearest = boxes.iter().copied().min_by(|a, b| {
            let da = if my < a.y {
                a.y - my
            } else {
                (my - (a.y + a.h)).max(0.0)
            };
            let db = if my < b.y {
                b.y - my
            } else {
                (my - (b.y + b.h)).max(0.0)
            };
            da.total_cmp(&db)
        })?;
        let off = self.map_pointer_to_block_offset(
            nearest.ix,
            source_pane,
            mx,
            my,
            nearest.x,
            nearest.y,
            nearest.w,
            nearest.h,
        );
        Some(CanvasSelectionPoint {
            block_ix: nearest.ix,
            offset: off,
        })
    }

    pub(super) fn selected_plain_text(&mut self) -> Option<String> {
        let sel = self.canvas_selection?;
        if sel.is_empty() || self.doc.block_count() == 0 {
            return None;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        if s_ix > e_ix {
            return None;
        }
        if s_ix == 0 && e_ix == last_valid && self.doc.block_count() > 512 {
            return Some(self.doc.full_text());
        }
        let use_raw_fast = e_ix - s_ix > 512;
        let mut parts = Vec::with_capacity((e_ix - s_ix + 1).min(1024));
        for ix in s_ix..=e_ix {
            let text = if use_raw_fast || sel.source_pane {
                self.doc.edit_text(ix)
            } else {
                self.block_plain_text_for_selection(ix, false)
            };
            let s = if ix == s_ix {
                formatting::clamp_char_boundary(&text, start.offset.min(text.len()))
            } else {
                0
            };
            let e = if ix == e_ix {
                formatting::clamp_char_boundary(&text, end.offset.min(text.len()))
            } else {
                text.len()
            };
            if s <= e {
                parts.push(text[s..e].to_owned());
            }
        }
        Some(parts.join("\n\n"))
    }

    pub(super) fn selected_markdown_text(&self) -> Option<String> {
        let sel = self.canvas_selection?;
        if sel.is_empty() || self.doc.block_count() == 0 {
            return None;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        if s_ix > e_ix {
            return None;
        }
        if s_ix == 0 && e_ix == last_valid && self.doc.block_count() > 512 {
            return Some(self.doc.full_text());
        }
        let mut parts = Vec::with_capacity((e_ix - s_ix + 1).min(1024));
        for ix in s_ix..=e_ix {
            let text = self.doc.edit_text(ix);
            if sel.source_pane {
                let s = if ix == s_ix {
                    formatting::clamp_char_boundary(&text, start.offset.min(text.len()))
                } else {
                    0
                };
                let e = if ix == e_ix {
                    formatting::clamp_char_boundary(&text, end.offset.min(text.len()))
                } else {
                    text.len()
                };
                if s <= e {
                    parts.push(text[s..e].to_owned());
                }
            } else {
                parts.push(text);
            }
        }
        Some(parts.join("\n\n"))
    }

    pub(super) fn copy_canvas_selection(&mut self, as_markdown: bool, cx: &mut Context<Self>) -> bool {
        let payload = if as_markdown {
            self.selected_markdown_text()
        } else {
            self.selected_plain_text()
        };
        let Some(text) = payload else {
            return false;
        };
        if text.is_empty() {
            return false;
        }
        let chars = text.chars().count();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let label = if as_markdown { "Markdown 源码" } else { "选中文本" };
        self.show_toast(
            format!("✓ 已复制{}（{} 字）", label, format_commas(chars)),
            false,
        );
        cx.notify();
        true
    }

    pub(super) fn delete_canvas_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(sel) = self.canvas_selection else {
            return false;
        };
        if sel.is_empty() || self.doc.block_count() == 0 {
            self.clear_canvas_selection();
            cx.notify();
            return false;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        if s_ix > e_ix {
            self.clear_canvas_selection();
            cx.notify();
            return false;
        }

        if s_ix == e_ix {
            let raw_full = self.doc.block_text(s_ix);
            let body = raw_full.trim_end_matches(&['\n', '\r'][..]);
            let sep = &raw_full[body.len()..];
            if sel.source_pane {
                let s = formatting::clamp_char_boundary(body, start.offset.min(body.len()));
                let e = formatting::clamp_char_boundary(body, end.offset.min(body.len()));
                if s == 0 && e >= body.len() {
                    let before_count = self.doc.block_count();
                    let maybe_h = text_may_contain_heading(&raw_full);
                    if let Some(edit) = self.doc.delete_block(s_ix) {
                        let del_ix = if before_count <= 1 { 0 } else { s_ix };
                        self.splice_heights(del_ix, 1, edit.new_blocks);
                        self.parsed_cache.clear();
                        self.refresh_headings_after_edit(
                            del_ix,
                            1,
                            edit.new_blocks,
                            maybe_h || before_count <= 1,
                        );
                    }
                } else if s < e {
                    let mut updated = String::with_capacity(body.len() - (e - s) + sep.len());
                    updated.push_str(&body[..s]);
                    updated.push_str(&body[e..]);
                    if sep.is_empty() {
                        updated.push_str("\n\n");
                    } else {
                        updated.push_str(sep);
                    }
                    let maybe_h =
                        text_may_contain_heading(&raw_full) || text_may_contain_heading(&updated);
                    if let Some(edit) = self.doc.replace_block(s_ix, &updated) {
                        self.splice_heights(s_ix, 1, edit.new_blocks);
                        self.parsed_cache.clear();
                        self.refresh_headings_after_edit(s_ix, 1, edit.new_blocks, maybe_h);
                    }
                }
            } else {
                let plain = self.block_plain_text_for_selection(s_ix, false);
                let s = formatting::clamp_char_boundary(&plain, start.offset.min(plain.len()));
                let e = formatting::clamp_char_boundary(&plain, end.offset.min(plain.len()));
                if s == 0 && e >= plain.len() {
                    let before_count = self.doc.block_count();
                    let maybe_h = text_may_contain_heading(&raw_full);
                    if let Some(edit) = self.doc.delete_block(s_ix) {
                        let del_ix = if before_count <= 1 { 0 } else { s_ix };
                        self.splice_heights(del_ix, 1, edit.new_blocks);
                        self.parsed_cache.clear();
                        self.refresh_headings_after_edit(
                            del_ix,
                            1,
                            edit.new_blocks,
                            maybe_h || before_count <= 1,
                        );
                    }
                } else if s < e {
                    let needle = &plain[s..e];
                    if let Some(pos) = body.find(needle) {
                        let mut updated =
                            String::with_capacity(body.len().saturating_sub(needle.len()) + sep.len());
                        updated.push_str(&body[..pos]);
                        updated.push_str(&body[pos + needle.len()..]);
                        if sep.is_empty() {
                            updated.push_str("\n\n");
                        } else {
                            updated.push_str(sep);
                        }
                        let maybe_h = text_may_contain_heading(&raw_full)
                            || text_may_contain_heading(&updated);
                        if let Some(edit) = self.doc.replace_block(s_ix, &updated) {
                            self.splice_heights(s_ix, 1, edit.new_blocks);
                            self.parsed_cache.clear();
                            self.refresh_headings_after_edit(s_ix, 1, edit.new_blocks, maybe_h);
                        }
                    } else {
                        self.show_toast("请单击进入编辑态修改含格式化标记的局部文字", false);
                        self.clear_canvas_selection();
                        cx.notify();
                        return false;
                    }
                }
            }
        } else {
            let count = e_ix - s_ix + 1;
            let before_count = self.doc.block_count();
            if let Some(edit) = self.doc.delete_block_range(s_ix, e_ix) {
                let del_ix = if count >= before_count { 0 } else { s_ix };
                let old_span = if count >= before_count {
                    before_count
                } else {
                    count
                };
                self.splice_heights(del_ix, old_span, edit.new_blocks);
                self.parsed_cache.clear();
                self.refresh_headings_after_edit(del_ix, old_span, edit.new_blocks, true);
            }
        }

        self.clear_canvas_selection();
        self.selected_block = Some(s_ix.min(self.doc.block_count().saturating_sub(1)));
        self.show_toast("已删除选中内容（按 Ctrl/Cmd+Z 可撤销）", false);
        self.focus_handle.focus(window, cx);
        cx.notify();
        true
    }

    pub(super) fn select_all_blocks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.doc.block_count();
        if count == 0 {
            return;
        }
        let source_pane = self.view_mode == ViewMode::Source;
        let last_ix = count - 1;
        let last_len = self.block_plain_text_for_selection(last_ix, source_pane).len();
        self.clear_drag_select();
        self.canvas_selection = Some(CanvasSelection {
            anchor: CanvasSelectionPoint {
                block_ix: 0,
                offset: 0,
            },
            focus: CanvasSelectionPoint {
                block_ix: last_ix,
                offset: last_len,
            },
            source_pane,
        });
        self.selected_block = Some(0);
        self.show_toast(
            format!(
                "已全选全部 {} 个区块（Ctrl+C 复制 / Esc 取消）",
                format_commas(count)
            ),
            false,
        );
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn selection_summary_label(&self) -> Option<String> {
        let sel = self.canvas_selection?;
        if sel.is_empty() || self.doc.block_count() == 0 {
            return None;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        let blocks = e_ix.saturating_sub(s_ix) + 1;
        if blocks == 1 {
            let text = if sel.source_pane {
                self.doc.edit_text(s_ix)
            } else if let Some(cached) = self.parsed_cache.peek(&(s_ix, self.doc.revision)) {
                collect_rich_block_plain_text(cached)
            } else {
                let parsed = markdown::parse_rich_block(&self.doc.block_text(s_ix));
                collect_rich_block_plain_text(&parsed)
            };
            let s = formatting::clamp_char_boundary(&text, start.offset.min(text.len()));
            let e = formatting::clamp_char_boundary(&text, end.offset.min(text.len()));
            let chars = text[s..e.max(s)].chars().count();
            Some(format!("已选中 {} 字", format_commas(chars)))
        } else {
            Some(format!("已跨选 {} 个区块", format_commas(blocks)))
        }
    }

    /// 拖拽选中文本或跨块选区后的悬浮快捷操作条（复制纯文本 / 复制 Markdown / 删除 / 取消）。
    pub(super) fn selection_floating_bar(&self, t: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.is_drag_selecting() {
            return None;
        }
        let summary = self.selection_summary_label()?;
        Some(
            div()
                .id("canvas-selection-bar")
                .absolute()
                .top(px(10.0))
                .right(px(18.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(t.accent))
                .bg(rgb(t.bg_elevated))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                    }),
                )
                .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                    cx.stop_propagation();
                }))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.accent_bar))
                        .child(summary),
                )
                .child(div().w(px(1.0)).h(px(12.0)).bg(rgb(t.border_subtle)))
                .child(
                    div()
                        .id("sel-copy-plain")
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(t.accent_soft_bg))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.accent_bar))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.copy_canvas_selection(false, cx);
                        }))
                        .child("复制 (Ctrl+C)"),
                )
                .child(
                    div()
                        .id("sel-copy-md")
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(t.bg_code_card))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .text_size(px(10.0))
                        .text_color(rgb(t.text_secondary))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.copy_canvas_selection(true, cx);
                        }))
                        .child("复制 Markdown"),
                )
                .child(
                    div()
                        .id("sel-delete")
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(t.danger_bg))
                        .text_size(px(10.0))
                        .text_color(rgb(t.danger))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.delete_canvas_selection(window, cx);
                        }))
                        .child("删除"),
                )
                .child(
                    div()
                        .id("sel-cancel")
                        .px(px(5.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .text_size(px(10.5))
                        .text_color(rgb(t.text_muted))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.clear_canvas_selection();
                            cx.notify();
                        }))
                        .child("✕"),
                )
                .into_any_element(),
        )
    }

    /// 双栏模式可拖拽中间分栏线（贯穿整个画布高度，支持悬停高亮、实时比例气泡、双击重置 50:50）。
    pub(super) fn split_pane_resizer(
        &self,
        divider_left: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let dragging = self.is_split_divider_dragging();
        let active = dragging || self.split_divider_hovered;
        let line_w = if active { 2.0 } else { 1.0 };
        let line_color = if dragging {
            t.accent
        } else if self.split_divider_hovered {
            t.accent_bar
        } else {
            t.border_hairline
        };
        let grip_color = if dragging {
            t.accent
        } else if self.split_divider_hovered {
            t.accent_bar
        } else {
            t.border_subtle
        };
        let left_pct = (self.split_ratio * 100.0).round() as u32;
        let right_pct = 100u32.saturating_sub(left_pct);

        let mut rail = div()
            .id("split-pane-resizer")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(divider_left))
            .w(px(12.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_col_resize()
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if this.split_divider_hovered != *hovered {
                    this.split_divider_hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if ev.click_count() >= 2 {
                    this.split_ratio = 0.50;
                    let (_, left_w, right_w, _, _) = this.split_pane_metrics(window);
                    this.last_split_left_w = left_w;
                    this.last_preview_content_w = (right_w - 26.0).max(120.0);
                    this.rebuild_all_heights();
                    this.show_toast("✓ 双栏宽度已重置为 50% : 50%", false);
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    this.scrollbar_drag_gen = this.scrollbar_drag_gen.wrapping_add(1);
                    let generation = this.scrollbar_drag_gen;
                    this.set_scrollbar_drag(ScrollbarDragState {
                        target: ScrollbarTarget::SplitDivider,
                        grab_ratio: 0.0,
                        last_x: mx,
                        last_y: my,
                        last_notify: Instant::now(),
                        trailing_scheduled: false,
                        generation,
                    });
                    cx.notify();
                }),
            )
            // 连续垂直分隔线
            .child(div().w(px(line_w)).h_full().bg(rgb(line_color)))
            // 居中圆角抓握条
            .child(
                div()
                    .absolute()
                    .w(px(if active { 4.5 } else { 3.0 }))
                    .h(px(if active { 44.0 } else { 32.0 }))
                    .rounded(px(3.0))
                    .bg(rgb(grip_color)),
            );

        if dragging {
            rail = rail.child(
                div()
                    .absolute()
                    .top(px(14.0))
                    .px(px(8.0))
                    .py(px(2.5))
                    .rounded(px(10.0))
                    .bg(rgb(t.accent))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xFFFF_FFFF))
                    .whitespace_nowrap()
                    .child(format!("{left_pct}% : {right_pct}%")),
            );
        }

        rail
    }

    /// 左侧边栏可交互拖拽滚动条：支持悬停加宽、轨道点击直达、滚轮转发与 Capture 级跨区拖拽。
    pub(super) fn sidebar_scrollbar(&self, track_h: f32, t: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (thumb_top, thumb_h, _scrollable) = self.sidebar_scrollbar_thumb_metrics(track_h);
        let dragging = self.is_sidebar_scrollbar_dragging();
        let active = dragging || self.sidebar_scrollbar_hovered;
        let thumb_w = if active { 7.0 } else { 4.5 };
        let thumb_right = if active { 2.5 } else { 3.5 };
        let thumb_color = if dragging {
            t.accent
        } else if self.sidebar_scrollbar_hovered {
            t.text_secondary
        } else {
            t.text_muted
        };

        div()
            .id("sidebar-scrollbar-rail")
            .absolute()
            .top_0()
            .right(px(0.0))
            .w(px(12.0))
            .h_full()
            .overflow_hidden()
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if this.sidebar_scrollbar_hovered != *hovered {
                    this.sidebar_scrollbar_hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _window, cx| {
                let delta = ev.delta.pixel_delta(px(24.0));
                this.scroll_sidebar_by_pixels(delta.y.as_f32());
                cx.notify();
            }))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let (sb_top, live_track_h) = this.sidebar_viewport_metrics(window);
                    let (thumb_top, thumb_h, scrollable) =
                        this.sidebar_scrollbar_thumb_metrics(live_track_h);
                    if !scrollable {
                        cx.notify();
                        return;
                    }
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let local_y = (my - sb_top).clamp(0.0, live_track_h);
                    this.scrollbar_drag_gen = this.scrollbar_drag_gen.wrapping_add(1);
                    let generation = this.scrollbar_drag_gen;

                    let grab_ratio =
                        if local_y >= thumb_top - 2.0 && local_y <= thumb_top + thumb_h + 2.0 {
                            ((local_y - thumb_top) / thumb_h.max(1.0)).clamp(0.0, 1.0)
                        } else {
                            let rail_h = (live_track_h - 8.0).max(24.0);
                            let grab = thumb_h * 0.5;
                            let travel = (rail_h - thumb_h).max(1.0);
                            let ratio = (local_y - 4.0 - grab) / travel;
                            this.scroll_sidebar_to_ratio(ratio);
                            0.5
                        };

                    this.set_scrollbar_drag(ScrollbarDragState {
                        target: ScrollbarTarget::Sidebar,
                        grab_ratio,
                        last_x: mx,
                        last_y: my,
                        last_notify: Instant::now(),
                        trailing_scheduled: false,
                        generation,
                    });
                    cx.notify();
                }),
            )
            .child(
                div()
                    .absolute()
                    .top(px(thumb_top))
                    .right(px(thumb_right))
                    .w(px(thumb_w))
                    .h(px(thumb_h))
                    .rounded(px(thumb_w * 0.5))
                    .bg(rgb(thumb_color)),
            )
    }

    /// 设置滚动条活跃拖拽状态并同步零开销主线程标志。
    pub(super) fn set_scrollbar_drag(&mut self, state: ScrollbarDragState) {
        self.scrollbar_drag = Some(state);
        self.scrollbar_dragging_flag.set(true);
    }

    /// 结束滚动条拖拽并递增代数使过期尾部对齐定时器自动失效。
    pub(super) fn clear_scrollbar_drag(&mut self) {
        self.scrollbar_drag = None;
        self.scrollbar_dragging_flag.set(false);
        self.scrollbar_drag_gen = self.scrollbar_drag_gen.wrapping_add(1);
    }

    /// 按 8ms (125Hz) 合并高回报率鼠标拖拽的 `cx.notify()`，并挂载代际保护尾部对齐定时器，
    /// 确保 1000Hz 鼠标绝不洪泛主线程且停手瞬间 0 延迟落在精确最终位置。
    pub(super) fn request_coalesced_drag_notify(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.scrollbar_drag.as_mut() else {
            return;
        };
        const DRAG_FRAME_INTERVAL: Duration = Duration::from_millis(8);
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(drag.last_notify);
        if elapsed >= DRAG_FRAME_INTERVAL {
            drag.last_notify = now;
            drag.trailing_scheduled = false;
            cx.notify();
            return;
        }
        if drag.trailing_scheduled {
            return;
        }
        drag.trailing_scheduled = true;
        let generation = drag.generation;
        let delay = DRAG_FRAME_INTERVAL - elapsed;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            executor.timer(delay).await;
            this.update(cx, |this, cx| {
                let Some(d) = this.scrollbar_drag.as_mut() else {
                    return;
                };
                if d.generation != generation || !d.trailing_scheduled {
                    return;
                }
                d.trailing_scheduled = false;
                d.last_notify = Instant::now();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 窗口 Capture 级拖拽监听：统一承接滚动条、双栏分栏线与全模式跨块划词选区拖拽，
    /// 不受 `hitbox.is_hovered(window)` 限制，指针移出边界依然 100% 持续跟手；
    /// 同时过滤 GPUI 重绘合成的 0 位移 `!ev.dragging()` 假事件，彻底消灭中途卡死。
    pub(super) fn scrollbar_drag_capture(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity_down = cx.entity();
        let entity_move = cx.entity();
        let entity_up = cx.entity();
        let src_active_down = self.source_active_flag.clone();
        let flag_move = self.scrollbar_dragging_flag.clone();
        let flag_up = self.scrollbar_dragging_flag.clone();
        let sel_move = self.drag_select_flag.clone();
        let sel_up = self.drag_select_flag.clone();

        div()
            .absolute()
            .top_0()
            .left_0()
            .w(px(0.0))
            .h(px(0.0))
            .child(gpui_kit::canvas(
                |_, _, _| (),
                move |_, (), window, _cx| {
                    // 纯源码激活编辑态的零开销按压探针：允许 Textarea 原生处理单块内划词，
                    // 同时武装延迟跨块升级，一旦拖拽越出当前块边界立即接管为流畅跨块选区。
                    window.on_mouse_event({
                        let entity = entity_down.clone();
                        let src_active = src_active_down.clone();
                        move |ev: &MouseDownEvent, phase, _window, cx| {
                            if !phase.capture()
                                || ev.button != MouseButton::Left
                                || !src_active.get()
                            {
                                return;
                            }
                            entity.update(cx, |this, _cx| {
                                if this.view_mode != ViewMode::Source
                                    || this.open_menu.is_some()
                                    || this.settings_open
                                    || this.help_open
                                    || this.about_open
                                    || this.formula_modal.is_some()
                                    || this.image_modal.is_some()
                                    || this.scrollbar_drag.is_some()
                                {
                                    return;
                                }
                                let Some(active_ix) = this.active_block else {
                                    return;
                                };
                                let mx = ev.position.x.as_f32();
                                let my = ev.position.y.as_f32();
                                let hit = this
                                    .visible_row_bounds
                                    .try_borrow()
                                    .ok()
                                    .and_then(|list| {
                                        list.iter().copied().find(|b| {
                                            b.source_pane
                                                && b.ix == active_ix
                                                && mx >= b.x
                                                && mx <= b.x + b.w
                                                && my >= b.y
                                                && my <= b.y + b.h
                                        })
                                    });
                                if let Some(b) = hit {
                                    let off = this.map_pointer_to_block_offset(
                                        active_ix, true, mx, my, b.x, b.y, b.w, b.h,
                                    );
                                    this.start_drag_select(
                                        CanvasSelectionPoint {
                                            block_ix: active_ix,
                                            offset: off,
                                        },
                                        true,
                                        mx,
                                        my,
                                        true,
                                    );
                                }
                            });
                        }
                    });

                    window.on_mouse_event({
                        let entity = entity_move.clone();
                        let dragging_flag = flag_move.clone();
                        let select_flag = sel_move.clone();
                        move |ev: &MouseMoveEvent, phase, window, cx| {
                            if !phase.capture() || (!dragging_flag.get() && !select_flag.get()) {
                                return;
                            }
                            let should_stop = entity.update(cx, |this, cx| {
                                // A) 滚动条与双栏分栏线拖拽（优先）
                                if let Some(mut drag) = this.scrollbar_drag {
                                    if drag.target == ScrollbarTarget::Sidebar
                                        && (!this.sidebar_open || this.zen_mode)
                                    {
                                        this.clear_scrollbar_drag();
                                        cx.notify();
                                        return false;
                                    }
                                    if drag.target == ScrollbarTarget::SplitDivider
                                        && this.view_mode != ViewMode::Split
                                    {
                                        this.clear_scrollbar_drag();
                                        cx.notify();
                                        return false;
                                    }
                                    let mx = ev.position.x.as_f32();
                                    let my = ev.position.y.as_f32();
                                    let moved = (mx - drag.last_x).abs() + (my - drag.last_y).abs();

                                    if ev.dragging() {
                                        drag.last_x = mx;
                                        drag.last_y = my;
                                        match drag.target {
                                            ScrollbarTarget::Canvas => {
                                                let (canvas_top, track_h) =
                                                    this.canvas_viewport_metrics(window);
                                                let (_, thumb_h, scrollable) =
                                                    this.scrollbar_thumb_metrics(track_h);
                                                if scrollable {
                                                    let grab = drag.grab_ratio * thumb_h;
                                                    let local_y = my - canvas_top;
                                                    let rail_h = (track_h - 8.0).max(28.0);
                                                    let travel = (rail_h - thumb_h).max(1.0);
                                                    let ratio = (local_y - 4.0 - grab) / travel;
                                                    this.scroll_canvas_to_ratio(ratio);
                                                }
                                            }
                                            ScrollbarTarget::Sidebar => {
                                                let (sb_top, track_h) =
                                                    this.sidebar_viewport_metrics(window);
                                                let (_, thumb_h, scrollable) =
                                                    this.sidebar_scrollbar_thumb_metrics(track_h);
                                                if scrollable {
                                                    let grab = drag.grab_ratio * thumb_h;
                                                    let local_y = my - sb_top;
                                                    let rail_h = (track_h - 8.0).max(24.0);
                                                    let travel = (rail_h - thumb_h).max(1.0);
                                                    let ratio = (local_y - 4.0 - grab) / travel;
                                                    this.scroll_sidebar_to_ratio(ratio);
                                                }
                                            }
                                            ScrollbarTarget::SplitDivider => {
                                                let (backdrop_left, _, _, _, avail) =
                                                    this.split_pane_metrics(window);
                                                let desired_left = mx - backdrop_left - 14.0 - 6.0;
                                                this.split_ratio =
                                                    (desired_left / avail.max(1.0)).clamp(0.22, 0.78);
                                            }
                                        }
                                        this.scrollbar_drag = Some(drag);
                                        this.request_coalesced_drag_notify(cx);
                                        return true;
                                    }

                                    if moved >= 10.0 && ev.pressed_button.is_none() {
                                        this.clear_scrollbar_drag();
                                        cx.notify();
                                    }
                                    return false;
                                }

                                // B) 全模式鼠标划词与跨块拖拽选区
                                let Some(mut sdrag) = this.drag_select else {
                                    this.drag_select_flag.set(false);
                                    return false;
                                };
                                let mx = ev.position.x.as_f32();
                                let my = ev.position.y.as_f32();
                                let moved_since_last =
                                    (mx - sdrag.last_x).abs() + (my - sdrag.last_y).abs();

                                if !ev.dragging() {
                                    if moved_since_last >= 10.0 && ev.pressed_button.is_none() {
                                        this.clear_drag_select();
                                        cx.notify();
                                    }
                                    return false;
                                }

                                sdrag.last_x = mx;
                                sdrag.last_y = my;

                                // 纯源码模式下，只要鼠标还停在起始激活块内部，就不打断 Textarea 原生单块划词；
                                // 一旦越出该块纵坐标或进入其它块，立刻升级为全画布跨块选区。
                                if sdrag.deferred_source_multi && !sdrag.promoted {
                                    let anchor_box = this
                                        .visible_row_bounds
                                        .try_borrow()
                                        .ok()
                                        .and_then(|list| {
                                            list.iter().copied().find(|b| {
                                                b.source_pane && b.ix == sdrag.anchor.block_ix
                                            })
                                        });
                                    let crossed = if let Some(ab) = anchor_box {
                                        my < ab.y - 2.0 || my > ab.y + ab.h + 2.0
                                    } else {
                                        (my - sdrag.start_y).abs() >= 18.0
                                    };
                                    if !crossed {
                                        this.drag_select = Some(sdrag);
                                        return false;
                                    }
                                    sdrag.promoted = true;
                                    sdrag.deferred_source_multi = false;
                                    if this.active_block.is_some() {
                                        this.commit_active_block(Some(window), cx);
                                    }
                                }

                                // 流式视图 / 分栏模式：拖动位移 >= 5px 即刻升级为可见选区（支持单块划词与跨块连选）
                                if !sdrag.promoted {
                                    let dist = ((mx - sdrag.start_x).powi(2)
                                        + (my - sdrag.start_y).powi(2))
                                    .sqrt();
                                    if dist < 5.0 {
                                        this.drag_select = Some(sdrag);
                                        return false;
                                    }
                                    sdrag.promoted = true;
                                    if this.active_block.is_some() {
                                        this.commit_active_block(Some(window), cx);
                                    }
                                    this.focus_handle.focus(window, cx);
                                }

                                // 拖拽靠近画布上下边缘时平滑自动滚动，方便一次拉选跨屏多块内容。
                                let (canvas_top, canvas_h) = this.canvas_viewport_metrics(window);
                                let edge = 36.0f32;
                                if sdrag.last_autoscroll.elapsed() >= Duration::from_millis(24) {
                                    if my < canvas_top + edge {
                                        let step = ((canvas_top + edge - my) * 0.65).clamp(12.0, 48.0);
                                        this.scroll_canvas_by_pixels(step);
                                        sdrag.last_autoscroll = Instant::now();
                                    } else if my > canvas_top + canvas_h - edge {
                                        let step =
                                            ((my - (canvas_top + canvas_h - edge)) * 0.65)
                                                .clamp(12.0, 48.0);
                                        this.scroll_canvas_by_pixels(-step);
                                        sdrag.last_autoscroll = Instant::now();
                                    }
                                }

                                if let Some(focus) =
                                    this.resolve_pointer_to_selection_point(sdrag.source_pane, mx, my)
                                {
                                    this.canvas_selection = Some(CanvasSelection {
                                        anchor: sdrag.anchor,
                                        focus,
                                        source_pane: sdrag.source_pane,
                                    });
                                    this.selected_block = Some(focus.block_ix);
                                }

                                this.drag_select = Some(sdrag);
                                this.request_coalesced_select_notify(cx);
                                true
                            });
                            if should_stop {
                                cx.stop_propagation();
                            }
                        }
                    });

                    window.on_mouse_event({
                        let entity = entity_up.clone();
                        let dragging_flag = flag_up.clone();
                        let select_flag = sel_up.clone();
                        move |ev: &MouseUpEvent, phase, window, cx| {
                            if !phase.capture()
                                || ev.button != MouseButton::Left
                                || (!dragging_flag.get() && !select_flag.get())
                            {
                                return;
                            }
                            let should_stop = entity.update(cx, |this, cx| {
                                if let Some(drag) = this.scrollbar_drag {
                                    this.clear_scrollbar_drag();
                                    match drag.target {
                                        ScrollbarTarget::Canvas => {
                                            let (canvas_top, track_h) =
                                                this.canvas_viewport_metrics(window);
                                            let (_, thumb_h, scrollable) =
                                                this.scrollbar_thumb_metrics(track_h);
                                            if scrollable {
                                                let grab = drag.grab_ratio * thumb_h;
                                                let local_y = ev.position.y.as_f32() - canvas_top;
                                                let rail_h = (track_h - 8.0).max(28.0);
                                                let travel = (rail_h - thumb_h).max(1.0);
                                                let ratio = (local_y - 4.0 - grab) / travel;
                                                this.scroll_canvas_to_ratio(ratio);
                                            }
                                        }
                                        ScrollbarTarget::Sidebar => {
                                            let (sb_top, track_h) =
                                                this.sidebar_viewport_metrics(window);
                                            let (_, thumb_h, scrollable) =
                                                this.sidebar_scrollbar_thumb_metrics(track_h);
                                            if scrollable {
                                                let grab = drag.grab_ratio * thumb_h;
                                                let local_y = ev.position.y.as_f32() - sb_top;
                                                let rail_h = (track_h - 8.0).max(24.0);
                                                let travel = (rail_h - thumb_h).max(1.0);
                                                let ratio = (local_y - 4.0 - grab) / travel;
                                                this.scroll_sidebar_to_ratio(ratio);
                                            }
                                        }
                                        ScrollbarTarget::SplitDivider => {
                                            let (backdrop_left, _, _, _, avail) =
                                                this.split_pane_metrics(window);
                                            let desired_left =
                                                ev.position.x.as_f32() - backdrop_left - 14.0 - 6.0;
                                            this.split_ratio =
                                                (desired_left / avail.max(1.0)).clamp(0.22, 0.78);
                                            let (_, left_w, right_w, _, _) =
                                                this.split_pane_metrics(window);
                                            this.last_split_left_w = left_w;
                                            this.last_preview_content_w =
                                                (right_w - 26.0).max(120.0);
                                            this.rebuild_all_heights();
                                        }
                                    }
                                    cx.notify();
                                    return true;
                                }

                                if let Some(sdrag) = this.drag_select {
                                    this.clear_drag_select();
                                    if sdrag.promoted {
                                        let mx = ev.position.x.as_f32();
                                        let my = ev.position.y.as_f32();
                                        if let Some(focus) = this.resolve_pointer_to_selection_point(
                                            sdrag.source_pane,
                                            mx,
                                            my,
                                        ) {
                                            let next_sel = CanvasSelection {
                                                anchor: sdrag.anchor,
                                                focus,
                                                source_pane: sdrag.source_pane,
                                            };
                                            if next_sel.is_empty() {
                                                this.canvas_selection = None;
                                            } else {
                                                this.canvas_selection = Some(next_sel);
                                            }
                                        }
                                        this.suppress_click_activate_until =
                                            Some(Instant::now() + Duration::from_millis(320));
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                        return true;
                                    }
                                }
                                false
                            });
                            if should_stop {
                                cx.stop_propagation();
                            }
                        }
                    });
                },
            ))
    }

    pub(super) fn canvas_scrollbar(&self, track_h: f32, t: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (thumb_top, thumb_h, scrollable) = self.scrollbar_thumb_metrics(track_h);
        let dragging = self.is_canvas_scrollbar_dragging();
        let active = dragging || self.scrollbar_hovered;
        let thumb_w = if active { 10.0 } else { 7.0 };
        let thumb_color = if !scrollable {
            t.border_hairline
        } else if dragging {
            t.accent
        } else if self.scrollbar_hovered {
            t.text_secondary
        } else {
            t.text_muted
        };

        div()
            .id("canvas-scrollbar-rail")
            .w(px(16.0))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(t.bg_frame))
            .flex()
            .flex_row()
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if this.scrollbar_hovered != *hovered {
                    this.scrollbar_hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _window, cx| {
                let delta = ev.delta.pixel_delta(px(24.0));
                this.scroll_canvas_by_pixels(delta.y.as_f32());
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let (canvas_top, track_h) = this.canvas_viewport_metrics(window);
                    let (thumb_top, thumb_h, scrollable) = this.scrollbar_thumb_metrics(track_h);
                    if !scrollable {
                        cx.notify();
                        return;
                    }
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let local_y = (my - canvas_top).clamp(0.0, track_h);
                    this.scrollbar_drag_gen = this.scrollbar_drag_gen.wrapping_add(1);
                    let generation = this.scrollbar_drag_gen;

                    let grab_ratio = if local_y >= thumb_top && local_y <= thumb_top + thumb_h {
                        ((local_y - thumb_top) / thumb_h.max(1.0)).clamp(0.0, 1.0)
                    } else {
                        let grab = thumb_h * 0.5;
                        let travel = (track_h - 8.0 - thumb_h).max(1.0);
                        let ratio = (local_y - 4.0 - grab) / travel;
                        this.scroll_canvas_to_ratio(ratio);
                        0.5
                    };

                    this.set_scrollbar_drag(ScrollbarDragState {
                        target: ScrollbarTarget::Canvas,
                        grab_ratio,
                        last_x: mx,
                        last_y: my,
                        last_notify: Instant::now(),
                        trailing_scheduled: false,
                        generation,
                    });
                    cx.notify();
                }),
            )
            .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .relative()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top(px(thumb_top))
                            .left(px((15.0 - thumb_w) * 0.5))
                            .w(px(thumb_w))
                            .h(px(thumb_h))
                            .rounded(px(5.0))
                            .bg(rgb(thumb_color)),
                    ),
            )
    }

}
