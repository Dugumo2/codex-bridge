//! 给用户看的文字：推送、运行日志与报错。只有中文、英文两种，译文写在原文旁边：
//! `tr("中文", "English")`，带变量时用 `trf!("中文 {x}", "English {x}")`。
//! 语言由命令行拉起 broker 时传入，进程内不变；内部日志（tracing）、断言与测试不经过这里。

use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Language {
    Zh,
    En,
}

impl Language {
    pub fn name(self) -> &'static str {
        match self {
            Language::Zh => "zh",
            Language::En => "en",
        }
    }
}

static LANGUAGE: OnceLock<Language> = OnceLock::new();

/// 只在进程入口调用一次；没调用过时为中文。
pub fn set(language: Language) {
    let _ = LANGUAGE.set(language);
}

pub fn language() -> Language {
    LANGUAGE.get().copied().unwrap_or(Language::Zh)
}

pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    match language() {
        Language::Zh => zh,
        Language::En => en,
    }
}

/// `format!` 的双语版：两份模板用同一组参数。
macro_rules! trf {
    ($zh:literal, $en:literal $(, $($arg:tt)*)?) => {
        match $crate::i18n::language() {
            $crate::i18n::Language::Zh => format!($zh $(, $($arg)*)?),
            $crate::i18n::Language::En => format!($en $(, $($arg)*)?),
        }
    };
}
pub(crate) use trf;
