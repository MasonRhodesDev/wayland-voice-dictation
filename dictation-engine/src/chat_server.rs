use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use dictation_config::CommandModeConfig;

#[derive(Clone, PartialEq)]
pub struct ApiKey(String);

impl From<String> for ApiKey {
    fn from(key: String) -> Self {
        Self(key)
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Clone, PartialEq)]
pub struct ChatServer {
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<ApiKey>,
}

impl ChatServer {
    pub fn resolve(config: &CommandModeConfig) -> Result<Self, String> {
        Self::resolve_with(config, |name| std::env::var(name).ok())
    }

    pub(crate) fn resolve_with(
        config: &CommandModeConfig,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let endpoint = config.endpoint.trim();
        if endpoint.is_empty() {
            return Err(
                "[command_mode] endpoint, the chat completions URL of the LLM server".into()
            );
        }
        let model = config.model.trim();
        if model.is_empty() {
            return Err("[command_mode] model".into());
        }
        let key_var = config.api_key_env.trim();
        let api_key = if key_var.is_empty() {
            None
        } else {
            let key = env(key_var).filter(|key| !key.is_empty()).ok_or_else(|| {
                format!("the API key in {key_var}, which is not set for the daemon")
            })?;
            Some(ApiKey(key))
        };
        Ok(Self { endpoint: endpoint.to_string(), model: model.to_string(), api_key })
    }

    pub(crate) fn complete(&self, system: &str, user: &str, timeout: Duration) -> Result<String> {
        let body = serde_json::json!({
            "model": self.model,
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": user },
            ],
            "temperature": 0,
            "stream": false,
        });
        let transport = |error: reqwest::Error| anyhow!(transport_reason(&error));
        let mut client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if is_loopback(&self.endpoint) {
            client = client.no_proxy();
        }
        let client = client.build().map_err(transport)?;
        let mut request = client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(ApiKey(key)) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().map_err(transport)?;
        let status = response.status();
        if !status.is_success() {
            bail!("the LLM answered HTTP {}", status.as_u16());
        }
        let text = response.text().map_err(transport)?;
        let parsed: serde_json::Value =
            serde_json::from_str(&text).map_err(|_| anyhow!("the LLM reply is not JSON"))?;
        let choice = &parsed["choices"][0];
        check_finished(choice["finish_reason"].as_str())?;
        choice["message"]["content"]
            .as_str()
            .map(str::to_string)
            .context("the chat completions reply has no choices[0].message.content")
    }
}

pub(crate) fn without_reasoning(reply: &str) -> &str {
    let reply = reply.trim();
    match reply.strip_prefix("<think>") {
        Some(rest) => rest.split_once("</think>").map_or("", |(_, answer)| answer.trim()),
        None => reply,
    }
}

pub(crate) fn transport_reason(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "the LLM request timed out"
    } else if error.is_builder() {
        "the LLM request could not be built. Check the endpoint URL and the API key"
    } else if error.is_connect() {
        "the LLM endpoint could not be reached"
    } else {
        "the LLM request failed"
    }
}

pub(crate) fn check_finished(reason: Option<&str>) -> Result<()> {
    match reason {
        Some("length" | "max_tokens" | "model_context_window_exceeded") => {
            bail!("the LLM reply was cut off at the token limit")
        }
        Some("content_filter" | "content_filtered" | "guardrail_intervened") => {
            bail!("the LLM reply was cut off by a content filter")
        }
        _ => Ok(()),
    }
}

fn is_loopback(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else { return false };
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_matches(['[', ']']).trim_end_matches('.');
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dictation_config::Config;

    fn resolve(text: &str) -> Result<ChatServer, String> {
        let config = Config::parse(&format!("[command_mode]\n{text}")).unwrap().command_mode;
        ChatServer::resolve_with(&config, |name| (name == "SET_KEY").then(|| "k".to_string()))
    }

    #[test]
    fn a_server_needs_an_endpoint_a_model_and_any_named_key_but_no_backend() {
        let missing = |text: &str| resolve(text).err().unwrap();
        assert!(missing("model = \"m\"").contains("endpoint"));
        assert!(missing("endpoint = \"http://localhost:1/v1\"").contains("model"));
        let server = "endpoint = \"http://localhost:1/v1\"\nmodel = \"m\"\n";
        assert!(missing(&format!("{server}api_key_env = \"UNSET_KEY\"")).contains("UNSET_KEY"));
        for backend in ["off", "bedrock", "openai_compatible"] {
            let text = format!("backend = \"{backend}\"\n{server}api_key_env = \"SET_KEY\"");
            let resolved = resolve(&text).ok().unwrap();
            assert_eq!(resolved.endpoint, "http://localhost:1/v1");
            assert!(resolved.api_key == Some("k".to_string().into()));
        }
    }

    #[test]
    fn only_loopback_endpoints_count_as_loopback() {
        for endpoint in [
            "http://localhost:11434/v1",
            "http://LOCALHOST./v1",
            "http://llm.localhost/v1",
            "http://127.0.0.1:8080/v1",
            "http://127.8.8.8/v1",
            "https://[::1]:8080/v1",
            "http://[::ffff:127.0.0.1]/v1",
        ] {
            assert!(is_loopback(endpoint), "{endpoint}");
        }
        for endpoint in [
            "http://192.0.2.1/v1",
            "http://[2001:db8::1]/v1",
            "https://example.com/localhost",
            "http://localhost.example.com/v1",
            "http://127.0.0.1.example.com/v1",
            "http://localhost@example.com/v1",
            "not a url",
        ] {
            assert!(!is_loopback(endpoint), "{endpoint}");
        }
    }
}
