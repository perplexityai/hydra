//! Functions exposed to JavaScript and the harness's daemon session adapter.
//! Model-facing tools are defined separately in `crate::tools`.

mod bash;
mod description;
mod files;
pub mod functions;
pub mod remote;
mod runtime;

pub use bash::Shell;
pub use files::FileOperations;
pub(crate) use runtime::Runtime;

use crate::{
    protocol::FunctionResult,
    tools::inbox::{self, Inbox},
};
use anyhow::Result;
use hydra_code_mode_daemon::{FunctionDefinition, InlineImage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(crate) use description::exec as exec_description;

/// Preserve typed image evidence alongside the JSON sent across the JS boundary.
#[derive(Debug)]
pub(crate) struct FunctionOutput {
    value: Value,
    image: Option<RetainedImage>,
}
#[derive(Debug)]
struct RetainedImage {
    image: InlineImage,
    path: PathBuf,
}
impl FunctionOutput {
    fn local(result: FunctionResult) -> Result<Self> {
        let image = match &result {
            FunctionResult::Image(result) => result.image_url.as_ref().map(|image| RetainedImage {
                image: image.clone(),
                path: result.saved_path.clone(),
            }),
            _ => None,
        };
        Ok(Self {
            value: serde_json::to_value(result)?,
            image,
        })
    }
}

/// Functions under `tools`, all listed in `ALL_TOOLS`; non-deferred ones are also declared in exec's description.
pub(crate) fn definitions(
    remote: &[FunctionDefinition],
    has_multiple_peers: bool,
) -> Vec<FunctionDefinition> {
    let mut functions = vec![
        functions::Bash::definition(),
        functions::Read::definition(),
        functions::Edit::definition(),
        functions::WriteFile::definition(),
    ];
    if has_multiple_peers {
        functions.extend([
            inbox::SendMessage::definition(),
            inbox::WaitMessages::definition(),
        ]);
    }
    functions.extend_from_slice(remote);
    functions
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum LocalFunctionCall {
    Bash(functions::Bash),
    Read(functions::Read),
    Edit(functions::Edit),
    Write(functions::WriteFile),
    SendMessage(inbox::SendMessage),
    WaitMessages(inbox::WaitMessages),
}

pub struct CallContext<'a> {
    pub cwd: &'a Path,
    pub artifacts: &'a Path,
    pub files: &'a FileOperations,
    pub shell: &'a Shell,
    pub inbox: &'a Inbox,
    pub peer: &'a str,
    /// Called from an exec cell, whose results go to the script rather than the model.
    pub in_cell: bool,
}

pub async fn call(
    context: &CallContext<'_>,
    name: &str,
    arguments: Value,
) -> Result<FunctionResult> {
    let function: LocalFunctionCall =
        serde_json::from_value(json!({"name":name,"arguments":arguments}))?;
    match function {
        LocalFunctionCall::Bash(function) => function.call(context).await,
        LocalFunctionCall::Read(function) => function.call(context).await,
        LocalFunctionCall::Edit(function) => function.call(context).await,
        LocalFunctionCall::Write(function) => function.call(context).await,
        LocalFunctionCall::SendMessage(function) => function
            .call(context.inbox, context.peer)
            .map(FunctionResult::MessageSent),
        LocalFunctionCall::WaitMessages(function) => function
            .call(context.inbox, context.peer)
            .await
            .map(FunctionResult::MessagesWaited),
    }
}
