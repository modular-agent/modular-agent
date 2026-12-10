//! Startup and shutdown shared by `ma serve` and `ma run`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use axum::http::StatusCode;
use axum::routing::get;
use modular_agent_core::http::{HttpAccess, http_router};
use modular_agent_core::mcp::register_tools_from_mcp_json;
use modular_agent_core::mcp_server::{McpServerConfig, McpServerHandle, mcp_router};
use modular_agent_core::workspace::{
    OpenOptions, Settings, SettingsSource, WarningKind, Workspace,
};
use modular_agent_core::{
    CONFIG_DIR_NAME, CancellationToken, DirSavedStore, ModularAgent, user_config_dir,
};
use tokio::task::JoinHandle;

use crate::events;

/// Bearer token for `/mcp` and the routes of the linked modules, read from
/// the environment so it never shows up in a process listing.
const TOKEN_ENV: &str = "MA_TOKEN";

#[derive(clap::Args)]
pub(crate) struct ServerArgs {
    /// Serve /healthz, /mcp and the routes of the linked modules (/v1) on this address
    #[arg(long, value_name = "ADDR:PORT")]
    listen: Option<SocketAddr>,

    /// Extra Host header accepted besides the loopback ones, for clients reaching a non-loopback address (repeatable)
    #[arg(long = "allowed-host", value_name = "HOST")]
    allowed_hosts: Vec<String>,

    /// Time allowed for patches to stop on shutdown
    #[arg(long, value_name = "DURATION", default_value = "5s", value_parser = parse_duration)]
    shutdown_timeout: Duration,
}

pub(crate) fn parse_duration(s: &str) -> Result<Duration, String> {
    let duration: jiff::SignedDuration = s.parse().map_err(|e| format!("{e}"))?;
    Duration::try_from(duration).map_err(|e| format!("{e}"))
}

pub(crate) struct Host {
    pub(crate) ma: ModularAgent,
    /// The directory given as `--workspace`, or the current directory.
    pub(crate) workspace: Workspace,
    /// Set once the patches are running; /healthz answers 503 until then.
    ready: Arc<AtomicBool>,
    http: Option<Http>,
    events_stop: CancellationToken,
    events: JoinHandle<()>,
    shutdown_timeout: Duration,
}

struct Http {
    mcp: McpServerHandle,
    shutdown: CancellationToken,
    server: JoinHandle<std::io::Result<()>>,
}

impl Host {
    /// Initializes the runtime, applies the global configs in effect for the
    /// workspace, registers the workspace's MCP tools and starts listening.
    /// Without `--workspace` the current directory is the workspace, so the
    /// user's settings apply to every run. No patch runs yet, so a failure
    /// here leaves nothing to clean up but the MCP server processes, which
    /// are stopped before returning the error.
    pub(crate) async fn start(
        workspace: Option<PathBuf>,
        overrides: Option<Settings>,
        server: &ServerArgs,
        fallback_patches_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let ma = ModularAgent::init()?;
        ma.ready().await?;
        let events_stop = CancellationToken::new();
        let events = events::spawn(&ma, events_stop.clone());

        let explicit = workspace.is_some();
        let workspace = open_workspace(&ma, workspace, overrides)?;

        let ready = Arc::new(AtomicBool::new(false));
        let http = async {
            register_mcp_tools(&ma, &workspace).await?;
            match server.listen {
                Some(addr) => {
                    let patches_dir = if explicit {
                        Some(workspace.patches_dir())
                    } else {
                        fallback_patches_dir
                    };
                    Ok(Some(
                        listen(&ma, addr, server, patches_dir, ready.clone()).await?,
                    ))
                }
                None => Ok(None),
            }
        }
        .await;
        let http = match http {
            Ok(http) => http,
            Err(e) => {
                // rmcp kills a dropped child process from a spawned task, which
                // the exiting runtime may never run.
                if let Err(e) = ma.shutdown(server.shutdown_timeout).await {
                    tracing::error!("Failed to stop MCP servers: {e}");
                }
                return Err(e);
            }
        };

        Ok(Self {
            ma,
            workspace,
            ready,
            http,
            events_stop,
            events,
            shutdown_timeout: server.shutdown_timeout,
        })
    }

    pub(crate) fn set_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    /// Stops the MCP sessions, then the HTTP server, then the patches.
    pub(crate) async fn shutdown(self) -> Result<()> {
        if let Some(http) = self.http {
            // Open SSE streams would otherwise keep the graceful shutdown waiting.
            http.mcp.stop().await;
            http.shutdown.cancel();
            match http.server.await {
                Ok(Err(e)) => tracing::error!("HTTP server error: {e}"),
                Err(e) => tracing::error!("HTTP server task failed: {e}"),
                Ok(Ok(())) => {}
            }
        }
        let result = self.ma.shutdown(self.shutdown_timeout).await;
        self.events_stop.cancel();
        let _ = self.events.await;
        Ok(result?)
    }
}

/// Opens `dir` (default: the current directory) and applies its global
/// configs. A directory named with `--workspace` becomes the working
/// directory and must already be a workspace.
fn open_workspace(
    ma: &ModularAgent,
    dir: Option<PathBuf>,
    overrides: Option<Settings>,
) -> Result<Workspace> {
    let explicit = dir.is_some();
    let dir = match dir {
        // Absolute first: the working directory moves into it below.
        Some(dir) => std::path::absolute(&dir)
            .with_context(|| format!("Invalid workspace path {}", dir.display()))?,
        None => std::env::current_dir().context("Failed to get the current directory")?,
    };
    let options = OpenOptions {
        config_dir: user_config_dir(),
        overrides,
    };
    let workspace = Workspace::open(&dir, options)
        .with_context(|| format!("Failed to open workspace {}", dir.display()))?;
    // A mistyped path would otherwise serve an empty workspace without a word.
    if explicit && !workspace.config_dir().is_dir() {
        bail!(
            "{} is not a workspace: it has no {CONFIG_DIR_NAME} directory",
            dir.display()
        );
    }
    apply_global_configs(ma, &workspace)?;
    ma.set_saved_store(Arc::new(DirSavedStore::new(workspace.saved_dir())));
    if explicit {
        // Relative paths in patches (e.g. data/...) resolve against the
        // workspace, as they do in the desktop app.
        std::env::set_current_dir(&dir)
            .with_context(|| format!("Failed to enter workspace {}", dir.display()))?;
    }
    Ok(workspace)
}

/// A module this build does not link is expected: builds select different
/// modules (the desktop app's settings carry desktop-only ones). Anything
/// else is a setting that silently would not work, so it stops the start.
fn apply_global_configs(ma: &ModularAgent, workspace: &Workspace) -> Result<()> {
    let mut errors = 0;
    for warning in workspace.apply_global_configs(ma) {
        let origin = match workspace.settings_path(warning.source) {
            Some(path) => path.display().to_string(),
            None => warning.source.to_string(),
        };
        match warning.kind {
            // The user's settings serve every build on the machine, so there
            // it is the normal case rather than something to look into.
            WarningKind::UnknownModule { .. } if warning.source == SettingsSource::User => {
                tracing::debug!("{origin}: {} (not in this build; skipped)", warning.kind);
            }
            WarningKind::UnknownModule { .. } => {
                tracing::warn!("{origin}: {} (not in this build; skipped)", warning.kind);
            }
            _ => {
                tracing::error!("{origin}: {}", warning.kind);
                errors += 1;
            }
        }
    }
    if errors > 0 {
        bail!("{errors} setting(s) cannot be applied");
    }
    Ok(())
}

/// Registers the tools of the MCP servers in the workspace's `mcp.json`, if
/// it has one.
async fn register_mcp_tools(ma: &ModularAgent, workspace: &Workspace) -> Result<()> {
    let path = workspace.mcp_json_path();
    if !path.exists() {
        return Ok(());
    }
    let tools = register_tools_from_mcp_json(ma, &path)
        .await
        .with_context(|| format!("Failed to register MCP tools from {}", path.display()))?;
    for tool in &tools {
        tracing::info!(target: "modular_agent::events", "registered MCP tool {tool}");
    }
    Ok(())
}

async fn listen(
    ma: &ModularAgent,
    addr: SocketAddr,
    server: &ServerArgs,
    patches_dir: Option<PathBuf>,
    ready: Arc<AtomicBool>,
) -> Result<Http> {
    let token = std::env::var(TOKEN_ENV).ok().filter(|t| !t.is_empty());
    check_token(addr, token.is_some())?;

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("Failed to listen on {addr}"))?;
    // The bound address, which differs from `addr` for port 0.
    let local_addr = listener.local_addr()?;
    let (mcp_router, mcp) = mcp_router(
        ma.clone(),
        McpServerConfig {
            patches_dir,
            token: token.clone(),
            allowed_hosts: server.allowed_hosts.clone(),
        },
    );
    let shutdown = CancellationToken::new();
    let module_routes = http_router(
        ma.clone(),
        HttpAccess {
            token,
            allowed_hosts: server.allowed_hosts.clone(),
        },
        shutdown.clone(),
    );
    let router = axum::Router::new()
        .route(
            "/healthz",
            get(move || async move {
                if ready.load(Ordering::Relaxed) {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        )
        .merge(mcp_router)
        .merge(module_routes);
    let server = tokio::spawn(
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.clone().cancelled_owned())
            .into_future(),
    );
    tracing::info!(target: "modular_agent::events", "listening on http://{local_addr} (/healthz, /mcp)");
    Ok(Http {
        mcp,
        shutdown,
        server,
    })
}

/// Beyond loopback, the server must not be open to anyone who can reach the port.
fn check_token(addr: SocketAddr, has_token: bool) -> Result<()> {
    if !addr.ip().is_loopback() && !has_token {
        bail!("Listening on {addr} beyond loopback requires the {TOKEN_ENV} environment variable");
    }
    Ok(())
}

/// Resolves on SIGINT or SIGTERM (Ctrl+C only on Windows).
pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::error!("Failed to listen for SIGTERM: {e}");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_required_beyond_loopback() {
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(check_token(addr("127.0.0.1:8080"), false).is_ok());
        assert!(check_token(addr("[::1]:8080"), false).is_ok());
        assert!(check_token(addr("0.0.0.0:8080"), false).is_err());
        assert!(check_token(addr("0.0.0.0:8080"), true).is_ok());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("5s"), Ok(Duration::from_secs(5)));
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
        assert!(parse_duration("-1s").is_err());
        assert!(parse_duration("soon").is_err());
    }
}
