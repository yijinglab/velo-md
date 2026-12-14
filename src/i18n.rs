//! 轻量零依赖双语国际化（`zh-CN` 简体中文 / `en-US` English）。
//!
//! 设计原则：
//! - 零外部运行时依赖、零文件 I/O 阻塞、编译期静态零分配（`&'static str`）；
//! - 切换语言后由 GPUI 响应式立即重绘全部菜单、欢迎页、标签栏、侧边栏、命令面板、设置工作台与弹窗；
//! - 支持持久化至 `settings.json`，并在顶栏/设置台/命令面板一键实时切换。

use crate::settings::UiLang;

/// 按当前界面语言返回对应的静态文案（零分配）。
#[inline]
pub const fn tr(lang: UiLang, zh: &'static str, en: &'static str) -> &'static str {
    match lang {
        UiLang::ZhCn => zh,
        UiLang::EnUs => en,
    }
}

/// 按当前界面语言返回拥有的动态字符串（用于含格式化参数的场景）。
#[inline]
pub fn tr_owned(lang: UiLang, zh: impl Into<String>, en: impl Into<String>) -> String {
    match lang {
        UiLang::ZhCn => zh.into(),
        UiLang::EnUs => en.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i18n_tr_selects_expected_locale_and_toggles() {
        assert_eq!(tr(UiLang::ZhCn, "文件(F)", "File"), "文件(F)");
        assert_eq!(tr(UiLang::EnUs, "文件(F)", "File"), "File");
        assert_eq!(
            tr_owned(UiLang::EnUs, "共 3 个标签", "3 tabs"),
            "3 tabs"
        );
        assert_eq!(UiLang::ZhCn.toggle(), UiLang::EnUs);
        assert_eq!(UiLang::EnUs.toggle(), UiLang::ZhCn);
        assert_eq!(UiLang::from_str("en-US"), UiLang::EnUs);
        assert_eq!(UiLang::from_str("en"), UiLang::EnUs);
        assert_eq!(UiLang::from_str("zh-CN"), UiLang::ZhCn);
        assert_eq!(UiLang::from_str("unknown"), UiLang::ZhCn);
    }
}
