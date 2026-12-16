fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("hydra-code-mode-daemon {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--code-mode-licenses") {
        print!("{}", hydra_code_mode_daemon::ENGINE_NOTICES);
        return Ok(());
    }
    hydra_code_mode_daemon::daemon_main();
}
