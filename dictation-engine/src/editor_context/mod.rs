mod file_kind;
mod picture;
mod placement;
mod vscode_folders;

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tracing::debug;

use crate::context::{ContextTarget, FocusedField};
use crate::platform;
use crate::window_detect::AppCategory;
use file_kind::{FileKind, TitleFile};
use picture::WindowPicture;
use placement::Placement;

const CURSOR_TIMEOUT: Duration = Duration::from_millis(300);
const SETTLE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EditorContext {
    file: Option<FileKind>,
    placement: Option<Placement>,
}

impl EditorContext {
    pub fn format(self, text: &str) -> String {
        placement::format(text, self.file, self.placement)
    }

    fn or_from_picture(self, tsv: &str, title: &str) -> Self {
        let picture = WindowPicture::from_tesseract_tsv(tsv);
        Self {
            file: self.file.or_else(|| picture.file(title)),
            placement: self.placement.or_else(|| picture.placement()),
        }
    }
}

pub struct EditorReader {
    enabled: bool,
    picture: bool,
    field: Arc<FocusedField>,
}

pub struct EditorReading(JoinHandle<EditorContext>);

impl EditorReader {
    pub fn new(enabled: bool, picture: bool) -> Self {
        Self { enabled, picture, field: Arc::default() }
    }

    pub fn start(
        &self,
        category: AppCategory,
        target: Option<ContextTarget>,
    ) -> Option<EditorReading> {
        if !self.enabled || category != AppCategory::Editor || !platform::FocusTarget::REPORTS_TITLE
        {
            return None;
        }
        let target = target?;
        let field = Arc::clone(&self.field);
        let picture = self.picture;
        Some(EditorReading(tokio::spawn(async move { read(&field, &target, picture).await })))
    }
}

async fn read(field: &FocusedField, target: &ContextTarget, picture: bool) -> EditorContext {
    let before_cursor = tokio::time::timeout(CURSOR_TIMEOUT, field.before_caret(target.pid));
    let folders = async {
        if file_kind::needs_vscode_folders(&target.class) {
            vscode_folders::read(&target.title, target.pid).await
        } else {
            Vec::new()
        }
    };
    let (before_cursor, folders) = tokio::join!(before_cursor, folders);
    let title = file_kind::from_title(&target.class, &target.title, &folders);
    let known = EditorContext {
        file: match title {
            TitleFile::Open(kind) => kind,
            TitleFile::NotShown => None,
        },
        placement: before_cursor.ok().flatten().as_deref().map(Placement::after),
    };
    if title != TitleFile::NotShown || !picture {
        return known;
    }
    match platform::read_window_picture(target.area.as_deref()).await {
        Ok(tsv) => known.or_from_picture(&tsv, &target.title),
        Err(e) => {
            debug!("Editor context: no window picture: {:#}", e);
            known
        }
    }
}

impl EditorReading {
    pub async fn settle(mut self) -> EditorContext {
        match tokio::time::timeout(SETTLE_TIMEOUT, &mut self.0).await {
            Ok(read) => read.unwrap_or_default(),
            Err(_) => {
                debug!("Editor context: still reading at stop, the text stays as it is");
                EditorContext::default()
            }
        }
    }
}

impl Drop for EditorReading {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPOKEN: &str = "Rename the parser function.";

    fn editor(title: &str) -> Option<ContextTarget> {
        Some(ContextTarget {
            class: "dev.zed.Zed".into(),
            title: title.into(),
            ..Default::default()
        })
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_file_name_alone_drops_the_period_in_code() {
        let reader = EditorReader::new(true, false);
        let reading = reader.start(AppCategory::Editor, editor("parser \u{2014} main.rs")).unwrap();
        assert_eq!(reading.settle().await.format(SPOKEN), "Rename the parser function");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_open_file_of_unknown_kind_leaves_the_text() {
        let reader = EditorReader::new(true, true);
        let reading =
            reader.start(AppCategory::Editor, editor("next.js \u{2014} LICENSE")).unwrap();
        assert_eq!(reading.settle().await.format(SPOKEN), SPOKEN);
    }

    #[tokio::test]
    async fn only_editors_are_read_and_only_when_switched_on() {
        let on = EditorReader::new(true, true);
        for category in AppCategory::ALL.into_iter().filter(|c| *c != AppCategory::Editor) {
            assert!(on.start(category, editor("main.rs")).is_none());
        }
        assert!(on.start(AppCategory::Editor, None).is_none());
        let off = EditorReader::new(false, true);
        assert!(off.start(AppCategory::Editor, editor("main.rs")).is_none());
    }

    #[tokio::test]
    async fn a_slow_reading_does_not_hold_the_text_back() {
        let reading = EditorReading(tokio::spawn(std::future::pending()));
        let started = std::time::Instant::now();
        assert_eq!(reading.settle().await, EditorContext::default());
        assert!(started.elapsed() < SETTLE_TIMEOUT + Duration::from_secs(1));
    }

    #[test]
    fn the_picture_fills_only_what_is_missing() {
        let tsv = "1\t1\t0\t0\t0\t0\t0\t0\t1600\t1000\t-1\t\n\
                   5\t1\t1\t1\t1\t1\t10\t20\t40\t15\t90\tmain.rs\n\
                   5\t1\t1\t1\t2\t1\t10\t50\t40\t15\t90\tmain.rs\n";
        let unnamed = EditorContext { file: None, placement: Some(Placement::MidSentence) };
        assert_eq!(
            unnamed.or_from_picture(tsv, "scratch").format(SPOKEN),
            "rename the parser function"
        );
        let named = EditorContext { file: Some(FileKind::Prose), placement: None };
        assert_eq!(named.or_from_picture(tsv, "scratch").format(SPOKEN), SPOKEN);
    }
}
