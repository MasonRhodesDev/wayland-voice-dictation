use anyhow::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{debug, error};

use crate::post_processing::{Stage, LOCAL_MODEL_STAGES};

const MIN_AUDIO_SAMPLES: usize = 2400;
const RETRANSCRIBE_THRESHOLD: usize = 4800;
const PARTIAL_TICK: Duration = Duration::from_millis(200);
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
    Finish(Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>),
    Reset,
    Shutdown,
}

pub struct LocalEngineDriver {
    buffer: Arc<Mutex<Vec<i16>>>,
    transcribed_len: Arc<AtomicUsize>,
    event_tx: Arc<Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>>,
    ctrl_tx: Sender<Ctrl>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl LocalEngineDriver {
    pub fn new(model: Arc<dyn LocalModel>) -> Self {
        let buffer: Arc<Mutex<Vec<i16>>> = Arc::new(Mutex::new(Vec::new()));
        let transcribed_len = Arc::new(AtomicUsize::new(0));
        let event_tx: Arc<Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>> =
            Arc::new(Mutex::new(None));
        let (ctrl_tx, ctrl_rx) = unbounded();

        let worker = {
            let shared = WorkerShared {
                buffer: Arc::clone(&buffer),
                transcribed_len: Arc::clone(&transcribed_len),
                event_tx: Arc::clone(&event_tx),
            };
            std::thread::Builder::new()
                .name("local-engine-driver".into())
                .spawn(move || run_worker(model, shared, ctrl_rx))
                .expect("failed to spawn LocalEngineDriver worker thread")
        };

        Self { buffer, transcribed_len, event_tx, ctrl_tx, worker: Mutex::new(Some(worker)) }
    }
}

impl StreamingEngine for LocalEngineDriver {
    fn process_audio(&self, samples: &[i16]) -> Result<()> {
        self.buffer
            .lock()
            .map_err(|e| anyhow::anyhow!("audio buffer lock poisoned: {e}"))?
            .extend_from_slice(samples);
        let _ = self.ctrl_tx.send(Ctrl::Audio);
        Ok(())
    }

    fn load_audio(&self, samples: &[i16]) -> Result<()> {
        let mut buffer =
            self.buffer.lock().map_err(|e| anyhow::anyhow!("audio buffer lock poisoned: {e}"))?;
        buffer.extend_from_slice(samples);
        self.transcribed_len.store(buffer.len(), Ordering::SeqCst);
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
        let listener = self.event_tx.lock().ok().and_then(|slot| slot.clone());
        let _ = self.ctrl_tx.send(Ctrl::Finish(listener));
    }

    fn reset(&self) {
        if let Ok(mut buf) = self.buffer.lock() {
            buf.clear();
        }
        if let Ok(mut slot) = self.event_tx.lock() {
            *slot = None;
        }
        let _ = self.ctrl_tx.send(Ctrl::Reset);
    }

    fn get_audio_buffer(&self) -> Vec<i16> {
        self.buffer.lock().map(|b| b.clone()).unwrap_or_default()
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

struct WorkerShared {
    buffer: Arc<Mutex<Vec<i16>>>,
    transcribed_len: Arc<AtomicUsize>,
    event_tx: Arc<Mutex<Option<tokio_mpsc::UnboundedSender<TranscriptEvent>>>>,
}

fn run_worker(model: Arc<dyn LocalModel>, shared: WorkerShared, ctrl_rx: Receiver<Ctrl>) {
    let WorkerShared { buffer, transcribed_len, event_tx } = shared;

    loop {
        match ctrl_rx.recv_timeout(PARTIAL_TICK) {
            Ok(Ctrl::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,

            Ok(Ctrl::Reset) => transcribed_len.store(0, Ordering::SeqCst),

            Ok(Ctrl::Finish(listener)) => {
                let audio = match buffer.lock() {
                    Ok(b) => b.clone(),
                    Err(_) => {
                        error!("driver: audio buffer lock poisoned; stopping worker");
                        break;
                    }
                };
                let event = match transcribe_catching_panics(model.as_ref(), &audio) {
                    Ok(text) => {
                        debug!(
                            "driver: final at {} samples -> {} chars",
                            audio.len(),
                            text.chars().count()
                        );
                        TranscriptEvent::Final(text)
                    }
                    Err(e) => TranscriptEvent::Error(EngineError::Transcription(e.to_string())),
                };
                if let Some(listener) = listener {
                    let _ = listener.send(event);
                }
                transcribed_len.store(0, Ordering::SeqCst);
            }

            Ok(Ctrl::Audio) | Err(RecvTimeoutError::Timeout) => {
                let pending = {
                    let Ok(b) = buffer.lock() else {
                        error!("driver: audio buffer lock poisoned; stopping worker");
                        break;
                    };
                    let cur = b.len();
                    let last_len = transcribed_len.load(Ordering::SeqCst);
                    if cur < MIN_AUDIO_SAMPLES || cur <= last_len + RETRANSCRIBE_THRESHOLD {
                        None
                    } else {
                        Some((b.clone(), cur))
                    }
                };

                if let Some((audio, cur)) = pending {
                    match transcribe_catching_panics(model.as_ref(), &audio) {
                        Ok(text) => {
                            transcribed_len.store(cur, Ordering::SeqCst);
                            debug!(
                                "driver: partial at {} samples -> {} chars",
                                cur,
                                text.chars().count()
                            );
                            emit(&event_tx, TranscriptEvent::Partial(text));
                        }
                        Err(e) => emit(
                            &event_tx,
                            TranscriptEvent::Error(EngineError::Transcription(e.to_string())),
                        ),
                    }
                }
            }
        }
    }

    debug!("LocalEngineDriver worker exiting");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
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
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls: calls.clone() }));
        let audio = vec![0i16; 60 * 16_000];
        assert_eq!(transcribe_samples(&driver, &audio).await.unwrap(), "len=960000");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn loaded_audio_gets_no_partial_pass_while_it_waits() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls: calls.clone() }));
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

    #[tokio::test]
    async fn emits_partial_then_final() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls: calls.clone() }));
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
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls }));
        let mut rx = driver.subscribe();

        driver.process_audio(&[0i16; 1000]).unwrap();
        driver.finish();

        let ev = timeout(RECV_TIMEOUT, rx.recv()).await.expect("final timed out").expect("closed");
        assert!(matches!(ev, TranscriptEvent::Final(ref t) if t == "len=1000"), "got {ev:?}");
    }

    #[tokio::test]
    async fn transcription_error_surfaces() {
        let driver = LocalEngineDriver::new(Arc::new(FailModel));
        let mut rx = driver.subscribe();

        driver.finish();
        let ev = timeout(RECV_TIMEOUT, rx.recv()).await.expect("error timed out").expect("closed");
        assert!(matches!(ev, TranscriptEvent::Error(_)), "got {ev:?}");
    }

    #[tokio::test]
    async fn model_panic_surfaces_as_error_and_worker_survives() {
        let driver =
            LocalEngineDriver::new(Arc::new(PanicOnceModel { calls: AtomicUsize::new(0) }));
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
        let driver = LocalEngineDriver::new(Arc::new(GatedModel { started, release: released }));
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
        let driver = LocalEngineDriver::new(Arc::new(CountModel { calls }));
        driver.process_audio(&[1i16; 100]).unwrap();
        assert_eq!(driver.get_audio_buffer().len(), 100);
        driver.reset();
        assert!(driver.get_audio_buffer().is_empty());
    }
}
