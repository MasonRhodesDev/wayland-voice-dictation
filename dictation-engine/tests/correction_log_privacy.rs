#![cfg(feature = "correction")]

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use correction_engine::types::TextChangeOp;
use correction_engine::wezterm::{PaneEntry, WeztermClient};
use correction_engine::{
    CorrectionMonitor, CorrectionStore, EventSource, InjectionContext, MockTextChangeSource,
    MonitorConfig, TextChangeEvent, WeztermMonitor, WEZTERM_WINDOW_CLASS,
};
use tracing_subscriber::fmt::MakeWriter;

const DICTATION: &str = "alphaword betaword privateold gammaword";
const SELECTED_WORD: &str = "privateold";
const REPLY: &str = "confidentialreply document";
const TERMINAL_DICTATION: &str = "deltaword privatecmd epsilonword";
const TERMINAL_EDIT: &str = "deltaword privatecommand epsilonword";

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

async fn replace_a_dictated_word_with_a_reply(config: &MonitorConfig) {
    let store = CorrectionStore::load(config).unwrap();
    let (source, events) = MockTextChangeSource::new(true);
    let monitor = CorrectionMonitor::with_source(Arc::new(source), store, config.clone());
    let now = Instant::now();
    let monitoring = monitor.start_monitoring(InjectionContext {
        text: DICTATION.into(),
        timestamp: Default::default(),
        instant: now,
        window_class: "editor".into(),
        window_pid: Some(1),
        window_title: String::new(),
    });
    for (operation, text) in [(TextChangeOp::Delete, SELECTED_WORD), (TextChangeOp::Insert, REPLY)]
    {
        events
            .send(TextChangeEvent {
                operation,
                start_pos: 19,
                length: text.chars().count() as i32,
                text: text.into(),
                timestamp: now,
                source: EventSource::Process(1),
            })
            .await
            .unwrap();
    }
    let pairs = monitoring.await.unwrap();
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    assert_eq!((pairs[0].original.as_str(), pairs[0].corrected.as_str()), (SELECTED_WORD, REPLY));
}

#[derive(Default)]
struct EditedPane(AtomicBool);

#[async_trait::async_trait]
impl WeztermClient for EditedPane {
    async fn list_panes(&self) -> anyhow::Result<Vec<PaneEntry>> {
        Ok(vec![PaneEntry {
            pane_id: 7,
            is_active: true,
            title: "fish".into(),
            workspace: "default".into(),
        }])
    }

    async fn get_text(&self, _pane_id: u64) -> anyhow::Result<String> {
        let edited = self.0.swap(true, Ordering::SeqCst);
        Ok(format!("$ {}", if edited { TERMINAL_EDIT } else { TERMINAL_DICTATION }))
    }
}

async fn edit_a_dictated_word_in_wezterm(config: &MonitorConfig) {
    let config = MonitorConfig { auto_promote_threshold: 1, ..config.clone() };
    let store = CorrectionStore::load(&config).unwrap();
    let mut monitor = WeztermMonitor::with_client(Arc::new(EditedPane::default()), store, config);
    monitor.set_poll_interval(Duration::from_millis(100));
    let pairs = monitor
        .start_monitoring(InjectionContext {
            text: TERMINAL_DICTATION.into(),
            timestamp: Default::default(),
            instant: Instant::now(),
            window_class: WEZTERM_WINDOW_CLASS.into(),
            window_pid: None,
            window_title: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(pairs.len(), 1, "{pairs:?}");
}

#[tokio::test]
async fn correction_learning_logs_no_dictated_word_and_no_command_reply() {
    let log = Log::default();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(log.clone())
        .init();

    let dir = tempfile::tempdir().unwrap();
    let config = MonitorConfig {
        monitor_duration_secs: 1,
        auto_promote_threshold: 2,
        store_path: dir.path().join("corrections.json"),
        substitutions_path: dir.path().join("substitutions.txt"),
        ..MonitorConfig::default()
    };

    replace_a_dictated_word_with_a_reply(&config).await;
    replace_a_dictated_word_with_a_reply(&config).await;

    std::fs::write(&config.store_path, format!(r#"{{"version": "{SELECTED_WORD}"}}"#)).unwrap();
    replace_a_dictated_word_with_a_reply(&config).await;
    replace_a_dictated_word_with_a_reply(&config).await;

    CorrectionStore::load(&config).unwrap().remove(SELECTED_WORD).unwrap();
    replace_a_dictated_word_with_a_reply(&config).await;

    edit_a_dictated_word_in_wezterm(&config).await;

    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for expected in [
        "Correction monitoring started for 1s (39 chars of text)",
        "New correction recorded: 10 chars to 26 chars",
        "Correction count updated: 10 chars to 26 chars (count: 2)",
        "Auto-promoted correction to substitutions: 10 chars to 26 chars",
        "Correction auto-promoted to substitution: 10 chars to 26 chars",
        "Correction auto-promoted to substitution: 10 chars to 14 chars",
        "Starting fresh because the corrections file has a Data error",
        "Substitution already exists: 10 chars to 26 chars",
        "Removed and blocklisted correction: 10 chars to 26 chars",
        "Ignoring a blocklisted correction: 10 chars to 26 chars",
    ] {
        assert!(logged.contains(expected), "missing {expected:?} in:\n{logged}");
    }
    for word in [DICTATION, REPLY, TERMINAL_DICTATION, TERMINAL_EDIT].join(" ").split(' ') {
        assert!(!logged.contains(word), "found {word:?} in:\n{logged}");
    }
}
