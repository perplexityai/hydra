//! Model-facing tools called directly by the agent.

mod cells;
pub mod inbox;

use crate::{
    Run, code_mode,
    protocol::{ModelTool, ToolCall, ToolContent},
    trajectory::Trajectory,
};
use anyhow::Result;
use hydra_code_mode_daemon::FunctionDefinition;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{path::Path, sync::Arc};

trait ToolDefinition {
    const NAME: &'static str;
    const DESCRIPTION: &'static str;

    fn parameters() -> Value;

    fn definition() -> ModelTool {
        ModelTool::function(Self::NAME, Self::DESCRIPTION, Self::parameters())
    }
}

/// Local functions are top-level tools; enabled search functions are declared
/// inside exec.
pub(crate) fn definitions(functions: &[FunctionDefinition]) -> Vec<ModelTool> {
    let declared: Vec<_> = functions
        .iter()
        .map(|function| FunctionDefinition {
            // Avoid repeating declarations already supplied as top-level tools.
            deferred: builtin(function) || function.deferred,
            ..function.clone()
        })
        .collect();
    let mut tools = vec![
        cells::Exec::definition(code_mode::exec_description(&declared)),
        cells::ExecWait::definition(),
    ];
    tools.extend(
        functions
            .iter()
            .filter(|function| builtin(function))
            .map(|function| {
                ModelTool::function(
                    &function.name,
                    &function.description,
                    function.input_schema.clone(),
                )
            }),
    );
    tools
}

/// Only local functions are also exposed as top-level tools.
fn builtin(function: &FunctionDefinition) -> bool {
    matches!(
        function.name.as_str(),
        "bash" | "read" | "edit" | "write" | "send_message" | "wait_messages"
    )
}

/// Text and images for the originating tool message.
pub(crate) struct ToolResult {
    pub(crate) content: ToolContent,
    pub(crate) is_error: bool,
}

impl ToolResult {
    pub(crate) fn new(text: String, is_error: bool) -> Self {
        Self {
            content: ToolContent::text(text),
            is_error,
        }
    }
}

pub(crate) struct Dispatcher {
    run: Arc<Run>,
    peer_id: String,
    code_mode: code_mode::Runtime,
    builtins: Vec<String>,
}

impl Dispatcher {
    pub(crate) async fn start(
        run: &Arc<Run>,
        peer_id: &str,
        artifacts: &Path,
        functions: Vec<FunctionDefinition>,
    ) -> Result<Self> {
        let builtins = functions
            .iter()
            .filter(|function| builtin(function))
            .map(|function| function.name.clone())
            .collect();
        let code_mode = code_mode::Runtime::start(
            &run.config.harness_executable,
            run.clone(),
            peer_id.to_owned(),
            artifacts.to_owned(),
            functions,
        )
        .await?;
        Ok(Self {
            run: run.clone(),
            peer_id: peer_id.to_owned(),
            code_mode,
            builtins,
        })
    }

    /// Finished background commands, then messages from other peers.
    pub(crate) fn notifications(&self) -> Vec<String> {
        let mut notifications = self.code_mode.notifications();
        notifications.extend(self.run.inbox.deliver(&self.peer_id));
        notifications
    }

    pub(crate) async fn call(
        &mut self,
        call: &ToolCall,
        tags: &Value,
        trajectory: &mut Trajectory,
    ) -> Result<ToolResult> {
        let name = call.function.name.as_str();
        let arguments = call.function.arguments.as_str();
        let call_id = &call.id;
        let result = async {
            match name {
                cells::Exec::NAME => {
                    parse::<cells::Exec>(name, arguments)?
                        .call(&mut self.code_mode, tags, call_id)
                        .await
                }
                cells::ExecWait::NAME => {
                    parse::<cells::ExecWait>(name, arguments)?
                        .call(&mut self.code_mode, tags, call_id)
                        .await
                }
                _ if self.builtins.iter().any(|builtin| builtin == name) => {
                    let arguments = parse::<Value>(name, arguments)?;
                    self.code_mode
                        .function(name, arguments, tags, call_id)
                        .await
                }
                _ => Err(Rejected(format!(
                    "unknown top-level tool {name}; call it inside exec as tools.{name}(args)"
                ))
                .into()),
            }
        }
        .await;
        // Register retained callback images even when this request was rejected.
        self.code_mode.register_images(
            trajectory,
            result.as_ref().map_or(&[], |r| &r.content.images),
        )?;
        match result {
            Err(error)
                if error.is::<Rejected>() || error.is::<hydra_code_mode_daemon::Rejected>() =>
            {
                Ok(ToolResult::new(format!("{error:#}"), true))
            }
            result => result,
        }
    }
}

/// A rejected tool request that the model can correct and retry.
#[derive(Debug)]
struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

fn parse<T: DeserializeOwned>(name: &str, arguments: &str) -> Result<T> {
    serde_json::from_str(arguments)
        .map_err(|error| Rejected(format!("Validation failed for tool \"{name}\": {error}")).into())
}
