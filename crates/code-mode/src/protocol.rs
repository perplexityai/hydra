//! Versioned, length-prefixed JSON over inherited pipes. Never exposed to JavaScript.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u32 = 1;
pub const MAX_FRAME: usize = 24 * 1024 * 1024;
pub const MAX_SOURCE: usize = 1024 * 1024;
/// Function arguments, like `write` content, up to read's 20 MiB file limit.
pub const MAX_ARGUMENTS: usize = 20 * 1024 * 1024;
pub const MAX_CELLS: usize = 128;
pub const MAX_OUTPUT: usize = 16 * 1024 * 1024;

/// Describes a function exposed inside JavaScript, not a model-facing tool.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Renders the declaration's return type; null renders `unknown`.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub output_schema: Value,
    /// Listed only in `ALL_TOOLS`, not declared in exec's description.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FunctionCall {
    pub execution_id: String,
    pub cell_id: String,
    pub invocation_id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Content {
    Text { text: String },
    Image { image_url: crate::InlineImage },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Yielded,
    Completed,
    Terminated,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub cell_id: String,
    pub content: Vec<Content>,
    pub status: Status,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Open {
        version: u32,
        // Keep the version-1 wire key stable for compatible host overrides.
        #[serde(rename = "tools")]
        functions: Vec<FunctionDefinition>,
    },
    Execute {
        id: u64,
        execution_id: String,
        source: String,
        yield_ms: u64,
    },
    Wait {
        id: u64,
        cell_id: String,
        yield_ms: u64,
        terminate: bool,
    },
    Resolve {
        invocation_id: String,
        result: Result<Value, String>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Event {
    Ready {
        version: u32,
    },
    Outcome {
        id: u64,
        result: Result<Outcome, String>,
    },
    Call(FunctionCall),
    Closed {
        execution_id: String,
        cell_id: String,
    },
}

pub(crate) async fn read<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<T>> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await?;
    let length = u32::from_be_bytes(header) as usize;
    ensure!(length <= MAX_FRAME, "Code Mode frame exceeds limit");
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(crate) async fn write<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_FRAME, "Code Mode frame exceeds limit");
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}
