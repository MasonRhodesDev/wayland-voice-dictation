use anyhow::Result;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{debug, error, warn};

use crate::post_processing::{Stage, LOCAL_MODEL_STAGES};

const MIN_AUDIO_SAMPLES: usize = 2400;
const RETRANSCRIBE_THRESHOLD: usize = 4800;
const PARTIAL_TICK: Duration = Duration::from_millis(200);
const SEGMENT_PAUSE_MS: u32 = 500;
const LONG_SEGMENT_MS: u32 = 20_000;
const LONG_SEGMENT_PAUSE_MS: u32 = 250;

#[derive(Debug, Clone)]
pub enum TranscriptEvent {
    Partial(String),
    Final(String),
    Error(EngineError),
}

#[derive(Debug, Clone)]
pub enum EngineError {
    Transcription(String),
    Backend(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Transcription(m) => write!(f, "transcription error: {m}"),
            EngineError::Backend(m) => write!(f, "backend error: {m}"),
        }
    }
}
impl std::error::Error for EngineError {}

pub type EventStream = tokio_mpsc::UnboundedReceiver<TranscriptEvent>;

pub trait StreamingEngine: Send + Sync {
    fn process_audio(&self, samples: &[i16]) -> Result<()>;

    fn process_audio_with_vad(&self, samples: &[i16], is_speech: Option<bool>) -> Result<()> {
        let _ = is_speech;
        self.process_audio(samples)
    }

    fn subscribe(&self) -> EventStream;

    fn finish(&self);

    fn reset(&self);

    fn get_audio_buffer(&self) -> Vec<i16>;

    fn default_stages(&self) -> Vec<Stage>;
}

pub trait LocalModel: Send + Sync {
    fn transcribe(&self, samples: &[i16]) -> Result<String>;
}

enum Ctrl {
    Audio,
    Finish,
    Shutdown,
}

#[derive(Debug)]
struct Segmenter {
    sample_rate: u32,
    observed: usize,
    open_start: usize,
    last_speech_end: Option<usize>,
    closed: Vec<Range<usize>>,
}

impl Segmenter {
    fn new(sample_rate: u32) -> Self {
        Self { sample_rate, observed: 0, open_start: 0, last_speech_end: None, closed: Vec::new() }
    }

    fn samples(&self, ms: u32) -> usize {
        (u64::from(self.sample_rate) * u64::from(ms) / 1000) as usize
    }

    fn observe(&mut self, len: usize, is_speech: Option<bool>) {
        self.observed += len;
        let end = self.observed;
        let Some(speech_end) = self.last_speech_end else {
            if is_speech == Some(true) {
                self.last_speech_end = Some(end);
            }
            return;
        };
        if is_speech != Some(false) {
            self.last_speech_end = Some(end);
            return;
        }
        let pause = if speech_end - self.open_start >= self.samples(LONG_SEGMENT_MS) {
            self.samples(LONG_SEGMENT_PAUSE_MS)
        } else {
            self.samples(SEGMENT_PAUSE_MS)
        };
        if end - speech_end < pause {
            return;
        }
        let cut = speech_end + pause / 2;
        let margin = pause / 5;
        self.closed.push(self.open_start..cut + margin);
        self.open_start = cut - margin;
        self.last_speech_end = None;
    }

    fn open_has_speech(&self) -> bool {
        self.closed.is_empty() || self.last_speech_end.is_some()
    }
}

struct Shared {
    audio: Vec<i16>,
    segments: Segmenter,
    session: u64,
}

impl Shared {
    fn tail(&self, progress: &Progress) -> Option<&[i16]> {
        if !progress.segmenting {
            return Some(&self.audio);
        }
        self.segments.open_has_speech().then(|| &self.audio[self.segments.open_start..])
    }
}

pub struct LocalEngineDriver {
    shared: Arc<Mutex<Shared>>,
    event_tx: Arc<Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>>,
    ctrl_tx: Sender<Ctrl>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl LocalEngineDriver {
    pub fn new(model: Arc<dyn LocalModel>, sample_rate: u32) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            audio: Vec::new(),
            segments: Segmenter::new(sample_rate),
            session: 0,
        }));
        let event_tx: Arc<Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>> =
            Arc::new(Mutex::new(None));
        let (ctrl_tx, ctrl_rx) = unbounded();

        let worker = {
            let shared = Arc::clone(&shared);
            let event_tx = Arc::clone(&event_tx);
            std::thread::Builder::new()
                .name("local-engine-driver".into())
                .spawn(move || run_worker(model, shared, event_tx, ctrl_rx))
                .expect("failed to spawn LocalEngineDriver worker thread")
        };

        Self { shared, event_tx, ctrl_tx, worker: Mutex::new(Some(worker)) }
    }
}

impl StreamingEngine for LocalEngineDriver {
    fn process_audio(&self, samples: &[i16]) -> Result<()> {
        self.process_audio_with_vad(samples, None)
    }

    fn process_audio_with_vad(&self, samples: &[i16], is_speech: Option<bool>) -> Result<()> {
        {
            let mut shared = self
                .shared
                .lock()
                .map_err(|e| anyhow::anyhow!("audio buffer lock poisoned: {e}"))?;
            shared.audio.extend_from_slice(samples);
            shared.segments.observe(samples.len(), is_speech);
        }
        let _ = self.ctrl_tx.send(Ctrl::Audio);
        Ok(())
    }

    fn subscribe(&self) -> EventStream {
        let (tx, rx) = tokio_mpsc::unbounded_channel();
        if let Ok(mut slot) = self.event_tx.lock() {
            *slot = Some(tx);
        }
        rx
    }

    fn finish(&self) {
        let _ = self.ctrl_tx.send(Ctrl::Finish);
    }

    fn reset(&self) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.audio.clear();
            shared.segments = Segmenter::new(shared.segments.sample_rate);
            shared.session += 1;
        }
        if let Ok(mut slot) = self.event_tx.lock() {
            *slot = None;
        }
    }

    fn get_audio_buffer(&self) -> Vec<i16> {
        self.shared.lock().map(|s| s.audio.clone()).unwrap_or_default()
    }

    fn default_stages(&self) -> Vec<Stage> {
        LOCAL_MODEL_STAGES.to_vec()
    }
}

impl Drop for LocalEngineDriver {
    fn drop(&mut self) {
        let _ = self.ctrl_tx.send(Ctrl::Shutdown);
        if let Ok(mut w) = self.worker.lock() {
            if let Some(handle) = w.take() {
                let _ = handle.join();
            }
        }
    }
}

fn emit(
    slot: &Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>,
    event: TranscriptEvent,
) {
    if let Ok(guard) = slot.lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(event);
        }
    }
}

fn transcribe_catching_panics(model: &dyn LocalModel, audio: &[i16]) -> Result<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| model.transcribe(audio)))
        .unwrap_or_else(|panic| {
            let message = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            anyhow::bail!("model panicked on {} samples: {message}", audio.len())
        })
}

struct Progress {
    session: u64,
    frozen: Vec<String>,
    segmenting: bool,
    last_len: usize,
}

impl Progress {
    fn new(session: u64) -> Self {
        Self { session, frozen: Vec::new(), segmenting: true, last_len: 0 }
    }

    fn text_with(&self, tail: &str) -> String {
        self.frozen
            .iter()
            .map(String::as_str)
            .chain([tail])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn freeze(&mut self, model: &dyn LocalModel, segments: Vec<Vec<i16>>) -> bool {
        let any = !segments.is_empty();
        for audio in segments {
            match transcribe_catching_panics(model, &audio) {
                Ok(text) => {
                    debug!(
                        "driver: froze segment {} ({} samples) -> {:?}",
                        self.frozen.len(),
                        audio.len(),
                        text
                    );
                    self.frozen.push(text);
                }
                Err(e) => {
                    warn!(
                        "driver: segment {} failed, transcribing the whole session instead: {e:#}",
                        self.frozen.len()
                    );
                    self.frozen.clear();
                    self.segmenting = false;
                    break;
                }
            }
        }
        any
    }
}

fn unfrozen_segments(shared: &Mutex<Shared>, progress: &mut Progress) -> Option<Vec<Vec<i16>>> {
    let Ok(shared) = shared.lock() else {
        error!("driver: audio buffer lock poisoned; stopping worker");
        return None;
    };
    if shared.session != progress.session {
        *progress = Progress::new(shared.session);
    }
    if !progress.segmenting {
        return Some(Vec::new());
    }
    Some(
        shared.segments.closed[progress.frozen.len()..]
            .iter()
            .map(|range| shared.audio[range.clone()].to_vec())
            .collect(),
    )
}

enum Next {
    Transcribe { len: usize, tail: Option<Vec<i16>> },
    Skip,
    Stop,
}

fn next_tail(shared: &Mutex<Shared>, progress: &Progress, due: impl FnOnce(usize) -> bool) -> Next {
    let Ok(shared) = shared.lock() else {
        error!("driver: audio buffer lock poisoned; stopping worker");
        return Next::Stop;
    };
    let len = shared.audio.len();
    if shared.session != progress.session || !due(len) {
        return Next::Skip;
    }
    Next::Transcribe { len, tail: shared.tail(progress).map(<[i16]>::to_vec) }
}

fn run_worker(
    model: Arc<dyn LocalModel>,
    shared: Arc<Mutex<Shared>>,
    event_tx: Arc<Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>>,
    ctrl_rx: Receiver<Ctrl>,
) {
    let model = model.as_ref();
    let mut progress = Progress::new(0);
    let transcription_error =
        |e: anyhow::Error| TranscriptEvent::Error(EngineError::Transcription(e.to_string()));

    loop {
        let finishing = match ctrl_rx.recv_timeout(PARTIAL_TICK) {
            Ok(Ctrl::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Ctrl::Finish) => true,
            Ok(Ctrl::Audio) | Err(RecvTimeoutError::Timeout) => false,
        };

        let Some(segments) = unfrozen_segments(&shared, &mut progress) else { break };
        let froze = progress.freeze(model, segments);

        let last_len = progress.last_len;
        let due = |len: usize| {
            finishing
                || (len >= MIN_AUDIO_SAMPLES && (froze || len > last_len + RETRANSCRIBE_THRESHOLD))
        };
        let (len, tail) = match next_tail(&shared, &progress, due) {
            Next::Transcribe { len, tail } => (len, tail),
            Next::Skip => continue,
            Next::Stop => break,
        };

        let tail = tail.filter(|audio| finishing || audio.len() >= MIN_AUDIO_SAMPLES);
        let tail_text = tail
            .as_deref()
            .map_or(Ok(String::new()), |audio| transcribe_catching_panics(model, audio));
        match tail_text {
            Ok(tail_text) => {
                progress.last_len = len;
                let text = progress.text_with(&tail_text);
                debug!(
                    "driver: {} at {} samples ({} frozen segments, {} tail samples) -> {:?}",
                    if finishing { "final" } else { "partial" },
                    len,
                    progress.frozen.len(),
                    tail.as_ref().map_or(0, Vec::len),
                    text
                );
                let event = if finishing {
                    TranscriptEvent::Final(text)
                } else {
                    TranscriptEvent::Partial(text)
                };
                emit(&event_tx, event);
            }
            Err(e) => emit(&event_tx, transcription_error(e)),
        }
    }

    debug!("LocalEngineDriver worker exiting");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{timeout, Duration as TDuration};

    struct CountModel {
        calls: Arc<AtomicUsize>,
    }
    impl LocalModel for CountModel {
        fn transcribe(&self, samples: &[i16]) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(format!("len={}", samples.len()))
        }
    }

    struct FailModel;
    impl LocalModel for FailModel {
        fn transcribe(&self, _samples: &[i16]) -> Result<String> {
            anyhow::bail!("boom")
        }
    }

    struct PanicOnceModel {
        calls: AtomicUsize,
    }
    impl LocalModel for PanicOnceModel {
        fn transcribe(&self, samples: &[i16]) -> Result<String> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("model panicked");
            }
            Ok(format!("len={}", samples.len()))
        }
    }

    const RECV_TIMEOUT: TDuration = TDuration::from_secs(3);
    const RATE: u32 = 16_000;
    const SEC: usize = 16_000;

    #[tokio::test]
    async fn emits_partial_then_final() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls: calls.clone() }), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio(&[0i16; MIN_AUDIO_SAMPLES + RETRANSCRIBE_THRESHOLD + 1]).unwrap();

        let ev =
            timeout(RECV_TIMEOUT, rx.recv()).await.expect("partial timed out").expect("closed");
        assert!(
            matches!(ev, TranscriptEvent::Partial(ref t) if t.starts_with("len=")),
            "got {ev:?}"
        );

        driver.finish();

        let mut saw_final = false;
        for _ in 0..5 {
            match timeout(RECV_TIMEOUT, rx.recv()).await {
                Ok(Some(TranscriptEvent::Final(_))) => {
                    saw_final = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_final, "expected a Final event");
    }

    #[tokio::test]
    async fn finish_emits_final_below_partial_threshold() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls }), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio(&[0i16; 1000]).unwrap();
        driver.finish();

        let ev = timeout(RECV_TIMEOUT, rx.recv()).await.expect("final timed out").expect("closed");
        assert!(matches!(ev, TranscriptEvent::Final(ref t) if t == "len=1000"), "got {ev:?}");
    }

    #[tokio::test]
    async fn transcription_error_surfaces() {
        let driver = LocalEngineDriver::new(Arc::new(FailModel), RATE);
        let mut rx = driver.subscribe();

        driver.finish();
        let ev = timeout(RECV_TIMEOUT, rx.recv()).await.expect("error timed out").expect("closed");
        assert!(matches!(ev, TranscriptEvent::Error(_)), "got {ev:?}");
    }

    #[tokio::test]
    async fn model_panic_surfaces_as_error_and_worker_survives() {
        let driver =
            LocalEngineDriver::new(Arc::new(PanicOnceModel { calls: AtomicUsize::new(0) }), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio(&[0i16; 100]).unwrap();
        driver.finish();
        let ev = timeout(RECV_TIMEOUT, rx.recv()).await.expect("error timed out").expect("closed");
        assert!(matches!(ev, TranscriptEvent::Error(_)), "got {ev:?}");

        driver.reset();
        let mut rx = driver.subscribe();
        driver.process_audio(&[0i16; 100]).unwrap();
        driver.finish();
        let ev = timeout(RECV_TIMEOUT, rx.recv()).await.expect("final timed out").expect("closed");
        assert!(matches!(ev, TranscriptEvent::Final(ref t) if t == "len=100"), "got {ev:?}");
    }

    #[test]
    fn reset_clears_buffer() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls }), RATE);
        driver.process_audio(&[1i16; 100]).unwrap();
        assert_eq!(driver.get_audio_buffer().len(), 100);
        driver.reset();
        assert!(driver.get_audio_buffer().is_empty());
    }

    #[derive(Default)]
    struct TokenModel {
        fail_below: usize,
        lens: Mutex<Vec<usize>>,
    }

    impl LocalModel for TokenModel {
        fn transcribe(&self, samples: &[i16]) -> Result<String> {
            self.lens.lock().unwrap().push(samples.len());
            if samples.len() < self.fail_below {
                anyhow::bail!("scripted failure on {} samples", samples.len());
            }
            let mut words = Vec::new();
            let mut previous = 0;
            for &sample in samples {
                if sample != 0 && sample != previous {
                    words.push(format!("w{sample}"));
                }
                previous = sample;
            }
            Ok(words.join(" "))
        }
    }

    fn speak(driver: &LocalEngineDriver, script: &[(i16, usize)], with_verdicts: bool) -> usize {
        let chunk = SEC / 10;
        let mut total = 0;
        for &(word, ms) in script {
            for _ in 0..ms / 100 {
                let verdict = with_verdicts.then_some(word != 0);
                driver.process_audio_with_vad(&vec![word; chunk], verdict).unwrap();
                total += chunk;
            }
        }
        total
    }

    async fn final_text(rx: &mut EventStream) -> String {
        loop {
            match timeout(RECV_TIMEOUT, rx.recv()).await.expect("final timed out") {
                Some(TranscriptEvent::Final(text)) => return text,
                Some(_) => continue,
                None => panic!("event stream closed before the final"),
            }
        }
    }

    async fn dictate(
        model: Arc<TokenModel>,
        script: &[(i16, usize)],
        with_verdicts: bool,
    ) -> (String, usize) {
        let driver = LocalEngineDriver::new(model, RATE);
        let mut rx = driver.subscribe();
        let total = speak(&driver, script, with_verdicts);
        driver.finish();
        (final_text(&mut rx).await, total)
    }

    const SCRIPT: &[(i16, usize)] = &[
        (0, 300),
        (1, 1000),
        (0, 600),
        (2, 800),
        (0, 300),
        (3, 500),
        (0, 700),
        (4, 200),
        (0, 100),
    ];

    #[test]
    fn segmenter_cuts_mid_pause_with_margins_in_silence() {
        let mut seg = Segmenter::new(RATE);
        seg.observe(2 * SEC, Some(true));
        seg.observe(SEC / 4, Some(false));
        assert!(seg.closed.is_empty());
        seg.observe(SEC / 4, Some(false));
        assert_eq!(seg.closed, vec![0..37_600]);
        assert_eq!(seg.open_start, 34_400);
        assert!(!seg.open_has_speech());
        seg.observe(SEC, Some(true));
        assert!(seg.open_has_speech());
    }

    #[test]
    fn segmenter_never_cuts_without_verdicts() {
        let mut seg = Segmenter::new(RATE);
        seg.observe(SEC, None);
        seg.observe(5 * SEC, None);
        seg.observe(SEC, Some(true));
        seg.observe(SEC, None);
        seg.observe(SEC / 4, Some(false));
        assert!(seg.closed.is_empty());
        assert!(seg.open_has_speech());
    }

    #[test]
    fn segmenter_needs_speech_before_a_pause_counts() {
        let mut seg = Segmenter::new(RATE);
        seg.observe(10 * SEC, Some(false));
        assert!(seg.closed.is_empty());
        assert!(seg.open_has_speech());
    }

    #[test]
    fn segmenter_closes_a_long_segment_on_a_shorter_pause() {
        let mut seg = Segmenter::new(RATE);
        seg.observe(21 * SEC, Some(true));
        seg.observe(SEC / 4, Some(false));
        assert_eq!(seg.closed, vec![0..338_800]);
        assert_eq!(seg.open_start, 337_200);
    }

    #[test]
    fn segments_cover_every_sample_and_overlap_only_in_silence() {
        let mut state = 0x2545_f491_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..200 {
            let mut seg = Segmenter::new(RATE);
            let mut speech = Vec::new();
            for _ in 0..400 {
                let len = 160 + (next() % 3_000) as usize;
                let verdict = match next() % 10 {
                    0 => None,
                    1..=4 => Some(true),
                    _ => Some(false),
                };
                if verdict != Some(false) {
                    speech.push(seg.observed..seg.observed + len);
                }
                seg.observe(len, verdict);
            }
            let mut covered_to = 0;
            for range in seg.closed.iter().chain([&(seg.open_start..seg.observed)]) {
                assert!(range.start <= covered_to, "gap before {range:?}");
                assert!(range.end <= seg.observed);
                let overlap = range.start..covered_to;
                assert!(
                    speech.iter().all(|s| s.end <= overlap.start || s.start >= overlap.end),
                    "overlap {overlap:?} holds speech"
                );
                covered_to = covered_to.max(range.end);
            }
            assert_eq!(covered_to, seg.observed);
        }
    }

    #[tokio::test]
    async fn frozen_segments_give_the_same_final_as_the_whole_buffer() {
        let (whole, _) = dictate(Arc::new(TokenModel::default()), SCRIPT, false).await;
        let model = Arc::new(TokenModel::default());
        let (segmented, total) = dictate(model.clone(), SCRIPT, true).await;

        assert_eq!(whole, "w1 w2 w3 w4");
        assert_eq!(segmented, whole);
        let lens = model.lens.lock().unwrap();
        assert!(!lens.contains(&total), "never transcribes the whole buffer: {lens:?}");
    }

    #[tokio::test]
    async fn closed_segment_is_transcribed_once_and_final_covers_only_the_tail() {
        let model = Arc::new(TokenModel::default());
        let driver = LocalEngineDriver::new(model.clone(), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.process_audio_with_vad(&[2i16; SEC / 2], Some(true)).unwrap();
        driver.finish();

        assert_eq!(final_text(&mut rx).await, "w1 w2");
        let lens = model.lens.lock().unwrap();
        assert_eq!(lens.iter().filter(|&&n| n == 37_600).count(), 1, "calls: {lens:?}");
        assert_eq!(lens.last(), Some(&21_600), "calls: {lens:?}");
    }

    #[tokio::test]
    async fn silent_tail_after_a_pause_is_not_transcribed() {
        let model = Arc::new(TokenModel::default());
        let driver = LocalEngineDriver::new(model.clone(), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.finish();

        assert_eq!(final_text(&mut rx).await, "w1");
        let lens = model.lens.lock().unwrap();
        assert_eq!(lens.iter().filter(|&&n| n == 37_600).count(), 1, "calls: {lens:?}");
        assert!(!lens.contains(&13_600), "silent tail skipped: {lens:?}");
    }

    #[tokio::test]
    async fn a_failing_segment_falls_back_to_the_whole_buffer() {
        let model = Arc::new(TokenModel { fail_below: 60 * SEC, ..TokenModel::default() });
        let driver = LocalEngineDriver::new(model.clone(), RATE);
        let mut rx = driver.subscribe();
        let total = speak(&driver, SCRIPT, true);
        let padding = 60 * SEC - total;
        driver.process_audio_with_vad(&vec![0i16; padding], Some(false)).unwrap();
        driver.finish();

        assert_eq!(final_text(&mut rx).await, "w1 w2 w3 w4");
        assert_eq!(model.lens.lock().unwrap().last(), Some(&(60 * SEC)));
    }

    #[tokio::test]
    async fn reset_drops_frozen_segments() {
        let model = Arc::new(TokenModel::default());
        let driver = LocalEngineDriver::new(model, RATE);

        let mut rx = driver.subscribe();
        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.finish();
        assert_eq!(final_text(&mut rx).await, "w1");

        driver.reset();
        let mut rx = driver.subscribe();
        driver.process_audio(&[5i16; 1000]).unwrap();
        driver.finish();
        assert_eq!(final_text(&mut rx).await, "w5");
    }
}
