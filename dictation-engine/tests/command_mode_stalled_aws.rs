#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use dictation_config::LlmCorrectionConfig;
use dictation_engine::command_mode::{rewrite_within, Backend};

#[tokio::test]
async fn a_stalled_aws_cli_does_not_hold_command_mode_past_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let started_marker = dir.path().join("started");
    let aws = dir.path().join("aws");
    std::fs::write(&aws, format!("#!/bin/sh\n: > '{}'\nexec sleep 8\n", started_marker.display()))
        .unwrap();
    std::fs::set_permissions(&aws, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));

    let backend = Backend::Bedrock(LlmCorrectionConfig {
        model: "test-model".into(),
        region: "invalid-region-0".into(),
        aws_profile: "test-profile".into(),
        timeout_ms: 60_000,
    });
    let started = Instant::now();
    let result =
        rewrite_within(Duration::from_secs(2), backend, "text".into(), "instruction".into()).await;
    let elapsed = started.elapsed();

    assert!(started_marker.exists(), "the stalled aws was never run");
    let message = result.unwrap_err().to_string();
    assert!(message.contains("did not finish within 2000 ms"), "{message}");
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}
