//! Boundary tests use the real child daemon and interpreter. Only callbacks are fixtures.
use anyhow::Result;
use hydra_code_mode_daemon::{
    Content, FunctionCall, FunctionDefinition, FunctionFuture, FunctionHandler, Outcome, Session,
    Status,
};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Barrier;

struct Handler {
    barrier: Barrier,
    calls: Mutex<Vec<String>>,
}
impl FunctionHandler for Handler {
    fn call(&self, call: FunctionCall) -> FunctionFuture<'_> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(call.invocation_id);
            if call.name == "pair" {
                self.barrier.wait().await;
            }
            if call.name == "fail" {
                anyhow::bail!("fixture function failure");
            }
            Ok(call.arguments)
        })
    }
}
async fn session() -> (Session, Arc<Handler>) {
    let handler = Arc::new(Handler {
        barrier: Barrier::new(2),
        calls: Mutex::new(Vec::new()),
    });
    let functions = ["pair", "echo", "fail"]
        .into_iter()
        .map(|name| FunctionDefinition {
            name: name.into(),
            description: name.into(),
            input_schema: json!({"type":"object"}),
            output_schema: serde_json::Value::Null,
            deferred: false,
        })
        .collect();
    let session = Session::start(
        Path::new(env!("CARGO_BIN_EXE_hydra-code-mode-daemon")),
        functions,
        handler.clone(),
    )
    .await
    .unwrap();
    (session, handler)
}
async fn execute(session: &mut Session, id: &str, code: &str) -> Outcome {
    tokio::time::timeout(
        Duration::from_secs(5),
        session.execute(id.into(), code.into(), 1000),
    )
    .await
    .unwrap()
    .unwrap()
}
fn texts(outcome: &Outcome) -> Vec<String> {
    outcome
        .content
        .iter()
        .filter_map(|item| match item {
            Content::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// Invariant: callbacks execute concurrently and remain correlated with their JS promises;
// rejection is catchable, and operation IDs cannot collide across peer processes/restarts.
#[tokio::test]
async fn concurrent_callbacks_keep_results_and_failures_bound_to_their_calls() -> Result<()> {
    let (mut first, handler) = session().await;
    let result = execute(&mut first, "parallel", "text(await Promise.all([tools.pair({n:1}), tools.pair({n:2})])); try { await tools.fail({}); } catch(e) { text(e.message); }").await;
    assert_eq!(result.status, Status::Completed);
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(
        texts(&result),
        ["[{\"n\":1},{\"n\":2}]", "fixture function failure"]
    );
    let (mut second, other) = session().await;
    execute(&mut second, "another", "text(await tools.echo({ok:true}));").await;
    assert!(
        !handler
            .calls
            .lock()
            .unwrap()
            .contains(&other.calls.lock().unwrap()[0])
    );
    first.shutdown().await;
    second.shutdown().await;
    Ok(())
}

// Invariant: no state crosses cells, and scripts have no direct
// filesystem/network/process authority.
#[tokio::test]
async fn cell_globals_are_fresh_and_scripts_have_no_ambient_authority() {
    let (mut session, _) = session().await;
    let result = execute(&mut session, "write", "globalThis.leaked = 42; text([typeof process, typeof fetch, typeof Buffer]); try { require('fs'); } catch (e) { text(e.message); }").await;
    assert_eq!(
        texts(&result),
        [
            "[\"undefined\",\"undefined\",\"undefined\"]",
            "Code Mode scripts cannot load modules"
        ]
    );
    let result = execute(&mut session, "read", "text(typeof leaked);").await;
    assert_eq!(texts(&result), ["undefined"]);
    session.shutdown().await;
}

// Invariant: incremental observations never replay output, timers do not block other
// cells, and a CPU-bound script remains interruptible without poisoning the session.
#[tokio::test]
async fn yielding_and_cpu_cancellation_preserve_session_usability() {
    let (mut session, _) = session().await;
    let start = session
        .execute(
            "timer".into(),
            "text('before'); await new Promise(r => setTimeout(r, 150)); text('after');".into(),
            0,
        )
        .await
        .unwrap();
    assert_eq!(start.status, Status::Yielded);
    let mut outputs = texts(&start);
    let done = session.wait(start.cell_id, 1000, false).await.unwrap();
    outputs.extend(texts(&done));
    assert_eq!(outputs, ["before", "after"]);
    assert_eq!(done.status, Status::Completed);
    assert!(session.wait(done.cell_id, 0, false).await.is_err());
    let spin = session
        .execute("spin".into(), "while (true) {}".into(), 0)
        .await
        .unwrap();
    let parallel = execute(&mut session, "healthy", "text(6 * 7)").await;
    assert_eq!(texts(&parallel), ["42"]);
    let terminated =
        tokio::time::timeout(Duration::from_secs(2), session.wait(spin.cell_id, 0, true))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(terminated.status, Status::Terminated);
    assert_eq!(
        texts(&execute(&mut session, "after", "text('alive')").await),
        ["alive"]
    );
    session.shutdown().await;
}

// Invariant: malformed image inputs, script errors, and oversized output are
// rejected at the JS boundary without corrupting the transport or a later cell.
#[tokio::test]
async fn failures_and_limits_leave_the_session_usable() {
    let (mut session, _) = session().await;
    for (id, code) in [
        ("syntax", "const ="),
        ("unknown", "await tools.not_registered({})"),
        ("path", "image('/workspace/picture.png')"),
        ("image-base64", "image('data:image/png;base64,%%%')"),
        ("image-type", "image('data:text/plain;base64,aGVsbG8=')"),
        ("image-empty", "image('data:image/png;base64,')"),
        ("output", "text('x'.repeat(17*1024*1024))"),
        ("heap", "new ArrayBuffer(200*1024*1024)"),
    ] {
        let result = execute(&mut session, id, code).await;
        assert_eq!(result.status, Status::Completed);
        assert!(result.error.is_some(), "{id}: {result:?}");
    }
    let result = execute(
        &mut session,
        "recovery",
        "text(await tools.echo({ok:true}));",
    )
    .await;
    assert_eq!(texts(&result), ["{\"ok\":true}"]);
    session.shutdown().await;
}

// Invariant: EOF interrupts active JavaScript, and an oversized length prefix is
// rejected before allocating its advertised body; neither failure strands a process.
#[tokio::test]
async fn pipe_eof_and_oversized_frames_stop_the_daemon() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    for oversized in [false, true] {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_hydra-code-mode-daemon"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        if oversized {
            input.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        } else {
            for frame in [
                json!({"type":"open","version":1,"tools":[]}),
                json!({"type":"execute","id":1,"execution_id":"cpu","source":"while(true) {}","yield_ms":0}),
            ] {
                let body = serde_json::to_vec(&frame).unwrap();
                input
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .await
                    .unwrap();
                input.write_all(&body).await.unwrap();
            }
            // The child may already be evaluating; EOF must work in either ordering.
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(input);
        }
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.success(), !oversized);
    }
}
