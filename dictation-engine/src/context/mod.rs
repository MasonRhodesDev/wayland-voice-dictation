mod sources;
mod words;

use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use tokio::task::JoinHandle;
use tracing::{debug, info};

pub use sources::{ContextProvider, ContextTarget, SourceSwitches};
pub use words::ContextWords;

pub const SETTLE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Default)]
pub struct ContextBias {
    state: Arc<RwLock<BiasState>>,
}

#[derive(Default)]
struct BiasState {
    session: u64,
    version: u64,
    words: ContextWords,
}

impl std::fmt::Debug for ContextBias {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ContextBias({} words)", self.read().words.len())
    }
}

impl ContextBias {
    fn read(&self) -> RwLockReadGuard<'_, BiasState> {
        self.state.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, BiasState> {
        self.state.write().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn begin_session(&self) -> ContextSession {
        let mut state = self.write();
        state.session += 1;
        state.version += 1;
        state.words = ContextWords::default();
        ContextSession { bias: self.clone(), session: state.session }
    }

    pub fn clear(&self) {
        drop(self.begin_session());
    }

    pub fn words(&self) -> ContextWords {
        self.read().words.clone()
    }

    pub fn snapshot(&self) -> (u64, ContextWords) {
        let state = self.read();
        (state.version, state.words.clone())
    }
}

pub struct ContextSession {
    bias: ContextBias,
    session: u64,
}

impl ContextSession {
    pub fn publish(&self, words: ContextWords) -> bool {
        let mut state = self.bias.write();
        if state.session != self.session {
            return false;
        }
        state.words = words;
        state.version += 1;
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextSettings {
    pub enabled: bool,
    pub sources: SourceSwitches,
    pub max_words: usize,
}

pub struct ContextGatherer {
    bias: ContextBias,
    providers: Arc<Vec<Box<dyn ContextProvider>>>,
    max_words: usize,
    budget: Duration,
}

impl ContextGatherer {
    pub fn new(bias: ContextBias, settings: ContextSettings) -> Self {
        let providers =
            if settings.enabled { sources::providers(settings.sources) } else { Vec::new() };
        Self::with_providers(bias, providers, settings.max_words, sources::PROVIDER_TIMEOUT)
    }

    fn with_providers(
        bias: ContextBias,
        providers: Vec<Box<dyn ContextProvider>>,
        max_words: usize,
        budget: Duration,
    ) -> Self {
        Self { bias, providers: Arc::new(providers), max_words, budget }
    }

    pub fn is_active(&self) -> bool {
        !self.providers.is_empty() && self.max_words > 0
    }

    pub fn warm(&self) {
        if self.is_active() {
            tokio::task::spawn_blocking(words::warm);
        }
    }

    pub fn start(&self, target: Option<ContextTarget>) -> Option<JoinHandle<()>> {
        let session = self.bias.begin_session();
        if !self.is_active() {
            return None;
        }
        let target = target?;
        let providers = Arc::clone(&self.providers);
        let max_words = self.max_words;
        let budget = self.budget;
        Some(tokio::spawn(async move {
            let sources = sources::collect(&providers, &target, budget).await;
            if sources.is_empty() {
                debug!("Context biasing: no source had text");
                return;
            }
            let kinds = sources.kinds();
            let Ok(words) = tokio::task::spawn_blocking(move || sources.extract(max_words)).await
            else {
                return;
            };
            let count = words.len();
            let texts: Vec<String> = words.texts().into_iter().map(str::to_string).collect();
            if session.publish(words) {
                info!("Context biasing: {} words from {:?}", count, kinds);
                debug!("Context words: {:?}", texts);
            }
        }))
    }

    pub async fn settle(gathering: Option<JoinHandle<()>>) {
        let Some(mut handle) = gathering else { return };
        if tokio::time::timeout(SETTLE_TIMEOUT, &mut handle).await.is_err() {
            debug!("Context biasing: gathering still running at stop, recording goes without it");
            handle.abort();
        }
    }

    pub fn end(&self, gathering: Option<JoinHandle<()>>) {
        if let Some(handle) = gathering {
            handle.abort();
        }
        self.bias.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::sources::tests::{Fixed, Hangs};
    use super::sources::ContextKind;
    use super::*;

    fn gatherer(providers: Vec<Box<dyn ContextProvider>>) -> (ContextBias, ContextGatherer) {
        let bias = ContextBias::default();
        let gatherer =
            ContextGatherer::with_providers(bias.clone(), providers, 40, Duration::from_millis(50));
        (bias, gatherer)
    }

    fn target() -> Option<ContextTarget> {
        Some(ContextTarget { class: "editor".into(), title: "notes".into(), pid: None })
    }

    #[tokio::test]
    async fn gathered_words_reach_the_shared_handle() {
        let (bias, gatherer) =
            gatherer(vec![Box::new(Fixed(ContextKind::Terminal, Some("run kubectl apply")))]);
        gatherer.start(target()).unwrap().await.unwrap();
        assert_eq!(bias.words().glossary(), vec!["kubectl"]);
    }

    #[tokio::test]
    async fn start_returns_before_a_hanging_provider_answers() {
        let (bias, gatherer) = gatherer(vec![Box::new(Hangs(ContextKind::Accessibility))]);
        let started = std::time::Instant::now();
        let handle = gatherer.start(target());
        assert!(started.elapsed() < Duration::from_millis(20));
        assert!(handle.is_some());
        assert!(bias.words().is_empty());
        gatherer.end(handle);
    }

    #[tokio::test]
    async fn a_new_session_clears_the_previous_words() {
        let (bias, gatherer) =
            gatherer(vec![Box::new(Fixed(ContextKind::Terminal, Some("kubectl")))]);
        gatherer.start(target()).unwrap().await.unwrap();
        assert!(!bias.words().is_empty());
        let handle = gatherer.start(None);
        assert!(handle.is_none());
        assert!(bias.words().is_empty());
    }

    #[tokio::test]
    async fn settling_gives_up_on_a_hanging_provider() {
        let (bias, gatherer) = gatherer(vec![Box::new(Hangs(ContextKind::Accessibility))]);
        let gatherer = ContextGatherer { budget: Duration::from_secs(60), ..gatherer };
        let started = std::time::Instant::now();
        ContextGatherer::settle(gatherer.start(target())).await;
        assert!(started.elapsed() < SETTLE_TIMEOUT + Duration::from_secs(1));
        assert!(bias.words().is_empty());
    }

    #[test]
    fn a_stale_session_cannot_publish() {
        let bias = ContextBias::default();
        let old = bias.begin_session();
        let current = bias.begin_session();
        let words = ContextWords::new(words::extract(&["kubectl"], 10));
        assert!(!old.publish(words.clone()));
        assert!(bias.words().is_empty());
        assert!(current.publish(words));
        assert_eq!(bias.words().glossary(), vec!["kubectl"]);
        bias.clear();
        assert!(bias.words().is_empty());
    }

    #[test]
    fn every_change_moves_the_version() {
        let bias = ContextBias::default();
        let (v0, _) = bias.snapshot();
        let session = bias.begin_session();
        let (v1, _) = bias.snapshot();
        session.publish(ContextWords::new(words::extract(&["kubectl"], 10)));
        let (v2, words) = bias.snapshot();
        assert!(v0 < v1 && v1 < v2);
        assert_eq!(words.len(), 1);
    }

    #[tokio::test]
    async fn disabled_gathering_reads_nothing() {
        let bias = ContextBias::default();
        let settings = ContextSettings {
            enabled: false,
            sources: SourceSwitches {
                focused_field: true,
                terminal_pane: true,
                window_title: true,
            },
            max_words: 40,
        };
        let gatherer = ContextGatherer::new(bias.clone(), settings);
        assert!(!gatherer.is_active());
        assert!(gatherer.start(target()).is_none());
        assert!(bias.words().is_empty());
    }

    #[tokio::test]
    async fn zero_max_words_reads_nothing() {
        let bias = ContextBias::default();
        let gatherer = ContextGatherer::with_providers(
            bias.clone(),
            vec![Box::new(Fixed(ContextKind::WindowTitle, Some("kubectl")))],
            0,
            Duration::from_millis(50),
        );
        assert!(gatherer.start(target()).is_none());
    }
}
