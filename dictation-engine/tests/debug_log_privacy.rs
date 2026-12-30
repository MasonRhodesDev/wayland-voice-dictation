use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dictation_engine::chunking::{
    transcribe_chunked_with_timestamps, ChunkConfig, TimestampedChunkResult,
};
use dictation_engine::platform::type_words;
use dictation_engine::stream_engine::{
    final_transcript, transcribe_samples, LocalEngineDriver, LocalModel, StreamingEngine,
    TranscriptEvent,
};
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Log {
    type Writer = Log;

    fn make_writer(&'a self) -> Log {
        self.clone()
    }
}

struct PrivateSpeech;

impl LocalModel for PrivateSpeech {
    fn transcribe(&self, _samples: &[i16]) -> anyhow::Result<String> {
        Ok("private instruction".into())
    }
}

#[cfg(feature = "correction")]
async fn observe_a_private_field_edit() {
    use correction_engine::types::TextChangeOp;
    use correction_engine::{
        CorrectionMonitor, CorrectionStore, EventSource, InjectionContext, MockTextChangeSource,
        MonitorConfig, TextChangeEvent,
    };

    let dir = tempfile::tempdir().unwrap();
    let config = MonitorConfig {
        monitor_duration_secs: 1,
        store_path: dir.path().join("corrections.json"),
        substitutions_path: dir.path().join("substitutions.txt"),
        ..MonitorConfig::default()
    };
    let now = std::time::Instant::now();
    let (source, events) = MockTextChangeSource::new(true);
    let store = CorrectionStore::empty(config.clone());
    let monitor = CorrectionMonitor::with_source(Arc::new(source), store, config);
    let monitoring = monitor.start_monitoring(InjectionContext {
        text: "private dictation".into(),
        timestamp: Default::default(),
        instant: now,
        window_class: "editor".into(),
        window_pid: Some(1),
        window_title: String::new(),
    });
    events
        .send(TextChangeEvent {
            operation: TextChangeOp::Insert,
            start_pos: 0,
            length: 13,
            text: "private field".into(),
            timestamp: now,
            source: EventSource::Process(2),
        })
        .await
        .unwrap();
    assert!(monitoring.await.unwrap().is_empty());
}

#[tokio::test]
async fn debug_logs_hold_no_transcribed_typed_or_observed_text() {
    let log = Log::default();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(log.clone())
        .init();

    let engine = LocalEngineDriver::new(Arc::new(PrivateSpeech), 16_000);
    let mut events = engine.subscribe();
    engine.process_audio(&vec![1; 160_000]).unwrap();
    let partial = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap();
    assert!(matches!(partial, Some(TranscriptEvent::Partial(_))));
    assert_eq!(transcribe_samples(&engine, &[1; 1600]).await.unwrap(), "private instruction");

    let mut events = engine.subscribe();
    engine.process_audio_with_vad(&[1; 32_000], Some(true)).unwrap();
    engine.process_audio_with_vad(&[0; 16_000], Some(false)).unwrap();
    engine.finish();
    final_transcript(&mut events, || {}).await.unwrap();

    let chunks = ChunkConfig::new(2, 1, 16_000);
    let merged = transcribe_chunked_with_timestamps(&vec![1; 80_000], &chunks, |_| {
        Ok(TimestampedChunkResult { text: "private chunk".into(), words: Vec::new() })
    });
    assert!(merged.is_ok());

    #[cfg(feature = "correction")]
    observe_a_private_field_edit().await;

    type_words("private reply", 0, |_, _| {}, |_| async { Ok(()) }).await.unwrap();

    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let mut expected_lines = vec![
        "driver: partial",
        "driver: final",
        "driver: froze segment 0",
        "transcribe_chunked_ts: chunk 0 -> 13 chars",
        "Typing 13 characters",
    ];
    if cfg!(feature = "correction") {
        expected_lines.push("Insert of 13 chars");
    }
    for expected in expected_lines {
        assert!(logged.contains(expected), "missing {expected:?} in:\n{logged}");
    }
    assert!(!logged.contains("private"), "{logged}");
}
