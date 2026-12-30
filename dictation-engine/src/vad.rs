use anyhow::Result;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use tracing::{info, warn};

pub const SILERO: &str = "silero";
pub const DB_THRESHOLD: &str = "db-threshold";

pub trait VoiceActivityDetector: Send + Sync {
    fn process(&mut self, samples: &[i16]) -> Result<bool>;

    fn reset(&mut self);

    fn name(&self) -> &'static str;
}

pub type SharedVad = Arc<Mutex<Box<dyn VoiceActivityDetector>>>;

fn lock(vad: &SharedVad) -> MutexGuard<'_, Box<dyn VoiceActivityDetector>> {
    vad.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VadSettings {
    pub silero_enabled: bool,
    pub silero_threshold: f32,
    pub silence_threshold_db: f32,
    pub sample_rate: u32,
}

impl VadSettings {
    pub fn silero_supports_sample_rate(&self) -> bool {
        matches!(self.sample_rate, 8000 | 16000)
    }

    pub fn wants_silero(&self) -> bool {
        self.silero_enabled && self.silero_supports_sample_rate()
    }

    pub fn fallback(&self) -> Box<dyn VoiceActivityDetector> {
        Box::new(DbThresholdVad::new(self.silence_threshold_db))
    }

    pub fn shared_fallback(&self) -> SharedVad {
        Arc::new(Mutex::new(self.fallback()))
    }
}

pub struct DbThresholdVad {
    threshold_db: f32,
}

impl DbThresholdVad {
    pub fn new(threshold_db: f32) -> Self {
        Self { threshold_db }
    }

    pub fn is_above_threshold(&self, samples: &[i16]) -> bool {
        Self::rms_to_db(Self::calculate_rms(samples)) > self.threshold_db
    }

    fn calculate_rms(samples: &[i16]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|&s| (s as f64).powi(2)).sum();
        (sum / samples.len() as f64).sqrt() as f32
    }

    fn rms_to_db(rms: f32) -> f32 {
        if rms <= 0.0 {
            return -100.0;
        }
        20.0 * (rms / 32768.0).log10()
    }
}

impl VoiceActivityDetector for DbThresholdVad {
    fn process(&mut self, samples: &[i16]) -> Result<bool> {
        Ok(self.is_above_threshold(samples))
    }

    fn reset(&mut self) {}

    fn name(&self) -> &'static str {
        DB_THRESHOLD
    }
}

pub mod silero {
    use super::*;
    use anyhow::Context as _;
    use ort::session::{builder::GraphOptimizationLevel, Session};
    use ort::value::Value;
    use sha2::{Digest, Sha256};
    use std::path::Path;
    use std::time::Duration;

    pub const MODEL_FILE: &str = "silero_vad.onnx";
    const MODEL_URL: &str =
        "https://github.com/snakers4/silero-vad/raw/v6.2/src/silero_vad/data/silero_vad.onnx";
    const MODEL_SHA256: &str = "1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3";
    const STATE_SHAPE: (usize, usize, usize) = (2, 1, 128);
    const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
    const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10);

    #[derive(Debug)]
    pub struct RuntimeUnavailable;

    impl fmt::Display for RuntimeUnavailable {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "ONNX Runtime failed to initialize")
        }
    }

    impl std::error::Error for RuntimeUnavailable {}

    pub struct Framer {
        window: usize,
        context: Vec<f32>,
        pending: Vec<f32>,
    }

    impl Framer {
        pub fn for_sample_rate(sample_rate: u32) -> Self {
            let (window, context) = if sample_rate == 8000 { (256, 32) } else { (512, 64) };
            Self { window, context: vec![0.0; context], pending: Vec::with_capacity(window * 2) }
        }

        pub fn push(&mut self, samples: &[i16]) {
            self.pending.extend(samples.iter().map(|&s| s as f32 / 32768.0));
        }

        pub fn next_frame(&mut self) -> Option<Vec<f32>> {
            if self.pending.len() < self.window {
                return None;
            }
            let mut frame = Vec::with_capacity(self.context.len() + self.window);
            frame.extend_from_slice(&self.context);
            frame.extend(self.pending.drain(..self.window));
            let context_start = frame.len() - self.context.len();
            self.context.copy_from_slice(&frame[context_start..]);
            Some(frame)
        }

        pub fn reset(&mut self) {
            self.context.fill(0.0);
            self.pending.clear();
        }
    }

    pub struct SileroVadDetector {
        session: Session,
        threshold: f32,
        sample_rate: i64,
        state: Vec<f32>,
        frames: Framer,
        speaking: bool,
    }

    impl SileroVadDetector {
        pub fn new(model_path: &Path, threshold: f32, sample_rate: u32) -> Result<Self> {
            let session = Session::builder()?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_intra_threads(1)?
                .with_inter_threads(1)?
                .commit_from_file(model_path)?;

            Ok(Self {
                session,
                threshold,
                sample_rate: sample_rate as i64,
                state: Self::initial_state(),
                frames: Framer::for_sample_rate(sample_rate),
                speaking: false,
            })
        }

        fn initial_state() -> Vec<f32> {
            vec![0.0; STATE_SHAPE.0 * STATE_SHAPE.1 * STATE_SHAPE.2]
        }

        pub fn speech_probability(&mut self, frame: Vec<f32>) -> Result<f32> {
            let input =
                Value::from_array(ndarray::Array2::from_shape_vec((1, frame.len()), frame)?)?;
            let state = Value::from_array(ndarray::Array3::from_shape_vec(
                STATE_SHAPE,
                self.state.clone(),
            )?)?;
            let sample_rate = Value::from_array(ndarray::arr0(self.sample_rate))?;

            let outputs = self.session.run(ort::inputs![
                "input" => input,
                "state" => state,
                "sr" => sample_rate,
            ])?;

            let (_, probability) = outputs["output"].try_extract_tensor::<f32>()?;
            let probability = *probability.first().context("Silero returned no probability")?;
            let (_, next_state) = outputs["stateN"].try_extract_tensor::<f32>()?;
            anyhow::ensure!(
                next_state.len() == self.state.len(),
                "Silero returned a state of {} values, expected {}",
                next_state.len(),
                self.state.len()
            );
            self.state.copy_from_slice(next_state);
            Ok(probability)
        }
    }

    impl VoiceActivityDetector for SileroVadDetector {
        fn process(&mut self, samples: &[i16]) -> Result<bool> {
            self.frames.push(samples);

            let mut verdict = None;
            while let Some(frame) = self.frames.next_frame() {
                let is_speech = self.speech_probability(frame)? > self.threshold;
                verdict = Some(verdict.unwrap_or(false) || is_speech);
            }
            if let Some(verdict) = verdict {
                self.speaking = verdict;
            }
            Ok(self.speaking)
        }

        fn reset(&mut self) {
            self.frames.reset();
            self.state = Self::initial_state();
            self.speaking = false;
        }

        fn name(&self) -> &'static str {
            SILERO
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    pub fn model_is_current(model_path: &Path) -> bool {
        std::fs::read(model_path).map(|bytes| sha256_hex(&bytes) == MODEL_SHA256).unwrap_or(false)
    }

    pub fn ensure_model(model_dir: &Path) -> Result<PathBuf> {
        let model_path = model_dir.join(MODEL_FILE);
        if model_is_current(&model_path) {
            return Ok(model_path);
        }
        if model_path.exists() {
            warn!(
                "Silero VAD model at {} is not the pinned release, downloading it again",
                model_path.display()
            );
        }

        std::fs::create_dir_all(model_dir)?;
        info!("Downloading the Silero VAD model from {}", MODEL_URL);
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
            .timeout(DOWNLOAD_TIMEOUT)
            .build()?;
        let bytes = client.get(MODEL_URL).send()?.error_for_status()?.bytes()?;
        let actual = sha256_hex(&bytes);
        anyhow::ensure!(
            actual == MODEL_SHA256,
            "downloaded Silero VAD model has SHA-256 {actual}, expected {MODEL_SHA256}"
        );

        let partial = model_dir.join(format!("{MODEL_FILE}.part"));
        std::fs::write(&partial, &bytes)?;
        std::fs::rename(&partial, &model_path)?;
        info!("Silero VAD model saved to {}", model_path.display());
        Ok(model_path)
    }

    pub fn load(model_dir: &Path, settings: &VadSettings) -> Result<SileroVadDetector> {
        let model_path = ensure_model(model_dir)?;
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            SileroVadDetector::new(&model_path, settings.silero_threshold, settings.sample_rate)
        }))
        .unwrap_or_else(|_| Err(RuntimeUnavailable.into()))
    }
}

pub fn silero_model_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("voice-dictation").join("models")
}

pub fn silero_model_path() -> PathBuf {
    silero_model_dir().join(silero::MODEL_FILE)
}

pub fn create_vad(settings: &VadSettings) -> Box<dyn VoiceActivityDetector> {
    if !settings.silero_enabled {
        return settings.fallback();
    }
    if !settings.silero_supports_sample_rate() {
        warn!(
            "Silero VAD needs an 8000 or 16000 Hz sample rate, not {}; using the dB threshold",
            settings.sample_rate
        );
        return settings.fallback();
    }
    match silero::load(&silero_model_dir(), settings) {
        Ok(detector) => Box::new(detector),
        Err(e) => {
            warn!("Silero VAD is unavailable, using the dB threshold instead: {:#}", e);
            settings.fallback()
        }
    }
}

#[derive(Debug, Default)]
pub struct SpeechTracker {
    total: u64,
    speech: u64,
    first_speech: Option<u64>,
    last_speech_end: Option<u64>,
}

impl SpeechTracker {
    pub fn observe(&mut self, len: usize, is_speech: bool) {
        let start = self.total;
        self.total += len as u64;
        if is_speech {
            self.speech += len as u64;
            self.first_speech.get_or_insert(start);
            self.last_speech_end = Some(self.total);
        }
    }

    pub fn total_samples(&self) -> u64 {
        self.total
    }

    pub fn speech_samples(&self) -> u64 {
        self.speech
    }

    pub fn leading_silence(&self) -> Option<u64> {
        self.first_speech
    }

    pub fn trailing_silence(&self) -> Option<u64> {
        self.last_speech_end.map(|end| self.total - end)
    }

    pub fn summary(&self, sample_rate: u32) -> String {
        let ms = |samples: u64| samples * 1000 / u64::from(sample_rate.max(1));
        match (self.leading_silence(), self.trailing_silence()) {
            (Some(leading), Some(trailing)) => format!(
                "{}ms captured, {}ms speech, {}ms leading / {}ms trailing silence",
                ms(self.total),
                ms(self.speech),
                ms(leading),
                ms(trailing)
            ),
            _ => format!("{}ms captured, no speech detected", ms(self.total)),
        }
    }
}

pub struct SessionVad {
    detector: SharedVad,
    silence_threshold_db: f32,
    name: &'static str,
    segments_at_pauses: bool,
    tracker: SpeechTracker,
}

impl SessionVad {
    pub fn begin(
        detector: &SharedVad,
        silence_threshold_db: f32,
        segments_at_pauses: bool,
    ) -> Self {
        let name = {
            let mut detector = lock(detector);
            detector.reset();
            detector.name()
        };
        Self {
            detector: Arc::clone(detector),
            silence_threshold_db,
            name,
            segments_at_pauses,
            tracker: SpeechTracker::default(),
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn tracker(&self) -> &SpeechTracker {
        &self.tracker
    }

    pub fn observe(&mut self, samples: &[i16]) -> Option<bool> {
        let mut detector = lock(&self.detector);
        let is_speech = match detector.process(samples) {
            Ok(is_speech) => is_speech,
            Err(e) => {
                warn!(
                    "{} VAD failed, using the dB threshold from here on: {:#}",
                    detector.name(),
                    e
                );
                let fallback = DbThresholdVad::new(self.silence_threshold_db);
                let is_speech = fallback.is_above_threshold(samples);
                *detector = Box::new(fallback);
                self.name = DB_THRESHOLD;
                is_speech
            }
        };
        drop(detector);
        self.tracker.observe(samples.len(), is_speech);
        (self.segments_at_pauses && self.name == SILERO).then_some(is_speech)
    }

    pub fn summary(&self, sample_rate: u32) -> String {
        format!("{}: {}", self.name, self.tracker.summary(sample_rate))
    }
}

pub struct AudibleGate {
    level: DbThresholdVad,
    held: Vec<i16>,
    open: bool,
}

impl AudibleGate {
    pub fn new(silence_threshold_db: f32) -> Self {
        Self { level: DbThresholdVad::new(silence_threshold_db), held: Vec::new(), open: false }
    }

    pub fn admit(&mut self, samples: Vec<i16>) -> Option<Vec<i16>> {
        if self.open {
            return Some(samples);
        }
        let audible = self.level.is_above_threshold(&samples);
        self.held.extend(samples);
        if !audible {
            return None;
        }
        self.open = true;
        Some(std::mem::take(&mut self.held))
    }
}

#[derive(Debug)]
pub struct VadReport {
    pub settings: VadSettings,
    pub model_path: PathBuf,
    pub model_ready: bool,
    pub active: Option<&'static str>,
}

impl VadReport {
    pub fn inspect(settings: VadSettings) -> Self {
        let model_path = silero_model_path();
        let model_ready = silero::model_is_current(&model_path);
        let active =
            (model_ready || !settings.wants_silero()).then(|| create_vad(&settings).name());
        Self { settings, model_path, model_ready, active }
    }
}

impl fmt::Display for VadReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let settings = &self.settings;
        writeln!(
            f,
            "  Silero:    {}",
            if settings.silero_enabled { "enabled" } else { "disabled (vad_enabled = false)" }
        )?;
        writeln!(
            f,
            "  Model:     {} ({})",
            self.model_path.display(),
            if self.model_ready { "found" } else { "MISSING, the daemon downloads it on start" }
        )?;
        match self.active {
            Some(SILERO) => writeln!(
                f,
                "  Active:    {} (speech probability above {})",
                SILERO, settings.silero_threshold
            )?,
            Some(name) => writeln!(
                f,
                "  Active:    {} (level above {:.1} dB)",
                name, settings.silence_threshold_db
            )?,
            None => writeln!(f, "  Active:    decided once the daemon has downloaded the model")?,
        }
        if settings.silero_enabled && !settings.silero_supports_sample_rate() {
            writeln!(
                f,
                "  Silero needs an 8000 or 16000 Hz sample rate, not {}",
                settings.sample_rate
            )?;
        } else if settings.silero_enabled && self.active == Some(DB_THRESHOLD) {
            writeln!(f, "  Silero could not load; check that the ONNX Runtime is installed")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(silero_enabled: bool, sample_rate: u32) -> VadSettings {
        VadSettings {
            silero_enabled,
            silero_threshold: 0.5,
            silence_threshold_db: -40.0,
            sample_rate,
        }
    }

    fn tone(len: usize) -> Vec<i16> {
        (0..len).map(|i| ((i % 100) * 300) as i16).collect()
    }

    struct FailingVad;

    impl VoiceActivityDetector for FailingVad {
        fn process(&mut self, _samples: &[i16]) -> Result<bool> {
            anyhow::bail!("inference failed")
        }

        fn reset(&mut self) {}

        fn name(&self) -> &'static str {
            SILERO
        }
    }

    #[test]
    fn test_db_threshold_vad_silence() {
        let mut vad = DbThresholdVad::new(-40.0);
        let silence = vec![0i16; 512];
        assert!(!vad.process(&silence).unwrap());
    }

    #[test]
    fn test_db_threshold_vad_loud() {
        let mut vad = DbThresholdVad::new(-40.0);
        assert!(vad.process(&tone(512)).unwrap());
    }

    #[test]
    fn test_db_threshold_vad_reset() {
        let mut vad = DbThresholdVad::new(-40.0);
        vad.reset();
    }

    #[test]
    fn test_create_vad_disabled_is_db_threshold() {
        let mut vad = create_vad(&settings(false, 16000));
        assert_eq!(vad.name(), DB_THRESHOLD);
        assert!(!vad.process(&[0i16; 512]).unwrap());
    }

    #[test]
    fn test_create_vad_skips_silero_at_unsupported_sample_rate() {
        let unsupported = settings(true, 44100);
        assert!(!unsupported.wants_silero());
        assert_eq!(create_vad(&unsupported).name(), DB_THRESHOLD);
        assert!(settings(true, 16000).wants_silero());
        assert!(settings(true, 8000).wants_silero());
    }

    #[test]
    fn test_rms_calculation() {
        let samples = vec![100i16; 100];
        let rms = DbThresholdVad::calculate_rms(&samples);
        assert!((rms - 100.0).abs() < 0.1);
    }

    #[test]
    fn test_rms_to_db() {
        let db = DbThresholdVad::rms_to_db(32768.0);
        assert!((db - 0.0).abs() < 0.1);

        let db = DbThresholdVad::rms_to_db(0.0);
        assert!(db < -90.0);
    }

    #[test]
    fn test_framer_prepends_context_from_previous_window() {
        let mut framer = silero::Framer::for_sample_rate(16000);
        let samples: Vec<i16> = (1..=1200).collect();
        framer.push(&samples);

        let first = framer.next_frame().unwrap();
        assert_eq!(first.len(), 576);
        assert!(first[..64].iter().all(|&s| s == 0.0));
        assert_eq!(first[64], 1.0 / 32768.0);

        let second = framer.next_frame().unwrap();
        assert_eq!(second.len(), 576);
        assert_eq!(second[..64], first[512..]);
        assert_eq!(second[64], 513.0 / 32768.0);

        assert!(framer.next_frame().is_none());
        framer.push(&samples[..336]);
        let third = framer.next_frame().unwrap();
        assert_eq!(third[64], 1025.0 / 32768.0);
    }

    #[test]
    fn test_framer_uses_short_windows_at_8khz() {
        let mut framer = silero::Framer::for_sample_rate(8000);
        framer.push(&[1i16; 256]);
        assert_eq!(framer.next_frame().unwrap().len(), 288);
    }

    #[test]
    fn test_framer_reset_drops_context_and_pending() {
        let mut framer = silero::Framer::for_sample_rate(16000);
        framer.push(&[1000i16; 700]);
        framer.next_frame().unwrap();
        framer.reset();
        assert!(framer.next_frame().is_none());
        framer.push(&[1000i16; 512]);
        assert!(framer.next_frame().unwrap()[..64].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn test_speech_tracker_offsets() {
        let mut tracker = SpeechTracker::default();
        tracker.observe(1600, false);
        tracker.observe(800, true);
        tracker.observe(800, false);
        tracker.observe(800, true);
        tracker.observe(3200, false);
        assert_eq!(tracker.total_samples(), 7200);
        assert_eq!(tracker.speech_samples(), 1600);
        assert_eq!(tracker.leading_silence(), Some(1600));
        assert_eq!(tracker.trailing_silence(), Some(3200));
        assert_eq!(
            tracker.summary(16000),
            "450ms captured, 100ms speech, 100ms leading / 200ms trailing silence"
        );
    }

    #[test]
    fn test_speech_tracker_no_speech() {
        let mut tracker = SpeechTracker::default();
        tracker.observe(16000, false);
        assert_eq!(tracker.leading_silence(), None);
        assert_eq!(tracker.trailing_silence(), None);
        assert_eq!(tracker.summary(16000), "1000ms captured, no speech detected");
    }

    #[test]
    fn test_session_vad_resets_detector_and_tracks_speech() {
        let shared = settings(false, 16000).shared_fallback();
        let mut session = SessionVad::begin(&shared, -40.0, true);
        session.observe(&[0i16; 1600]);
        session.observe(&tone(1600));
        session.observe(&[0i16; 800]);
        assert_eq!(session.name(), DB_THRESHOLD);
        assert_eq!(
            session.summary(16000),
            "db-threshold: 250ms captured, 100ms speech, 100ms leading / 50ms trailing silence"
        );
    }

    struct ScriptedSilero;

    impl VoiceActivityDetector for ScriptedSilero {
        fn process(&mut self, samples: &[i16]) -> Result<bool> {
            Ok(samples.iter().any(|&s| s != 0))
        }

        fn reset(&mut self) {}

        fn name(&self) -> &'static str {
            SILERO
        }
    }

    #[test]
    fn test_session_vad_gives_segmenting_verdicts_only_from_silero() {
        let silero: SharedVad = Arc::new(Mutex::new(Box::new(ScriptedSilero)));
        let mut session = SessionVad::begin(&silero, -40.0, true);
        assert_eq!(session.observe(&tone(1600)), Some(true));
        assert_eq!(session.observe(&[0i16; 1600]), Some(false));

        let db = settings(false, 16000).shared_fallback();
        let mut session = SessionVad::begin(&db, -40.0, true);
        assert_eq!(session.observe(&tone(1600)), None);
        assert_eq!(session.observe(&[0i16; 1600]), None);
    }

    #[test]
    fn test_session_vad_replaces_failing_detector_with_db_threshold() {
        let shared: SharedVad = Arc::new(Mutex::new(Box::new(FailingVad)));
        let mut session = SessionVad::begin(&shared, -40.0, true);
        assert_eq!(session.name(), SILERO);

        assert_eq!(session.observe(&tone(1600)), None);
        assert_eq!(session.observe(&[0i16; 1600]), None);

        assert_eq!(session.name(), DB_THRESHOLD);
        assert_eq!(lock(&shared).name(), DB_THRESHOLD);
        assert_eq!(session.tracker().speech_samples(), 1600);
        assert_eq!(session.tracker().total_samples(), 3200);
    }

    #[test]
    fn test_audible_gate_forwards_nothing_for_a_silent_session() {
        let mut gate = AudibleGate::new(-60.0);
        for _ in 0..50 {
            assert!(gate.admit(vec![0i16; 480]).is_none());
        }
    }

    #[test]
    fn test_audible_gate_keeps_every_sample_once_audio_is_heard() {
        let mut gate = AudibleGate::new(-60.0);
        let chunks = [
            vec![0i16; 480],
            vec![0i16; 480],
            tone(480),
            vec![0i16; 480],
            vec![0i16; 480],
            vec![0i16; 480],
            tone(480),
            vec![0i16; 480],
        ];
        let fed: Vec<i16> = chunks.concat();

        let forwarded: Vec<i16> =
            chunks.into_iter().filter_map(|chunk| gate.admit(chunk)).flatten().collect();

        assert_eq!(forwarded, fed);
    }

    #[test]
    fn test_audible_gate_releases_leading_silence_with_first_audible_chunk() {
        let mut gate = AudibleGate::new(-60.0);
        assert!(gate.admit(vec![0i16; 480]).is_none());
        assert!(gate.admit(vec![0i16; 480]).is_none());
        assert_eq!(gate.admit(tone(480)).unwrap().len(), 1440);
        assert_eq!(gate.admit(vec![0i16; 480]).unwrap().len(), 480);
    }
}
