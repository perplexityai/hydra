//! Terminal front end. Only the coordinator's answer is written to stdout
//! when scripted; local controls and live activity never enter model history.
use anyhow::{Result, ensure};
mod grid;
use hydra_harness::{Activity, RunConfig, RunExitCode, RunResult, Session, protocol::UsageTotals};
use rustyline::{DefaultEditor, error::ReadlineError};
use std::{
    io::IsTerminal,
    process::ExitCode,
    sync::{Arc, Mutex},
    time::Instant,
};

const HELP: &str = "\
/peers       Show the team and last turn's status
/peer N      Inspect one peer's last answer
/timeline [N]  Review the last split-view turn, optionally for one peer
/usage       Show cumulative model tokens and tool activity
/new [N]     Clear chat history, optionally changing team size (1–32); keep files
/exit        Leave the session (also Ctrl-D)
End a line with \\ to continue it. Ctrl-C cancels a running turn.";

// Never interpret terminal control sequences produced by a model or a tool.
pub fn plain(text: &str) -> String {
    text.chars()
        .filter(|&c| grid::printable(c) || matches!(c, '\n' | '\t'))
        .collect()
}

#[derive(Default)]
struct Counts {
    grid: Option<grid::Board>,
    color: bool,
    model: UsageTotals,
    tools: u64,
    searches: u64,
    fetches: u64,
}

impl Counts {
    fn observe(&mut self, peer: &str, activity: Activity<'_>) {
        if let Some(grid) = &mut self.grid {
            grid.observe(peer, activity);
        }
        let label = match activity {
            Activity::Preview(_) | Activity::ToolStarted { .. } | Activity::ToolEnded { .. } => {
                return;
            }
            Activity::Response(usage) => return self.model.record(usage),
            Activity::ModelCall(step) => format!("model call {step}"),
            Activity::Compacting => "compacting history".into(),
            Activity::Retry(delay) => format!("retry in {:.1}s", delay.as_secs_f64()),
            Activity::Stopped(status) => format!("{status:?}"),
            Activity::Tool(name) => {
                self.tools += 1;
                match name {
                    "search_web" => self.searches += 1,
                    "fetch_url" | "fetch_url_snippets" => self.fetches += 1,
                    _ => {}
                }
                plain(name)
            }
        };
        if self.grid.is_some() {
            return;
        }
        if self.color {
            let index = peer
                .strip_prefix("peer_")
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0);
            let palette = [36, 33, 35, 32, 34, 37];
            let color = palette[index % palette.len()];
            eprintln!("  \x1b[{color}m{peer:<7}\x1b[0m  {label}");
        } else {
            eprintln!("  {peer:<7}  {label}");
        }
    }

    fn print(&self) {
        let m = &self.model;
        eprintln!(
            "{} responses · {} input ({} cached) · {} output tokens · {} missing usage\n\
             {} tool starts (including nested calls) · {} searches · {} fetches",
            m.responses,
            m.prompt_tokens,
            m.cached_tokens,
            m.completion_tokens,
            m.responses_missing_usage,
            self.tools,
            self.searches,
            self.fetches,
        );
    }
}

fn prompt(editor: &mut DefaultEditor, tty: bool) -> rustyline::Result<String> {
    let mut text = String::new();
    loop {
        let label = if !tty {
            ""
        } else if text.is_empty() {
            "hydra › "
        } else {
            "    … › "
        };
        let line = editor.readline(label)?;
        if let Some(part) = line.strip_suffix('\\') {
            text.push_str(part);
            text.push('\n');
        } else {
            text.push_str(&line);
            return Ok(text);
        }
    }
}

fn team(size: usize, last: Option<&RunResult>) {
    for i in 0..size {
        let id = format!("peer_{i}");
        let role = if i == 0 { "coordinator" } else { "worker" };
        let status = last
            .and_then(|r| r.peers.iter().find(|p| p.peer_id == id))
            .map_or_else(|| "ready".to_string(), |p| format!("{:?}", p.status));
        eprintln!("  {id:<7}  {role:<12}  {status}");
    }
}

fn observer(counts: &Arc<Mutex<Counts>>) -> impl Fn(&str, Activity<'_>) + Send + Sync + 'static {
    let activity = counts.clone();
    move |peer, event| {
        activity.lock().unwrap().observe(peer, event);
    }
}

pub async fn once(config: RunConfig, display: super::DisplayOptions) -> Result<RunResult> {
    if !grid::enabled(&config, display.plain) {
        return hydra_harness::run(config).await;
    }
    let counts = Arc::new(Mutex::new(Counts::default()));
    let (result, board) = grid::turn(None, &counts, config, display).await?;
    eprint!("{}", board.timeline(None, true));
    Ok(result)
}

pub async fn start(mut config: RunConfig, display: super::DisplayOptions) -> Result<ExitCode> {
    config.peer_models[0].prompt_limit(config.context_window)?;
    ensure!(config.cwd.is_dir(), "workspace must be a directory");
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut editor = DefaultEditor::new()?;
    let counts = Arc::new(Mutex::new(Counts {
        color: tty
            && std::io::stderr().is_terminal()
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").as_deref() != Ok("dumb"),
        ..Counts::default()
    }));
    let mut session = Session::new(observer(&counts));
    let mut last: Option<RunResult> = None;
    let mut timeline: Option<grid::Board> = None;
    let mut turns = 0_u64;
    let mut exit = RunExitCode::Success;
    eprintln!(
        "Hydra · {} · {} {} · /help for controls",
        plain(config.peer_models[0].name()),
        config.peer_models.len(),
        if config.peer_models.len() == 1 {
            "peer"
        } else {
            "peers"
        },
    );
    loop {
        let input = match prompt(&mut editor, tty) {
            Ok(text) => text,
            Err(ReadlineError::Eof) => break,
            Err(ReadlineError::Interrupted) => continue,
            Err(error) => return Err(error.into()),
        };
        let text = input.trim();
        if text.is_empty() {
            continue;
        }
        if text.starts_with('/') && !text.starts_with("//") {
            let args: Vec<_> = text.split_whitespace().collect();
            match args.as_slice() {
                ["/exit" | "/quit"] => break,
                ["/help"] => eprintln!("{HELP}"),
                ["/usage"] => counts.lock().unwrap().print(),
                ["/timeline"] | ["/timeline", _] => {
                    let peer = match args.get(1).map(|s| s.parse::<usize>()) {
                        None => None,
                        Some(Ok(n)) if n < config.peer_models.len() => Some(n),
                        _ => {
                            eprintln!("Usage: /timeline [peer number]");
                            continue;
                        }
                    };
                    if let Some(board) = &timeline {
                        eprint!("{}", board.timeline(peer, false));
                    } else {
                        eprintln!("No split-view timeline for the last turn.");
                    }
                }
                ["/peers" | "/status"] => team(config.peer_models.len(), last.as_ref()),
                ["/peer", n] => {
                    let id = format!("peer_{n}");
                    match last
                        .as_ref()
                        .and_then(|r| r.peers.iter().find(|p| p.peer_id == id))
                        .and_then(|p| p.final_response())
                    {
                        Some(answer) => eprintln!("{id}:\n{}", plain(&answer)),
                        None => eprintln!("No such reply. Use /peers to check the team."),
                    }
                }
                ["/new"] | ["/new", _] => {
                    if let Some(n) = args.get(1) {
                        let Ok(size @ 1..=32) = n.parse::<usize>() else {
                            eprintln!("Usage: /new [1–32]");
                            continue;
                        };
                        config
                            .peer_models
                            .resize(size, config.peer_models[0].clone());
                    }
                    session.clear();
                    editor.clear_history()?;
                    last = None;
                    timeline = None;
                    eprintln!("Cleared chat history. Files, logs and usage retained.");
                    team(config.peer_models.len(), None);
                }
                _ => eprintln!(
                    "Unknown command. Type /help or start with // to send a literal slash."
                ),
            }
            continue;
        }
        if tty {
            editor.add_history_entry(input.as_str())?;
        }
        turns += 1;
        let mut turn = config.clone();
        turn.task = if text.starts_with("//") {
            text[1..].to_owned()
        } else {
            input
        };
        turn.log_dir.push(format!("turn-{turns:04}"));
        let started = Instant::now();
        let result = if grid::enabled(&turn, display.plain) {
            let (result, board) = grid::turn(Some(&mut session), &counts, turn, display).await?;
            timeline = Some(board);
            result
        } else {
            timeline = None;
            session.turn(turn).await?
        };
        for peer in &result.peers {
            if let Some(error) = &peer.error {
                eprintln!("{}: {}", peer.peer_id, plain(error));
            }
        }
        if result.failed() {
            exit = result.exit_code();
            eprintln!(
                "Turn {turns} failed ({:?}). Chat history unchanged; files may have changed.",
                result.stop_reason
            );
        } else {
            let hint = if timeline.is_some() {
                " · /timeline to review"
            } else {
                ""
            };
            eprintln!(
                "Turn {turns} · {:.1}s{hint}",
                started.elapsed().as_secs_f64()
            );
            if let Some(answer) = result.peers[0].final_response() {
                println!("{}", plain(&answer));
            }
        }
        last = Some(result);
    }
    // A failed turn must remain visible to callers piping a script into chat.
    Ok(ExitCode::from(if tty { 0 } else { exit as u8 }))
}
