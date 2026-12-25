use std::future::Future;
use std::time::Duration;

use anyhow::{ensure, Result};
use tracing::debug;

pub async fn type_words<Typed>(
    text: &str,
    word_delay_ms: u64,
    mut on_progress: impl FnMut(usize, usize),
    mut type_chunk: impl FnMut(String) -> Typed,
) -> Result<()>
where
    Typed: Future<Output = Result<()>>,
{
    debug!("Typing {} characters", text.chars().count());

    let words: Vec<&str> = text.split_whitespace().collect();
    let total = words.len();
    on_progress(0, total);

    if word_delay_ms > 0 {
        for (i, word) in words.iter().enumerate() {
            let chunk = if i == 0 { (*word).to_string() } else { format!(" {word}") };
            type_chunk(chunk).await?;
            on_progress(i + 1, total);
            tokio::time::sleep(Duration::from_millis(word_delay_ms)).await;
        }
    } else {
        type_chunk(text.to_string()).await?;
        on_progress(total, total);
    }

    Ok(())
}

pub(crate) fn refuse_in_unit_tests() -> Result<()> {
    ensure!(!cfg!(test), "unit tests must not type into the desktop");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_real_typing_function_refuses_to_run_in_a_unit_test() {
        let mut progress = Vec::new();
        let typed =
            crate::platform::type_text_with_progress("typed by a test", 0, |done, total| {
                progress.push((done, total));
            })
            .await;
        assert!(typed.unwrap_err().to_string().contains("unit tests must not type"));
        assert!(progress.is_empty());
    }

    #[tokio::test]
    async fn a_delay_types_word_by_word_and_no_delay_types_the_text_at_once() {
        for (delay, expected) in [(0, vec!["two  words"]), (1, vec!["two", " words"])] {
            let mut typed = Vec::new();
            type_words(
                "two  words",
                delay,
                |_, _| {},
                |chunk| {
                    typed.push(chunk);
                    async { Ok(()) }
                },
            )
            .await
            .unwrap();
            assert_eq!(typed, expected);
        }
    }
}
