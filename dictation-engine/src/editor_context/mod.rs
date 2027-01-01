mod caret;
mod file_kind;
mod picture;
mod placement;
mod vscode_folders;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::task::{spawn_blocking, JoinHandle};
use tokio::time::MissedTickBehavior;
use tracing::debug;

use crate::context::{ContextTarget, FocusedField};
use crate::platform::{self, PictureText};
use crate::window_detect::AppCategory;
use caret::{CaretSearch, Screen};
use file_kind::{FileKind, TitleFile};
use picture::WindowPicture;
use placement::Placement;

const CURSOR_TIMEOUT: Duration = Duration::from_millis(300);
const CARET_PICTURES: usize = 12;
const CARET_PICTURE_INTERVAL: Duration = Duration::from_millis(100);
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
}

pub struct EditorReader {
    enabled: bool,
    picture: bool,
    field: Arc<FocusedField>,
}

type Known = Arc<Mutex<EditorContext>>;

pub struct EditorReading {
    known: Known,
    task: JoinHandle<()>,
}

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
        let known = Known::default();
        let task = tokio::spawn({
            let known = Arc::clone(&known);
            async move { read(&field, &target, picture, &known).await }
        });
        Some(EditorReading { known, task })
    }
}

async fn read(field: &FocusedField, target: &ContextTarget, picture: bool, known: &Known) {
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
    let mut context = EditorContext {
        file: match title {
            TitleFile::Open(kind) => kind,
            TitleFile::NotShown => None,
        },
        placement: before_cursor.ok().flatten().as_deref().map(Placement::after),
    };
    store(known, context);
    if !picture {
        return;
    }
    if title == TitleFile::NotShown {
        context.file = or_none(file_from_picture(target).await);
        store(known, context);
    }
    if context.file == Some(FileKind::Code) && context.placement.is_none() {
        context.placement = or_none(placement_from_picture(target).await);
        store(known, context);
    }
}

fn store(known: &Known, context: EditorContext) {
    *known.lock().unwrap_or_else(|e| e.into_inner()) = context;
}

fn or_none<T>(read: Result<Option<T>>) -> Option<T> {
    read.unwrap_or_else(|e| {
        debug!("Editor context: no window picture: {:#}", e);
        None
    })
}

async fn file_from_picture(target: &ContextTarget) -> Result<Option<FileKind>> {
    let picture = platform::take_window_picture(target.area.as_deref()).await?;
    let words = platform::read_picture(&picture, PictureText::WordPositions).await?;
    Ok(WindowPicture::from_tesseract_tsv(&words).file(&target.title))
}

async fn placement_from_picture(target: &ContextTarget) -> Result<Option<Placement>> {
    let mut search = CaretSearch::default();
    let mut interval = tokio::time::interval(CARET_PICTURE_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut lines = Vec::new();
    for pictures_left in (0..CARET_PICTURES).rev() {
        interval.tick().await;
        let picture = platform::take_window_picture(target.area.as_deref()).await?;
        (search, lines) = spawn_blocking(move || {
            let lines = Screen::from_ppm(&picture)
                .map(|screen| search.lines_before_caret(&screen, pictures_left == 0))
                .unwrap_or_default();
            (search, lines)
        })
        .await?;
        if !lines.is_empty() {
            break;
        }
    }
    for line in lines {
        let text = platform::read_picture(&line.image, PictureText::OneLine).await?;
        if let Some(before_cursor) = line.text_after_line_number(&text) {
            return Ok(Placement::after_picture_text(&before_cursor));
        }
    }
    Ok(None)
}

impl EditorReading {
    pub async fn settle(mut self) -> EditorContext {
        if tokio::time::timeout(SETTLE_TIMEOUT, &mut self.task).await.is_err() {
            debug!("Editor context: still reading at stop, only what is known so far counts");
        }
        *self.known.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for EditorReading {
    fn drop(&mut self) {
        self.task.abort();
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
    async fn a_slow_reading_keeps_what_is_known_and_does_not_hold_the_text_back() {
        let file = EditorContext { file: Some(FileKind::Code), placement: None };
        let reading = EditorReading {
            known: Arc::new(Mutex::new(file)),
            task: tokio::spawn(std::future::pending()),
        };
        let started = std::time::Instant::now();
        assert_eq!(reading.settle().await.format(SPOKEN), "Rename the parser function");
        assert!(started.elapsed() < SETTLE_TIMEOUT + Duration::from_secs(1));
    }
}
