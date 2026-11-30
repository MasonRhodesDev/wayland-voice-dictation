use crate::post_processing::SanitizationRules;
use crate::window_detect::AppCategory;

pub struct AppProfile {
    pub category: AppCategory,
    pub word_delay_ms: u64,
    pub sanitization: SanitizationRules,
}

impl AppProfile {
    pub fn for_category(category: AppCategory) -> Self {
        let word_delay_ms = match category {
            AppCategory::Terminal => crate::platform::TERMINAL_WORD_DELAY_MS,
            _ => 0,
        };
        Self { category, word_delay_ms, sanitization: SanitizationRules::for_category(category) }
    }

    pub fn from_window_class(class: &str) -> Self {
        let category = match class {
            "kitty"
            | "Alacritty"
            | "foot"
            | "org.wezfurlong.wezterm"
            | "com.mitchellh.ghostty"
            | "ghostty"
            | "tmux"
            | "com.apple.Terminal"
            | "com.googlecode.iterm2"
            | "net.kovidgoyal.kitty"
            | "org.alacritty"
            | "com.github.wez.wezterm" => AppCategory::Terminal,
            _ => AppCategory::General,
        };
        Self::for_category(category)
    }

    #[allow(dead_code)]
    pub fn detect() -> Self {
        Self::for_category(AppCategory::General)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_terminal_bundle_ids_type_slowly() {
        for bundle_id in [
            "com.apple.Terminal",
            "com.googlecode.iterm2",
            "net.kovidgoyal.kitty",
            "org.alacritty",
            "com.github.wez.wezterm",
            "com.mitchellh.ghostty",
        ] {
            let profile = AppProfile::from_window_class(bundle_id);
            assert_eq!(profile.category, AppCategory::Terminal, "{bundle_id}");
            assert_eq!(
                profile.word_delay_ms,
                crate::platform::TERMINAL_WORD_DELAY_MS,
                "{bundle_id}"
            );
        }
        assert_eq!(
            AppProfile::from_window_class("com.apple.Safari").category,
            AppCategory::General
        );
    }
}
