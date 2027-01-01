use anyhow::Result;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use tracing::{debug, error, info, warn};

mod app_profile;
pub mod audio_backend;
pub mod chat_server;
pub mod chunking;
pub mod command_mode;
mod context;
pub mod control;
pub mod control_ipc;
pub mod ctc_direct_engine;
pub mod ctc_engine;
pub mod ctc_features;
pub mod debug_audio;
mod editor_context;
pub mod engine;
mod engine_load;
pub mod hotword_trie;
mod idle_wait;
pub mod model_selector;
pub mod openai_engine;
pub mod openai_realtime_engine;
pub mod parakeet_engine;
pub mod platform;
pub mod post_processing;
pub mod recent_utterances;
mod resample;
mod session_media;
pub mod stream_engine;
pub mod user_dictionary;
pub mod vad;
mod window_detect;

pub use dictation_types::{GuiControl, GuiState, GuiStatus};

use audio_backend::{AudioBackend, AudioBackendConfig, BackendType};
use command_mode::{CapturedWindow, CommandFailure};
use context::{ContextBias, ContextGatherer, ContextSettings, ContextTarget, SourceSwitches};
use control::{
    relay_unheld, CommandQueue, Confirms, ControlContext, DaemonCommand, DaemonState, HoldTimer,
};
use dictation_config::{Config, DaemonConfig};
use editor_context::{EditorReader, EditorReading};
use engine_load::EngineLoad;
use idle_wait::{time_until_release, IdleEvent};
use model_selector::{EngineOptions, ModelSpec, Provider};
use post_processing::stages::{describe as describe_stages, resolve_stages};
use post_processing::{
    CredentialCache, LlmFormatContext, Pipeline, PipelinePass, SanitizationProcessor, Stage,
    StageContext, StageSwitches, TextProcessor, WordSubstitutionProcessor,
};
use recent_utterances::RecentUtterances;
use session_media::SessionMedia;
use stream_engine::{StreamingEngine, TranscriptEvent};
use user_dictionary::UserDictionary;

struct RecordingSession {
    command_selection: Option<String>,
    #[allow(dead_code)]
    start_time: Instant,
    engine: Arc<dyn StreamingEngine>,
    editor_reading: Option<EditorReading>,
}

fn confirms_session(session: Option<&RecordingSession>, confirm: DaemonCommand) -> bool {
    confirm.confirms_recording(session.is_some_and(|session| session.command_selection.is_some()))
}

fn context_target(
    command_selection: Option<&str>,
    window: Option<&platform::FocusTarget>,
) -> Option<ContextTarget> {
    if command_selection.is_some() {
        return None;
    }
    window.map(|window| ContextTarget {
        class: window.class().to_string(),
        title: window.title().to_string(),
        pid: window.pid(),
        area: window.area().map(str::to_string),
    })
}

trait EngineConfig {
    fn pipeline_for(&self, provider: Provider) -> Option<&str>;
    fn stage_switches(&self) -> StageSwitches;
    fn session_stages(&self, spec: &ModelSpec, engine: &dyn StreamingEngine) -> Vec<Stage>;
    fn final_stage_context(
        &self,
        user_dict: &Arc<UserDictionary>,
        word_sub: Option<WordSubstitutionProcessor>,
        llm_credentials: CredentialCache,
        category: window_detect::AppCategory,
    ) -> StageContext;
    fn engine_options(&self, user_dict: &UserDictionary, context: &ContextBias) -> EngineOptions;
    fn context_settings(&self) -> ContextSettings;
    fn vad_settings(&self, sample_rate: u32) -> vad::VadSettings;
    fn begin_session_vad(&self, detector: &vad::SharedVad) -> vad::SessionVad;
    fn incremental_finalize_obstacle(
        &self,
        provider: Provider,
        sample_rate: u32,
        session_vad: &vad::SessionVad,
    ) -> Option<String>;
    fn correction_settings(&self) -> platform::CorrectionSettings;
}

impl EngineConfig for Config {
    fn pipeline_for(&self, provider: Provider) -> Option<&str> {
        match provider {
            Provider::Parakeet => self.pipeline.parakeet.as_deref(),
            Provider::OpenAi => self.pipeline.openai.as_deref(),
        }
    }

    fn stage_switches(&self) -> StageSwitches {
        StageSwitches {
            acronyms: self.daemon.enable_acronyms,
            punctuation: self.daemon.enable_punctuation,
            word_substitution: self.daemon.enable_word_substitution,
            fuzzy_vocab: self.daemon.enable_fuzzy_vocab,
            grammar: self.daemon.enable_grammar,
            llm_format: self.llm_format.enabled,
        }
    }

    fn final_stage_context(
        &self,
        user_dict: &Arc<UserDictionary>,
        word_sub: Option<WordSubstitutionProcessor>,
        llm_credentials: CredentialCache,
        category: window_detect::AppCategory,
    ) -> StageContext {
        StageContext {
            user_dict: Some(Arc::clone(user_dict)),
            word_sub,
            llm: Some(self.llm_correction.clone()),
            llm_credentials,
            llm_format: Some(LlmFormatContext {
                config: self.llm_format.clone(),
                server: self.command_mode.clone(),
                category,
                overlay: None,
            }),
            context: ContextBias::default(),
        }
    }

    fn session_stages(&self, spec: &ModelSpec, engine: &dyn StreamingEngine) -> Vec<Stage> {
        resolve_stages(
            &engine.default_stages(),
            self.pipeline_for(spec.provider),
            self.stage_switches(),
        )
    }

    fn engine_options(&self, user_dict: &UserDictionary, context: &ContextBias) -> EngineOptions {
        EngineOptions {
            openai: openai_engine::options(&self.openai, &user_dict.app_words()),
            context: context.clone(),
        }
    }

    fn context_settings(&self) -> ContextSettings {
        let daemon = &self.daemon;
        ContextSettings {
            enabled: daemon.enable_context_biasing,
            sources: SourceSwitches {
                focused_field: daemon.context_focused_field,
                terminal_pane: daemon.context_terminal_pane,
                window_title: daemon.context_window_title,
            },
            max_words: daemon.context_max_words,
        }
    }

    fn vad_settings(&self, sample_rate: u32) -> vad::VadSettings {
        vad::VadSettings {
            silero_enabled: self.daemon.vad_enabled,
            silero_threshold: self.daemon.vad_threshold,
            silence_threshold_db: self.daemon.silence_threshold_db,
            sample_rate,
        }
    }

    fn begin_session_vad(&self, detector: &vad::SharedVad) -> vad::SessionVad {
        vad::SessionVad::begin(
            detector,
            self.daemon.silence_threshold_db,
            self.daemon.incremental_finalize,
        )
    }

    fn incremental_finalize_obstacle(
        &self,
        provider: Provider,
        sample_rate: u32,
        session_vad: &vad::SessionVad,
    ) -> Option<String> {
        if !self.daemon.incremental_finalize {
            return None;
        }
        let settings = self.vad_settings(sample_rate);
        if provider != Provider::Parakeet {
            Some(format!("the {} engine is not a local model", provider.key()))
        } else if !settings.silero_enabled {
            Some("vad_enabled is false".into())
        } else if !settings.silero_supports_sample_rate() {
            Some(format!("Silero does not support a sample rate of {sample_rate} Hz"))
        } else if session_vad.name() != vad::SILERO {
            Some("the Silero model is not loaded".into())
        } else {
            None
        }
    }

    fn correction_settings(&self) -> platform::CorrectionSettings {
        let daemon = &self.daemon;
        platform::CorrectionSettings {
            enabled: daemon.enable_correction_learning,
            monitor_duration_secs: daemon.correction_monitor_duration_secs,
            auto_promote_threshold: daemon.correction_auto_promote_threshold,
            max_age_days: daemon.correction_max_age_days,
            accessibility_bridge: daemon.enable_accessibility_bridge,
            wezterm_backend: daemon.correction_backend_wezterm,
        }
    }
}

async fn watch_dictionary_files(user_dict: Arc<UserDictionary>) -> Result<()> {
    let paths = user_dict.watch_paths();

    if paths.is_empty() {
        info!("No dictionary files to watch");
        return Ok(());
    }

    info!("Watching dictionary files: {:?}", paths);

    let (tx, mut rx) = mpsc::channel(100);

    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        if let Ok(event) = res {
            let _ = tx.blocking_send(event);
        }
    })?;

    for path in &paths {
        if path.exists() {
            watcher.watch(path, RecursiveMode::NonRecursive)?;
        } else if let Some(parent) = path.parent() {
            if parent.exists() {
                watcher.watch(parent, RecursiveMode::NonRecursive)?;
            }
        }
    }

    while let Some(event) = rx.recv().await {
        match event.kind {
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                for path in &paths {
                    if event.paths.iter().any(|p| p == path) {
                        info!("Dictionary file changed: {:?}, reloading...", path);
                        if let Err(e) = user_dict.reload_all() {
                            warn!("Failed to reload dictionaries: {}", e);
                        } else {
                            info!("Dictionaries reloaded successfully");
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}

async fn watch_substitution_file(word_sub: WordSubstitutionProcessor) -> Result<()> {
    let path = WordSubstitutionProcessor::watch_path();

    if path.as_os_str().is_empty() {
        info!("No substitution file path to watch");
        return Ok(());
    }

    info!("Watching substitution file: {:?}", path);

    let (tx, mut rx) = mpsc::channel(100);

    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        if let Ok(event) = res {
            let _ = tx.blocking_send(event);
        }
    })?;

    if path.exists() {
        watcher.watch(&path, RecursiveMode::NonRecursive)?;
    } else if let Some(parent) = path.parent() {
        if parent.exists() {
            watcher.watch(parent, RecursiveMode::NonRecursive)?;
        }
    }

    while let Some(event) = rx.recv().await {
        match event.kind {
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                if event.paths.iter().any(|p| p == &path) =>
            {
                info!("Substitution file changed: {:?}, reloading...", path);
                if let Err(e) = word_sub.reload() {
                    warn!("Failed to reload substitutions: {}", e);
                } else {
                    info!("Substitutions reloaded successfully");
                }
            }
            _ => {}
        }
    }

    Ok(())
}

pub struct HealthState {
    pub audio_healthy: AtomicBool,
    pub engine_healthy: AtomicBool,
    pub gui_healthy: AtomicBool,
    pub last_audio_timestamp_ms: AtomicU64,
    pub last_error: RwLock<Option<String>>,
}

impl HealthState {
    fn new() -> Self {
        Self {
            audio_healthy: AtomicBool::new(false),
            engine_healthy: AtomicBool::new(false),
            gui_healthy: AtomicBool::new(false),
            last_audio_timestamp_ms: AtomicU64::new(0),
            last_error: RwLock::new(None),
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.engine_healthy.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
struct DeviceManagerConfig {
    backend_type: BackendType,
    backend_config: AudioBackendConfig,
    idle_release_timeout_secs: u64,
}

struct DeviceManager {
    config: DeviceManagerConfig,
    backend: Option<Box<dyn AudioBackend>>,
    audio_tx: mpsc::UnboundedSender<Vec<i16>>,
    needs_recreate: Arc<std::sync::atomic::AtomicBool>,
    stopped_at: Option<Instant>,
}

impl DeviceManager {
    fn new(config: DeviceManagerConfig, audio_tx: mpsc::UnboundedSender<Vec<i16>>) -> Self {
        Self {
            config,
            backend: None,
            audio_tx,
            needs_recreate: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stopped_at: None,
        }
    }

    fn preload(&mut self) {
        info!("DeviceManager: Pre-creating audio backend ({:?})...", self.config.backend_type);
        match Self::create_backend(&self.config, self.audio_tx.clone()) {
            Ok(backend) => {
                self.backend = Some(backend);
                info!("Audio streams pre-loaded and ready (fast startup enabled)");
            }
            Err(e) => warn!(
                "Audio input is not ready yet, it will be opened when dictation starts: {:#}",
                e
            ),
        }
    }

    fn create_backend(
        config: &DeviceManagerConfig,
        tx: mpsc::UnboundedSender<Vec<i16>>,
    ) -> Result<Box<dyn AudioBackend>> {
        audio_backend::create_backend(config.backend_type, tx, &config.backend_config)
    }

    fn start(&mut self) -> Result<()> {
        const MAX_RETRIES: u32 = 3;
        const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

        if self.stopped_at.take().is_some() {
            debug!("DeviceManager: Cleared idle timer (restarting before timeout)");
        }

        self.needs_recreate.swap(false, std::sync::atomic::Ordering::SeqCst);

        if self.backend.is_none() {
            info!("DeviceManager: Creating audio backend...");

            let mut last_error = None;
            for attempt in 1..=MAX_RETRIES {
                match Self::create_backend(&self.config, self.audio_tx.clone()) {
                    Ok(backend) => {
                        self.backend = Some(backend);
                        info!("DeviceManager: Audio backend created");
                        break;
                    }
                    Err(e) if attempt < MAX_RETRIES => {
                        warn!(
                            "DeviceManager: Backend creation failed (attempt {}): {}, retrying...",
                            attempt, e
                        );
                        last_error = Some(e);
                        std::thread::sleep(RETRY_DELAY);
                    }
                    Err(e) => {
                        last_error = Some(e);
                    }
                }
            }

            if self.backend.is_none() {
                return Err(
                    last_error.unwrap_or_else(|| anyhow::anyhow!("Failed to create audio backend"))
                );
            }
        }

        if let Some(ref backend) = self.backend {
            backend.start()?;
        } else {
            return Err(anyhow::anyhow!("No audio backend available"));
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(ref backend) = self.backend {
            backend.stop()?;

            if backend.releases_on_stop() {
                let timeout_secs = self.config.idle_release_timeout_secs;
                if timeout_secs == 0 {
                    self.backend = None;
                    self.stopped_at = None;
                    info!("DeviceManager: Audio backend released immediately");
                } else {
                    self.stopped_at = Some(Instant::now());
                    info!(
                        "DeviceManager: Audio stopped, will release after {}s idle",
                        timeout_secs
                    );
                }
            } else {
                self.stopped_at = None;
                info!("DeviceManager: Audio stopped (backend kept open for sharing)");
            }
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        if let Some(ref backend) = self.backend {
            backend.flush()?;
        }
        Ok(())
    }

    fn time_until_release(&self) -> Option<Duration> {
        time_until_release(
            self.backend.is_some(),
            self.stopped_at.map(|stopped_at| stopped_at.elapsed()),
            Duration::from_secs(self.config.idle_release_timeout_secs),
        )
    }

    fn check_idle_timeout(&mut self) -> bool {
        let is_due = self.time_until_release() == Some(Duration::ZERO);
        if is_due {
            self.release();
            self.stopped_at = None;
        }
        is_due
    }

    fn release(&mut self) {
        if self.backend.take().is_some() {
            info!("DeviceManager: Audio backend released after idle timeout");
        }
    }

    fn set_device(&mut self, device_name: Option<String>) {
        info!(
            "DeviceManager: Switching device to {:?}",
            device_name.as_deref().unwrap_or("Default")
        );
        self.config.backend_config.device_name = device_name;
        self.backend.take();
        self.stopped_at = None;
    }

    fn spawn_device_watcher(&self) {
        let needs_recreate = Arc::clone(&self.needs_recreate);
        let Some(snd_path) = platform::audio_hotplug_dir() else {
            debug!("DeviceManager: no audio device directory to watch on this platform");
            return;
        };

        std::thread::spawn(move || {
            if !snd_path.exists() {
                warn!(
                    "DeviceManager: {} not found, device hotplug detection disabled",
                    snd_path.display()
                );
                return;
            }

            let flag = needs_recreate;
            let mut watcher = match notify::recommended_watcher(
                move |res: std::result::Result<Event, notify::Error>| {
                    if let Ok(event) = res {
                        match event.kind {
                            EventKind::Create(_) | EventKind::Remove(_) => {
                                info!("DeviceManager: Audio device change detected, will recreate on next start");
                                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            _ => {}
                        }
                    }
                },
            ) {
                Ok(w) => w,
                Err(e) => {
                    error!("DeviceManager: Failed to create watcher: {}", e);
                    return;
                }
            };

            if let Err(e) = watcher.watch(snd_path, RecursiveMode::NonRecursive) {
                error!("DeviceManager: Failed to watch {}: {}", snd_path.display(), e);
                return;
            }

            info!("DeviceManager: Watching {} for device changes", snd_path.display());

            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        });
    }
}

#[allow(dead_code)]
async fn drain_audio_channel(
    audio_rx: &Arc<Mutex<mpsc::UnboundedReceiver<Vec<i16>>>>,
    engine: &Arc<dyn StreamingEngine>,
    timeout_ms: u64,
) -> usize {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut drained = 0;

    loop {
        if tokio::time::Instant::now() >= deadline {
            break;
        }

        match tokio::time::timeout(Duration::from_millis(10), async {
            let mut rx = audio_rx.lock().await;
            rx.recv().await
        })
        .await
        {
            Ok(Some(samples)) => {
                if let Err(e) = engine.process_audio(&samples) {
                    error!("Processing error during drain: {}", e);
                }
                drained += 1;
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }

    debug!("Drained {} audio chunks from channel", drained);
    drained
}

async fn recv_final_transcript(rx: &mut stream_engine::EventStream) -> String {
    loop {
        match tokio::time::timeout(Duration::from_secs(60), rx.recv()).await {
            Ok(Some(TranscriptEvent::Final(text))) => return text,
            Ok(Some(TranscriptEvent::Partial(_))) => continue,
            Ok(Some(TranscriptEvent::Error(e))) => {
                error!("Final transcription error: {}", e);
                return String::new();
            }
            Ok(None) => {
                error!("Engine event stream closed before Final");
                return String::new();
            }
            Err(_) => {
                error!("Final transcription timed out");
                return String::new();
            }
        }
    }
}

struct ProcessingGuard {
    tx: broadcast::Sender<GuiControl>,
    armed: bool,
}

impl ProcessingGuard {
    fn new(tx: broadcast::Sender<GuiControl>) -> Self {
        Self { tx, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessingGuard {
    fn drop(&mut self) {
        if self.armed {
            warn!("Processing path exited before clearing GUI state; forcing SetHidden");
            let _ = self.tx.send(GuiControl::SetHidden);
        }
    }
}

type LoadedVad = tokio::sync::oneshot::Receiver<Box<dyn vad::VoiceActivityDetector>>;

fn spawn_silero_load(settings: vad::VadSettings) -> Option<LoadedVad> {
    if !settings.silero_enabled {
        info!(
            "VAD: {} at {:.1} dB (Silero disabled)",
            vad::DB_THRESHOLD,
            settings.silence_threshold_db
        );
        return None;
    }
    let (loaded_tx, loaded_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let detector = vad::create_vad(&settings);
        if detector.name() == vad::SILERO {
            info!("VAD: {} (speech probability above {})", vad::SILERO, settings.silero_threshold);
        } else {
            warn!(
                "VAD: {} at {:.1} dB (Silero is enabled but unavailable)",
                detector.name(),
                settings.silence_threshold_db
            );
        }
        let _ = loaded_tx.send(detector);
    });
    Some(loaded_rx)
}

fn take_loaded_vad(loading: &mut Option<LoadedVad>) -> Option<Box<dyn vad::VoiceActivityDetector>> {
    use tokio::sync::oneshot::error::TryRecvError;
    match loading.as_mut()?.try_recv() {
        Ok(detector) => {
            *loading = None;
            Some(detector)
        }
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Closed) => {
            *loading = None;
            None
        }
    }
}

pub fn vad_report() -> vad::VadReport {
    let config = Config::load().unwrap_or_default();
    let sample_rate = config.daemon.sample_rate.parse().unwrap_or(16000);
    vad::VadReport::inspect(config.vad_settings(sample_rate))
}

pub fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    platform::run_daemon(daemon)
}

fn report_llm_format(config: &Config) {
    match chat_server::ChatServer::resolve(&config.command_mode) {
        Ok(server) => info!(
            "llm_format is on (model {}, {} ms timeout, skipping '{}')",
            server.model,
            config.llm_format.timeout_ms(),
            config.llm_format.skip_categories
        ),
        Err(missing) => warn!("llm_format is enabled but will not run, because it needs {missing}"),
    }
    for name in post_processing::unknown_skip_categories(&config.llm_format) {
        warn!(
            "[llm_format] skip_categories names '{}', which is not one of {}",
            name,
            window_detect::AppCategory::ALL.map(|category| category.name()).join(", ")
        );
    }
}

async fn run_final_pipeline(pipeline: Pipeline, transcript: &str) -> String {
    let text = transcript.to_string();
    let processed = tokio::task::spawn_blocking(move || pipeline.process(&text)).await;
    processed.map_err(anyhow::Error::from).and_then(|result| result).unwrap_or_else(|e| {
        warn!("Post-processing failed, so the raw transcript is used: {e:#}");
        transcript.to_string()
    })
}

async fn daemon() -> Result<()> {
    info!("Starting Parakeet dictation engine");

    let config = Config::load().unwrap_or_else(|e| {
        warn!("{e}, using defaults");
        Config::default()
    });
    let app_styles = app_profile::AppStyles::from_config(&config.app_styles);

    let sample_rate: u32 = config.daemon.sample_rate.parse().unwrap_or_else(|_| {
        warn!("Invalid sample_rate '{}', defaulting to 16000", config.daemon.sample_rate);
        16000
    });

    info!(
        "Config loaded: audio_device={}, sample_rate={}",
        config.daemon.audio_device, sample_rate
    );
    if config.llm_format.enabled {
        report_llm_format(&config);
    }

    let user_dict = Arc::new(UserDictionary::new().unwrap_or_else(|e| {
        warn!("Failed to initialize user dictionary: {}, spell checking will use defaults only", e);
        UserDictionary::empty()
    }));
    info!("User dictionary initialized");

    let user_dict_watcher = Arc::clone(&user_dict);
    tokio::spawn(async move {
        if let Err(e) = watch_dictionary_files(user_dict_watcher).await {
            error!("Dictionary file watcher error: {}", e);
        }
    });

    let word_sub = if config.daemon.enable_word_substitution {
        match WordSubstitutionProcessor::new(Some(Arc::clone(&user_dict))) {
            Ok(ws) => {
                info!("Word substitution processor initialized");
                Some(ws)
            }
            Err(e) => {
                warn!("Failed to initialize word substitution processor: {}, disabled", e);
                None
            }
        }
    } else {
        None
    };

    if let Some(ref ws) = word_sub {
        let ws_watcher = ws.clone();
        tokio::spawn(async move {
            if let Err(e) = watch_substitution_file(ws_watcher).await {
                error!("Substitution file watcher error: {}", e);
            }
        });
    }

    let mut corrections = platform::CorrectionLearning::start(&config.correction_settings()).await;

    let model_spec = ModelSpec::parse(&config.daemon.model)
        .map_err(|e| anyhow::anyhow!("Invalid model '{}': {}", config.daemon.model, e))?;

    info!("Model: {}", model_spec);

    if let Some(problem) = model_spec.unavailable_reason() {
        error!("Dictation is unavailable until this is fixed: {}", problem);
    }

    let health_state = Arc::new(HealthState::new());

    let context_bias = ContextBias::default();
    let context_settings = config.context_settings();
    let context_gatherer = ContextGatherer::new(context_bias.clone(), context_settings);
    context_gatherer.warm();
    if context_gatherer.is_active() {
        info!("Context biasing on (up to {} words per recording)", config.daemon.context_max_words);
    } else if context_settings.enabled {
        let reason = if context_settings.max_words == 0 {
            "context_max_words is 0"
        } else {
            "no context source is available"
        };
        info!("Context biasing is enabled but stays off: {reason}");
    }
    let editor_reader = EditorReader::new(
        config.app_styles.editor_context,
        config.app_styles.editor_window_picture,
    );
    let mut context_gathering: Option<tokio::task::JoinHandle<()>> = None;

    let mut recent = RecentUtterances::new(config.daemon.recent_utterances);
    if recent.keeps_audio() {
        info!(
            "Keeping the last {} utterances in memory for retry",
            config.daemon.recent_utterances
        );
    }

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            if let Err(e) = platform::notify_watchdog() {
                debug!("Failed to send watchdog keepalive: {}", e);
            }
        }
    });

    let (audio_tx, audio_rx) = mpsc::unbounded_channel::<Vec<i16>>();
    let audio_rx_shared = Arc::new(tokio::sync::Mutex::new(audio_rx));

    let (gui_control_tx, _) = broadcast::channel::<GuiControl>(100);
    let (spectrum_tx, _) = broadcast::channel::<Vec<f32>>(50);
    let (gui_status_tx, mut gui_status_rx) = mpsc::channel::<GuiStatus>(10);

    let audio_device_name =
        if config.daemon.audio_device.is_empty() || config.daemon.audio_device == "default" {
            None
        } else {
            Some(config.daemon.audio_device.clone())
        };

    let backend_type = BackendType::from_str(&config.daemon.audio_backend).unwrap_or_else(|| {
        warn!("Unknown audio backend '{}', using auto", config.daemon.audio_backend);
        BackendType::Auto
    });

    info!("Creating DeviceManager with pre-loaded audio backend...");
    let device_manager_config = DeviceManagerConfig {
        backend_type,
        backend_config: AudioBackendConfig { device_name: audio_device_name.clone(), sample_rate },
        idle_release_timeout_secs: config.daemon.idle_release_timeout_secs,
    };
    let mut device_manager = DeviceManager::new(device_manager_config, audio_tx);
    device_manager.spawn_device_watcher();

    info!("Spawning integrated GUI...");
    let overlay = platform::spawn_overlay(
        gui_control_tx.clone(),
        spectrum_tx.clone(),
        gui_status_tx,
        slint_gui::AppearancePreference::from_config(&config.appearance),
    );

    let gui_init_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut gui_available = false;
    let mut channel_open = overlay;
    if channel_open {
        info!("Waiting for GUI to initialize...");
    } else {
        debug!("No overlay on this platform");
    }
    while channel_open {
        match tokio::time::timeout_at(gui_init_deadline, gui_status_rx.recv()).await {
            Ok(Some(GuiStatus::Ready)) => {
                info!("GUI ready");
                gui_available = true;
                break;
            }
            Ok(Some(GuiStatus::Error(e))) => {
                warn!("GUI initialization error (may retry): {}", e);
            }
            Ok(Some(GuiStatus::TransitionComplete { .. })) => {}
            Ok(Some(GuiStatus::ShuttingDown)) => {
                warn!("GUI is shutting down during init, continuing without GUI");
                break;
            }
            Ok(None) => {
                warn!("GUI status channel closed, continuing without GUI");
                channel_open = false;
            }
            Err(_) => {
                warn!("GUI not ready within 15 seconds; continuing startup");
                warn!("The GUI keeps retrying in the background and will attach when ready");
                info!("You can still use voice-dictation start/stop/confirm commands normally");
                break;
            }
        }
    }

    health_state.gui_healthy.store(gui_available, Ordering::Relaxed);

    if overlay && !gui_available {
        info!("Running without visual overlay until the GUI reports ready");
    }

    if channel_open {
        let gui_health = Arc::clone(&health_state);
        tokio::spawn(async move {
            while let Some(status) = gui_status_rx.recv().await {
                match status {
                    GuiStatus::Ready => {
                        info!("GUI reported ready");
                        gui_health.gui_healthy.store(true, Ordering::Relaxed);
                    }
                    GuiStatus::Error(e) => {
                        warn!("GUI reported error: {}", e);
                        gui_health.gui_healthy.store(false, Ordering::Relaxed);
                    }
                    GuiStatus::ShuttingDown => {
                        info!("GUI shutting down");
                        gui_health.gui_healthy.store(false, Ordering::Relaxed);
                    }
                    GuiStatus::TransitionComplete { .. } => {}
                }
            }
        });
    }

    let mut preview_engine: Option<Arc<dyn StreamingEngine>> =
        if model_spec.unavailable_reason().is_none() {
            match model_spec.create_streaming_engine(
                sample_rate,
                &config.engine_options(&user_dict, &context_bias),
            ) {
                Ok(engine) => {
                    info!(
                        "Post-processing stages for {}: {}",
                        model_spec,
                        describe_stages(&config.session_stages(&model_spec, engine.as_ref()))
                    );
                    info!("Engine {} loaded and ready", model_spec);
                    health_state.engine_healthy.store(true, Ordering::Relaxed);
                    Some(engine)
                }
                Err(e) => {
                    error!("Failed to load engine {}: {:#}", model_spec, e);
                    None
                }
            }
        } else {
            None
        };
    let mut engine_stopped_at: Option<Instant> = None;
    let mut engine_load = EngineLoad::default();

    let (state_tx, state_rx) = tokio::sync::watch::channel(DaemonState::Idle);
    let (command_tx, command_rx) = mpsc::channel::<DaemonCommand>(10);
    let mut commands = CommandQueue::new(command_rx);
    let hold = Arc::new(HoldTimer::new(Duration::from_millis(config.daemon.min_hold_ms)));

    let _control_server = platform::serve_control(ControlContext {
        commands: command_tx.clone(),
        stops: tokio::sync::watch::channel(()).0,
        state: state_rx,
        health: Arc::clone(&health_state),
        missing_permissions: platform::missing_permissions,
        model_problem: {
            let spec = model_spec.clone();
            Arc::new(move || spec.unavailable_reason())
        },
        command_mode: control::CommandModeHooks {
            problem: {
                let config = config.clone();
                Arc::new(move || command_mode::problem(&config))
            },
            window_problem: Arc::new(|| {
                Box::pin(async {
                    match platform::FocusTarget::capture().await {
                        Some(_) => None,
                        None => {
                            notify_in_background(command_mode::NO_WINDOW);
                            Some(command_mode::NO_WINDOW.into())
                        }
                    }
                })
            }),
            read_selection: Arc::new(|| Box::pin(platform::read_primary_selection())),
            max_selection_chars: config.command_mode.max_selection_chars,
        },
        hold: Arc::clone(&hold),
    })
    .await?;

    for permission in platform::request_permissions() {
        error!("{}", permission);
    }

    device_manager.preload();

    let in_command_session = Arc::new(AtomicBool::new(false));
    let (tray_command_tx, tray_command_rx) = mpsc::channel::<DaemonCommand>(10);
    let _tray_relay = relay_unheld(hold, tray_command_rx, command_tx.clone());
    let _tray_handle = platform::spawn_tray(
        state_tx.subscribe(),
        Arc::clone(&in_command_session),
        tray_command_tx,
        backend_type,
        audio_device_name.clone(),
    );

    info!("Daemon initialized - entering idle state (GUI hidden)");

    if let Err(e) = platform::notify_ready() {
        warn!("Failed to notify service manager (Ready): {}", e);
    }

    let vad_settings = config.vad_settings(sample_rate);
    let silence_threshold_db = vad_settings.silence_threshold_db;
    let vad = vad_settings.shared_fallback();
    let mut silero_loading = spawn_silero_load(vad_settings);

    let mut daemon_state = DaemonState::Idle;
    let mut session: Option<RecordingSession> = None;
    let mut audio_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut preview_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut media = SessionMedia::new(
        platform::pause_media_if_playing,
        platform::resume_media,
        Duration::from_millis(config.daemon.media_resume_delay_ms),
    );
    let mut _idle_inhibit: Option<tokio::task::JoinHandle<Option<platform::IdleInhibitor>>> = None;
    let mut focus_target: Option<platform::FocusTarget> = None;
    let mut session_profile = app_styles.profile(None);
    let aws_credentials = CredentialCache::default();
    let mut restart_requested = false;
    let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(CaptureEnd::Running);

    let _audio_health_timeout = Duration::from_secs(3);

    loop {
        match daemon_state {
            DaemonState::Idle => {
                if device_manager.check_idle_timeout() {
                    debug!("Idle timeout expired, mic released");
                }

                let mut engine_release = time_until_release(
                    preview_engine.is_some(),
                    engine_stopped_at.map(|stopped_at| stopped_at.elapsed()),
                    Duration::from_secs(config.daemon.engine_idle_timeout_secs),
                );
                if engine_release == Some(Duration::ZERO) {
                    info!("Engine idle timeout expired, releasing ORT sessions to free memory");
                    preview_engine = None;
                    engine_stopped_at = None;
                    engine_release = None;
                    health_state.engine_healthy.store(false, Ordering::Relaxed);
                }

                let next_release = [device_manager.time_until_release(), engine_release]
                    .into_iter()
                    .flatten()
                    .min();
                match idle_wait::next_event(&mut commands, &mut engine_load, next_release).await {
                    IdleEvent::EngineLoaded(Ok(engine)) => {
                        info!("Engine {} finished loading after a cancelled start", model_spec);
                        preview_engine = Some(engine);
                        engine_stopped_at = Some(Instant::now());
                        health_state.engine_healthy.store(true, Ordering::Relaxed);
                    }
                    IdleEvent::EngineLoaded(Err(e)) => {
                        error!("Engine {} failed to load: {:#}", model_spec, e);
                    }
                    IdleEvent::ReleaseDue => {}
                    IdleEvent::Command(Some(cmd)) => match cmd {
                        start @ (DaemonCommand::StartRecording
                        | DaemonCommand::StartHeld(_)
                        | DaemonCommand::StartCommand { .. }) => {
                            let (press, command_selection, start_reply) = match start {
                                DaemonCommand::StartCommand { selection, reply } => {
                                    (None, Some(selection.into_text()), Some(reply))
                                }
                                DaemonCommand::StartHeld(press) => (Some(press), None, None),
                                _ => (None, None, None),
                            };
                            info!(
                                "Received {} command",
                                if command_selection.is_some() {
                                    "StartCommand"
                                } else {
                                    "StartRecording"
                                }
                            );

                            {
                                let mut rx = audio_rx_shared.lock().await;
                                let mut drained = 0;
                                while rx.try_recv().is_ok() {
                                    drained += 1;
                                }
                                if drained > 0 {
                                    info!("Drained {} stale audio chunks from channel", drained);
                                }
                            }

                            if let Err(e) = device_manager.start() {
                                error!("Cannot start recording, audio capture failed: {:#}", e);
                                if let Some(reply) = start_reply {
                                    reply.send(Err(format!("audio capture failed: {e:#}")));
                                }
                                continue;
                            }
                            info!("Audio capture started (pre-loaded streams)");
                            health_state.audio_healthy.store(true, Ordering::Relaxed);
                            in_command_session.store(command_selection.is_some(), Ordering::SeqCst);
                            let _ = gui_control_tx.send(GuiControl::SetListening);
                            if let Some(selection) = &command_selection {
                                let _ = gui_control_tx.send(GuiControl::UpdateTranscription {
                                    text: command_mode::selection_preview(selection),
                                    is_final: false,
                                });
                            }

                            let prepared = commands
                                .begin_session(&state_tx, press, start_reply, async {
                                    let target = platform::FocusTarget::capture().await;
                                    let engine = match &preview_engine {
                                        Some(engine) => Arc::clone(engine),
                                        None => engine_load
                                            .finish(|| {
                                                load_engine(
                                                    model_spec.clone(),
                                                    sample_rate,
                                                    config
                                                        .engine_options(&user_dict, &context_bias),
                                                )
                                            })
                                            .await
                                            .map_err(|e| {
                                                e.context(format!(
                                                    "engine {model_spec} failed to load"
                                                ))
                                            })?,
                                    };
                                    Ok((target, engine))
                                })
                                .await;
                            let Some((target, engine)) = prepared else {
                                let _ = device_manager.stop();
                                let _ = device_manager.flush();
                                let _ = gui_control_tx.send(GuiControl::SetHidden);
                                continue;
                            };
                            focus_target = target;
                            context_gathering = context_gatherer.start(context_target(
                                command_selection.as_deref(),
                                focus_target.as_ref(),
                            ));
                            let focus_class = focus_target.as_ref().map(|t| t.class());
                            session_profile = app_styles.profile(focus_class);
                            info!(
                                "Session profile: class={} category={} style={}",
                                focus_class.unwrap_or("unknown"),
                                session_profile.category.name(),
                                session_profile.style.name()
                            );
                            let editor_reading = editor_reader.start(
                                session_profile.category,
                                context_target(command_selection.as_deref(), focus_target.as_ref()),
                            );
                            preview_engine = Some(Arc::clone(&engine));
                            health_state.engine_healthy.store(true, Ordering::Relaxed);
                            engine_stopped_at = None;

                            media.session_started();

                            _idle_inhibit = Some(tokio::spawn(async {
                                platform::inhibit_idle("Active voice dictation session")
                                    .await
                                    .inspect_err(|e| warn!("Failed to acquire idle inhibit: {}", e))
                                    .ok()
                            }));

                            engine.reset();
                            let session_engine = engine;

                            let shows_transcript = command_selection.is_none();
                            session = Some(RecordingSession {
                                command_selection,
                                start_time: Instant::now(),
                                engine: Arc::clone(&session_engine),
                                editor_reading,
                            });

                            let _ = cancel_tx.send(CaptureEnd::Running);

                            let audio_notify = Arc::new(tokio::sync::Notify::new());

                            let engine_clone = Arc::clone(&session_engine);
                            let spectrum_tx_clone = spectrum_tx.clone();
                            let audio_rx_clone = Arc::clone(&audio_rx_shared);
                            let mut cancel_rx = cancel_tx.subscribe();
                            let trailing_buffer_ms = config.daemon.trailing_buffer_ms;
                            let health_clone = Arc::clone(&health_state);
                            let audio_notify_tx = Arc::clone(&audio_notify);
                            if let Some(loaded) = take_loaded_vad(&mut silero_loading) {
                                *vad.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                    loaded;
                            }
                            let mut session_vad = config.begin_session_vad(&vad);
                            let mut audible_gate = vad::AudibleGate::new(silence_threshold_db);
                            if let Some(obstacle) = config.incremental_finalize_obstacle(
                                model_spec.provider,
                                sample_rate,
                                &session_vad,
                            ) {
                                warn!("incremental_finalize is on but cannot work, so the whole recording is transcribed at the end: {obstacle}");
                            }
                            info!(
                                "Session VAD: {} (audio is kept from the first buffer above {:.1} dB)",
                                session_vad.name(),
                                silence_threshold_db
                            );
                            audio_task = Some(tokio::spawn(async move {
                                let mut buffer = Vec::new();
                                let trailing_duration = Duration::from_millis(trailing_buffer_ms);
                                let mut trailing_deadline: Option<tokio::time::Instant> = None;

                                loop {
                                    if let Some(deadline) = trailing_deadline {
                                        if tokio::time::Instant::now() >= deadline {
                                            debug!("Audio task: trailing capture complete");
                                            break;
                                        }
                                    }

                                    tokio::select! {
                                        biased;
                                        _ = cancel_rx.changed() => {
                                            let end = *cancel_rx.borrow();
                                            match end {
                                                CaptureEnd::Running => {}
                                                CaptureEnd::Discard => {
                                                    debug!("Audio task: session discarded, skipping trailing capture");
                                                    break;
                                                }
                                                CaptureEnd::Finish if trailing_deadline.is_none() => {
                                                    debug!("Audio task: cancellation received, starting trailing capture");
                                                    trailing_deadline = Some(tokio::time::Instant::now() + trailing_duration);
                                                }
                                                CaptureEnd::Finish => {}
                                            }
                                        }
                                        samples = async {
                                            let mut rx = audio_rx_clone.lock().await;
                                            rx.recv().await
                                        } => {
                                            match samples {
                                                Some(samples) => {
                                                    let now_ms = std::time::SystemTime::now()
                                                        .duration_since(std::time::UNIX_EPOCH)
                                                        .unwrap_or_default()
                                                        .as_millis() as u64;
                                                    health_clone.last_audio_timestamp_ms.store(now_ms, Ordering::Relaxed);
                                                    health_clone.audio_healthy.store(true, Ordering::Relaxed);

                                                    let samples_f32: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
                                                    buffer.extend_from_slice(&samples_f32);

                                                    while buffer.len() >= 512 {
                                                        let chunk: Vec<f32> = buffer.drain(..512).collect();
                                                        let _ = spectrum_tx_clone.send(chunk);
                                                    }

                                                    let verdict = session_vad.observe(&samples);
                                                    if let Some(audio) = audible_gate.admit(samples) {
                                                        if let Err(e) = engine_clone.process_audio_with_vad(&audio, verdict) {
                                                            error!("Processing error: {}", e);
                                                        }
                                                    }
                                                    audio_notify_tx.notify_one();
                                                }
                                                None => break,
                                            }
                                        }
                                        _ = tokio::time::sleep(Duration::from_millis(10)), if trailing_deadline.is_some() => {}
                                    }
                                }
                                info!("Session audio ({})", session_vad.summary(sample_rate));
                                debug!("Audio task: exiting gracefully");
                            }));

                            let mut event_rx = session_engine.subscribe();
                            let gui_control_tx_preview = gui_control_tx.clone();
                            let preview_stages = session_profile.style.restrict(
                                &config.session_stages(&model_spec, session_engine.as_ref()),
                            );
                            let preview_ctx = StageContext {
                                user_dict: Some(Arc::clone(&user_dict)),
                                word_sub: word_sub.clone(),
                                context: context_bias.clone(),
                                ..StageContext::default()
                            };
                            let mut cancel_rx_preview = cancel_tx.subscribe();
                            preview_task = Some(tokio::spawn(async move {
                                let pipeline = Pipeline::from_stages(
                                    &preview_stages,
                                    &preview_ctx,
                                    PipelinePass::Preview,
                                );

                                let mut last_text = String::new();
                                let mut last_text_change = Instant::now();
                                const TEXT_SETTLED_THRESHOLD_MS: u64 = 300;
                                let mut settle_tick =
                                    tokio::time::interval(Duration::from_millis(200));

                                loop {
                                    tokio::select! {
                                        biased;
                                        _ = cancel_rx_preview.changed() => {
                                            if *cancel_rx_preview.borrow() != CaptureEnd::Running {
                                                debug!("Preview task: cancellation received");
                                                break;
                                            }
                                        }
                                        ev = event_rx.recv() => {
                                            match ev {
                                                Some(TranscriptEvent::Partial(text_raw)) => {
                                                    debug!("preview: received partial ({} chars), forwarding UpdateTranscription", text_raw.chars().count());
                                                    let text_processed = match pipeline.process(&text_raw) {
                                                        Ok(processed) => processed,
                                                        Err(e) => {
                                                            error!("Preview post-processing error: {}", e);
                                                            text_raw.clone()
                                                        }
                                                    };

                                                    if !pipeline.is_empty() && text_raw != text_processed {
                                                        debug!("[Preview] {} raw chars -> {} processed chars", text_raw.chars().count(), text_processed.chars().count());
                                                    }

                                                    if text_processed != last_text {
                                                        last_text = text_processed.clone();
                                                        last_text_change = Instant::now();
                                                    }

                                                    let text_settled = last_text_change.elapsed().as_millis() >= TEXT_SETTLED_THRESHOLD_MS as u128;
                                                    let is_speaking = !text_processed.is_empty() && !text_settled;

                                                    if shows_transcript {
                                                        let _ = gui_control_tx_preview.send(GuiControl::UpdateTranscription {
                                                            text: text_processed,
                                                            is_final: false,
                                                        });
                                                    }
                                                    let _ = gui_control_tx_preview.send(GuiControl::UpdateVadState {
                                                        is_speaking,
                                                        text_settled,
                                                    });
                                                }
                                                Some(TranscriptEvent::Final(_)) => {}
                                                Some(TranscriptEvent::Error(e)) => {
                                                    error!("Preview: engine error: {}", e);
                                                }
                                                None => {
                                                    debug!("Preview task: event stream closed");
                                                    break;
                                                }
                                            }
                                        }
                                        _ = settle_tick.tick() => {
                                            let text_settled = last_text_change.elapsed().as_millis() >= TEXT_SETTLED_THRESHOLD_MS as u128;
                                            let is_speaking = !last_text.is_empty() && !text_settled;
                                            let _ = gui_control_tx_preview.send(GuiControl::UpdateVadState {
                                                is_speaking,
                                                text_settled,
                                            });
                                        }
                                    }
                                }
                                debug!("Preview task: exiting gracefully");
                            }));

                            daemon_state = DaemonState::Recording;
                            info!("Entered Recording state");
                        }
                        DaemonCommand::SwitchDevice(name) => {
                            info!(
                                "Switching audio device to {:?}",
                                name.as_deref().unwrap_or("Default")
                            );
                            device_manager.set_device(name);
                        }
                        DaemonCommand::Shutdown => {
                            info!("Received Shutdown command");
                            let _ = gui_control_tx.send(GuiControl::Exit);
                            break;
                        }
                        DaemonCommand::Restart => {
                            info!("Received Restart command");
                            restart_requested = true;
                            break;
                        }
                        DaemonCommand::SnapshotCorrection => corrections.snapshot(),
                        DaemonCommand::Retry { retranscribe, model, back, reply } => {
                            info!(
                                "Received Retry command (retranscribe={}, model={:?}, back={})",
                                retranscribe, model, back
                            );
                            in_command_session.store(false, Ordering::SeqCst);
                            let _ = state_tx.send(DaemonState::Processing);
                            if retranscribe {
                                if let Some(Ok(engine)) = engine_load.finish_running().await {
                                    preview_engine = Some(engine);
                                }
                            }
                            let corrections = &mut corrections;
                            let target = platform::FocusTarget::capture().await;
                            let profile = app_styles.profile(target.as_ref().map(|t| t.class()));
                            let result = retry_last(
                                RetryRequest {
                                    retranscribe,
                                    model: model.as_deref(),
                                    back: back as usize,
                                },
                                &mut RetryContext {
                                    recent: &mut recent,
                                    config: &config,
                                    model_spec: &model_spec,
                                    daemon_engine: &mut preview_engine,
                                    unavailable: ModelSpec::unavailable_reason,
                                    stage_ctx: config
                                        .final_stage_context(
                                            &user_dict,
                                            word_sub.clone(),
                                            aws_credentials.clone(),
                                            profile.category,
                                        )
                                        .showing_formatting_on(&gui_control_tx),
                                    gui_control_tx: &gui_control_tx,
                                },
                                |spec, rate| {
                                    load_engine(
                                        spec,
                                        rate,
                                        config.engine_options(&user_dict, &context_bias),
                                    )
                                },
                                |text| {
                                    type_retried_text(
                                        text,
                                        target.as_ref(),
                                        &profile,
                                        &config.daemon,
                                        &gui_control_tx,
                                        corrections,
                                    )
                                },
                            )
                            .await;
                            if retranscribe && preview_engine.is_some() {
                                health_state.engine_healthy.store(true, Ordering::Relaxed);
                                engine_stopped_at = Some(Instant::now());
                            }
                            let _ = state_tx.send(DaemonState::Idle);
                            match result {
                                Ok(typed) => {
                                    info!("Retry typed {} chars", typed.len());
                                    reply.send(Ok(typed));
                                }
                                Err(e) => {
                                    warn!("Retry failed: {:#}", e);
                                    reply.send(Err(format!("{:#}", e)));
                                }
                            }
                        }
                        DaemonCommand::StopRecording => {
                            debug!("Ignoring StopRecording in Idle state (nothing is recording)");
                        }
                        DaemonCommand::Confirm => {
                            debug!("Ignoring Confirm in Idle state (no recording was queued)");
                        }
                        _ => {
                            warn!("Ignoring unexpected command in Idle state");
                        }
                    },
                    IdleEvent::Command(None) => {
                        error!("Control command channel closed");
                        break;
                    }
                }
            }

            DaemonState::Recording => {
                if let Some(ref task) = audio_task {
                    if task.is_finished() {
                        error!("Audio task died unexpectedly - recovering to Idle");
                        health_state.audio_healthy.store(false, Ordering::Relaxed);
                        *health_state.last_error.write().await =
                            Some("Audio task crashed during recording".to_string());

                        abandon_session(
                            &mut session,
                            &cancel_tx,
                            [&mut audio_task, &mut preview_task],
                        )
                        .await;
                        let _ = device_manager.stop();
                        let _ = gui_control_tx.send(GuiControl::SetHidden);
                        context_gatherer.end(context_gathering.take());
                        media.session_ended();
                        _idle_inhibit = None;
                        engine_stopped_at = Some(Instant::now());
                        daemon_state = DaemonState::Idle;
                        let _ = state_tx.send(daemon_state);
                        info!("Recovered to Idle state after audio task crash");
                        continue;
                    }
                }

                match tokio::time::timeout(Duration::from_millis(100), commands.recv()).await {
                    Ok(Some(cmd)) => match cmd {
                        confirm @ (DaemonCommand::Confirm | DaemonCommand::ConfirmCommand(_)) => {
                            info!("Received Confirm command");
                            if confirms_session(session.as_ref(), confirm) {
                                daemon_state = DaemonState::Processing;
                                let _ = state_tx.send(daemon_state);
                            }
                        }
                        DaemonCommand::StopRecording => {
                            info!("Received StopRecording (cancel)");

                            let _ = device_manager.stop();

                            let _ = device_manager.flush();

                            abandon_session(
                                &mut session,
                                &cancel_tx,
                                [&mut audio_task, &mut preview_task],
                            )
                            .await;

                            let _ = gui_control_tx.send(GuiControl::SetHidden);
                            media.session_ended();

                            context_gatherer.end(context_gathering.take());
                            _idle_inhibit = None;
                            engine_stopped_at = Some(Instant::now());
                            daemon_state = DaemonState::Idle;
                            let _ = state_tx.send(daemon_state);
                            info!("Returned to Idle state");
                        }
                        DaemonCommand::Shutdown => {
                            info!("Shutdown during recording");
                            context_gatherer.end(context_gathering.take());

                            let _ = device_manager.stop();
                            let _ = device_manager.flush();
                            let _ = cancel_tx.send(CaptureEnd::Discard);

                            if let Some(task) = audio_task.take() {
                                let _ = task.await;
                            }
                            if let Some(task) = preview_task.take() {
                                let _ = task.await;
                            }

                            let _ = gui_control_tx.send(GuiControl::Exit);
                            break;
                        }
                        DaemonCommand::Restart => {
                            info!("Restart during recording");
                            restart_requested = true;
                            context_gatherer.end(context_gathering.take());

                            let _ = device_manager.stop();
                            let _ = device_manager.flush();
                            let _ = cancel_tx.send(CaptureEnd::Discard);

                            if let Some(task) = audio_task.take() {
                                let _ = task.await;
                            }
                            if let Some(task) = preview_task.take() {
                                let _ = task.await;
                            }
                            break;
                        }
                        DaemonCommand::SwitchDevice(name) => {
                            warn!("Device switch to {:?} requested during recording, will apply on next session",
                                  name.as_deref().unwrap_or("Default"));
                            device_manager.set_device(name);
                        }
                        _ => {
                            warn!("Ignoring unexpected command in Recording state");
                        }
                    },
                    Ok(None) => {
                        error!("Control command channel closed");
                        break;
                    }
                    Err(_) => {}
                }
            }

            DaemonState::Processing => {
                info!("Entering Processing state");

                media.session_ended();

                let _ = gui_control_tx.send(GuiControl::SetTranscribing);

                let mut processing_guard = ProcessingGuard::new(gui_control_tx.clone());

                let _ = device_manager.stop();

                let _ = device_manager.flush();

                let _ = cancel_tx.send(CaptureEnd::Finish);

                if let Some(task) = audio_task.take() {
                    let _ = task.await;
                }
                if let Some(task) = preview_task.take() {
                    let _ = task.await;
                }

                let session_engine = session
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("No active session in Processing state"))?
                    .engine
                    .clone();

                ContextGatherer::settle(context_gathering.take()).await;

                let captured = session_engine.get_audio_buffer();
                let audio_buffer_len = captured.len();
                info!("Audio buffer contains {} samples", audio_buffer_len);

                let command_selection =
                    session.as_mut().and_then(|session| session.command_selection.take());
                if let (true, Some(selection)) = (audio_buffer_len > 0, command_selection) {
                    let mut final_rx = session_engine.subscribe();
                    session_engine.finish();
                    let applied = run_command_session(
                        &mut commands,
                        recv_final_transcript(&mut final_rx),
                        |instruction, stop| {
                            apply_command(
                                &config,
                                &aws_credentials,
                                selection,
                                instruction,
                                focus_target.as_ref(),
                                stop,
                                |piece| async move {
                                    platform::type_text_with_progress(&piece, 0, |_, _| {}).await
                                },
                                &gui_control_tx,
                            )
                        },
                    )
                    .await;
                    session_engine.reset();
                    match applied {
                        Ok(()) => {}
                        Err(e @ CommandFailure::Cancelled { .. }) => warn!("{}", e),
                        Err(e) => error!("{}", e),
                    }
                    let _ = gui_control_tx.send(GuiControl::SetClosing);
                    tokio::time::sleep(tokio::time::Duration::from_millis(350)).await;
                } else if audio_buffer_len > 0 {
                    let mut final_rx = session_engine.subscribe();
                    session_engine.finish();
                    let preview_text = recv_final_transcript(&mut final_rx).await;
                    info!("Transcription: '{}'", preview_text);

                    let final_stages = session_profile
                        .style
                        .restrict(&config.session_stages(&model_spec, session_engine.as_ref()));
                    let final_ctx = StageContext {
                        context: context_bias.clone(),
                        ..config
                            .final_stage_context(
                                &user_dict,
                                word_sub.clone(),
                                aws_credentials.clone(),
                                session_profile.category,
                            )
                            .showing_formatting_on(&gui_control_tx)
                    };
                    let pipeline =
                        Pipeline::from_stages(&final_stages, &final_ctx, PipelinePass::Final);
                    let processed_result = session_profile
                        .style
                        .finish(&run_final_pipeline(pipeline, &preview_text).await);
                    let editor_reading =
                        session.as_mut().and_then(|session| session.editor_reading.take());
                    let processed_result = match editor_reading {
                        Some(reading) => reading.settle().await.format(&processed_result),
                        None => processed_result,
                    };

                    if preview_text != processed_result {
                        info!("[Final] Processed: '{}'", processed_result);
                    }

                    if debug_audio::is_debug_audio_enabled() {
                        let metadata = debug_audio::AudioMetadata {
                            timestamp: chrono::Utc::now(),
                            duration_ms: (captured.len() as u64 * 1000) / sample_rate as u64,
                            sample_rate,
                            sample_count: captured.len(),
                            devices: vec![config.daemon.audio_device.clone()],
                            active_device: Some(config.daemon.audio_device.clone()),
                            preview_text: preview_text.clone(),
                            final_text: processed_result.clone(),
                            preview_engine: model_spec.to_string(),
                            accurate_engine: model_spec.to_string(),
                            same_model_used: true,
                        };
                        if let Err(e) =
                            debug_audio::save_debug_audio(&captured, sample_rate, metadata)
                        {
                            warn!("Failed to save debug audio: {}", e);
                        }
                    }

                    recent.record(captured, sample_rate, processed_result.clone());

                    if let Err(e) = type_final_text(
                        &processed_result,
                        focus_target.as_ref(),
                        &session_profile,
                        &config.daemon,
                        &gui_control_tx,
                        &mut corrections,
                    )
                    .await
                    {
                        error!(
                            "The dictation may be missing. If it is, focus the right window and run `voice-dictation retry`: {:#}",
                            e
                        );
                        notify_in_background(DICTATION_NOT_WRITTEN);
                    }

                    let _ = gui_control_tx.send(GuiControl::SetClosing);

                    tokio::time::sleep(tokio::time::Duration::from_millis(350)).await;
                } else {
                    warn!(
                        "No audio was captured from input '{}'; it is silent, muted or not delivering",
                        audio_device_name.as_deref().unwrap_or("default")
                    );
                    let _ = gui_control_tx.send(GuiControl::SetClosing);
                    tokio::time::sleep(tokio::time::Duration::from_millis(350)).await;
                }

                let _ = gui_control_tx.send(GuiControl::SetHidden);
                processing_guard.disarm();

                let _ = device_manager.stop();

                context_gatherer.end(None);
                session = None;
                _idle_inhibit = None;
                engine_stopped_at = Some(Instant::now());
                daemon_state = DaemonState::Idle;
                let _ = state_tx.send(daemon_state);
                info!("Processing complete - returned to Idle state");
            }
        }
    }

    info!("Daemon shutting down");
    if restart_requested {
        info!("Exiting with code 64 so the service manager restarts the daemon");
        std::process::exit(64);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureEnd {
    Running,
    Finish,
    Discard,
}

async fn abandon_session(
    session: &mut Option<RecordingSession>,
    cancel_tx: &tokio::sync::watch::Sender<CaptureEnd>,
    tasks: [&mut Option<tokio::task::JoinHandle<()>>; 2],
) {
    *session = None;
    let _ = cancel_tx.send(CaptureEnd::Discard);
    for task in tasks {
        if let Some(task) = task.take() {
            let _ = task.await;
        }
    }
}

struct RetryRequest<'a> {
    retranscribe: bool,
    model: Option<&'a str>,
    back: usize,
}

struct RetryContext<'a> {
    recent: &'a mut RecentUtterances,
    config: &'a Config,
    model_spec: &'a ModelSpec,
    daemon_engine: &'a mut Option<Arc<dyn StreamingEngine>>,
    unavailable: fn(&ModelSpec) -> Option<String>,
    stage_ctx: StageContext,
    gui_control_tx: &'a broadcast::Sender<GuiControl>,
}

async fn retry_last<L, LoadFut, T, TypeFut>(
    req: RetryRequest<'_>,
    ctx: &mut RetryContext<'_>,
    load: L,
    type_text: T,
) -> Result<String>
where
    L: FnOnce(ModelSpec, u32) -> LoadFut,
    LoadFut: std::future::Future<Output = Result<Arc<dyn StreamingEngine>>>,
    T: FnOnce(String) -> TypeFut,
    TypeFut: std::future::Future<Output = Result<String>>,
{
    let mut overlay: Option<ProcessingGuard> = None;
    let text = if req.retranscribe {
        retranscribe(&req, ctx, load, &mut overlay).await?
    } else {
        ctx.recent.text(req.back).map_err(|e| anyhow::anyhow!("{e}"))?.to_owned()
    };
    if text.trim().is_empty() {
        anyhow::bail!(
            "that dictation has no text to type{}",
            if req.retranscribe { "" } else { " (try --retranscribe)" }
        );
    }
    let guard = overlay.get_or_insert_with(|| ProcessingGuard::new(ctx.gui_control_tx.clone()));
    let typed = type_text(text).await?;
    guard.disarm();
    Ok(typed)
}

async fn retranscribe<L, LoadFut>(
    req: &RetryRequest<'_>,
    ctx: &mut RetryContext<'_>,
    load: L,
    overlay: &mut Option<ProcessingGuard>,
) -> Result<String>
where
    L: FnOnce(ModelSpec, u32) -> LoadFut,
    LoadFut: std::future::Future<Output = Result<Arc<dyn StreamingEngine>>>,
{
    let (audio, audio_rate) = ctx.recent.audio(req.back).map_err(|e| anyhow::anyhow!("{e}"))?;
    let spec = match req.model {
        Some(m) => ModelSpec::parse(m).map_err(|e| anyhow::anyhow!("invalid model '{m}': {e}"))?,
        None => ctx.model_spec.clone(),
    };
    let is_daemon_model = spec.to_string() == ctx.model_spec.to_string();

    let daemon_engine = ctx.daemon_engine.as_ref().filter(|_| is_daemon_model).cloned();
    if daemon_engine.is_none() {
        if let Some(problem) = (ctx.unavailable)(&spec) {
            anyhow::bail!("{spec} cannot run: {problem}");
        }
    }

    *overlay = Some(ProcessingGuard::new(ctx.gui_control_tx.clone()));
    let _ = ctx.gui_control_tx.send(GuiControl::SetTranscribing);

    let engine = match daemon_engine {
        Some(engine) => engine,
        None => {
            let engine = load(spec.clone(), audio_rate).await?;
            if is_daemon_model {
                *ctx.daemon_engine = Some(Arc::clone(&engine));
            }
            engine
        }
    };

    let raw = stream_engine::transcribe_samples(engine.as_ref(), audio).await?;
    let stages = ctx.config.session_stages(&spec, engine.as_ref());
    let pipeline = Pipeline::from_stages(&stages, &ctx.stage_ctx, PipelinePass::Final);
    let processed = run_final_pipeline(pipeline, &raw).await;
    info!("Retry: re-transcribed with {}: '{}'", spec, processed);
    if !processed.trim().is_empty() {
        ctx.recent.replace_text(req.back, processed.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok(processed)
}

async fn load_engine(
    spec: ModelSpec,
    sample_rate: u32,
    options: EngineOptions,
) -> Result<Arc<dyn StreamingEngine>> {
    info!("Loading {}...", spec);
    tokio::task::spawn_blocking(move || spec.create_streaming_engine(sample_rate, &options))
        .await
        .map_err(|e| anyhow::anyhow!("engine load task failed: {e}"))?
}

async fn type_retried_text(
    text: String,
    target: Option<&platform::FocusTarget>,
    profile: &app_profile::AppProfile,
    daemon: &DaemonConfig,
    gui_control_tx: &broadcast::Sender<GuiControl>,
    corrections: &mut platform::CorrectionLearning,
) -> Result<String> {
    let typing_only = DaemonConfig { text_writer: "wtype".to_string(), ..daemon.clone() };
    let typed =
        type_final_text(&text, target, profile, &typing_only, gui_control_tx, corrections).await?;
    let _ = gui_control_tx.send(GuiControl::SetClosing);
    tokio::time::sleep(Duration::from_millis(350)).await;
    let _ = gui_control_tx.send(GuiControl::SetHidden);
    Ok(typed)
}

async fn type_final_text(
    text: &str,
    target: Option<&platform::FocusTarget>,
    profile: &app_profile::AppProfile,
    daemon: &DaemonConfig,
    gui_control_tx: &broadcast::Sender<GuiControl>,
    corrections: &mut platform::CorrectionLearning,
) -> Result<String> {
    let typed = SanitizationProcessor::new(profile.sanitization.clone(), profile.category)
        .process(text)
        .map_err(|e| anyhow::anyhow!("sanitizing the text failed: {e:#}"))?;

    let copied = daemon.keep_result_in_clipboard
        && !typed.is_empty()
        && platform::copy_to_clipboard(&typed).unwrap_or_else(|e| {
            warn!("{:#}", e);
            false
        });
    if copied {
        debug!("Copied to clipboard ({} chars)", typed.len());
    }

    let word_count = typed.split_whitespace().count() as u64;
    let expected_typing_secs = (word_count * profile.word_delay_ms) / 1000;
    if expected_typing_secs > 15 {
        let fallback = if copied { "; text is already in clipboard if interrupted" } else { "" };
        warn!(
            "Typing will take ~{}s ({} words at {}ms/word){}",
            expected_typing_secs, word_count, profile.word_delay_ms, fallback
        );
    }
    info!(
        "Writing into {:?} ({:?} mode, delay={}ms)...",
        target.map(|t| t.class()),
        profile.category,
        profile.word_delay_ms
    );
    let request = platform::WriteRequest {
        text: &typed,
        target,
        category: writer_category(profile.category, target.map(|t| t.class())),
        word_delay_ms: profile.word_delay_ms,
        preferred_writer: &daemon.text_writer,
        ime_in_terminals: daemon.ime_in_terminals,
        keep_in_clipboard: copied,
        paste_restore_delay: daemon.paste_restore_delay(),
    };
    let typing_tx = gui_control_tx.clone();
    let mut last_sent = 0usize;
    let writer = platform::write_text(&request, move |done, total| {
        let step = (total / 50).max(1);
        if done == 0 || done == total || done - last_sent >= step {
            last_sent = done;
            let _ = typing_tx.send(GuiControl::SetTyping { done, total });
        }
    })
    .await?;
    info!("Text written via {}", writer);

    corrections.record_injection(
        &typed,
        target.map(|t| t.class()).unwrap_or_default(),
        target.and_then(|t| t.pid()),
    );
    Ok(typed)
}

const DICTATION_NOT_WRITTEN: &str = "The dictation may be missing. If it is, focus the right window and press your voice-dictation retry key.";

fn writer_category(
    profile: window_detect::AppCategory,
    window_class: Option<&str>,
) -> window_detect::AppCategory {
    use window_detect::AppCategory::{Editor, Terminal};
    let builtin = window_class.map(app_profile::builtin_category);
    [Terminal, Editor]
        .into_iter()
        .find(|&category| profile == category || builtin == Some(category))
        .unwrap_or(profile)
}

fn notify_in_background(message: &'static str) {
    tokio::spawn(async move {
        if let Err(e) = platform::notify_user(message).await {
            warn!("Could not show a desktop notification: {:#}", e);
        }
    });
}

async fn run_command_session<Applying>(
    commands: &mut CommandQueue,
    instruction: impl std::future::Future<Output = String>,
    apply: impl FnOnce(String, control::StopSignal) -> Applying,
) -> Result<(), CommandFailure>
where
    Applying: std::future::Future<Output = Result<(), CommandFailure>>,
{
    match commands.run_until_stopped(Confirms::Refuse, instruction).await {
        Some(instruction) => commands.run_with_stop(|stop| apply(instruction, stop)).await,
        None => Err(CommandFailure::CANCELLED_BEFORE_TYPING),
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_command<Typing>(
    config: &Config,
    credentials: &CredentialCache,
    selection: String,
    instruction: String,
    focus_target: Option<&impl CapturedWindow>,
    stop: control::StopSignal,
    type_text: impl FnMut(String) -> Typing,
    gui_control_tx: &broadcast::Sender<GuiControl>,
) -> Result<(), CommandFailure>
where
    Typing: std::future::Future<Output = Result<()>>,
{
    if stop.is_requested() {
        return Err(CommandFailure::CANCELLED_BEFORE_TYPING);
    }
    let Some(window) = focus_target else {
        notify_in_background(command_mode::NO_WINDOW);
        return Err(anyhow::anyhow!(command_mode::NO_WINDOW).into());
    };
    let instruction = instruction.trim().to_string();
    if instruction.is_empty() {
        return Err(anyhow::anyhow!("no instruction was heard").into());
    }
    let backend = command_mode::Backend::resolve(config).map_err(anyhow::Error::msg)?;
    info!(
        "Command mode: sending {} selected characters and a {} character instruction to {}",
        selection.chars().count(),
        instruction.chars().count(),
        backend.describe()
    );
    let timeout = Duration::from_millis(config.command_mode.timeout_ms.max(1000));
    let started = Instant::now();
    let rewritten = tokio::select! {
        biased;
        () = stop.requested() => return Err(CommandFailure::CANCELLED_BEFORE_TYPING),
        rewritten = command_mode::rewrite_within(
            timeout,
            backend,
            credentials.clone(),
            selection,
            instruction,
        ) => rewritten?,
    };
    info!(
        "Command mode: rewrite of {} characters arrived in {} ms",
        rewritten.chars().count(),
        started.elapsed().as_millis()
    );

    let app_styles = app_profile::AppStyles::from_config(&config.app_styles);
    command_mode::deliver(&rewritten, window, &app_styles, &stop, type_text, |done, total| {
        let _ = gui_control_tx.send(GuiControl::SetTyping { done, total });
    })
    .await?;
    info!("Command mode: replaced the selection");
    Ok(())
}

#[derive(Debug)]
pub struct FileTranscription {
    pub model: String,
    pub stages: String,
    pub vad: String,
    pub raw: String,
    pub processed: String,
    pub partials: usize,
    pub first_partial_ms: Option<u128>,
    pub final_ms: u128,
    pub audio_secs: f32,
}

pub async fn transcribe_file(
    wav: &std::path::Path,
    model_override: Option<&str>,
    stages_override: Option<&str>,
    paced: bool,
) -> Result<FileTranscription> {
    let config = Config::load()?;
    let mut reader = hound::WavReader::open(wav)
        .map_err(|e| anyhow::anyhow!("opening {}: {e}", wav.display()))?;
    let spec_wav = reader.spec();
    if spec_wav.sample_rate != 16_000 || spec_wav.channels != 1 || spec_wav.bits_per_sample != 16 {
        anyhow::bail!(
            "need 16 kHz mono 16-bit WAV, got {} Hz, {} ch, {} bit (convert with: ffmpeg -i in.wav -ac 1 -ar 16000 -sample_fmt s16 out.wav)",
            spec_wav.sample_rate,
            spec_wav.channels,
            spec_wav.bits_per_sample
        );
    }
    let samples: Vec<i16> = reader.samples::<i16>().collect::<std::result::Result<_, _>>()?;

    let spec = ModelSpec::parse(model_override.unwrap_or(&config.daemon.model))?;
    let user_dict = Arc::new(UserDictionary::new().unwrap_or_else(|_| UserDictionary::empty()));
    let word_sub = if config.daemon.enable_word_substitution {
        WordSubstitutionProcessor::new(Some(Arc::clone(&user_dict))).ok()
    } else {
        None
    };
    let engine = spec.create_streaming_engine(
        16_000,
        &config.engine_options(&user_dict, &ContextBias::default()),
    )?;
    let stages = match stages_override {
        Some(list) => resolve_stages(&engine.default_stages(), Some(list), config.stage_switches()),
        None => config.session_stages(&spec, engine.as_ref()),
    };

    let mut session_vad = if paced && config.daemon.incremental_finalize {
        let settings = config.vad_settings(16_000);
        let detector = tokio::task::spawn_blocking(move || vad::create_vad(&settings)).await?;
        let shared: vad::SharedVad = Arc::new(std::sync::Mutex::new(detector));
        Some(config.begin_session_vad(&shared))
    } else {
        None
    };

    let started = Instant::now();
    let mut partials = 0usize;
    let mut first_partial_ms = None;
    let (raw, final_ms) = if paced {
        engine.reset();
        let mut rx = engine.subscribe();
        for chunk in samples.chunks(1_600) {
            let verdict = session_vad.as_mut().and_then(|v| v.observe(chunk));
            engine.process_audio_with_vad(chunk, verdict)?;
            let tick = tokio::time::sleep(Duration::from_millis(100));
            tokio::pin!(tick);
            loop {
                tokio::select! {
                    _ = &mut tick => break,
                    ev = rx.recv() => if let Some(TranscriptEvent::Partial(_)) = ev {
                        partials += 1;
                        first_partial_ms.get_or_insert(started.elapsed().as_millis());
                    },
                }
            }
        }
        let stopped = Instant::now();
        engine.finish();
        let raw = stream_engine::final_transcript(&mut rx, || {
            partials += 1;
            first_partial_ms.get_or_insert(started.elapsed().as_millis());
        })
        .await?;
        (raw, stopped.elapsed().as_millis())
    } else {
        let raw = stream_engine::transcribe_samples(engine.as_ref(), &samples).await?;
        (raw, started.elapsed().as_millis())
    };

    let ctx = config.final_stage_context(
        &user_dict,
        word_sub,
        CredentialCache::default(),
        window_detect::AppCategory::General,
    );
    let processed = Pipeline::from_stages(&stages, &ctx, PipelinePass::Final).process(&raw)?;

    Ok(FileTranscription {
        model: spec.to_string(),
        stages: describe_stages(&stages),
        vad: session_vad.as_ref().map_or("off", |v| v.name()).to_string(),
        raw,
        processed,
        partials,
        first_partial_ms,
        final_ms,
        audio_secs: samples.len() as f32 / 16_000.0,
    })
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn only_plain_dictation_reads_the_window_it_types_into() {
        let window = platform::FocusTarget::from_active_window(
            r#"{"address": "0x1", "class": "editor", "title": "hotword_trie.rs", "pid": 42}"#,
        )
        .unwrap();
        let read = context_target(None, Some(&window)).unwrap();
        assert_eq!((read.title.as_str(), read.pid), ("hotword_trie.rs", Some(42)));
        assert!(context_target(Some("selected text"), Some(&window)).is_none());
    }

    #[test]
    fn a_known_terminal_or_editor_stays_one_when_its_style_is_overridden() {
        use window_detect::AppCategory::*;
        assert_eq!(writer_category(Chat, Some("kitty")), Terminal);
        assert_eq!(writer_category(Editor, Some("kitty")), Terminal);
        assert_eq!(writer_category(Terminal, Some("my-own-terminal")), Terminal);
        assert_eq!(writer_category(Chat, Some("code")), Editor);
        assert_eq!(writer_category(Browser, Some("firefox")), Browser);
        assert_eq!(writer_category(General, None), General);
    }

    #[tokio::test]
    async fn a_failed_stage_leaves_the_raw_transcript() {
        struct Failing;
        impl TextProcessor for Failing {
            fn process(&self, _text: &str) -> Result<String> {
                anyhow::bail!("stage failed")
            }
        }
        let mut pipeline = Pipeline::new();
        pipeline.add_processor(Box::new(Failing));
        assert_eq!(run_final_pipeline(pipeline, "keep me").await, "keep me");
    }

    #[test]
    fn enabling_llm_format_adds_it_to_every_engine_not_set_to_none() {
        let stages_for = |text: &str, provider| {
            let cfg = Config::parse(text).unwrap();
            resolve_stages(&[], cfg.pipeline_for(provider), cfg.stage_switches())
        };
        let on = "[llm_format]\nenabled = true\n";
        let none = format!("{on}[pipeline]\nparakeet = \"none\"\n");
        assert_eq!(stages_for(on, Provider::OpenAi), vec![Stage::LlmFormat]);
        assert_eq!(stages_for(&none, Provider::OpenAi), vec![Stage::LlmFormat]);
        assert!(stages_for(&none, Provider::Parakeet).is_empty());
        assert!(stages_for("", Provider::OpenAi).is_empty());
    }

    const RATE: u32 = 16_000;

    struct NamedVad(&'static str);

    impl vad::VoiceActivityDetector for NamedVad {
        fn process(&mut self, samples: &[i16]) -> Result<bool> {
            Ok(samples.iter().any(|&s| s != 0))
        }

        fn reset(&mut self) {}

        fn name(&self) -> &'static str {
            self.0
        }
    }

    fn session_vad(config: &Config, detector: &'static str) -> vad::SessionVad {
        config.begin_session_vad(&Arc::new(std::sync::Mutex::new(Box::new(NamedVad(detector)))))
    }

    fn incremental(extra: &str) -> Config {
        Config::parse(&format!("[daemon]\nincremental_finalize = true\n{extra}")).unwrap()
    }

    #[test]
    fn a_dictation_is_split_at_pauses_only_with_incremental_finalize() {
        let mut default = session_vad(&Config::default(), vad::SILERO);
        assert_eq!(default.observe(&[1; 1_600]), None);
        assert_eq!(default.observe(&[0; 1_600]), None);

        let mut on = session_vad(&incremental(""), vad::SILERO);
        assert_eq!(on.observe(&[1; 1_600]), Some(true));
        assert_eq!(on.observe(&[0; 1_600]), Some(false));
    }

    #[test]
    fn incremental_finalize_names_what_keeps_it_from_working() {
        let obstacle = |config: &Config, provider, rate, detector| {
            config.incremental_finalize_obstacle(provider, rate, &session_vad(config, detector))
        };
        let on = incremental("");
        let no_vad = incremental("vad_enabled = false");
        let local = Provider::Parakeet;

        for (config, provider, rate, detector, expected) in [
            (&on, Provider::OpenAi, RATE, vad::SILERO, "openai"),
            (&no_vad, local, RATE, vad::DB_THRESHOLD, "vad_enabled"),
            (&on, local, 48_000, vad::DB_THRESHOLD, "48000"),
            (&on, local, RATE, vad::DB_THRESHOLD, "Silero model"),
        ] {
            let reason = obstacle(config, provider, rate, detector).unwrap();
            assert!(reason.contains(expected), "{reason}");
        }

        assert_eq!(obstacle(&on, local, RATE, vad::SILERO), None);
        assert_eq!(obstacle(&Config::default(), Provider::OpenAi, RATE, vad::DB_THRESHOLD), None);
    }

    #[test]
    fn legacy_config_parses_and_keeps_local_chain() {
        let cfg = Config::parse(
            r#"
            [daemon]
            audio_device = "all"
            sample_rate = "16000"
            model = "parakeet:default"
            enable_grammar = true
            "#,
        )
        .unwrap();
        assert!(cfg.pipeline.parakeet.is_none());
        let switches = cfg.stage_switches();
        let stages = resolve_stages(
            post_processing::LOCAL_MODEL_STAGES,
            cfg.pipeline_for(Provider::Parakeet),
            switches,
        );
        assert_eq!(stages, post_processing::LOCAL_MODEL_STAGES);
        assert!(!cfg.llm_correction.is_configured());
        assert_eq!(cfg.openai.delay, "low");
    }

    #[test]
    fn tui_written_config_parses() {
        let cfg = Config::parse(
            r#"
            [daemon]
            audio_device = "default"
            sample_rate = "16000"
            model = "openai:gpt-live-transcribe"
            enable_grammar = false

            [pipeline]
            parakeet = "default"
            openai = "default"

            [openai]
            prompt = ""
            keywords_from_dictionary = true
            extra_keywords = "WorkOS, JWKS"
            languages = "en"
            delay = "low"
            realtime_url = "wss://api.openai.com/v1/realtime?intent=transcription"

            [llm_correction]
            model = ""
            region = "us-west-2"
            aws_profile = ""
            timeout_ms = 3000
            "#,
        )
        .unwrap();
        let stages = resolve_stages(&[], cfg.pipeline_for(Provider::OpenAi), cfg.stage_switches());
        assert!(stages.is_empty());
        let local = resolve_stages(
            post_processing::LOCAL_MODEL_STAGES,
            cfg.pipeline_for(Provider::Parakeet),
            cfg.stage_switches(),
        );
        assert!(!local.contains(&Stage::Grammar));
        let opts = openai_engine::options(&cfg.openai, &[]);
        assert_eq!(opts.keywords, vec!["WorkOS", "JWKS"]);
        assert_eq!(opts.languages, vec!["en"]);
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use stream_engine::tests::ScriptedEngine;

    #[tokio::test]
    async fn a_stopped_or_crashed_session_leaves_no_selection_behind() {
        for crashed in [false, true] {
            let (cancel_tx, capture_end) = tokio::sync::watch::channel(CaptureEnd::Running);
            let mut session = Some(RecordingSession {
                command_selection: Some("selected text".into()),
                start_time: Instant::now(),
                engine: Arc::new(ScriptedEngine::answering("")),
                editor_reading: None,
            });
            let until_cancelled = |mut end: tokio::sync::watch::Receiver<CaptureEnd>| async move {
                let _ = end.wait_for(|end| *end != CaptureEnd::Running).await;
            };
            let mut audio_task = Some(if crashed {
                tokio::spawn(async { panic!("the audio task crashed") })
            } else {
                tokio::spawn(until_cancelled(capture_end.clone()))
            });
            let mut preview_task = Some(tokio::spawn(until_cancelled(capture_end.clone())));

            abandon_session(&mut session, &cancel_tx, [&mut audio_task, &mut preview_task]).await;

            assert!(session.is_none(), "crashed={crashed}");
            assert!(audio_task.is_none() && preview_task.is_none());
            assert_eq!(*capture_end.borrow(), CaptureEnd::Discard, "no trailing audio is kept");
        }
    }
}

#[cfg(test)]
mod command_session_tests {
    use super::*;
    use dictation_config::CommandModeConfig;
    use std::future::Future;
    use stream_engine::tests::ScriptedEngine;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct ActiveWindow;

    impl CapturedWindow for ActiveWindow {
        fn class(&self) -> &str {
            "foot"
        }

        async fn refocus(&self) -> Result<()> {
            Ok(())
        }

        async fn is_active(&self) -> bool {
            true
        }
    }

    async fn within_seconds<Work: Future>(work: Work) -> Work::Output {
        tokio::time::timeout(Duration::from_secs(5), work).await.expect("the work did not end")
    }

    fn queue() -> (mpsc::Sender<DaemonCommand>, CommandQueue) {
        let (tx, rx) = mpsc::channel(4);
        (tx, CommandQueue::new(rx))
    }

    #[test]
    fn only_a_command_session_accepts_a_command_confirm() {
        for (selection, confirmed) in [(Some("selected text"), true), (None, false)] {
            let session = RecordingSession {
                command_selection: selection.map(str::to_string),
                start_time: Instant::now(),
                engine: Arc::new(ScriptedEngine::answering("")),
                editor_reading: None,
            };
            let (reply, mut answer) = control::CommandReply::new();
            let confirm = DaemonCommand::ConfirmCommand(reply);
            assert_eq!(confirms_session(Some(&session), confirm), confirmed);
            assert_eq!(answer.try_recv().unwrap().is_ok(), confirmed);
            assert!(confirms_session(Some(&session), DaemonCommand::Confirm));
        }
    }

    #[tokio::test]
    async fn a_stop_during_transcription_ends_the_session_without_applying_it() {
        let (tx, mut commands) = queue();
        let session = run_command_session(&mut commands, std::future::pending(), |_, _| async {
            panic!("a cancelled command was applied")
        });
        let stop = tx.send(DaemonCommand::StopRecording);
        let (ended, sent) = within_seconds(async { tokio::join!(session, stop) }).await;
        sent.unwrap();
        assert!(matches!(ended, Err(CommandFailure::Cancelled { typed_chars: 0, .. })));
    }

    #[tokio::test]
    async fn a_stop_during_the_rewrite_returns_at_once_and_the_late_reply_is_not_typed() {
        let llm = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            command_mode: CommandModeConfig {
                backend: "openai_compatible".into(),
                endpoint: format!("http://{}/v1", llm.local_addr().unwrap()),
                model: "local-model".into(),
                ..CommandModeConfig::default()
            },
            ..Config::default()
        };
        let (gui, _shown) = broadcast::channel(16);
        let credentials = CredentialCache::default();
        let (tx, mut commands) = queue();
        let mut typed = Vec::new();

        let session = run_command_session(
            &mut commands,
            async { "make it formal".to_string() },
            |instruction, stop| {
                apply_command(
                    &config,
                    &credentials,
                    "hey guys".into(),
                    instruction,
                    Some(&ActiveWindow),
                    stop,
                    |piece| {
                        typed.push(piece);
                        async { Ok(()) }
                    },
                    &gui,
                )
            },
        );
        let stop_once_asked = async {
            let (mut request, _) = llm.accept().await.unwrap();
            assert_ne!(request.read(&mut [0; 1024]).await.unwrap(), 0);
            tx.send(DaemonCommand::StopRecording).await.unwrap();
            request
        };
        let (ended, mut request) =
            within_seconds(async { tokio::join!(session, stop_once_asked) }).await;
        assert!(matches!(ended, Err(CommandFailure::Cancelled { typed_chars: 0, .. })));

        let reply = r#"{"choices":[{"message":{"content":"Dear team"}}]}"#;
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        let _ = request.write_all(answer.as_bytes()).await;
        let _ = within_seconds(request.read_to_end(&mut Vec::new())).await;
        assert!(typed.is_empty(), "{typed:?}");
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use stream_engine::tests::ScriptedEngine;
    use stream_engine::EngineError;

    const RATE: u32 = 16_000;
    const DAEMON_MODEL: &str = "parakeet:default";

    struct Fixture {
        recent: RecentUtterances,
        config: Config,
        model_spec: ModelSpec,
        daemon_engine: Option<Arc<dyn StreamingEngine>>,
        gui: broadcast::Sender<GuiControl>,
    }

    impl Fixture {
        fn new(entries: &[(&[i16], &str)]) -> Self {
            Self::with_capacity(5, entries)
        }

        fn with_capacity(capacity: usize, entries: &[(&[i16], &str)]) -> Self {
            let mut recent = RecentUtterances::new(capacity);
            for (audio, text) in entries {
                recent.record(audio.to_vec(), RATE, text.to_string());
            }
            Self {
                recent,
                config: Config::default(),
                model_spec: ModelSpec::parse(DAEMON_MODEL).unwrap(),
                daemon_engine: None,
                gui: broadcast::channel(16).0,
            }
        }

        async fn retry(
            &mut self,
            retranscribe: bool,
            model: Option<&str>,
            back: usize,
            loaded: Option<Arc<dyn StreamingEngine>>,
        ) -> (Result<String>, Option<String>, Option<String>) {
            let mut load_spec = None;
            let mut typed_text = None;
            let result = retry_last(
                RetryRequest { retranscribe, model, back },
                &mut RetryContext {
                    recent: &mut self.recent,
                    config: &self.config,
                    model_spec: &self.model_spec,
                    daemon_engine: &mut self.daemon_engine,
                    unavailable: |_| None,
                    stage_ctx: StageContext::default(),
                    gui_control_tx: &self.gui,
                },
                |spec, rate| {
                    assert_eq!(rate, RATE);
                    load_spec = Some(spec.to_string());
                    async move { loaded.ok_or_else(|| anyhow::anyhow!("no engine to load")) }
                },
                |text| {
                    typed_text = Some(text.clone());
                    async move { Ok(format!("typed {text}")) }
                },
            )
            .await;
            (result, load_spec, typed_text)
        }
    }

    fn scripted(text: &str) -> Arc<ScriptedEngine> {
        Arc::new(ScriptedEngine::answering(text))
    }

    #[tokio::test]
    async fn plain_retry_types_the_chosen_dictation_without_an_engine() {
        let mut fx = Fixture::new(&[(&[1], "older words"), (&[2], "newest words")]);
        let (result, loaded, typed) = fx.retry(false, None, 2, None).await;
        assert_eq!(result.unwrap(), "typed older words");
        assert_eq!(typed.as_deref(), Some("older words"));
        assert_eq!(loaded, None);
    }

    #[tokio::test]
    async fn plain_retry_reports_an_empty_ring_or_an_out_of_range_back() {
        let mut fx = Fixture::new(&[]);
        let (result, _, typed) = fx.retry(false, None, 1, None).await;
        assert!(result.unwrap_err().to_string().contains("nothing to retry"));
        assert_eq!(typed, None);

        let mut fx = Fixture::new(&[(&[1], "only")]);
        let (result, _, typed) = fx.retry(false, None, 2, None).await;
        assert!(result.unwrap_err().to_string().contains("--back 2 is out of range"));
        assert_eq!(typed, None);
    }

    #[tokio::test]
    async fn plain_retry_of_empty_text_suggests_retranscribe() {
        let mut fx = Fixture::new(&[(&[1], "  ")]);
        let (result, _, typed) = fx.retry(false, None, 1, None).await;
        assert!(result.unwrap_err().to_string().contains("try --retranscribe"));
        assert_eq!(typed, None);
    }

    #[tokio::test]
    async fn retranscribe_reuses_the_daemon_engine_and_replaces_the_text() {
        let mut fx = Fixture::new(&[(&[1, 1], "older"), (&[2, 2, 2], "wrong words")]);
        let engine = scripted("right words");
        fx.daemon_engine = Some(engine.clone());
        let (result, loaded, typed) = fx.retry(true, None, 1, None).await;
        assert_eq!(result.unwrap(), "typed right words");
        assert_eq!(typed.as_deref(), Some("right words"));
        assert_eq!(loaded, None);
        assert_eq!(engine.fed(), vec![2, 2, 2]);
        assert_eq!(fx.recent.text(1), Ok("right words"));
        assert_eq!(fx.recent.text(2), Ok("older"));
    }

    #[tokio::test]
    async fn retranscribe_of_an_older_dictation_replaces_only_that_text() {
        let mut fx = Fixture::new(&[(&[1, 1], "older"), (&[2, 2, 2], "newest")]);
        let engine = scripted("older fixed");
        fx.daemon_engine = Some(engine.clone());
        let (result, _, _) = fx.retry(true, None, 2, None).await;
        assert_eq!(result.unwrap(), "typed older fixed");
        assert_eq!(engine.fed(), vec![1, 1]);
        assert_eq!(fx.recent.text(2), Ok("older fixed"));
        assert_eq!(fx.recent.text(1), Ok("newest"));
    }

    #[tokio::test]
    async fn retranscribe_loads_the_daemon_model_once_and_keeps_it() {
        let mut fx = Fixture::new(&[(&[3], "wrong")]);
        let engine = scripted("loaded words");
        let (result, loaded, _) = fx.retry(true, None, 1, Some(engine.clone())).await;
        assert_eq!(result.unwrap(), "typed loaded words");
        assert_eq!(loaded.as_deref(), Some(DAEMON_MODEL));
        let kept = fx.daemon_engine.as_ref().expect("the daemon engine is kept");
        assert!(Arc::ptr_eq(kept, &(engine as Arc<dyn StreamingEngine>)));
    }

    #[tokio::test]
    async fn retranscribe_with_another_model_loads_it_and_leaves_the_daemon_engine() {
        let mut fx = Fixture::new(&[(&[3], "wrong")]);
        let daemon_engine: Arc<dyn StreamingEngine> = scripted("daemon words");
        fx.daemon_engine = Some(daemon_engine.clone());
        let other = scripted("other words");
        let (result, loaded, _) =
            fx.retry(true, Some("openai:gpt-transcribe"), 1, Some(other.clone())).await;
        assert_eq!(result.unwrap(), "typed other words");
        assert_eq!(loaded.as_deref(), Some("openai:gpt-transcribe"));
        assert_eq!(other.fed(), vec![3]);
        assert!(Arc::ptr_eq(fx.daemon_engine.as_ref().unwrap(), &daemon_engine));
    }

    #[tokio::test]
    async fn retranscribe_reports_an_invalid_model_before_loading() {
        let mut fx = Fixture::new(&[(&[3], "wrong")]);
        let (result, loaded, typed) = fx.retry(true, Some("bogus:x"), 1, None).await;
        assert!(result.unwrap_err().to_string().contains("invalid model 'bogus:x'"));
        assert_eq!((loaded, typed), (None, None));
    }

    #[tokio::test]
    async fn retranscribe_reports_a_failed_load() {
        let mut fx = Fixture::new(&[(&[3], "wrong")]);
        let (result, loaded, typed) = fx.retry(true, None, 1, None).await;
        assert!(result.unwrap_err().to_string().contains("no engine to load"));
        assert_eq!(loaded.as_deref(), Some(DAEMON_MODEL));
        assert_eq!(typed, None);
        assert!(fx.daemon_engine.is_none());
    }

    #[tokio::test]
    async fn retranscribe_without_kept_audio_says_why() {
        let mut fx = Fixture::with_capacity(0, &[(&[3], "text only")]);
        let (result, loaded, _) = fx.retry(true, None, 1, None).await;
        assert!(result.unwrap_err().to_string().contains("recent_utterances is 0"));
        assert_eq!(loaded, None);
    }

    #[tokio::test]
    async fn an_engine_error_keeps_the_old_text_and_types_nothing() {
        let mut fx = Fixture::new(&[(&[3], "kept text")]);
        fx.daemon_engine = Some(Arc::new(ScriptedEngine::new(vec![TranscriptEvent::Error(
            EngineError::Backend("offline".into()),
        )])));
        let (result, _, typed) = fx.retry(true, None, 1, None).await;
        assert!(result.unwrap_err().to_string().contains("offline"));
        assert_eq!(typed, None);
        assert_eq!(fx.recent.text(1), Ok("kept text"));
    }

    #[tokio::test]
    async fn an_empty_retranscription_keeps_the_old_text_and_types_nothing() {
        let mut fx = Fixture::new(&[(&[3], "kept text")]);
        fx.daemon_engine = Some(scripted(" "));
        let (result, _, typed) = fx.retry(true, None, 1, None).await;
        assert!(result.unwrap_err().to_string().contains("no text to type"));
        assert_eq!(typed, None);
        assert_eq!(fx.recent.text(1), Ok("kept text"));
    }

    #[tokio::test]
    async fn an_unavailable_model_is_reported_before_loading_or_showing_the_overlay() {
        let mut fx = Fixture::new(&[(&[1], "words")]);
        let mut gui = fx.gui.subscribe();
        let result = retry_last(
            RetryRequest { retranscribe: true, model: None, back: 1 },
            &mut RetryContext {
                recent: &mut fx.recent,
                config: &fx.config,
                model_spec: &fx.model_spec,
                daemon_engine: &mut fx.daemon_engine,
                unavailable: |_| Some("not installed".into()),
                stage_ctx: StageContext::default(),
                gui_control_tx: &fx.gui,
            },
            |_, _| async { panic!("an unavailable model must not load") },
            |_| async { panic!("nothing may be typed") },
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("cannot run: not installed"));
        assert!(gui.try_recv().is_err(), "the overlay must stay hidden");
    }

    #[tokio::test]
    async fn a_typing_failure_comes_back_as_the_retry_error() {
        let mut fx = Fixture::new(&[(&[1], "words")]);
        let result = retry_last(
            RetryRequest { retranscribe: false, model: None, back: 1 },
            &mut RetryContext {
                recent: &mut fx.recent,
                config: &fx.config,
                model_spec: &fx.model_spec,
                daemon_engine: &mut fx.daemon_engine,
                unavailable: |_| None,
                stage_ctx: StageContext::default(),
                gui_control_tx: &fx.gui,
            },
            |_, _| async { anyhow::bail!("no engine") },
            |_| async { anyhow::bail!("wtype failed: no seat") },
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("wtype failed"));
    }
}
