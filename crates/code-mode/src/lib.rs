//! JavaScript daemon and client. Consumers supply the callable functions.
mod client;
mod daemon;
mod engine;
mod image;
mod protocol;
pub use image::{ImageMediaType, InlineImage};

pub use client::{FunctionFuture, FunctionHandler, Rejected, Session};
pub use daemon::run_daemon;
pub use protocol::{Content, FunctionCall, FunctionDefinition, Outcome, Status};

/// Notices embedded in every distributed executable that includes the engine.
pub const ENGINE_NOTICES: &str = include_str!("../THIRD_PARTY_NOTICES.md");

/// Run the daemon entrypoint shared by the harness and standalone executable.
pub fn daemon_main() -> ! {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let result = match &runtime {
        Ok(runtime) => runtime.block_on(run_daemon()),
        Err(error) => Err(anyhow::anyhow!("starting Code Mode runtime: {error}")),
    };
    if let Err(error) = &result {
        eprintln!("Code Mode daemon: {error:#}");
    }
    // Exit before dropping the runtime: its blocking stdin reader may still be waiting.
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}
