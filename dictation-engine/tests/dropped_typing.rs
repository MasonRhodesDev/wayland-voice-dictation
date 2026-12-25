#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use dictation_engine::platform::type_text_with_progress;

#[tokio::test]
async fn dropping_the_typing_kills_wtype() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let wtype = dir.path().join("wtype");
    std::fs::write(
        &wtype,
        format!("#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n", pid_file.display()),
    )
    .unwrap();
    std::fs::set_permissions(&wtype, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));

    let typing = type_text_with_progress("a long reply", 0, |_, _| {});
    assert!(tokio::time::timeout(Duration::from_secs(1), typing).await.is_err());

    let pid = std::fs::read_to_string(&pid_file).expect("wtype never ran");
    let process = std::path::PathBuf::from("/proc").join(pid.trim());
    for _ in 0..100 {
        if !process.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("wtype is still running after the typing was dropped");
}
