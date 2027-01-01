#![recursion_limit = "256"]

use anyhow::Result;
use clap::{Parser, Subcommand};
use modular_agent_core::ModularAgent;
use modular_agent_core::workspace::Settings;
use modular_agent_javascript::JavaScriptInterpreter;

mod check;
mod events;
mod host;
mod logging;
mod modules;
mod run;
mod serve;

fn init_agent() -> Result<ModularAgent> {
    let ma = ModularAgent::init()?;
    JavaScriptInterpreter::register(&ma);
    Ok(ma)
}

#[derive(Parser)]
#[command(name = "ma", about = "Run modular agent patches")]
struct Cli {
    /// Log format on stderr; RUST_LOG sets the filter
    #[arg(long, global = true, value_enum, default_value_t)]
    log_format: logging::LogFormat,

    /// Settings that override every settings.json: a JSON object, or a file holding one
    #[arg(long, global = true, value_name = "FILE|JSON")]
    settings: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a workspace's auto-start patches until SIGTERM / SIGINT
    Serve(serve::ServeArgs),
    /// Run one patch with stdin/stdout wired to its external channels
    Run(run::RunArgs),
    /// Check patch files against this build's modules without running them
    Check(check::CheckArgs),
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    logging::init(cli.log_format);
    let overrides = cli
        .settings
        .as_deref()
        .map(Settings::from_arg)
        .transpose()?;
    match cli.command {
        Command::Serve(args) => serve::serve(args, overrides).await,
        Command::Run(args) => run::run(args, overrides).await,
        Command::Check(args) => check::check(args),
    }
}
