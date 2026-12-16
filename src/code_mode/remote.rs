//! Retrieval is independent of the inference provider. Only the two public
//! retrieval paths are available to Code Mode, never a raw HTTP transport.
mod blocked_hosts;
mod search;

use super::FunctionOutput;
use crate::{UpstreamFailure, model};
use anyhow::{Result, bail, ensure};
pub use blocked_hosts::BlockedHosts;
use hydra_code_mode_daemon::FunctionDefinition;
use reqwest::{Client, header::HeaderMap};
use serde_json::{Value, json};
use std::{
    env,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

#[derive(Clone, Default)]
pub struct Config {
    enabled: bool,
    key: Option<String>,
    blocked_hosts: BlockedHosts,
}
impl Config {
    pub fn load(disable: bool, require: bool) -> Result<Self> {
        let socket = env::var_os("HYDRA_SOCKET").is_some();
        let key = if socket || disable {
            None
        } else {
            env::var("PERPLEXITY_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
        };
        let enabled = !disable && (key.is_some() || (socket && require));
        ensure!(!require || enabled, "set PERPLEXITY_API_KEY for --search");
        Ok(Self {
            enabled,
            key,
            blocked_hosts: BlockedHosts::from_env()?,
        })
    }
}
pub(crate) struct Remote {
    config: Config,
    http: Client,
    base: &'static str,
    definitions: Vec<FunctionDefinition>,
    instructions: String,
    retrieval_calls: search::RetrievalCalls,
    blocked_events: blocked_hosts::BlockedEvents,
    failure: watch::Sender<Option<&'static str>>,
}
impl Remote {
    pub fn connect(config: Config) -> Result<Self> {
        let mut instructions = String::new();
        let mut definitions = vec![];
        if config.enabled {
            instructions.push_str("\n\n");
            instructions.push_str(include_str!("../prompts/search.md").trim_end());
            definitions = search::definitions();
        }
        if let Some(policy) = config.blocked_hosts.instructions() {
            instructions.push_str("\n\n");
            instructions.push_str(&policy);
        }
        let base = if env::var_os("HYDRA_SOCKET").is_some() {
            "http://localhost"
        } else {
            "https://api.perplexity.ai"
        };
        Ok(Self {
            http: model::client()?,
            base,
            config,
            definitions,
            instructions,
            retrieval_calls: Default::default(),
            blocked_events: Default::default(),
            failure: watch::channel(None).0,
        })
    }
    pub async fn retrieval_failed(&self) -> anyhow::Error {
        let mut rx = self.failure.subscribe();
        let error = rx
            .wait_for(Option::is_some)
            .await
            .expect("sender held by self")
            .unwrap();
        UpstreamFailure(error).into()
    }
    pub fn definitions(&self) -> &[FunctionDefinition] {
        &self.definitions
    }
    pub fn instructions(&self) -> &str {
        &self.instructions
    }
    pub fn accepts(&self, name: &str) -> bool {
        self.config.enabled && search::accepts(name)
    }
    pub async fn call(&self, name: &str, input: Value) -> Result<FunctionOutput> {
        ensure!(self.accepts(name), "retrieval disabled or unknown function");
        Ok(FunctionOutput {
            value: self.search_call(name, input).await?,
            image: None,
        })
    }
    pub fn tool_usage(&self) -> Value {
        let mut calls = json!(self.retrieval_calls);
        if !self.config.blocked_hosts.is_empty() {
            calls["filtered"] = json!(self.blocked_events);
        }
        calls
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let mut attempt = 0;
        let throttled = loop {
            let mut request = self
                .http
                .post(format!("{}{path}", self.base))
                .timeout(Duration::from_secs(120))
                .json(&body);
            if let Some(key) = &self.config.key {
                request = request.bearer_auth(key);
            }
            let (throttled, wait) = match request.send().await {
                Ok(mut response) if response.status().is_success() => {
                    let mut buf = Vec::new();
                    while let Some(chunk) = response
                        .chunk()
                        .await
                        .map_err(|_| anyhow::anyhow!("incomplete retrieval response"))?
                    {
                        ensure!(
                            buf.len() + chunk.len() <= 32 * 1024 * 1024,
                            "retrieval response exceeds 32 MiB"
                        );
                        buf.extend_from_slice(&chunk);
                    }
                    return serde_json::from_slice(&buf)
                        .map_err(|_| anyhow::anyhow!("invalid retrieval response"));
                }
                Ok(r) if matches!(r.status().as_u16(), 401..=403) => {
                    let msg = "retrieval authorization failed; check account access and quota";
                    self.failure.send_replace(Some(msg));
                    bail!(UpstreamFailure(msg));
                }
                Ok(r) if !matches!(r.status().as_u16(), 408 | 429 | 500 | 502 | 503 | 504) => {
                    bail!("retrieval request rejected: HTTP {}", r.status());
                }
                Ok(r) => (r.status().as_u16() == 429, retry_after(r.headers())),
                Err(_) => (false, None),
            };
            // A rate limit clears by itself, so it gets more retries than an
            // outage.
            let retries = if throttled {
                MAX_RATE_LIMIT_RETRIES
            } else {
                MAX_TRANSIENT_RETRIES
            };
            if attempt >= retries {
                break throttled;
            }
            tokio::time::sleep(backoff(attempt, wait)).await;
            attempt += 1;
        };
        let msg = if throttled {
            "retrieval rate limit exceeded"
        } else {
            "retrieval unavailable after 4 attempts"
        };
        self.failure.send_replace(Some(msg));
        bail!(UpstreamFailure(msg))
    }
}

pub(crate) const MAX_RATE_LIMIT_RETRIES: u32 = 6;
pub(crate) const MAX_TRANSIENT_RETRIES: u32 = 3;
const MAX_BASE_DELAY: Duration = Duration::from_secs(120);

/// Add jitter after capping the wait so long retry hints don't synchronize peers.
pub(crate) fn backoff(attempt: u32, wait: Option<Duration>) -> Duration {
    let base = 1_000 << attempt.min(5);
    wait.unwrap_or_default()
        .max(Duration::from_millis(base))
        .min(MAX_BASE_DELAY)
        + Duration::from_millis(fastrand::u64(0..base))
}

pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let now = SystemTime::now();
    if let Some(value) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(seconds) = value.parse::<u64>() {
            return Some(Duration::from_secs(seconds));
        }
        if let Ok(at) = httpdate::parse_http_date(value) {
            return Some(at.duration_since(now).unwrap_or_default());
        }
    }
    let reset = headers
        .get("x-ratelimit-reset")?
        .to_str()
        .ok()?
        .parse::<u64>()
        .ok()?;
    Some(
        Duration::from_secs(reset)
            .saturating_sub(now.duration_since(UNIX_EPOCH).unwrap_or_default()),
    )
}
