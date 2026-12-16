//! One QuickJS runtime per cell. No engine values cross thread boundaries.
use crate::{
    Content, FunctionCall, FunctionDefinition,
    daemon::{CellEvent, Resolution},
    protocol::{MAX_ARGUMENTS, MAX_OUTPUT},
};
use anyhow::{Context as _, Result, bail, ensure};
use rquickjs::{
    Context, Ctx, Exception, Function, Runtime, Value as JsValue, promise::PromiseState,
};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc::Sender;

const HEAP_BYTES: usize = 128 * 1024 * 1024;
const EXECUTION_TIME: Duration = Duration::from_secs(30);

pub(crate) struct Input {
    pub cell_id: String,
    pub execution_id: String,
    pub source: String,
    pub functions: Arc<Vec<FunctionDefinition>>,
    pub cancel: Arc<AtomicBool>,
    pub events: Sender<CellEvent>,
    pub replies: Receiver<Resolution>,
}

pub(crate) fn spawn(input: Input) -> Result<std::thread::JoinHandle<()>> {
    Ok(std::thread::Builder::new()
        .name("hydra-js-cell".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&input)));
            let error = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(_) => Some("JavaScript engine thread failed".into()),
            };
            let _ = input.events.blocking_send(CellEvent::Done {
                cell_id: input.cell_id,
                error,
            });
        })?)
}

#[derive(Default)]
struct Local {
    timers: HashMap<String, Instant>,
    output_bytes: usize,
    output_items: usize,
}

fn run(input: &Input) -> Result<()> {
    let runtime = Runtime::new()?;
    runtime.set_memory_limit(HEAP_BYTES);
    runtime.set_max_stack_size(256 * 1024);
    let started = Rc::new(Cell::new(Instant::now()));
    let spent = Rc::new(Cell::new(Duration::ZERO));
    let interrupt_start = started.clone();
    let interrupt_spent = spent.clone();
    let cancel = input.cancel.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        cancel.load(Ordering::Relaxed)
            || interrupt_spent.get() + interrupt_start.get().elapsed() > EXECUTION_TIME
    })));
    let context = Context::full(&runtime)?;
    context.with(|ctx| -> Result<()> {
        let local = Rc::new(RefCell::new(Local::default()));
        let bridge_state = local.clone();
        let functions = input.functions.clone();
        let events = input.events.clone();
        let cell_id = input.cell_id.clone();
        let execution_id = input.execution_id.clone();
        let bridge = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, kind: String, payload: String| -> rquickjs::Result<String> {
                bridge_call(
                    &kind,
                    payload,
                    &mut bridge_state.borrow_mut(),
                    &functions,
                    &events,
                    &cell_id,
                    &execution_id,
                )
                .map_err(|error| Exception::throw_message(&ctx, &error.to_string()))
            },
        )?;
        let factory: Function = ctx
            .eval(include_str!("surface.js"))
            .map_err(|e| script_error(&ctx, e))?;
        let catalog = ctx.json_parse(serde_json::to_vec(input.functions.as_ref())?)?;
        let settle: Function = factory
            .call((bridge, catalog))
            .map_err(|e| script_error(&ctx, e))?;
        started.set(Instant::now());
        // A cell is a module: `this` is undefined and imports cannot load.
        let promise = rquickjs::Module::evaluate(ctx.clone(), "cell", input.source.as_bytes())
            .map_err(|e| script_error(&ctx, e))?;
        spent.set(spent.get() + started.get().elapsed());
        loop {
            ensure!(!input.cancel.load(Ordering::Relaxed), "cell interrupted");
            ensure!(
                spent.get() < EXECUTION_TIME,
                "cell exceeded 30 seconds of JavaScript execution"
            );
            if promise.state() != PromiseState::Pending {
                promise
                    .result::<JsValue>()
                    .context("missing JavaScript result")?
                    .map_err(|e| script_error(&ctx, e))?;
                return Ok(());
            }
            // Bound each batch so cancellation and replies cannot be starved by microtasks.
            let mut jobs_remain = false;
            for _ in 0..64 {
                started.set(Instant::now());
                let worked = ctx.execute_pending_job();
                jobs_remain = worked;
                spent.set(spent.get() + started.get().elapsed());
                if !worked
                    || promise.state() != PromiseState::Pending
                    || input.cancel.load(Ordering::Relaxed)
                    || spent.get() >= EXECUTION_TIME
                {
                    break;
                }
            }
            if promise.state() != PromiseState::Pending {
                continue;
            }
            let due: Vec<_> = local
                .borrow()
                .timers
                .iter()
                .filter(|(_, deadline)| **deadline <= Instant::now())
                .map(|(id, _)| id.clone())
                .collect();
            for id in due {
                local.borrow_mut().timers.remove(&id);
                started.set(Instant::now());
                settle
                    .call::<_, ()>(("timer", id, "", false))
                    .map_err(|e| script_error(&ctx, e))?;
                spent.set(spent.get() + started.get().elapsed());
            }
            let wait = if jobs_remain {
                Duration::ZERO
            } else {
                local
                    .borrow()
                    .timers
                    .values()
                    .map(|d| d.saturating_duration_since(Instant::now()))
                    .min()
                    .unwrap_or(Duration::from_millis(10))
                    .min(Duration::from_millis(10))
            };
            match input.replies.recv_timeout(wait) {
                Ok(reply) => {
                    let (payload, failed) = match reply.result {
                        Ok(v) => (serde_json::to_string(&v)?, false),
                        Err(e) => (e, true),
                    };
                    started.set(Instant::now());
                    settle
                        .call::<_, ()>(("tool", reply.invocation_id, payload, failed))
                        .map_err(|e| script_error(&ctx, e))?;
                    spent.set(spent.get() + started.get().elapsed());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("function channel closed")
                }
            }
        }
    })
}

fn script_error(ctx: &Ctx<'_>, error: rquickjs::Error) -> anyhow::Error {
    if error.is_exception() {
        let value = ctx.catch();
        if let Some(exception) = value.as_exception() {
            let name = exception
                .get::<_, String>("name")
                .unwrap_or_else(|_| "Error".into());
            let mut message = format!("{name}: {}", exception.message().unwrap_or_default());
            if let Some(stack) = exception.stack() {
                message.push('\n');
                message.push_str(&stack);
            }
            return anyhow::anyhow!(message);
        }
        if let Some(value) = value.as_string().and_then(|s| s.to_string().ok()) {
            return anyhow::anyhow!(value);
        }
    }
    anyhow::anyhow!("JavaScript execution failed: {error}")
}

#[allow(clippy::too_many_arguments)]
fn bridge_call(
    kind: &str,
    payload: String,
    local: &mut Local,
    functions: &[FunctionDefinition],
    events: &Sender<CellEvent>,
    cell_id: &str,
    execution_id: &str,
) -> Result<String> {
    match kind {
        "call" => {
            ensure!(
                payload.len() <= MAX_ARGUMENTS,
                "function arguments exceed 20 MiB"
            );
            let input: Value = serde_json::from_str(&payload)?;
            let name = input["name"].as_str().context("missing function name")?;
            ensure!(
                functions.iter().any(|function| function.name == name),
                "unknown function"
            );
            let invocation_id = uuid::Uuid::new_v4().to_string();
            events.blocking_send(CellEvent::Call(FunctionCall {
                execution_id: execution_id.into(),
                cell_id: cell_id.into(),
                invocation_id: invocation_id.clone(),
                name: name.into(),
                arguments: input["arguments"].clone(),
            }))?;
            return Ok(invocation_id);
        }
        "text" | "image" => {
            let size = serde_json::to_vec(&payload)?.len();
            ensure!(
                local.output_bytes + size <= MAX_OUTPUT && local.output_items < 4096,
                "cell output limit exceeded"
            );
            let content = if kind == "text" {
                Content::Text { text: payload }
            } else {
                Content::Image {
                    image_url: payload.try_into()?,
                }
            };
            local.output_bytes += size;
            local.output_items += 1;
            events.blocking_send(CellEvent::Output {
                cell_id: cell_id.into(),
                content,
            })?;
        }
        "timer" => {
            let input: Value = serde_json::from_str(&payload)?;
            let id = input["id"].as_str().context("invalid timer")?;
            let delay = input["delay"]
                .as_f64()
                .context("timer delay must be a number")?;
            ensure!(
                delay.is_finite()
                    && (0.0..=86_400_000.0).contains(&delay)
                    && local.timers.len() < 128,
                "timer limit exceeded"
            );
            local.timers.insert(
                id.into(),
                Instant::now() + Duration::from_millis(delay as u64),
            );
        }
        "clear_timer" => {
            local.timers.remove(&payload);
        }
        _ => bail!("unknown JavaScript bridge operation"),
    }
    Ok(String::new())
}
