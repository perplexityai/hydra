//! Model-facing tools for starting and observing JavaScript cells.

use super::{Rejected, ToolDefinition, ToolResult};
use crate::{code_mode, protocol::ModelTool};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

// The daemon's limit; longer waits are capped here.
const MAX_YIELD_MS: u64 = 30_000;
// exec_wait caps.
const MIN_WAIT_YIELD_MS: i64 = 1_000;
const MAX_WAIT_OUTPUT_TOKENS: u64 = 12_000;
const MAX_SOURCE_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct Exec {
    code: String,
    #[serde(skip, default = "yield_default")]
    yield_time_ms: u64,
    // Bound JSON exec output to keep peers' contexts finite.
    #[serde(skip, default = "tokens_default")]
    max_output_tokens: u64,
}

impl Exec {
    pub(super) const NAME: &'static str = "exec";

    /// JSON exec.
    pub(super) fn definition(description: String) -> ModelTool {
        ModelTool::function(
            Self::NAME,
            &description,
            json!({
                "type": "object", "properties": {"code": {"type":"string", "description":"JavaScript source code to execute."}}, "required":["code"]
            }),
        )
    }

    pub(super) async fn call(
        self,
        runtime: &mut code_mode::Runtime,
        tags: &Value,
        call_id: &str,
    ) -> Result<ToolResult> {
        ensure!(
            self.code.len() <= MAX_SOURCE_BYTES,
            Rejected("exec source exceeds 1 MiB".into())
        );
        let outcome = runtime
            .execute(
                self.code,
                self.yield_time_ms.min(MAX_YIELD_MS),
                tags,
                call_id,
            )
            .await?;
        runtime.observation(outcome, self.max_output_tokens, tags, call_id)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExecWait {
    cell_id: String,
    #[serde(default)]
    terminate: bool,
    yield_time_ms: Option<i64>,
    max_tokens: Option<u64>,
}

impl ToolDefinition for ExecWait {
    const NAME: &'static str = "exec_wait";
    const DESCRIPTION: &'static str = concat!(
        "Wait for an existing exec cell without restarting or replaying it. ",
        "Call it only for a cell_id that exec or exec_wait reported as running. ",
        "`yield_time_ms` defaults to 10000 ms; effective range is 1000-30000 ms. ",
        "`max_tokens` defaults to 10000 for this response, independently of ",
        "exec's budget, and is capped at 12000. Text is limited to ",
        "approximately four UTF-8 bytes per token, preserving the beginning and ",
        "end plus a truncation notice. Returns only the new output since the ",
        "last yield, or the final completion or termination result for that cell. ",
        "If the cell is still running, exec_wait may yield again with the same ",
        "cell_id. If the cell has already finished, exec_wait returns the ",
        "completed result and closes the cell. Set terminate to true ",
        "to cancel the cell and discard its result. Cancellation returns ",
        "{cell_id, status: 'cancelled'}; the cell cannot be waited on again.",
    );

    fn parameters() -> Value {
        json!({
            "type": "object",
            "properties": {
                "cell_id": {
                    "type": "string",
                    "description": "Identifier of a running cell, as reported by exec or exec_wait."
                },
                "terminate": {
                    "type": "boolean",
                    "default": false,
                    "description": "Cancel the cell and discard its result instead of waiting."
                },
                "yield_time_ms": {
                    "anyOf": [{"type": "integer"}, {"type": "null"}],
                    "default": null
                },
                "max_tokens": {
                    "anyOf": [
                        {"type": "integer", "minimum": 0, "maximum": MAX_WAIT_OUTPUT_TOKENS},
                        {"type": "null"}
                    ],
                    "default": null
                }
            },
            "required": ["cell_id"],
            "additionalProperties": false
        })
    }
}

impl ExecWait {
    pub(super) async fn call(
        self,
        runtime: &mut code_mode::Runtime,
        tags: &Value,
        call_id: &str,
    ) -> Result<ToolResult> {
        ensure!(
            self.max_tokens
                .is_none_or(|tokens| tokens <= MAX_WAIT_OUTPUT_TOKENS),
            Rejected(format!(
                "exec_wait max_tokens must be at most {MAX_WAIT_OUTPUT_TOKENS}"
            ))
        );
        let yield_time_ms = self.yield_time_ms.map_or_else(yield_default, |ms| {
            ms.clamp(MIN_WAIT_YIELD_MS, MAX_YIELD_MS as i64) as u64
        });
        let outcome = runtime
            .wait(self.cell_id, yield_time_ms, self.terminate)
            .await?;
        let max_tokens = self.max_tokens.unwrap_or_else(tokens_default);
        runtime.observation(outcome, max_tokens, tags, call_id)
    }
}

fn yield_default() -> u64 {
    10_000
}

fn tokens_default() -> u64 {
    10_000
}
