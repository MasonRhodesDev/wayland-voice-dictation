#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use dictation_config::LlmCorrectionConfig;
use dictation_engine::command_mode::{rewrite_within, Backend};
use dictation_engine::post_processing::CredentialCache;

fn is_running(pid: libc::pid_t) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[tokio::test]
async fn a_stalled_aws_cli_is_killed_with_its_children_at_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let survivor = dir.path().join("survivor");
    let aws = dir.path().join("aws");
    let script = format!(
        "#!/bin/sh\necho $$ > '{}'\n(sleep 4; : > '{}') &\nwait\n",
        pid_file.display(),
        survivor.display()
    );
    std::fs::write(&aws, script).unwrap();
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
    let result = rewrite_within(
        Duration::from_secs(2),
        backend,
        CredentialCache::default(),
        "text".into(),
        "instruction".into(),
    )
    .await;
    let elapsed = started.elapsed();

    let pid = std::fs::read_to_string(&pid_file).expect("the stalled aws was never run");
    let pid: libc::pid_t = pid.trim().parse().unwrap();
    let message = result.unwrap_err().to_string();
    assert!(message.contains("did not finish"), "{message}");
    assert!(elapsed < Duration::from_millis(3500), "took {elapsed:?}");

    while started.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!is_running(pid), "the stalled aws is still running");
    assert!(!survivor.exists(), "a child of the stalled aws outlived it");
}
