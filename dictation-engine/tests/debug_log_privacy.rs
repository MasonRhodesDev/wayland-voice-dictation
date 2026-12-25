use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dictation_engine::platform::type_text_with_progress;
use dictation_engine::stream_engine::{
    transcribe_samples, LocalEngineDriver, LocalModel, StreamingEngine, TranscriptEvent,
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

#[tokio::test]
async fn debug_logs_hold_neither_the_spoken_instruction_nor_the_typed_reply() {
    let log = Log::default();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(log.clone())
        .init();

    let engine = LocalEngineDriver::new(Arc::new(PrivateSpeech));
    let mut events = engine.subscribe();
    engine.process_audio(&vec![1; 160_000]).unwrap();
    let partial = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap();
    assert!(matches!(partial, Some(TranscriptEvent::Partial(_))));
    assert_eq!(transcribe_samples(&engine, &[1; 1600]).await.unwrap(), "private instruction");

    let no_programs = tempfile::tempdir().unwrap();
    std::env::set_var("PATH", no_programs.path());
    let _ = type_text_with_progress("private reply", 0, |_, _| {}).await;

    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for expected in ["driver: partial", "driver: final", "Typing 13 characters"] {
        assert!(logged.contains(expected), "missing {expected:?} in:\n{logged}");
    }
    assert!(!logged.contains("private"), "{logged}");
}
