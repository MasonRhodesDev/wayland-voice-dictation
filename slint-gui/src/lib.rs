use dictation_types::{GuiControl, GuiState, GuiStatus};
use hypr_slint_runtime::{IdleScheduler, WaitDecision, WakeHandle};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use slint_interpreter::{ComponentDefinition, ComponentInstance, Value};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

#[cfg(target_os = "linux")]
mod layer_shell;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod monitor;
#[cfg(any(target_os = "macos", test))]
mod placement;
#[cfg(target_os = "linux")]
mod portal_appearance;
mod theme;

#[cfg(target_os = "linux")]
pub use layer_shell::run_integrated;
#[cfg(target_os = "macos")]
pub use macos::{attach_overlay, init, quit, run_on_ui_thread, run_until_quit};
#[cfg(target_os = "linux")]
pub use monitor::get_active_monitor_sync;
pub use theme::{AppearancePreference, ColorScheme, DesktopAppearance, Rgb};

use theme::{declares_theme, Theme};

pub struct SharedState {
    pub gui_state: GuiState,
    pub transcription: String,
    pub spectrum_values: Vec<f32>,
    pub closing_progress: f32,
    pub fade: f32,
    pub pre_listening: bool,
    pub typing_progress: f32,
    pub appearance: AppearancePreference,
    pub desktop_appearance: DesktopAppearance,
}

impl SharedState {
    fn new(appearance: AppearancePreference) -> Self {
        Self { appearance, ..Self::default() }
    }

    fn theme(&self) -> Theme {
        self.appearance.resolve(self.desktop_appearance)
    }
}

fn note_desktop_appearance(shared_state: &RwLock<SharedState>, desktop: DesktopAppearance) {
    if let Ok(mut state) = shared_state.write() {
        let before = state.theme();
        state.desktop_appearance = desktop;
        let after = state.theme();
        if after != before {
            info!("Overlay theme: {after:?}");
        }
    }
}

struct UiClock {
    wake: WakeHandle,
    generation: Mutex<u64>,
    changed: Condvar,
    #[cfg(target_os = "linux")]
    empty_since: Mutex<Option<Instant>>,
}

impl UiClock {
    fn new(wake: WakeHandle) -> Arc<Self> {
        Arc::new(Self {
            wake,
            generation: Mutex::new(0),
            changed: Condvar::new(),
            #[cfg(target_os = "linux")]
            empty_since: Mutex::new(None),
        })
    }

    fn signal(&self) {
        self.wake.wake();
        let mut generation = self.generation.lock().expect("UI clock poisoned");
        *generation = generation.wrapping_add(1);
        self.changed.notify_one();
    }
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            gui_state: GuiState::Hidden,
            transcription: String::new(),
            spectrum_values: vec![0.0; 8],
            closing_progress: 0.0,
            fade: 1.0,
            pre_listening: false,
            typing_progress: 0.0,
            appearance: AppearancePreference::default(),
            desktop_appearance: DesktopAppearance::default(),
        }
    }
}

fn get_ui_config_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(|home| {
        let mut path = PathBuf::from(home);
        path.push(".config/voice-dictation/ui");
        path
    })
}

fn spawn_ui_file_watcher(reload_flag: Arc<AtomicBool>, clock: Arc<UiClock>) {
    let Some(ui_dir) = get_ui_config_dir() else {
        info!("No UI config directory found, hot-reload disabled");
        return;
    };

    if !ui_dir.exists() {
        info!("UI config directory doesn't exist: {:?}, hot-reload disabled", ui_dir);
        return;
    }

    std::thread::spawn(move || {
        let reload_flag_clone = reload_flag.clone();
        let clock_clone = clock.clone();
        let mut watcher: RecommendedWatcher = match notify::recommended_watcher(
            move |res: std::result::Result<notify::Event, notify::Error>| {
                if let Ok(event) = res {
                    if event.kind.is_modify() || event.kind.is_create() {
                        let is_slint = event
                            .paths
                            .iter()
                            .any(|p| p.extension().is_some_and(|ext| ext == "slint"));
                        if is_slint {
                            info!("UI file changed, triggering reload...");
                            reload_flag_clone.store(true, Ordering::SeqCst);
                            clock_clone.signal();
                        }
                    }
                }
            },
        ) {
            Ok(w) => w,
            Err(e) => {
                error!("Failed to create file watcher: {}", e);
                return;
            }
        };

        if let Err(e) = watcher.watch(&ui_dir, RecursiveMode::NonRecursive) {
            error!("Failed to watch UI directory {:?}: {}", ui_dir, e);
            return;
        }

        info!("Watching UI directory for changes: {:?}", ui_dir);

        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    });
}

pub type GuiResult<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn spawn_channel_listener(
    mut gui_control_rx: broadcast::Receiver<GuiControl>,
    mut spectrum_rx: broadcast::Receiver<Vec<f32>>,
    shared_state: Arc<RwLock<SharedState>>,
    gui_status_tx: mpsc::Sender<GuiStatus>,
    runtime_handle: tokio::runtime::Handle,
    clock: Arc<UiClock>,
) {
    let state_clone = shared_state.clone();
    let status_tx = gui_status_tx.clone();
    let control_clock = clock.clone();
    runtime_handle.spawn(async move {
        loop {
            match gui_control_rx.recv().await {
                Ok(control) => {
                    if let Ok(mut state) = state_clone.write() {
                        let old_state = state.gui_state;
                        match control {
                            GuiControl::Initialize => {
                                state.gui_state = GuiState::Hidden;
                            }
                            GuiControl::SetHidden => {
                                state.gui_state = GuiState::Hidden;
                                state.transcription.clear();
                            }
                            GuiControl::SetListening => {
                                state.gui_state = GuiState::Listening;
                                state.fade = 1.0;
                                state.pre_listening = false;
                            }
                            GuiControl::UpdateTranscription { text, .. } => {
                                state.transcription = text;
                            }
                            GuiControl::UpdateSpectrum(values) => {
                                state.spectrum_values = values;
                            }
                            GuiControl::UpdateVadState { .. } => {}
                            GuiControl::SetTranscribing => {
                                state.gui_state = GuiState::Transcribing;
                                state.fade = 1.0;
                                state.typing_progress = 0.0;
                            }
                            GuiControl::SetFormatting => {
                                state.gui_state = GuiState::Formatting;
                                state.fade = 1.0;
                                state.typing_progress = 0.0;
                            }
                            GuiControl::SetTyping { done, total } => {
                                state.gui_state = GuiState::Typing;
                                state.fade = 1.0;
                                state.typing_progress = if total > 0 {
                                    (done as f32 / total as f32).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                            }
                            GuiControl::SetClosing => {
                                state.gui_state = GuiState::Closing;
                                state.closing_progress = 0.0;
                            }
                            GuiControl::Exit => {
                                info!("Received Exit command");
                                std::process::exit(0);
                            }
                        }

                        let new_state = state.gui_state;
                        if old_state != new_state {
                            debug!("State transition: {:?} -> {:?}", old_state, new_state);
                            let _ = status_tx.try_send(GuiStatus::TransitionComplete {
                                from: old_state,
                                to: new_state,
                            });
                        }
                    }
                    control_clock.signal();
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("Control channel lagged by {} messages", n);
                }
                Err(broadcast::error::RecvError::Closed) => {
                    info!("Control channel closed");
                    break;
                }
            }
        }
    });

    let state_clone = shared_state.clone();
    let spectrum_clock = clock;
    runtime_handle.spawn(async move {
        loop {
            match spectrum_rx.recv().await {
                Ok(raw_samples) => {
                    let bands = compute_spectrum_bands(&raw_samples);
                    if let Ok(mut state) = state_clone.write() {
                        state.spectrum_values = bands;
                    }
                    spectrum_clock.signal();
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

fn state_has_visible_animation(state: GuiState) -> bool {
    matches!(
        state,
        GuiState::Transcribing | GuiState::Formatting | GuiState::Typing | GuiState::Closing
    )
}

fn spawn_ui_clock(shared_state: Arc<RwLock<SharedState>>, clock: Arc<UiClock>) {
    std::thread::Builder::new()
        .name("voice-ui-clock".into())
        .spawn(move || {
            let scheduler = IdleScheduler::default();
            let mut observed_generation = 0;
            loop {
                let animated = shared_state
                    .read()
                    .map(|state| state_has_visible_animation(state.gui_state))
                    .unwrap_or(false);
                let decision = scheduler.decide(animated, clock.next_maintenance(Instant::now()));

                let mut generation = clock.generation.lock().expect("UI clock poisoned");
                if *generation != observed_generation {
                    observed_generation = *generation;
                    continue;
                }

                match decision {
                    WaitDecision::Indefinite => {
                        generation = clock.changed.wait(generation).expect("UI clock poisoned");
                        observed_generation = *generation;
                    }
                    WaitDecision::Frame(delay) | WaitDecision::Timer(delay) => {
                        let (next, timeout) = clock
                            .changed
                            .wait_timeout(generation, delay)
                            .expect("UI clock poisoned");
                        generation = next;
                        observed_generation = *generation;
                        if timeout.timed_out() {
                            drop(generation);
                            clock.signal();
                        }
                    }
                }
            }
        })
        .expect("failed to start UI clock");
}

fn compute_spectrum_bands(samples: &[f32]) -> Vec<f32> {
    let len = samples.len();
    if len == 0 {
        return vec![0.0; 8];
    }

    let chunk_size = len / 8;
    if chunk_size == 0 {
        return vec![0.0; 8];
    }

    let mut bands = Vec::with_capacity(8);

    for i in 0..8 {
        let start = i * chunk_size;
        let end = if i == 7 { len } else { (i + 1) * chunk_size };
        let chunk = &samples[start..end];

        let sum: f32 = chunk.iter().map(|&x| x * x).sum();
        let rms = (sum / chunk.len() as f32).sqrt();

        let normalized = (rms * 15.0).min(1.0);
        bands.push(normalized);
    }

    bands
}

fn state_to_mode(state: GuiState) -> i32 {
    match state {
        GuiState::Hidden => 0,
        GuiState::PreListening => 1,
        GuiState::Listening => 1,
        GuiState::Transcribing => 2,
        GuiState::Formatting => 2,
        GuiState::Typing => 2,
        GuiState::Closing => 3,
    }
}

const EXIT_CODE_RELOAD: i32 = 64;

const REQUIRED_UI_PROPERTIES: &[&str] = &[
    "mode",
    "spinner-angle",
    "progress",
    "fade",
    "spectrum",
    "text",
    "pre-listening",
    "closing-progress",
];

const FORMATTING_PROPERTY: &str = "formatting";

const OVERLAY_COMPONENT: &str = "Dictation";

const USER_UI_FILE: &str = "dictation.slint";

const BUILT_IN_UI_NAME: &str = "built-in dictation.slint";

const BUILT_IN_UI: &str = include_str!("../ui/dictation.slint");

struct CompiledOverlay {
    #[cfg(target_os = "linux")]
    compilation: slint_interpreter::CompilationResult,
    #[cfg(any(target_os = "macos", test))]
    definition: ComponentDefinition,
    themed: bool,
}

fn user_ui_file() -> Option<PathBuf> {
    get_ui_config_dir().map(|dir| dir.join(USER_UI_FILE))
}

fn load_overlay(user_ui: Option<&Path>) -> std::result::Result<CompiledOverlay, String> {
    if let Some(path) = user_ui.filter(|path| path.exists()) {
        let ui_file = path.to_string_lossy();
        match compile_overlay(&ui_file, None) {
            Ok(overlay) => {
                info!("Loaded UI from: {ui_file}");
                if !overlay.themed {
                    info!(
                        "{ui_file} does not declare <string> color-scheme and <color> \
                         accent-color, so it keeps its own colors instead of the desktop's"
                    );
                }
                return Ok(overlay);
            }
            Err(e) => error!("{e}; using the built-in UI instead"),
        }
    }
    let overlay = compile_overlay(BUILT_IN_UI_NAME, Some(BUILT_IN_UI.to_string()))?;
    info!("Loaded the built-in UI");
    Ok(overlay)
}

fn compile_overlay(
    ui_file: &str,
    source: Option<String>,
) -> std::result::Result<CompiledOverlay, String> {
    let compiler = slint_interpreter::Compiler::default();
    let compilation = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| format!("could not start the UI compile runtime: {e}"))?
        .block_on(async {
            match source {
                Some(source) => compiler.build_from_source(source, PathBuf::from(ui_file)).await,
                None => compiler.build_from_path(ui_file).await,
            }
        });

    let errors: Vec<String> = compilation
        .diagnostics()
        .filter(|d| d.level() == slint_interpreter::DiagnosticLevel::Error)
        .map(|d| d.to_string())
        .collect();
    if !errors.is_empty() {
        return Err(format!("UI '{ui_file}' failed to compile: {}", errors.join("; ")));
    }

    let definition = compilation
        .component(OVERLAY_COMPONENT)
        .ok_or_else(|| format!("UI '{ui_file}' defines no {OVERLAY_COMPONENT} component"))?;
    check_ui_contract(ui_file, &definition)?;
    let themed = declares_theme(&definition);
    Ok(CompiledOverlay {
        #[cfg(target_os = "linux")]
        compilation,
        #[cfg(any(target_os = "macos", test))]
        definition,
        themed,
    })
}

fn check_ui_contract(
    ui_file: &str,
    definition: &ComponentDefinition,
) -> std::result::Result<(), String> {
    let present: std::collections::HashSet<String> =
        definition.properties().map(|(name, _)| name.replace('-', "_")).collect();
    let missing: Vec<&str> = REQUIRED_UI_PROPERTIES
        .iter()
        .copied()
        .filter(|p| !present.contains(&p.replace('-', "_")))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "UI '{ui_file}' is missing required input properties {missing:?}; it has drifted \
             from the property contract. Add them to the file, or delete the file"
        ));
    }
    Ok(())
}

struct Spinner {
    angle: f32,
    last_frame: Instant,
}

impl Spinner {
    fn new(now: Instant) -> Self {
        Self { angle: 0.0, last_frame: now }
    }

    fn advance(&mut self, state: GuiState, now: Instant) -> f32 {
        if state_has_visible_animation(state) {
            self.angle =
                (self.angle + 360.0 * now.duration_since(self.last_frame).as_secs_f32()) % 360.0;
        }
        self.last_frame = now;
        self.angle
    }
}

fn set_ui_property(component: &ComponentInstance, name: &str, value: Value) {
    if let Err(e) = component.set_property(name, value) {
        debug!("Failed to set {}: {}", name, e);
    }
}

fn apply_state(
    component: &ComponentInstance,
    state: &SharedState,
    themed: bool,
    is_active: bool,
    spinner_angle: f32,
) {
    if themed {
        state.theme().apply(component);
    }
    let mode = if is_active { state_to_mode(state.gui_state) } else { 0 };
    set_ui_property(component, "mode", Value::Number(mode as f64));
    if !is_active {
        return;
    }

    set_ui_property(component, "spinner-angle", Value::Number(spinner_angle as f64));
    set_ui_property(component, "progress", Value::Number(state.typing_progress as f64));
    let formatting = Value::Bool(state.gui_state == GuiState::Formatting);
    let _ = component.set_property(FORMATTING_PROPERTY, formatting);

    if state.gui_state == GuiState::Listening || state.gui_state == GuiState::PreListening {
        let spectrum: [Value; 8] = std::array::from_fn(|band| {
            Value::Number(state.spectrum_values.get(band).copied().unwrap_or(0.0) as f64)
        });
        set_ui_property(component, "spectrum", Value::Model(spectrum.into()));
        set_ui_property(component, "text", Value::String(state.transcription.clone().into()));
        set_ui_property(component, "pre-listening", Value::Bool(state.pre_listening));
    }

    set_ui_property(component, "fade", Value::Number(state.fade as f64));

    if state.gui_state == GuiState::Closing {
        set_ui_property(
            component,
            "closing-progress",
            Value::Number(state.closing_progress as f64),
        );
    }
}

#[cfg(any(target_os = "macos", test))]
fn overlay_visible(state: GuiState) -> bool {
    state_to_mode(state) != 0
}

#[cfg(test)]
mod idle_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn hidden_and_event_driven_listening_do_not_run_a_frame_clock() {
        let scheduler = IdleScheduler::default();
        for state in [GuiState::Hidden, GuiState::PreListening, GuiState::Listening] {
            assert!(!state_has_visible_animation(state));
            assert_eq!(scheduler.decide(false, None), WaitDecision::Indefinite);
        }
    }

    #[test]
    fn spinner_states_request_frames_and_hidden_defrosts_on_one_edge() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let wake = WakeHandle::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        });
        assert!(wake.wake());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        assert!(wake.acknowledge());
        assert!(wake.wake());
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let scheduler = IdleScheduler::new(Duration::from_millis(16));
        for state in
            [GuiState::Transcribing, GuiState::Formatting, GuiState::Typing, GuiState::Closing]
        {
            assert!(state_has_visible_animation(state));
            assert_eq!(
                scheduler.decide(true, None),
                WaitDecision::Frame(Duration::from_millis(16))
            );
        }
    }

    #[test]
    fn hiding_the_overlay_forgets_the_text_it_showed() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (controls, control_rx) = broadcast::channel(8);
        let (_spectrum, spectrum_rx) = broadcast::channel(8);
        let (status_tx, mut statuses) = mpsc::channel(8);
        let shared = Arc::new(RwLock::new(SharedState::new(AppearancePreference::default())));
        spawn_channel_listener(
            control_rx,
            spectrum_rx,
            shared.clone(),
            status_tx,
            runtime.handle().clone(),
            UiClock::new(WakeHandle::new(|| {})),
        );

        let text = "Rewrite: selected text".to_string();
        controls
            .send(GuiControl::UpdateTranscription { text: text.clone(), is_final: false })
            .unwrap();
        controls.send(GuiControl::SetListening).unwrap();
        runtime.block_on(statuses.recv()).unwrap();
        assert_eq!(shared.read().unwrap().transcription, text);

        controls.send(GuiControl::SetHidden).unwrap();
        runtime.block_on(statuses.recv()).unwrap();
        assert_eq!(shared.read().unwrap().transcription, "");
    }

    #[test]
    fn the_overlay_is_visible_in_every_state_but_hidden() {
        assert!(!overlay_visible(GuiState::Hidden));
        for state in [
            GuiState::PreListening,
            GuiState::Listening,
            GuiState::Transcribing,
            GuiState::Formatting,
            GuiState::Typing,
            GuiState::Closing,
        ] {
            assert!(overlay_visible(state));
        }
    }

    const USER_COPY_MARKER: &str = "from-user-copy";

    fn user_copy(extra_properties: &str) -> String {
        format!(
            "export component Dictation inherits Window {{
                in property <bool> {USER_COPY_MARKER};
                in property <int> mode;
                in property <[float]> spectrum;
                in property <string> text;
                in property <bool> pre-listening;
                in property <float> fade;
                in property <float> closing-progress;
                {extra_properties}
            }}"
        )
    }

    fn current_user_copy() -> String {
        user_copy("in property <float> spinner-angle; in property <float> progress;")
    }

    fn shows_the_user_copy(user_ui: Option<&Path>) -> bool {
        let CompiledOverlay { definition, .. } =
            load_overlay(user_ui).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(check_ui_contract("loaded UI", &definition), Ok(()));
        let properties: Vec<String> = definition.properties().map(|(name, _)| name).collect();
        properties.iter().any(|name| name == USER_COPY_MARKER)
    }

    fn shows_the_user_copy_holding(source: &str) -> bool {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USER_UI_FILE);
        std::fs::write(&path, source).expect("write user copy");
        shows_the_user_copy(Some(&path))
    }

    #[test]
    fn a_fresh_install_without_a_user_copy_shows_the_built_in_ui() {
        assert!(!shows_the_user_copy(None));

        let dir = tempfile::tempdir().expect("temp dir");
        assert!(!shows_the_user_copy(Some(&dir.path().join(USER_UI_FILE))));
    }

    #[test]
    fn a_user_copy_that_keeps_the_contract_overrides_the_built_in_ui() {
        assert!(shows_the_user_copy_holding(&current_user_copy()));
    }

    #[test]
    fn a_stale_user_copy_missing_contract_properties_gives_way_to_the_built_in_ui() {
        assert!(!shows_the_user_copy_holding(&user_copy("")));
    }

    #[test]
    fn a_user_copy_that_does_not_compile_gives_way_to_the_built_in_ui() {
        let broken = current_user_copy().replace("in property <int> mode;", "in property <int");
        assert!(!shows_the_user_copy_holding(&broken));
    }

    #[test]
    fn a_user_copy_without_a_dictation_component_gives_way_to_the_built_in_ui() {
        let renamed = current_user_copy().replace("component Dictation", "component Other");
        assert!(!shows_the_user_copy_holding(&renamed));
    }

    #[test]
    fn a_user_copy_without_theme_properties_still_overrides_the_built_in_ui() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USER_UI_FILE);
        std::fs::write(&path, current_user_copy()).expect("write user copy");
        let overlay = load_overlay(Some(&path)).unwrap_or_else(|e| panic!("{e}"));
        assert!(overlay.definition.properties().any(|(name, _)| name == USER_COPY_MARKER));
        assert!(!overlay.themed);
    }

    #[test]
    fn a_user_copy_that_declares_the_theme_properties_follows_the_desktop() {
        let themed = user_copy(
            "in property <float> spinner-angle; in property <float> progress;
             in property <string> color-scheme; in property <color> accent-color;",
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USER_UI_FILE);
        std::fs::write(&path, themed).expect("write user copy");
        let overlay = load_overlay(Some(&path)).unwrap_or_else(|e| panic!("{e}"));
        assert!(overlay.definition.properties().any(|(name, _)| name == USER_COPY_MARKER));
        assert!(overlay.themed);
    }

    #[test]
    fn theme_properties_of_the_wrong_type_are_not_set() {
        let mistyped = user_copy(
            "in property <float> spinner-angle; in property <float> progress;
             in property <int> color-scheme; in property <color> accent-color;",
        );
        let overlay =
            compile_overlay("mistyped.slint", Some(mistyped)).unwrap_or_else(|e| panic!("{e}"));
        assert!(!overlay.themed);
    }

    const SHIPPED_UIS: [(&str, &str); 2] = [
        (BUILT_IN_UI_NAME, BUILT_IN_UI),
        ("style2-minimal.slint", include_str!("../ui/examples/style2-minimal.slint")),
    ];

    #[test]
    fn every_shipped_ui_is_a_frameless_dictation_window_with_the_full_contract() {
        for (ui_file, source) in SHIPPED_UIS {
            let overlay = compile_overlay(ui_file, Some(source.to_string()))
                .unwrap_or_else(|e| panic!("{e}"));
            assert!(overlay.themed, "{ui_file} ignores the desktop color scheme");
            assert!(source.contains("no-frame: true;"), "{ui_file} would show a title bar");
        }
    }

    #[test]
    fn every_shipped_ui_defaults_to_todays_dark_colors() {
        for (ui_file, source) in SHIPPED_UIS {
            assert!(
                source.contains("in property <string> color-scheme: \"dark\";"),
                "{ui_file} must start dark"
            );
            assert!(
                source.contains("in property <color> accent-color: transparent;"),
                "{ui_file} must start without an accent"
            );
        }
    }

    #[test]
    fn coarse_guard_shipped_uis_spell_no_white_black_or_hex_outside_the_theme_pair() {
        for (ui_file, source) in SHIPPED_UIS {
            let literal_colors: Vec<&str> = source
                .lines()
                .filter(|line| {
                    line.contains("white")
                        || line.contains("black")
                        || (line.contains('#') && !line.contains("light-scheme ? #"))
                })
                .collect();
            assert!(
                literal_colors.is_empty(),
                "{ui_file} seems to hardcode {literal_colors:?}. This text scan is a coarse guard \
                 that only sees white, black and hex outside `light-scheme ? #`, so it misses \
                 named colors, rgb() and Colors.*, and the theme render tests are the real check"
            );
        }
    }

    #[test]
    fn the_spinner_only_turns_while_an_animated_state_is_shown() {
        let start = Instant::now();
        let mut spinner = Spinner::new(start);
        assert_eq!(spinner.advance(GuiState::Listening, start + Duration::from_millis(250)), 0.0);
        assert_eq!(
            spinner.advance(GuiState::Transcribing, start + Duration::from_millis(500)),
            90.0
        );
        assert_eq!(spinner.advance(GuiState::Hidden, start + Duration::from_secs(5)), 90.0);
        assert_eq!(spinner.advance(GuiState::Typing, start + Duration::from_secs(6)), 90.0);
    }
}

#[cfg(test)]
mod theme_render_tests {
    use super::*;
    use slint::platform::software_renderer::{
        MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
    };
    use slint::platform::{Platform, WindowAdapter};
    use slint::{ComponentHandle, PhysicalSize, PlatformError};
    use std::collections::HashMap;
    use std::rc::Rc;
    use theme::DesktopAppearance;

    const WIDTH: u32 = 380;
    const HEIGHT: u32 = 90;
    const RED: Rgb = Rgb { red: 0xff, green: 0, blue: 0 };

    struct Headless(Rc<MinimalSoftwareWindow>);

    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(self.0.clone())
        }
    }

    fn render(
        window: &MinimalSoftwareWindow,
        definition: &ComponentDefinition,
        desktop: DesktopAppearance,
    ) -> Vec<PremultipliedRgbaColor> {
        let state = SharedState {
            gui_state: GuiState::Listening,
            spectrum_values: vec![1.0; 8],
            desktop_appearance: desktop,
            ..SharedState::default()
        };
        render_state(window, definition, &state)
    }

    fn render_state(
        window: &MinimalSoftwareWindow,
        definition: &ComponentDefinition,
        state: &SharedState,
    ) -> Vec<PremultipliedRgbaColor> {
        let instance = definition.create().expect("create the overlay");
        window.set_size(PhysicalSize::new(WIDTH, HEIGHT));
        apply_state(&instance, state, true, true, 0.0);
        instance.show().expect("show the overlay");
        let mut buffer = vec![PremultipliedRgbaColor::default(); (WIDTH * HEIGHT) as usize];
        window.request_redraw();
        assert!(window.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, WIDTH as usize);
        }));
        instance.hide().expect("hide the overlay");
        buffer
    }

    fn surface(buffer: &[PremultipliedRgbaColor]) -> (u8, u8, u8) {
        let mut counts: HashMap<(u8, u8, u8, u8), usize> = HashMap::new();
        for pixel in buffer.iter().filter(|pixel| pixel.alpha > 0) {
            *counts.entry((pixel.red, pixel.green, pixel.blue, pixel.alpha)).or_default() += 1;
        }
        let ((red, green, blue, _), _) =
            counts.into_iter().max_by_key(|(_, count)| *count).expect("the overlay drew nothing");
        (red, green, blue)
    }

    fn drawn_columns(buffer: &[PremultipliedRgbaColor]) -> Vec<usize> {
        (0..WIDTH as usize)
            .filter(|x| buffer.iter().skip(*x).step_by(WIDTH as usize).any(|p| p.alpha > 0))
            .collect()
    }

    fn bright_pixels_right_of_the_spinner(buffer: &[PremultipliedRgbaColor]) -> usize {
        let first = drawn_columns(buffer)[0] + 60;
        buffer
            .iter()
            .enumerate()
            .filter(|(i, p)| i % WIDTH as usize >= first && p.red > 150)
            .count()
    }

    fn assert_formatting_label(
        window: &MinimalSoftwareWindow,
        ui_file: &str,
        definition: &ComponentDefinition,
        has_label: bool,
    ) {
        let draw = |gui_state| {
            render_state(window, definition, &SharedState { gui_state, ..SharedState::default() })
        };
        let transcribing = draw(GuiState::Transcribing);
        let formatting = draw(GuiState::Formatting);
        assert!(drawn_columns(&transcribing).len() <= 60, "{ui_file} spinner is too wide");
        if has_label {
            assert!(drawn_columns(&formatting).len() > 120, "{ui_file} has no room for the label");
            assert!(
                bright_pixels_right_of_the_spinner(&formatting) > 50,
                "{ui_file} drew no label"
            );
        } else {
            let same = formatting.iter().zip(&transcribing).all(|(a, b)| {
                (a.red, a.green, a.blue, a.alpha) == (b.red, b.green, b.blue, b.alpha)
            });
            assert!(same, "{ui_file} must keep its plain spinner");
        }
    }

    fn red_pixels(buffer: &[PremultipliedRgbaColor]) -> usize {
        buffer.iter().filter(|p| p.red > 150 && p.green < 40 && p.blue < 40).count()
    }

    #[test]
    fn shipped_uis_draw_their_colors_and_only_the_built_in_one_labels_formatting() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Headless(window.clone())))
            .expect("headless platform");

        for (ui_file, source) in [
            (BUILT_IN_UI_NAME, BUILT_IN_UI),
            ("style2-minimal.slint", include_str!("../ui/examples/style2-minimal.slint")),
        ] {
            let overlay = compile_overlay(ui_file, Some(source.to_string()))
                .unwrap_or_else(|e| panic!("{e}"));

            let fallback = render(&window, &overlay.definition, DesktopAppearance::default());
            let (red, green, blue) = surface(&fallback);
            assert!(
                red < 10 && green < 10 && blue < 10,
                "{ui_file} fallback surface {red},{green},{blue}"
            );
            assert_eq!(red_pixels(&fallback), 0, "{ui_file} drew an accent without one");

            let light = DesktopAppearance { scheme: Some(ColorScheme::Light), accent: None };
            let (red, green, blue) = surface(&render(&window, &overlay.definition, light));
            assert!(
                red > 200 && green > 200 && blue > 200,
                "{ui_file} light surface {red},{green},{blue}"
            );

            let accented = DesktopAppearance { scheme: None, accent: Some(RED) };
            let drawn = render(&window, &overlay.definition, accented);
            assert!(red_pixels(&drawn) > 100, "{ui_file} ignored the accent color");

            let has_label = ui_file == BUILT_IN_UI_NAME;
            assert_formatting_label(&window, ui_file, &overlay.definition, has_label);
        }
    }
}
