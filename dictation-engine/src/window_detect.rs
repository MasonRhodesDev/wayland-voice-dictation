#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppCategory {
    Terminal,
    Browser,
    Editor,
    Chat,
    #[default]
    General,
}

impl AppCategory {
    pub const ALL: [AppCategory; 5] = [
        AppCategory::Terminal,
        AppCategory::Browser,
        AppCategory::Editor,
        AppCategory::Chat,
        AppCategory::General,
    ];

    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "terminal" | "term" => AppCategory::Terminal,
            "browser" | "web" => AppCategory::Browser,
            "editor" | "code" => AppCategory::Editor,
            "chat" | "messaging" => AppCategory::Chat,
            _ => AppCategory::General,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            AppCategory::Terminal => "terminal",
            AppCategory::Browser => "browser",
            AppCategory::Editor => "editor",
            AppCategory::Chat => "chat",
            AppCategory::General => "general",
        }
    }
}

#[allow(dead_code)]
pub async fn get_focused_app_category() -> AppCategory {
    AppCategory::General
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_str() {
        assert_eq!(AppCategory::from_str("terminal"), AppCategory::Terminal);
        assert_eq!(AppCategory::from_str("TERMINAL"), AppCategory::Terminal);
        assert_eq!(AppCategory::from_str("term"), AppCategory::Terminal);
        assert_eq!(AppCategory::from_str("browser"), AppCategory::Browser);
        assert_eq!(AppCategory::from_str("editor"), AppCategory::Editor);
        assert_eq!(AppCategory::from_str("chat"), AppCategory::Chat);
        assert_eq!(AppCategory::from_str("anything"), AppCategory::General);
        for category in AppCategory::ALL {
            assert_eq!(AppCategory::from_str(category.name()), category);
        }
    }
}
