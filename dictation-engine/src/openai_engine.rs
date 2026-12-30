use std::io::Cursor;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use dictation_config::{OpenAiConfig, DEFAULT_OPENAI_DELAY, DEFAULT_REALTIME_URL};
use tokio::sync::mpsc;
use tracing::{debug, error};

use crate::context::ContextBias;
use crate::post_processing::Stage;
use crate::stream_engine::{EngineError, EventStream, StreamingEngine, TranscriptEvent};

const TRANSCRIPTIONS_URL: &str = "https://api.openai.com/v1/audio/transcriptions";

const MAX_KEYWORDS: usize = 100;

#[derive(Debug, Clone, Default)]
pub struct OpenAiOptions {
    pub prompt: Option<String>,
    pub keywords: Vec<String>,
    pub languages: Vec<String>,
    pub delay: String,
    pub realtime_url: String,
    pub transcriptions_url: Option<String>,
    pub context: Option<ContextBias>,
}

impl OpenAiOptions {
    pub fn request_keywords(&self) -> Vec<String> {
        let mut keywords = self.keywords.clone();
        if let Some(context) = &self.context {
            for word in context.words().shareable_glossary() {
                push_keyword(&mut keywords, &word);
            }
        }
        keywords
    }
}

fn push_keyword(keywords: &mut Vec<String>, word: &str) {
    let word = word.trim();
    let valid = word.chars().count() >= 3
        && !word.contains(['<', '>', '\r', '\n'])
        && !keywords.iter().any(|k| k.eq_ignore_ascii_case(word));
    if valid && keywords.len() < MAX_KEYWORDS {
        keywords.push(word.to_string());
    }
}

pub fn options(
    config: &OpenAiConfig,
    dictionary_words: &[String],
    context: &ContextBias,
) -> OpenAiOptions {
    let mut keywords: Vec<String> = Vec::new();
    for w in config.extra_keywords.split(',') {
        push_keyword(&mut keywords, w);
    }
    if config.keywords_from_dictionary {
        for w in dictionary_words {
            push_keyword(&mut keywords, w);
        }
    }
    let languages = config
        .languages
        .split(',')
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    let delay = match config.delay.trim() {
        d @ ("minimal" | "low" | "medium" | "high" | "xhigh") => d.to_string(),
        _ => DEFAULT_OPENAI_DELAY.to_string(),
    };
    let prompt = Some(config.prompt.trim().to_string()).filter(|p| !p.is_empty());
    let realtime_url = Some(config.realtime_url.trim().to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| DEFAULT_REALTIME_URL.to_string());
    let context = config.keywords_from_context.then(|| context.clone());
    OpenAiOptions {
        prompt,
        keywords,
        languages,
        delay,
        realtime_url,
        transcriptions_url: None,
        context,
    }
}

pub fn supports_context_lists(model: &str) -> bool {
    model.starts_with("gpt-transcribe") || model.starts_with("gpt-live-transcribe")
}

pub fn supports_prompt(model: &str) -> bool {
    !model.contains("diarize")
}

pub struct OpenAiEngine {
    api_key: String,
    model: String,
    sample_rate: u32,
    options: OpenAiOptions,
    buffer: Arc<Mutex<Vec<i16>>>,
    event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<TranscriptEvent>>>>,
    client: reqwest::Client,
}

impl OpenAiEngine {
    pub fn new(model: String, sample_rate: u32, options: OpenAiOptions) -> Result<Self> {
        let api_key = api_key_from_env()?;

        Ok(Self {
            api_key,
            model,
            sample_rate,
            options,
            buffer: Arc::new(Mutex::new(Vec::new())),
            event_tx: Arc::new(Mutex::new(None)),
            client: reqwest::Client::new(),
        })
    }
}

impl StreamingEngine for OpenAiEngine {
    fn process_audio(&self, samples: &[i16]) -> Result<()> {
        self.buffer
            .lock()
            .map_err(|e| anyhow::anyhow!("audio buffer lock poisoned: {e}"))?
            .extend_from_slice(samples);
        Ok(())
    }

    fn subscribe(&self) -> EventStream {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Ok(mut slot) = self.event_tx.lock() {
            *slot = Some(tx);
        }
        rx
    }

    fn finish(&self) {
        let audio = self.buffer.lock().map(|b| b.clone()).unwrap_or_default();
        debug!("openai finish: {} samples @ {} Hz", audio.len(), self.sample_rate);
        let sample_rate = self.sample_rate;
        let model = self.model.clone();
        let api_key = self.api_key.clone();
        let client = self.client.clone();
        let listener = self.event_tx.lock().ok().and_then(|slot| slot.clone());
        let options = self.options.clone();

        tokio::spawn(async move {
            let event =
                match transcribe(&client, &api_key, &model, &audio, sample_rate, &options).await {
                    Ok(text) => {
                        debug!("OpenAI transcription: {} chars", text.chars().count());
                        TranscriptEvent::Final(text)
                    }
                    Err(e) => {
                        error!("OpenAI transcription failed: {}", e);
                        TranscriptEvent::Error(EngineError::Backend(e.to_string()))
                    }
                };
            if let Some(listener) = listener {
                let _ = listener.send(event);
            }
        });
    }

    fn reset(&self) {
        if let Ok(mut buf) = self.buffer.lock() {
            buf.clear();
        }
        if let Ok(mut slot) = self.event_tx.lock() {
            *slot = None;
        }
    }

    fn get_audio_buffer(&self) -> Vec<i16> {
        self.buffer.lock().map(|b| b.clone()).unwrap_or_default()
    }

    fn default_stages(&self) -> Vec<Stage> {
        Vec::new()
    }
}

pub(crate) fn api_key_from_env() -> Result<String> {
    std::env::var("OPENAI_API_KEY").ok().filter(|k| !k.is_empty()).ok_or_else(|| {
        anyhow::anyhow!("OPENAI_API_KEY is not set; the openai engine cannot be used")
    })
}

pub(crate) async fn transcribe(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
    samples: &[i16],
    sample_rate: u32,
    options: &OpenAiOptions,
) -> Result<String> {
    let wav = encode_wav(samples, sample_rate)?;
    debug!(
        "openai upload: {} wav bytes ({} samples @ {} Hz)",
        wav.len(),
        samples.len(),
        sample_rate
    );

    let part = reqwest::multipart::Part::bytes(wav).file_name("audio.wav").mime_str("audio/wav")?;
    let mut form =
        reqwest::multipart::Form::new().text("model", model.to_string()).part("file", part);
    if supports_prompt(model) {
        if let Some(prompt) = &options.prompt {
            form = form.text("prompt", prompt.clone());
        }
    }
    if supports_context_lists(model) {
        for k in options.request_keywords() {
            form = form.text("keywords[]", k);
        }
        for l in &options.languages {
            form = form.text("languages[]", l.clone());
        }
    }

    let resp = client
        .post(options.transcriptions_url.as_deref().unwrap_or(TRANSCRIPTIONS_URL))
        .bearer_auth(api_key)
        .multipart(form)
        .send()
        .await?;

    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("{}", refusal(status, &body));
    }

    let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
        anyhow::anyhow!("invalid transcription response of {} bytes: {e}", body.len())
    })?;
    let text = parsed.get("text").and_then(|t| t.as_str()).unwrap_or_default();
    Ok(text.to_string())
}

fn refusal(status: reqwest::StatusCode, body: &str) -> String {
    let code = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|answer| answer["error"]["code"].as_str().map(str::to_string))
        .filter(|code| {
            !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        });
    match code {
        Some(code) => format!("HTTP {status} ({code})"),
        None => format!("HTTP {status}"),
    }
}

fn encode_wav(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::<u8>::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)?;
        for &s in samples {
            writer.write_sample(s)?;
        }
        writer.finalize()?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_merge_and_filter_keywords() {
        let cfg = OpenAiConfig {
            extra_keywords: "WorkOS, JWKS ,ok".into(),
            languages: "EN, fr".into(),
            delay: "bogus".into(),
            ..OpenAiConfig::default()
        };
        let dict = vec![
            "workos".to_string(),
            "ad".to_string(),
            "bad<word".to_string(),
            "lifemd".to_string(),
        ];
        let o = options(&cfg, &dict, &ContextBias::default());
        assert_eq!(o.keywords, vec!["WorkOS", "JWKS", "lifemd"]);
        assert_eq!(o.languages, vec!["en", "fr"]);
        assert_eq!(o.delay, "low");
        assert!(o.prompt.is_none());
        assert_eq!(o.realtime_url, DEFAULT_REALTIME_URL);
    }

    #[test]
    fn dictionary_keywords_can_be_disabled() {
        let cfg = OpenAiConfig { keywords_from_dictionary: false, ..OpenAiConfig::default() };
        assert!(options(&cfg, &["lifemd".to_string()], &ContextBias::default())
            .keywords
            .is_empty());
    }

    fn bias_with(words: &[&str]) -> ContextBias {
        let bias = ContextBias::default();
        let pairs: Vec<(&str, &str)> = words.iter().map(|w| (*w, *w)).collect();
        assert!(bias.begin_session().publish(crate::context::ContextWords::spelled(&pairs)));
        bias
    }

    #[test]
    fn context_words_are_not_sent_unless_enabled() {
        let bias = bias_with(&["hyprctl"]);
        let off = options(&OpenAiConfig::default(), &[], &bias);
        assert!(off.context.is_none());
        assert!(off.request_keywords().is_empty());

        let cfg = OpenAiConfig { keywords_from_context: true, ..OpenAiConfig::default() };
        let on = options(&cfg, &[], &bias);
        assert_eq!(on.request_keywords(), vec!["hyprctl"]);
        assert!(on.keywords.is_empty());
    }

    #[test]
    fn token_shaped_context_words_are_never_sent() {
        let cfg = OpenAiConfig { keywords_from_context: true, ..OpenAiConfig::default() };
        let bias = bias_with(&[
            "ghp_FAKEaB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0",
            "sk_live_FAKE4aB7cD0eF3gH6iJ9",
            "AKIAIOSFODNN7EXAMPLE",
            "glpat-FAKEnotAtoken",
            "Tr0ub4dor3x",
            "hunter2Secret",
            "xkcd-plmq-7trw-zzvb",
            "wJalrXUtnFEMI",
            "K7MDENG",
            "get_user_id",
            "hyprctl",
            "fetch_user_data",
        ]);
        let sent = options(&cfg, &[], &bias).request_keywords();
        assert_eq!(sent, vec!["hyprctl", "fetch_user_data"]);
    }

    #[test]
    fn context_keywords_follow_the_session_and_respect_the_cap() {
        let cfg = OpenAiConfig {
            keywords_from_context: true,
            extra_keywords: "WorkOS".into(),
            ..OpenAiConfig::default()
        };
        let bias = bias_with(&["workos", "hyprctl"]);
        let o = options(&cfg, &[], &bias);
        assert_eq!(o.request_keywords(), vec!["WorkOS", "hyprctl"]);
        bias.clear();
        assert_eq!(o.request_keywords(), vec!["WorkOS"]);

        let many: Vec<String> = (0..MAX_KEYWORDS)
            .map(|i| {
                let letter = |n: usize| char::from(b'a' + (n % 26) as u8);
                format!("word{}{}", letter(i / 26), letter(i))
            })
            .collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let o = options(&cfg, &[], &bias_with(&refs));
        let sent = o.request_keywords();
        assert_eq!(sent.len(), MAX_KEYWORDS);
        assert_eq!(sent[0], "WorkOS");
    }

    #[test]
    fn context_support_by_model() {
        assert!(supports_context_lists("gpt-transcribe"));
        assert!(supports_context_lists("gpt-live-transcribe"));
        assert!(!supports_context_lists("whisper-1"));
        assert!(supports_prompt("whisper-1"));
        assert!(!supports_prompt("gpt-4o-transcribe-diarize"));
    }

    async fn transcription_error(status: &str, body: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let options = OpenAiOptions {
            transcriptions_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..OpenAiOptions::default()
        };
        let answer = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"--\r\n") {
                assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
            }
            stream.write_all(answer.as_bytes()).await.unwrap();
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = transcribe(&client, "test", "whisper-1", &[0; 160], 16000, &options);
        let exchange = async { tokio::join!(request, server) };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), exchange)
            .await
            .expect("the request did not end");
        result.unwrap_err().to_string()
    }

    #[tokio::test]
    async fn a_failed_transcription_names_the_error_code_but_not_the_response_body() {
        let refused = r#"{"error": {"code": "invalid_api_key", "message": "private text"}}"#;
        let error = transcription_error("401 Unauthorized", refused).await;
        assert_eq!(error, "HTTP 401 Unauthorized (invalid_api_key)");

        let prose = r#"{"error": {"code": "private text"}}"#;
        for body in [prose, r#"{"error": {"code": ""}}"#] {
            let error = transcription_error("400 Bad Request", body).await;
            assert_eq!(error, "HTTP 400 Bad Request");
        }

        let error = transcription_error("502 Bad Gateway", "private text").await;
        assert_eq!(error, "HTTP 502 Bad Gateway");

        let error = transcription_error("200 OK", "private text").await;
        assert!(error.contains("invalid transcription response"), "{error}");
        assert!(!error.contains("private"), "{error}");
    }

    #[tokio::test]
    async fn an_abandoned_transcript_does_not_reach_the_next_session() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine = OpenAiEngine {
            api_key: "test".into(),
            model: "whisper-1".into(),
            sample_rate: 16000,
            options: OpenAiOptions {
                transcriptions_url: Some(format!("http://{}", listener.local_addr().unwrap())),
                ..OpenAiOptions::default()
            },
            buffer: Arc::default(),
            event_tx: Arc::default(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        let mut abandoned = engine.subscribe();
        engine.process_audio(&[0; 160]).unwrap();
        engine.finish();
        let (mut request, _) =
            tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();

        engine.reset();
        let mut next = engine.subscribe();
        let answer = "HTTP/1.1 200 OK\r\ncontent-length: 15\r\nconnection: close\r\n\r\n\
                      {\"text\": \"old\"}";
        let mut received = Vec::new();
        while !received.ends_with(b"--\r\n") {
            let read = request.read_buf(&mut received);
            let bytes = tokio::time::timeout(Duration::from_secs(5), read).await.unwrap().unwrap();
            assert_ne!(bytes, 0);
        }
        request.write_all(answer.as_bytes()).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(5), abandoned.recv()).await;
        assert!(matches!(event, Ok(Some(TranscriptEvent::Final(ref text))) if text == "old"));
        assert!(next.try_recv().is_err());
    }

    #[test]
    fn encode_wav_has_riff_header_and_data() {
        let wav = encode_wav(&[0, 1, -1, 100, -100], 16000).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 5 * 2);
    }

    #[test]
    fn new_fails_without_key() {
        if std::env::var("OPENAI_API_KEY").map(|k| k.is_empty()).unwrap_or(true) {
            assert!(OpenAiEngine::new("gpt-transcribe".into(), 16000, OpenAiOptions::default())
                .is_err());
        }
    }
}
