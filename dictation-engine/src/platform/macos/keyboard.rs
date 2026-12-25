use std::time::Duration;

use anyhow::{anyhow, Result};
use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

use crate::platform::typing::{refuse_in_unit_tests, type_words};
use crate::platform::utf16::utf16_chunks;

const MAX_UTF16_PER_EVENT: usize = 20;
const CHUNK_DELAY: Duration = Duration::from_millis(5);

pub(crate) async fn type_text_with_progress(
    text: &str,
    word_delay_ms: u64,
    on_progress: impl FnMut(usize, usize),
) -> Result<()> {
    refuse_in_unit_tests()?;
    if !super::permissions::can_post_events() {
        return Err(anyhow!("{}", super::permissions::accessibility()));
    }
    type_words(text, word_delay_ms, on_progress, |chunk| async move { type_string(&chunk).await })
        .await
}

async fn type_string(text: &str) -> Result<()> {
    for chunk in utf16_chunks(text, MAX_UTF16_PER_EVENT) {
        post_chunk(chunk)?;
        tokio::time::sleep(CHUNK_DELAY).await;
    }
    Ok(())
}

fn post_chunk(chunk: &str) -> Result<()> {
    refuse_in_unit_tests()?;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| anyhow!("Failed to create a CGEventSource"))?;
    for key_down in [true, false] {
        let event = CGEvent::new_keyboard_event(source.clone(), 0, key_down)
            .map_err(|()| anyhow!("Failed to create a keyboard CGEvent"))?;
        event.set_flags(CGEventFlags::CGEventFlagNull);
        event.set_string(chunk);
        event.post(CGEventTapLocation::HID);
    }
    Ok(())
}
