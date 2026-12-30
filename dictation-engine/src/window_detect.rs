#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AppCategory {
    Terminal,
    Browser,
    Editor,
    Chat,
    Email,
    #[default]
    General,
}

impl AppCategory {
    pub const ALL: [AppCategory; 6] = [
        AppCategory::Terminal,
        AppCategory::Editor,
        AppCategory::Chat,
        AppCategory::Browser,
        AppCategory::Email,
        AppCategory::General,
    ];

    pub fn name(self) -> &'static str {
        match self {
            AppCategory::Terminal => "terminal",
            AppCategory::Browser => "browser",
            AppCategory::Editor => "editor",
            AppCategory::Chat => "chat",
            AppCategory::Email => "email",
            AppCategory::General => "general",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let wanted = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|c| c.name() == wanted)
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
    fn parse_accepts_every_name_in_any_case() {
        for category in AppCategory::ALL {
            assert_eq!(AppCategory::parse(category.name()), Some(category));
            assert_eq!(
                AppCategory::parse(&format!(" {} ", category.name().to_uppercase())),
                Some(category)
            );
        }
    }

    #[test]
    fn parse_rejects_unknown_names() {
        assert_eq!(AppCategory::parse("chta"), None);
        assert_eq!(AppCategory::parse(""), None);
    }
}
