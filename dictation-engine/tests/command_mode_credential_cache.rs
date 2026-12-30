#![cfg(unix)]

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use dictation_config::LlmCorrectionConfig;
use dictation_engine::command_mode::{rewrite_within, Backend};
use dictation_engine::post_processing::{
    CredentialCache, Pipeline, PipelinePass, Stage, StageContext,
};

#[tokio::test]
async fn rewrites_that_share_a_cache_run_the_aws_cli_once() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let aws = dir.path().join("aws");
    let script = format!(
        "#!/bin/sh\necho run >> '{}'\necho '{{\"AccessKeyId\":\"id\",\"SecretAccessKey\":\"test\"}}'\n",
        runs.display()
    );
    std::fs::write(&aws, script).unwrap();
    std::fs::set_permissions(&aws, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));

    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_proxy = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    for name in ["HTTPS_PROXY", "https_proxy"] {
        std::env::set_var(name, &closed_proxy);
    }
    for name in ["NO_PROXY", "no_proxy"] {
        std::env::remove_var(name);
    }

    let rewrite = |credentials: CredentialCache| {
        let backend = Backend::Bedrock(LlmCorrectionConfig {
            model: "test-model".into(),
            region: "invalid-region-0".into(),
            aws_profile: "test-profile".into(),
            timeout_ms: 60_000,
        });
        rewrite_within(Duration::from_secs(10), backend, credentials, "text".into(), "do".into())
    };
    let run_count = || std::fs::read_to_string(&runs).unwrap().lines().count();

    let shared = CredentialCache::default();
    for _ in 0..2 {
        let error = rewrite(shared.clone()).await.unwrap_err().to_string();
        assert!(error.contains("could not be reached"), "{error}");
    }
    assert_eq!(run_count(), 1);

    let stage_context = StageContext {
        llm: Some(LlmCorrectionConfig {
            model: "test-model".into(),
            region: "invalid-region-0".into(),
            aws_profile: "test-profile".into(),
            timeout_ms: 10_000,
        }),
        llm_credentials: shared.clone(),
        ..StageContext::default()
    };
    tokio::task::spawn_blocking(move || {
        for _ in 0..2 {
            let dictation =
                Pipeline::from_stages(&[Stage::LlmCorrection], &stage_context, PipelinePass::Final);
            assert_eq!(dictation.process("hello").unwrap(), "hello");
        }
    })
    .await
    .unwrap();
    assert_eq!(run_count(), 1, "each dictation must reuse the credentials");

    rewrite(CredentialCache::default()).await.unwrap_err();
    assert_eq!(run_count(), 2);
}
