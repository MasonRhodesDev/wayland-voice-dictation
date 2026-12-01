use std::time::Duration;

use futures_util::future::{join_all, BoxFuture};
use tracing::debug;

use super::words::{self, ContextWords};

pub const PROVIDER_TIMEOUT: Duration = Duration::from_millis(300);

#[cfg(all(feature = "correction", target_os = "linux"))]
const MAX_FOCUSED_CHARS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(not(all(feature = "correction", target_os = "linux")), allow(dead_code))]
pub enum ContextKind {
    Accessibility,
    Terminal,
    WindowTitle,
}

#[derive(Clone, Default)]
#[cfg_attr(not(feature = "correction"), allow(dead_code))]
pub struct ContextTarget {
    pub class: String,
    pub title: String,
    pub pid: Option<u32>,
}

pub trait ContextProvider: Send + Sync {
    fn kind(&self) -> ContextKind;

    fn collect<'a>(&'a self, target: &'a ContextTarget) -> BoxFuture<'a, Option<String>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceSwitches {
    pub focused_field: bool,
    pub terminal_pane: bool,
    pub window_title: bool,
}

impl SourceSwitches {
    fn allows(&self, kind: ContextKind) -> bool {
        match kind {
            ContextKind::Accessibility => self.focused_field,
            ContextKind::Terminal => self.terminal_pane,
            ContextKind::WindowTitle => self.window_title,
        }
    }
}

#[derive(Default)]
pub struct ContextSources {
    texts: Vec<(ContextKind, String)>,
}

impl ContextSources {
    pub fn new(mut texts: Vec<(ContextKind, String)>) -> Self {
        texts.retain(|(_, t)| !t.trim().is_empty());
        texts.sort_by_key(|(kind, _)| *kind);
        Self { texts }
    }

    pub fn is_empty(&self) -> bool {
        self.texts.is_empty()
    }

    pub fn kinds(&self) -> Vec<ContextKind> {
        self.texts.iter().map(|(k, _)| *k).collect()
    }

    pub fn extract(&self, cap: usize) -> ContextWords {
        let sources: Vec<&str> = self.texts.iter().map(|(_, t)| t.as_str()).collect();
        ContextWords::new(words::extract(&sources, cap))
    }
}

pub async fn collect(
    providers: &[Box<dyn ContextProvider>],
    target: &ContextTarget,
    budget: Duration,
) -> ContextSources {
    let asks = providers.iter().map(|p| async move {
        match tokio::time::timeout(budget, p.collect(target)).await {
            Ok(text) => text.map(|t| (p.kind(), t)),
            Err(_) => {
                debug!("context: {:?} provider timed out", p.kind());
                None
            }
        }
    });
    ContextSources::new(join_all(asks).await.into_iter().flatten().collect())
}

pub fn providers(switches: SourceSwitches) -> Vec<Box<dyn ContextProvider>> {
    let mut available: Vec<Box<dyn ContextProvider>> = Vec::new();
    #[cfg(all(feature = "correction", target_os = "linux"))]
    available.push(Box::new(AtspiFocusProvider::default()));
    if crate::platform::FocusTarget::REPORTS_TITLE {
        #[cfg(feature = "correction")]
        available.push(Box::new(WeztermPaneProvider));
        available.push(Box::new(WindowTitleProvider));
    }
    available.retain(|p| switches.allows(p.kind()));
    available
}

struct WindowTitleProvider;

impl ContextProvider for WindowTitleProvider {
    fn kind(&self) -> ContextKind {
        ContextKind::WindowTitle
    }

    fn collect<'a>(&'a self, target: &'a ContextTarget) -> BoxFuture<'a, Option<String>> {
        let title = Some(target.title.clone()).filter(|t| !t.trim().is_empty());
        Box::pin(async move { title })
    }
}

#[cfg(feature = "correction")]
struct WeztermPaneProvider;

#[cfg(feature = "correction")]
impl ContextProvider for WeztermPaneProvider {
    fn kind(&self) -> ContextKind {
        ContextKind::Terminal
    }

    fn collect<'a>(&'a self, target: &'a ContextTarget) -> BoxFuture<'a, Option<String>> {
        use correction_engine::wezterm::WeztermClient;

        Box::pin(async move {
            if target.class != crate::platform::WEZTERM_APP_ID || target.title.trim().is_empty() {
                return None;
            }
            let cli = crate::platform::wezterm_cli()?;
            let panes = cli.list_panes().await.ok()?;
            let pane = pick_pane(&panes, &target.title)?;
            cli.get_text(pane).await.ok()
        })
    }
}

#[cfg(feature = "correction")]
fn pick_pane(panes: &[correction_engine::wezterm::PaneEntry], window_title: &str) -> Option<u64> {
    let mut matches = panes
        .iter()
        .filter(|p| p.is_active && !p.title.is_empty() && window_title.contains(&p.title));
    let first = matches.next()?;
    match matches.next() {
        None => Some(first.pane_id),
        Some(_) => None,
    }
}

#[cfg(all(feature = "correction", target_os = "linux"))]
#[derive(Default)]
struct AtspiFocusProvider {
    reader: tokio::sync::Mutex<Option<std::sync::Arc<correction_engine::FocusedTextReader>>>,
}

#[cfg(all(feature = "correction", target_os = "linux"))]
impl ContextProvider for AtspiFocusProvider {
    fn kind(&self) -> ContextKind {
        ContextKind::Accessibility
    }

    fn collect<'a>(&'a self, target: &'a ContextTarget) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let pid = target.pid?;
            let reader = {
                let mut slot = self.reader.lock().await;
                if slot.is_none() {
                    match correction_engine::FocusedTextReader::connect().await {
                        Ok(r) => *slot = Some(std::sync::Arc::new(r)),
                        Err(e) => {
                            debug!("context: accessibility bus unavailable: {}", e);
                            return None;
                        }
                    }
                }
                slot.clone()?
            };
            match reader.read(pid, MAX_FOCUSED_CHARS).await {
                Ok(text) => text,
                Err(e) => {
                    debug!("context: focused field read failed, reconnecting next time: {}", e);
                    let mut slot = self.reader.lock().await;
                    if slot.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &reader))
                    {
                        *slot = None;
                    }
                    None
                }
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Fixed(pub ContextKind, pub Option<&'static str>);

    impl ContextProvider for Fixed {
        fn kind(&self) -> ContextKind {
            self.0
        }
        fn collect<'a>(&'a self, _: &'a ContextTarget) -> BoxFuture<'a, Option<String>> {
            let text = self.1.map(str::to_string);
            Box::pin(async move { text })
        }
    }

    pub(crate) struct Hangs(pub ContextKind);

    impl ContextProvider for Hangs {
        fn kind(&self) -> ContextKind {
            self.0
        }
        fn collect<'a>(&'a self, _: &'a ContextTarget) -> BoxFuture<'a, Option<String>> {
            Box::pin(std::future::pending())
        }
    }

    fn kinds(providers: &[Box<dyn ContextProvider>]) -> Vec<ContextKind> {
        providers.iter().map(|p| p.kind()).collect()
    }

    #[test]
    fn priority_is_focused_field_then_terminal_then_title() {
        assert!(ContextKind::Accessibility < ContextKind::Terminal);
        assert!(ContextKind::Terminal < ContextKind::WindowTitle);
    }

    #[test]
    fn sources_merge_in_priority_order() {
        let sources = ContextSources::new(vec![
            (ContextKind::WindowTitle, "chezmoi".into()),
            (ContextKind::Terminal, "kubectl".into()),
            (ContextKind::Accessibility, "hyprctl".into()),
        ]);
        assert_eq!(
            sources.kinds(),
            vec![ContextKind::Accessibility, ContextKind::Terminal, ContextKind::WindowTitle]
        );
        assert_eq!(sources.extract(1).glossary(), vec!["hyprctl"]);
    }

    #[test]
    fn blank_texts_are_dropped() {
        let sources = ContextSources::new(vec![
            (ContextKind::Terminal, "  \n".into()),
            (ContextKind::WindowTitle, "chezmoi".into()),
        ]);
        assert_eq!(sources.kinds(), vec![ContextKind::WindowTitle]);
    }

    #[tokio::test]
    async fn slow_and_empty_providers_are_skipped() {
        let providers: Vec<Box<dyn ContextProvider>> = vec![
            Box::new(Fixed(ContextKind::WindowTitle, Some("chezmoi"))),
            Box::new(Hangs(ContextKind::Accessibility)),
            Box::new(Fixed(ContextKind::Terminal, None)),
        ];
        let sources =
            collect(&providers, &ContextTarget::default(), Duration::from_millis(20)).await;
        assert_eq!(sources.kinds(), vec![ContextKind::WindowTitle]);
    }

    #[tokio::test]
    async fn window_title_provider_skips_empty_titles() {
        let target = ContextTarget { title: "  ".into(), ..ContextTarget::default() };
        assert_eq!(WindowTitleProvider.collect(&target).await, None);
        let target = ContextTarget { title: "nvim".into(), ..ContextTarget::default() };
        assert_eq!(WindowTitleProvider.collect(&target).await.as_deref(), Some("nvim"));
    }

    #[test]
    fn switched_off_sources_have_no_provider() {
        let none =
            SourceSwitches { focused_field: false, terminal_pane: false, window_title: false };
        assert!(providers(none).is_empty());
        let title_only = SourceSwitches { window_title: true, ..none };
        let expected = if crate::platform::FocusTarget::REPORTS_TITLE {
            vec![ContextKind::WindowTitle]
        } else {
            Vec::new()
        };
        assert_eq!(kinds(&providers(title_only)), expected);
    }

    #[cfg(feature = "correction")]
    #[tokio::test]
    async fn wezterm_provider_ignores_other_windows() {
        let target = ContextTarget {
            class: "firefox".into(),
            title: "nvim".into(),
            ..ContextTarget::default()
        };
        assert_eq!(WeztermPaneProvider.collect(&target).await, None);
    }

    #[cfg(all(feature = "correction", target_os = "linux"))]
    #[tokio::test]
    async fn focused_field_provider_needs_a_pid() {
        let target = ContextTarget { class: "zenity".into(), ..ContextTarget::default() };
        assert_eq!(AtspiFocusProvider::default().collect(&target).await, None);
    }

    #[cfg(feature = "correction")]
    #[test]
    fn pick_pane_needs_one_active_title_match() {
        use correction_engine::wezterm::PaneEntry;
        let pane = |pane_id, is_active, title: &str| PaneEntry {
            pane_id,
            is_active,
            title: title.to_string(),
            workspace: String::new(),
        };
        let panes = vec![pane(1, false, "nvim"), pane(2, true, "zsh"), pane(3, true, "nvim")];
        assert_eq!(pick_pane(&panes, "[1/2] nvim"), Some(3));
        assert_eq!(pick_pane(&panes, "something else"), None);
        assert_eq!(pick_pane(&[pane(1, false, "x")], "x"), None);
        let twins = vec![pane(4, true, "zsh"), pane(5, true, "zsh")];
        assert_eq!(pick_pane(&twins, "zsh"), None);
    }
}
