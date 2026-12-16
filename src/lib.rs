pub mod code_mode;
pub mod model;
pub mod protocol;
pub mod step_budget;
pub mod tools;
mod trajectory;

use anyhow::{Context, Result, ensure};
use code_mode::remote;
use model::Model;
use protocol::{
    Completion, Conversation, FinishReason, Message, ModelRequest, ToolMessage, UserBlock,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinSet;
use tools::inbox::Inbox;

const COMPACTION_TRIGGER_TOKENS: u64 = 150_000;
const MAX_PRESERVED_TAIL_TOKENS: u64 = 25_000;
const MAX_INVALID_OUTPUT_RETRIES: usize = 3;
const MAX_LENGTH_RETRIES: usize = 3;
const MAX_EMPTY_SUMMARY_RETRIES: usize = 3;
const MAX_EMPTY_RESPONSE_RETRIES: usize = 3;
const LENGTH_NOTICE: &str = "[SYSTEM: Your previous response reached the output token limit and was discarded. Reason more briefly, then call a tool or give your answer.]";

#[derive(Debug)]
pub struct Journal {
    file: Mutex<File>,
    started: Instant,
}

impl Journal {
    pub fn create(path: &std::path::Path) -> Result<Self> {
        Ok(Self {
            file: Mutex::new(OpenOptions::new().write(true).create_new(true).open(path)?),
            started: Instant::now(),
        })
    }

    pub fn record(&self, event: &str, data: Value) -> Result<()> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock precedes Unix epoch")?
            .as_secs_f64();
        let mut record = serde_json::to_vec(&json!({
            "event":event, "data":data, "ts":ts, "elapsed_ms":self.started.elapsed().as_millis()
        }))?;
        record.push(b'\n');
        self.file
            .lock()
            .expect("journal lock poisoned")
            .write_all(&record)?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct RunConfig {
    /// Harness binary used for the bundled daemon and journal reconstruction.
    pub harness_executable: PathBuf,
    pub remote_functions: remote::Config,
    pub peer_models: Vec<Model>,
    pub task: String,
    pub system_prompt: String,
    pub cwd: PathBuf,
    pub log_dir: PathBuf,
    pub max_steps: Option<usize>,
    pub step_budget: step_budget::StepBudget,
    pub context_window: u64,
    pub deadline: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerErrorKind {
    Policy,
    Upstream,
    Infra,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RunExitCode {
    Success = 0,
    InfrastructureFailure = 1,
    PolicyFailure = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerStatus {
    Finished,
    Error,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    PeersFinished,
    Deadline,
    Interrupted,
    PeerPanicked,
}

#[derive(Debug)]
struct PolicyFailure(&'static str);

impl std::fmt::Display for PolicyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PolicyFailure {}

#[derive(Debug)]
struct UpstreamFailure(&'static str);

impl std::fmt::Display for UpstreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for UpstreamFailure {}

#[derive(Debug, Serialize)]
pub struct PeerResult {
    pub peer_id: String,
    pub status: PeerStatus,
    pub message: Option<Message>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<PeerErrorKind>,
}

impl PeerResult {
    pub fn final_response(&self) -> Option<String> {
        match &self.message {
            Some(Message::Assistant(message)) => Some(message.text()),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RunResult {
    pub run_id: String,
    pub stop_reason: StopReason,
    pub peers: Vec<PeerResult>,
}

impl RunResult {
    pub fn exit_code(&self) -> RunExitCode {
        if !self.failed() {
            RunExitCode::Success
        } else if self.stop_reason == StopReason::PeersFinished
            && self
                .peers
                .iter()
                .any(|p| p.error_kind == Some(PeerErrorKind::Policy))
            && self.peers.iter().all(|p| {
                p.status == PeerStatus::Finished || p.error_kind == Some(PeerErrorKind::Policy)
            })
        {
            RunExitCode::PolicyFailure
        } else {
            RunExitCode::InfrastructureFailure
        }
    }

    pub fn failed(&self) -> bool {
        self.stop_reason != StopReason::PeersFinished
            || self.peers.iter().any(|p| p.status == PeerStatus::Error)
    }
}

/// The extra preview events are opt-in: they can contain sensitive session text.
#[derive(Clone, Copy)]
pub enum Activity<'a> {
    ModelCall(usize),
    Compacting,
    Retry(Duration),
    Response(&'a protocol::Usage),
    Tool(&'a str),
    Preview(model::Preview<'a>),
    ToolStarted {
        id: u64,
        name: &'a str,
        args: &'a Value,
    },
    ToolEnded {
        id: u64,
        failed: bool,
        hits: Option<usize>,
        summary: Option<&'a str>,
    },
    Stopped(PeerStatus),
}

type Observer = Arc<dyn Fn(&str, Activity<'_>) + Send + Sync>;

#[derive(Clone)]
struct PeerHistory {
    conversation: Conversation,
    previous: Option<PromptUsage>,
}

/// Multi-turn memory. Runtime resources (inboxes, shells, cells, deadlines and
/// journals) belong to individual turns, not to the session.
pub struct Session {
    histories: HashMap<String, PeerHistory>,
    observer: Observer,
}

impl Session {
    pub fn new(observer: impl Fn(&str, Activity<'_>) + Send + Sync + 'static) -> Self {
        Self {
            histories: HashMap::new(),
            observer: Arc::new(observer),
        }
    }

    pub fn clear(&mut self) {
        self.histories.clear();
    }

    /// Use the same team and workspace, and a new task and log directory per turn.
    pub async fn turn(&mut self, config: RunConfig) -> Result<RunResult> {
        run_turn(config, Some(self), None).await
    }

    /// Opt in to streaming and sensitive tool previews for this turn only.
    pub async fn turn_live(&mut self, config: RunConfig) -> Result<RunResult> {
        let observer = self.observer.clone();
        run_turn(config, Some(self), Some(observer)).await
    }
}

struct Run {
    id: String,
    config: RunConfig,
    journal: Arc<Journal>,
    inbox: Inbox,
    files: code_mode::FileOperations,
    remote: remote::Remote,
    code_mode_cleanup: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    usage: Mutex<protocol::UsageTotals>,
    observer: Option<Observer>,
    interactive: bool,
    live: bool,
}

// Nested JS calls can overlap and outlive an exec yield. Track each separately,
// including a cancelled future whose completion handler will never run.
struct LiveTool<'a> {
    run: &'a Run,
    peer: &'a str,
    id: u64,
    failed: bool,
    hits: Option<usize>,
    summary: Option<String>,
}
impl Drop for LiveTool<'_> {
    fn drop(&mut self) {
        self.run.notify(
            self.peer,
            Activity::ToolEnded {
                id: self.id,
                failed: self.failed,
                hits: self.hits,
                summary: self.summary.as_deref(),
            },
        );
    }
}

impl Run {
    fn watch_tool<'a>(&'a self, peer: &'a str, name: &str, args: &Value) -> LiveTool<'a> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.notify(peer, Activity::ToolStarted { id, name, args });
        LiveTool {
            run: self,
            peer,
            id,
            failed: true,
            hits: None,
            summary: None,
        }
    }

    fn notify(&self, peer: &str, activity: Activity<'_>) {
        if let Some(observer) = &self.observer {
            observer(peer, activity);
        }
    }
}

pub async fn run(config: RunConfig) -> Result<RunResult> {
    run_turn(config, None, None).await
}

/// Observe a single streamed task without adding chat instructions or keeping history.
pub async fn run_live(
    config: RunConfig,
    observer: impl Fn(&str, Activity<'_>) + Send + Sync + 'static,
) -> Result<RunResult> {
    run_turn(config, None, Some(Arc::new(observer))).await
}

async fn run_turn(
    mut config: RunConfig,
    session: Option<&mut Session>,
    live: Option<Observer>,
) -> Result<RunResult> {
    if let Some(s) = session.as_ref() {
        ensure!(
            s.histories.is_empty() || s.histories.len() == config.peer_models.len(),
            "clear session history before changing the peer count"
        );
    }
    ensure!(
        !config.peer_models.is_empty(),
        "at least one peer model is required"
    );
    ensure!(
        config.max_steps.is_none_or(|limit| limit > 0),
        "max_steps must be positive when supplied"
    );
    config.step_budget.validate(config.max_steps)?;
    for model in &config.peer_models {
        model.prompt_limit(config.context_window)?;
    }
    ensure!(!config.task.trim().is_empty(), "task must not be empty");
    ensure!(!config.deadline.is_zero(), "deadline must be positive");
    config.cwd = config
        .cwd
        .canonicalize()
        .context("workspace does not exist")?;
    ensure!(config.cwd.is_dir(), "workspace must be a directory");
    fs::create_dir_all(&config.log_dir)?;
    config.log_dir = config.log_dir.canonicalize()?;
    let journal = Arc::new(
        Journal::create(&config.log_dir.join("events.jsonl"))
            .context("creating journal; use a new log directory for each run")?,
    );
    let remote = remote::Remote::connect(std::mem::take(&mut config.remote_functions))?;
    let roster: Vec<_> = (0..config.peer_models.len())
        .map(|i| format!("peer_{i}"))
        .collect();
    let run = Arc::new(Run {
        id: uuid::Uuid::new_v4().to_string(),
        inbox: Inbox::new(journal.clone(), &roster),
        files: code_mode::FileOperations::default(),
        remote,
        code_mode_cleanup: Mutex::new(Vec::new()),
        usage: Mutex::default(),
        interactive: session.is_some(),
        live: live.is_some(),
        observer: live.or_else(|| session.as_ref().map(|s| s.observer.clone())),
        journal,
        config,
    });
    run.journal.record(
        "run.started",
        json!({
            "run_id":run.id,"peers":roster,"cwd":run.config.cwd,
            "peer_models":run.config.peer_models.iter().map(Model::name).collect::<Vec<_>>(),
            "task":run.config.task,
            "max_steps":run.config.max_steps,"deadline_seconds":run.config.deadline.as_secs(),
            "step_budget":run.config.step_budget.calls,"budget_reminders":run.config.step_budget.reminders,
            "final_answer_rescue":run.config.step_budget.final_answer,
            "context_window":run.config.context_window
        }),
    )?;
    let mut tasks = JoinSet::new();
    let mut task_peers = HashMap::new();
    let mut next_histories = HashMap::new();
    for (index, peer_id) in roster.iter().enumerate() {
        let history = session
            .as_ref()
            .and_then(|s| s.histories.get(peer_id))
            .cloned();
        let (run, peer_id, roster) = (run.clone(), peer_id.clone(), roster.clone());
        let id = peer_id.clone();
        let handle = tasks.spawn(async move {
            let result = tokio::select! {
                biased;
                error = run.remote.retrieval_failed() => Err(error),
                result = peer(&run, &run.config.peer_models[index], &peer_id, &roster, history) => result,
            };
            match result {
                Ok((message, history)) => (PeerResult {
                    peer_id,
                    status: PeerStatus::Finished,
                    message: Some(message),
                    error: None,
                    error_kind: None,
                }, run.interactive.then_some(history)),
                Err(error) => (PeerResult {
                    peer_id,
                    status: PeerStatus::Error,
                    message: None,
                    error_kind: Some(if error.is::<PolicyFailure>() {
                        PeerErrorKind::Policy
                    } else if error.is::<UpstreamFailure>() {
                        PeerErrorKind::Upstream
                    } else {
                        PeerErrorKind::Infra
                    }),
                    error: Some(format!("{error:#}")),
                }, None),
            }
        });
        task_peers.insert(handle.id(), id);
    }
    let deadline = tokio::time::sleep(run.config.deadline);
    tokio::pin!(deadline);
    let interrupted = interrupted();
    tokio::pin!(interrupted);
    let mut peers = Vec::new();
    let mut stop_reason = StopReason::PeersFinished;
    let supervised: Result<()> = async {
        while !tasks.is_empty() {
            tokio::select! {
                result = tasks.join_next_with_id() => {
                    let result = match result.context("peer join set was empty")? {
                        Ok((id, (result, history))) => {
                            task_peers.remove(&id);
                            if let Some(history) = history {
                                next_histories.insert(result.peer_id.clone(), history);
                            }
                            result
                        }
                        Err(error) => {
                            let peer_id = task_peers.remove(&error.id()).expect("joined task has a peer");
                            if error.is_cancelled() {
                                PeerResult { peer_id, status: PeerStatus::Cancelled, message: None, error: None, error_kind: None }
                            } else {
                                if stop_reason == StopReason::PeersFinished {
                                    stop_reason = StopReason::PeerPanicked;
                                }
                                tasks.abort_all();
                                PeerResult { peer_id, status: PeerStatus::Error, message: None, error: Some(error.to_string()), error_kind: Some(PeerErrorKind::Infra) }
                            }
                        }
                    };
                    run.journal.record("peer.stopped", serde_json::to_value(&result)?)?;
                    run.notify(&result.peer_id, Activity::Stopped(result.status));
                    run.inbox.end(&result.peer_id, result.final_response());
                    peers.push(result);
                },
                _ = &mut deadline, if stop_reason == StopReason::PeersFinished => {
                    stop_reason = StopReason::Deadline;
                    tasks.abort_all();
                },
                signal = &mut interrupted, if stop_reason == StopReason::PeersFinished => {
                    signal?;
                    stop_reason = StopReason::Interrupted;
                    tasks.abort_all();
                },
            }
        }
        Ok(())
    }.await;
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let cleanup = std::mem::take(&mut *run.code_mode_cleanup.lock().unwrap());
    for task in cleanup {
        task.await.context("Code Mode cleanup failed")?;
    }
    run.files.drain().await;
    supervised?;
    peers.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
    let result = RunResult {
        run_id: run.id.clone(),
        stop_reason,
        peers,
    };
    fs::write(
        run.config.log_dir.join("usage.json"),
        serde_json::to_vec_pretty(
            &json!({"model": &*run.usage.lock().unwrap(), "tool_calls":run.remote.tool_usage()}),
        )?,
    )?;
    run.journal
        .record("run.stopped", serde_json::to_value(&result)?)?;
    fs::write(
        run.config.log_dir.join("result.json"),
        serde_json::to_vec_pretty(&result)?,
    )?;
    if let Some(final_response) = result
        .peers
        .iter()
        .find(|peer| peer.peer_id == roster[0])
        .and_then(PeerResult::final_response)
    {
        fs::write(
            run.config.log_dir.join("final_response.txt"),
            &final_response,
        )?;
        // Commit the whole team together, only after all peers and cleanup
        // succeeded. An interrupted tool batch must never enter the next prompt.
        if let Some(session) = session
            && !result.failed()
        {
            for (id, history) in &mut next_histories {
                if id != &roster[0] {
                    // Workers often finish before peer_0. They need to know what
                    // the user actually saw, not just their own contributions.
                    history.conversation.push_user(format!(
                        "<peer-message from=\"peer_0\" type=\"previous-answer\">\n{final_response}\n</peer-message>"
                    ));
                }
            }
            session.histories = next_histories;
        }
    }
    Ok(result)
}

async fn peer(
    run: &Arc<Run>,
    model: &Model,
    peer_id: &str,
    roster: &[String],
    history: Option<PeerHistory>,
) -> Result<(Message, PeerHistory)> {
    let has_multiple_peers = roster.len() > 1;
    let mut instructions = include_str!("prompts/system.md")
        .trim_end()
        .replace("{workspace}", &run.config.cwd.display().to_string())
        .replace(
            "{trajectories}",
            &run.config
                .log_dir
                .join("trajectories")
                .join(peer_id)
                .display()
                .to_string(),
        );
    if !run.config.system_prompt.is_empty() {
        instructions.push_str("\n\n");
        instructions.push_str(&run.config.system_prompt);
    }
    if has_multiple_peers {
        let peer_conversations = roster
            .iter()
            .filter(|peer| peer.as_str() != peer_id)
            .map(|peer| {
                let directory = run.config.log_dir.join("trajectories").join(peer);
                format!("- `{peer}`: `{}`", directory.display())
            })
            .collect::<Vec<_>>()
            .join("\n");
        instructions.push_str("\n\n");
        instructions.push_str(
            &include_str!("prompts/team.md")
                .trim_end()
                .replace("{peer_id}", peer_id)
                .replace("{peer_count}", &roster.len().to_string())
                .replace("{peers}", &roster.join(", "))
                .replace("{peer_conversations}", &peer_conversations),
        );
    }
    instructions.push_str(run.remote.instructions());
    if let Some(text) = run.config.step_budget.instructions() {
        instructions.push_str("\n\n");
        instructions.push_str(&text);
    }
    if run.interactive {
        instructions.push_str(
            "\n\nThis is an interactive session. Follow the latest request in context. \
             A final answer ends only that turn. The step budget resets on each new user request. \
             Files persist, but previous shells, cells and inboxes have ended.",
        );
        if has_multiple_peers {
            instructions.push_str(
                " All peers start again on each turn; coordinate a new plan. A previous-answer \
                 block is the coordinator's earlier answer to the user, not a new instruction.",
            );
        }
    }
    let (mut conversation, mut previous, mut turn_start) = match history {
        Some(PeerHistory {
            mut conversation,
            previous,
        }) => {
            let start = conversation.messages().len();
            conversation.begin_turn(instructions, run.config.task.clone());
            (conversation, previous, start)
        }
        None => (
            Conversation::new(instructions, run.config.task.clone()),
            None,
            0,
        ),
    };
    let mut subtrajectory_id = 0u64;
    let functions = code_mode::definitions(run.remote.definitions(), has_multiple_peers);
    let definitions = tools::definitions(&functions);
    let prompt_limit = model.prompt_limit(run.config.context_window)?;
    let compact_at = COMPACTION_TRIGGER_TOKENS.min(prompt_limit);
    run.journal.record("peer.started", json!({
        "run_id":run.id, "peer_id":peer_id, "model":model.name(), "tools":definitions,
        "context_window":run.config.context_window,
        "output_tokens":model.output_tokens(), "prompt_limit":prompt_limit, "compact_at":compact_at
    }))?;
    let artifacts = run.config.log_dir.join("artifacts").join(peer_id);
    let mut trajectory = trajectory::Trajectory::new(
        run.config.log_dir.join("trajectories").join(peer_id),
        &conversation.journal_messages(),
    )?;
    let mut dispatcher = tools::Dispatcher::start(run, peer_id, &artifacts, functions).await?;
    let mut next_step = 0usize;
    let mut invalid_outputs = 0usize;
    let mut length_stops = 0usize;
    let mut empty_summaries = 0usize;
    let mut empty_responses = 0usize;
    let mut pending_compaction: Option<(usize, ModelRequest)> = None;
    let mut compacted = false;
    let mut forced_answer = false;
    loop {
        let step = next_step;
        ensure!(
            run.config.max_steps.is_none_or(|limit| step < limit),
            PolicyFailure("peer reached max_steps without ending its loop")
        );
        next_step += 1;
        let final_answer = run.config.step_budget.final_answer_due(step);
        let tags = json!({"run_id":run.id,"peer_id":peer_id,"subtrajectory_id":subtrajectory_id,"step":step});
        // Count pending guidance before deciding whether this model call fits.
        let counter = if final_answer {
            (!forced_answer).then(|| step_budget::FORCE_ANSWER.to_owned())
        } else {
            run.config
                .step_budget
                .reminder_due(step, compacted)
                .then(|| run.config.step_budget.reminder(step))
        };
        let estimated_tokens = estimate_prompt(&conversation, previous.as_ref())
            .saturating_add(counter.as_ref().map_or(0, |text| text.len() as u64 / 4));
        // The final answer compacts only if its prompt no longer fits.
        if estimated_tokens >= compact_at
            && conversation.messages().len() > 1
            && !(final_answer && estimated_tokens <= prompt_limit)
        {
            if pending_compaction.is_none() {
                // compact() restores the current request explicitly. Never also
                // replay it (or an earlier turn's final answer) in the tail.
                let split = summary_tail_start(conversation.messages()).max(turn_start + 1);
                let mut source = conversation.prefix(split);
                let prompt = include_str!("prompts/compaction.md")
                .replace("{current_datetime}", &format!("Unix timestamp {} UTC", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs()))
                .replace("{tail_note}", if split < conversation.messages().len() { " EXCEPTION: the most recent messages will be preserved verbatim after your summary — you are summarizing only the earlier portion, which the preserved recent messages build on." } else { "" });
                source.push_user(prompt);
                let request = model.request(&source, &definitions, true);
                pending_compaction = Some((split, request));
            }
            // Retry the same summary prompt, including its timestamp, within the step budget.
            let (split, summary_request) = pending_compaction.as_ref().unwrap();
            let split = *split;
            let mut summary_tags = tags.clone();
            summary_tags["purpose"] = json!("compaction");
            run.notify(peer_id, Activity::Compacting);
            run.journal.record(
                "context.compaction_requested",
                json!({
                    "tags":summary_tags,"estimated_prompt_tokens":estimated_tokens,
                    "preserved_messages":conversation.messages().len() - split
                }),
            )?;
            let response =
                match model_call(run, model, peer_id, &summary_tags, summary_request).await {
                    Err(e) if e.is::<protocol::InvalidModelOutput>() => {
                        empty_summaries += 1;
                        ensure!(
                            empty_summaries <= MAX_EMPTY_SUMMARY_RETRIES,
                            PolicyFailure("invalid compaction response")
                        );
                        continue;
                    }
                    result => result?,
                };
            // A summary that reached the output cap is discarded and resampled
            // like any other response; it shares the turn's retry budget.
            if response.finish_reason == FinishReason::Length {
                length_stops += 1;
                let retry = length_stops <= MAX_LENGTH_RETRIES;
                run.journal.record(
                    "model.length",
                    json!({"tags":summary_tags,"attempt":length_stops,"retry":retry}),
                )?;
                ensure!(retry, PolicyFailure("model response ended with length"));
                continue;
            }
            length_stops = 0;
            let text = response.message.text();
            let summary = text.trim();
            if summary.is_empty() || !response.message.tool_calls.is_empty() {
                empty_summaries += 1;
                let retry = empty_summaries <= MAX_EMPTY_SUMMARY_RETRIES;
                run.journal.record(
                    "context.compaction_empty",
                    json!({"tags":summary_tags,"attempt":empty_summaries,"retry":retry}),
                )?;
                ensure!(
                    retry,
                    PolicyFailure("compaction response must contain a nonempty summary")
                );
                continue;
            }
            empty_summaries = 0;
            pending_compaction = None;
            let next = subtrajectory_id + 1;
            run.journal.record(
                "context.compacted",
                json!({
                    "tags":summary_tags,"next_subtrajectory_id":next,"summary":summary
                }),
            )?;
            conversation.compact(run.config.task.clone(), summary.to_owned(), split);
            turn_start = 0;
            trajectory.start_segment(next, &conversation.journal_messages())?;
            subtrajectory_id = next;
            previous = None;
            compacted = true;
            continue;
        }
        pending_compaction = None;
        ensure!(
            estimated_tokens <= prompt_limit,
            "fresh context exceeds context_window; reduce the task/tool batch/summary or output cap, or increase the window"
        );
        // In the transcript, so each later request extends this one. A resampled
        // final answer keeps the one instruction it already has.
        if let Some(text) = counter {
            trajectory.append(&[json!({"role":"user","content":text})])?;
            conversation.push_user(text);
        }
        forced_answer |= final_answer;
        compacted = false;
        let mut request = model.request(&conversation, &definitions, final_answer);
        if run.live {
            request["stream"] = json!(true);
            request["stream_options"] = json!({"include_usage":true});
        }
        run.notify(peer_id, Activity::ModelCall(step + 1));
        let response = match model_call(run, model, peer_id, &tags, &request).await {
            Err(error) if error.is::<protocol::InvalidModelOutput>() => {
                invalid_outputs += 1;
                let retry = invalid_outputs <= MAX_INVALID_OUTPUT_RETRIES;
                run.journal.record(
                    "model.invalid_output",
                    json!({"tags":tags,"attempt":invalid_outputs,"retry":retry}),
                )?;
                ensure!(
                    retry,
                    PolicyFailure("malformed model output exhausted 3 retries")
                );
                // Keep rejected output out of history and never execute it.
                // Each resample consumes a step and token usage. The next loop
                // also honors budget reminders/finalization if a threshold was crossed.
                continue;
            }
            result => result?,
        };
        invalid_outputs = 0;
        if response.finish_reason == FinishReason::Length {
            length_stops += 1;
            let retry = length_stops <= MAX_LENGTH_RETRIES;
            run.journal.record(
                "model.length",
                json!({"tags":tags,"attempt":length_stops,"retry":retry}),
            )?;
            ensure!(retry, PolicyFailure("model response ended with length"));
            trajectory.append(&[json!({"role":"user","content":LENGTH_NOTICE})])?;
            conversation.push_user(LENGTH_NOTICE.to_owned());
            continue;
        }
        length_stops = 0;
        let message = response.message;
        ensure!(
            !final_answer
                || (response.finish_reason != FinishReason::ToolCalls
                    && message.tool_calls.is_empty()),
            PolicyFailure("step-budget final answer returned a tool call")
        );
        if message.tool_calls.is_empty() && message.text().trim().is_empty() {
            empty_responses += 1;
            let retry = empty_responses <= MAX_EMPTY_RESPONSE_RETRIES;
            run.journal.record(
                "model.empty",
                json!({"tags":tags,"attempt":empty_responses,"retry":retry}),
            )?;
            ensure!(
                retry,
                UpstreamFailure("empty_model_response: no text or tool calls")
            );
            continue;
        }
        empty_responses = 0;
        trajectory.append(&[json!(Message::Assistant(message.clone()))])?;
        if final_answer {
            run.journal
                .record("budget.final_answer", json!({"tags":tags}))?;
        }
        conversation.push_assistant(message.clone());
        if let Some(tokens) = response.usage.prompt_tokens.filter(|tokens| *tokens > 0) {
            previous = Some(PromptUsage {
                message_count: conversation.messages().len(),
                tokens: tokens.saturating_add(response.usage.completion_tokens.unwrap_or(0)),
            });
        }
        let calls = &message.tool_calls;
        for call in calls {
            let id = &call.id;
            let name = &call.function.name;
            let cell = matches!(name.as_str(), "exec" | "exec_wait");
            if cell {
                run.notify(peer_id, Activity::Tool(name));
            }
            let mut live = (cell && run.live).then(|| {
                let args = serde_json::from_str(&call.function.arguments).unwrap_or_default();
                run.watch_tool(peer_id, name, &args)
            });
            run.journal
                .record("tool.started", json!({"tags":tags,"call":call}))?;
            let started = Instant::now();
            let result = dispatcher.call(call, &tags, &mut trajectory).await?;
            if let Some(mut guard) = live.take() {
                guard.failed = result.is_error;
            }
            run.journal.record(
                "tool.completed",
                json!({"tags":tags,"id":id,"name":name,"result":result.content.text,"is_error":result.is_error,"duration_ms":started.elapsed().as_millis()}),
            )?;
            let observation = ToolMessage {
                tool_call_id: id.to_owned(),
                content: result.content,
                is_error: result.is_error,
            };
            trajectory.append(&[json!({
                "role":"tool", "tool_call_id":observation.tool_call_id,
                "content":observation.content, "is_error":observation.is_error,
            })])?;
            conversation.push_tool_result(observation);
        }
        // A response without tool calls is final. Commands still running in the
        // background do not delay or reopen it; they are killed with the peer's shell.
        if calls.is_empty() {
            return Ok((
                Message::Assistant(message),
                PeerHistory {
                    conversation,
                    previous,
                },
            ));
        }
        for notification in dispatcher.notifications() {
            trajectory.append(&[json!({"role":"user","content":notification})])?;
            conversation.push_user(notification);
        }
    }
}

#[derive(Clone)]
struct PromptUsage {
    message_count: usize,
    tokens: u64,
}

fn estimated_tokens(messages: &[Message]) -> u64 {
    let mut bytes = 0;
    for message in messages {
        bytes += match message {
            Message::Assistant(message) => message.text_bytes() as u64,
            Message::User { content } => content
                .iter()
                .map(|block| match block {
                    UserBlock::Text(text) => text.len() as u64,
                    UserBlock::ToolResult(result) => {
                        result.content.text.len() as u64
                            + result.content.images.len() as u64 * 2048 * 4
                    }
                })
                .sum(),
        };
    }
    // Estimate UTF-8 content bytes / 4, with 2048 tokens per media block.
    bytes / 4
}

fn estimate_prompt(conversation: &Conversation, previous: Option<&PromptUsage>) -> u64 {
    let messages = conversation.messages();
    match previous {
        Some(previous) => previous
            .tokens
            .saturating_add(estimated_tokens(&messages[previous.message_count..])),
        None => conversation.system().len() as u64 / 4 + estimated_tokens(messages),
    }
}

fn summary_tail_start(messages: &[Message]) -> usize {
    let budget = MAX_PRESERVED_TAIL_TOKENS.min(estimated_tokens(messages) / 5);
    let mut tokens = 0;
    let mut split = messages.len();
    for index in (1..messages.len()).rev() {
        tokens += estimated_tokens(&messages[index..index + 1]);
        if tokens > budget {
            break;
        }
        // Start at the assistant so its tool calls and all results stay together.
        if matches!(messages[index], Message::Assistant(_)) {
            split = index;
        }
    }
    split
}

async fn model_call(
    run: &Run,
    model: &Model,
    peer_id: &str,
    tags: &Value,
    request: &ModelRequest,
) -> Result<Completion> {
    // Conversation history lives once in the peer's segment file. Keep only
    // sampling, tools, and request identity in the diagnostic event stream.
    let mut envelope = request.clone();
    envelope
        .as_object_mut()
        .context("request must be an object")?
        .remove("messages");
    run.journal
        .record("model.request", json!({"tags":tags,"request":envelope}))?;
    model
        .call(
            request,
            |delta| run.notify(peer_id, Activity::Preview(delta)),
            |attempt, delay, error| {
                // A rate-limit wait is logged but not shown.
                if error != "429" {
                    run.notify(peer_id, Activity::Retry(delay));
                }
                run.journal.record(
                    "model.retry",
                    json!({"tags":tags,"attempt":attempt,"delay_seconds":delay.as_secs_f64(),"error":error}),
                )
            },
            |usage| {
                run.usage.lock().unwrap().record(usage);
                run.notify(peer_id, Activity::Response(usage));
                run.journal
                    .record("model.response", json!({"tags":tags,"usage":usage}))
            },
        )
        .await
}

async fn interrupted() -> Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => result?, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
