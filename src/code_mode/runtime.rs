use super::{FunctionOutput, RetainedImage};
use crate::{
    Run,
    protocol::{Image, ToolContent},
    tools::ToolResult,
    trajectory::Trajectory,
};
use anyhow::{Context, Result, bail};
use hydra_code_mode_daemon::{
    Content, FunctionCall, FunctionDefinition, FunctionFuture, FunctionHandler, InlineImage,
    Outcome, Session, Status,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

// An execution retains the tags of the model call that created it, even across waits.
type Origins = Arc<Mutex<HashMap<String, Value>>>;

type PendingImages = Arc<Mutex<Vec<RetainedImage>>>;

/// Cells remembered after their final result reached the model.
const RETURNED_CELLS: usize = 256;

pub(crate) struct Runtime {
    session: Option<Session>,
    handler: Arc<Handler>,
    origins: Origins,
    run: Arc<Run>,
    sequence: u64,
    pending_images: PendingImages,
    artifacts: PathBuf,
    returned: VecDeque<String>,
}

struct Handler {
    run: Arc<Run>,
    peer: String,
    artifacts: PathBuf,
    origins: Origins,
    pending_images: PendingImages,
    shell: super::Shell,
}
struct PendingCall<'a> {
    journal: &'a crate::Journal,
    identity: Value,
    completed: bool,
}
impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self
                .journal
                .record("code_mode.tool.cancelled", json!({"call":self.identity}));
        }
    }
}
impl FunctionHandler for Handler {
    fn closed(&self, execution_id: &str) {
        self.origins.lock().unwrap().remove(execution_id);
    }
    fn call(&self, call: FunctionCall) -> FunctionFuture<'_> {
        Box::pin(async move {
            let origin = self
                .origins
                .lock()
                .unwrap()
                .get(&call.execution_id)
                .cloned()
                .context("unknown execution origin")?;
            let name = call.name.as_str();
            let identity = json!({"origin":origin,"cell_id":call.cell_id,"execution_id":call.execution_id,"invocation_id":call.invocation_id,"name":name});
            let (value, _) = self.run(identity, name, call.arguments, true).await?;
            Ok(value)
        })
    }
}

impl Handler {
    /// Runs a function for a cell or a top-level call.
    async fn run(
        &self,
        identity: Value,
        name: &str,
        input: Value,
        in_cell: bool,
    ) -> Result<(Value, Option<InlineImage>)> {
        let started = Instant::now();
        self.run.notify(&self.peer, crate::Activity::Tool(name));
        let mut live = self
            .run
            .live
            .then(|| self.run.watch_tool(&self.peer, name, &input));
        self.run.journal.record(
            "code_mode.tool.started",
            json!({"call":identity,"arguments":input}),
        )?;
        let mut pending = PendingCall {
            journal: &self.run.journal,
            identity: identity.clone(),
            completed: false,
        };
        let operation = async {
            if self.run.remote.accepts(name) {
                return self.run.remote.call(name, input).await;
            }
            let context = super::CallContext {
                cwd: &self.run.config.cwd,
                artifacts: &self.artifacts,
                files: &self.run.files,
                shell: &self.shell,
                inbox: &self.run.inbox,
                peer: &self.peer,
                in_cell,
            };
            FunctionOutput::local(super::call(&context, name, input).await?)
        }
        .await;
        let mut image = None;
        let result = match operation {
            Ok(output) => {
                // Register the typed image before JS can emit it, including
                // from a later exec_wait. Never reparse our own JSON output.
                if let Some(retained) = output.image {
                    image = Some(retained.image.clone());
                    self.pending_images.lock().unwrap().push(retained);
                }
                output.value
            }
            Err(error) => json!({"error":format!("{error:#}")}),
        };
        let mut recorded = result.clone();
        if let Some(object) = recorded.as_object_mut() {
            object.remove("image_url");
        }
        let failed = result.get("error").and_then(Value::as_str).is_some();
        if let Some(guard) = &mut live {
            guard.failed = failed;
            if name == "search_web"
                && let Some(hits) = result["hits"].as_array()
            {
                guard.hits = Some(hits.len());
                // Only one bounded excerpt crosses into the UI. JS, history and
                // the journal still receive every unmodified search hit.
                guard.summary = ["summary", "title"].into_iter().find_map(|field| {
                    hits.iter()
                        .filter_map(|hit| hit[field].as_str())
                        .find(|s| !s.trim().is_empty())
                        .map(|s| s.trim().chars().take(161).collect())
                });
            }
        }
        self.run.journal.record(
            "code_mode.tool.completed",
            json!({"call":identity,"result":recorded,"duration_ms":started.elapsed().as_millis(),
                "is_error":failed,"scope":if in_cell { "nested" } else { "direct" }}),
        )?;
        pending.completed = true;
        if let Some(error) = result.get("error").and_then(Value::as_str) {
            bail!("{error}");
        }
        Ok((result, image))
    }
}

impl Runtime {
    pub(crate) async fn start(
        binary: &Path,
        run: Arc<Run>,
        peer: String,
        artifacts: PathBuf,
        functions: Vec<FunctionDefinition>,
    ) -> Result<Self> {
        let origins = Arc::new(Mutex::new(HashMap::new()));
        let pending_images = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(Handler {
            run: run.clone(),
            peer,
            artifacts: artifacts.clone(),
            origins: origins.clone(),
            pending_images: pending_images.clone(),
            shell: super::Shell::default(),
        });
        // ALL_TOOLS lists each function's rendered declaration.
        let functions = functions
            .into_iter()
            .map(|function| FunctionDefinition {
                description: super::description::function(&function),
                ..function
            })
            .collect();
        let session = Session::start(binary, functions, handler.clone()).await?;
        Ok(Self {
            session: Some(session),
            handler,
            origins,
            run,
            sequence: 0,
            pending_images,
            artifacts,
            returned: VecDeque::new(),
        })
    }

    /// Runs a `BUILTIN` function as a top-level tool, sharing the cells' handler.
    pub(crate) async fn function(
        &self,
        name: &str,
        arguments: Value,
        tags: &Value,
        call_id: &str,
    ) -> Result<ToolResult> {
        let identity = json!({"origin":tags,"call_id":call_id,"name":name});
        let (mut value, image) = match self.handler.run(identity, name, arguments, false).await {
            Ok(output) => output,
            Err(error) => return Ok(ToolResult::new(format!("{error:#}"), true)),
        };
        if let Some(object) = value.as_object_mut() {
            object.remove("image_url");
        }
        let text = match value {
            Value::String(text) => text,
            value => serde_json::to_string(&value)?,
        };
        let (text, _) = store(text, &self.artifacts);
        Ok(ToolResult {
            content: ToolContent {
                text,
                images: image.into_iter().collect(),
            },
            is_error: false,
        })
    }

    /// Notifications for background bash commands that have finished.
    pub(crate) fn notifications(&self) -> Vec<String> {
        self.handler.shell.notifications()
    }

    pub(crate) fn register_images(
        &self,
        trajectory: &mut Trajectory,
        observed: &[Image],
    ) -> Result<()> {
        // Callbacks may run during inference, but an image cannot reach a model
        // request until exec/wait returns its observation through this boundary.
        let images = {
            let mut pending = self.pending_images.lock().unwrap();
            std::mem::take(&mut *pending)
        };
        for image in images {
            trajectory.register_image(
                &self.run.config.log_dir,
                &image.image.data_url(),
                &image.path,
                image.image.media_type().mime(),
            )?;
        }
        // Direct image(...) emissions have no typed-tool callback. Retain them
        // before recording the observation, after registering reusable artifacts.
        for image in observed {
            trajectory.retain_image(&self.run.config.log_dir, &self.artifacts, image)?;
        }
        Ok(())
    }

    pub(crate) async fn execute(
        &mut self,
        code: String,
        yield_time_ms: u64,
        tags: &Value,
        call_id: &str,
    ) -> Result<Outcome> {
        self.sequence += 1;
        let execution_id = format!("exec-{}", self.sequence);
        self.origins
            .lock()
            .unwrap()
            .insert(execution_id.clone(), json!({"tags":tags,"call_id":call_id}));
        let execution = self
            .session
            .as_mut()
            .unwrap()
            .execute(execution_id.clone(), code, yield_time_ms)
            .await;
        match &execution {
            Ok(outcome) => self.record(outcome),
            Err(_) => drop(self.origins.lock().unwrap().remove(&execution_id)),
        }
        execution
    }

    pub(crate) async fn wait(
        &mut self,
        cell_id: String,
        yield_time_ms: u64,
        terminate: bool,
    ) -> Result<Outcome> {
        if self.returned.contains(&cell_id) {
            let text = format!(
                "Cell \"{cell_id}\" already returned its result in an earlier exec or exec_wait call. \
                 Use that result; do not poll or cancel this cell again."
            );
            return Ok(Outcome {
                cell_id,
                content: vec![Content::Text { text }],
                status: Status::Completed,
                error: None,
            });
        }
        let outcome = self
            .session
            .as_mut()
            .unwrap()
            .wait(cell_id, yield_time_ms, terminate)
            .await?;
        self.record(&outcome);
        Ok(outcome)
    }

    /// Remembers a cell whose final result reached the model, so a later poll is told so.
    fn record(&mut self, outcome: &Outcome) {
        if outcome.status == Status::Yielded {
            return;
        }
        if self.returned.len() == RETURNED_CELLS {
            self.returned.pop_front();
        }
        self.returned.push_back(outcome.cell_id.clone());
    }

    /// Renders an outcome : a running cell's status precedes its new
    /// output, a failed cell's error follows its output, and a cancelled cell keeps none.
    pub(crate) fn observation(
        &self,
        outcome: Outcome,
        max_tokens: u64,
        tags: &Value,
        call_id: &str,
    ) -> Result<ToolResult> {
        // Numbered placeholders preserve image positions within the rendered text.
        let mut text = Vec::new();
        let mut images = Vec::new();
        for content in outcome.content {
            match content {
                Content::Text { text: t } => text.push(t),
                Content::Image { image_url } => {
                    let label = format!("[image {}]", images.len() + 1);
                    images.push(image_url);
                    text.push(label);
                }
            }
        }
        text.extend(outcome.error.clone());
        let (mut text, saved_path) = match outcome.status {
            Status::Terminated => (String::new(), None),
            _ => limit(text.join("\n"), max_tokens, &self.artifacts),
        };
        let status = match outcome.status {
            Status::Completed => "completed",
            Status::Yielded => {
                let cell = json!({"cell_id":outcome.cell_id,"status":"running"});
                text = format!("{cell}\n{text}").trim_end().to_owned();
                "yielded"
            }
            Status::Terminated => {
                text = json!({"cell_id":outcome.cell_id,"status":"cancelled"}).to_string();
                images.clear();
                "terminated"
            }
        };
        self.run.journal.record("code_mode.observation", json!({"tags":tags,"call_id":call_id,"cell_id":outcome.cell_id,"status":status,"error":outcome.error,"image_count":images.len(),"saved_path":saved_path}))?;
        Ok(ToolResult {
            content: ToolContent { text, images },
            is_error: outcome.error.is_some(),
        })
    }
}

/// Keeps the beginning and end of text beyond four UTF-8 bytes per token, after saving
/// the full text so the omitted middle stays readable.
fn limit(text: String, max_tokens: u64, artifacts: &Path) -> (String, Option<PathBuf>) {
    let budget = (max_tokens as usize).saturating_mul(4);
    if text.len() <= budget {
        return (text, None);
    }
    let saved = save(&text, artifacts);
    let location = match &saved {
        Some((path, false)) => format!(
            ". Full output saved to: {}. Use bash or read to access it.",
            path.display()
        ),
        Some((path, true)) => format!(
            ". Its first and last 512 KiB saved to: {}. Use bash or read to access them.",
            path.display()
        ),
        None => String::new(),
    };
    let mut head = budget / 2;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - (budget - budget / 2);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let text = format!(
        "Warning: truncated output (original token count: {}){location}\n\n{}\n... [output truncated] ...\n{}",
        text.len().div_ceil(4),
        &text[..head],
        &text[tail..]
    );
    (text, saved.map(|(path, _)| path))
}

/// Saves long text to a file and returns a preview.
fn store(text: String, artifacts: &Path) -> (String, Option<PathBuf>) {
    const AUTO_STORE_OUTPUT_CHARS: usize = 50_000;
    const TRUNCATION_PREVIEW_CHARS: usize = 2048;
    if text.chars().count() <= AUTO_STORE_OUTPUT_CHARS {
        return (text, None);
    }
    let saved = save(&text, artifacts);
    let (notice, preview_chars) = match &saved {
        Some((path, true)) => (
            format!(
                "Output exceeded the 1 MiB storage limit. Beginning and end saved to: {}. The middle was omitted. Use bash or read to access the saved text.",
                path.display()
            ),
            TRUNCATION_PREVIEW_CHARS,
        ),
        Some((path, false)) => (
            format!(
                "Full output saved to: {}. Use bash or read to access it.",
                path.display()
            ),
            TRUNCATION_PREVIEW_CHARS,
        ),
        None => (
            "Full output could not be saved. Only the truncated output below is available."
                .to_owned(),
            AUTO_STORE_OUTPUT_CHARS,
        ),
    };
    let preview: String = text.chars().take(preview_chars).collect();
    (
        format!("{notice}\n\nPreview (first {preview_chars} characters):\n{preview}"),
        saved.map(|(path, _)| path),
    )
}

/// Writes text to a new artifact file, keeping only its beginning and end beyond 1 MiB.
/// Returns the absolute path and whether the middle was omitted.
fn save(text: &str, artifacts: &Path) -> Option<(PathBuf, bool)> {
    const MAX_STORED_OUTPUT_BYTES: usize = 1024 * 1024;
    let truncated = text.len() > MAX_STORED_OUTPUT_BYTES;
    let stored = if truncated {
        let marker = "\n\n[Output truncated to 1 MiB; middle omitted.]\n\n";
        let budget = MAX_STORED_OUTPUT_BYTES - marker.len();
        let mut head = budget / 2;
        while !text.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = text.len() - (budget - budget / 2);
        while !text.is_char_boundary(tail) {
            tail += 1;
        }
        std::borrow::Cow::Owned(format!("{}{marker}{}", &text[..head], &text[tail..]))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let path = artifacts.join(format!("output_{}.txt", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(artifacts)
        .and_then(|()| std::fs::write(&path, stored.as_bytes()))
        .and_then(|()| std::path::absolute(&path))
        .ok()
        .map(|path| (path, truncated))
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            self.run
                .code_mode_cleanup
                .lock()
                .unwrap()
                .push(tokio::spawn(session.shutdown()));
        }
    }
}
