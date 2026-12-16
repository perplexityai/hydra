//! Exercise the installed interface and real subprocesses. No cloud access.
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, Uri},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    fs,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, UnixListener},
    process::Command,
};

#[derive(Debug)]
struct Request {
    path: String,
    auth: Option<String>,
    body: Value,
}
struct Run {
    dir: TempDir,
    output: Output,
    requests: Vec<Request>,
}
impl Run {
    fn file(&self, path: &str) -> String {
        fs::read_to_string(self.dir.path().join("logs").join(path)).unwrap()
    }
    fn usage(&self) -> Value {
        serde_json::from_str(&self.file("usage.json")).unwrap()
    }
    fn check(&self, answer: &str) {
        assert!(
            self.output.status.success(),
            "{}",
            String::from_utf8_lossy(&self.output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&self.output.stdout).trim(), answer);
        assert_eq!(self.file("final_response.txt"), answer);
    }
}
fn function(id: &str, name: &str, args: Value) -> Value {
    json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})
}
fn turn(calls: Vec<Value>) -> Value {
    json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":calls,"content":null}}],
        "usage":{"prompt_tokens":30,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":5}}})
}
fn tool(name: &str, args: Value) -> Value {
    turn(vec![function("call_1", name, args)])
}
fn answer(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text,"tool_calls":null}}]})
}
async fn run(
    args: &[&str],
    socket: bool,
    handler: impl Fn(&Request, usize) -> (u16, Value) + Send + Sync + 'static,
) -> Run {
    invoke(args, socket, None, handler).await
}
async fn invoke(
    args: &[&str],
    socket: bool,
    chat: Option<&str>,
    handler: impl Fn(&Request, usize) -> (u16, Value) + Send + Sync + 'static,
) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(Mutex::new(Vec::new()));
    let log = state.clone();
    let handler = Arc::new(handler);
    let server = Router::new().fallback(post(
        move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
            let log = log.clone();
            let handler = handler.clone();
            async move {
                let req = Request {
                    path: uri.path().into(),
                    auth: headers
                        .get("authorization")
                        .map(|h| h.to_str().unwrap().to_owned()),
                    body,
                };
                let mut requests = log.lock().unwrap();
                let (code, body) = handler(&req, requests.len());
                requests.push(req);
                (
                    StatusCode::from_u16(code).unwrap(),
                    [("retry-after", "0")],
                    Json(body),
                )
            }
        },
    ));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hydra"));
    if chat.is_some() {
        cmd.arg("chat").stdin(Stdio::piped());
    } else {
        cmd.args(["run", "Explain the result."]);
    }
    cmd.kill_on_drop(true)
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args([
            "--model",
            "fixture/model",
            "--log-dir",
            "logs",
            "--allow-shell",
            "--deadline",
            "12",
        ])
        .args(args);
    let task = if socket {
        let path = dir.path().join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();
        cmd.env("HYDRA_SOCKET", path)
            .env("HYDRA_BLOCKED_HOSTS", r#"["blocked.example"]"#);
        tokio::spawn(async move { axum::serve(listener, server).await.unwrap() })
    } else {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        cmd.arg("--base-url")
            .arg(format!("http://{}/v1/", listener.local_addr().unwrap()))
            .env("OPENAI_API_KEY", "unrelated-key")
            .env("PERPLEXITY_API_KEY", "retrieval-fixture")
            .env("TEST_MODEL_KEY", "inference-fixture");
        tokio::spawn(async move { axum::serve(listener, server).await.unwrap() })
    };
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(input) = chat {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .await
            .unwrap();
    }
    let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    task.abort();
    let requests = std::mem::take(&mut *state.lock().unwrap());
    Run {
        dir,
        output,
        requests,
    }
}

#[tokio::test]
async fn chat_keeps_each_peers_history_but_renews_inboxes_and_budgets() {
    let r = invoke(
        &["--no-search", "--peers", "2", "--steps", "1"],
        false,
        Some("Make notes\n/peers\n/peer 1\nCheck the notes\n/usage\n/exit\nignored\n"),
        |req, _| {
            let messages = &req.body["messages"];
            let coordinator = messages[0]["content"]
                .as_str()
                .unwrap()
                .contains("You are peer_0.");
            let second = messages.to_string().contains("Check the notes");
            let final_call = req.body["tool_choice"] == "none";
            let response = match (coordinator, final_call) {
                (true, false) => tool("wait_messages", json!({})),
                (true, true) => answer(if second { "checked" } else { "team answer" }),
                (false, true) => answer(if second { "verified" } else { "worker notes" }),
                (false, false) => turn(vec![
                    if second {
                        function("file2", "read", json!({"file_path":"note.txt"}))
                    } else {
                        function(
                            "file1",
                            "write",
                            json!({"file_path":"note.txt","content":"shared value"}),
                        )
                    },
                    function(
                        "send",
                        "send_message",
                        json!({"receivers":["peer_0"],
                        "text":if second {"verified file"} else {"file ready"}}),
                    ),
                ]),
            };
            (200, response)
        },
    )
    .await;
    let status = String::from_utf8_lossy(&r.output.stderr);
    assert!(r.output.status.success(), "{status}");
    assert_eq!(
        String::from_utf8_lossy(&r.output.stdout),
        "team answer\nchecked\n"
    );
    for label in [
        "peer_1:\nworker notes",
        "wait_messages",
        "send_message",
        "8 responses",
        "120 input",
    ] {
        assert!(status.contains(label), "{status}");
    }
    assert_eq!(r.requests.len(), 8);
    for req in &r.requests[4..] {
        let messages = &req.body["messages"];
        let system = messages[0]["content"].as_str().unwrap();
        let history = messages.to_string();
        assert!(system.contains("turn-0002") && !system.contains("turn-0001"));
        assert!(history.contains("Make notes") && history.contains("team answer"));
        assert!(!history.contains("/peers") && !history.contains("/peer 1"));
        assert_eq!(history.matches("call 1/1").count(), 2);
        if system.contains("You are peer_0.") {
            assert!(!history.contains("file1"));
        } else {
            assert!(history.contains("worker notes") && history.contains("previous-answer"));
        }
    }
    assert!(
        r.file("turn-0002/trajectories/peer_0/segment-000.jsonl")
            .contains("verified file")
    );
    assert!(
        r.file("turn-0002/trajectories/peer_1/segment-000.jsonl")
            .contains("shared value")
    );
    assert_eq!(r.file("turn-0001/final_response.txt"), "team answer");
    assert_eq!(r.file("turn-0002/final_response.txt"), "checked");
}

#[tokio::test]
async fn chat_compacts_across_turns_and_can_start_a_fresh_team() {
    let r = invoke(
        &["--no-search"],
        false,
        Some("First\\\nquestion\n/new 0\nFollow up\n/new 2\n//literal\n"),
        |_, i| {
            (
                200,
                match i {
                    0 => {
                        let mut a = answer("prior answer");
                        a["usage"] = json!({"prompt_tokens":151000,"completion_tokens":3});
                        a
                    }
                    1 => answer("summarized state"),
                    2 => answer("second answer"),
                    _ => answer("fresh answer"),
                },
            )
        },
    )
    .await;
    assert!(
        r.output.status.success(),
        "{}",
        String::from_utf8_lossy(&r.output.stderr)
    );
    assert_eq!(r.requests.len(), 5);
    assert_eq!(
        r.requests[0].body["messages"][1]["content"],
        "First\nquestion"
    );
    assert_eq!(r.requests[1].body["tool_choice"], "none");
    let compacted = r.requests[2].body["messages"].to_string();
    assert!(compacted.contains("summarized state") && compacted.contains("compact_conversation"));
    assert_eq!(compacted.matches("Follow up").count(), 1);
    for req in &r.requests[3..] {
        assert_eq!(req.body["messages"][1]["content"], "/literal");
        assert!(!req.body.to_string().contains("summarized state"));
        assert!(req.body.to_string().contains("team of 2 agents"));
    }
}

#[tokio::test]
async fn chat_discards_failed_turn_for_the_whole_team() {
    let r = invoke(
        &["--no-search", "--peers", "2"],
        false,
        Some("Remember this\nBad turn\nTry again\n"),
        |req, i| {
            if i == 2 {
                (401, json!({}))
            } else if i == 3 {
                (200, answer("partial output"))
            } else if req.body.to_string().contains("Try again") {
                (200, answer("recovered"))
            } else {
                (200, answer("remembered"))
            }
        },
    )
    .await;
    assert_eq!(r.output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&r.output.stdout),
        "remembered\nrecovered\n"
    );
    assert_eq!(r.requests.len(), 6);
    for req in &r.requests[4..] {
        let history = req.body["messages"].to_string();
        assert!(history.contains("remembered") && history.contains("Try again"));
        assert!(!history.contains("Bad turn") && !history.contains("partial output"));
    }
}

#[test]
fn chat_requires_shell_opt_in() {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_hydra"))
        .env_clear()
        .args(["chat", "--model", "fixture"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--allow-shell"));
}

#[tokio::test]
async fn openai_code_mode_shell_and_final_answer() {
    let r = run(
        &[
            "--provider",
            "openai",
            "--api-key-env",
            "TEST_MODEL_KEY",
            "--no-search",
            "--effort",
            "low",
            "--steps",
            "1",
        ],
        false,
        |_, i| {
            (
                200,
                if i == 0 {
                    tool(
                        "exec",
                        json!({"code":r#"
            await tools.write({file_path:"value.txt", content:"42"});
            text((await tools.read({file_path:"value.txt"})).content);
            text(await tools.bash({command:"printenv; printf shell-done"}));
        "#}),
                    )
                } else {
                    answer("42")
                },
            )
        },
    )
    .await;
    r.check("42");
    assert_eq!(r.requests.len(), 2);
    for req in &r.requests {
        assert_eq!(req.path, "/v1/chat/completions");
        assert_eq!(req.auth.as_deref(), Some("Bearer inference-fixture"));
        assert_eq!(req.body["reasoning_effort"], "low");
        assert_eq!(req.body["max_completion_tokens"], 32768);
        assert_eq!(req.body["stream"], false);
        assert!(!req.body.to_string().contains("search_web"));
    }
    let last = &r.requests[1].body;
    assert_eq!(last["tool_choice"], "none");
    let msg = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert_eq!(msg["tool_call_id"], "call_1");
    assert!(msg.get("is_error").is_none());
    let content = msg["content"].as_str().unwrap();
    assert!(
        content.contains("42") && content.contains("shell-done"),
        "{content}"
    );
    for value in ["inference-fixture", "unrelated-key", "retrieval-fixture"] {
        assert!(!r.file("events.jsonl").contains(value));
        assert!(!last.to_string().contains(value));
    }
    assert_eq!(r.usage()["model"]["cached_tokens"], 5);
    assert_eq!(r.usage()["model"]["responses_missing_usage"], 1);
}

#[tokio::test]
async fn router_preserves_reasoning_and_order_across_tool_batch() {
    let details = json!([{"type":"reasoning.encrypted","data":"opaque","index":0},{"type":"reasoning.text","text":"second","index":1}]);
    let saved = details.clone();
    let r = run(
        &[
            "--provider",
            "openrouter",
            "--legacy-tokens",
            "--effort",
            "high",
            "--no-search",
        ],
        false,
        move |_, i| {
            let mut response = turn(vec![
                function("one", "exec", json!({"code":"text(3)"})),
                function("two", "exec", json!({"code":"text(4)"})),
            ]);
            response["choices"][0]["message"]["reasoning_details"] = saved.clone();
            response["choices"][0]["message"]["reasoning"] = json!("thinking");
            (200, if i == 0 { response } else { answer("seven") })
        },
    )
    .await;
    r.check("seven");
    assert!(r.requests.iter().all(|r| r.auth.is_none()));
    let b = &r.requests[1].body;
    assert_eq!(b["reasoning"], json!({"effort":"high"}));
    assert!(b.get("reasoning_effort").is_none() && b.get("max_completion_tokens").is_none());
    assert_eq!(b["max_tokens"], 32768);
    let msgs = b["messages"].as_array().unwrap();
    let i = msgs.iter().position(|m| m["role"] == "assistant").unwrap();
    assert_eq!(msgs[i]["reasoning_details"], details);
    assert_eq!(msgs[i]["reasoning"], "thinking");
    assert_eq!(msgs[i + 1]["tool_call_id"], "one");
    assert_eq!(msgs[i + 2]["tool_call_id"], "two");
}

#[tokio::test]
async fn discarded_turns_are_counted_but_do_not_execute() {
    let r = run(&["--no-search"], false, |_, i| {
        let write = function(
            "once",
            "write",
            json!({"file_path":"unexpected","content":"bad"}),
        );
        let mut invalid = write.clone();
        invalid["id"] = json!("different");
        invalid["function"]["arguments"] = json!("{");
        (
            200,
            match i {
                0 => turn(vec![write, invalid]),
                1 => turn(vec![write.clone(), write]),
                2 => {
                    let mut t = turn(vec![write]);
                    t["choices"][0]["finish_reason"] = json!("length");
                    t
                }
                _ => answer("recovered"),
            },
        )
    })
    .await;
    r.check("recovered");
    assert!(!r.dir.path().join("unexpected").exists());
    assert_eq!(r.usage()["model"]["responses"], 4);
    assert_eq!(r.usage()["model"]["prompt_tokens"], 90);
    assert!(!r.requests[3].body.to_string().contains("unexpected"));
    assert_eq!(
        r.file("events.jsonl")
            .matches("model.invalid_output")
            .count(),
        2
    );
}

#[tokio::test]
async fn compaction_rolls_the_transcript_and_keeps_the_task() {
    let r = run(&["--no-search"], false, |_, i| {
        (
            200,
            match i {
                0 => {
                    let mut t = tool("exec", json!({"code":"text('old observation')"}));
                    t["usage"]["prompt_tokens"] = json!(151000);
                    t
                }
                1 => answer("Retained working state."),
                _ => answer("continued"),
            },
        )
    })
    .await;
    r.check("continued");
    assert_eq!(r.requests[1].body["tool_choice"], "none");
    let history = r.requests[2].body["messages"].to_string();
    for expect in [
        "Explain the result.",
        "compact_conversation",
        "Retained working state.",
    ] {
        assert!(history.contains(expect));
    }
    assert!(!history.contains("old observation"));
    assert!(
        r.file("trajectories/peer_0/segment-001.jsonl")
            .contains("Retained working state.")
    );
}

#[tokio::test]
async fn peers_exchange_messages_and_share_workspace() {
    let r = run(&["--no-search", "--peers", "2"], false, |req, _| {
        let messages = &req.body["messages"];
        let coordinator = messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("You are peer_0.");
        let already_called = messages
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool");
        (
            200,
            match (coordinator, already_called) {
                (true, false) => tool("wait_messages", json!({})),
                (false, false) => turn(vec![
                    function(
                        "a",
                        "write",
                        json!({"file_path":"findings.txt","content":"forty-two"}),
                    ),
                    function(
                        "b",
                        "send_message",
                        json!({"receivers":["peer_0"],"text":"findings ready"}),
                    ),
                ]),
                (true, true) => answer("combined"),
                (false, true) => answer("done"),
            },
        )
    })
    .await;
    r.check("combined");
    assert_eq!(
        fs::read_to_string(r.dir.path().join("findings.txt")).unwrap(),
        "forty-two"
    );
    assert!(
        r.file("trajectories/peer_0/segment-000.jsonl")
            .contains("findings ready")
    );
    assert_eq!(r.requests.len(), 4);
}

#[tokio::test]
async fn retrieval_uses_public_wire_contract_and_normalizes_evidence() {
    let r=run(&["--search"],true,|req,i|{
        (200,match req.path.as_str(){
            "/search"=>json!({"results":[{"title":"A","url":"https://EXAMPLE.org/a","snippet":"excerpt"},{"url":"https://blocked.example/","title":"private-result"}]}),
            "/v1/context" if req.body["formats"][0]=="highlights"=>json!({"results":[{"url":"https://example.org/a","status":{"type":"ok"},"highlights":"matched passage"}]}),
            "/v1/context" if req.body["urls"][0]=="https://example.org/missing"=>json!({"results":[{"status":{"type":"not_found"}}]}),
            "/v1/context"=>json!({"results":[{"url":"https://example.org/a","status":{"type":"ok"},"metadata":{"title":"A","origin":"live"},"markdown":"éxample","html":"<b>title</b>"}]}),
            _ if i==0=>tool("exec",json!({"code":r#"
                const url='https://example.org/a';
                text(await tools.search_web({query:"topic",recency:"week",max_results:3,max_tokens:900}));
                text(await tools.fetch_url({url,cache_enabled:false,return_html:true,max_length:3}));
                text(await tools.fetch_url_snippets({url,query:"topic",max_tokens:87}));
                text(await tools.fetch_url({url:"https://example.org/missing"}));
                try {await tools.fetch_url({url:"https://blocked.example/test"});} catch(e){text(String(e));}
            "#})),
            _=>answer("evidence")
        })
    }).await;
    r.check("evidence");
    let requests = &r.requests;
    assert_eq!(requests.len(), 6, "{}", r.file("events.jsonl"));
    assert!(requests.iter().all(|r| r.auth.is_none()));
    assert_eq!(
        requests[1].body,
        json!({"query":"topic","max_results":3,"max_tokens_per_page":300,"search_recency_filter":"week","search_domain_filter":["-blocked.example"]})
    );
    assert_eq!(
        requests[2].body,
        json!({"urls":["https://example.org/a"],"formats":["markdown","html"],"max_age_seconds":0})
    );
    assert_eq!(
        requests[3].body["highlights"],
        json!({"query":"topic","max_tokens_per_url":87})
    );
    let evidence = requests[5].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    for expected in [
        r#""domain":"example.org""#,
        r#""summary":"excerpt""#,
        "éxa",
        "<b>",
        "truncated",
        "matched passage",
        "not_found",
        "blocked by policy",
    ] {
        assert!(evidence.contains(expected), "{evidence}");
    }
    assert!(!evidence.contains("private-result"));
    assert_eq!(r.usage()["tool_calls"]["fetch_url"], 2);
}

#[tokio::test]
async fn rate_limit_retries_without_spending_another_turn() {
    let r = run(&["--steps", "1", "--no-search"], false, |_, i| {
        if i == 0 {
            (429, json!({}))
        } else {
            (200, answer("done"))
        }
    })
    .await;
    r.check("done");
    assert_eq!(r.requests[0].body, r.requests[1].body);
    assert_eq!(r.usage()["model"]["responses"], 1);
}

#[tokio::test]
async fn does_not_log_http_error_body_or_follow_redirects() {
    for status in [401, 402, 307] {
        let r = run(&["--no-search"], false, move |_, _| {
            (status, json!({"error":"do-not-record"}))
        })
        .await;
        assert_eq!(r.output.status.code(), Some(1));
        assert_eq!(r.requests.len(), 1);
        assert!(!r.file("events.jsonl").contains("do-not-record"));
        assert!(!String::from_utf8_lossy(&r.output.stderr).contains("do-not-record"));
        if status == 402 {
            assert!(String::from_utf8_lossy(&r.output.stderr).contains("provider credits"));
        }
    }
}

#[test]
fn unsafe_or_incomplete_configuration_fails_before_execution() {
    for (args, reason) in [
        (vec![], "--allow-shell"),
        (
            vec!["--allow-shell", "--provider", "openrouter"],
            "OPENROUTER_API_KEY",
        ),
        (
            vec!["--allow-shell", "--base-url", "http://example.org/v1"],
            "HTTPS",
        ),
        (
            vec![
                "--allow-shell",
                "--base-url",
                "https://example.org/v1",
                "--search",
            ],
            "PERPLEXITY_API_KEY",
        ),
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_hydra"))
            .env_clear()
            .args(["run", "test", "--model", "fixture"])
            .args(args)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(reason),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn run_sanitizes_terminal_controls_in_output() {
    let raw = "line1\x1b[31m\r\u{202e}\n\tline2";
    let r = run(&["--no-search"], false, move |_, _| (200, answer(raw))).await;
    assert!(r.output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&r.output.stdout),
        "line1[31m\n\tline2\n"
    );
    assert_eq!(r.file("final_response.txt"), raw);
}
