use anyhow::Result;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};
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
const LOAD_CHUNK: usize = 1_600;
const FINAL_TIMEOUT: Duration = Duration::from_secs(120);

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

    fn load_audio(&self, samples: &[i16]) -> Result<()> {
        for chunk in samples.chunks(LOAD_CHUNK) {
            self.process_audio(chunk)?;
        }
        Ok(())
    }

    fn subscribe(&self) -> EventStream;

    fn finish(&self);

    fn reset(&self);

    fn get_audio_buffer(&self) -> Vec<i16>;

    fn default_stages(&self) -> Vec<Stage>;
}

pub async fn transcribe_samples(engine: &dyn StreamingEngine, audio: &[i16]) -> Result<String> {
    engine.reset();
    let mut events = engine.subscribe();
    let raw = match engine.load_audio(audio) {
        Ok(()) => {
            engine.finish();
            final_transcript(&mut events, || {}).await
        }
        Err(e) => Err(e),
    };
    engine.reset();
    raw
}

pub async fn final_transcript(
    events: &mut EventStream,
    mut on_partial: impl FnMut(),
) -> Result<String> {
    loop {
        match tokio::time::timeout(FINAL_TIMEOUT, events.recv()).await {
            Ok(Some(TranscriptEvent::Final(text))) => return Ok(text),
            Ok(Some(TranscriptEvent::Partial(_))) => on_partial(),
            Ok(Some(TranscriptEvent::Error(e))) => anyhow::bail!("engine error: {e}"),
            Ok(None) => anyhow::bail!("engine event stream closed before the final transcript"),
            Err(_) => anyhow::bail!("timed out waiting for the final transcript"),
        }
    }
}

pub trait LocalModel: Send + Sync {
    fn transcribe(&self, samples: &[i16]) -> Result<String>;
}

enum Ctrl {
    Audio,
    Finish { session: u64 },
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
        if is_speech != Some(false) {
            self.last_speech_end = Some(end);
            return;
        }
        let Some(speech_end) = self.last_speech_end else { return };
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

    fn preview_parts(&self) -> (&[Range<usize>], usize) {
        (&self.closed, self.open_start)
    }

    fn final_parts(&self) -> (&[Range<usize>], usize) {
        match self.closed.split_last() {
            Some((last, earlier)) if !self.open_has_speech() => (earlier, last.start),
            _ => self.preview_parts(),
        }
    }
}

struct Session {
    id: u64,
    audio: Vec<i16>,
    segments: Segmenter,
    previewed_len: usize,
    events: Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>,
}

impl Session {
    fn new(id: u64, sample_rate: u32) -> Self {
        Self {
            id,
            audio: Vec::new(),
            segments: Segmenter::new(sample_rate),
            previewed_len: 0,
            events: None,
        }
    }

    fn append(&mut self, samples: &[i16], is_speech: Option<bool>) {
        self.audio.extend_from_slice(samples);
        self.segments.observe(samples.len(), is_speech);
    }

    fn emit(&self, event: TranscriptEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }
}

pub struct LocalEngineDriver {
    session: Arc<Mutex<Session>>,
    ctrl_tx: Sender<Ctrl>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl LocalEngineDriver {
    pub fn new(model: Arc<dyn LocalModel>, sample_rate: u32) -> Self {
        let session = Arc::new(Mutex::new(Session::new(0, sample_rate)));
        let (ctrl_tx, ctrl_rx) = unbounded();

        let worker = {
            let session = Arc::clone(&session);
            std::thread::Builder::new()
                .name("local-engine-driver".into())
                .spawn(move || run_worker(model.as_ref(), &session, ctrl_rx))
                .expect("failed to spawn LocalEngineDriver worker thread")
        };

        Self { session, ctrl_tx, worker: Mutex::new(Some(worker)) }
    }

    fn lock_session(&self) -> Result<MutexGuard<'_, Session>> {
        self.session.lock().map_err(|e| anyhow::anyhow!("audio buffer lock poisoned: {e}"))
    }
}

impl StreamingEngine for LocalEngineDriver {
    fn process_audio(&self, samples: &[i16]) -> Result<()> {
        self.process_audio_with_vad(samples, None)
    }

    fn process_audio_with_vad(&self, samples: &[i16], is_speech: Option<bool>) -> Result<()> {
        self.lock_session()?.append(samples, is_speech);
        let _ = self.ctrl_tx.send(Ctrl::Audio);
        Ok(())
    }

    fn load_audio(&self, samples: &[i16]) -> Result<()> {
        let mut session = self.lock_session()?;
        session.append(samples, None);
        session.previewed_len = session.audio.len();
        Ok(())
    }

    fn subscribe(&self) -> EventStream {
        let (tx, rx) = tokio_mpsc::unbounded_channel();
        if let Ok(mut session) = self.lock_session() {
            session.events = Some(tx);
        }
        rx
    }

    fn finish(&self) {
        if let Ok(session) = self.lock_session() {
            let _ = self.ctrl_tx.send(Ctrl::Finish { session: session.id });
        }
    }

    fn reset(&self) {
        if let Ok(mut session) = self.lock_session() {
            *session = Session::new(session.id + 1, session.segments.sample_rate);
        }
    }

    fn get_audio_buffer(&self) -> Vec<i16> {
        self.lock_session().map(|session| session.audio.clone()).unwrap_or_default()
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

struct Work {
    len: usize,
    closed: Vec<Vec<i16>>,
    open: Option<Vec<i16>>,
    is_split: bool,
}

struct Progress {
    session: u64,
    frozen: Vec<String>,
    segmenting: bool,
}

impl Progress {
    fn new(session: u64) -> Self {
        Self { session, frozen: Vec::new(), segmenting: true }
    }

    fn next_work(&mut self, session: &Session, finishing: bool) -> Option<Work> {
        if session.id != self.session {
            *self = Progress::new(session.id);
        }
        let Session { audio, segments, previewed_len, .. } = session;
        let (closed, open_start) = match (self.segmenting, finishing) {
            (false, _) => (&[][..], 0),
            (true, false) => segments.preview_parts(),
            (true, true) => segments.final_parts(),
        };
        self.frozen.truncate(closed.len());
        let closed = &closed[self.frozen.len()..];
        let is_preview_due = audio.len() >= MIN_AUDIO_SAMPLES
            && audio.len() > *previewed_len
            && (!closed.is_empty() || audio.len() > previewed_len + RETRANSCRIBE_THRESHOLD);
        if !finishing && !is_preview_due {
            return None;
        }

        let open = &audio[open_start..];
        let may_hold_speech = !self.segmenting || segments.open_has_speech();
        let needs_open = finishing || (may_hold_speech && open.len() >= MIN_AUDIO_SAMPLES);
        Some(Work {
            len: audio.len(),
            closed: closed.iter().map(|range| audio[range.clone()].to_vec()).collect(),
            open: needs_open.then(|| open.to_vec()),
            is_split: open_start > 0,
        })
    }

    fn transcribe(&mut self, model: &dyn LocalModel, work: &Work) -> Result<String> {
        for audio in &work.closed {
            let text = transcribe_catching_panics(model, audio)?;
            debug!(
                "driver: froze segment {} ({} samples) -> {} chars",
                self.frozen.len(),
                audio.len(),
                text.chars().count()
            );
            self.frozen.push(text);
        }
        let open = match &work.open {
            Some(audio) => transcribe_catching_panics(model, audio)?,
            None => String::new(),
        };
        Ok(self.text_with(&open))
    }

    fn stop_segmenting(&mut self) {
        self.frozen.clear();
        self.segmenting = false;
    }

    fn text_with(&self, open: &str) -> String {
        self.frozen
            .iter()
            .map(String::as_str)
            .chain([open])
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn transcribe_whole_session(
    model: &dyn LocalModel,
    session: &Mutex<Session>,
    id: u64,
) -> Result<String> {
    let audio = match session.lock() {
        Ok(session) if session.id == id => session.audio.clone(),
        Ok(_) => anyhow::bail!("the session was reset"),
        Err(e) => anyhow::bail!("audio buffer lock poisoned: {e}"),
    };
    transcribe_catching_panics(model, &audio)
}

fn run_worker(model: &dyn LocalModel, session: &Mutex<Session>, ctrl_rx: Receiver<Ctrl>) {
    let mut progress = Progress::new(0);

    loop {
        let finishing = match ctrl_rx.recv_timeout(PARTIAL_TICK) {
            Ok(Ctrl::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Ctrl::Finish { session }) => Some(session),
            Ok(Ctrl::Audio) | Err(RecvTimeoutError::Timeout) => None,
        };

        let work = {
            let Ok(session) = session.lock() else {
                error!("driver: audio buffer lock poisoned; stopping worker");
                break;
            };
            if finishing.is_some_and(|finished| finished != session.id) {
                continue;
            }
            progress.next_work(&session, finishing.is_some())
        };
        let Some(work) = work else { continue };

        let result = match progress.transcribe(model, &work) {
            Err(e) if work.is_split => {
                warn!("driver: a segment failed, transcribing the whole session instead: {e:#}");
                progress.stop_segmenting();
                transcribe_whole_session(model, session, progress.session)
            }
            result => result,
        };
        let event = match result {
            Ok(text) => {
                debug!(
                    "driver: {} at {} samples ({} frozen segments) -> {} chars",
                    if finishing.is_some() { "final" } else { "partial" },
                    work.len,
                    progress.frozen.len(),
                    text.chars().count()
                );
                if finishing.is_some() {
                    TranscriptEvent::Final(text)
                } else {
                    TranscriptEvent::Partial(text)
                }
            }
            Err(e) => TranscriptEvent::Error(EngineError::Transcription(e.to_string())),
        };

        let Ok(mut session) = session.lock() else {
            error!("driver: audio buffer lock poisoned; stopping worker");
            break;
        };
        if session.id == progress.session {
            session.previewed_len = work.len;
            session.emit(event);
        }
    }

    debug!("LocalEngineDriver worker exiting");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::lock_model;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{timeout, Duration as TDuration};

    pub(crate) struct ScriptedEngine {
        replies: Vec<TranscriptEvent>,
        fed: Mutex<Vec<i16>>,
        events: Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>,
    }

    impl ScriptedEngine {
        pub(crate) fn new(replies: Vec<TranscriptEvent>) -> Self {
            Self { replies, fed: Mutex::new(Vec::new()), events: Mutex::new(None) }
        }

        pub(crate) fn answering(text: &str) -> Self {
            Self::new(vec![TranscriptEvent::Final(text.into())])
        }

        pub(crate) fn fed(&self) -> Vec<i16> {
            self.fed.lock().unwrap().clone()
        }
    }

    impl StreamingEngine for ScriptedEngine {
        fn process_audio(&self, samples: &[i16]) -> Result<()> {
            self.fed.lock().unwrap().extend_from_slice(samples);
            Ok(())
        }

        fn subscribe(&self) -> EventStream {
            let (tx, rx) = tokio_mpsc::unbounded_channel();
            *self.events.lock().unwrap() = Some(tx);
            rx
        }

        fn finish(&self) {
            if let Some(tx) = self.events.lock().unwrap().take() {
                for reply in &self.replies {
                    let _ = tx.send(reply.clone());
                }
            }
        }

        fn reset(&self) {
            self.events.lock().unwrap().take();
        }

        fn get_audio_buffer(&self) -> Vec<i16> {
            self.fed()
        }

        fn default_stages(&self) -> Vec<Stage> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn transcribe_samples_feeds_all_audio_and_returns_the_final_text() {
        let engine = ScriptedEngine::new(vec![
            TranscriptEvent::Partial("half".into()),
            TranscriptEvent::Final("whole".into()),
        ]);
        let audio: Vec<i16> = (0..5_000).map(|i| i as i16).collect();
        assert_eq!(transcribe_samples(&engine, &audio).await.unwrap(), "whole");
        assert_eq!(engine.fed(), audio);
    }

    #[tokio::test]
    async fn transcribe_samples_surfaces_an_engine_error() {
        let engine = ScriptedEngine::new(vec![TranscriptEvent::Error(EngineError::Backend(
            "offline".into(),
        ))]);
        let error = transcribe_samples(&engine, &[1, 2, 3]).await.unwrap_err();
        assert!(error.to_string().contains("offline"), "{error}");
    }

    #[tokio::test]
    async fn transcribe_samples_fails_when_the_stream_closes_without_a_final() {
        let engine = ScriptedEngine::new(Vec::new());
        let error = transcribe_samples(&engine, &[1, 2, 3]).await.unwrap_err();
        assert!(error.to_string().contains("closed"), "{error}");
    }

    #[tokio::test]
    async fn transcribe_samples_runs_a_local_model_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls: calls.clone() }), RATE);
        let audio = vec![0i16; 60 * 16_000];
        assert_eq!(transcribe_samples(&driver, &audio).await.unwrap(), "len=960000");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn loaded_audio_gets_no_partial_pass_while_it_waits() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls: calls.clone() }), RATE);
        let mut rx = driver.subscribe();
        driver.load_audio(&[0i16; MIN_AUDIO_SAMPLES + RETRANSCRIBE_THRESHOLD * 4]).unwrap();
        tokio::time::sleep(PARTIAL_TICK * 3).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        driver.finish();
        let ev = timeout(RECV_TIMEOUT, rx.recv()).await.expect("final timed out").expect("closed");
        assert!(matches!(ev, TranscriptEvent::Final(_)), "got {ev:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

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

    struct GatedModel {
        started: Sender<()>,
        release: Receiver<()>,
    }

    impl LocalModel for GatedModel {
        fn transcribe(&self, samples: &[i16]) -> Result<String> {
            self.started.send(())?;
            self.release.recv()?;
            Ok(format!("len={}", samples.len()))
        }
    }

    #[tokio::test]
    async fn an_abandoned_transcript_does_not_reach_the_next_session() {
        let (started, has_started) = unbounded();
        let (release, released) = unbounded();
        let driver =
            LocalEngineDriver::new(Arc::new(GatedModel { started, release: released }), RATE);
        let abandoned = driver.subscribe();
        driver.process_audio(&[0i16; 100]).unwrap();
        driver.finish();
        has_started.recv_timeout(RECV_TIMEOUT).unwrap();
        drop(abandoned);

        driver.reset();
        let mut events = driver.subscribe();
        driver.process_audio(&[0i16; 200]).unwrap();
        driver.finish();
        release.send(()).unwrap();
        release.send(()).unwrap();

        let event = timeout(RECV_TIMEOUT, events.recv()).await.unwrap().unwrap();
        assert!(matches!(event, TranscriptEvent::Final(ref t) if t == "len=200"), "got {event:?}");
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
            if samples.iter().all(|&sample| sample == 0) {
                return Ok("yeah".into());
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
        timeout(RECV_TIMEOUT, async {
            loop {
                match rx.recv().await {
                    Some(TranscriptEvent::Final(text)) => return text,
                    Some(_) => continue,
                    None => panic!("event stream closed before the final"),
                }
            }
        })
        .await
        .expect("final timed out")
    }

    async fn partial_text(rx: &mut EventStream) -> String {
        match timeout(RECV_TIMEOUT, rx.recv()).await.expect("partial timed out") {
            Some(TranscriptEvent::Partial(text)) => text,
            other => panic!("expected a partial, got {other:?}"),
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
    async fn a_quiet_last_word_the_vad_missed_is_in_the_final() {
        let driver = LocalEngineDriver::new(Arc::new(TokenModel::default()), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.process_audio_with_vad(&[7i16; SEC / 5], Some(false)).unwrap();
        driver.finish();

        assert_eq!(final_text(&mut rx).await, "w1 w7");
    }

    #[tokio::test]
    async fn silence_after_the_last_pause_adds_no_word_to_the_final() {
        let model = Arc::new(TokenModel::default());
        let driver = LocalEngineDriver::new(model.clone(), RATE);
        let mut rx = driver.subscribe();

        speak(&driver, &[(1, 2000), (0, 1000), (2, 1000), (0, 1500)], true);
        driver.finish();

        assert_eq!(final_text(&mut rx).await, "w1 w2");
        let calls = model.lens.lock().unwrap().len();
        tokio::time::sleep(PARTIAL_TICK * 3).await;
        assert_eq!(model.lens.lock().unwrap().len(), calls, "work after the final");
    }

    #[tokio::test]
    async fn previews_do_not_transcribe_the_silence_after_a_pause() {
        let model = Arc::new(TokenModel::default());
        let driver = LocalEngineDriver::new(model.clone(), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        while !model.lens.lock().unwrap().contains(&37_600) {
            assert_eq!(partial_text(&mut rx).await, "w1");
        }
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        assert_eq!(partial_text(&mut rx).await, "w1");
        tokio::time::sleep(PARTIAL_TICK * 2).await;

        let lens = model.lens.lock().unwrap();
        assert!(lens.iter().all(|len| [32_000, 37_600].contains(len)), "calls: {lens:?}");
    }

    #[tokio::test]
    async fn speech_after_a_cut_is_previewed_when_verdicts_stop() {
        let driver = LocalEngineDriver::new(Arc::new(TokenModel::default()), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.process_audio_with_vad(&[2i16; SEC], None).unwrap();

        while partial_text(&mut rx).await != "w1 w2" {}
    }

    #[tokio::test]
    async fn a_failing_tail_falls_back_to_the_whole_buffer() {
        let model = Arc::new(TokenModel { fail_below: 30_000, ..TokenModel::default() });
        let driver = LocalEngineDriver::new(model.clone(), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.process_audio_with_vad(&[2i16; SEC / 2], Some(true)).unwrap();
        driver.finish();

        assert_eq!(final_text(&mut rx).await, "w1 w2");
        assert_eq!(model.lens.lock().unwrap().last(), Some(&56_000));
    }

    struct PanicOnShortAudio {
        weights: Mutex<TokenModel>,
    }

    impl LocalModel for PanicOnShortAudio {
        fn transcribe(&self, samples: &[i16]) -> Result<String> {
            let weights = lock_model(&self.weights);
            assert!(samples.len() >= 30_000, "scripted panic");
            weights.transcribe(samples)
        }
    }

    #[tokio::test]
    async fn a_model_that_panics_while_locked_still_transcribes_the_whole_buffer() {
        let model = PanicOnShortAudio { weights: Mutex::new(TokenModel::default()) };
        let driver = LocalEngineDriver::new(Arc::new(model), RATE);
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.process_audio_with_vad(&[2i16; SEC / 2], Some(true)).unwrap();
        driver.finish();

        assert_eq!(final_text(&mut rx).await, "w1 w2");
    }

    struct GatedTokenModel {
        started: Sender<()>,
        release: Receiver<()>,
        tokens: TokenModel,
    }

    impl GatedTokenModel {
        fn driver() -> (LocalEngineDriver, Receiver<()>, Sender<()>) {
            let (started, has_started) = unbounded();
            let (release, released) = unbounded();
            let model =
                GatedTokenModel { started, release: released, tokens: TokenModel::default() };
            (LocalEngineDriver::new(Arc::new(model), RATE), has_started, release)
        }
    }

    impl LocalModel for GatedTokenModel {
        fn transcribe(&self, samples: &[i16]) -> Result<String> {
            self.started.send(())?;
            self.release.recv()?;
            self.tokens.transcribe(samples)
        }
    }

    #[tokio::test]
    async fn a_segment_that_closes_during_a_slow_freeze_is_never_missing_from_a_preview() {
        let (driver, has_started, release) = GatedTokenModel::driver();
        let mut rx = driver.subscribe();

        driver.process_audio_with_vad(&[1i16; 2 * SEC], Some(true)).unwrap();
        has_started.recv_timeout(RECV_TIMEOUT).unwrap();
        release.send(()).unwrap();
        assert_eq!(partial_text(&mut rx).await, "w1");

        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        has_started.recv_timeout(RECV_TIMEOUT).unwrap();
        driver.process_audio_with_vad(&[2i16; 2 * SEC], Some(true)).unwrap();
        driver.process_audio_with_vad(&[0i16; SEC], Some(false)).unwrap();
        driver.process_audio_with_vad(&[3i16; SEC], Some(true)).unwrap();
        for _ in 0..10 {
            release.send(()).unwrap();
        }

        assert_eq!(partial_text(&mut rx).await, "w1");
        assert_eq!(partial_text(&mut rx).await, "w1 w2 w3");
    }

    #[tokio::test]
    async fn a_preview_from_before_a_reset_does_not_reach_the_next_session() {
        let (driver, has_started, release) = GatedTokenModel::driver();
        let _abandoned = driver.subscribe();
        driver.process_audio(&[1i16; SEC]).unwrap();
        has_started.recv_timeout(RECV_TIMEOUT).unwrap();

        driver.reset();
        let mut rx = driver.subscribe();
        driver.process_audio(&[2i16; 100]).unwrap();
        driver.finish();
        for _ in 0..10 {
            release.send(()).unwrap();
        }

        let event = timeout(RECV_TIMEOUT, rx.recv()).await.unwrap().unwrap();
        assert!(matches!(event, TranscriptEvent::Final(ref t) if t == "w2"), "got {event:?}");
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
