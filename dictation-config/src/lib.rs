use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub daemon: DaemonConfig,
    pub pipeline: PipelineConfig,
    pub openai: OpenAiConfig,
    pub llm_correction: LlmCorrectionConfig,
    pub command_mode: CommandModeConfig,
    pub llm_format: LlmFormatConfig,
    pub appearance: AppearanceConfig,
    pub app_styles: AppStylesConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub audio_device: String,
    pub sample_rate: String,
    #[serde(alias = "preview_model")]
    pub model: String,
    pub enable_acronyms: bool,
    pub enable_punctuation: bool,
    pub enable_grammar: bool,
    pub enable_word_substitution: bool,
    pub enable_fuzzy_vocab: bool,
    pub enable_context_biasing: bool,
    pub context_focused_field: bool,
    pub context_terminal_pane: bool,
    pub context_window_title: bool,
    pub context_max_words: usize,
    pub silence_threshold_db: f32,
    pub vad_enabled: bool,
    pub vad_threshold: f32,
    pub incremental_finalize: bool,
    pub trailing_buffer_ms: u64,
    pub min_hold_ms: u64,
    pub audio_backend: String,
    pub idle_release_timeout_secs: u64,
    pub media_resume_delay_ms: u64,
    pub engine_idle_timeout_secs: u64,
    pub enable_correction_learning: bool,
    pub correction_monitor_duration_secs: u64,
    pub correction_auto_promote_threshold: u32,
    pub correction_max_age_days: u32,
    pub enable_accessibility_bridge: bool,
    pub correction_backend_wezterm: bool,
    pub recent_utterances: usize,
    pub text_writer: String,
    pub keep_result_in_clipboard: bool,
    pub ime_in_terminals: bool,
    pub paste_restore_delay_ms: u64,
}

const PASTE_RESTORE_DELAY_MS: std::ops::RangeInclusive<u64> = 50..=5000;

impl DaemonConfig {
    pub fn paste_restore_delay(&self) -> std::time::Duration {
        let ms = self
            .paste_restore_delay_ms
            .clamp(*PASTE_RESTORE_DELAY_MS.start(), *PASTE_RESTORE_DELAY_MS.end());
        std::time::Duration::from_millis(ms)
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            audio_device: "default".to_string(),
            sample_rate: "16000".to_string(),
            model: "parakeet:default".to_string(),
            enable_acronyms: true,
            enable_punctuation: true,
            enable_grammar: true,
            enable_word_substitution: true,
            enable_fuzzy_vocab: true,
            enable_context_biasing: false,
            context_focused_field: true,
            context_terminal_pane: true,
            context_window_title: true,
            context_max_words: 40,
            silence_threshold_db: -60.0,
            vad_enabled: true,
            vad_threshold: 0.5,
            incremental_finalize: false,
            trailing_buffer_ms: 750,
            min_hold_ms: 250,
            audio_backend: "auto".to_string(),
            idle_release_timeout_secs: 30,
            media_resume_delay_ms: 25,
            engine_idle_timeout_secs: 300,
            enable_correction_learning: true,
            correction_monitor_duration_secs: 60,
            correction_auto_promote_threshold: 3,
            correction_max_age_days: 30,
            enable_accessibility_bridge: true,
            correction_backend_wezterm: true,
            recent_utterances: DEFAULT_RECENT_UTTERANCES,
            text_writer: "ime".to_string(),
            keep_result_in_clipboard: false,
            ime_in_terminals: false,
            paste_restore_delay_ms: 500,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PipelineConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parakeet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openai: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenAiConfig {
    pub prompt: String,
    pub keywords_from_dictionary: bool,
    pub extra_keywords: String,
    pub languages: String,
    pub delay: String,
    pub realtime_url: String,
}

pub const DEFAULT_RECENT_UTTERANCES: usize = 5;

pub const DEFAULT_OPENAI_DELAY: &str = "low";
pub const DEFAULT_REALTIME_URL: &str = "wss://api.openai.com/v1/realtime?intent=transcription";

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            keywords_from_dictionary: true,
            extra_keywords: String::new(),
            languages: String::new(),
            delay: DEFAULT_OPENAI_DELAY.to_string(),
            realtime_url: DEFAULT_REALTIME_URL.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmCorrectionConfig {
    pub model: String,
    pub region: String,
    pub aws_profile: String,
    pub timeout_ms: u64,
}

impl Default for LlmCorrectionConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            region: "us-west-2".to_string(),
            aws_profile: String::new(),
            timeout_ms: 3000,
        }
    }
}

impl LlmCorrectionConfig {
    pub fn is_configured(&self) -> bool {
        !self.model.trim().is_empty()
    }
}

pub const COMMAND_BACKEND_OFF: &str = "off";
pub const COMMAND_BACKEND_OPENAI_COMPATIBLE: &str = "openai_compatible";
pub const COMMAND_BACKEND_BEDROCK: &str = "bedrock";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandModeConfig {
    pub backend: String,
    pub endpoint: String,
    pub model: String,
    pub api_key_env: String,
    pub timeout_ms: u64,
    pub max_selection_chars: usize,
}

impl Default for CommandModeConfig {
    fn default() -> Self {
        Self {
            backend: COMMAND_BACKEND_OFF.to_string(),
            endpoint: String::new(),
            model: String::new(),
            api_key_env: String::new(),
            timeout_ms: 20000,
            max_selection_chars: 4000,
        }
    }
}

pub const LLM_FORMAT_TIMEOUT_MS_RANGE: (u64, u64) = (200, 10_000);
pub const LLM_FORMAT_MAX_DROPPED_WORDS_RANGE: (u32, u32) = (0, 10);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmFormatConfig {
    pub enabled: bool,
    pub timeout_ms: u64,
    pub max_dropped_words: u32,
    pub soft_fillers: bool,
    pub skip_categories: String,
}

impl Default for LlmFormatConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout_ms: 1500,
            max_dropped_words: 1,
            soft_fillers: false,
            skip_categories: "terminal".to_string(),
        }
    }
}

impl LlmFormatConfig {
    pub fn timeout_ms(&self) -> u64 {
        let (min, max) = LLM_FORMAT_TIMEOUT_MS_RANGE;
        self.timeout_ms.clamp(min, max)
    }

    pub fn max_dropped_words(&self) -> usize {
        let (min, max) = LLM_FORMAT_MAX_DROPPED_WORDS_RANGE;
        self.max_dropped_words.clamp(min, max) as usize
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub color_scheme: String,
    pub accent_color: String,
}

pub const FOLLOW_DESKTOP: &str = "auto";

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self { color_scheme: FOLLOW_DESKTOP.to_string(), accent_color: FOLLOW_DESKTOP.to_string() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppStylesConfig {
    pub overrides: AppOverrides,
    pub editor_context: bool,
    pub editor_window_picture: bool,
    pub terminal: String,
    pub editor: String,
    pub chat: String,
    pub browser: String,
    pub email: String,
    pub general: String,
}

impl Default for AppStylesConfig {
    fn default() -> Self {
        Self {
            overrides: AppOverrides::default(),
            editor_context: true,
            editor_window_picture: true,
            terminal: "formal".to_string(),
            editor: "literal".to_string(),
            chat: "casual".to_string(),
            browser: "formal".to_string(),
            email: "formal".to_string(),
            general: "formal".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AppOverrides {
    List(String),
    Table(BTreeMap<String, String>),
    Invalid(toml::Value),
}

impl Default for AppOverrides {
    fn default() -> Self {
        AppOverrides::List(String::new())
    }
}

#[derive(Debug)]
pub enum LoadError {
    NoHome,
    Read { path: PathBuf, source: io::Error },
    Parse { path: PathBuf, source: toml::de::Error },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::NoHome => write!(f, "HOME is not set"),
            LoadError::Read { path, source } => {
                write!(f, "failed to read {}: {source}", path.display())
            }
            LoadError::Parse { path, source } => {
                write!(f, "failed to parse {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for LoadError {}

pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/voice-dictation"))
}

pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("config.toml"))
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(text)
    }

    pub fn load() -> Result<Config, LoadError> {
        Config::load_from(&config_path().ok_or(LoadError::NoHome)?)
    }

    pub fn load_from(path: &Path) -> Result<Config, LoadError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::parse(&text)
                .map_err(|source| LoadError::Parse { path: path.to_path_buf(), source }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(source) => Err(LoadError::Read { path: path.to_path_buf(), source }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn empty_file_is_all_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn partial_daemon_section_keeps_its_values_and_defaults_the_rest() {
        let cfg = Config::parse("[daemon]\nenable_grammar = false\n").unwrap();
        assert!(!cfg.daemon.enable_grammar);
        assert_eq!(cfg.daemon.audio_device, "default");
        assert_eq!(cfg.daemon.sample_rate, "16000");
        assert_eq!(cfg.daemon.model, "parakeet:default");
    }

    #[test]
    fn min_hold_defaults_to_250_ms_and_zero_turns_it_off() {
        assert_eq!(Config::default().daemon.min_hold_ms, 250);
        let cfg = Config::parse("[daemon]\nmin_hold_ms = 0\n").unwrap();
        assert_eq!(cfg.daemon.min_hold_ms, 0);
    }

    #[test]
    fn silence_threshold_reads_integer_and_float() {
        let int = Config::parse("[daemon]\nsilence_threshold_db = -50\n").unwrap();
        let float = Config::parse("[daemon]\nsilence_threshold_db = -50.0\n").unwrap();
        assert_eq!(int.daemon.silence_threshold_db, -50.0);
        assert_eq!(float.daemon.silence_threshold_db, -50.0);
    }

    #[test]
    fn retired_keys_still_parse() {
        let cfg = Config::parse("[daemon]\ndebug_audio = true\n").unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn context_biasing_is_off_by_default() {
        let cfg = Config::default();
        assert!(!cfg.daemon.enable_context_biasing);
    }

    #[test]
    fn a_config_from_before_the_writer_chain_starts_at_the_input_method_and_leaves_the_clipboard_alone(
    ) {
        let cfg = Config::parse("[daemon]\naudio_device = \"default\"\n").unwrap();
        assert_eq!(cfg.daemon.text_writer, "ime");
        assert!(!cfg.daemon.keep_result_in_clipboard);
        assert!(!cfg.daemon.ime_in_terminals);
        assert_eq!(cfg.daemon.paste_restore_delay_ms, 500);
    }

    #[test]
    fn the_paste_restore_delay_is_clamped_to_its_documented_range() {
        let delay = |ms: u64| {
            let daemon = DaemonConfig { paste_restore_delay_ms: ms, ..Default::default() };
            daemon.paste_restore_delay().as_millis()
        };
        assert_eq!(delay(0), 50);
        assert_eq!(delay(500), 500);
        assert_eq!(delay(60_000), 5000);
    }

    #[test]
    fn preview_model_alias_still_reads() {
        let cfg = Config::parse("[daemon]\npreview_model = \"openai:gpt-transcribe\"\n").unwrap();
        assert_eq!(cfg.daemon.model, "openai:gpt-transcribe");
    }

    #[test]
    fn recent_utterances_defaults_to_five_and_zero_disables() {
        assert_eq!(Config::default().daemon.recent_utterances, DEFAULT_RECENT_UTTERANCES);
        let off = Config::parse("[daemon]\nrecent_utterances = 0\n").unwrap();
        assert_eq!(off.daemon.recent_utterances, 0);
    }

    #[test]
    fn command_mode_is_off_unless_a_backend_is_named() {
        assert_eq!(Config::default().command_mode.backend, COMMAND_BACKEND_OFF);
        let cfg = Config::parse(
            "[llm_correction]\nmodel = \"some-model\"\n[command_mode]\ntimeout_ms = 5000\n",
        )
        .unwrap();
        assert_eq!(cfg.command_mode.backend, COMMAND_BACKEND_OFF);
        assert_eq!(cfg.command_mode.timeout_ms, 5000);
    }

    #[test]
    fn llm_format_is_off_by_default() {
        assert!(!Config::default().llm_format.enabled);
        assert!(!Config::default().llm_format.soft_fillers);
        let cfg = Config::parse("[command_mode]\nendpoint = \"http://localhost:1/v1\"\n").unwrap();
        assert!(!cfg.llm_format.enabled);
    }

    #[test]
    fn llm_format_numbers_are_clamped_to_the_schema_range() {
        let low = Config::parse("[llm_format]\ntimeout_ms = 0\n").unwrap().llm_format;
        let high = Config::parse("[llm_format]\ntimeout_ms = 999999\nmax_dropped_words = 1000\n")
            .unwrap()
            .llm_format;
        assert_eq!((low.timeout_ms(), low.max_dropped_words()), (200, 1));
        assert_eq!((high.timeout_ms(), high.max_dropped_words()), (10_000, 10));
    }

    #[test]
    fn llm_format_schema_matches_the_code() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../config-schema.json")).unwrap();
        let sections = schema["sections"].as_array().unwrap();
        let section = sections.iter().find(|section| section["id"] == "llm_format").unwrap();
        let fields = section["fields"].as_array().unwrap();
        let code = serde_json::to_value(LlmFormatConfig::default()).unwrap();
        for field in fields {
            let key = field["id"].as_str().unwrap();
            assert_eq!(field["default"], code[key], "{key}");
        }
        let range = |key: &str| {
            let field = fields.iter().find(|field| field["id"] == key).unwrap();
            (field["min"].as_u64().unwrap(), field["max"].as_u64().unwrap())
        };
        assert_eq!(range("timeout_ms"), LLM_FORMAT_TIMEOUT_MS_RANGE);
        let (min, max) = LLM_FORMAT_MAX_DROPPED_WORDS_RANGE;
        assert_eq!(range("max_dropped_words"), (min.into(), max.into()));
    }

    #[test]
    fn appearance_follows_the_desktop_unless_set() {
        assert_eq!(Config::parse("").unwrap().appearance.color_scheme, FOLLOW_DESKTOP);
        assert_eq!(Config::parse("").unwrap().appearance.accent_color, FOLLOW_DESKTOP);
        let cfg = Config::parse("[appearance]\ncolor_scheme = \"light\"\n").unwrap();
        assert_eq!(cfg.appearance.color_scheme, "light");
        assert_eq!(cfg.appearance.accent_color, FOLLOW_DESKTOP);
    }

    #[test]
    fn partial_app_styles_section_keeps_the_other_defaults() {
        let cfg =
            Config::parse("[app_styles]\nchat = \"formal\"\noverrides = \"obsidian=editor\"\n")
                .unwrap();
        assert_eq!(cfg.app_styles.chat, "formal");
        assert_eq!(cfg.app_styles.overrides, AppOverrides::List("obsidian=editor".into()));
        assert_eq!(cfg.app_styles.editor, AppStylesConfig::default().editor);
        assert!(cfg.app_styles.editor_context && cfg.app_styles.editor_window_picture);
        assert_eq!(cfg.daemon, DaemonConfig::default());
    }

    #[test]
    fn unknown_style_names_still_parse() {
        let cfg =
            Config::parse("[app_styles]\nchat = \"shouty\"\noverrides = \"nonsense\"\n").unwrap();
        assert_eq!(cfg.app_styles.chat, "shouty");
    }

    #[test]
    fn overrides_in_any_toml_shape_keep_the_rest_of_the_config() {
        let table = AppOverrides::Table(BTreeMap::from([("obsidian".into(), "editor".into())]));
        for (overrides, want) in [
            ("overrides = { obsidian = \"editor\" }\n", table.clone()),
            ("[app_styles.overrides]\nobsidian = \"editor\"\n", table),
            (
                "overrides = [\"obsidian=editor\"]\n",
                AppOverrides::Invalid(toml::Value::Array(vec!["obsidian=editor".into()])),
            ),
            ("overrides = 3\n", AppOverrides::Invalid(toml::Value::Integer(3))),
        ] {
            let text = format!("[daemon]\nenable_grammar = false\n[app_styles]\n{overrides}");
            let cfg = Config::parse(&text).unwrap_or_else(|e| panic!("{overrides}: {e}"));
            assert_eq!(cfg.app_styles.overrides, want, "{overrides}");
            assert!(!cfg.daemon.enable_grammar, "{overrides}");
        }
    }

    #[test]
    fn missing_file_is_all_defaults() {
        let path = std::env::temp_dir().join("dictation-config-test-missing/config.toml");
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());
    }

    #[test]
    fn defaults_round_trip() {
        let text = toml::to_string(&Config::default()).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), Config::default());
    }

    fn config_keys() -> BTreeSet<String> {
        let defaults = Config {
            pipeline: PipelineConfig { parakeet: Some(String::new()), openai: Some(String::new()) },
            ..Config::default()
        };
        let value = toml::Value::try_from(defaults).unwrap();
        value
            .as_table()
            .unwrap()
            .iter()
            .flat_map(|(section, fields)| {
                fields.as_table().unwrap().keys().map(move |key| format!("{section}.{key}"))
            })
            .collect()
    }

    fn schema_keys() -> BTreeSet<String> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../config-schema.json")).unwrap();
        schema["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|section| {
                let id = section["id"].as_str().unwrap().to_string();
                section["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(move |field| format!("{id}.{}", field["id"].as_str().unwrap()))
            })
            .collect()
    }

    #[test]
    fn schema_and_config_name_the_same_keys() {
        let config = config_keys();
        let schema = schema_keys();
        let missing_from_schema: Vec<_> = config.difference(&schema).collect();
        let unknown_to_config: Vec<_> = schema.difference(&config).collect();
        assert!(
            missing_from_schema.is_empty() && unknown_to_config.is_empty(),
            "missing from schema: {missing_from_schema:?}, unknown to config: {unknown_to_config:?}"
        );
    }

    #[test]
    fn schema_and_config_agree_on_the_minimum_hold() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../config-schema.json")).unwrap();
        let defaults: Vec<_> = schema["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|section| section["fields"].as_array().unwrap())
            .filter(|field| field["id"] == "min_hold_ms")
            .map(|field| field["default"].as_u64())
            .collect();
        assert_eq!(defaults, [Some(Config::default().daemon.min_hold_ms)]);
    }
}
