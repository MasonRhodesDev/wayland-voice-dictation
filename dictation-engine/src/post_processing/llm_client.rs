use std::sync::mpsc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use dictation_config::LlmBackendConfig;

pub(crate) fn with_deadline<T, F>(thread_name: &str, timeout: Duration, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .with_context(|| format!("spawning {thread_name} thread"))?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(_) => Err(anyhow!("timed out after {} ms", timeout.as_millis())),
    }
}

pub(crate) fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub(crate) fn chat_endpoint(backend: &LlmBackendConfig) -> String {
    let base = backend.url.trim().trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ChatRequest {
    pub system: String,
    pub user: String,
    pub max_tokens: usize,
}

pub(crate) fn chat_completion(
    backend: &LlmBackendConfig,
    req: &ChatRequest,
    timeout: Duration,
) -> Result<String> {
    if !backend.is_configured() {
        bail!("[llm_backend] url is not set");
    }
    let body = serde_json::json!({
        "model": backend.model.trim(),
        "messages": [
            { "role": "system", "content": req.system },
            { "role": "user", "content": req.user },
        ],
        "temperature": 0,
        "max_tokens": req.max_tokens,
        "stream": false,
    });
    let client = reqwest::blocking::Client::builder().timeout(timeout).build()?;
    let mut http = client
        .post(chat_endpoint(backend))
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(token) = api_key(backend)? {
        http = http.bearer_auth(token);
    }
    let resp = http.send()?;
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        bail!("HTTP {status}: {}", truncate(&text, 300));
    }
    let parsed: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid chat response: {}", truncate(&text, 300)))?;
    let content = parsed["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| anyhow!("chat response has no message content: {}", truncate(&text, 300)))?;
    Ok(strip_reasoning(content).to_string())
}

fn api_key(backend: &LlmBackendConfig) -> Result<Option<String>> {
    let var = backend.api_key_env.trim();
    if var.is_empty() {
        return Ok(None);
    }
    match std::env::var(var) {
        Ok(token) if !token.trim().is_empty() => Ok(Some(token.trim().to_string())),
        _ => bail!("[llm_backend] api_key_env names {var}, which is not set"),
    }
}

fn strip_reasoning(s: &str) -> &str {
    let t = s.trim_start();
    match t.strip_prefix("<think>").and_then(|rest| rest.split_once("</think>")) {
        Some((_, after)) => after,
        None => s,
    }
}

#[cfg(test)]
pub(crate) mod mock {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    pub struct MockServer {
        pub url: String,
        pub requests: Arc<Mutex<Vec<String>>>,
    }

    impl MockServer {
        pub fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        pub fn request_json(&self, index: usize) -> serde_json::Value {
            serde_json::from_str(&self.requests.lock().unwrap()[index]).unwrap()
        }
    }

    pub fn serve(status: u16, body: String, delay: Duration) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let req = read_body(&mut stream);
                seen.lock().unwrap().push(req);
                std::thread::sleep(delay);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        MockServer { url, requests }
    }

    pub fn serve_reply(content: &str) -> MockServer {
        let body = serde_json::json!({
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": content } }]
        })
        .to_string();
        serve(200, body, Duration::ZERO)
    }

    fn read_body(stream: &mut std::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text[..end]
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0usize);
                if buf.len() >= end + 4 + len {
                    return String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
                }
            }
        }
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::mock::*;
    use super::*;
    use std::time::Instant;

    fn backend(url: &str) -> LlmBackendConfig {
        LlmBackendConfig { url: url.into(), model: "test-model".into(), api_key_env: String::new() }
    }

    fn request() -> ChatRequest {
        ChatRequest { system: "sys".into(), user: "hello".into(), max_tokens: 64 }
    }

    fn call(backend: LlmBackendConfig, timeout_ms: u64) -> Result<String> {
        let timeout = Duration::from_millis(timeout_ms);
        with_deadline("llm-test", timeout, move || chat_completion(&backend, &request(), timeout))
    }

    #[test]
    fn endpoint_accepts_base_v1_or_full_urls() {
        let mut c = backend("http://h:8080");
        assert_eq!(chat_endpoint(&c), "http://h:8080/v1/chat/completions");
        c.url = "http://h:11434/v1/".into();
        assert_eq!(chat_endpoint(&c), "http://h:11434/v1/chat/completions");
        c.url = "http://h/custom/chat/completions".into();
        assert_eq!(chat_endpoint(&c), "http://h/custom/chat/completions");
    }

    #[test]
    fn empty_url_is_an_error_without_a_request() {
        assert!(call(backend(""), 500).is_err());
    }

    #[test]
    fn returns_content_and_sends_model_and_messages() {
        let server = serve_reply("Hello.");
        assert_eq!(call(backend(&server.url), 2000).unwrap(), "Hello.");
        let body = server.request_json(0);
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "hello");
        assert_eq!(body["temperature"], 0);
        assert_eq!(body["stream"], false);
    }

    #[test]
    fn strips_a_leading_think_block() {
        let server = serve_reply("<think>\nhmm\n</think>\nHello.");
        assert_eq!(call(backend(&server.url), 2000).unwrap().trim(), "Hello.");
    }

    #[test]
    fn http_error_is_an_error() {
        let server = serve(500, "{\"error\":\"boom\"}".into(), Duration::ZERO);
        let err = call(backend(&server.url), 2000).unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
    }

    #[test]
    fn malformed_body_is_an_error() {
        let server = serve(200, "{\"choices\":[]}".into(), Duration::ZERO);
        assert!(call(backend(&server.url), 2000).is_err());
        let server = serve(200, "not json".into(), Duration::ZERO);
        assert!(call(backend(&server.url), 2000).is_err());
    }

    #[test]
    fn slow_server_times_out_at_the_deadline() {
        let server = serve(200, "{}".into(), Duration::from_millis(1500));
        let started = Instant::now();
        let err = call(backend(&server.url), 200).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_millis(1000));
    }

    #[test]
    fn unset_api_key_variable_is_an_error_without_a_request() {
        let server = serve_reply("Hello.");
        let mut b = backend(&server.url);
        b.api_key_env = "VOICE_DICTATION_TEST_UNSET_LLM_KEY".into();
        assert!(call(b, 2000).is_err());
        assert_eq!(server.request_count(), 0);
    }
}
