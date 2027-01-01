//! Runs the applications against temporary copies of example workspaces.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Context;
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, ClientConfig},
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::json;

const MA: &str = env!("CARGO_BIN_EXE_ma");

/// `ma` with no user settings: the tests must not pick up the developer's
/// `~/.modular_agent`. The directory is never created.
fn ma() -> Command {
    let mut command = Command::new(MA);
    command.env(
        "MA_CONFIG_DIR",
        std::env::temp_dir().join("ma-test-no-user-config"),
    );
    command
}

fn settings_path(workspace: &Path) -> std::path::PathBuf {
    workspace.join(".modular_agent").join("settings.json")
}

/// A fresh copy of examples/workspace, so writes (data/) stay out of the repo.
fn example_workspace() -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/workspace");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    dir
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// `ma run` with `input` on stdin. `--drain` keeps the outputs of the last
/// lines from being cut off by the shutdown that EOF starts.
fn run(workspace: &Path, args: &[&str], input: &str) -> Output {
    run_with(
        ma().args(["run", "--drain", "1s", "--workspace"])
            .arg(workspace)
            .args(args),
        input,
    )
}

fn run_with(command: &mut Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn run_echo() {
    let ws = example_workspace();
    let out = run(ws.path(), &["echo"], "hi\n");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "echo: hi\n");
}

#[test]
fn run_saved_map_filter() {
    run_saved_sample(
        "map-filter",
        include_str!("../../../examples/streams/.modular_agent/patches/standard/map-filter.json"),
        "[1,2,3]\n",
        "[4,6]\n",
    );
}

#[test]
fn run_saved_script() {
    run_saved_sample(
        "script",
        include_str!("../../../examples/streams/.modular_agent/patches/standard/script.json"),
        "2\n3\n",
        "2\n5\n",
    );
}

fn run_saved_sample(name: &str, sample: &str, input: &str, expected: &str) {
    let ws = tempfile::tempdir().unwrap();
    let patches = ws.path().join(".modular_agent/patches");
    std::fs::create_dir_all(&patches).unwrap();
    let saved = modular_agent_core::PatchSpec::from_json(sample)
        .unwrap()
        .to_json()
        .unwrap();
    std::fs::write(patches.join(format!("{name}.json")), saved).unwrap();
    let out = run(ws.path(), &["--json", name], input);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), expected, "{}", text(&out.stderr));
}

#[test]
fn run_json_keeps_types() {
    let ws = example_workspace();
    let out = run(
        ws.path(),
        &["--json", "-i", "parse", "-o", "parsed", "parse"],
        "\"{\\\"a\\\":[1,true]}\"\n",
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "{\"a\":[1,true]}\n");
}

#[test]
fn run_parse_error_is_logged() {
    let ws = example_workspace();
    let out = run(
        ws.path(),
        &["-i", "parse", "-o", "parsed", "parse"],
        "nope\n",
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    let stderr = text(&out.stderr);
    assert!(
        stderr
            .lines()
            .any(|l| l.contains("ERROR") && l.contains("bad input")),
        "{stderr}"
    );
}

/// Settings for a module this build does not link (e.g. a desktop-only one)
/// are skipped with a warning.
#[test]
fn unknown_module_is_only_a_warning() {
    let ws = example_workspace();
    std::fs::write(
        settings_path(ws.path()),
        r#"{ "modules": { "modular_agent_not_linked::Module": { "key": "value" } } }"#,
    )
    .unwrap();
    let out = run(ws.path(), &["echo"], "hi\n");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "echo: hi\n");
    assert!(text(&out.stderr).contains("modular_agent_not_linked::Module"));
}

#[test]
fn check_accepts_the_example_patches() {
    let ws = example_workspace();
    let out = ma()
        .arg("check")
        .arg(ws.path().join(".modular_agent/patches"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "2 patch(es) OK\n");
}

#[test]
fn check_rejects_unavailable_languages_and_broken_source() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("programs.json");
    std::fs::write(&file, r#"{
        "modules": [
            {"id":"map","def_name":"modular_agent_std::stream::MapModule","configs":{"language":"missing"}},
            {"id":"script","def_name":"modular_agent_std::script::ScriptModule","configs":{"source":"process("}}
        ],
        "connections":[]
    }"#).unwrap();
    let out = ma().arg("check").arg(file).output().unwrap();
    assert!(!out.status.success());
    let report = text(&out.stdout);
    for (module, cause) in [("map", "missing"), ("script", "script.js")] {
        assert!(
            report
                .lines()
                .any(|line| line.contains(&format!("module {module} (")) && line.contains(cause)),
            "{report}"
        );
    }
}

/// What `ma run` loads without failing: a module this build does not link, a
/// config key and ports the modules do not have, a wire to no module.
#[test]
fn check_reports_what_loading_lets_through() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("wiring.json"),
        r#"{
          "modules": [
            { "id": "1", "def_name": "modular_agent_core::channel_module::ExternalChannelInModule" },
            { "id": "2", "def_name": "modular_agent_std::string::TemplateStringModule",
              "inputs": ["text"], "configs": { "templat": "x" } },
            { "id": "3", "def_name": "modular_agent_not_linked::Module" },
            { "id": "4", "def_name": "modular_agent_std::utils::CounterModule",
              "inputs": ["value", "reset"] }
          ],
          "connections": [
            { "source": "1", "source_handle": "value", "target": "2", "target_handle": "text" },
            { "source": "1", "source_handle": "out", "target": "2", "target_handle": "config:template" },
            { "source": "1", "source_handle": "err", "target": "3", "target_handle": "anything" },
            { "source": "2", "source_handle": "string", "target": "9", "target_handle": "value" },
            { "source": "1", "source_handle": "value", "target": "4", "target_handle": "reset" },
            { "source": "4", "source_handle": "count", "target": "2", "target_handle": "value" },
            { "source": "4", "source_handle": "3", "target": "2", "target_handle": "value" }
          ]
        }"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("old.json"), r#"{ "agents": [] }"#).unwrap();

    let out = ma().arg("check").arg(dir.path()).output().unwrap();
    assert!(!out.status.success());
    let stdout = text(&out.stdout);
    let problems: Vec<&str> = stdout
        .lines()
        .map(|line| line.split_once(".json: ").unwrap().1)
        .collect();
    assert_eq!(
        problems,
        [
            "Failed to serialize/deserialize: missing field `modules` at line 1 column 16",
            "module 2 (modular_agent_std::string::TemplateStringModule): unknown config \"templat\"",
            "module 3: unknown def_name \"modular_agent_not_linked::Module\"",
            "connection 1.value -> 2.text: \"text\" is not an input of \
             modular_agent_std::string::TemplateStringModule (inputs: value, config:template)",
            "connection 1.out -> 2.config:template: \"out\" is not an output of \
             modular_agent_core::channel_module::ExternalChannelInModule (outputs: value, err)",
            "connection 2.string -> 9.value: no module \"9\"",
            "connection 4.3 -> 2.value: \"3\" is not an output of \
             modular_agent_std::utils::CounterModule (outputs: count, err)",
        ]
    );
    assert!(text(&out.stderr).contains("2 of 2 patch(es) have problems"));
}

/// The user's settings.json is read for every run, with or without
/// `--workspace`, and names itself in the log.
#[test]
fn user_settings_are_read() {
    let ws = example_workspace();
    let user = tempfile::tempdir().unwrap();
    let user_settings = user.path().join("settings.json");
    std::fs::write(
        &user_settings,
        r#"{ "modules": { "modular_agent_not_linked::Module": { "key": "value" } } }"#,
    )
    .unwrap();
    let expected = format!(
        "{}: unknown module definition \"modular_agent_not_linked::Module\"",
        user_settings.display()
    );

    let in_workspace = run_with(
        ma().env("MA_CONFIG_DIR", user.path())
            .env("RUST_LOG", "debug")
            .args(["run", "--drain", "1s", "--workspace"])
            .arg(ws.path())
            .arg("echo"),
        "hi\n",
    );
    let stderr = text(&in_workspace.stderr);
    assert!(in_workspace.status.success(), "{stderr}");
    assert_eq!(text(&in_workspace.stdout), "echo: hi\n");
    assert!(stderr.contains(&expected), "{stderr}");

    // A patch file, run from a directory that is no workspace.
    let patch = ws.path().join(".modular_agent/patches/echo.json");
    let by_path = run_with(
        ma().env("MA_CONFIG_DIR", user.path())
            .env("RUST_LOG", "debug")
            .current_dir(user.path())
            .args(["run", "--drain", "1s"])
            .arg(&patch),
        "hi\n",
    );
    let stderr = text(&by_path.stderr);
    assert!(by_path.status.success(), "{stderr}");
    assert_eq!(text(&by_path.stdout), "echo: hi\n");
    assert!(stderr.contains(&expected), "{stderr}");
}

/// `--settings` is read as one more source, above the files.
#[test]
fn settings_option_is_a_source() {
    let ws = example_workspace();
    let out = run_with(
        ma().args([
            "--settings",
            r#"{ "modules": { "modular_agent_not_linked::Module": { "key": "value" } } }"#,
            "run",
            "--drain",
            "1s",
            "--workspace",
        ])
        .arg(ws.path())
        .arg("echo"),
        "hi\n",
    );
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("--settings: unknown module definition"),
        "{stderr}"
    );

    let bad = run_with(
        ma().args(["--settings", r#"{ "nope": 1 }"#, "run", "--workspace"])
            .arg(ws.path())
            .arg("echo"),
        "",
    );
    assert!(!bad.status.success());
    assert!(
        text(&bad.stderr).contains("--settings"),
        "{}",
        text(&bad.stderr)
    );
}

/// A directory without .modular_agent is a mistyped path, not an empty
/// workspace to serve.
#[test]
fn serve_rejects_a_directory_that_is_not_a_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let out = ma()
        .args(["serve", "--workspace"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("is not a workspace"),
        "{}",
        text(&out.stderr)
    );
}

/// Kills the server if a test fails before stopping it.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn serve_runs_the_workspace() {
    let ws = example_workspace();
    let mut server = Server(
        ma().args([
            "--log-format",
            "json",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--workspace",
        ])
        .arg(ws.path())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap(),
    );
    let lines = log_lines(server.0.stderr.take().unwrap());

    let addr = wait_for(&lines, |l| {
        let rest = l["message"]
            .as_str()?
            .strip_prefix("listening on http://")?;
        rest.split_whitespace().next().map(str::to_string)
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    while healthz(&addr) != 200 {
        assert!(Instant::now() < deadline, "/healthz never became ready");
        std::thread::sleep(Duration::from_millis(100));
    }

    wait_for(&lines, |l| {
        (l["message"] == "patch started" && l["patch"] == "echo").then_some(())
    });

    stop(&mut server.0);
    #[cfg(unix)]
    {
        wait_for(&lines, |l| (l["message"] == "patch stopped").then_some(()));
        assert!(server.0.wait().unwrap().success());
    }
}

#[cfg(unix)]
fn stop(child: &mut Child) {
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

/// Windows has no SIGTERM to send; graceful shutdown is covered on unix.
#[cfg(not(unix))]
fn stop(child: &mut Child) {
    let _ = child.kill();
}

/// JSON log lines from the server's stderr, read on a thread.
fn log_lines(stderr: impl Read + Send + 'static) -> mpsc::Receiver<serde_json::Value> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Ok(json) = serde_json::from_str(&line)
                && tx.send(json).is_err()
            {
                return;
            }
        }
    });
    rx
}

fn wait_for<T>(
    lines: &mpsc::Receiver<serde_json::Value>,
    mut matches: impl FnMut(&serde_json::Value) -> Option<T>,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = lines
            .recv_timeout(remaining)
            .expect("expected log line did not appear");
        if let Some(found) = matches(&line) {
            return found;
        }
    }
}

/// Status code of GET /healthz, over a raw socket to avoid an HTTP client.
fn healthz(addr: &str) -> u16 {
    let Ok(mut stream) = TcpStream::connect(addr) else {
        return 0;
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

// Test the actual release binaries, including their interpreter registration.
// Build them separately so Cargo does not unify the two apps' features.
#[tokio::test]
#[ignore = "requires a release build of ma"]
async fn distribution_cli() -> anyhow::Result<()> {
    verify_distribution("ma").await
}

#[tokio::test]
#[ignore = "requires a Tauri release build and a graphical session"]
async fn distribution_desktop() -> anyhow::Result<()> {
    verify_distribution("modular-agent-desktop").await
}

fn distribution_workspace(root: &Path, port: u16) -> anyhow::Result<tempfile::TempDir> {
    let ws = tempfile::tempdir()?;
    let config = ws.path().join(".modular_agent");
    let patches = config.join("patches");
    std::fs::create_dir_all(&patches)?;
    let examples = root.join("examples");
    std::fs::copy(
        examples.join("workspace/.modular_agent/patches/echo.json"),
        patches.join("echo.json"),
    )?;
    for name in ["map-filter.json", "script.json"] {
        std::fs::copy(
            examples
                .join("streams/.modular_agent/patches/standard")
                .join(name),
            patches.join(name),
        )?;
    }

    let settings = json!({
        "auto_start_patches": ["echo", "map-filter", "script"],
        "mcp_server": {"enabled": true, "port": port, "token": "${MA_TOKEN}"}
    });
    std::fs::write(config.join("settings.json"), settings.to_string())?;
    Ok(ws)
}

async fn verify_distribution(binary: &str) -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let release = std::env::var_os("MA_RELEASE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| root.join("target/release"));
    let exe = release.join(format!("{binary}{}", std::env::consts::EXE_SUFFIX));
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).expect("OS randomness");
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let socket = TcpListener::bind("127.0.0.1:0")?;
    let addr = socket.local_addr()?;
    let ws = distribution_workspace(&root, addr.port())?;
    let cli = binary == "ma";
    let mut command = Command::new(
        exe.canonicalize()
            .with_context(|| format!("Expected release binary at {}", exe.display()))?,
    );
    if cli {
        command.args(["serve", "--listen", &addr.to_string()]);
    }
    drop(socket);
    let mut app = Server(
        command
            .arg("--workspace")
            .arg(ws.path())
            .env("MA_CONFIG_DIR", ws.path().join("user"))
            .env("MA_TOKEN", &token)
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = app.0.try_wait()? {
            anyhow::bail!("{binary} exited during startup: {status}");
        }
        // Desktop opens its MCP listener after auto-start. CLI listens earlier.
        let ready = if cli {
            healthz(&addr.to_string()) == 200
        } else {
            TcpStream::connect(addr).is_ok()
        };
        if ready {
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "{binary} failed to start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    tokio::time::timeout(Duration::from_secs(45), verify_examples(addr, token)).await?
}

async fn verify_examples(addr: SocketAddr, token: String) -> anyhow::Result<()> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp"))
            .auth_header(token),
    );
    let client = ClientConfig::default().serve(transport).await?;
    for source in [
        include_str!("../../../examples/control/echo.js"),
        include_str!("distribution/streams.js"),
    ] {
        let params = CallToolRequestParams::new("run_script").with_arguments(
            serde_json::from_value(json!({"source": source, "input": {"name": "Control echo"}}))?,
        );
        let reply = client.call_tool(params).await?;
        assert_ne!(reply.is_error, Some(true), "{reply:?}");
        let report = reply.structured_content.unwrap();
        assert_eq!(report["result"]["verified"], true, "{report}");
    }
    client.cancel().await?;
    Ok(())
}
