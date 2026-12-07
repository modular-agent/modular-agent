use clap::Parser;
use modular_agent_core::{
    ChannelKey, Error, ModularAgent, ModularAgentEvent, ModuleContext, Result, Value,
};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::select;
use tracing_subscriber::fmt::format::FmtSpan;

#[derive(Parser)]
#[command(name = "cli")]
#[command(about = "Run a modular agent patch with stdin/stdout")]
struct Args {
    /// Path to the patch JSON file
    patch: String,

    /// Name of the input channel
    #[arg(short, long, default_value = "input")]
    input: String,

    /// Name of the output channel
    #[arg(short, long, default_value = "output")]
    output: String,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    // Initialize logging if verbose. A span (a value processed by a module,
    // a tool call) is written when it closes.
    if args.verbose {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_max_level(tracing::Level::INFO)
            .with_span_events(FmtSpan::CLOSE)
            .init();
    }

    // Validate patch file exists
    if !Path::new(&args.patch).exists() {
        return Err(Error::IoError(format!(
            "Patch file not found: {}",
            args.patch
        )));
    }

    // Initialize ModularAgent
    let ma = ModularAgent::init()?;
    ma.ready().await?;

    // Subscribe to the output channel BEFORE starting patch (avoid race condition)
    let output_channel = ChannelKey::global(args.output.as_str());
    let mut output_rx = ma.subscribe_to_event(move |envelope| {
        if let ModularAgentEvent::ChannelUpdated { channel, value } = envelope.event
            && channel == output_channel
        {
            return Some(value);
        }
        None
    });

    // Load and start patch
    let patch_id = ma.open_patch_from_file(&args.patch, None).await?;
    ma.start_patch(&patch_id).await?;

    if args.verbose {
        eprintln!("Patch loaded: {}", args.patch);
        eprintln!(
            "Input channel: {}, Output channel: {}",
            args.input, args.output
        );
    }

    // Setup async stdin
    let stdin = tokio::io::stdin();
    let reader = BufReader::new(stdin);
    let mut lines = reader.lines();

    // Main loop with signal handling
    loop {
        select! {
            _ = tokio::signal::ctrl_c() => {
                if args.verbose {
                    eprintln!("\nShutting down...");
                }
                break;
            }
            result = lines.next_line() => {
                match result {
                    Ok(Some(line)) => {
                        ma.write_channel(
                            &ChannelKey::global(args.input.as_str()),
                            ModuleContext::new(),
                            Value::string(line)
                        ).await;
                    }
                    Ok(None) => break, // EOF
                    Err(e) => {
                        eprintln!("Error reading stdin: {}", e);
                        break;
                    }
                }
            }
            Some(value) = output_rx.recv() => {
                println!("{}", format_value(&value));
            }
        }
    }

    // Graceful shutdown
    ma.stop_patch(&patch_id).await?;
    ma.shutdown(std::time::Duration::from_secs(5)).await?;

    // Drain any remaining output
    while let Ok(value) = output_rx.try_recv() {
        println!("{}", format_value(&value));
    }

    Ok(())
}

fn format_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.to_string(),
        _ => serde_json::to_string(value).unwrap_or_else(|_| format!("{:?}", value)),
    }
}
