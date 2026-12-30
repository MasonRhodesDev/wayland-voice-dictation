use std::collections::HashMap;

use dictation_config::{AppOverrides, AppStylesConfig};
use tracing::warn;

use crate::post_processing::{SanitizationRules, WritingStyle};
use crate::window_detect::AppCategory;

const TERMINAL_APPS: &[&str] = &[
    "kitty",
    "Alacritty",
    "foot",
    "org.wezfurlong.wezterm",
    "com.mitchellh.ghostty",
    "ghostty",
    "tmux",
    "XTerm",
    "URxvt",
    "org.kde.konsole",
    "konsole",
    "org.gnome.Terminal",
    "gnome-terminal-server",
    "org.gnome.Console",
    "org.gnome.Ptyxis",
    "xfce4-terminal",
    "com.gexperts.Tilix",
    "terminator",
    "Gnome-terminal",
    "Xfce4-terminal",
    "Terminator",
    "Tilix",
    "UXTerm",
    "St",
    "st-256color",
    "com.apple.Terminal",
    "com.googlecode.iterm2",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "com.github.wez.wezterm",
];

const EDITOR_APPS: &[&str] = &[
    "code",
    "code-oss",
    "code-url-handler",
    "codium",
    "vscodium",
    "cursor",
    "dev.zed.zed",
    "zed",
    "neovide",
    "nvim-qt",
    "sublime_text",
    "com.microsoft.vscode",
    "com.apple.dt.xcode",
    "com.todesktop.230313mzl4w4u92",
    "com.vscodium",
    "com.sublimetext.4",
    "com.sublimetext.3",
    "com.neovide.neovide",
];

const CHAT_APPS: &[&str] = &[
    "discord",
    "vesktop",
    "webcord",
    "legcord",
    "slack",
    "signal",
    "org.signal.signal",
    "org.telegram.desktop",
    "telegramdesktop",
    "element",
    "im.riot.riot",
    "com.hnc.discord",
    "com.tinyspeck.slackmacgap",
    "org.whispersystems.signal-desktop",
    "com.apple.mobilesms",
    "ru.keepcoder.telegram",
    "com.tdesktop.telegram",
    "im.riot.app",
];

const BROWSER_APPS: &[&str] = &[
    "firefox",
    "org.mozilla.firefox",
    "librewolf",
    "chromium",
    "org.chromium.chromium",
    "google-chrome",
    "com.google.chrome",
    "brave-browser",
    "com.brave.browser",
    "vivaldi-stable",
    "microsoft-edge",
    "com.microsoft.edgemac",
    "com.apple.safari",
];

const EMAIL_APPS: &[&str] = &[
    "thunderbird",
    "org.mozilla.thunderbird",
    "betterbird",
    "geary",
    "org.gnome.geary",
    "evolution",
    "org.gnome.evolution",
    "org.kde.kmail2",
    "com.apple.mail",
    "com.microsoft.outlook",
];

const CASE_INSENSITIVE_APPS: [(AppCategory, &[&str]); 4] = [
    (AppCategory::Editor, EDITOR_APPS),
    (AppCategory::Chat, CHAT_APPS),
    (AppCategory::Browser, BROWSER_APPS),
    (AppCategory::Email, EMAIL_APPS),
];

pub fn builtin_category(app: &str) -> AppCategory {
    if TERMINAL_APPS.contains(&app) {
        return AppCategory::Terminal;
    }
    let lower = app.to_ascii_lowercase();
    CASE_INSENSITIVE_APPS
        .iter()
        .find(|(_, apps)| apps.contains(&lower.as_str()))
        .map_or(AppCategory::General, |(category, _)| *category)
}

#[derive(Debug, Clone)]
pub struct AppProfile {
    pub category: AppCategory,
    pub style: WritingStyle,
    pub word_delay_ms: u64,
    pub sanitization: SanitizationRules,
}

impl AppProfile {
    fn new(category: AppCategory, style: WritingStyle) -> Self {
        let word_delay_ms = match category {
            AppCategory::Terminal => crate::platform::TERMINAL_WORD_DELAY_MS,
            _ => 0,
        };
        Self {
            category,
            style,
            word_delay_ms,
            sanitization: SanitizationRules::for_category(category),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppStyles {
    overrides: HashMap<String, AppCategory>,
    styles: HashMap<AppCategory, WritingStyle>,
}

impl AppStyles {
    pub fn from_config(config: &AppStylesConfig) -> Self {
        let defaults = AppStylesConfig::default();
        let styles = AppCategory::ALL
            .into_iter()
            .map(|category| {
                let configured = configured_style(config, category);
                let style = WritingStyle::parse(configured).unwrap_or_else(|| {
                    let fallback = configured_style(&defaults, category);
                    warn!(
                        "app_styles: unknown style '{}' for {} ignored, using {}",
                        configured,
                        category.name(),
                        fallback
                    );
                    WritingStyle::parse(fallback).unwrap_or(WritingStyle::Formal)
                });
                (category, style)
            })
            .collect();
        Self { overrides: parse_overrides(&config.overrides), styles }
    }

    pub fn category_for(&self, app: &str) -> AppCategory {
        self.overrides
            .get(&app.to_ascii_lowercase())
            .copied()
            .unwrap_or_else(|| builtin_category(app))
    }

    pub fn profile(&self, app: Option<&str>) -> AppProfile {
        let category = app.map_or(AppCategory::General, |app| self.category_for(app));
        let style = self.styles.get(&category).copied().unwrap_or(WritingStyle::Formal);
        AppProfile::new(category, style)
    }
}

impl Default for AppStyles {
    fn default() -> Self {
        Self::from_config(&AppStylesConfig::default())
    }
}

fn configured_style(config: &AppStylesConfig, category: AppCategory) -> &str {
    match category {
        AppCategory::Terminal => &config.terminal,
        AppCategory::Editor => &config.editor,
        AppCategory::Chat => &config.chat,
        AppCategory::Browser => &config.browser,
        AppCategory::Email => &config.email,
        AppCategory::General => &config.general,
    }
}

fn override_entries(raw: &AppOverrides) -> Vec<String> {
    match raw {
        AppOverrides::List(list) => list
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_string)
            .collect(),
        AppOverrides::Table(table) => {
            table.iter().map(|(app, category)| format!("{app}={category}")).collect()
        }
        AppOverrides::Invalid(value) => {
            warn!(
                "app_styles: overrides ignored, expected a string such as \"obsidian=editor\" but found {} {}",
                value.type_str(),
                value
            );
            Vec::new()
        }
    }
}

fn parse_overrides(raw: &AppOverrides) -> HashMap<String, AppCategory> {
    override_entries(raw)
        .iter()
        .filter_map(|entry| {
            let parsed = entry.split_once('=').and_then(|(app, category)| {
                let app = app.trim().to_ascii_lowercase();
                let category = AppCategory::parse(category)?;
                (!app.is_empty()).then_some((app, category))
            });
            if parsed.is_none() {
                warn!(
                    "app_styles: override '{}' ignored, expected app=category with category one of {}",
                    entry,
                    AppCategory::ALL.map(AppCategory::name).join(", ")
                );
            }
            parsed
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::post_processing::{
        Pipeline, PipelinePass, SanitizationProcessor, Stage, StageContext, TextProcessor,
        LOCAL_MODEL_STAGES,
    };

    fn profile_for(app: &str) -> AppProfile {
        AppStyles::default().profile(Some(app))
    }

    fn styled_output(app: &str, text: &str) -> String {
        let profile = profile_for(app);
        let stages = profile.style.restrict(&[Stage::Acronyms, Stage::Punctuation]);
        let pipeline =
            Pipeline::from_stages(&stages, &StageContext::default(), PipelinePass::Final);
        profile.style.finish(&pipeline.process(text).unwrap())
    }

    #[test]
    fn linux_classes_and_macos_bundle_ids_map_to_categories() {
        for (app, want) in [
            ("kitty", AppCategory::Terminal),
            ("org.wezfurlong.wezterm", AppCategory::Terminal),
            ("com.apple.Terminal", AppCategory::Terminal),
            ("com.googlecode.iterm2", AppCategory::Terminal),
            ("code", AppCategory::Editor),
            ("Code", AppCategory::Editor),
            ("dev.zed.Zed", AppCategory::Editor),
            ("com.microsoft.VSCode", AppCategory::Editor),
            ("com.apple.dt.Xcode", AppCategory::Editor),
            ("com.todesktop.230313mzl4w4u92", AppCategory::Editor),
            ("com.vscodium", AppCategory::Editor),
            ("com.sublimetext.4", AppCategory::Editor),
            ("com.sublimetext.3", AppCategory::Editor),
            ("com.neovide.neovide", AppCategory::Editor),
            ("discord", AppCategory::Chat),
            ("Slack", AppCategory::Chat),
            ("org.telegram.desktop", AppCategory::Chat),
            ("com.hnc.Discord", AppCategory::Chat),
            ("com.tinyspeck.slackmacgap", AppCategory::Chat),
            ("com.apple.MobileSMS", AppCategory::Chat),
            ("ru.keepcoder.Telegram", AppCategory::Chat),
            ("com.tdesktop.Telegram", AppCategory::Chat),
            ("im.riot.app", AppCategory::Chat),
            ("firefox", AppCategory::Browser),
            ("org.mozilla.firefox", AppCategory::Browser),
            ("com.apple.Safari", AppCategory::Browser),
            ("com.google.Chrome", AppCategory::Browser),
            ("thunderbird", AppCategory::Email),
            ("org.gnome.Geary", AppCategory::Email),
            ("com.apple.mail", AppCategory::Email),
            ("com.microsoft.Outlook", AppCategory::Email),
            ("some-unknown-app", AppCategory::General),
            ("com.example.Unknown", AppCategory::General),
        ] {
            assert_eq!(builtin_category(app), want, "{app}");
        }
    }

    #[test]
    fn terminal_matching_stays_exact() {
        assert_eq!(builtin_category("KITTY"), AppCategory::General);
        assert_eq!(builtin_category("alacritty"), AppCategory::General);
        assert_eq!(builtin_category("com.apple.terminal"), AppCategory::General);
    }

    #[test]
    fn terminals_and_unknown_apps_keep_todays_behaviour() {
        for (app, category) in [
            ("kitty", AppCategory::Terminal),
            ("com.apple.Terminal", AppCategory::Terminal),
            ("some-unknown-app", AppCategory::General),
            ("com.example.Unknown", AppCategory::General),
        ] {
            let profile = profile_for(app);
            assert_eq!(profile.category, category, "{app}");
            assert_eq!(profile.style.restrict(LOCAL_MODEL_STAGES), LOCAL_MODEL_STAGES, "{app}");
            assert_eq!(profile.style.finish("Sounds good."), "Sounds good.", "{app}");
            let want_delay = match category {
                AppCategory::Terminal => crate::platform::TERMINAL_WORD_DELAY_MS,
                _ => 0,
            };
            assert_eq!(profile.word_delay_ms, want_delay, "{app}");
            assert_eq!(
                profile.sanitization.escape_shell_chars,
                category == AppCategory::Terminal,
                "{app}"
            );
        }
        let none = AppStyles::default().profile(None);
        assert_eq!(none.category, AppCategory::General);
        assert_eq!(none.style, WritingStyle::Formal);
    }

    #[test]
    fn default_engine_output_differs_between_chat_and_editor_only_by_the_final_period() {
        let parakeet_default = "Sounds good, I will be there.";
        for chat in ["discord", "com.hnc.Discord"] {
            assert_eq!(
                styled_output(chat, parakeet_default),
                "Sounds good, I will be there",
                "{chat}"
            );
        }
        for editor in ["code", "com.microsoft.VSCode"] {
            assert_eq!(styled_output(editor, parakeet_default), parakeet_default, "{editor}");
            assert_eq!(
                styled_output(editor, parakeet_default),
                styled_output("some-unknown-app", parakeet_default),
                "{editor}"
            );
        }
    }

    #[test]
    fn overrides_win_over_builtins() {
        let styles = AppStyles::from_config(&AppStylesConfig {
            overrides: AppOverrides::List(
                "Obsidian=editor, discord = general, com.apple.Notes=chat, foo=terminal".into(),
            ),
            ..AppStylesConfig::default()
        });
        assert_eq!(styles.category_for("obsidian"), AppCategory::Editor);
        assert_eq!(styles.category_for("discord"), AppCategory::General);
        assert_eq!(styles.category_for("com.apple.notes"), AppCategory::Chat);
        assert_eq!(styles.category_for("kitty"), AppCategory::Terminal);
        assert_eq!(styles.category_for("unknown"), AppCategory::General);

        let foo = styles.profile(Some("foo"));
        assert_eq!(foo.word_delay_ms, crate::platform::TERMINAL_WORD_DELAY_MS);
        let sanitized = SanitizationProcessor::new(foo.sanitization, foo.category)
            .process("echo $HOME")
            .unwrap();
        assert_ne!(sanitized, "echo $HOME");
    }

    #[test]
    fn bad_overrides_are_skipped() {
        let got = parse_overrides(&AppOverrides::List("foo, bar=chta, =chat, baz=chat,,".into()));
        assert_eq!(got, HashMap::from([("baz".to_string(), AppCategory::Chat)]));
    }

    #[test]
    fn table_overrides_match_the_string_form() {
        let table = AppOverrides::Table(
            [("Obsidian", "editor"), ("com.apple.Notes", "chat"), ("bar", "chta")]
                .map(|(app, category)| (app.to_string(), category.to_string()))
                .into(),
        );
        let list = AppOverrides::List("Obsidian=editor, com.apple.Notes=chat, bar=chta".into());
        let want = HashMap::from([
            ("obsidian".to_string(), AppCategory::Editor),
            ("com.apple.notes".to_string(), AppCategory::Chat),
        ]);
        assert_eq!(parse_overrides(&table), want);
        assert_eq!(parse_overrides(&list), want);
    }

    #[test]
    fn overrides_of_another_type_are_ignored() {
        for overrides in ["[\"obsidian=editor\"]", "3", "{ obsidian = 3 }"] {
            let text = format!("[app_styles]\noverrides = {overrides}\n");
            let config = dictation_config::Config::parse(&text).unwrap();
            assert!(parse_overrides(&config.app_styles.overrides).is_empty(), "{overrides}");
        }
    }

    #[test]
    fn configured_styles_apply_and_bad_ones_fall_back_to_the_default() {
        let styles = AppStyles::from_config(&AppStylesConfig {
            chat: "formal".into(),
            terminal: "literal".into(),
            editor: "bogus".into(),
            general: "Casual".into(),
            ..AppStylesConfig::default()
        });
        assert_eq!(styles.profile(Some("discord")).style, WritingStyle::Formal);
        assert_eq!(styles.profile(Some("kitty")).style, WritingStyle::Literal);
        assert_eq!(styles.profile(Some("code")).style, WritingStyle::Literal);
        assert_eq!(styles.profile(None).style, WritingStyle::Casual);
    }

    #[test]
    fn default_styles_parse() {
        let defaults = AppStylesConfig::default();
        for category in AppCategory::ALL {
            assert!(
                WritingStyle::parse(configured_style(&defaults, category)).is_some(),
                "{}",
                category.name()
            );
        }
    }
}
