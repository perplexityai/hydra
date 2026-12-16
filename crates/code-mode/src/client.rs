use crate::protocol::{self, Event, MAX_ARGUMENTS, MAX_FRAME, MAX_SOURCE, Request, VERSION};
use crate::{FunctionCall, FunctionDefinition, Outcome};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    path::Path,
    pin::Pin,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Child,
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinHandle, JoinSet},
};

pub type FunctionFuture<'a> = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;
/// Handles calls from JavaScript; implementations own authentication and side effects.
pub trait FunctionHandler: Send + Sync + 'static {
    fn call(&self, call: FunctionCall) -> FunctionFuture<'_>;
    fn closed(&self, _execution_id: &str) {}
}

#[derive(Debug)]
pub struct Rejected(pub String);
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Rejected {}

type Reply = oneshot::Sender<Result<Outcome, String>>;
struct Command {
    request: Request,
    reply: Reply,
}

pub struct Session {
    commands: mpsc::Sender<Command>,
    stop: watch::Sender<bool>,
    driver: Option<JoinHandle<Result<()>>>,
    sequence: u64,
}

impl Session {
    pub async fn start(
        binary: &Path,
        functions: Vec<FunctionDefinition>,
        handler: Arc<dyn FunctionHandler>,
    ) -> Result<Self> {
        let mut child = tokio::process::Command::new(binary)
            .arg("--code-mode-daemon")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("starting Hydra Code Mode daemon")?;
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        let allowlist: HashSet<_> = functions
            .iter()
            .map(|function| function.name.clone())
            .collect();
        let opened = tokio::time::timeout(Duration::from_secs(10), async {
            protocol::write(
                &mut input,
                &Request::Open {
                    version: VERSION,
                    functions,
                },
            )
            .await?;
            ensure!(
                matches!(
                    protocol::read::<Event>(&mut output).await?,
                    Some(Event::Ready { version: VERSION })
                ),
                "incompatible Code Mode daemon"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if !matches!(opened, Ok(Ok(()))) {
            let _ = child.kill().await;
            bail!("Code Mode startup failed: {opened:?}");
        }
        let (commands, incoming) = mpsc::channel(16);
        let (stop, stopping) = watch::channel(false);
        let driver = tokio::spawn(drive(
            child, input, output, incoming, stopping, allowlist, handler,
        ));
        Ok(Self {
            commands,
            stop,
            driver: Some(driver),
            sequence: 0,
        })
    }

    pub async fn execute(
        &mut self,
        execution_id: String,
        source: String,
        yield_ms: u64,
    ) -> Result<Outcome> {
        ensure!(source.len() <= MAX_SOURCE, "JavaScript exceeds 1 MiB");
        ensure!(yield_ms <= 30_000, "invalid Code Mode limits");
        self.sequence += 1;
        self.request(Request::Execute {
            id: self.sequence,
            execution_id,
            source,
            yield_ms,
        })
        .await
    }

    pub async fn wait(
        &mut self,
        cell_id: String,
        yield_ms: u64,
        terminate: bool,
    ) -> Result<Outcome> {
        ensure!(yield_ms <= 30_000, "yield_time_ms exceeds 30000");
        self.sequence += 1;
        self.request(Request::Wait {
            id: self.sequence,
            cell_id,
            yield_ms,
            terminate,
        })
        .await
    }

    async fn request(&self, request: Request) -> Result<Outcome> {
        let (reply, receive) = oneshot::channel();
        self.commands
            .send(Command { request, reply })
            .await
            .context("Code Mode daemon stopped")?;
        let response = tokio::time::timeout(Duration::from_secs(40), receive)
            .await
            .context("Code Mode observation timed out")?
            .context("Code Mode daemon disconnected")?;
        response.map_err(|message| Rejected(message).into())
    }

    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        if let Some(mut driver) = self.driver.take() {
            // A driver that fails to stop must not hold the run open; aborting it kills the daemon.
            if tokio::time::timeout(Duration::from_secs(10), &mut driver)
                .await
                .is_err()
            {
                driver.abort();
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

async fn drive(
    mut child: Child,
    mut input: tokio::process::ChildStdin,
    mut output: tokio::process::ChildStdout,
    mut commands: mpsc::Receiver<Command>,
    mut stop: watch::Receiver<bool>,
    allowlist: HashSet<String>,
    handler: Arc<dyn FunctionHandler>,
) -> Result<()> {
    // A dedicated reader makes partial frames safe across select! cancellation.
    let (events, mut incoming) = mpsc::channel(16);
    let reader = tokio::spawn(async move {
        loop {
            let result = protocol::read::<Event>(&mut output).await;
            let done = !matches!(result, Ok(Some(_)));
            if events.send(result).await.is_err() || done {
                break;
            }
        }
    });
    // A dedicated writer keeps the driver reading while a frame waits on a full pipe. The
    // daemon also writes inline, so writing here can leave each side waiting for the other.
    let (frames, mut next) = mpsc::channel::<Request>(1);
    let mut writer = tokio::spawn(async move {
        while let Some(request) = next.recv().await {
            protocol::write(&mut input, &request).await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    // Frames wait here until the writer is free, so an observation goes ahead of results and
    // the results of a closed execution are dropped, as when the driver wrote them itself.
    let mut observations = VecDeque::<Request>::new();
    let mut results = VecDeque::<(String, Request)>::new();
    let mut replies = HashMap::<u64, Reply>::new();
    let mut executions = HashMap::<String, HashMap<String, AbortHandle>>::new();
    let mut tasks = JoinSet::new();
    let result: Result<()> = async { loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break Ok(()),
            event = incoming.recv() => {
                match event.context("Code Mode reader stopped")??.context("Code Mode daemon exited")? {
                    Event::Call(call) => {
                        ensure!(allowlist.contains(&call.name), "function not allowed");
                        ensure!(serde_json::to_vec(&call.arguments)?.len() <= MAX_ARGUMENTS, "function arguments exceed 20 MiB");
                        let calls = executions.get_mut(&call.execution_id).context("unknown callback execution")?;
                        ensure!(!calls.contains_key(&call.invocation_id), "duplicate callback");
                        let execution = call.execution_id.clone();
                        let invocation = call.invocation_id.clone();
                        let handler = handler.clone();
                        let key = invocation.clone();
                        let abort = tasks.spawn(async move {
                            let result = handler.call(call).await.map_err(|e| format!("{e:#}"));
                            (execution, invocation, result)
                        });
                        calls.insert(key, abort);
                    }
                    Event::Closed { execution_id, .. } => {
                        if let Some(calls) = executions.remove(&execution_id) {
                            for task in calls.into_values() { task.abort(); }
                        }
                        results.retain(|(execution, _)| *execution != execution_id);
                        handler.closed(&execution_id);
                    }
                    Event::Outcome { id, result } => {
                        let reply = replies.remove(&id).context("unknown observation")?;
                        let _ = reply.send(result);
                    }
                    Event::Ready { .. } => bail!("unexpected daemon handshake"),
                }
            }
            command = commands.recv() => {
                let Some(Command { request, reply }) = command else { break Ok(()); };
                let id = match &request {
                    Request::Execute { id, execution_id, .. } => {
                        ensure!(!executions.contains_key(execution_id), "duplicate execution ID");
                        executions.insert(execution_id.clone(), HashMap::new());
                        *id
                    }
                    Request::Wait { id, .. } => *id,
                    _ => unreachable!(),
                };
                replies.insert(id, reply);
                observations.push_back(request);
            }
            // Ahead of finished tasks, so the writer is not idle while large results are sized.
            Ok(slot) = frames.reserve(), if !observations.is_empty() || !results.is_empty() => {
                if let Some(request) = observations.pop_front().or_else(|| results.pop_front().map(|(_, request)| request)) {
                    slot.send(request);
                }
            }
            done = tasks.join_next(), if !tasks.is_empty() => {
                match done.unwrap() {
                    Ok((execution, invocation_id, result)) => {
                        if let Some(calls) = executions.get_mut(&execution) {
                            calls.remove(&invocation_id);
                            let mut request = Request::Resolve { invocation_id, result };
                            if serde_json::to_vec(&request)?.len() > MAX_FRAME && let Request::Resolve { result, .. } = &mut request {
                                *result = Err("function result exceeds 24 MiB".into());
                            }
                            results.push_back((execution, request));
                        }
                    }
                    Err(error) if error.is_cancelled() => {},
                    Err(error) => return Err(error.into()),
                }
            }
            written = &mut writer => {
                written.context("Code Mode writer stopped")??;
                bail!("Code Mode writer stopped");
            }
        }
    }}.await;
    reader.abort();
    writer.abort();
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    for execution in executions.keys() {
        handler.closed(execution);
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}
