//! One peer session per process; JavaScript cells run on isolated engine threads.
use crate::{
    Content, FunctionCall, FunctionDefinition, Outcome, Status, engine,
    protocol::{self, Event, MAX_CELLS, MAX_OUTPUT, MAX_SOURCE, Request, VERSION},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};

pub(crate) enum CellEvent {
    Call(FunctionCall),
    Output {
        cell_id: String,
        content: Content,
    },
    Done {
        cell_id: String,
        error: Option<String>,
    },
}
pub(crate) struct Resolution {
    pub invocation_id: String,
    pub result: Result<Value, String>,
}
struct Observation {
    id: u64,
    deadline: Instant,
}
struct Cell {
    execution_id: String,
    cancel: Arc<AtomicBool>,
    replies: std::sync::mpsc::Sender<Resolution>,
    thread: Option<std::thread::JoinHandle<()>>,
    observation: Option<Observation>,
    output: Vec<Content>,
    output_bytes: usize,
    done: bool,
    terminated: bool,
    error: Option<String>,
}
impl Drop for Cell {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub async fn run_daemon() -> Result<()> {
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let Some(Request::Open { version, functions }) = protocol::read(&mut stdin).await? else {
        anyhow::bail!("expected Code Mode handshake");
    };
    ensure!(version == VERSION, "unsupported Code Mode protocol version");
    validate_catalog(&functions)?;
    protocol::write(&mut stdout, &Event::Ready { version: VERSION }).await?;
    let functions = Arc::new(functions);
    let (requests, mut incoming) = mpsc::channel(16);
    let reader = tokio::spawn(async move {
        loop {
            let request = protocol::read::<Request>(&mut stdin).await;
            let done = !matches!(request, Ok(Some(_)));
            if requests.send(request).await.is_err() || done {
                break;
            }
        }
    });
    let (events, mut cells_events) = mpsc::channel(128);
    let mut cells = HashMap::<String, Cell>::new();
    let mut pending = HashMap::<String, String>::new();
    let mut sequence = 0u64;
    let result: Result<()> = async { loop {
        let deadline = cells.values().filter_map(|c| c.observation.as_ref().map(|o| o.deadline)).min().unwrap_or_else(|| Instant::now() + Duration::from_secs(86400));
        tokio::select! {
            request = incoming.recv() => {
                let Some(request) = request.context("daemon reader stopped")?? else { break Ok(()); };
                match request {
                    Request::Execute { id, execution_id, source, yield_ms } => {
                        let rejected = if cells.len() >= MAX_CELLS { Some("too many live exec cells") }
                            else if source.len() > MAX_SOURCE || yield_ms > 30_000 { Some("Code Mode input/limits out of bounds") }
                            else if cells.values().any(|c| c.execution_id == execution_id) { Some("duplicate execution ID") }
                            else { None };
                        if let Some(error) = rejected {
                            protocol::write(&mut stdout, &Event::Closed { execution_id, cell_id: String::new() }).await?;
                            protocol::write(&mut stdout, &Event::Outcome { id, result: Err(error.into()) }).await?;
                            continue;
                        }
                        sequence += 1;
                        let cell_id = sequence.to_string();
                        let cancel = Arc::new(AtomicBool::new(false));
                        let (replies, receive) = std::sync::mpsc::channel();
                        let thread = engine::spawn(engine::Input {
                            cell_id: cell_id.clone(), execution_id: execution_id.clone(), source,
                            functions: functions.clone(), cancel: cancel.clone(),
                            events: events.clone(), replies: receive,
                        })?;
                        cells.insert(cell_id, Cell {
                            execution_id, cancel, replies, thread: Some(thread), observation: Some(Observation { id, deadline: Instant::now() + Duration::from_millis(yield_ms) }),
                            output: Vec::new(), output_bytes: 0, done: false, terminated: false, error: None,
                        });
                    }
                    Request::Wait { id, cell_id, yield_ms, terminate } => {
                        if let Some(cell) = cells.get_mut(&cell_id) {
                            if yield_ms > 30_000 || cell.observation.is_some() {
                                protocol::write(&mut stdout, &Event::Outcome { id, result: Err("invalid or overlapping wait".into()) }).await?;
                                continue;
                            }
                            // Cancelling discards uncollected output even after the cell finished.
                            if terminate {
                                cell.terminated = true;
                                cell.cancel.store(true, Ordering::Relaxed);
                            }
                            cell.observation = Some(Observation { id, deadline: Instant::now() + Duration::from_millis(if terminate { 30_000 } else { yield_ms }) });
                        } else {
                            protocol::write(&mut stdout, &Event::Outcome { id, result: Err("unknown or completed cell".into()) }).await?;
                        }
                    }
                    Request::Resolve { invocation_id, result } => {
                        if let Some(cell_id) = pending.remove(&invocation_id)
                            && let Some(cell) = cells.get(&cell_id) {
                            let _ = cell.replies.send(Resolution { invocation_id, result });
                        }
                    }
                    Request::Open { .. } => anyhow::bail!("duplicate handshake"),
                }
            }
            event = cells_events.recv() => {
                match event.context("cell events closed")? {
                    CellEvent::Call(call) => {
                        if let Some(cell) = cells.get(&call.cell_id) && !cell.done && !cell.terminated {
                            pending.insert(call.invocation_id.clone(), call.cell_id.clone());
                            protocol::write(&mut stdout, &Event::Call(call)).await?;
                        }
                    }
                    CellEvent::Output { cell_id, content } => {
                        if let Some(cell) = cells.get_mut(&cell_id) && !cell.done {
                            let size = match &content { Content::Text { text } => serde_json::to_vec(text)?.len(), Content::Image { image_url } => image_url.encoded_len() };
                            if cell.output_bytes + size > MAX_OUTPUT {
                                cell.error = Some("cell output exceeds 16 MiB".into());
                                cell.cancel.store(true, Ordering::Relaxed);
                            } else {
                                cell.output_bytes += size;
                                cell.output.push(content);
                            }
                        }
                    }
                    CellEvent::Done { cell_id, error } => {
                        if let Some(cell) = cells.get_mut(&cell_id) {
                            cell.done = true;
                            if cell.error.is_none() && !cell.terminated { cell.error = error; }
                            pending.retain(|_, id| id != &cell_id);
                            if let Some(thread) = cell.thread.take() { let _ = thread.join(); }
                            protocol::write(&mut stdout, &Event::Closed { execution_id: cell.execution_id.clone(), cell_id }).await?;
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {},
        }
        let ready: Vec<_> = cells.iter().filter(|(_, cell)| cell.observation.as_ref().is_some_and(|o| cell.done || o.deadline <= Instant::now())).map(|(id, _)| id.clone()).collect();
        for cell_id in ready {
            let cell = cells.get_mut(&cell_id).unwrap();
            let observation = cell.observation.take().unwrap();
            let status = if !cell.done { Status::Yielded } else if cell.terminated { Status::Terminated } else { Status::Completed };
            let outcome = Outcome { cell_id: cell_id.clone(), content: std::mem::take(&mut cell.output), status, error: cell.error.clone() };
            cell.output_bytes = 0;
            let done = cell.done;
            protocol::write(&mut stdout, &Event::Outcome { id: observation.id, result: Ok(outcome) }).await?;
            if done { cells.remove(&cell_id); }
        }
    }}.await;
    reader.abort();
    // Closing the receiver wakes cells blocked while publishing bounded output.
    cells_events.close();
    drop(cells_events);
    for cell in cells.values() {
        cell.cancel.store(true, Ordering::Relaxed);
    }
    for mut cell in cells.into_values() {
        if let Some(thread) = cell.thread.take() {
            let _ = thread.join();
        }
    }
    result
}

fn validate_catalog(functions: &[FunctionDefinition]) -> Result<()> {
    let mut names = HashSet::new();
    for function in functions {
        ensure!(
            !function.name.is_empty()
                && function.name.len() <= 256
                && function
                    .name
                    .bytes()
                    .enumerate()
                    .all(|(i, c)| c.is_ascii_alphabetic()
                        || c == b'_'
                        || (i > 0 && c.is_ascii_digit())),
            "invalid JavaScript function identifier"
        );
        ensure!(
            names.insert(&function.name),
            "duplicate function identifier"
        );
    }
    Ok(())
}
