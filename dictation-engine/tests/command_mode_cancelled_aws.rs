#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use dictation_config::LlmCorrectionConfig;
use dictation_engine::command_mode::{rewrite_within, Backend};
use dictation_engine::post_processing::CredentialCache;
use tokio::net::TcpListener;
use tokio::time::timeout;

async fn written_pid(path: &Path) -> libc::pid_t {
    loop {
        let written = std::fs::read_to_string(path).unwrap_or_default();
        if let Ok(pid) = written.trim().parse() {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn until_ended(pid: libc::pid_t) {
    while unsafe { libc::kill(pid, 0) } == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_rewrite_abandoned_while_aws_loads_credentials_sends_no_request() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let release = dir.path().join("release");
    let aws = dir.path().join("aws");
    let script = format!(
        "#!/bin/sh\necho $$ > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n\
         echo '{{\"AccessKeyId\":\"id\",\"SecretAccessKey\":\"test\"}}'\n",
        started.display(),
        release.display()
    );
    std::fs::write(&aws, script).unwrap();
    std::fs::set_permissions(&aws, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));

    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    for name in ["HTTPS_PROXY", "https_proxy"] {
        std::env::set_var(name, &proxy_url);
    }
    for name in ["NO_PROXY", "no_proxy"] {
        std::env::remove_var(name);
    }

    let rewrite = || {
        let backend = Backend::Bedrock(LlmCorrectionConfig {
            model: "test-model".into(),
            region: "invalid-region-0".into(),
            aws_profile: "test-profile".into(),
            timeout_ms: 60_000,
        });
        let credentials = CredentialCache::default();
        rewrite_within(Duration::from_secs(10), backend, credentials, "text".into(), "do".into())
    };

    let aws_pid = tokio::select! {
        _ = rewrite() => panic!("the rewrite ended before the credentials were released"),
        pid = timeout(Duration::from_secs(5), written_pid(&started)) => pid.unwrap(),
    };
    let killed = timeout(Duration::from_secs(5), until_ended(aws_pid)).await;
    assert!(killed.is_ok(), "aws outlived the abandoned rewrite");
    std::fs::write(&release, "").unwrap();
    assert!(
        timeout(Duration::from_secs(1), proxy.accept()).await.is_err(),
        "an abandoned rewrite sent a request"
    );

    tokio::select! {
        _ = rewrite() => panic!("the rewrite ended without a connection to the proxy"),
        reached = timeout(Duration::from_secs(5), proxy.accept()) => {
            reached.expect("a rewrite that is still wanted must send its request").unwrap();
        }
    }
}
