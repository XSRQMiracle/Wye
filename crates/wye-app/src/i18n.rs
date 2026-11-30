//! Localized strings for the Rust side (tray menu, tooltip). Uses the same JSON files as the
//! frontend so both always agree.

use std::collections::HashMap;

const ZH_HANS: &str = include_str!("../../../ui/src/i18n/zh-Hans.json");
const EN: &str = include_str!("../../../ui/src/i18n/en.json");

/// Supported UI languages.
pub const LANGUAGES: [&str; 2] = ["zh-Hans", "en"];

/// Maps the system locale (BCP 47, e.g. "zh-Hans-CN", "zh_CN", "en-US") to a UI language:
/// any Chinese locale gets Simplified Chinese, everything else English.
pub fn from_locale(locale: Option<&str>) -> &'static str {
    match locale {
        Some(l) if l.to_ascii_lowercase().starts_with("zh") => "zh-Hans",
        _ => "en",
    }
}

/// The UI language derived from the system preferences.
pub fn system_language() -> &'static str {
    from_locale(sys_locale::get_locale().as_deref())
}

/// Resolves the `language` setting ("zh-Hans" | "en" | "system") to a UI language.
pub fn resolve(setting: &str) -> &'static str {
    LANGUAGES
        .into_iter()
        .find(|l| *l == setting)
        .unwrap_or_else(system_language)
}

pub struct Strings {
    map: HashMap<String, String>,
}

impl Strings {
    pub fn load(language: &str) -> Strings {
        let src = if language == "zh-Hans" { ZH_HANS } else { EN };
        let map = serde_json::from_str(src).unwrap_or_default();
        Strings { map }
    }

    /// The string for `key`, or the key itself when it is missing.
    pub fn get<'a>(&'a self, key: &'a str) -> &'a str {
        self.map.get(key).map(String::as_str).unwrap_or(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn keys(src: &str) -> BTreeSet<String> {
        let m: HashMap<String, String> = serde_json::from_str(src).expect("valid i18n JSON");
        m.into_keys().collect()
    }

    #[test]
    fn both_languages_have_the_same_keys() {
        let zh = keys(ZH_HANS);
        let en = keys(EN);
        let only_zh: Vec<_> = zh.difference(&en).collect();
        let only_en: Vec<_> = en.difference(&zh).collect();
        assert!(
            only_zh.is_empty() && only_en.is_empty(),
            "zh only: {only_zh:?}, en only: {only_en:?}"
        );
    }

    #[test]
    fn tray_keys_exist() {
        for lang in LANGUAGES {
            let s = Strings::load(lang);
            for k in [
                "tray.open",
                "tray.pause",
                "tray.resume",
                "tray.launch_at_login",
                "tray.quit",
                "tray.tooltip",
            ] {
                assert_ne!(s.get(k), k, "{lang}: {k}");
            }
        }
    }

    #[test]
    fn locale_mapping() {
        assert_eq!(from_locale(Some("zh-Hans-CN")), "zh-Hans");
        assert_eq!(from_locale(Some("zh_TW")), "zh-Hans");
        assert_eq!(from_locale(Some("en-US")), "en");
        assert_eq!(from_locale(Some("de-DE")), "en");
        assert_eq!(from_locale(None), "en");
        assert_eq!(resolve("en"), "en");
        assert_eq!(resolve("zh-Hans"), "zh-Hans");
    }
}
