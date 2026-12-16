//! OpenAI-compatible Chat Completions transport.
mod stream;
use crate::{
    PolicyFailure, UpstreamFailure,
    code_mode::remote::{MAX_RATE_LIMIT_RETRIES, MAX_TRANSIENT_RETRIES, backoff, retry_after},
    protocol::*,
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::{collections::HashSet, env, time::Duration};
pub use stream::Preview;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Provider {
    Perplexity,
    #[value(name = "openai")]
    OpenAi,
    #[value(name = "openrouter")]
    OpenRouter,
    Custom,
}
impl Provider {
    fn defaults(self) -> (&'static str, &'static str) {
        match self {
            Self::Perplexity => (
                "https://api.perplexity.ai/orchestrator/v1",
                "PERPLEXITY_API_KEY",
            ),
            Self::OpenAi => ("https://api.openai.com/v1", "OPENAI_API_KEY"),
            Self::OpenRouter => ("https://openrouter.ai/api/v1", "OPENROUTER_API_KEY"),
            Self::Custom => ("", "HYDRA_API_KEY"),
        }
    }
    fn infer(base: &str) -> Self {
        [Self::Perplexity, Self::OpenAi, Self::OpenRouter]
            .into_iter()
            .find(|provider| provider.defaults().0 == base.trim_end_matches('/'))
            .unwrap_or(Self::Custom)
    }
}

pub(crate) fn client() -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15));
    if let Some(socket) = env::var_os("HYDRA_SOCKET") {
        builder = builder
            .no_proxy()
            .unix_socket(std::path::PathBuf::from(socket));
    }
    Ok(builder.build()?)
}

pub(crate) fn validate_base(base: &str) -> Result<()> {
    let url = Url::parse(base).context("invalid API base URL")?;
    ensure!(
        url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected a base URL without credentials, query or fragment"
    );
    ensure!(
        url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
        "use HTTPS for remote endpoints, or HTTP on loopback"
    );
    Ok(())
}

#[derive(Clone)]
pub struct Model {
    http: Client,
    endpoint: String,
    key: Option<String>,
    provider: Provider,
    name: String,
    max_tokens: u32,
    effort: Option<String>,
    legacy_tokens: bool,
}

impl Model {
    pub fn new(
        provider: Option<Provider>,
        base: Option<&str>,
        key_env: Option<&str>,
        name: String,
        max_tokens: u32,
        effort: Option<String>,
        legacy_tokens: bool,
    ) -> Result<Self> {
        ensure!(
            !name.trim().is_empty() && name.trim() == name,
            "invalid model ID"
        );
        ensure!(max_tokens > 0, "max_tokens must be positive");
        let provider =
            provider.unwrap_or_else(|| base.map(Provider::infer).unwrap_or(Provider::Perplexity));
        let (default_url, default_key) = provider.defaults();
        let (endpoint, key) = if env::var_os("HYDRA_SOCKET").is_some() {
            ensure!(
                base.is_none() && key_env.is_none(),
                "configure the inference endpoint and credentials on the host launcher"
            );
            ("http://localhost/v1/chat/completions".to_owned(), None)
        } else {
            let root = base.unwrap_or(default_url).trim_end_matches('/');
            ensure!(!root.is_empty(), "custom inference requires --base-url");
            validate_base(root)?;
            ensure!(
                !root.ends_with("/chat/completions"),
                "supply the API root, not the chat/completions route"
            );
            let custom = root != default_url;
            let key_name = key_env.unwrap_or(if custom { "HYDRA_API_KEY" } else { default_key });
            let key = env::var(key_name).ok().filter(|v| !v.trim().is_empty());
            ensure!(
                key.is_some() || (custom && key_env.is_none()),
                "set {key_name} for inference"
            );
            (format!("{root}/chat/completions"), key)
        };
        Ok(Self {
            http: client()?,
            endpoint,
            key,
            provider,
            name,
            max_tokens,
            effort,
            legacy_tokens,
        })
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn output_tokens(&self) -> u64 {
        self.max_tokens.into()
    }
    pub fn prompt_limit(&self, window: u64) -> Result<u64> {
        window
            .checked_sub(self.output_tokens() + 1024)
            .filter(|v| *v > 0)
            .context("context window must exceed the output cap plus 1024 tokens for framing")
    }
    pub(crate) fn request(
        &self,
        history: &Conversation,
        tools: &[ModelTool],
        text_only: bool,
    ) -> ModelRequest {
        let mut request =
            json!({"model":self.name, "messages":history.chat_messages(), "stream":false});
        let field = if self.legacy_tokens {
            "max_tokens"
        } else {
            "max_completion_tokens"
        };
        request[field] = json!(self.max_tokens);
        if !tools.is_empty() {
            request["tools"] = json!(tools);
            if text_only {
                request["tool_choice"] = json!("none");
            }
        }
        if let Some(effort) = &self.effort {
            if self.provider == Provider::OpenRouter {
                request["reasoning"] = json!({"effort":effort});
            } else {
                request["reasoning_effort"] = json!(effort);
            }
        }
        request
    }

    pub(crate) async fn call(
        &self,
        request: &ModelRequest,
        mut preview: impl FnMut(Preview<'_>),
        mut retry: impl FnMut(u32, Duration, &str) -> Result<()>,
        mut record: impl FnMut(&Usage) -> Result<()>,
    ) -> Result<Completion> {
        let mut attempt = 0;
        loop {
            let mut post = self
                .http
                .post(&self.endpoint)
                .timeout(Duration::from_secs(600))
                .json(request);
            if let Some(key) = &self.key {
                post = post.bearer_auth(key);
            }
            let response = post.send().await;
            let mut response = match response {
                Ok(r) => r,
                Err(e) if e.is_connect() && attempt < MAX_TRANSIENT_RETRIES => {
                    let delay = Duration::from_secs(1 << attempt);
                    attempt += 1;
                    retry(attempt, delay, "could not establish connection")?;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                Err(e) => {
                    return Err(e.without_url())
                        .context(UpstreamFailure("inference request failed"));
                }
            };
            let status = response.status();
            // A rate limit clears by itself, so it gets more retries than an
            // outage.
            let retries = if status.as_u16() == 429 {
                MAX_RATE_LIMIT_RETRIES
            } else {
                MAX_TRANSIENT_RETRIES
            };
            if matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504) && attempt < retries {
                let delay = backoff(attempt, retry_after(response.headers()));
                attempt += 1;
                retry(attempt, delay, status.as_str())?;
                tokio::time::sleep(delay).await;
                continue;
            }
            if !status.is_success() {
                let hint = match status.as_u16() {
                    401 | 403 => "check the provider, API key and model access",
                    402 => "check provider credits and prompt token limits",
                    400 | 422 => "check model ID, supported effort, tool support and token limits",
                    404 => "check the API root and model ID",
                    _ => "request rejected",
                };
                return Err(anyhow::anyhow!("HTTP {status}: {hint}"))
                    .context(UpstreamFailure("inference failed"));
            }
            let streaming = request["stream"] == true
                && response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|mime| {
                        mime.split(';')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .eq_ignore_ascii_case("text/event-stream")
                    });
            let mut stream = stream::Decoder::default();
            let mut bytes = Vec::new();
            let mut total = 0;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(reqwest::Error::without_url)?
            {
                total += chunk.len();
                ensure!(total <= 32 * 1024 * 1024, "completion exceeds 32 MiB");
                if streaming {
                    if stream.push(&chunk, &mut preview)? {
                        break;
                    }
                } else {
                    bytes.extend_from_slice(&chunk);
                }
            }
            let mut raw: Value = if streaming {
                stream.finish()?
            } else {
                serde_json::from_slice(&bytes)
                    .context(UpstreamFailure("invalid completion JSON"))?
            };
            ensure!(
                raw["error"].is_null(),
                UpstreamFailure("inference API returned an error envelope")
            );
            let usage = raw
                .get_mut("usage")
                .and_then(|value| serde_json::from_value(value.take()).ok())
                .unwrap_or_default();
            record(&usage)?;
            return decode(raw, usage);
        }
    }
}

// Validate the complete batch before dispatch: never run the prefix of a
// truncated turn, or a valid write followed by a malformed function call.
fn decode(mut raw: Value, usage: Usage) -> Result<Completion> {
    let choices = raw
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .context(InvalidModelOutput)?;
    ensure!(choices.len() == 1, InvalidModelOutput);
    let choice = &mut choices[0];
    let finish_reason = match choice["finish_reason"].as_str() {
        Some("stop") => FinishReason::Stop,
        Some("tool_calls") => FinishReason::ToolCalls,
        Some("length") => {
            return Ok(Completion {
                finish_reason: FinishReason::Length,
                message: AssistantMessage::default(),
                usage,
            });
        }
        Some("content_filter") => bail!(PolicyFailure("completion stopped by a content filter")),
        Some("error") => bail!(UpstreamFailure("provider failed during inference")),
        _ => bail!(InvalidModelOutput),
    };
    let mut message = choice["message"].take();
    ensure!(message["role"] == "assistant", InvalidModelOutput);
    if message["tool_calls"].is_null() {
        message.as_object_mut().unwrap().remove("tool_calls");
    }
    let message: AssistantMessage =
        serde_json::from_value(message).map_err(|_| InvalidModelOutput)?;
    ensure!(
        (finish_reason == FinishReason::ToolCalls) != message.tool_calls.is_empty(),
        InvalidModelOutput
    );
    let mut ids = HashSet::new();
    for call in &message.tool_calls {
        ensure!(
            call.kind == "function"
                && !call.id.trim().is_empty()
                && ids.insert(&call.id)
                && !call.function.name.trim().is_empty()
                && serde_json::from_str::<Value>(&call.function.arguments)
                    .is_ok_and(|v| v.is_object()),
            InvalidModelOutput
        );
    }
    Ok(Completion {
        message,
        finish_reason,
        usage,
    })
}
