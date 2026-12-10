//! 双主题设计 token —— 与 `docs/ui-reference.html` 的 CSS 变量一一对应。
//!
//! 参考稿里每个 `--bg-*` / `--text-*` / `--accent*` 都在这里有一个 `u32` 字段，
//! 值就是 0xRRGGBB，可直接喂给 `gpui::rgb()`。

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub bg_frame: u32,
    pub bg_sidebar: u32,
    pub bg_canvas: u32,
    pub bg_elevated: u32,
    pub bg_hover: u32,
    pub bg_active_block: u32,
    pub bg_code_inline: u32,
    pub bg_code_card: u32,
    pub bg_code_header: u32,
    pub bg_math_card: u32,
    pub bg_quote: u32,
    pub bg_table_header: u32,
    pub bg_table_alt: u32,
    pub border_hairline: u32,
    pub border_subtle: u32,
    pub text_primary: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub accent: u32,
    pub accent_bar: u32,
    pub accent_soft_bg: u32,
    pub emerald: u32,
    pub emerald_soft_bg: u32,
    pub danger: u32,
    pub danger_bg: u32,
    pub amber: u32,
    pub amber_soft_bg: u32,
    pub backdrop_rgba: u32,
}

impl Theme {
    /// 暗黑极客主题。
    pub fn dark() -> Self {
        Self {
            bg_frame: 0x0D0F12,
            bg_sidebar: 0x11141A,
            bg_canvas: 0x13161D,
            bg_elevated: 0x181C25,
            bg_hover: 0x171B24,
            bg_active_block: 0x181C26,
            bg_code_inline: 0x1E2330,
            bg_code_card: 0x0F1218,
            bg_code_header: 0x151922,
            bg_math_card: 0x161A23,
            bg_quote: 0x161B26,
            bg_table_header: 0x191E28,
            bg_table_alt: 0x151922,
            border_hairline: 0x1E232D,
            border_subtle: 0x2A3140,
            text_primary: 0xE6E9F0,
            text_secondary: 0x9AA2B2,
            text_muted: 0x5E6678,
            accent: 0x6366F1,
            accent_bar: 0x818CF8,
            accent_soft_bg: 0x1C2038,
            emerald: 0x10B981,
            emerald_soft_bg: 0x112925,
            danger: 0xF87171,
            danger_bg: 0x2D161B,
            amber: 0xE58E52,
            amber_soft_bg: 0x2B1E16,
            backdrop_rgba: 0x0507_0CC8,
        }
    }

    /// 暖白纸感主题。
    pub fn light() -> Self {
        Self {
            bg_frame: 0xEDECE8,
            bg_sidebar: 0xF3F2EE,
            bg_canvas: 0xFAF9F6,
            bg_elevated: 0xFFFFFF,
            bg_hover: 0xF1EFEA,
            bg_active_block: 0xFFFFFF,
            bg_code_inline: 0xEBE9E2,
            bg_code_card: 0xF4F3EE,
            bg_code_header: 0xEAE8E0,
            bg_math_card: 0xF4F3EE,
            bg_quote: 0xF2F0E8,
            bg_table_header: 0xEFECE4,
            bg_table_alt: 0xF7F6F1,
            border_hairline: 0xE3E1DA,
            border_subtle: 0xD5D2C8,
            text_primary: 0x1C1E21,
            text_secondary: 0x575B66,
            text_muted: 0x8A8F9E,
            accent: 0x4F46E5,
            accent_bar: 0x4F46E5,
            accent_soft_bg: 0xE8E7FA,
            emerald: 0x059669,
            emerald_soft_bg: 0xDCFCE7,
            danger: 0xDC2626,
            danger_bg: 0xFEE2E2,
            amber: 0xD97706,
            amber_soft_bg: 0xFEF3C7,
            backdrop_rgba: 0x1C1E_218C,
        }
    }
}
