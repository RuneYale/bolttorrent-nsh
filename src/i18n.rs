//! Three-language localization: English (`En`), Russian (`Ru`), and Simplified Chinese (`ZhCn`).
//!
//! `L(en, ru)` keeps the exact `fn(&'static str, &'static str) -> &'static str` signature expected
//! by `bolttorrent_services::set_notification_localizer` and `api/demo.rs`. When `Lang::ZhCn` is
//! active, `L` and `tr` resolve the Simplified Chinese string through [`crate::zh_cn::translate`].

use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

/// Supported UI languages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Lang {
    #[default]
    #[serde(rename = "en")]
    En,
    #[serde(rename = "ru")]
    Ru,
    #[serde(rename = "zh-CN", alias = "zh", alias = "zh-cn", alias = "zh_CN")]
    ZhCn,
}

impl Lang {
    pub const ALL: [Lang; 3] = [Lang::En, Lang::Ru, Lang::ZhCn];

    pub fn parse(s: &str) -> Option<Lang> {
        match s.trim().to_ascii_lowercase().as_str() {
            "en" | "en-us" | "en-gb" | "english" => Some(Lang::En),
            "ru" | "ru-ru" | "russian" => Some(Lang::Ru),
            "zh" | "zh-cn" | "zh_cn" | "zh-hans" | "zh-sg" | "cn" | "chinese" => Some(Lang::ZhCn),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ru => "ru",
            Lang::ZhCn => "zh-CN",
        }
    }

    /// Native display name shown in the language picker.
    pub fn display_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Ru => "Русский",
            Lang::ZhCn => "简体中文",
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Lang::En => 0,
            Lang::Ru => 1,
            Lang::ZhCn => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Lang::Ru,
            2 => Lang::ZhCn,
            _ => Lang::En,
        }
    }
}

#[cfg(not(test))]
static CURRENT: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    static CURRENT: AtomicU8 = const { AtomicU8::new(0) };
}

#[cfg(not(test))]
fn current<R>(f: impl FnOnce(&AtomicU8) -> R) -> R {
    f(&CURRENT)
}

#[cfg(test)]
fn current<R>(f: impl FnOnce(&AtomicU8) -> R) -> R {
    CURRENT.with(f)
}

/// Active global language (kept in sync with `AppState::lang`).
pub fn lang() -> Lang {
    Lang::from_u8(current(|c| c.load(Ordering::Relaxed)))
}

/// Updates the active global language.
pub fn set_lang(l: Lang) {
    current(|c| c.store(l.to_u8(), Ordering::Relaxed));
}

/// Translates an `(en, ru)` pair for an explicit `Lang` (reactive-friendly for NSH views).
pub fn tr(l: Lang, en: &'static str, ru: &'static str) -> &'static str {
    match l {
        Lang::En => en,
        Lang::Ru => ru,
        Lang::ZhCn => crate::zh_cn::translate(en, ru),
    }
}

/// Translates an `(en, ru)` pair using the current global language.
///
/// Exact signature `fn(&'static str, &'static str) -> &'static str` so it plugs directly into
/// `bolttorrent_services::set_notification_localizer(i18n::L)`.
#[allow(non_snake_case)]
pub fn L(en: &'static str, ru: &'static str) -> &'static str {
    tr(lang(), en, ru)
}

/// Russian plural form index: 0 = one, 1 = few, 2 = many.
fn ru_form(n: u64) -> usize {
    let (d10, d100) = (n % 10, n % 100);
    if d10 == 1 && d100 != 11 {
        0
    } else if (2..=4).contains(&d10) && !(12..=14).contains(&d100) {
        1
    } else {
        2
    }
}

/// Pluralized unit word for an explicit language. Chinese has no plural inflection.
pub fn plural_in<'a>(l: Lang, n: u64, en: [&'a str; 2], ru: [&'a str; 3], zh: &'a str) -> &'a str {
    match l {
        Lang::En if n == 1 => en[0],
        Lang::En => en[1],
        Lang::Ru => ru[ru_form(n)],
        Lang::ZhCn => zh,
    }
}

/// Pluralized unit word for the current language.
pub fn plural<'a>(n: u64, en: [&'a str; 2], ru: [&'a str; 3], zh: &'a str) -> &'a str {
    plural_in(lang(), n, en, ru, zh)
}

/// Formats a count with its pluralized noun for an explicit language:
/// `"3 peers"` / `"3 пира"` / `"3 个节点"`.
pub fn count_in(l: Lang, n: u64, en: [&str; 2], ru: [&str; 3], zh: &str) -> String {
    format!("{n} {}", plural_in(l, n, en, ru, zh))
}

/// Formats a count with its pluralized noun for the current language.
pub fn count(n: u64, en: [&str; 2], ru: [&str; 3], zh: &str) -> String {
    count_in(lang(), n, en, ru, zh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_three_languages() {
        assert_eq!(Lang::parse("en"), Some(Lang::En));
        assert_eq!(Lang::parse("ru"), Some(Lang::Ru));
        assert_eq!(Lang::parse("zh-CN"), Some(Lang::ZhCn));
        assert_eq!(Lang::parse("zh-cn"), Some(Lang::ZhCn));
        assert_eq!(Lang::parse("zh"), Some(Lang::ZhCn));
        assert_eq!(Lang::parse("zh-Hans"), Some(Lang::ZhCn));
        assert_eq!(Lang::parse("fr"), None);
    }

    #[test]
    fn translates_and_pluralizes() {
        assert_eq!(tr(Lang::En, "Air", "Эфир"), "Air");
        assert_eq!(tr(Lang::Ru, "Air", "Эфир"), "Эфир");
        assert_eq!(tr(Lang::ZhCn, "Air", "Эфир"), "专网做种");

        assert_eq!(
            count_in(Lang::En, 1, ["peer", "peers"], ["пир", "пира", "пиров"], "个节点"),
            "1 peer"
        );
        assert_eq!(
            count_in(Lang::Ru, 3, ["peer", "peers"], ["пир", "пира", "пиров"], "个节点"),
            "3 пира"
        );
        assert_eq!(
            count_in(Lang::ZhCn, 3, ["peer", "peers"], ["пир", "пира", "пиров"], "个节点"),
            "3 个节点"
        );
    }
}
