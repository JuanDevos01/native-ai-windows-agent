//! Metis CLI — entry point.
//!
//! Replaces nanobot's `cli/commands.py` (Typer app).
//!
//! # Commands
//!
//! - `Metis agent [-m MESSAGE] [-s SESSION]` — main chat (single-shot or REPL)
//! - `Metis onboard` — initialize config + workspace
//! - `Metis status` — show configuration and provider status
//! - `Metis serve` — local HTTP API for the agent (Axum; loopback by default)
//! - `Metis desktop` — native GUI mission control + chat
//! - `Metis watchdog` / `Metis update` — keep the gateway running; swap in a new build safely

mod agent_builder;
mod approval_handlers;
mod helpers;
mod onboard;
mod repl;
mod status;
mod gateway;
mod cron_cmd;
mod channels_cmd;
mod heartbeat_cmd;
mod inspect_cmd;
mod model_cmd;
mod serve;
mod desktop;
mod watchdog;
mod cron_runner;

use clap::{Parser, Subcommand};
use tracing::info;
use anyhow::{Context, Result};
use agent_builder::{build_agent_loop, init_logging};
use metis_core::config::load_config;

// ─────────────────────────────────────────────
// CLI definition
// ─────────────────────────────────────────────

/// 🦀 Metis — Ultra-lightweight AI assistant in Rust
#[derive(Parser)]
#[command(name = "metis", version = metis_core::build::VERSION_LINE, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Chat with the AI agent (single-shot or interactive REPL)
    Agent {
        /// Single message (non-interactive). Omit for REPL mode.
        #[arg(short, long)]
        message: Option<String>,

        /// Session identifier (format: "channel:id")
        #[arg(short, long, default_value = "cli:default")]
        session: String,

        /// Disable Markdown rendering in output
        #[arg(long, default_value_t = false)]
        no_markdown: bool,

        /// Enable debug logging
        #[arg(long, default_value_t = false)]
        logs: bool,
    },

    /// Initialize configuration and workspace (guided provider, model, and channels when run in a TTY)
    Onboard {
        /// Skip interactive prompts (files + default config only; use in scripts / CI)
        #[arg(long, alias = "defaults-only")]
        non_interactive: bool,
        /// Re-onboard profile only (ask who you are and communication style)
        #[arg(long)]
        profile_only: bool,
    },

    /// Show configuration and provider status
    Status,

    /// View or change the agent model without re-running onboard
    Model {
        /// New model as `provider/model` (e.g. `ollama/llama3.1`). Omit to show current.
        target: Option<String>,
    },

    /// Start the gateway (all channels + agent loop)
    Gateway {
        /// Enable debug logging
        #[arg(long, default_value_t = false)]
        logs: bool,
        /// Restart existing gateway instance before starting
        #[arg(long, default_value_t = false)]
        restart: bool,
    },

    /// Keep the gateway running: start at logon, restart when it stops
    Watchdog {
        #[command(subcommand)]
        action: watchdog::WatchdogCommands,
    },

    /// Put a new build in place: stop the gateway, swap the exe, check it
    /// stays up, and go back to the previous build if it doesn't
    Update {
        /// The new metis executable (default: the one running this command,
        /// e.g. `target\release\metis.exe update`)
        #[arg(long)]
        from: Option<std::path::PathBuf>,
        /// Put the build from before the last update back
        #[arg(long, default_value_t = false)]
        rollback: bool,
        /// How long the new gateway must stay up to count as working
        #[arg(long, default_value_t = 20)]
        verify_secs: u64,
    },

    /// Manage scheduled tasks
    Cron {
        #[command(subcommand)]
        action: cron_cmd::CronCommands,
    },

    /// Manage chat channels
    Channels {
        #[command(subcommand)]
        action: channels_cmd::ChannelsCommands,
    },

    /// Run one heartbeat tick (reads HEARTBEAT.md; tests periodic maintenance)
    Heartbeat {
        #[command(flatten)]
        args: heartbeat_cmd::HeartbeatArgs,
    },

    /// Start a local HTTP API for the agent (Axum; loopback by default)
    Serve {
        /// Bind address (overrides `httpServer.host` in config)
        #[arg(long)]
        host: Option<String>,

        /// TCP port (overrides `httpServer.port` in config)
        #[arg(long)]
        port: Option<u16>,

        /// API bearer token (overrides `httpServer.apiKey`; empty disables auth)
        #[arg(long)]
        api_key: Option<String>,

        /// Enable debug logging
        #[arg(long, default_value_t = false)]
        logs: bool,
    },

    /// List agents, their models, and whether each model is reachable
    Agents,

    /// Show what REALLY happened in a session: messages, tool calls, the
    /// results they actually returned, and replies. Omit SESSION to list them.
    Events {
        /// Session key or fragment, e.g. `telegram:8582973375` or `desktop`
        session: Option<String>,

        /// How many of the most recent turns to show
        #[arg(long, default_value_t = 3)]
        turns: usize,
    },

    /// A short factual account of one day across all sessions: what ran,
    /// what failed, what was asked. Used by the daily reflection.
    Digest {
        /// Local date as YYYY-MM-DD (default: yesterday)
        #[arg(long)]
        date: Option<String>,
    },

    /// What every model call carries (system prompt parts, tool
    /// definitions) with their sizes
    Context {
        /// Print one part in full, e.g. `skills`, `memory`, `AGENTS.md`, `tools`
        #[arg(long)]
        show: Option<String>,
    },

    /// Open the native desktop GUI (mission control + chat)
    Desktop {
        /// Enable debug logging
        #[arg(long, default_value_t = false)]
        logs: bool,
    },
}

// ─────────────────────────────────────────────
// Entrypoint
// ─────────────────────────────────────────────

/// Select the TLS backend explicitly, before any network code runs.
///
/// rustls 0.23 refuses to pick a `CryptoProvider` on its own unless exactly
/// one provider feature is compiled in, and *panics on the first TLS
/// handshake* otherwise — killing a worker thread mid-request rather than
/// failing at startup. Which providers end up compiled in depends on the
/// feature combination: enabling the `email` channel pulls `aws-lc-rs` into
/// the graph, while other builds get `ring`, and reqwest can select its
/// `-no-provider` variants and leave none registered at all. Installing one
/// here makes every build behave the same regardless of channel features.
///
/// Ignores the error: a provider may already be installed, which is fine.
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn main() -> Result<()> {
    install_crypto_provider();

    let cli = Cli::parse();

    // Desktop runs its own tokio runtime for background agent calls and blocks on
    // eframe — must not start inside #[tokio::main] (nested runtime panic).
    if let Commands::Desktop { logs } = cli.command {
        return desktop::run(logs);
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start async runtime")?
        .block_on(run_async(cli))
}

async fn run_async(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Agent {
            message,
            session,
            no_markdown,
            logs,
        } => {
            init_logging(logs);
            run_agent(message, session, !no_markdown, logs).await
        }
        Commands::Onboard {
            non_interactive,
            profile_only,
        } => onboard::run(non_interactive, profile_only),
        Commands::Status => status::run(),
        Commands::Model { target } => model_cmd::run(target),
        Commands::Gateway { logs, restart } => {
            init_logging(logs);
            if restart {
                gateway::restart().await
            } else {
                gateway::run().await
            }
        }
        Commands::Watchdog { action } => watchdog::dispatch(action).await,
        Commands::Update { from, rollback, verify_secs } => {
            watchdog::update(from, rollback, verify_secs).await
        }
        Commands::Cron { action } => {
            init_logging(false);
            cron_cmd::dispatch(action).await
        }
        Commands::Channels { action } => channels_cmd::dispatch(action),
        Commands::Heartbeat { args } => {
            init_logging(false);
            heartbeat_cmd::run(args).await
        }
        Commands::Serve {
            host,
            port,
            api_key,
            logs,
        } => serve::run(host, port, api_key, logs).await,
        Commands::Agents => inspect_cmd::agents(),
        Commands::Events { session, turns } => inspect_cmd::events(session, turns),
        Commands::Digest { date } => inspect_cmd::digest(date),
        Commands::Context { show } => inspect_cmd::context(show),
        Commands::Desktop { .. } => unreachable!("desktop is handled in sync main()"),
    }
}

// ─────────────────────────────────────────────
// Agent command
// ─────────────────────────────────────────────

async fn run_agent(
    message: Option<String>,
    session_id: String,
    render_markdown: bool,
    show_logs: bool,
) -> Result<()> {
    let config = load_config(None);
    let agent_loop = build_agent_loop(&config)?;
    // Destructive changes are put to the person at the console - but only
    // when there IS a console. Without one, leaving the handler unset makes
    // the refusal say that nobody could be asked, instead of claiming the
    // person said no.
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        agent_loop
            .approvals()
            .set_handler(std::sync::Arc::new(approval_handlers::TerminalApprovalHandler));
    }

    match message {
        Some(msg) => {
            // Single-shot mode
            info!(session = %session_id, "processing single message");
            // Honour --session. Single-shot mode used to call process_direct,
            // which always used "cli:direct", so -s was accepted and ignored
            // and every one-off command shared - and polluted - one history.
            let (channel, chat_id) = session_id
                .split_once(':')
                .unwrap_or(("cli", session_id.as_str()));
            let response = agent_loop
                .process_direct_session(channel, chat_id, &msg)
                .await
                .context("agent processing failed")?;
            helpers::print_response(&response, render_markdown);
        }
        None => {
            // Interactive REPL mode
            repl::run(agent_loop, &session_id, render_markdown, show_logs).await?;
        }
    }

    Ok(())
}
