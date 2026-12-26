//! Platform-agnostic bilingual (English / Simplified Chinese) UI helpers.
use std::sync::OnceLock;

static ZH_STATE: OnceLock<bool> = OnceLock::new();

/// Parse an explicit `XBRIDGE_LANG` override (`"zh"` or `"en"`).
pub fn parse_lang_env(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("zh") => Some(true),
        Some(v) if v.eq_ignore_ascii_case("en") => Some(false),
        _ => None,
    }
}

/// Resolve whether Chinese text should be displayed given an optional env
/// override, the OS language preference, and whether a CJK-capable font exists.
pub fn resolve_zh(env_override: Option<&str>, system_prefers_zh: bool, has_cjk_font: bool) -> bool {
    parse_lang_env(env_override).unwrap_or(system_prefers_zh) && has_cjk_font
}

/// Initialize process-wide language detection using platform probes.
/// Returns the resolved value (subsequent calls return the cached result).
pub fn init(system_prefers_zh: bool, has_cjk_font: bool) -> bool {
    *ZH_STATE.get_or_init(|| {
        let env = std::env::var("XBRIDGE_LANG").ok();
        resolve_zh(env.as_deref(), system_prefers_zh, has_cjk_font)
    })
}

/// Return whether the UI should render Simplified Chinese text.
pub fn is_zh() -> bool {
    ZH_STATE.get().copied().unwrap_or_else(|| {
        let env = std::env::var("XBRIDGE_LANG").ok();
        parse_lang_env(env.as_deref()).unwrap_or(false)
    })
}

/// Select `en` or `zh` based on an explicit boolean flag.
pub fn pick<'a>(zh: bool, en: &'a str, zh_text: &'a str) -> &'a str {
    if zh { zh_text } else { en }
}

/// Select `en` or `zh` using the active language setting.
pub fn tr<'a>(en: &'a str, zh_text: &'a str) -> &'a str {
    pick(is_zh(), en, zh_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_handles_zh_en_and_unknown() {
        assert_eq!(parse_lang_env(Some("zh")), Some(true));
        assert_eq!(parse_lang_env(Some("ZH")), Some(true));
        assert_eq!(parse_lang_env(Some(" en ")), Some(false));
        assert_eq!(parse_lang_env(Some("fr")), None);
        assert_eq!(parse_lang_env(Some("")), None);
        assert_eq!(parse_lang_env(None), None);
    }

    #[test]
    fn resolve_zh_requires_cjk_font_even_with_override() {
        assert!(resolve_zh(Some("zh"), false, true));
        assert!(!resolve_zh(Some("zh"), true, false));
        assert!(!resolve_zh(Some("en"), true, true));
        assert!(resolve_zh(None, true, true));
        assert!(!resolve_zh(None, false, true));
        assert!(resolve_zh(Some("unknown"), true, true));
        assert!(!resolve_zh(Some("unknown"), false, true));
    }

    #[test]
    fn pick_selects_matching_language() {
        assert_eq!(pick(false, "Connect", "连接"), "Connect");
        assert_eq!(pick(true, "Connect", "连接"), "连接");
    }
}
