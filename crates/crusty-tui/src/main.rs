use std::path::PathBuf;

use clap::{Parser, Subcommand};
use crusty_tui::ctl::{run_ctl, CtlCommand};
use crusty_tui::{IpcClient, TuiConfig, XdgTuiPaths};

#[derive(Debug, Parser)]
#[command(
    name = "crusty",
    version,
    about = "Crusty IRC TUI and CLI control client"
)]
struct Cli {
    /// Path to tui.toml (defaults to $XDG_CONFIG_HOME/crusty/tui.toml)
    #[arg(long, env = "CRUSTY_TUI_CONFIG")]
    config: Option<PathBuf>,

    /// Override IPC Unix socket path
    #[arg(long, env = "CRUSTY_SOCKET")]
    socket: Option<PathBuf>,

    /// Keep auto-spawned crustyd running in the background after exiting crusty
    #[arg(long)]
    persist: bool,

    #[command(subcommand)]
    command: Option<TopCommand>,
}

#[derive(Debug, Subcommand)]
enum TopCommand {
    /// Attach interactive TUI to a specific endpoint (unix://... or tls://host:port)
    Attach { endpoint: String },
    /// Run a non-interactive control command against crustyd
    Ctl {
        /// Format output as JSON
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        cmd: CtlCommand,
    },
}

fn main() {
    // Capture OS local timezone offset before spawning multi-threaded Tokio workers
    // (required on Unix for `time::UtcOffset::current_local_offset`).
    let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let rt = tokio::runtime::Runtime::new().expect("failed to initialize Tokio runtime");
    rt.block_on(async_main(local_offset));
}

async fn async_main(local_offset: time::UtcOffset) {
    let cli = Cli::parse();
    let xdg = XdgTuiPaths::from_env();
    let config_path = cli.config.unwrap_or_else(|| xdg.default_config_path());
    let mut cfg = match TuiConfig::load_or_default(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    let socket_override = cli.socket.map(|p| format!("unix://{}", p.display()));

    match cli.command {
        Some(TopCommand::Ctl { json, cmd }) => {
            // Non-interactive ctl should not silently spawn an ephemeral daemon
            cfg.connection.auto_spawn = false;
            let (client, _hello, _events) = match IpcClient::connect_or_spawn(
                &cfg,
                &xdg,
                socket_override.as_deref(),
                false,
                "crusty-ctl",
            )
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            };
            match run_ctl(&client, cmd, json).await {
                Ok(out) => {
                    if !out.is_empty() {
                        println!("{out}");
                    }
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some(TopCommand::Attach { endpoint }) => {
            cfg.connection.auto_spawn = false;
            let (client, _hello, event_rx) = match IpcClient::connect_or_spawn(
                &cfg,
                &xdg,
                Some(&endpoint),
                cli.persist,
                "crusty-tui",
            )
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            };
            let reconnect = crusty_tui::app::ReconnectContext {
                xdg,
                endpoint_override: Some(endpoint),
                persist: cli.persist,
                client_name: "crusty-tui".into(),
            };
            if let Err(e) = crusty_tui::app::run_interactive(
                client,
                event_rx,
                cfg,
                local_offset,
                Some(reconnect),
            )
            .await
            {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        None => {
            let (client, _hello, event_rx) = match IpcClient::connect_or_spawn(
                &cfg,
                &xdg,
                socket_override.as_deref(),
                cli.persist,
                "crusty-tui",
            )
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            };
            let reconnect = crusty_tui::app::ReconnectContext {
                xdg,
                endpoint_override: socket_override,
                persist: cli.persist,
                client_name: "crusty-tui".into(),
            };
            if let Err(e) = crusty_tui::app::run_interactive(
                client,
                event_rx,
                cfg,
                local_offset,
                Some(reconnect),
            )
            .await
            {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
}
