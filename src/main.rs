mod chat;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use hydra_harness::{
    RunConfig,
    code_mode::remote,
    model::{Model, Provider},
    step_budget::StepBudget,
};
use std::{io::Read, path::PathBuf, process::ExitCode, time::Duration};

#[derive(Parser)]
#[command(version, about = "Run research agents in a shared workspace")]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Run a task. The model can execute shell commands; use a disposable sandbox.
    Run {
        /// Task text, or omit to read standard input.
        task: Option<String>,
        #[command(flatten)]
        args: Args,
    },
    /// Talk to one or more peers in a shared, disposable workspace.
    #[command(visible_alias = "interactive")]
    Chat(Args),
}

#[derive(clap::Args)]
struct Args {
    /// Select endpoint defaults and reasoning format. Inferred from known base URLs.
    #[arg(long, env = "HYDRA_PROVIDER")]
    provider: Option<Provider>,
    /// OpenAI-compatible API root (including /v1, without /chat/completions).
    #[arg(long, env = "OPENAI_BASE_URL")]
    base_url: Option<String>,
    /// Environment variable holding the inference key. Never pass a key as a flag.
    #[arg(long)]
    api_key_env: Option<String>,
    /// Model ID, including the vendor prefix if required by your endpoint.
    #[arg(long, env = "HYDRA_MODEL")]
    model: String,
    /// Number of concurrent peers, including the coordinator.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=32))]
    peers: u16,
    /// Reasoning effort; omit for the model's default.
    #[arg(long, value_parser = ["none","minimal","low","medium","high","xhigh","max"])]
    effort: Option<String>,
    /// Model calls per peer before the tool-free final answer.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=10000))]
    steps: u32,
    /// Maximum tokens per completion (including reasoning).
    #[arg(long, default_value_t = 32768, value_parser = clap::value_parser!(u32).range(1..))]
    max_tokens: u32,
    /// Use max_tokens instead of max_completion_tokens for older servers.
    #[arg(long)]
    legacy_tokens: bool,
    #[arg(long, default_value_t = 262144)]
    context_window: u64,
    /// Wall-clock limit per task or chat turn, in seconds.
    #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u64).range(1..=604800))]
    deadline: u64,
    #[arg(long, default_value = ".")]
    cwd: PathBuf,
    /// New directory for transcripts, events, results, and usage.
    #[arg(long)]
    log_dir: Option<PathBuf>,
    /// Additional instructions preserved through compaction.
    #[arg(long)]
    system_prompt_file: Option<PathBuf>,
    /// Omit retrieval even when a Perplexity key is available.
    #[arg(long)]
    no_search: bool,
    /// Require retrieval; fail if no Perplexity key is configured.
    #[arg(long, conflicts_with = "no_search")]
    search: bool,
    /// Use only inside a trusted, disposable environment.
    #[arg(long)]
    allow_shell: bool,
    #[command(flatten)]
    display: DisplayOptions,
}

#[derive(clap::Args, Clone, Copy)]
struct DisplayOptions {
    /// Disable the live split terminal view and streaming for 2–16 peers.
    #[arg(long)]
    plain: bool,
    /// Use a light background in the live split view (default: dark).
    #[arg(long)]
    light: bool,
}

fn main() -> Result<ExitCode> {
    match std::env::args().nth(1).as_deref() {
        Some("--code-mode-daemon") => hydra_code_mode_daemon::daemon_main(),
        Some("--code-mode-licenses") => {
            print!("{}", hydra_code_mode_daemon::ENGINE_NOTICES);
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(execute(Cli::parse().action))
}

fn configure(args: Args) -> Result<RunConfig> {
    ensure!(
        args.allow_shell,
        "Hydra runs model-generated commands and reads/writes files. Use the sandbox launcher, or pass --allow-shell inside a disposable environment."
    );
    let model = Model::new(
        args.provider,
        args.base_url.as_deref(),
        args.api_key_env.as_deref(),
        args.model,
        args.max_tokens,
        args.effort,
        args.legacy_tokens,
    )?;
    let remote_functions = remote::Config::load(args.no_search, args.search)?;
    let log_dir = args.log_dir.unwrap_or_else(|| {
        args.cwd
            .join(".hydra")
            .join(uuid::Uuid::new_v4().to_string())
    });
    eprintln!(
        "Run artifacts: {}",
        std::path::absolute(&log_dir)?.display()
    );
    let steps = args.steps as usize;
    Ok(RunConfig {
        remote_functions,
        harness_executable: std::env::current_exe()?,
        peer_models: vec![model; usize::from(args.peers)],
        task: String::new(),
        system_prompt: args
            .system_prompt_file
            .map(std::fs::read_to_string)
            .transpose()
            .context("reading instructions")?
            .unwrap_or_default(),
        cwd: args.cwd,
        log_dir,
        max_steps: Some(steps + 2),
        step_budget: StepBudget {
            calls: Some(steps),
            reminders: true,
            final_answer: true,
        },
        context_window: args.context_window,
        deadline: Duration::from_secs(args.deadline),
    })
}

async fn execute(action: Action) -> Result<ExitCode> {
    let (mut config, task, display) = match action {
        Action::Run { args, task } => {
            let display = args.display;
            (configure(args)?, task, display)
        }
        Action::Chat(args) => {
            let display = args.display;
            return chat::start(configure(args)?, display).await;
        }
    };
    if let Some(text) = task {
        config.task = text;
    } else {
        std::io::stdin().read_to_string(&mut config.task)?;
    }
    let result = chat::once(config, display).await?;
    for peer in &result.peers {
        if let Some(error) = &peer.error {
            eprintln!("{}: {}", peer.peer_id, chat::plain(error));
        }
    }
    if result.failed() {
        eprintln!("Run failed: {:?}", result.stop_reason);
    }
    if let Some(answer) = result.peers.first().and_then(|p| p.final_response()) {
        println!("{}", chat::plain(&answer));
    }
    Ok(ExitCode::from(result.exit_code() as u8))
}
