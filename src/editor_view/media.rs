//! 异步 Typst 公式引擎与渐进式图片解码/预取调度。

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
    // ------------------------------------------------------------ 公式异步引擎与 2x 灯箱

    /// 异步调度原生 Mermaid 矢量图表渲染（复用全局 `OnceLock` Typst 引擎与 `formulas` 视图缓存）。
    pub(super) fn ensure_mermaid(
        &mut self,
        block_ix: usize,
        code: String,
        scale_factor: f32,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) {
        if code.trim().is_empty() {
            return;
        }
        let key = crate::mermaid::mermaid_key(&code, scale_factor, is_dark);
        if self.formulas.contains_key(&key)
            || self.formula_errors.contains_key(&key)
            || self.pending.contains(&key)
        {
            return;
        }
        if let Some(hit) = crate::mermaid::lookup_cached(&code, scale_factor, is_dark) {
            if let Some(entry) = to_formula_entry(&hit, scale_factor, true) {
                self.insert_formula_entry(key, entry.clone());
                self.maybe_expand_math_block_height(block_ix, entry.logical_h + 44.0);
                return;
            }
        }
        if self.is_canvas_scrollbar_dragging() || self.pending.len() >= MAX_IN_FLIGHT_FORMULAS {
            return;
        }
        self.pending.insert(key);
        let executor = cx.background_executor().clone();
        let visible_window = self.visible_window.clone();
        cx.spawn(async move |this, cx| {
            let rendered = executor
                .spawn(async move {
                    let v_start = visible_window.0.load(Ordering::Relaxed);
                    let v_end = visible_window.1.load(Ordering::Relaxed);
                    let near = block_ix >= v_start.saturating_sub(24)
                        && block_ix <= v_end.saturating_add(24);
                    if !near {
                        return None;
                    }
                    Some(crate::mermaid::render_mermaid(&code, scale_factor, is_dark))
                })
                .await;

            this.update(cx, |this, cx| {
                this.pending.remove(&key);
                match rendered {
                    None => {}
                    Some(Ok(formula)) => {
                        if let Some(entry) = to_formula_entry(&formula, scale_factor, true) {
                            let h = entry.logical_h + 44.0;
                            this.insert_formula_entry(key, entry);
                            this.maybe_expand_math_block_height(block_ix, h);
                        }
                    }
                    Some(Err(err)) => {
                        this.formula_errors.insert(key, err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 同步查缓存 -> 未命中则按并发上限异步派发到 `background_executor`。
    pub(super) fn ensure_formula(
        &mut self,
        block_ix: usize,
        latex: String,
        display: bool,
        scale_factor: f32,
        is_dark: bool,
        standalone_display: bool,
        cx: &mut Context<Self>,
    ) {
        if latex.trim().is_empty() {
            return;
        }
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

        // 2) 快速拖拽主画布滚动条期间暂停派发新后台公式编译（已缓存公式仍 0ms 同步直出），松手立即补齐。
        if self.is_canvas_scrollbar_dragging() || self.pending.len() >= MAX_IN_FLIGHT_FORMULAS {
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

    pub(super) fn insert_formula_entry(&mut self, key: u64, entry: FormulaEntry) {
        if self.formulas.len() >= FORMULA_VIEW_CACHE_CAP {
            self.formulas.clear();
        }
        self.formulas.insert(key, entry);
    }

    /// 块级矩阵公式渲染完成后，若实际高度大于估算值，动态调高该块行高避免裁切。
    pub(super) fn maybe_expand_math_block_height(&mut self, block_ix: usize, logical_h: f32) {
        let needed = (logical_h + 44.0).clamp(84.0, 440.0);
        if let Some(base_h) = self.base_heights.get_mut(block_ix) {
            if needed > *base_h + 4.0 {
                *base_h = needed;
                self.set_item_height(block_ix, needed);
            }
        }
    }

    /// 打开 2x Retina BGRA 公式放大灯箱：按 `scale_factor * 2.0`（即 4x 物理超采样）光栅化。
    pub(super) fn open_formula_modal(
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

    // ------------------------------------------------------------ 渐进式图片引擎、Lookahead-3 预加载与灯箱

    pub(super) fn image_column_limits(&self) -> (f32, f32) {
        if self.view_mode == ViewMode::Split {
            (360.0, 420.0)
        } else {
            (COLUMN_WIDTH - 56.0, 560.0)
        }
    }

    pub(super) fn image_target_px_w(&self, col_max_w: f32, scale_factor: f32) -> u32 {
        ((col_max_w * scale_factor.clamp(1.0, 2.0) * 1.25).round() as u32).clamp(384, 1600)
    }

    pub(super) fn resolve_image_keys(
        &self,
        raw_src: &str,
        scale_factor: f32,
    ) -> (ImageSource, u64, u64, u32) {
        let source = image_engine::resolve_image_source(
            raw_src,
            self.doc.path(),
            self.workspace_folder.as_deref(),
        );
        let (col_max_w, _) = self.image_column_limits();
        let target_px_w = self.image_target_px_w(col_max_w, scale_factor);
        let mkey = image_engine::meta_key(&source);
        let key = image_engine::image_key(&source, target_px_w);
        (source, mkey, key, target_px_w)
    }

    /// 3 阶段渐进式异步图片调度器：
    /// 1) 同步快路径：优先命中视图 LRU 与 128 MiB 全局缓存（0 延迟零闪烁）；
    /// 2) Stage 0：`< 0.02 ms` 零解码头部探测，立即回写精确宽高比（0-CLS 零跳动）；
    /// 3) Stage 1 -> Stage 2：零拷贝 `mmap` 解码先出 128px 渐进预览，再平滑替换为 `CatmullRom` 高清 BGRA。
    pub(super) fn ensure_image(
        &mut self,
        block_ix: usize,
        raw_src: &str,
        scale_factor: f32,
        is_prefetch: bool,
        cx: &mut Context<Self>,
    ) {
        let (source, mkey, key, target_px_w) = self.resolve_image_keys(raw_src, scale_factor);

        if let Some(existing) = self.images.peek(&key) {
            if existing.quality == ImageQuality::Full {
                return;
            }
        }
        if self.image_errors.contains_key(&key) || self.pending_images.contains(&key) {
            return;
        }

        // 同步快路径：命中 128 MiB 全局缓存，回滚视口时 0 延迟直出。
        if let Some(hit) = image_engine::lookup_cached(key) {
            if let Some(entry) = to_image_view_entry(&hit) {
                self.image_metas.insert(
                    mkey,
                    ImageMeta {
                        orig_w: hit.orig_w,
                        orig_h: hit.orig_h,
                        file_bytes: hit.file_bytes,
                        format_label: hit.format_label,
                    },
                );
                self.images.put(key, entry);
                let _ = self.sync_image_block_height_by_ix(block_ix);
                return;
            }
        }

        // 同步同步已有头部元数据（零阻塞）。
        if !self.image_metas.contains_key(&mkey) {
            if let Some(Ok(meta)) = image_engine::lookup_meta(mkey) {
                self.image_metas.insert(mkey, meta);
            }
        }

        // 快速拖拽主画布滚动条期间暂停派发新后台图片解码（已缓存图片与头部元数据仍 0ms 同步命中），
        // 彻底避免高速拖曳经过百张截图时打满磁盘与 CPU；松手瞬间立即加载目标视口 + Lookahead-3。
        if self.is_canvas_scrollbar_dragging() {
            return;
        }

        // 并发上限保护：预加载最多占 3 路，当前视口可见图片额外享有 +1 优先通道，永不卡顿主线程。
        let max_conc = if is_prefetch {
            MAX_IN_FLIGHT_IMAGES
        } else {
            MAX_IN_FLIGHT_IMAGES + 1
        };
        if self.pending_images.len() >= max_conc {
            return;
        }
        self.pending_images.insert(key);

        let executor = cx.background_executor().clone();
        let visible_window = self.visible_window.clone();
        let prefetch_horizon = self.prefetch_horizon_block.clone();
        let doc_rev = self.doc.revision;
        let has_meta = self.image_metas.contains_key(&mkey);

        cx.spawn(async move |this, cx| {
            // Stage 0：零解码头部探测，毫秒内锁定真实宽高比。
            if !has_meta {
                let probe_src = source.clone();
                let vw = visible_window.clone();
                let ph = prefetch_horizon.clone();
                let probed = executor
                    .spawn(async move {
                        let v_start = vw.0.load(Ordering::Relaxed);
                        let v_end = vw.1.load(Ordering::Relaxed);
                        let horizon = ph.load(Ordering::Relaxed).max(v_end);
                        let relevant = block_ix >= v_start.saturating_sub(8)
                            && block_ix <= horizon.saturating_add(12);
                        if !relevant {
                            return None;
                        }
                        Some(image_engine::probe_metadata(&probe_src))
                    })
                    .await;

                match probed {
                    None => {
                        this.update(cx, |this, cx| {
                            this.pending_images.remove(&key);
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                    Some(Err(err)) => {
                        this.update(cx, |this, cx| {
                            this.pending_images.remove(&key);
                            this.image_errors.insert(key, err);
                            if this.doc.revision == doc_rev {
                                let _ = this.sync_image_block_height_by_ix(block_ix);
                            }
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                    Some(Ok(meta)) => {
                        this.update(cx, |this, cx| {
                            this.image_metas.insert(mkey, meta);
                            if this.doc.revision == doc_rev {
                                let _ = this.sync_image_block_height_by_ix(block_ix);
                            }
                            cx.notify();
                        })
                        .ok();
                    }
                }
            }

            // Stage 1：零拷贝 mmap 解码 + 极速 128px 渐进预览（小图直接一步出高清）。
            let src_stage1 = source.clone();
            let vw1 = visible_window.clone();
            let ph1 = prefetch_horizon.clone();
            let stage1 = executor
                .spawn(async move {
                    let v_start = vw1.0.load(Ordering::Relaxed);
                    let v_end = vw1.1.load(Ordering::Relaxed);
                    let horizon = ph1.load(Ordering::Relaxed).max(v_end);
                    let relevant = block_ix >= v_start.saturating_sub(8)
                        && block_ix <= horizon.saturating_add(12);
                    if !relevant {
                        return None;
                    }
                    Some(image_engine::decode_stage_first(key, &src_stage1, target_px_w))
                })
                .await;

            let inter = match stage1 {
                None => {
                    this.update(cx, |this, cx| {
                        this.pending_images.remove(&key);
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                Some(Err(err)) => {
                    this.update(cx, |this, cx| {
                        this.pending_images.remove(&key);
                        this.image_errors.insert(key, err);
                        if this.doc.revision == doc_rev {
                            let _ = this.sync_image_block_height_by_ix(block_ix);
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                Some(Ok(inter)) => inter,
            };

            let needs_stage2 = inter.pending_rgba.is_some();
            let stage1_entry = to_image_view_entry(&inter.image);
            let meta = ImageMeta {
                orig_w: inter.orig_w,
                orig_h: inter.orig_h,
                file_bytes: inter.file_bytes,
                format_label: inter.format_label,
            };

            this.update(cx, |this, cx| {
                this.image_metas.insert(mkey, meta);
                if let Some(entry) = stage1_entry {
                    let already_full = this
                        .images
                        .peek(&key)
                        .is_some_and(|e| e.quality == ImageQuality::Full);
                    if !already_full || entry.quality == ImageQuality::Full {
                        this.images.put(key, entry);
                    }
                }
                if this.doc.revision == doc_rev {
                    let _ = this.sync_image_block_height_by_ix(block_ix);
                }
                if !needs_stage2 {
                    this.pending_images.remove(&key);
                }
                cx.notify();
            })
            .ok();

            if !needs_stage2 {
                return;
            }

            // Stage 2：Bicubic CatmullRom 高清 Retina 重采样 + 写入 128 MiB 全局 LRU。
            let vw2 = visible_window.clone();
            let ph2 = prefetch_horizon.clone();
            let stage2 = executor
                .spawn(async move {
                    let v_start = vw2.0.load(Ordering::Relaxed);
                    let v_end = vw2.1.load(Ordering::Relaxed);
                    let horizon = ph2.load(Ordering::Relaxed).max(v_end);
                    let relevant = block_ix >= v_start.saturating_sub(8)
                        && block_ix <= horizon.saturating_add(12);
                    if !relevant {
                        return None;
                    }
                    Some(image_engine::finish_stage_full(key, inter, target_px_w))
                })
                .await;

            this.update(cx, |this, cx| {
                this.pending_images.remove(&key);
                if let Some(full) = stage2 {
                    if let Some(entry) = to_image_view_entry(&full) {
                        this.images.put(key, entry);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Lookahead-3 智能预加载调度器：仅提前预加载当前可视范围后续内的至多 3 张图片，
    /// 用 SIMD 字节预筛跳过非图片块，绝不一次性全量扫描或全量解码整篇文档。
    pub(super) fn schedule_lookahead_images(
        &mut self,
        after_block: usize,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        if self.view_mode == ViewMode::Source {
            return;
        }
        let anchor = (after_block, self.doc.revision);
        if self.last_image_prefetch_anchor != Some(anchor) {
            self.last_image_prefetch_anchor = Some(anchor);
            self.lookahead_image_targets.clear();

            let total = self.doc.block_count();
            let scan_end = after_block
                .saturating_add(PREFETCH_SCAN_MAX_BLOCKS)
                .min(total);
            let mut max_found_block = after_block;

            for b_ix in after_block..scan_end {
                if !self.doc.block_may_have_image(b_ix) {
                    continue;
                }
                let block = self.rich_block_for(b_ix);
                let mut found = Vec::new();
                markdown::collect_block_images(&block, &mut found);
                for (src, width_hint) in found {
                    self.lookahead_image_targets
                        .push((b_ix, src.to_owned(), width_hint));
                    max_found_block = b_ix;
                    if self.lookahead_image_targets.len() >= PREFETCH_AHEAD_IMAGES {
                        break;
                    }
                }
                if self.lookahead_image_targets.len() >= PREFETCH_AHEAD_IMAGES {
                    break;
                }
            }
            self.prefetch_horizon_block
                .store(max_found_block, Ordering::Relaxed);
        }

        if self.lookahead_image_targets.is_empty() {
            return;
        }
        let targets = self.lookahead_image_targets.clone();
        for (b_ix, src, _width_hint) in targets {
            if self.pending_images.len() >= MAX_IN_FLIGHT_IMAGES {
                break;
            }
            self.ensure_image(b_ix, &src, scale_factor, true, cx);
        }
    }

    pub(super) fn sync_image_block_height_by_ix(&mut self, ix: usize) -> bool {
        if ix >= self.doc.block_count()
            || self.active_block == Some(ix)
            || self.view_mode == ViewMode::Source
        {
            return false;
        }
        let block = self.rich_block_for(ix);
        let content_w = self.last_preview_content_w;
        self.maybe_sync_rich_block_height(ix, &block, content_w)
    }

    /// 打开高清 Retina 原图放大灯箱（最高 2400px 宽，按需后台解码）。
    pub(super) fn open_image_modal(
        &mut self,
        block_ix: usize,
        alt: String,
        raw_src: String,
        cx: &mut Context<Self>,
    ) {
        let source = image_engine::resolve_image_source(
            &raw_src,
            self.doc.path(),
            self.workspace_folder.as_deref(),
        );
        let modal_target_w = 2400u32;
        let key = image_engine::image_key(&source, modal_target_w);

        if let Some(hit) = image_engine::lookup_cached(key) {
            if let Some(entry) = to_image_view_entry(&hit) {
                self.image_modal = Some(ImageModalState {
                    block_ix,
                    alt,
                    raw_src,
                    loading: false,
                    entry: Some(entry),
                    error: None,
                });
                cx.notify();
                return;
            }
        }

        // 先复用当前已加载的视口高清/预览图作为灯箱即时底图，后台无缝升采样到原图 2400px。
        let (_, _, flow_key, _) = self.resolve_image_keys(&raw_src, self.last_scale_factor);
        let preview_fallback = self.images.peek(&flow_key).cloned();
        let target_src = raw_src.clone();

        self.image_modal = Some(ImageModalState {
            block_ix,
            alt,
            raw_src,
            loading: preview_fallback.is_none(),
            entry: preview_fallback,
            error: None,
        });
        cx.notify();

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    let inter = image_engine::decode_stage_first(key, &source, modal_target_w)?;
                    Ok::<_, String>(image_engine::finish_stage_full(key, inter, modal_target_w))
                })
                .await;

            this.update(cx, |this, cx| {
                let Some(modal) = this.image_modal.as_mut() else {
                    return;
                };
                if modal.raw_src != target_src {
                    return;
                }
                modal.loading = false;
                match res {
                    Ok(full) => {
                        modal.entry = to_image_view_entry(&full);
                        modal.error = None;
                    }
                    Err(err) => {
                        if modal.entry.is_none() {
                            modal.error = Some(err);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

}
