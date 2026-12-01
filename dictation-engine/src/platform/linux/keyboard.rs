use anyhow::Result;
use std::time::Duration;
use tracing::debug;

fn wtype_args(text: &str) -> [&str; 2] {
    ["--", text]
}

async fn run_wtype(text: &str) -> Result<()> {
    let output = tokio::process::Command::new("wtype").args(wtype_args(text)).output().await?;
    if !output.status.success() {
        anyhow::bail!("wtype failed with {}", output.status);
    }
    Ok(())
}

pub async fn type_text_with_progress(
    text: &str,
    word_delay_ms: u64,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<()> {
    debug!("Typing text: {}", text);

    let words: Vec<&str> = text.split_whitespace().collect();
    let total = words.len();
    on_progress(0, total);

    if word_delay_ms > 0 {
        for (i, word) in words.iter().enumerate() {
            let chunk = if i == 0 { (*word).to_string() } else { format!(" {}", word) };
            run_wtype(&chunk).await?;
            on_progress(i + 1, total);
            tokio::time::sleep(Duration::from_millis(word_delay_ms)).await;
        }
    } else {
        run_wtype(text).await?;
        on_progress(total, total);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_passed_after_the_option_separator() {
        assert_eq!(wtype_args("- first item"), ["--", "- first item"]);
        assert_eq!(wtype_args("--version"), ["--", "--version"]);
        assert_eq!(wtype_args("plain"), ["--", "plain"]);
    }
}
