use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::FocusTarget;

const PICTURE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn read_window_picture(area: Option<&str>) -> Result<String> {
    let area = area.context("the window has no known position")?;
    tokio::time::timeout(PICTURE_TIMEOUT, picture_text(area))
        .await
        .context("reading the picture took too long")?
}

async fn picture_text(area: &str) -> Result<String> {
    let mut tesseract = Command::new("tesseract")
        .args(["stdin", "stdout", "--psm", "6", "tsv"])
        .env("OMP_THREAD_LIMIT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("tesseract did not start")?;
    let mut to_tesseract = tesseract.stdin.take().context("tesseract has no input")?;

    let grim = Command::new("grim")
        .args(["-t", "ppm", "-g", area, "-"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("grim did not start")?;
    let picture = succeeded("grim", grim)?;
    let now = FocusTarget::capture().await;
    if now.as_ref().and_then(FocusTarget::area) != Some(area) {
        bail!("another window has the focus now");
    }

    to_tesseract.write_all(&picture).await.context("tesseract stopped reading")?;
    drop(to_tesseract);
    let tsv = succeeded("tesseract", tesseract.wait_with_output().await?)?;
    String::from_utf8(tsv).context("tesseract did not answer in UTF-8")
}

fn succeeded(program: &str, output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!("{program} failed with {}", output.status);
    }
    Ok(output.stdout)
}
