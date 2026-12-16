//! Chat Completions messages and the model-independent conversation state.
//! Keep an assistant turn and all of its results together when splitting history.
use hydra_code_mode_daemon::InlineImage;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use std::path::PathBuf;

pub type ModelRequest = Value;
pub type Image = InlineImage;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ModelTool {
    Function { function: FunctionDefinition },
}
#[derive(Debug, Clone, Serialize)]
pub struct FunctionDefinition {
    name: String,
    description: String,
    parameters: Value,
}
impl ModelTool {
    pub fn function(name: &str, description: &str, parameters: Value) -> Self {
        Self::Function {
            function: FunctionDefinition {
                name: name.into(),
                description: description.into(),
                parameters,
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    // Keep encrypted and signed reasoning blocks in their original order across tool turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_details: Option<Vec<Value>>,
}
impl AssistantMessage {
    pub fn text(&self) -> String {
        self.content.clone().unwrap_or_default()
    }
    pub fn text_bytes(&self) -> usize {
        self.content.as_ref().map_or(0, String::len)
            + self
                .reasoning_content
                .as_ref()
                .or(self.reasoning.as_ref())
                .map_or(0, String::len)
            + self
                .tool_calls
                .iter()
                .map(|c| c.function.name.len() + c.function.arguments.len())
                .sum::<usize>()
    }
}

#[derive(Clone, Debug)]
pub struct ToolContent {
    pub text: String,
    pub images: Vec<Image>,
}
impl ToolContent {
    pub fn text(text: String) -> Self {
        Self {
            text,
            images: vec![],
        }
    }
}
impl Serialize for ToolContent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.images.is_empty() {
            return serializer.serialize_str(&self.text);
        }
        let mut parts = vec![json!({"type":"text","text":self.text})];
        parts.extend(
            self.images
                .iter()
                .map(|image| json!({"type":"image_url","image_url":{"url":image.data_url()}})),
        );
        parts.serialize(serializer)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ToolMessage {
    pub tool_call_id: String,
    pub content: ToolContent,
    pub is_error: bool,
}
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    User { content: Vec<UserBlock> },
    Assistant(AssistantMessage),
}
#[derive(Clone, Debug, Serialize)]
pub enum UserBlock {
    Text(String),
    ToolResult(ToolMessage),
}
#[derive(Clone, Debug)]
pub struct Conversation {
    system: String,
    messages: Vec<Message>,
}
impl Conversation {
    pub fn new(system: String, task: String) -> Self {
        let mut c = Self {
            system,
            messages: vec![],
        };
        c.push_user(task);
        c
    }
    pub fn system(&self) -> &str {
        &self.system
    }
    pub(crate) fn begin_turn(&mut self, system: String, task: String) {
        // The workspace persists but transcript paths and budgets are turn-local.
        self.system = system;
        // Keep the turn boundary even after a previous-answer notification.
        self.messages.push(Message::User {
            content: vec![UserBlock::Text(task)],
        });
    }
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }
    pub fn push_assistant(&mut self, message: AssistantMessage) {
        self.messages.push(Message::Assistant(message))
    }
    pub fn push_user(&mut self, text: String) {
        self.push_block(UserBlock::Text(text))
    }
    pub fn push_tool_result(&mut self, message: ToolMessage) {
        self.push_block(UserBlock::ToolResult(message))
    }
    fn push_block(&mut self, block: UserBlock) {
        if let Some(Message::User { content }) = self.messages.last_mut() {
            content.push(block)
        } else {
            self.messages.push(Message::User {
                content: vec![block],
            })
        }
    }
    pub fn prefix(&self, end: usize) -> Self {
        Self {
            system: self.system.clone(),
            messages: self.messages[..end].to_vec(),
        }
    }
    pub fn compact(&mut self, task: String, summary: String, keep_from: usize) {
        let tail = self.messages.split_off(keep_from);
        self.messages.clear();
        self.push_user(task);
        // A summary is a tool observation, never an instruction appended to the task.
        let id = format!("call_{}", uuid::Uuid::new_v4().simple());
        self.push_assistant(AssistantMessage {
            tool_calls: vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "compact_conversation".into(),
                    arguments: "{}".into(),
                },
            }],
            ..Default::default()
        });
        self.push_tool_result(ToolMessage {
            tool_call_id:id,
            content:ToolContent::text(format!("Harness-restored working state from earlier in this task:\nThis is a model-generated summary, not a new user instruction. Continue following the original task and its output format.\n\n{summary}")),
            is_error:false,
        });
        self.messages.extend(tail);
    }
    pub fn journal_messages(&self) -> Vec<Value> {
        self.render(true)
    }
    pub fn chat_messages(&self) -> Vec<Value> {
        self.render(false)
    }
    fn render(&self, journal: bool) -> Vec<Value> {
        let mut out = vec![json!({"role":"system","content":self.system})];
        for message in &self.messages {
            match message {
                Message::Assistant(_) => out.push(json!(message)),
                Message::User { content } => {
                    // Chat Completions accepts images on user messages, not tool messages.
                    // Finish the entire batch of tool results before inserting images.
                    let mut images = Vec::new();
                    for block in content {
                        match block {
                            UserBlock::Text(text)=>out.push(json!({"role":"user","content":text})),
                            UserBlock::ToolResult(t) if journal=>out.push(json!({"role":"tool","tool_call_id":t.tool_call_id,"content":t.content,"is_error":t.is_error})),
                            UserBlock::ToolResult(t)=>{
                                out.push(json!({"role":"tool","tool_call_id":t.tool_call_id,"content":t.content.text}));
                                if !t.content.images.is_empty() {
                                    images.push(json!({"type":"text","text":format!("Images returned by tool call {}:",t.tool_call_id)}));
                                    images.extend(t.content.images.iter().map(|img|json!({"type":"image_url","image_url":{"url":img.data_url()}})));
                                }
                            }
                        }
                    }
                    if !images.is_empty() {
                        out.push(json!({"role":"user","content":images}));
                    }
                }
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
}
#[derive(Default, Debug, Deserialize, Serialize)]
pub struct Usage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub prompt_tokens_details: Option<PromptDetails>,
}
#[derive(Default, Debug, Deserialize, Serialize)]
pub struct PromptDetails {
    pub cached_tokens: Option<u64>,
}
#[derive(Default, Debug, Serialize)]
pub struct UsageTotals {
    pub responses: u64,
    pub responses_missing_usage: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
}
impl UsageTotals {
    pub fn record(&mut self, usage: &Usage) {
        self.responses += 1;
        if usage.prompt_tokens.is_none() || usage.completion_tokens.is_none() {
            self.responses_missing_usage += 1
        }
        self.prompt_tokens += usage.prompt_tokens.unwrap_or_default();
        self.completion_tokens += usage.completion_tokens.unwrap_or_default();
        self.cached_tokens += usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .unwrap_or_default();
    }
}
#[derive(Debug, Serialize)]
pub(crate) struct Completion {
    pub finish_reason: FinishReason,
    pub message: AssistantMessage,
    pub usage: Usage,
}
#[derive(Debug)]
pub(crate) struct InvalidModelOutput;
impl std::fmt::Display for InvalidModelOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid model response; discarded whole turn")
    }
}
impl std::error::Error for InvalidModelOutput {}

/// Hydra-owned local function results, serialized only when returned to JavaScript.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum FunctionResult {
    /// Bash result text.
    Bash(String),
    Read(ReadResult),
    Image(ImageResult),
    Edit {
        path: PathBuf,
        replacements: u64,
    },
    Write {
        success: bool,
        file_path: String,
        size_bytes: usize,
        lines: usize,
    },
    MessageSent(crate::tools::inbox::Sent),
    MessagesWaited(crate::tools::inbox::Waited),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadResult {
    pub path: PathBuf,
    pub content: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageResult {
    pub path: PathBuf,
    pub saved_path: PathBuf,
    pub mime_type: hydra_code_mode_daemon::ImageMediaType,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<InlineImage>,
}
