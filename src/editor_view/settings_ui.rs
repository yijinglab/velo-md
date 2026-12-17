//! 双栏「偏好设置」工作台状态同步与视图渲染。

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
    // ---------------------------------------------------------------- 设置弹窗（双栏工作台：外观与排版 / 存储与缓存 / 云端图床）

    pub(super) fn set_dark_mode(&mut self, dark: bool, cx: &mut Context<Self>) {
        if self.dark != dark || self.settings.dark_mode != dark {
            self.dark = dark;
            self.settings.dark_mode = dark;
            KitTheme::change(
                if dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                },
                None,
                cx,
            );
            let _ = self.settings.save();
        }
        cx.notify();
    }

    pub(super) fn refresh_settings_cache_stats(&mut self) {
        self.settings_cache_stats = image_engine::remote_disk_cache_stats();
    }

    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        self.help_open = false;
        self.about_open = false;
        self.formula_modal = None;
        self.image_modal = None;
        self.settings_open = true;
        self.settings_test_status = None;
        self.settings_test_url = None;
        self.settings_bed_tab = match self.settings.image_bed_provider {
            ImageBedProvider::TencentCos => 1,
            ImageBedProvider::AliyunOss => 2,
            ImageBedProvider::CustomWeb => 3,
            _ => self.settings_bed_tab.min(3),
        };
        self.refresh_settings_cache_stats();
        sync_inputs_from_settings(&self.settings_inputs, &self.settings, window, cx);
        cx.notify();
    }

    pub(super) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_settings_inputs_in_render(window, cx);
        self.settings.sanitize();
        let _ = self.settings.save();
        self.settings_open = false;
        self.rebuild_all_heights();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn save_settings_with_toast(&mut self, show_ok: bool, cx: &mut Context<Self>) {
        self.settings.sanitize();
        match self.settings.save() {
            Ok(()) => {
                if show_ok {
                    self.show_toast("✓ 设置已保存并生效", false);
                }
            }
            Err(err) => {
                self.show_toast(format!("保存设置失败: {err}"), true);
            }
        }
        cx.notify();
    }

    pub(super) fn apply_typography_change(&mut self, cx: &mut Context<Self>) {
        self.settings.sanitize();
        let _ = self.settings.save();
        self.rebuild_all_heights();
        cx.notify();
    }

    pub(super) fn pick_custom_temp_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.begin_file_dialog(cx) {
            return;
        }
        let current = settings::effective_temp_dir();
        let start_dir = current.is_dir().then_some(current);
        cx.spawn_in(window, async move |this, cx| {
            let mut dialog =
                rfd::AsyncFileDialog::new().set_title("选择自定义临时与缓存目录");
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.pick_folder().await.map(|h| h.path().to_path_buf());
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_dialog_open = false;
                let Some(dir) = picked else {
                    cx.notify();
                    return;
                };
                let path_str = dir.to_string_lossy().into_owned();
                this.settings.custom_temp_dir = path_str.clone();
                this.settings_inputs
                    .temp_dir
                    .update(cx, |s, cx| s.set_value(path_str, &mut *window, cx));
                this.save_settings_with_toast(true, cx);
                this.refresh_settings_cache_stats();
            });
        })
        .detach();
    }

    pub(super) fn test_current_image_bed(&mut self, cx: &mut Context<Self>) {
        if self.settings_testing_bed {
            return;
        }
        let provider = match self.settings_bed_tab {
            0 => ImageBedProvider::Github,
            1 => ImageBedProvider::TencentCos,
            2 => ImageBedProvider::AliyunOss,
            _ => ImageBedProvider::CustomWeb,
        };
        let mut test_cfg = self.settings.clone();
        test_cfg.sanitize();
        test_cfg.image_bed_provider = provider;
        let label = provider.label();

        self.settings_testing_bed = true;
        self.settings_test_url = None;
        self.settings_test_status = Some((format!("⏳ 正在向 {label} 上传 1×1 测试图…"), false));
        cx.notify();

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    let png = uploader::tiny_test_png_bytes();
                    uploader::upload_image_bytes(&test_cfg, "png", &png)
                })
                .await;

            this.update(cx, |this, cx| {
                this.settings_testing_bed = false;
                match res {
                    Ok(url) => {
                        this.settings_test_url = Some(url.clone());
                        this.settings_test_status =
                            Some((format!("✓ {label} 上传成功！返回链接：{url}"), false));
                    }
                    Err(err) => {
                        this.settings_test_url = None;
                        this.settings_test_status = Some((format!("✗ {err}"), true));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 仅在设置弹窗打开时同步单行文本输入内容至 `self.settings`，清洗回车换行。
    pub(super) fn sync_settings_inputs_in_render(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        if sync_single_line_input(
            &self.settings_inputs.font_family,
            &mut self.settings.font_family,
            window,
            cx,
        ) {
            self.rebuild_all_heights();
        }
        if sync_single_line_input(
            &self.settings_inputs.temp_dir,
            &mut self.settings.custom_temp_dir,
            window,
            cx,
        ) {
            settings::sync_runtime_temp_dir(&self.settings.custom_temp_dir);
            self.refresh_settings_cache_stats();
        }
        sync_single_line_input(
            &self.settings_inputs.gh_owner,
            &mut self.settings.github.owner,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_repo,
            &mut self.settings.github.repo,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_branch,
            &mut self.settings.github.branch,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_token,
            &mut self.settings.github.token,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_prefix,
            &mut self.settings.github.path_prefix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_domain,
            &mut self.settings.github.custom_domain,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_secret_id,
            &mut self.settings.tencent_cos.secret_id,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_secret_key,
            &mut self.settings.tencent_cos.secret_key,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_bucket,
            &mut self.settings.tencent_cos.bucket,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_region,
            &mut self.settings.tencent_cos.region,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_prefix,
            &mut self.settings.tencent_cos.path_prefix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_domain,
            &mut self.settings.tencent_cos.custom_domain,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_url_suffix,
            &mut self.settings.tencent_cos.url_suffix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_ak_id,
            &mut self.settings.aliyun_oss.access_key_id,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_ak_secret,
            &mut self.settings.aliyun_oss.access_key_secret,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_bucket,
            &mut self.settings.aliyun_oss.bucket,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_endpoint,
            &mut self.settings.aliyun_oss.endpoint,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_prefix,
            &mut self.settings.aliyun_oss.path_prefix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_domain,
            &mut self.settings.aliyun_oss.custom_domain,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_url_suffix,
            &mut self.settings.aliyun_oss.url_suffix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_api_url,
            &mut self.settings.custom_web.api_url,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_post_param,
            &mut self.settings.custom_web.post_param,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_json_path,
            &mut self.settings.custom_web.json_path,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_headers,
            &mut self.settings.custom_web.custom_headers,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_body,
            &mut self.settings.custom_web.custom_body,
            window,
            cx,
        );
    }

    pub(super) fn settings_nav_item(
        &self,
        tab_id: u8,
        icon: IconName,
        title: &'static str,
        subtitle: &'static str,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.settings_tab == tab_id;
        let mut row = div()
            .id(("settings-nav", tab_id as usize))
            .w_full()
            .px(px(10.0))
            .py(px(9.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(if active {
                t.accent
            } else {
                t.bg_sidebar
            }))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_sidebar
            }))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.settings_tab = tab_id;
                if tab_id == 1 {
                    this.refresh_settings_cache_stats();
                }
                cx.notify();
            }))
            .child(
                div()
                    .w(px(28.0))
                    .h(px(28.0))
                    .flex_shrink_0()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(if active {
                        t.accent
                    } else {
                        t.border_hairline
                    }))
                    .bg(rgb(if active {
                        t.accent
                    } else {
                        t.bg_elevated
                    }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(icon).xsmall().text_color(rgb(if active {
                            0xFFFF_FFFF
                        } else {
                            t.text_secondary
                        })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.5))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(rgb(if active {
                                t.text_primary
                            } else {
                                t.text_secondary
                            }))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(if active {
                                t.accent_bar
                            } else {
                                t.text_muted
                            }))
                            .child(subtitle),
                    ),
            );
        if active {
            row = row.child(
                Icon::new(IconName::ChevronRight)
                    .xsmall()
                    .text_color(rgb(t.accent_bar)),
            );
        }
        row.into_any_element()
    }

    pub(super) fn settings_input_field(
        &self,
        label: &'static str,
        hint: &'static str,
        icon: IconName,
        entity: &Entity<InputState>,
        is_secret: bool,
        t: Theme,
    ) -> AnyElement {
        let mut input_el = Input::new(entity)
            .h(px(30.0))
            .appearance(false)
            .bordered(false)
            .focus_bordered(false);
        if is_secret {
            input_el = input_el.mask_toggle();
        } else {
            input_el = input_el.cleanable(true);
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_primary))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(hint),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(34.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(Icon::new(icon).xsmall().text_color(rgb(t.text_muted)))
                    .child(div().flex_1().min_w_0().child(input_el)),
            )
            .into_any_element()
    }

    pub(super) fn settings_theme_card(
        &self,
        is_dark_card: bool,
        title: &'static str,
        subtitle: &'static str,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.dark == is_dark_card;
        let preview_t = if is_dark_card {
            Theme::dark()
        } else {
            Theme::light()
        };
        let icon = if is_dark_card {
            IconName::Moon
        } else {
            IconName::Sun
        };
        let idx = usize::from(!is_dark_card);

        div()
            .id(("theme-card", idx))
            .flex_1()
            .min_w_0()
            .p(px(11.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(if active {
                t.accent
            } else {
                t.border_hairline
            }))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_elevated
            }))
            .flex()
            .flex_col()
            .gap(px(9.0))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.set_dark_mode(is_dark_card, cx);
            }))
            // 迷你编辑器窗体示意图
            .child(
                div()
                    .w_full()
                    .h(px(48.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(preview_t.border_subtle))
                    .bg(rgb(preview_t.bg_canvas))
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    // 迷你侧栏
                    .child(
                        div()
                            .w(px(52.0))
                            .h_full()
                            .bg(rgb(preview_t.bg_sidebar))
                            .p(px(6.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(3.0))
                                    .child(div().w(px(4.5)).h(px(4.5)).rounded(px(3.0)).bg(rgb(preview_t.danger)))
                                    .child(div().w(px(4.5)).h(px(4.5)).rounded(px(3.0)).bg(rgb(preview_t.amber)))
                                    .child(div().w(px(4.5)).h(px(4.5)).rounded(px(3.0)).bg(rgb(preview_t.emerald))),
                            )
                            .child(
                                div()
                                    .mt(px(3.0))
                                    .w(px(34.0))
                                    .h(px(4.0))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.accent_bar)),
                            )
                            .child(
                                div()
                                    .w(px(28.0))
                                    .h(px(3.5))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.border_subtle)),
                            )
                            .child(
                                div()
                                    .w(px(22.0))
                                    .h(px(3.5))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.border_hairline)),
                            ),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(preview_t.border_hairline)))
                    // 迷你正文画布
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .px(px(10.0))
                            .py(px(7.0))
                            .flex()
                            .flex_col()
                            .justify_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .w(px(74.0))
                                    .h(px(5.5))
                                    .rounded(px(2.5))
                                    .bg(rgb(preview_t.text_primary)),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(14.0))
                                    .px(px(6.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(rgb(preview_t.accent))
                                    .bg(rgb(preview_t.bg_active_block))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .w(px(2.5))
                                            .h(px(8.0))
                                            .rounded(px(1.5))
                                            .bg(rgb(preview_t.accent_bar)),
                                    )
                                    .child(
                                        div()
                                            .w(px(86.0))
                                            .h(px(3.5))
                                            .rounded(px(2.0))
                                            .bg(rgb(preview_t.text_secondary)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(96.0))
                                    .h(px(3.5))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.text_muted)),
                            ),
                    ),
            )
            // 底部标题与激活徽标
            .child(
                div()
                    .w_full()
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
                            .gap(px(7.0))
                            .child(
                                Icon::new(icon).small().text_color(rgb(if active {
                                    t.accent_bar
                                } else {
                                    t.text_secondary
                                })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(subtitle),
                                    ),
                            ),
                    )
                    .child(if active {
                        Icon::new(IconName::CircleCheck)
                            .small()
                            .text_color(rgb(t.accent_bar))
                            .into_any_element()
                    } else {
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(7.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }

    pub(super) fn settings_provider_card(
        &self,
        index: usize,
        provider: ImageBedProvider,
        icon: IconName,
        protocol: &'static str,
        desc: &'static str,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.settings.image_bed_provider == provider;
        div()
            .id(("bed-card", index))
            .flex_1()
            .min_w_0()
            .p(px(12.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(if active {
                t.accent
            } else {
                t.border_hairline
            }))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_elevated
            }))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.settings.image_bed_provider = provider;
                match provider {
                    ImageBedProvider::Github => this.settings_bed_tab = 0,
                    ImageBedProvider::TencentCos => this.settings_bed_tab = 1,
                    ImageBedProvider::AliyunOss => this.settings_bed_tab = 2,
                    ImageBedProvider::CustomWeb => this.settings_bed_tab = 3,
                    ImageBedProvider::Local => {}
                }
                this.save_settings_with_toast(false, cx);
            }))
            .child(
                div()
                    .w_full()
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
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .flex_shrink_0()
                                    .rounded(px(7.0))
                                    .bg(rgb(if active {
                                        t.accent
                                    } else {
                                        t.bg_canvas
                                    }))
                                    .border_1()
                                    .border_color(rgb(if active {
                                        t.accent
                                    } else {
                                        t.border_hairline
                                    }))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(icon).xsmall().text_color(rgb(if active {
                                            0xFFFF_FFFF
                                        } else {
                                            t.text_secondary
                                        })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(provider.label()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(if active {
                                                t.accent_bar
                                            } else {
                                                t.text_muted
                                            }))
                                            .child(protocol),
                                    ),
                            ),
                    )
                    .child(if active {
                        Icon::new(IconName::CircleCheck)
                            .small()
                            .text_color(rgb(t.emerald))
                            .into_any_element()
                    } else {
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(7.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .line_height(px(15.0))
                    .text_color(rgb(t.text_secondary))
                    .child(desc),
            )
            .into_any_element()
    }

    pub(super) fn settings_path_row(
        &self,
        row_id: usize,
        label: &'static str,
        path_value: String,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let copy_val = path_value.clone();
        div()
            .w_full()
            .px(px(14.0))
            .py(px(11.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_muted))
                            .child(label),
                    )
                    .child(
                        div()
                            .w_full()
                            .px(px(8.0))
                            .py(px(4.5))
                            .rounded(px(5.0))
                            .bg(rgb(t.bg_code_inline))
                            .text_size(px(11.0))
                            .line_height(px(16.0))
                            .text_color(rgb(t.text_primary))
                            .child(StyledText::new(path_value)),
                    ),
            )
            .child(
                div()
                    .id(("copy-path-btn", row_id))
                    .flex_shrink_0()
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_val.clone()));
                        this.show_toast("✓ 已复制路径到剪贴板", false);
                        cx.notify();
                    }))
                    .child(Icon::new(IconName::Copy).xsmall().text_color(rgb(t.text_muted)))
                    .child("复制"),
            )
            .into_any_element()
    }

    pub(super) fn settings_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let tm = self.settings.typography_metrics();

        let (page_title, page_desc) = match self.settings_tab {
            0 => (
                self.tr("外观、语言与排版", "Appearance, Language & Typography"),
                self.tr(
                    "切换中英双语界面、明暗主题与阅读韵律，所有调整实时重算虚拟列表行高",
                    "Switch UI language, color theme, and typography rhythm with instant relayout",
                ),
            ),
            1 => (
                self.tr("存储、自动保存与缓存", "Storage, Auto-Save & Cache"),
                self.tr(
                    "管理防抖自动保存、远程图片本地磁盘缓存池与本机配置文件",
                    "Configure debounced auto-save, remote image disk cache, and local settings path",
                ),
            ),
            _ => (
                self.tr("云端图床服务", "Cloud Image Hosting"),
                self.tr(
                    "粘贴、拖入或插入图片时后台静默上传并替换为公网链接，失败自动回退本地",
                    "Auto-upload pasted/dropped images in background with automatic local fallback",
                ),
            ),
        };

        let body_content: AnyElement = match self.settings_tab {
            // Tab 0：外观与排版
            0 => {
                // 1) 正文字体标本 2×4 网格（按操作系统优先呈现原生与常见安装字体）
                #[cfg(target_os = "linux")]
                let font_presets: [(&str, &str, &str); 8] = [
                    ("系统默认", "跟随系统 UI", ""),
                    ("Noto 黑体", "Linux 中文首选", "Noto Sans CJK SC"),
                    ("思源黑体", "现代无衬线", "Source Han Sans SC"),
                    ("文泉驿微米黑", "开源屏显黑体", "WenQuanYi Micro Hei"),
                    ("Noto 宋体", "书刊衬线体", "Noto Serif CJK SC"),
                    ("霞鹜文楷", "温润人文楷书", "LXGW WenKai"),
                    ("Ubuntu", "Ubuntu 原生", "Ubuntu"),
                    ("JetBrains Mono", "极客等宽字体", "JetBrains Mono"),
                ];
                #[cfg(target_os = "macos")]
                let font_presets: [(&str, &str, &str); 8] = [
                    ("系统默认", "跟随系统 UI", ""),
                    ("苹方黑体", "macOS 原生", "PingFang SC"),
                    ("冬青黑体", "日系清晰黑体", "Hiragino Sans GB"),
                    ("华文宋体", "macOS 书刊宋体", "Songti SC"),
                    ("霞鹜文楷", "温润人文楷书", "LXGW WenKai"),
                    ("思源黑体", "现代无衬线", "Source Han Sans SC"),
                    ("Inter", "西文现代几何", "Inter"),
                    ("JetBrains Mono", "极客等宽字体", "JetBrains Mono"),
                ];
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                let font_presets: [(&str, &str, &str); 8] = [
                    ("系统默认", "跟随系统 UI", ""),
                    ("微软雅黑", "清晰屏显黑体", "Microsoft YaHei"),
                    ("霞鹜文楷", "温润人文楷书", "LXGW WenKai"),
                    ("思源黑体", "现代无衬线", "Source Han Sans SC"),
                    ("思源宋体", "典雅书刊宋体", "Source Han Serif SC"),
                    ("苹方黑体", "macOS 原生", "PingFang SC"),
                    ("Inter", "西文现代几何", "Inter"),
                    ("JetBrains Mono", "极客等宽字体", "JetBrains Mono"),
                ];
                let mut font_row_top = div().w_full().flex().flex_row().gap(px(8.0));
                let mut font_row_bottom = div().w_full().flex().flex_row().gap(px(8.0));
                for (fi, &(title, style_tag, fam)) in font_presets.iter().enumerate() {
                    let active = self.settings.font_family.trim().eq_ignore_ascii_case(fam);
                    let fam_owned = fam.to_owned();
                    let mut glyph = div()
                        .w(px(30.0))
                        .h(px(30.0))
                        .flex_shrink_0()
                        .rounded(px(6.0))
                        .bg(rgb(if active { t.accent } else { t.bg_frame }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if active {
                            0xFFFF_FFFF
                        } else {
                            t.text_primary
                        }))
                        .child("永");
                    if !fam.is_empty() {
                        glyph = glyph.font_family(SharedString::from(fam));
                    }
                    let card = div()
                        .id(("font-specimen", fi))
                        .flex_1()
                        .min_w_0()
                        .p(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rgb(if active {
                            t.accent
                        } else {
                            t.border_hairline
                        }))
                        .bg(rgb(if active {
                            t.accent_soft_bg
                        } else {
                            t.bg_canvas
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(rgb(if active {
                                t.accent_soft_bg
                            } else {
                                t.bg_hover
                            }))
                        })
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            this.settings.font_family = fam_owned.clone();
                            this.settings_inputs.font_family.update(cx, |s, cx| {
                                s.set_value(fam_owned.clone(), &mut *window, cx)
                            });
                            this.apply_typography_change(cx);
                        }))
                        .child(glyph)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(rgb(if active {
                                            t.accent_bar
                                        } else {
                                            t.text_primary
                                        }))
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(style_tag),
                                ),
                        );
                    if fi < 4 {
                        font_row_top = font_row_top.child(card);
                    } else {
                        font_row_bottom = font_row_bottom.child(card);
                    }
                }

                // 2) 字号分段控件 + 一体化步进胶囊
                let size_presets: [(&str, f32); 5] = [
                    ("13", 13.0),
                    ("14.5", 14.5),
                    ("16", 16.0),
                    ("18", 18.0),
                    ("20", 20.0),
                ];
                let mut fs_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (si, (lbl, val)) in size_presets.iter().enumerate() {
                    let active = (tm.font_size - *val).abs() < 0.05;
                    let v = *val;
                    fs_track = fs_track.child(
                        div()
                            .id(("fs-seg", si))
                            .px(px(8.5))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_size = v;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }
                let fs_stepper = div()
                    .h(px(27.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("fs-dec")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_size = (this.settings.font_size - 0.5).max(11.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Minus).xsmall().text_color(rgb(t.text_secondary))),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .min_w(px(54.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child(format!("{:.1} px", tm.font_size)),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .id("fs-inc")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_size = (this.settings.font_size + 0.5).min(26.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Plus).xsmall().text_color(rgb(t.text_secondary))),
                    );

                // 3) 字重分段控件
                let weights: [(&str, u16); 5] = [
                    ("300 细体", 300),
                    ("400 常规", 400),
                    ("500 中等", 500),
                    ("600 半粗", 600),
                    ("700 粗体", 700),
                ];
                let mut fw_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (wi, (lbl, w)) in weights.iter().enumerate() {
                    let active = tm.font_weight == *w;
                    let wv = *w;
                    fw_track = fw_track.child(
                        div()
                            .id(("fw-seg", wi))
                            .px(px(9.5))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(gpui_font_weight(wv))
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_weight = wv;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }

                // 4) 行高倍率分段控件 + 步进胶囊
                let lh_presets: [(&str, f32); 4] = [
                    ("1.35×", 1.35),
                    ("1.55×", 1.55),
                    ("1.75×", 1.75),
                    ("2.00×", 2.00),
                ];
                let mut lh_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (li, (lbl, val)) in lh_presets.iter().enumerate() {
                    let active = (tm.line_height_scale - *val).abs() < 0.02;
                    let v = *val;
                    lh_track = lh_track.child(
                        div()
                            .id(("lh-seg", li))
                            .px(px(9.0))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.line_height_scale = v;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }
                let lh_stepper = div()
                    .h(px(27.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("lh-dec")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.line_height_scale =
                                    (this.settings.line_height_scale - 0.05).max(1.15);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Minus).xsmall().text_color(rgb(t.text_secondary))),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .min_w(px(54.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child(format!("{:.2}×", tm.line_height_scale)),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .id("lh-inc")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.line_height_scale =
                                    (this.settings.line_height_scale + 0.05).min(2.40);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Plus).xsmall().text_color(rgb(t.text_secondary))),
                    );

                // 5) 段间距分段控件 + 步进胶囊
                let gap_presets: [(&str, f32); 5] = [
                    ("2", 2.0),
                    ("6", 6.0),
                    ("12", 12.0),
                    ("18", 18.0),
                    ("24", 24.0),
                ];
                let mut pg_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (gi, (lbl, val)) in gap_presets.iter().enumerate() {
                    let active = (tm.paragraph_gap - *val).abs() < 0.5;
                    let v = *val;
                    pg_track = pg_track.child(
                        div()
                            .id(("pg-seg", gi))
                            .px(px(8.5))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.paragraph_gap = v;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }
                let pg_stepper = div()
                    .h(px(27.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("pg-dec")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.paragraph_gap =
                                    (this.settings.paragraph_gap - 2.0).max(0.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Minus).xsmall().text_color(rgb(t.text_secondary))),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .min_w(px(54.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child(format!("{:.0} px", tm.paragraph_gap)),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .id("pg-inc")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.paragraph_gap =
                                    (this.settings.paragraph_gap + 2.0).min(32.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Plus).xsmall().text_color(rgb(t.text_secondary))),
                    );

                // 6) 带微窗顶栏的实时排版样张卡片
                let active_font_label = if self.settings.font_family.trim().is_empty() {
                    "System UI".to_owned()
                } else {
                    self.settings.font_family.trim().to_owned()
                };
                let (h3_sz, h3_lh) = tm.heading_metrics(3);
                let mut specimen_body = div()
                    .w_full()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(tm.paragraph_gap.clamp(2.0, 28.0)))
                    .child(
                        div()
                            .text_size(px(h3_sz))
                            .line_height(px(h3_lh))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(t.text_primary))
                            .child("排版韵律与高分屏阅读体验"),
                    )
                    .child(
                        div()
                            .text_size(px(tm.body_size()))
                            .line_height(px(tm.body_line_h()))
                            .font_weight(gpui_font_weight(tm.font_weight))
                            .text_color(rgb(t.text_primary))
                            .child(StyledText::new(
                                "Velo-MD 采用视口级虚拟列表与即时度量引擎，调整字体、字号、字重、行高与段距时，50MB 长文档亦可在毫秒内完成精准重排。",
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(tm.body_size()))
                            .line_height(px(tm.body_line_h()))
                            .font_weight(gpui_font_weight(tm.font_weight))
                            .text_color(rgb(t.text_secondary))
                            .child(StyledText::new(
                                "The quick brown fox jumps over the lazy dog · E = mc² · 2026-12-11",
                            )),
                    );
                if !self.settings.font_family.trim().is_empty() {
                    specimen_body = specimen_body.font_family(SharedString::from(
                        self.settings.font_family.trim().to_owned(),
                    ));
                }

                let metric_row = |title: &'static str, hint: &'static str, right: AnyElement| {
                    div()
                        .w_full()
                        .px(px(14.0))
                        .py(px(11.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.5))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(rgb(t.text_muted))
                                        .child(hint),
                                ),
                        )
                        .child(right)
                };

                let is_zh = self.lang() == crate::settings::UiLang::ZhCn;
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    // 区块零：界面语言切换（实时双语热切，无需重启）
                    .child(
                        div()
                            .w_full()
                            .p(px(14.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(self.tr(
                                                "界面语言 / Interface Language",
                                                "Interface Language / 界面语言",
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(self.tr(
                                                "切换后立即热更新菜单、工具栏、面板与设置，无需重启",
                                                "Switches menus, toolbar, command palette & settings live without restart",
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .p(px(2.5))
                                    .rounded(px(7.0))
                                    .bg(rgb(t.bg_frame))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .id("settings-lang-zh")
                                            .px(px(12.0))
                                            .py(px(4.5))
                                            .rounded(px(5.0))
                                            .bg(rgb(if is_zh { t.accent } else { t.bg_frame }))
                                            .text_size(px(11.0))
                                            .font_weight(if is_zh {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(if is_zh {
                                                0xFFFF_FFFF
                                            } else {
                                                t.text_secondary
                                            }))
                                            .cursor_pointer()
                                            .hover(move |s| {
                                                s.bg(rgb(if is_zh { t.accent } else { t.bg_hover }))
                                            })
                                            .on_click(cx.listener(
                                                |this, _ev: &ClickEvent, _window, cx| {
                                                    this.set_language(
                                                        crate::settings::UiLang::ZhCn,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child("简体中文"),
                                    )
                                    .child(
                                        div()
                                            .id("settings-lang-en")
                                            .px(px(12.0))
                                            .py(px(4.5))
                                            .rounded(px(5.0))
                                            .bg(rgb(if !is_zh { t.accent } else { t.bg_frame }))
                                            .text_size(px(11.0))
                                            .font_weight(if !is_zh {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(if !is_zh {
                                                0xFFFF_FFFF
                                            } else {
                                                t.text_secondary
                                            }))
                                            .cursor_pointer()
                                            .hover(move |s| {
                                                s.bg(rgb(if !is_zh { t.accent } else { t.bg_hover }))
                                            })
                                            .on_click(cx.listener(
                                                |this, _ev: &ClickEvent, _window, cx| {
                                                    this.set_language(
                                                        crate::settings::UiLang::EnUs,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child("English"),
                                    ),
                            ),
                    )
                    // 区块一：界面主题卡片
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_secondary))
                                            .child(self.tr("界面主题", "Color Theme")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(self.tr(
                                                "快捷键 Ctrl+Shift+L 快速切换",
                                                "Toggle quickly with Ctrl+Shift+L",
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .gap(px(12.0))
                                    .child(self.settings_theme_card(
                                        true,
                                        self.tr("暗黑极客 · Dark Geek", "Dark Geek"),
                                        self.tr(
                                            "深邃蓝灰护眼画布与 Indigo 焦点光晕",
                                            "Deep slate canvas with indigo focus glow",
                                        ),
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_theme_card(
                                        false,
                                        self.tr("暖白纸感 · Warm Paper", "Warm Paper"),
                                        self.tr(
                                            "温润象牙白纸面质感，适合日间长文创作",
                                            "Warm ivory paper palette for daytime writing",
                                        ),
                                        t,
                                        cx,
                                    )),
                            ),
                    )
                    // 区块二：正文字体卡片
                    .child(
                        div()
                            .w_full()
                            .p(px(14.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child("正文字体族 (Font Family)"),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(t.accent_soft_bg))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(t.accent_bar))
                                            .child(active_font_label.clone()),
                                    ),
                            )
                            .child(font_row_top)
                            .child(font_row_bottom)
                            .child(self.settings_input_field(
                                "自定义本机已安装字体",
                                "留空跟随系统默认",
                                IconName::ALargeSmall,
                                &self.settings_inputs.font_family,
                                false,
                                t,
                            )),
                    )
                    // 区块三：排版度量分组表卡片
                    .child(
                        div()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(metric_row(
                                "正文字号",
                                "11.0 ~ 26.0 px · 标题等比缩放",
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(fs_track)
                                    .child(fs_stepper)
                                    .into_any_element(),
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(metric_row(
                                "字重浓淡",
                                "300 Light ~ 700 Bold",
                                fw_track.into_any_element(),
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(metric_row(
                                "行高倍率",
                                "1.15× ~ 2.40× · 行间呼吸感",
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(lh_track)
                                    .child(lh_stepper)
                                    .into_any_element(),
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(metric_row(
                                "段落间距",
                                "0 ~ 32 px · 块间垂直留白",
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(pg_track)
                                    .child(pg_stepper)
                                    .into_any_element(),
                            )),
                    )
                    // 区块四：实时排版样张视窗
                    .child(
                        div()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(
                                div()
                                    .h(px(30.0))
                                    .px(px(12.0))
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
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .gap(px(4.5))
                                                    .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(t.border_subtle)))
                                                    .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(t.border_subtle)))
                                                    .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(t.border_subtle))),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_muted))
                                                    .child("LIVE TYPOGRAPHY SPECIMEN · 实时排版样张"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px(px(7.0))
                                            .py(px(1.5))
                                            .rounded(px(4.0))
                                            .bg(rgb(t.bg_elevated))
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_secondary))
                                            .child(format!(
                                                "{} · {:.1}px · W{} · {:.2}× · {:.0}px",
                                                active_font_label,
                                                tm.font_size,
                                                tm.font_weight,
                                                tm.line_height_scale,
                                                tm.paragraph_gap
                                            )),
                                    ),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(specimen_body),
                    )
                    .into_any_element()
            }

            // Tab 1：存储与缓存
            1 => {
                let effective = settings::effective_temp_dir().to_string_lossy().into_owned();
                let cfg_path = settings::config_file_path().to_string_lossy().into_owned();
                let has_custom = !self.settings.custom_temp_dir.trim().is_empty();
                let (cache_files, cache_bytes) = self.settings_cache_stats;
                let autosave_on = self.settings.auto_save_enabled;
                let autosave_ms = self.settings.auto_save_delay_ms;

                let mut delay_row = div().flex().flex_row().items_center().gap(px(6.0));
                for &ms in &[800u32, 1500, 3000, 5000] {
                    let active_delay = autosave_ms == ms;
                    delay_row = delay_row.child(
                        div()
                            .id(("autosave-delay", ms as usize))
                            .h(px(26.0))
                            .px(px(10.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(if active_delay {
                                t.accent
                            } else {
                                t.border_hairline
                            }))
                            .bg(rgb(if active_delay {
                                t.accent_soft_bg
                            } else {
                                t.bg_code_card
                            }))
                            .flex()
                            .items_center()
                            .text_size(px(11.0))
                            .font_weight(if active_delay {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active_delay {
                                t.accent_bar
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.auto_save_delay_ms = ms;
                                this.save_settings_with_toast(false, cx);
                                cx.notify();
                            }))
                            .child(format!("{:.1}s", ms as f32 / 1000.0)),
                    );
                }

                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    // 卡片 0：防抖自动保存与外部变更保护
                    .child(
                        div()
                            .w_full()
                            .p(px(16.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child("防抖自动保存与外部修改保护"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .child("已保存文档（≤ 8 MiB）停止编辑后自动原子落盘；检测到外部修改时立即暂停防覆盖"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("settings-autosave-toggle")
                                            .h(px(28.0))
                                            .px(px(12.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(if autosave_on {
                                                t.emerald_soft_bg
                                            } else {
                                                t.bg_code_card
                                            }))
                                            .border_1()
                                            .border_color(rgb(if autosave_on {
                                                t.emerald
                                            } else {
                                                t.border_subtle
                                            }))
                                            .flex()
                                            .items_center()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(if autosave_on {
                                                t.emerald
                                            } else {
                                                t.text_secondary
                                            }))
                                            .cursor_pointer()
                                            .on_click(cx.listener(
                                                |this, _ev: &ClickEvent, _window, cx| {
                                                    this.settings.auto_save_enabled =
                                                        !this.settings.auto_save_enabled;
                                                    this.save_settings_with_toast(false, cx);
                                                    cx.notify();
                                                },
                                            ))
                                            .child(if autosave_on { "已开启" } else { "已关闭" }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_secondary))
                                            .child("防抖等待时间"),
                                    )
                                    .child(delay_row),
                            ),
                    )
                    // 卡片 1：自定义临时目录
                    .child(
                        div()
                            .w_full()
                            .p(px(16.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            .child(
                                div()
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
                                            .gap(px(10.0))
                                            .child(
                                                div()
                                                    .w(px(32.0))
                                                    .h(px(32.0))
                                                    .rounded(px(8.0))
                                                    .bg(rgb(t.accent_soft_bg))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(
                                                        Icon::new(IconName::FolderOpen)
                                                            .small()
                                                            .text_color(rgb(t.accent_bar)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(1.5))
                                                    .child(
                                                        div()
                                                            .text_size(px(12.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(rgb(t.text_primary))
                                                            .child("自定义临时与缓存目录"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(rgb(t.text_muted))
                                                            .child("网络图片缓存、未保存文档剪贴板图片、打印临时页与压测缓存"),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(2.5))
                                            .rounded(px(5.0))
                                            .bg(rgb(if has_custom {
                                                t.emerald_soft_bg
                                            } else {
                                                t.bg_canvas
                                            }))
                                            .border_1()
                                            .border_color(rgb(if has_custom {
                                                t.emerald
                                            } else {
                                                t.border_hairline
                                            }))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(if has_custom {
                                                t.emerald
                                            } else {
                                                t.text_muted
                                            }))
                                            .child(if has_custom { "自定义目录" } else { "跟随系统默认" }),
                                    ),
                            )
                            .child(self.settings_input_field(
                                "目录路径",
                                "留空自动回退系统临时目录",
                                IconName::Folder,
                                &self.settings_inputs.temp_dir,
                                false,
                                t,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("temp-dir-browse")
                                            .h(px(30.0))
                                            .px(px(12.0))
                                            .rounded(px(7.0))
                                            .bg(rgb(t.accent))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xFFFF_FFFF))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                this.pick_custom_temp_dir(window, cx);
                                            }))
                                            .child(
                                                Icon::new(IconName::FolderOpen)
                                                    .xsmall()
                                                    .text_color(rgb(0xFFFF_FFFF)),
                                            )
                                            .child("浏览选择文件夹..."),
                                    )
                                    .child(
                                        div()
                                            .id("temp-dir-reset")
                                            .h(px(30.0))
                                            .px(px(12.0))
                                            .rounded(px(7.0))
                                            .border_1()
                                            .border_color(rgb(t.border_subtle))
                                            .bg(rgb(t.bg_canvas))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_secondary))
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                this.settings.custom_temp_dir.clear();
                                                this.settings_inputs.temp_dir.update(cx, |s, cx| {
                                                    s.set_value(String::new(), &mut *window, cx)
                                                });
                                                this.save_settings_with_toast(true, cx);
                                                this.refresh_settings_cache_stats();
                                            }))
                                            .child(
                                                Icon::new(IconName::RotateCw)
                                                    .xsmall()
                                                    .text_color(rgb(t.text_muted)),
                                            )
                                            .child("恢复系统默认"),
                                    ),
                            ),
                    )
                    // 卡片 2：远程图片磁盘缓存池
                    .child(
                        div()
                            .w_full()
                            .p(px(16.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .w(px(32.0))
                                            .h(px(32.0))
                                            .rounded(px(8.0))
                                            .bg(rgb(t.emerald_soft_bg))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                Icon::new(IconName::HardDrive)
                                                    .small()
                                                    .text_color(rgb(t.emerald)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child("远程网络图片磁盘缓存池"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_secondary))
                                                    .child(format!(
                                                        "已缓存 {} 个文件 · 共占用 {}",
                                                        cache_files,
                                                        image_engine::format_bytes(cache_bytes)
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("clear-remote-img-cache")
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .rounded(px(7.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_canvas))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.danger))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.danger_bg)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        let removed = image_engine::clear_remote_disk_cache();
                                        this.image_metas.clear();
                                        this.image_errors.clear();
                                        this.images.clear();
                                        this.refresh_settings_cache_stats();
                                        this.show_toast(
                                            format!("✓ 已清理 {removed} 个远程图片磁盘缓存文件"),
                                            false,
                                        );
                                        cx.notify();
                                    }))
                                    .child(Icon::new(IconName::Delete).xsmall().text_color(rgb(t.danger)))
                                    .child("清理磁盘缓存"),
                            ),
                    )
                    // 卡片 3：生效路径检视器
                    .child(
                        div()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(
                                div()
                                    .px(px(14.0))
                                    .py(px(9.0))
                                    .bg(rgb(t.bg_frame))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_muted))
                                    .child("当前生效系统路径检视"),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(self.settings_path_row(
                                0,
                                "临时与缓存根目录",
                                effective,
                                t,
                                cx,
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(self.settings_path_row(
                                1,
                                "持久化配置文件 (settings.json)",
                                cfg_path,
                                t,
                                cx,
                            )),
                    )
                    .into_any_element()
            }

            // Tab 2：云端图床
            _ => {
                let viewed_provider = match self.settings_bed_tab {
                    0 => ImageBedProvider::Github,
                    1 => ImageBedProvider::TencentCos,
                    2 => ImageBedProvider::AliyunOss,
                    _ => ImageBedProvider::CustomWeb,
                };
                let viewed_is_active = self.settings.image_bed_provider == viewed_provider;

                let sub_tabs = [
                    (0u8, "GitHub 图床"),
                    (1u8, "腾讯云 COS"),
                    (2u8, "阿里云 OSS"),
                    (3u8, "自定义 Web"),
                ];
                let mut sub_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_canvas))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .gap(px(2.0));
                for (sid, slbl) in sub_tabs {
                    let active = self.settings_bed_tab == sid;
                    sub_track = sub_track.child(
                        div()
                            .id(("bed-subtab", sid as usize))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_canvas }))
                            .text_size(px(11.0))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings_bed_tab = sid;
                                this.settings_test_status = None;
                                this.settings_test_url = None;
                                cx.notify();
                            }))
                            .child(slbl),
                    );
                }

                let form_fields: AnyElement = match self.settings_bed_tab {
                    0 => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "仓库所有者 (Owner)",
                                    "例如 yijinglab",
                                    IconName::Github,
                                    &self.settings_inputs.gh_owner,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "仓库名称 (Repo)",
                                    "例如 picx-images",
                                    IconName::Folder,
                                    &self.settings_inputs.gh_repo,
                                    false,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "目标分支 (Branch)",
                                    "默认 main",
                                    IconName::Settings2,
                                    &self.settings_inputs.gh_branch,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储路径前缀",
                                    "例如 images",
                                    IconName::FolderOpen,
                                    &self.settings_inputs.gh_prefix,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "Personal Access Token",
                            "需要 repo 写权限 · 已加密隐藏",
                            IconName::Settings2,
                            &self.settings_inputs.gh_token,
                            true,
                            t,
                        ))
                        .child(self.settings_input_field(
                            "自定义加速域名（可选）",
                            "支持 {owner} {repo} {branch} {path} 模板",
                            IconName::Globe,
                            &self.settings_inputs.gh_domain,
                            false,
                            t,
                        ))
                        .into_any_element(),
                    1 => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "SecretId",
                                    "腾讯云 API 密钥 ID",
                                    IconName::Settings2,
                                    &self.settings_inputs.cos_secret_id,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "SecretKey",
                                    "已掩码保护",
                                    IconName::Settings2,
                                    &self.settings_inputs.cos_secret_key,
                                    true,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储桶 Bucket（含 APPID）",
                                    "例如 icfh-imgs-1313391192",
                                    IconName::HardDrive,
                                    &self.settings_inputs.cos_bucket,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "所属地域 Region",
                                    "例如 ap-nanjing",
                                    IconName::Globe,
                                    &self.settings_inputs.cos_region,
                                    false,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储路径前缀",
                                    "例如 images",
                                    IconName::Folder,
                                    &self.settings_inputs.cos_prefix,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "自定义加速域名（可选）",
                                    "留空使用默认 COS 外链",
                                    IconName::Network,
                                    &self.settings_inputs.cos_domain,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "网址后缀（可选）",
                            "例如 ?imageMogr2/format/webp 或 !watermark，仅拼接到外链末尾",
                            IconName::ExternalLink,
                            &self.settings_inputs.cos_url_suffix,
                            false,
                            t,
                        ))
                        .into_any_element(),
                    2 => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "AccessKeyId",
                                    "阿里云 RAM / OSS AK",
                                    IconName::Settings2,
                                    &self.settings_inputs.oss_ak_id,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "AccessKeySecret",
                                    "已掩码保护",
                                    IconName::Settings2,
                                    &self.settings_inputs.oss_ak_secret,
                                    true,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储桶 Bucket",
                                    "例如 my-blog-images",
                                    IconName::HardDrive,
                                    &self.settings_inputs.oss_bucket,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "地域节点 Endpoint",
                                    "oss-cn-hangzhou.aliyuncs.com",
                                    IconName::Globe,
                                    &self.settings_inputs.oss_endpoint,
                                    false,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储路径前缀",
                                    "例如 images",
                                    IconName::Folder,
                                    &self.settings_inputs.oss_prefix,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "自定义加速域名（可选）",
                                    "留空使用默认 OSS 外链",
                                    IconName::Network,
                                    &self.settings_inputs.oss_domain,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "网址后缀（可选）",
                            "例如 ?x-oss-process=image/format,webp 或 !watermark，仅拼接到外链末尾",
                            IconName::ExternalLink,
                            &self.settings_inputs.oss_url_suffix,
                            false,
                            t,
                        ))
                        .into_any_element(),
                    _ => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "API 地址",
                                    "必填 · POST 上传接口地址",
                                    IconName::Globe,
                                    &self.settings_inputs.web_api_url,
                                    false,
                                    t,
                                )))
                                .child(div().w(px(196.0)).flex_shrink_0().child(
                                    self.settings_input_field(
                                        "POST 参数名",
                                        "文件字段名，默认 file",
                                        IconName::FileText,
                                        &self.settings_inputs.web_post_param,
                                        false,
                                        t,
                                    ),
                                )),
                        )
                        .child(
                            div()
                                .pt(px(2.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_muted))
                                        .child("可选项 · 留空按标准 Multipart 上传并自动识别响应外链"),
                                )
                                .child(div().flex_1().h(px(1.0)).bg(rgb(t.border_hairline))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "JSON 路径（可选）",
                                    "如 data.links.url / image.url / 0.src",
                                    IconName::SquareTerminal,
                                    &self.settings_inputs.web_json_path,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "请求头（可选）",
                                    "JSON 对象或 Key: Value 分号分隔",
                                    IconName::Settings2,
                                    &self.settings_inputs.web_headers,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "自定义请求体（可选）",
                            "JSON 附加表单字段（如 {\"strategy_id\": 1}），或含 {base64} / {filename} 模板",
                            IconName::FileText,
                            &self.settings_inputs.web_body,
                            false,
                            t,
                        ))
                        .into_any_element(),
                };

                let mut test_actions = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("bed-test-upload")
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded(px(7.0))
                            .bg(rgb(t.accent_soft_bg))
                            .border_1()
                            .border_color(rgb(t.accent))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.test_current_image_bed(cx);
                            }))
                            .child(if self.settings_testing_bed {
                                "⏳ 正在测试上传…"
                            } else {
                                "⚡ 测试当前图床上传 (1×1 PNG)"
                            }),
                    );
                if let Some(ref test_url) = self.settings_test_url {
                    let copy_u = test_url.clone();
                    test_actions = test_actions.child(
                        div()
                            .id("bed-copy-test-url")
                            .h(px(30.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .bg(rgb(t.emerald_soft_bg))
                            .border_1()
                            .border_color(rgb(t.emerald))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.emerald))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_u.clone()));
                                this.show_toast("✓ 已复制测试上传链接", false);
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::Copy).xsmall().text_color(rgb(t.emerald)))
                            .child("复制外链"),
                    );
                }

                let mut config_card = div()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_elevated))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(10.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(sub_track)
                            .child(if viewed_is_active {
                                div()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.emerald_soft_bg))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.emerald))
                                    .child(
                                        Icon::new(IconName::CircleCheck)
                                            .xsmall()
                                            .text_color(rgb(t.emerald)),
                                    )
                                    .child("当前已启用")
                                    .into_any_element()
                            } else {
                                div()
                                    .id("bed-set-active-btn")
                                    .px(px(9.0))
                                    .py(px(3.5))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                        this.settings.image_bed_provider = viewed_provider;
                                        this.save_settings_with_toast(true, cx);
                                    }))
                                    .child("设为生效图床")
                                    .into_any_element()
                            }),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(div().w_full().p(px(14.0)).child(form_fields))
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(10.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(test_actions)
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_muted))
                                    .child("密钥仅保存在本机 settings.json"),
                            ),
                    );

                if let Some((ref msg, is_err)) = self.settings_test_status {
                    let status_icon = if is_err {
                        IconName::CircleAlert
                    } else {
                        IconName::CircleCheck
                    };
                    let status_fg = if is_err { t.danger } else { t.emerald };
                    config_card = config_card.child(
                        div()
                            .w_full()
                            .px(px(14.0))
                            .py(px(10.0))
                            .bg(rgb(if is_err {
                                t.danger_bg
                            } else {
                                t.emerald_soft_bg
                            }))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .pt(px(1.5))
                                    .child(Icon::new(status_icon).xsmall().text_color(rgb(status_fg))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.0))
                                    .line_height(px(16.5))
                                    .text_color(rgb(status_fg))
                                    .child(StyledText::new(msg.clone())),
                            ),
                    );
                }

                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    // 2×2 图床服务商选择网格
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_secondary))
                                    .child("生效上传目标"),
                            )
                            .child(self.settings_provider_card(
                                0,
                                ImageBedProvider::Local,
                                IconName::HardDrive,
                                "Local Assets · 离线默认",
                                "纯本地离线模式，图片直接存入文档同级 assets 目录，零网络请求",
                                t,
                                cx,
                            ))
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .gap(px(10.0))
                                    .child(self.settings_provider_card(
                                        1,
                                        ImageBedProvider::Github,
                                        IconName::Github,
                                        "GitHub REST v3",
                                        "免服务器托管，原生支持 Raw 与 jsDelivr 加速",
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_provider_card(
                                        2,
                                        ImageBedProvider::TencentCos,
                                        IconName::Globe,
                                        "COS XML V5 签名",
                                        "直传腾讯云 COS，支持自定义域名与网址后缀",
                                        t,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .gap(px(10.0))
                                    .child(self.settings_provider_card(
                                        3,
                                        ImageBedProvider::AliyunOss,
                                        IconName::Network,
                                        "OSS V1 HMAC 签名",
                                        "直传阿里云 OSS / COS，支持自定义域名与网址后缀",
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_provider_card(
                                        4,
                                        ImageBedProvider::CustomWeb,
                                        IconName::SquareTerminal,
                                        "HTTP Multipart / JSON",
                                        "兼容兰空 LskyPro / Chevereto / EasyImages 与任意 API",
                                        t,
                                        cx,
                                    )),
                            ),
                    )
                    .child(config_card)
                    .into_any_element()
            }
        };

        let is_cloud_bed = self.settings.image_bed_provider != ImageBedProvider::Local;

        let mut header_right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0));
        if self.settings_tab == 0 {
            header_right = header_right.child(
                div()
                    .id("reset-typography-btn")
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                        this.settings.reset_typography();
                        this.settings_inputs.font_family.update(cx, |s, cx| {
                            s.set_value(String::new(), &mut *window, cx)
                        });
                        this.apply_typography_change(cx);
                        this.show_toast("✓ 已恢复默认排版参数", false);
                    }))
                    .child(Icon::new(IconName::RotateCw).xsmall().text_color(rgb(t.text_muted)))
                    .child("恢复默认排版"),
            );
        }
        header_right = header_right.child(
            div()
                .id("settings-close-x")
                .w(px(28.0))
                .h(px(28.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                    this.close_settings(window, cx);
                }))
                .child(Icon::new(IconName::Close).small().text_color(rgb(t.text_muted))),
        );

        div()
            .id("settings-modal-backdrop")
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
                this.close_settings(window, cx);
            }))
            .child(
                div()
                    .id("settings-modal-card")
                    .w(px(860.0))
                    .max_w_full()
                    .h(px(576.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 左侧导航栏（216px）
                    .child(
                        div()
                            .w(px(216.0))
                            .flex_shrink_0()
                            .h_full()
                            .bg(rgb(t.bg_sidebar))
                            .p(px(14.0))
                            .flex()
                            .flex_col()
                            .justify_between()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    // 品牌头
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(6.0))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(
                                                img(self.app_icon.clone())
                                                    .w(px(30.0))
                                                    .h(px(30.0))
                                                    .rounded(px(8.0)),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(1.0))
                                                    .child(
                                                        div()
                                                            .text_size(px(13.5))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(rgb(t.text_primary))
                                                            .child(self.tr("偏好设置", "Preferences")),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(rgb(t.text_muted))
                                                            .child(concat!("Velo-MD Studio · v", env!("CARGO_PKG_VERSION"))),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .mt(px(4.0))
                                            .mb(px(6.0))
                                            .h(px(1.0))
                                            .w_full()
                                            .bg(rgb(t.border_hairline)),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.0))
                                            .mb(px(2.0))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_muted))
                                            .child(self.tr("配置分类", "Categories")),
                                    )
                                    .child(self.settings_nav_item(
                                        0,
                                        IconName::Palette,
                                        self.tr("外观与排版", "Appearance"),
                                        self.tr("语言 · 主题 · 字体", "Language · Theme · Font"),
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_nav_item(
                                        1,
                                        IconName::HardDrive,
                                        self.tr("存储与缓存", "Storage"),
                                        self.tr("自动保存 · 缓存目录", "Auto-save · Cache"),
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_nav_item(
                                        2,
                                        IconName::Globe,
                                        self.tr("云端图床", "Image Host"),
                                        "GitHub · COS · OSS · Web",
                                        t,
                                        cx,
                                    )),
                            )
                            // 左栏底部实时状态卡
                            .child(
                                div()
                                    .w_full()
                                    .p(px(10.0))
                                    .rounded(px(9.0))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .child(
                                                        div()
                                                            .w(px(6.0))
                                                            .h(px(6.0))
                                                            .rounded(px(3.0))
                                                            .bg(rgb(if is_cloud_bed {
                                                                t.emerald
                                                            } else {
                                                                t.text_muted
                                                            })),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(rgb(t.text_muted))
                                                            .child("图床"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(if is_cloud_bed {
                                                        t.emerald
                                                    } else {
                                                        t.text_secondary
                                                    }))
                                                    .child(self.settings.image_bed_provider.label()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .child("排版"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_secondary))
                                                    .child(format!(
                                                        "{:.1}px · {:.2}× · {:.0}px",
                                                        tm.font_size,
                                                        tm.line_height_scale,
                                                        tm.paragraph_gap
                                                    )),
                                            ),
                                    )
                                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(t.text_muted))
                                            .child("快捷键 Ctrl+, 随时呼出"),
                                    ),
                            ),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    // 右侧主配置区
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .flex_col()
                            // 右栏顶栏
                            .child(
                                div()
                                    .h(px(58.0))
                                    .flex_shrink_0()
                                    .px(px(22.0))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_size(px(14.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child(page_title),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(rgb(t.text_muted))
                                                    .child(page_desc),
                                            ),
                                    )
                                    .child(header_right),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            // 右栏可滚动主体（Stateful id 必须在 overflow_y_scroll 之前）
                            .child(
                                div()
                                    .id("settings-modal-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .overflow_y_scroll()
                                    .px(px(22.0))
                                    .py(px(18.0))
                                    .child(body_content),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            // 右栏底栏
                            .child(
                                div()
                                    .h(px(50.0))
                                    .flex_shrink_0()
                                    .px(px(22.0))
                                    .bg(rgb(t.bg_elevated))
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
                                                Icon::new(IconName::CircleCheck)
                                                    .xsmall()
                                                    .text_color(rgb(t.emerald)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .child(self.tr(
                                                        "所有修改实时生效并自动持久化至本机配置",
                                                        "All changes apply live and persist automatically",
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .id("settings-save-btn")
                                                    .h(px(30.0))
                                                    .px(px(13.0))
                                                    .rounded(px(7.0))
                                                    .border_1()
                                                    .border_color(rgb(t.border_subtle))
                                                    .bg(rgb(t.bg_canvas))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(t.text_primary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, _window, cx| {
                                                            this.save_settings_with_toast(true, cx);
                                                            this.rebuild_all_heights();
                                                        },
                                                    ))
                                                    .child(
                                                        Icon::new(IconName::Check)
                                                            .xsmall()
                                                            .text_color(rgb(t.text_secondary)),
                                                    )
                                                    .child(self.tr("保存配置", "Save")),
                                            )
                                            .child(
                                                div()
                                                    .id("settings-done-btn")
                                                    .h(px(30.0))
                                                    .px(px(16.0))
                                                    .rounded(px(7.0))
                                                    .bg(rgb(t.accent))
                                                    .flex()
                                                    .items_center()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xFFFF_FFFF))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            this.close_settings(window, cx);
                                                        },
                                                    ))
                                                    .child(self.tr("完成 (Esc)", "Done (Esc)")),
                                            ),
                                    ),
                            ),
                    ),
            )
    }

}
