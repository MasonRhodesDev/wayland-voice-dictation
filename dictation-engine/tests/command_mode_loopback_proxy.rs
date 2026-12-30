use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

use dictation_config::{CommandModeConfig, LlmFormatConfig};
use dictation_engine::chat_server::ChatServer;
use dictation_engine::command_mode::{rewrite_within, Backend};
use dictation_engine::post_processing::{
    CredentialCache, LlmFormatContext, Pipeline, PipelinePass, Stage, StageContext,
};

fn serve(content: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let body = serde_json::json!({ "choices": [{ "message": { "content": content } }] })
                .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    address
}

#[tokio::test]
async fn only_loopback_endpoints_bypass_the_proxy() {
    let proxy = serve("through the proxy");
    let endpoint = serve("direct");
    for name in ["HTTP_PROXY", "http_proxy"] {
        std::env::set_var(name, format!("http://{proxy}"));
    }
    for name in ["NO_PROXY", "no_proxy"] {
        std::env::remove_var(name);
    }

    let port = endpoint.port();
    for (url, reply) in [
        (format!("http://127.0.0.1:{port}/v1"), "direct"),
        (format!("http://localhost:{port}/v1"), "direct"),
        ("http://llm.invalid/v1".to_string(), "through the proxy"),
    ] {
        let backend = Backend::OpenAiCompatible(ChatServer {
            endpoint: url.clone(),
            model: "m".into(),
            api_key: Some("test-key".to_string().into()),
        });
        let rewritten = rewrite_within(
            Duration::from_secs(5),
            backend,
            CredentialCache::default(),
            "text".into(),
            "instruction".into(),
        )
        .await;
        assert_eq!(rewritten.unwrap(), reply, "{url}");

        let context = StageContext {
            llm_format: Some(LlmFormatContext {
                config: LlmFormatConfig {
                    enabled: true,
                    timeout_ms: 5000,
                    ..LlmFormatConfig::default()
                },
                server: CommandModeConfig {
                    endpoint: url.clone(),
                    model: "m".into(),
                    ..CommandModeConfig::default()
                },
                category: Default::default(),
                overlay: None,
            }),
            ..StageContext::default()
        };
        let formatted = tokio::task::spawn_blocking(move || {
            Pipeline::from_stages(&[Stage::LlmFormat], &context, PipelinePass::Final)
                .process(&format!("um {reply}"))
        })
        .await
        .unwrap();
        assert_eq!(formatted.unwrap(), reply, "{url}");
    }
}
