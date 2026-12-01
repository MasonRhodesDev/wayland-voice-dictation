use serde::{Deserialize, Serialize};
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
    pub llm_backend: LlmBackendConfig,
    pub llm_format: LlmFormatConfig,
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
    pub silence_threshold_db: f32,
    pub vad_enabled: bool,
    pub vad_threshold: f32,
    pub trailing_buffer_ms: u64,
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
            silence_threshold_db: -60.0,
            vad_enabled: true,
            vad_threshold: 0.5,
            trailing_buffer_ms: 750,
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

pub const DEFAULT_LLM_BACKEND_URL: &str = "http://127.0.0.1:8080";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmBackendConfig {
    pub url: String,
    pub model: String,
    pub api_key_env: String,
}

impl Default for LlmBackendConfig {
    fn default() -> Self {
        Self {
            url: DEFAULT_LLM_BACKEND_URL.to_string(),
            model: String::new(),
            api_key_env: String::new(),
        }
    }
}

impl LlmBackendConfig {
    pub fn is_configured(&self) -> bool {
        !self.url.trim().is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmFormatConfig {
    pub enabled: bool,
    pub timeout_ms: u64,
    pub max_dropped_words: u32,
    pub soft_fillers: bool,
    pub skip_categories: String,
}

pub const LLM_FORMAT_TIMEOUT_MS_RANGE: (u64, u64) = (200, 10_000);
pub const LLM_FORMAT_MAX_DROPPED_WORDS_RANGE: (u32, u32) = (0, 10);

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
    fn llm_format_is_off_and_local_by_default() {
        let cfg = Config::default();
        assert!(!cfg.llm_format.enabled);
        assert_eq!(cfg.llm_backend.url, "http://127.0.0.1:8080");
        assert!(cfg.llm_backend.api_key_env.is_empty());
    }

    #[test]
    fn llm_backend_reads_as_an_inline_table() {
        let cfg = Config::parse(
            "llm_backend = { url = \"http://127.0.0.1:11434\", model = \"qwen2.5:3b\" }\n",
        )
        .unwrap();
        assert_eq!(cfg.llm_backend.url, "http://127.0.0.1:11434");
        assert_eq!(cfg.llm_backend.model, "qwen2.5:3b");
    }

    #[test]
    fn llm_format_timeout_is_clamped_to_the_schema_range() {
        let low = Config::parse("[llm_format]\ntimeout_ms = 0\n").unwrap();
        let high = Config::parse("[llm_format]\ntimeout_ms = 999999\n").unwrap();
        assert_eq!(low.llm_format.timeout_ms(), 200);
        assert_eq!(high.llm_format.timeout_ms(), 10_000);
    }

    #[test]
    fn llm_format_max_dropped_words_is_clamped_to_the_schema_range() {
        let high = Config::parse("[llm_format]\nmax_dropped_words = 1000\n").unwrap();
        assert_eq!(high.llm_format.max_dropped_words(), 10);
        assert_eq!(Config::default().llm_format.max_dropped_words(), 1);
        assert!(!Config::default().llm_format.soft_fillers);
    }

    #[test]
    fn schema_defaults_match_code_defaults() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../config-schema.json")).unwrap();
        let defaults = toml::Value::try_from(Config::default()).unwrap();
        for section in ["llm_backend", "llm_format"] {
            let fields =
                schema["sections"].as_array().unwrap().iter().find(|s| s["id"] == section).unwrap()
                    ["fields"]
                    .as_array()
                    .unwrap();
            for field in fields {
                let key = field["id"].as_str().unwrap();
                let code = &defaults[section][key];
                let declared = &field["default"];
                let same = match code {
                    toml::Value::String(s) => declared.as_str() == Some(s.as_str()),
                    toml::Value::Integer(i) => declared.as_i64() == Some(*i),
                    toml::Value::Boolean(b) => declared.as_bool() == Some(*b),
                    _ => false,
                };
                assert!(same, "{section}.{key}: schema {declared} vs code {code}");
            }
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
}
