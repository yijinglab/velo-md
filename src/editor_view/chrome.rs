//! 欢迎启动页、顶部菜单栏、下拉菜单、快捷工具栏、脏文档保护弹窗与查找栏。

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
    pub(super) fn theme(&self) -> Theme {
        if self.dark {
            Theme::dark()
        } else {
            Theme::light()
        }
    }

    // ---------------------------------------------------------------- 欢迎页

    pub(super) fn welcome_card(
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
            WelcomeAction::OpenFolder => 1,
            WelcomeAction::New => 2,
            WelcomeAction::Showcase => 3,
            WelcomeAction::Stress => 4,
        };
        let (bg, border, title_fg, desc_fg) = if primary {
            (t.accent, t.accent_bar, 0xFFFF_FFFF, 0xE0E7_FF)
        } else {
            (t.bg_elevated, t.border_subtle, t.text_primary, t.text_muted)
        };

        div()
            .id(("welcome-btn", key))
            .w(px(196.0))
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
                WelcomeAction::OpenFolder => this.open_folder_dialog(window, cx),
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

    pub(super) fn welcome_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_canvas))
            // 顶部统一桌面菜单栏（启动即支持「文件(F)」完整操作）
            .child(self.menubar_header(cx))
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        if let Some(banner) = self.update_prompt_banner(cx) {
            root = root
                .child(banner)
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }
        // 主视觉启动台
        root.child(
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
                        img(self.app_icon.clone())
                            .w(px(84.0))
                            .h(px(84.0))
                            .rounded(px(18.0)),
                    )
                    .child(
                        div()
                            .mt(px(6.0))
                            .text_size(px(30.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Velo-MD"),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(rgb(t.text_secondary))
                            .child(self.tr(
                                "Rust构建的高性能流式Markdown创作工作台",
                                "High-Performance Native Rust Markdown Studio",
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .mt(px(2.0))
                            .child(pill_badge(
                                self.tr("50MB 秒开 < 100ms", "50MB Open < 100ms"),
                                t.emerald,
                                t.emerald_soft_bg,
                            ))
                            .child(pill_badge(
                                self.tr("120Hz 虚拟滚动", "120Hz Virtual Scroll"),
                                t.accent_bar,
                                t.accent_soft_bg,
                            ))
                            .child(pill_badge(
                                self.tr("BGRA8 2x Typst 公式", "BGRA8 2x Typst Math"),
                                t.amber,
                                t.amber_soft_bg,
                            )),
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
                                self.tr("打开 Markdown 文稿", "Open Markdown File"),
                                self.tr(
                                    "零拷贝 mmap 加载本地 .md / .txt",
                                    "Zero-copy mmap load for .md / .txt",
                                ),
                                true,
                                WelcomeAction::Open,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "CTRL+SHIFT+O",
                                self.tr("打开工作区文件夹", "Open Workspace Folder"),
                                self.tr(
                                    "在左侧文件树浏览并切换多篇文稿",
                                    "Browse & search documents in sidebar",
                                ),
                                false,
                                WelcomeAction::OpenFolder,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "CTRL+N",
                                self.tr("新建空白文稿", "New Blank Document"),
                                self.tr(
                                    "立即聚焦编辑块，支持实时公式",
                                    "Start writing with live math & Mermaid",
                                ),
                                false,
                                WelcomeAction::New,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "SHOWCASE",
                                self.tr("打开交互演示文稿", "Interactive Showcase"),
                                self.tr(
                                    "体验表格、任务框、分栏与 2x 公式",
                                    "Try tables, tasks, split view & 2x math",
                                ),
                                false,
                                WelcomeAction::Showcase,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "BENCHMARK",
                                self.tr("50MB 极限压测", "50MB Stress Benchmark"),
                                self.tr(
                                    "生成 50 万段 + 5000 矩阵 + 5MB Base64",
                                    "500k blocks + 5k matrices + 5MB Base64",
                                ),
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
                            .child(self.tr("Ctrl+K → 命令面板", "Ctrl+K → Command Palette"))
                            .child(self.tr("单击段落 → 流式编辑", "Click Block → Inline Edit"))
                            .child(self.tr("Ctrl+Shift+D → 分栏对照", "Ctrl+Shift+D → Split View"))
                            .child(self.tr("双击公式 → 2x Retina 放大", "Double-click Math → 2x Zoom"))
                            .child(self.tr("矢量 PDF → Typst 原生直出", "Vector PDF → Native Typst"))
                            .child(self.tr("Ctrl+Shift+F → 跨文件搜索", "Ctrl+Shift+F → Global Search")),
                    ),
            )
    }

    // ---------------------------------------------------------------- 一级菜单栏、模式胶囊与 HUD

    pub(super) fn top_menu_trigger(
        &self,
        menu: MenuId,
        label: &'static str,
        idx: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_open = self.open_menu == Some(menu);
        div()
            .id(("top-menu", idx))
            .w(px(58.0))
            .h(px(26.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .bg(rgb(if is_open { t.accent_soft_bg } else { t.bg_frame }))
            .text_size(px(12.0))
            .font_weight(if is_open {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(rgb(if is_open {
                t.accent_bar
            } else {
                t.text_primary
            }))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if is_open {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered && this.open_menu.is_some() && this.open_menu != Some(menu) {
                    this.open_menu = Some(menu);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
                this.open_menu = if this.open_menu == Some(menu) {
                    None
                } else {
                    Some(menu)
                };
                cx.notify();
            }))
            .child(label)
    }

    pub(super) fn mode_segment_btn(
        &self,
        mode: ViewMode,
        idx: usize,
        hint: &'static str,
        icon_el: AnyElement,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.view_mode == mode;
        div()
            .id(("mode-seg", idx))
            .w(px(30.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_frame
            }))
            .text_color(rgb(if active {
                t.accent_bar
            } else {
                t.text_secondary
            }))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.hovered_hint = Some(hint);
                    cx.notify();
                } else if this.hovered_hint == Some(hint) {
                    this.hovered_hint = None;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                this.set_view_mode(mode, window, cx);
            }))
            .child(icon_el)
    }

    pub(super) fn telemetry_hud(&self, t: Theme) -> impl IntoElement {
        let open_ms = self.doc.stats.total_ms;
        let p99 = self.frame_p99_ms();
        let p99_ok = p99 < 4.5;
        let typst_text = match (self.last_typst_cold_ms, self.last_typst_warm_ms) {
            (Some(c), Some(w)) => format!("{c:.1}ms/{w:.2}ms"),
            (Some(c), None) => format!("{c:.1}ms"),
            (None, Some(w)) => format!("LRU {w:.2}ms"),
            (None, None) => "Ready".to_owned(),
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(9.0))
            .rounded(px(12.0))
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
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.emerald))
                    .child(format!("{open_ms:.1}ms")),
            )
            .child(div().w(px(1.0)).h(px(10.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(t.text_muted))
                    .child("p99"),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if p99_ok { t.text_primary } else { t.amber }))
                    .child(format!("{p99:.2}ms")),
            )
            .child(
                div()
                    .px(px(4.0))
                    .py(px(0.5))
                    .rounded(px(3.5))
                    .bg(rgb(if p99_ok {
                        t.emerald_soft_bg
                    } else {
                        t.amber_soft_bg
                    }))
                    .text_size(px(9.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if p99_ok { t.emerald } else { t.amber }))
                    .child("120Hz"),
            )
            .child(div().w(px(1.0)).h(px(10.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.accent_bar))
                    .child(typst_text),
            )
    }

    pub(super) fn menubar_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let file_name = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .or_else(|| self.suggested_save_name.clone())
            .unwrap_or_else(|| "未命名文稿.md".to_owned());
        let workspace_prefix = self
            .workspace_folder
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|w| format!("[{w}] "))
            .unwrap_or_default();
        let doc_title = format!("{workspace_prefix}{file_name}");

        let mut bar = div()
            .h(px(MENUBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .bg(rgb(t.bg_frame));

        if !self.welcome {
            let sb_icon = if self.sidebar_open && !self.zen_mode {
                IconName::PanelLeftClose
            } else {
                IconName::PanelLeftOpen
            };
            bar = bar.child(
                div()
                    .id("sidebar-toggle")
                    .h(px(26.0))
                    .w(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                        this.hovered_hint = if *hovered {
                            Some("切换左侧边栏 (Ctrl+\\)")
                        } else {
                            None
                        };
                        cx.notify();
                    }))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.open_menu = None;
                        this.zen_mode = false;
                        this.sidebar_open = !this.sidebar_open;
                        cx.notify();
                    }))
                    .child(Icon::new(sb_icon).small().text_color(rgb(t.text_secondary))),
            );
        }

        // 标准桌面一级菜单栏（顶部菜单栏左侧不重复显示 Logo 与软件名，直接从「文件(F)」/「File」开始）
        bar = bar.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .child(self.top_menu_trigger(MenuId::File, self.tr("文件(F)", "File"), 0, t, cx))
                .child(self.top_menu_trigger(MenuId::Edit, self.tr("编辑(E)", "Edit"), 1, t, cx))
                .child(self.top_menu_trigger(
                    MenuId::Paragraph,
                    self.tr("段落(P)", "Block"),
                    2,
                    t,
                    cx,
                ))
                .child(self.top_menu_trigger(MenuId::Format, self.tr("格式(O)", "Format"), 3, t, cx))
                .child(self.top_menu_trigger(MenuId::View, self.tr("视图(V)", "View"), 4, t, cx))
                .child(self.top_menu_trigger(MenuId::Help, self.tr("帮助(H)", "Help"), 5, t, cx)),
        );

        if !self.welcome {
            let src_color = if self.view_mode == ViewMode::Source {
                t.accent_bar
            } else {
                t.text_secondary
            };
            let split_color = if self.view_mode == ViewMode::Split {
                t.accent_bar
            } else {
                t.text_secondary
            };
            let live_color = if self.view_mode == ViewMode::Live {
                t.accent_bar
            } else {
                t.text_secondary
            };

            bar = bar
                .child(div().w(px(1.0)).h(px(16.0)).mx(px(4.0)).bg(rgb(t.border_subtle)))
                // 参考截图的三态模式切换胶囊：[ ✎ 源码 | ◫ 分栏 | 👁 视图 ]
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .p(px(2.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(rgb(t.border_subtle))
                        .bg(rgb(t.bg_canvas))
                        .child(self.mode_segment_btn(
                            ViewMode::Source,
                            0,
                            "纯源码模式 (Ctrl+/)",
                            icon_pencil(src_color),
                            t,
                            cx,
                        ))
                        .child(self.mode_segment_btn(
                            ViewMode::Split,
                            1,
                            "分栏对照模式：左源码 / 右实时预览 (Ctrl+Shift+D)",
                            icon_split_pane(split_color),
                            t,
                            cx,
                        ))
                        .child(self.mode_segment_btn(
                            ViewMode::Live,
                            2,
                            "流式视图模式：所见即所得，点击段落切源码",
                            Icon::new(IconName::Eye)
                                .small()
                                .text_color(rgb(live_color))
                                .into_any_element(),
                            t,
                            cx,
                        )),
                )
                // 参考截图顶部快捷图标：+  ?  🔍
                .child(
                    div()
                        .id("hdr-new-doc")
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            this.hovered_hint = if *hovered {
                                Some("新建空白文稿 (Ctrl+N)")
                            } else {
                                None
                            };
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            this.request_action(PendingAction::New, window, cx);
                        }))
                        .child(Icon::new(IconName::Plus).small().text_color(rgb(t.text_secondary))),
                )
                .child(
                    div()
                        .id("hdr-help")
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.0))
                        .bg(rgb(if self.help_open {
                            t.accent_soft_bg
                        } else {
                            t.bg_frame
                        }))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if self.help_open {
                            t.accent_bar
                        } else {
                            t.text_secondary
                        }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            this.hovered_hint = if *hovered {
                                Some("快捷键与交互指南 (F1)")
                            } else {
                                None
                            };
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            this.open_menu = None;
                            this.about_open = false;
                            this.help_open = !this.help_open;
                            cx.notify();
                        }))
                        .child("?"),
                )
                .child(
                    div()
                        .id("hdr-search")
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.0))
                        .bg(rgb(if self.search_open {
                            t.accent_soft_bg
                        } else {
                            t.bg_frame
                        }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            this.hovered_hint = if *hovered {
                                Some("全文搜索 (Ctrl+F) / 替换 (Ctrl+H)")
                            } else {
                                None
                            };
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            if this.search_open {
                                this.close_search(window, cx);
                            } else {
                                this.open_search(false, window, cx);
                            }
                        }))
                        .child(
                            Icon::new(IconName::Search).small().text_color(rgb(
                                if self.search_open {
                                    t.accent_bar
                                } else {
                                    t.text_secondary
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .id("hdr-palette")
                        .h(px(24.0))
                        .px(px(7.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .bg(rgb(if self.palette_open {
                            t.accent_soft_bg
                        } else {
                            t.bg_canvas
                        }))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if self.palette_open {
                            t.accent_bar
                        } else {
                            t.text_secondary
                        }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            this.hovered_hint = if *hovered {
                                Some("命令面板与跨文件全文搜索 (Ctrl+K / Ctrl+Shift+F)")
                            } else {
                                None
                            };
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            if this.palette_open {
                                this.close_palette(window, cx);
                            } else {
                                this.open_palette(PaletteMode::All, window, cx);
                            }
                        }))
                        .child("⌘K"),
                );
        }

        bar = bar.child(div().flex_1());

        if !self.welcome {
            // 右侧文档标题（对齐参考截图右侧 [Product] Title 风格）
            bar = bar
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child(truncate(&doc_title, 26)),
                        )
                        .child(if self.has_unsaved_changes(cx) {
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(rgb(t.amber_soft_bg))
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.amber))
                                .child(self.tr("● 未保存", "● Unsaved"))
                        } else {
                            div()
                        }),
                )
                .child(if self.zen_mode {
                    div().into_any_element()
                } else {
                    self.telemetry_hud(t).into_any_element()
                });
        }

        // 若检测到已校验的新版本，在顶栏右侧展示轻量可点击更新徽标
        if let Some(ver) = self.update_state.available_version() {
            let ver_label = format!("↑ v{ver}");
            bar = bar.child(
                div()
                    .id("hdr-update-pill")
                    .h(px(24.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(999.0))
                    .border_1()
                    .border_color(rgb(t.emerald))
                    .bg(rgb(t.emerald_soft_bg))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.emerald))
                    .cursor_pointer()
                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                        this.hovered_hint = if *hovered {
                            Some("发现已校验新版本：点击打开「关于」安全更新")
                        } else {
                            None
                        };
                        cx.notify();
                    }))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.open_menu = None;
                        this.help_open = false;
                        this.settings_open = false;
                        this.about_open = true;
                        this.update_banner_visible = false;
                        cx.notify();
                    }))
                    .child(ver_label),
            );
        }

        // 语言、设置与主题一键切换
        let theme_icon = if self.dark {
            IconName::Sun
        } else {
            IconName::Moon
        };
        let settings_active = self.settings_open;
        bar.child(
            div()
                .id("hdr-lang-toggle")
                .h(px(26.0))
                .px(px(7.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(t.bg_elevated))
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(t.text_secondary))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)).text_color(rgb(t.text_primary)))
                .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                    let hint = this.tr(
                        "切换界面语言：简体中文 / English",
                        "Switch UI language: English / 简体中文",
                    );
                    this.hovered_hint = if *hovered { Some(hint) } else { None };
                    cx.notify();
                }))
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.open_menu = None;
                    this.toggle_language(cx);
                }))
                .child(self.lang().short_code()),
        )
        .child(
            div()
                .id("hdr-settings")
                .h(px(26.0))
                .w(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(if settings_active {
                    t.accent
                } else {
                    t.border_hairline
                }))
                .bg(rgb(if settings_active {
                    t.accent_soft_bg
                } else {
                    t.bg_elevated
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                    this.hovered_hint = if *hovered {
                        Some("设置：字体排版 / 临时目录 / 图床 (Ctrl+,)")
                    } else {
                        None
                    };
                    cx.notify();
                }))
                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                    if this.settings_open {
                        this.close_settings(window, cx);
                    } else {
                        this.open_settings(window, cx);
                    }
                }))
                .child(icon_settings_sliders(if settings_active {
                    t.accent_bar
                } else {
                    t.text_secondary
                })),
        )
        .child(
            div()
                .id("theme-toggle")
                .h(px(26.0))
                .w(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(t.bg_elevated))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                    this.hovered_hint = if *hovered {
                        Some("切换暗黑极客 / 暖白纸感主题 (Ctrl+Shift+L)")
                    } else {
                        None
                    };
                    cx.notify();
                }))
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.open_menu = None;
                    this.set_dark_mode(!this.dark, cx);
                }))
                .child(Icon::new(theme_icon).small().text_color(rgb(t.text_secondary))),
        )
    }

    // ---------------------------------------------------------------- 下拉菜单浮层

    pub(super) fn menu_item_row(
        &self,
        id_key: usize,
        label: String,
        shortcut: &'static str,
        checked: bool,
        disabled: bool,
        t: Theme,
        on_trigger: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fg = if disabled {
            t.text_muted
        } else {
            t.text_primary
        };
        let mut row = div()
            .id(("menu-item", id_key))
            .w_full()
            .h(px(28.0))
            .px(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(16.0))
            .rounded(px(5.0));

        if !disabled {
            row = row
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.accent_soft_bg)))
                .on_click(cx.listener(move |this, ev, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    on_trigger(this, ev, window, cx);
                }));
        }

        row.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(
                    div()
                        .w(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if checked {
                            Icon::new(IconName::Check)
                                .xsmall()
                                .text_color(rgb(t.accent_bar))
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        }),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(fg))
                        .child(label),
                ),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(rgb(t.text_muted))
                .child(shortcut),
        )
        .into_any_element()
    }

    pub(super) fn menu_sep(&self, t: Theme) -> AnyElement {
        div()
            .w_full()
            .py(px(4.0))
            .px(px(8.0))
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            .into_any_element()
    }

    pub(super) fn menu_section_header(&self, title: &'static str, t: Theme) -> AnyElement {
        div()
            .w_full()
            .px(px(12.0))
            .pt(px(4.0))
            .pb(px(2.0))
            .text_size(px(9.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(t.text_muted))
            .child(title)
            .into_any_element()
    }

    pub(super) fn menu_dropdown_overlay(&self, menu: MenuId, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let base_x = if self.welcome { 10.0 } else { 42.0 };
        let panel_left = base_x
            + match menu {
                MenuId::File => 0.0,
                MenuId::Edit => 60.0,
                MenuId::Paragraph => 120.0,
                MenuId::Format => 180.0,
                MenuId::View => 240.0,
                MenuId::Help => 300.0,
            };
        let no_doc = self.welcome;

        let mut panel = div()
            .id("menu-dropdown-card")
            .min_w(px(262.0))
            .max_w(px(320.0))
            .p(px(5.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(t.border_subtle))
            .bg(rgb(t.bg_elevated))
            .flex()
            .flex_col()
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }));

        match menu {
            MenuId::File => {
                panel = panel
                    .child(self.menu_item_row(
                        101,
                        self.tr("新建文稿", "New Document").to_owned(),
                        "Ctrl+N",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.request_action(PendingAction::New, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        102,
                        self.tr("新建窗口", "New Window").to_owned(),
                        "Ctrl+Shift+N",
                        false,
                        false,
                        t,
                        |this, _, _window, cx| this.new_window(cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        103,
                        self.tr("打开...", "Open...").to_owned(),
                        "Ctrl+O",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.request_action(PendingAction::Open, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        104,
                        self.tr("打开文件夹...", "Open Folder...").to_owned(),
                        "Ctrl+Shift+O",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.open_folder_dialog(window, cx),
                        cx,
                    ));

                if !self.recent_files.is_empty() {
                    panel = panel.child(self.menu_section_header(self.tr("最近打开", "Recent"), t));
                    for (ri, path) in self.recent_files.iter().take(5).enumerate() {
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Document")
                            .to_owned();
                        let target = path.clone();
                        panel = panel.child(self.menu_item_row(
                            140 + ri,
                            format!("▸ {}", truncate(&name, 22)),
                            "",
                            false,
                            false,
                            t,
                            move |this, _, window, cx| {
                                this.request_action(
                                    PendingAction::OpenPath(target.clone()),
                                    window,
                                    cx,
                                );
                            },
                            cx,
                        ));
                    }
                    panel = panel.child(self.menu_item_row(
                        149,
                        self.tr("清空最近打开记录", "Clear Recent Files").to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, _window, cx| {
                            file_io::clear_recent_files(&mut this.recent_files);
                            let msg = this.tr("已清空最近打开记录", "Cleared recent files");
                            this.show_toast(msg, false);
                            cx.notify();
                        },
                        cx,
                    ));
                }

                panel = panel
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        105,
                        self.tr("保存", "Save").to_owned(),
                        "Ctrl+S",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.save(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        106,
                        self.tr("另存为...", "Save As...").to_owned(),
                        "Ctrl+Shift+S",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.save_as(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        107,
                        self.tr("导入 (HTML / CSV / LaTeX / 代码)...", "Import (HTML / CSV / LaTeX / Code)...").to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::Import, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_section_header(self.tr("导出", "Export"), t))
                    .child(self.menu_item_row(
                        119,
                        self.tr("导出为矢量 PDF (.pdf)...", "Export Vector PDF (.pdf)...").to_owned(),
                        "Typst",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.export_pdf_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        108,
                        self.tr("导出为 HTML (.html)...", "Export HTML (.html)...").to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.export_html_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        109,
                        self.tr("导出为 Typst 源码 (.typ)...", "Export Typst Source (.typ)...").to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.export_typst_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        110,
                        self.tr("导出为纯文本 (.txt)...", "Export Plain Text (.txt)...").to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.export_txt_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        111,
                        self.tr("打印 / 浏览器 PDF...", "Print / Browser PDF...").to_owned(),
                        "Ctrl+P",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.print_document(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        114,
                        self.tr("设置（语言 / 字体 / 缓存 / 图床）...", "Preferences (Language / Font / Cloud)...").to_owned(),
                        "Ctrl+,",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.open_settings(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        112,
                        self.tr("关闭当前文稿", "Close Document").to_owned(),
                        "Ctrl+W",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::GoWelcome, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        113,
                        self.tr("退出 Velo-MD", "Quit Velo-MD").to_owned(),
                        "Ctrl+Q",
                        false,
                        false,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::QuitApp, window, cx);
                        },
                        cx,
                    ));
            }
            MenuId::Edit => {
                let can_undo = !no_doc && self.can_undo_any(cx);
                let can_redo = !no_doc && self.can_redo_any();
                panel = panel
                    .child(self.menu_item_row(
                        201,
                        self.tr("撤销", "Undo").to_owned(),
                        "Ctrl+Z",
                        false,
                        !can_undo,
                        t,
                        |this, _, window, cx| {
                            this.perform_undo(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        202,
                        self.tr("重做", "Redo").to_owned(),
                        "Ctrl+Y",
                        false,
                        !can_redo,
                        t,
                        |this, _, window, cx| {
                            this.perform_redo(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        208,
                        self.tr("粘贴 / 粘贴剪贴板图片", "Paste Text / Clipboard Image").to_owned(),
                        "Ctrl+V",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.paste_from_clipboard(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        203,
                        self.tr("复制全文 Markdown", "Copy Full Markdown").to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.commit_active_block(Some(window), cx);
                            let full = this.doc.full_text();
                            cx.write_to_clipboard(ClipboardItem::new_string(full));
                            let msg = this.tr("✓ 已复制全文 Markdown 到剪贴板", "✓ Copied full Markdown");
                            this.show_toast(msg, false);
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        211,
                        self.tr("上移当前行 / 块", "Move Line / Block Up").to_owned(),
                        "Alt+↑",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.move_lines_or_block_vertical(-1, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        212,
                        self.tr("下移当前行 / 块", "Move Line / Block Down").to_owned(),
                        "Alt+↓",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.move_lines_or_block_vertical(1, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        213,
                        self.tr("向下复制当前行", "Duplicate Line Down").to_owned(),
                        "Ctrl+D",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.duplicate_active_lines(false, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        214,
                        self.tr("选中当前行", "Select Current Line").to_owned(),
                        "Ctrl+L",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.select_active_line(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        215,
                        self.tr("合并下一行", "Join Next Line").to_owned(),
                        "Ctrl+J",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.join_active_lines(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        216,
                        self.tr("删除当前行", "Delete Current Line").to_owned(),
                        "Ctrl+Shift+Backspace",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.delete_active_lines(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        210,
                        self.tr("在上方插入新段落", "Insert Block Above").to_owned(),
                        "Ctrl+Shift+Enter",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            let anchor = this.active_block.or(this.selected_block);
                            this.insert_and_edit_before(anchor, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        204,
                        self.tr("在下方插入新段落", "Insert Block Below").to_owned(),
                        "Ctrl+Enter",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            let anchor = this.active_block.or(this.selected_block);
                            this.insert_and_edit_after(anchor, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        205,
                        self.tr("删除当前段落块", "Delete Current Block").to_owned(),
                        "",
                        false,
                        no_doc || (self.active_block.is_none() && self.selected_block.is_none()),
                        t,
                        |this, _, window, cx| {
                            if this.active_block.is_some() {
                                this.delete_active_block(window, cx);
                            } else if let Some(ix) = this.selected_block {
                                this.active_block = Some(ix);
                                this.delete_active_block(window, cx);
                            }
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        206,
                        self.tr("查找...", "Find...").to_owned(),
                        "Ctrl+F",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.open_search(false, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        207,
                        self.tr("查找并替换...", "Find & Replace...").to_owned(),
                        "Ctrl+H",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.open_search(true, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        209,
                        self.tr("首选项 / 设置...", "Preferences...").to_owned(),
                        "Ctrl+,",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.open_settings(window, cx),
                        cx,
                    ));
            }
            MenuId::Paragraph => {
                panel = panel
                    .child(self.menu_item_row(
                        301,
                        self.tr("一级标题 (H1)", "Heading 1 (H1)").to_owned(),
                        "Ctrl+1",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(1), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        302,
                        self.tr("二级标题 (H2)", "Heading 2 (H2)").to_owned(),
                        "Ctrl+2",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(2), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        303,
                        self.tr("三级标题 (H3)", "Heading 3 (H3)").to_owned(),
                        "Ctrl+3",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(3), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        304,
                        self.tr("四级标题 (H4)", "Heading 4 (H4)").to_owned(),
                        "Ctrl+4",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(4), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        305,
                        self.tr("正文段落", "Paragraph").to_owned(),
                        "Ctrl+0",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Paragraph, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        306,
                        self.tr("围栏代码块", "Code Block").to_owned(),
                        "Ctrl+Shift+K",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::CodeBlock, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        307,
                        self.tr("独立公式块 ($$)", "Display Math ($$)").to_owned(),
                        "Ctrl+Shift+M",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::MathBlock, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        308,
                        self.tr("引用块 (>)", "Blockquote (>)").to_owned(),
                        "Ctrl+Shift+Q",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Quote, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        309,
                        self.tr("无序列表 (-)", "Bullet List (-)").to_owned(),
                        "Ctrl+Shift+U",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::BulletList, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        310,
                        self.tr("有序列表 (1.)", "Ordered List (1.)").to_owned(),
                        "Ctrl+Shift+7",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::OrderedList, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        311,
                        self.tr("任务清单 (- [ ])", "Task List (- [ ])").to_owned(),
                        "Ctrl+Shift+X",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::TaskList, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        312,
                        self.tr("插入 GFM 表格", "Insert GFM Table").to_owned(),
                        "Ctrl+Shift+T",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Table, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        313,
                        self.tr("水平分割线 (---)", "Horizontal Rule (---)").to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.apply_block_action(BlockFormat::HorizontalRule, window, cx)
                        },
                        cx,
                    ));
            }
            MenuId::Format => {
                panel = panel
                    .child(self.menu_item_row(
                        401,
                        self.tr("加粗 (**)", "Bold (**)").to_owned(),
                        "Ctrl+B",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Bold, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        402,
                        self.tr("斜体 (*)", "Italic (*)").to_owned(),
                        "Ctrl+I",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Italic, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        403,
                        self.tr("删除线 (~~)", "Strikethrough (~~)").to_owned(),
                        "Alt+Shift+5",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Strike, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        404,
                        self.tr("行内代码 (`)", "Inline Code (`)").to_owned(),
                        "Ctrl+`",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Code, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        405,
                        self.tr("行内公式 ($)", "Inline Math ($)").to_owned(),
                        "Ctrl+M",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Math, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        406,
                        self.tr("插入超链接", "Insert Link").to_owned(),
                        "Ctrl+Alt+K",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Link, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        407,
                        self.tr("插入本地图片...", "Insert Local Image...").to_owned(),
                        "Ctrl+Shift+I",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.insert_image_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        409,
                        self.tr("从剪贴板粘贴图片", "Paste Clipboard Image").to_owned(),
                        "Ctrl+V",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.paste_image_from_clipboard_action(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        408,
                        self.tr("清除行内格式", "Clear Inline Formatting").to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Clear, window, cx),
                        cx,
                    ));
            }
            MenuId::View => {
                panel = panel
                    .child(self.menu_item_row(
                        501,
                        self.tr("流式视图模式 (所见即所得)", "Live Preview Mode").to_owned(),
                        "",
                        self.view_mode == ViewMode::Live,
                        no_doc,
                        t,
                        |this, _, window, cx| this.set_view_mode(ViewMode::Live, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        502,
                        self.tr("分栏对照模式 (源码 + 预览)", "Split View (Source + Preview)").to_owned(),
                        "Ctrl+Shift+D",
                        self.view_mode == ViewMode::Split,
                        no_doc,
                        t,
                        |this, _, window, cx| this.set_view_mode(ViewMode::Split, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        503,
                        self.tr("纯源码模式", "Source Mode").to_owned(),
                        "Ctrl+/",
                        self.view_mode == ViewMode::Source,
                        no_doc,
                        t,
                        |this, _, window, cx| this.set_view_mode(ViewMode::Source, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        504,
                        self.tr("显示左侧边栏", "Show Sidebar").to_owned(),
                        "Ctrl+\\",
                        self.sidebar_open && !self.zen_mode,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = !this.sidebar_open;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        505,
                        self.tr("显示快捷操作工具栏", "Show Quick Toolbar").to_owned(),
                        "Ctrl+Shift+B",
                        self.toolbar_open && !self.zen_mode,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.toolbar_open = !this.toolbar_open;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        506,
                        self.tr("侧边栏：文件树", "Sidebar: Files").to_owned(),
                        "",
                        self.sidebar_tab == 0,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = true;
                            this.sidebar_tab = 0;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        507,
                        self.tr("侧边栏：文档大纲", "Sidebar: Outline").to_owned(),
                        "",
                        self.sidebar_tab == 1,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = true;
                            this.sidebar_tab = 1;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        508,
                        self.tr("侧边栏：跳行与指标", "Sidebar: Metrics").to_owned(),
                        "",
                        self.sidebar_tab == 2,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = true;
                            this.sidebar_tab = 2;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        509,
                        self.tr("专注模式 (Zen Mode)", "Zen Mode").to_owned(),
                        "Ctrl+Shift+E",
                        self.zen_mode,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = !this.zen_mode;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        510,
                        if self.dark {
                            self.tr("切换暖白纸感主题", "Switch to Warm Paper Light").to_owned()
                        } else {
                            self.tr("切换暗黑极客主题", "Switch to Dark Geek").to_owned()
                        },
                        "Ctrl+Shift+L",
                        false,
                        false,
                        t,
                        |this, _, _window, cx| {
                            this.set_dark_mode(!this.dark, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        511,
                        self.tr("切换界面语言 → English", "Switch UI Language → 简体中文").to_owned(),
                        self.lang().short_code(),
                        false,
                        false,
                        t,
                        |this, _, _window, cx| {
                            this.toggle_language(cx);
                        },
                        cx,
                    ));
            }
            MenuId::Help => {
                panel = panel
                    .child(self.menu_item_row(
                        601,
                        self.tr("快捷键与交互指南", "Keyboard Shortcuts & Guide").to_owned(),
                        "F1",
                        self.help_open,
                        false,
                        t,
                        |this, _, _window, cx| {
                            this.about_open = false;
                            this.help_open = true;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        602,
                        self.tr("打开交互演示文稿 (Showcase)", "Open Interactive Showcase").to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.load_showcase_now(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        603,
                        self.tr("生成 50MB 极限压测文稿", "Generate 50MB Stress Document").to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.load_stress_now(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        604,
                        self.tr("返回欢迎启动台", "Back to Welcome Screen").to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::GoWelcome, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        605,
                        if self.update_state.available_version().is_some() {
                            self.tr("关于 Velo-MD  ● 有新版本", "About Velo-MD  ● Update Available").to_owned()
                        } else {
                            self.tr("关于 Velo-MD", "About Velo-MD").to_owned()
                        },
                        "",
                        self.about_open,
                        false,
                        t,
                        |this, _, _window, cx| {
                            this.help_open = false;
                            this.about_open = true;
                            this.update_banner_visible = false;
                            cx.notify();
                        },
                        cx,
                    ));
            }
        }

        div()
            .id("menu-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .flex_col()
            .items_start()
            .pt(px(MENUBAR_HEIGHT + 2.0))
            .pl(px(panel_left))
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.close_menu(cx);
            }))
            .child(panel)
    }

    // ---------------------------------------------------------------- 第二行：常见操作快捷工具栏

    pub(super) fn tool_btn(
        &self,
        id_num: usize,
        hint: &'static str,
        disabled: bool,
        highlighted: bool,
        icon_el: AnyElement,
        t: Theme,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut el = div()
            .id(("tool-btn", id_num))
            .h(px(26.0))
            .min_w(px(28.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .bg(rgb(if highlighted {
                t.accent_soft_bg
            } else {
                t.bg_sidebar
            }));

        if !disabled {
            el = el
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                    if *hovered {
                        this.hovered_hint = Some(hint);
                        cx.notify();
                    } else if this.hovered_hint == Some(hint) {
                        this.hovered_hint = None;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, ev, window, cx| {
                    this.open_menu = None;
                    on_click(this, ev, window, cx);
                }));
        }

        el.child(icon_el).into_any_element()
    }

    pub(super) fn tool_sep(&self, t: Theme) -> AnyElement {
        div()
            .w(px(1.0))
            .h(px(16.0))
            .mx(px(4.0))
            .bg(rgb(t.border_subtle))
            .into_any_element()
    }

    /// 常见文件快捷按钮 + Markdown 排版快捷工具栏（对齐参考截图双排紧凑桌面风）。
    pub(super) fn quick_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let fg = t.text_secondary;
        let muted = t.text_muted;
        let dirty = self.has_unsaved_changes(cx);
        let can_undo = self.can_undo_any(cx);
        let can_redo = self.can_redo_any();
        let save_color = if dirty { t.accent_bar } else { fg };

        let right_hint = self.hovered_hint.unwrap_or(match self.view_mode {
            ViewMode::Live => self.tr(
                "流式视图 · 单击段落切源码，↑/↓ 跨段游走，Esc 写回",
                "Live View · Click any block to edit, ↑/↓ cross blocks, Esc commit",
            ),
            ViewMode::Split => self.tr(
                "分栏对照 · 左源码实时同步右预览，↑/↓ 跨段游走",
                "Split View · Source synced live with preview",
            ),
            ViewMode::Source => self.tr(
                "纯源码模式 · 原样直编 · ↑/↓ 跨段游走",
                "Source Mode · Direct raw editing · ↑/↓ cross blocks",
            ),
        });

        div()
            .h(px(TOOLBAR_HEIGHT))
            .w_full()
            .px(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .bg(rgb(t.bg_sidebar))
            // Group 1: 高频文件快捷按钮（新建 / 打开 / 打开文件夹 / 保存 / 导出 / 打印）
            .child(self.tool_btn(
                1,
                "新建空白文稿 (Ctrl+N)",
                false,
                false,
                Icon::new(IconName::File).small().text_color(rgb(fg)).into_any_element(),
                t,
                |this, _, window, cx| this.request_action(PendingAction::New, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                2,
                "打开本地文件 (Ctrl+O)",
                false,
                false,
                Icon::new(IconName::FolderOpen)
                    .small()
                    .text_color(rgb(fg))
                    .into_any_element(),
                t,
                |this, _, window, cx| this.request_action(PendingAction::Open, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                3,
                "打开文件夹到左侧文件树 (Ctrl+Shift+O)",
                false,
                self.workspace_folder.is_some() && self.sidebar_tab == 0,
                Icon::new(IconName::Folder).small().text_color(rgb(fg)).into_any_element(),
                t,
                |this, _, window, cx| this.open_folder_dialog(window, cx),
                cx,
            ))
            .child(self.tool_btn(
                4,
                "保存文稿 (Ctrl+S)",
                false,
                dirty,
                icon_save_disk(save_color, dirty, t.amber),
                t,
                |this, _, window, cx| {
                    this.save(window, cx);
                },
                cx,
            ))
            .child(self.tool_btn(
                5,
                "导出为自包含 HTML（含离线 Typst 公式）",
                false,
                false,
                Icon::new(IconName::ExternalLink)
                    .small()
                    .text_color(rgb(fg))
                    .into_any_element(),
                t,
                |this, _, window, cx| this.export_html_dialog(window, cx),
                cx,
            ))
            .child(self.tool_btn(
                6,
                "打印 / 另存为 PDF (Ctrl+P)",
                false,
                false,
                icon_printer(fg),
                t,
                |this, _, window, cx| this.print_document(window, cx),
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 2: 撤销 / 重做（对齐截图 ↶ ↷）
            .child(self.tool_btn(
                7,
                "撤销 (Ctrl+Z)",
                !can_undo,
                false,
                Icon::new(IconName::Undo2)
                    .small()
                    .text_color(rgb(if can_undo { fg } else { muted }))
                    .into_any_element(),
                t,
                |this, _, window, cx| {
                    this.perform_undo(window, cx);
                },
                cx,
            ))
            .child(self.tool_btn(
                8,
                "重做 (Ctrl+Y)",
                !can_redo,
                false,
                Icon::new(IconName::Redo2)
                    .small()
                    .text_color(rgb(if can_redo { fg } else { muted }))
                    .into_any_element(),
                t,
                |this, _, window, cx| {
                    this.perform_redo(window, cx);
                },
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 3: 文本样式与标题（对齐截图 B I S̶ H）
            .child(self.tool_btn(
                9,
                "加粗 **text** (Ctrl+B)",
                false,
                false,
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(fg))
                    .child("B")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Bold, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                10,
                "斜体 *text* (Ctrl+I)",
                false,
                false,
                div()
                    .text_size(px(13.5))
                    .italic()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child("I")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Italic, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                11,
                "删除线 ~~text~~ (Alt+Shift+5)",
                false,
                false,
                icon_strike_s(fg),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Strike, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                12,
                "切换标题层级 H1→H4→正文 (Ctrl+1~4)",
                false,
                false,
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child("H")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::CycleHeading, window, cx),
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 4: 代码、引用、列表、任务框（对齐截图 </> ❞ •≡ 12≡ ☑）
            .child(self.tool_btn(
                13,
                "围栏代码块 (Ctrl+Shift+K)",
                false,
                false,
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child("</>")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::CodeBlock, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                14,
                "引用块 > (Ctrl+Shift+Q)",
                false,
                false,
                div()
                    .text_size(px(14.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(fg))
                    .child("❞")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::Quote, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                15,
                "无序列表 - (Ctrl+Shift+U)",
                false,
                false,
                icon_bullet_list(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::BulletList, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                16,
                "有序列表 1. (Ctrl+Shift+7)",
                false,
                false,
                icon_ordered_list(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::OrderedList, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                17,
                "任务清单 - [ ] (Ctrl+Shift+X)",
                false,
                false,
                icon_task_box(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::TaskList, window, cx),
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 5: 链接、图片、表格、分割线、公式（对齐截图 🔗 🖼 ⊞ — ∑）
            .child(self.tool_btn(
                18,
                "插入超链接 [text](url) (Ctrl+K)",
                false,
                false,
                icon_link_chain(fg),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Link, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                19,
                "插入本地图片 (Ctrl+Shift+I，支持 Ctrl+V 直接粘贴截图或拖放图片)",
                false,
                false,
                Icon::new(IconName::Frame)
                    .small()
                    .text_color(rgb(fg))
                    .into_any_element(),
                t,
                |this, _, window, cx| this.insert_image_dialog(window, cx),
                cx,
            ))
            .child(self.tool_btn(
                20,
                "插入 GFM 表格 (Ctrl+Shift+T)",
                false,
                false,
                icon_table_grid(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::Table, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                21,
                "插入水平分割线 ---",
                false,
                false,
                icon_hrule(fg),
                t,
                |this, _, window, cx| {
                    this.apply_block_action(BlockFormat::HorizontalRule, window, cx)
                },
                cx,
            ))
            .child(self.tool_btn(
                22,
                "插入 Typst / LaTeX 数学公式块 $$ (Ctrl+Shift+M)",
                false,
                false,
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.accent_bar))
                    .child("∑")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::MathBlock, window, cx),
                cx,
            ))
            .child(div().flex_1())
            .child(
                div()
                    .px(px(6.0))
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(right_hint),
            )
    }

    // ---------------------------------------------------------------- 脏文档居中确认弹窗与搜索替换条

    pub(super) fn dirty_confirm_modal_overlay(
        &self,
        action: PendingAction,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme();
        let is_closing = matches!(action, PendingAction::CloseWindow | PendingAction::QuitApp);
        let is_closing_tab = matches!(action, PendingAction::CloseTab(_));
        let doc_name = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("未命名文稿.md");
        let (title, message, save_label, discard_label) = if is_closing {
            (
                "关闭前是否保存修改？",
                format!(
                    "文稿「{doc_name}」包含未保存的更改。若选择不保存，本次修改将永久丢失。"
                ),
                "保存并退出",
                "不保存直接退出",
            )
        } else if is_closing_tab {
            (
                "关闭标签页前是否保存修改？",
                format!(
                    "标签页「{doc_name}」包含未保存的更改。关闭后未保存内容将丢失。"
                ),
                "保存并关闭",
                "不保存关闭",
            )
        } else {
            (
                "当前文稿存在未保存的修改",
                format!("继续操作前，是否先将对「{doc_name}」的更改原子保存到磁盘？"),
                "保存并继续",
                "放弃修改",
            )
        };
        let action_save = action.clone();
        let action_discard = action;

        div()
            .id("dirty-confirm-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.pending_action = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("dirty-confirm-dialog")
                    .w(px(440.0))
                    .max_w(px(520.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .p(px(20.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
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
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(8.0))
                                    .bg(rgb(t.amber_soft_bg))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.amber))
                                    .child("!"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(t.text_muted))
                                            .child("未保存修改保护 · 原子写入零损毁"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .line_height(px(19.5))
                            .text_color(rgb(t.text_secondary))
                            .child(message),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("dirty-cancel")
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(rgb(t.bg_code_card))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.pending_action = None;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child("取消 (Esc)"),
                            )
                            .child(
                                div()
                                    .id("dirty-discard-continue")
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(rgb(t.danger_bg))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.danger))
                                    .cursor_pointer()
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, window, cx| {
                                            cx.stop_propagation();
                                            this.execute_action(
                                                action_discard.clone(),
                                                window,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(discard_label),
                            )
                            .child(
                                div()
                                    .id("dirty-save-continue")
                                    .h(px(30.0))
                                    .px(px(14.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(rgb(t.accent))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, window, cx| {
                                            cx.stop_propagation();
                                            this.save_with_continuation(
                                                Some(action_save.clone()),
                                                window,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(save_label),
                            ),
                    ),
            )
    }

    pub(super) fn search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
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

        let mut bar = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(6.0))
            .bg(rgb(t.bg_sidebar))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                if (cmd && !m.alt && key == "v") || (m.shift && !cmd && !m.alt && key == "insert") {
                    cx.stop_propagation();
                    return;
                }
                if key == "escape" {
                    this.close_search(window, cx);
                } else if key == "enter" {
                    let delta = if m.shift { -1 } else { 1 };
                    this.goto_match(delta, cx);
                }
            }))
            .child(
                div()
                    .h(px(28.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("search-toggle-replace")
                            .w(px(20.0))
                            .h(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.replace_open = !this.replace_open;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if self.replace_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .text_color(rgb(t.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child("查找"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Textarea::new(&self.search_input).h(px(26.0))),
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
                    ),
            );

        if self.replace_open {
            bar = bar.child(
                div()
                    .h(px(28.0))
                    .w_full()
                    .pl(px(28.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_secondary))
                            .child("替换"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Textarea::new(&self.replace_input).h(px(26.0))),
                    )
                    .child(
                        div()
                            .id("replace-one-btn")
                            .h(px(24.0))
                            .px(px(9.0))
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
                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                this.replace_current_match(window, cx);
                            }))
                            .child("替换当前"),
                    )
                    .child(
                        div()
                            .id("replace-all-btn")
                            .h(px(24.0))
                            .px(px(9.0))
                            .flex()
                            .items_center()
                            .rounded(px(5.0))
                            .bg(rgb(t.accent))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFFFF_FFFF))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                this.replace_all_matches(window, cx);
                            }))
                            .child("全部替换"),
                    ),
            );
        }

        bar
    }

}
