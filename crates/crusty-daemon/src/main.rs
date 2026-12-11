use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use crusty_daemon::{DaemonOptions, DaemonRuntime, XdgPaths};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "crustyd",
    version,
    about = "Crusty headless IRC daemon (logger, bouncer host, IPC/bot engine)"
)]
struct Cli {
    /// Path to daemon.toml (defaults to $XDG_CONFIG_HOME/crusty/daemon.toml)
    #[arg(long, env = "CRUSTY_DAEMON_CONFIG")]
    config: Option<PathBuf>,

    /// Path to IPC Unix domain socket (defaults to $XDG_RUNTIME_DIR/crusty/crustyd.sock)
    #[arg(long, env = "CRUSTY_SOCKET")]
    socket: Option<PathBuf>,

    /// Path to daemon PID lock file
    #[arg(long)]
    pid_file: Option<PathBuf>,

    /// Auto-exit cleanly after the last IPC client disconnects
    #[arg(long)]
    ephemeral: bool,

    /// Grace timeout in seconds before ephemeral daemon exits after last client disconnects
    #[arg(long, default_value_t = 5)]
    ephemeral_grace_secs: u64,

    /// Tracing log level filter (e.g. error, warn, info, debug, trace)
    #[arg(long, default_value = "info", env = "CRUSTY_LOG")]
    log_level: String,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    let env_filter = EnvFilter::try_new(&cli.log_level).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .init();

    let xdg = XdgPaths::from_env();
    let options = DaemonOptions {
        config_path: cli.config.unwrap_or_else(|| xdg.default_config_path()),
        socket_override: cli.socket,
        pid_file_override: cli.pid_file,
        ephemeral: cli.ephemeral,
        ephemeral_grace: Duration::from_secs(cli.ephemeral_grace_secs),
        install_signal_handlers: true,
    };

    tracing::info!("{}", crusty_daemon::daemon_banner());

    match DaemonRuntime::start(options, xdg).await {
        Ok(runtime) => {
            if let Err(e) = runtime.run_until_shutdown().await {
                tracing::error!(error = %e, "crustyd exited with error");
                std::process::exit(1);
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "failed to start crustyd");
            std::process::exit(1);
        }
    }
}
