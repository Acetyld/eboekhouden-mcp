//! Runs the real eb-mcp-bridge binary against a small mock MCP server.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use axum::{Router, http::HeaderMap, routing::post};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[derive(Default)]
struct Seen {
    auth: Vec<String>,
    session: Vec<String>,
    protocol: Vec<String>,
}

async fn mock(seen: Arc<Mutex<Seen>>) -> String {
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, body: String| {
            let seen = seen.clone();
            async move {
                let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
                {
                    let mut s = seen.lock().unwrap();
                    s.auth.push(get("authorization"));
                    s.session.push(get("mcp-session-id"));
                    s.protocol.push(get("mcp-protocol-version"));
                }
                let message: serde_json::Value = serde_json::from_str(&body).unwrap();
                match message["method"].as_str() {
                    Some("initialize") => (
                        [("content-type", "application/json"), ("mcp-session-id", "s-1")],
                        serde_json::json!({"jsonrpc": "2.0", "id": message["id"], "result": {"protocolVersion": "2025-06-18"}}).to_string(),
                    ),
                    Some("notifications/initialized") => ([("content-type", "application/json"), ("mcp-session-id", "s-1")], String::new()),
                    _ => (
                        [("content-type", "text/event-stream"), ("mcp-session-id", "s-1")],
                        format!("event: message\ndata: {}\n\n", serde_json::json!({"jsonrpc": "2.0", "id": message["id"], "result": {"tools": []}})),
                    ),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://127.0.0.1:{}/mcp", addr.port())
}

#[tokio::test]
async fn forwards_lines_with_token_session_and_protocol() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let url = mock(seen.clone()).await;
    let mut child = Command::new(env!("CARGO_BIN_EXE_eb-mcp-bridge"))
        .args(["--url", &url])
        .env("EB_MCP_TOKEN", "t0k3n")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await
        .unwrap();
    let first = out.next_line().await.unwrap().unwrap();
    assert!(first.contains("2025-06-18"), "{first}");
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    let second = out.next_line().await.unwrap().unwrap();
    assert!(
        second.contains("\"id\":2") && second.contains("tools"),
        "{second}"
    );
    drop(stdin);
    child.wait().await.unwrap();

    let seen = seen.lock().unwrap();
    assert!(seen.auth.iter().all(|a| a == "Bearer t0k3n"));
    assert_eq!(seen.session, vec!["", "s-1", "s-1"]);
    assert_eq!(seen.protocol, vec!["", "2025-06-18", "2025-06-18"]);
}

/// A server that knows one session at a time and can be told to forget it, as EB MCP does when it restarts
/// (an update) or when a session sat unused for too long: a request on an id it does not know gets 404.
#[derive(Default)]
struct Forgetful {
    /// How many sessions were started; the current one is `s-<started>`.
    started: u32,
    forgotten: bool,
    /// When set, a new session cannot be started either.
    closed: bool,
    /// Method and session id of every request, in order.
    calls: Vec<(String, String)>,
}

async fn forgetful(state: Arc<Mutex<Forgetful>>) -> String {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, body: String| {
            let state = state.clone();
            async move {
                let message: serde_json::Value = serde_json::from_str(&body).unwrap();
                let method = message["method"].as_str().unwrap_or_default().to_owned();
                let sent = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
                let mut s = state.lock().unwrap();
                s.calls.push((method.clone(), sent.clone()));
                if method == "initialize" {
                    if s.closed {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    s.started += 1;
                    s.forgotten = false;
                    let id = format!("s-{}", s.started);
                    return (
                        [("content-type", "application/json".to_owned()), ("mcp-session-id", id)],
                        serde_json::json!({"jsonrpc": "2.0", "id": message["id"], "result": {"protocolVersion": "2025-06-18"}}).to_string(),
                    )
                        .into_response();
                }
                if s.forgotten || sent != format!("s-{}", s.started) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                if method == "notifications/initialized" {
                    return StatusCode::ACCEPTED.into_response();
                }
                (
                    [("content-type", "application/json")],
                    serde_json::json!({"jsonrpc": "2.0", "id": message["id"], "result": {"session": sent}}).to_string(),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://127.0.0.1:{}/mcp", addr.port())
}

#[tokio::test]
async fn starts_a_new_session_by_itself_when_eb_mcp_forgot_the_old_one() {
    let state = Arc::new(Mutex::new(Forgetful::default()));
    let url = forgetful(state.clone()).await;
    let mut child = Command::new(env!("CARGO_BIN_EXE_eb-mcp-bridge"))
        .args(["--url", &url])
        .env("EB_MCP_TOKEN", "t")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut say = async |line: &str| {
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    };
    say(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Claude"}}}"#).await;
    assert!(
        out.next_line()
            .await
            .unwrap()
            .unwrap()
            .contains("2025-06-18")
    );
    say(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
    say(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call"}"#).await;
    let before = out.next_line().await.unwrap().unwrap();
    assert!(
        before.contains("\"id\":2") && before.contains("s-1"),
        "{before}"
    );

    // EB MCP forgets the session. The client's next call still gets its answer, on a new session, and the
    // client sees nothing of how: no answer to an initialize it did not send.
    state.lock().unwrap().forgotten = true;
    say(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call"}"#).await;
    let after = out.next_line().await.unwrap().unwrap();
    assert!(
        after.contains("\"id\":3") && after.contains("s-2"),
        "{after}"
    );
    // And the call after that goes straight to the new session.
    say(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call"}"#).await;
    let next = out.next_line().await.unwrap().unwrap();
    assert!(next.contains("\"id\":4") && next.contains("s-2"), "{next}");

    // A new session cannot be started either: the client hears what EB MCP said, once, and nothing loops.
    {
        let mut s = state.lock().unwrap();
        s.forgotten = true;
        s.closed = true;
        s.calls.clear();
    }
    say(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call"}"#).await;
    let failed = out.next_line().await.unwrap().unwrap();
    assert!(
        failed.contains("\"id\":5") && failed.contains("EB MCP gaf 404"),
        "{failed}"
    );
    drop(stdin);
    child.wait().await.unwrap();

    let s = state.lock().unwrap();
    let calls: Vec<(&str, &str)> = s
        .calls
        .iter()
        .map(|(m, id)| (m.as_str(), id.as_str()))
        .collect();
    assert_eq!(calls, [("tools/call", "s-2"), ("initialize", "")]);
}

#[tokio::test]
async fn says_so_when_eb_mcp_is_not_running() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_eb-mcp-bridge"))
        .args(["--url", "http://127.0.0.1:9/mcp"])
        .env("EB_MCP_TOKEN", "t")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    let line = out.next_line().await.unwrap().unwrap();
    assert!(
        line.contains("EB MCP draait niet") && line.contains("\"id\":5"),
        "{line}"
    );
    drop(stdin);
    child.wait().await.unwrap();
}

/// A fresh folder that stands in for the user's home in one test.
fn fake_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ebmcp-bridge-home-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Where EB MCP keeps its token under `home`, as the bridge looks for it.
fn default_token_file(home: &Path) -> PathBuf {
    let config = if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else if cfg!(windows) {
        home.join("AppData")
    } else {
        home.join(".config")
    };
    config.join("dev.sherin.ebmcp").join("token.json")
}

/// The bridge with `home` as the only place to find a token.
fn bridge_in(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_eb-mcp-bridge"));
    command
        .env_remove("EB_MCP_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .env("HOME", home)
        .env("APPDATA", home.join("AppData"));
    command
}

/// Sends one initialize through the bridge and returns the Authorization headers the server saw.
async fn auth_seen(mut command: Command, seen: Arc<Mutex<Seen>>) -> Vec<String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await
        .unwrap();
    let first = out.next_line().await.unwrap().unwrap();
    assert!(first.contains("2025-06-18"), "{first}");
    drop(stdin);
    child.wait().await.unwrap();
    seen.lock().unwrap().auth.clone()
}

#[tokio::test]
async fn reads_the_token_from_eb_mcps_config_folder_by_default() {
    let home = fake_home("default");
    let file = default_token_file(&home);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, r#"{"mcp-token": "uit-bestand"}"#).unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let url = mock(seen.clone()).await;
    let mut command = bridge_in(&home);
    command.args(["--url", &url]);
    assert_eq!(auth_seen(command, seen).await, vec!["Bearer uit-bestand"]);
    std::fs::remove_dir_all(&home).unwrap();
}

#[tokio::test]
async fn a_given_token_file_goes_before_the_default() {
    let home = fake_home("given");
    let file = default_token_file(&home);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, r#"{"mcp-token": "uit-standaard"}"#).unwrap();
    let given = home.join("dev-token.json");
    std::fs::write(&given, r#"{"mcp-token": "uit-optie"}"#).unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let url = mock(seen.clone()).await;
    let mut command = bridge_in(&home);
    command.args(["--url", &url, "--token-file"]).arg(&given);
    assert_eq!(auth_seen(command, seen).await, vec!["Bearer uit-optie"]);
    std::fs::remove_dir_all(&home).unwrap();
}

#[tokio::test]
async fn says_to_start_eb_mcp_when_there_is_no_token() {
    let home = fake_home("none");
    let output = bridge_in(&home)
        .args(["--url", "http://127.0.0.1:9/mcp"])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("geen token gevonden") && stderr.contains("start EB MCP eerst"),
        "{stderr}"
    );
    std::fs::remove_dir_all(&home).unwrap();
}

/// How long a step of a conversation with the bridge may take. Far more than it needs: a step that takes this
/// long hangs, and the test then fails and says where, in place of holding up the whole run for good.
const STEP: std::time::Duration = std::time::Duration::from_secs(20);

/// What a test knows when a step hangs: what its mock server was asked, and which bridge it talks to.
///
/// `seen` holds the method of each request as it came in and again when its answer was handed to the HTTP layer,
/// and each line the test read. `bridge` is the bridge's process id and the file it writes its own steps to
/// (`EB_MCP_BRIDGE_TRACE`). A step that hangs prints all of it (`stuck`): the bridge, the server and the test each
/// wait on another, and without this a hang does not say which of them stopped.
#[derive(Clone, Default)]
struct Trace {
    seen: Arc<Mutex<Vec<String>>>,
    bridge: Arc<Mutex<Option<(u32, PathBuf)>>>,
}

fn note(trace: &Trace, what: impl Into<String>) {
    trace.seen.lock().unwrap().push(what.into());
}

/// Starts the bridge with its own steps traced to a file, and remembers it for `stuck`.
fn start_traced(command: &mut Command, trace: &Trace) -> tokio::process::Child {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let file = std::env::temp_dir().join(format!(
        "eb-mcp-bridge-steps-{}-{}.txt",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&file);
    let child = command
        .env("EB_MCP_BRIDGE_TRACE", &file)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    *trace.bridge.lock().unwrap() = child.id().map(|pid| (pid, file));
    child
}

/// The output of a diagnostic command, or why there is none. Never fails the test by itself.
fn run(program: &str, args: &[&str]) -> String {
    match std::process::Command::new(program).args(args).output() {
        Ok(output) => String::from_utf8_lossy(&output.stdout).into_owned(),
        Err(e) => format!("({program} did not run: {e})"),
    }
}

/// Everything known about a hang, for the failure message: the mock server's side, the bridge's own steps, what
/// each thread of the bridge waits in, and the pipes and connections of the bridge and of this test process. The
/// last two show a bridge that holds another bridge's pipe (two bridges started at the same moment can inherit
/// each other's), which was seen in the one hang that was caught (2026-12-03).
fn stuck(trace: &Trace) -> String {
    let mut report = format!("The mock server saw: {:?}", trace.seen.lock().unwrap());
    let Some((pid, file)) = trace.bridge.lock().unwrap().clone() else {
        return report;
    };
    // The bridge writes its steps every few seconds; a step that hung for `STEP` is in the file.
    let steps = std::fs::read_to_string(&file)
        .unwrap_or_else(|e| format!("(no steps in {}: {e})", file.display()));
    report += &format!("\n\nThe bridge (pid {pid}) noted these steps:\n{steps}");
    if cfg!(unix) {
        let open = |pid: u32| {
            run("lsof", &["-nP", "-p", &pid.to_string()])
                .lines()
                .filter(|l| l.contains("PIPE") || l.contains("TCP"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        report += &format!("\n\nPipes and connections of the bridge:\n{}", open(pid));
        report += &format!(
            "\n\nPipes and connections of this test process (pid {}):\n{}",
            std::process::id(),
            open(std::process::id())
        );
    }
    if cfg!(target_os = "macos") {
        // What each thread waits in: the last part of `sample`, which counts the frames at the top of the stacks.
        let sampled = run("sample", &[&pid.to_string(), "1"]);
        let tops = sampled
            .split("Sort by top of stack")
            .nth(1)
            .and_then(|rest| rest.split("Binary Images").next())
            .unwrap_or("(no sample)");
        report += &format!("\n\nWhere the bridge's threads wait:{tops}");
    }
    report
}

/// `step`, or a failure that names it and shows `trace` when it does not end within `STEP`.
async fn within<T>(what: &str, trace: &Trace, step: impl std::future::Future<Output = T>) -> T {
    match tokio::time::timeout(STEP, step).await {
        Ok(done) => done,
        Err(_) => panic!(
            "no {what} within {} s: the bridge or the test hangs here. {}",
            STEP.as_secs(),
            stuck(trace)
        ),
    }
}

/// The next line the bridge writes.
#[track_caller]
fn line<'a>(
    out: &'a mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    trace: &'a Trace,
) -> impl std::future::Future<Output = String> + 'a {
    let at = std::panic::Location::caller();
    async move {
        let line = within(
            &format!("line from the bridge (asked at line {})", at.line()),
            trace,
            out.next_line(),
        )
        .await
        .unwrap()
        .expect("the bridge closed its output");
        note(
            trace,
            format!("test read: {}", line.chars().take(60).collect::<String>()),
        );
        line
    }
}

/// Waits for the bridge to stop after its input was closed.
async fn ended(child: &mut tokio::process::Child, trace: &Trace) {
    within(
        "end of the bridge after its input closed",
        trace,
        child.wait(),
    )
    .await
    .unwrap();
    // The steps of a bridge that ended well are of no use to anyone.
    if let Some((_, file)) = trace.bridge.lock().unwrap().take() {
        let _ = std::fs::remove_file(file);
    }
}

/// A tool call that waits (for the user's approval in EB MCP) sends progress events and answers much later; a
/// request sent after it must get its answer first, and the progress must reach the client before the answer.
#[tokio::test]
async fn a_waiting_call_holds_up_nothing_and_its_progress_comes_through_at_once() {
    use axum::body::Body;
    let bridged = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = bridged.clone();
    let trace = Trace::default();
    let traced = trace.clone();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let released = Arc::new(tokio::sync::Mutex::new(Some(released)));
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, body: String| {
            let (seen, released, trace) = (seen.clone(), released.clone(), traced.clone());
            async move {
                seen.lock().unwrap().push(
                    headers
                        .get("x-eb-mcp-bridge")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned(),
                );
                let message: serde_json::Value = serde_json::from_str(&body).unwrap();
                let id = message["id"].clone();
                let asked = format!("{} {id}", message["method"].as_str().unwrap_or("(answer)"));
                note(&trace, format!("server got: {asked}"));
                let sse = |body: Body| {
                    note(&trace, format!("server answers: {asked}"));
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .header("mcp-session-id", "s-1")
                        .body(body)
                        .unwrap()
                };
                match message["method"].as_str() {
                    Some("initialize") => sse(Body::from(format!(
                        "data: {}\n\n",
                        serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18"}})
                    ))),
                    Some("tools/call") => {
                        // First a progress event at once, then the answer once the test releases it.
                        let wait = released.lock().await.take().unwrap();
                        let progress = format!(
                            "data: {}\n\n",
                            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": "p", "progress": 15}})
                        );
                        let answer = format!(
                            "data: {}\n\n",
                            serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"content": []}})
                        );
                        let chunks = async_stream(progress, wait, answer);
                        sse(Body::from_stream(chunks))
                    }
                    _ => sse(Body::from(format!(
                        "data: {}\n\n",
                        serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}})
                    ))),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://127.0.0.1:{}/mcp", addr.port());

    let mut child = start_traced(
        Command::new(env!("CARGO_BIN_EXE_eb-mcp-bridge"))
            .args(["--url", &url])
            .env("EB_MCP_TOKEN", "t0k3n")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
        &trace,
    );
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await
        .unwrap();
    assert!(line(&mut out, &trace).await.contains("\"id\":1"));
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"mutatie_toevoegen\"}}\n")
        .await
        .unwrap();
    let progress = line(&mut out, &trace).await;
    assert!(progress.contains("notifications/progress"), "{progress}");
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    let list = line(&mut out, &trace).await;
    assert!(
        list.contains("\"id\":3"),
        "the later request is not held up: {list}"
    );
    release.send(()).unwrap();
    let call = line(&mut out, &trace).await;
    assert!(call.contains("\"id\":2"), "{call}");
    drop(stdin);
    ended(&mut child, &trace).await;
    assert!(
        bridged.lock().unwrap().iter().all(|h| h == "1"),
        "every request says it comes through the bridge"
    );
}

/// EB MCP stops, or the connection breaks, while a call waits: the client gets an answer to its request at once,
/// which says not to send a change again. The client's own answer to a request of EB MCP gets nothing back.
#[tokio::test]
async fn a_call_whose_stream_ends_without_its_answer_is_answered_by_the_bridge() {
    use axum::body::Body;
    let trace = Trace::default();
    let traced = trace.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |body: String| {
            let trace = traced.clone();
            async move {
            let message: serde_json::Value = serde_json::from_str(&body).unwrap();
            let id = message["id"].clone();
            let asked = format!("{} {id}", message["method"].as_str().unwrap_or("(answer)"));
            note(&trace, format!("server got: {asked}"));
            let sse = |body: String| {
                note(&trace, format!("server answers: {asked}"));
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .header("mcp-session-id", "s-1")
                    .body(Body::from(body))
                    .unwrap()
            };
            match message["method"].as_str() {
                Some("initialize") => sse(format!(
                    "data: {}\n\n",
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18"}})
                )),
                // Progress, and then the stream ends: the answer never comes.
                Some("tools/call") => sse(format!(
                    "data: {}\n\n",
                    serde_json::json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": "p", "progress": 15}})
                )),
                Some(_) => sse(format!(
                    "data: {}\n\n",
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}})
                )),
                // The client's answer to a request of EB MCP: accepted, with nothing in return.
                None => {
                    note(&trace, format!("server answers: {asked}"));
                    axum::response::Response::builder()
                        .status(202)
                        .body(Body::empty())
                        .unwrap()
                }
            }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://127.0.0.1:{}/mcp", addr.port());

    let mut child = start_traced(
        Command::new(env!("CARGO_BIN_EXE_eb-mcp-bridge"))
            .args(["--url", &url])
            .env("EB_MCP_TOKEN", "t0k3n")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
        &trace,
    );
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await
        .unwrap();
    assert!(line(&mut out, &trace).await.contains("\"id\":1"));
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"mutatie_toevoegen\"}}\n")
        .await
        .unwrap();
    let progress = line(&mut out, &trace).await;
    assert!(progress.contains("notifications/progress"), "{progress}");
    let cut: serde_json::Value = serde_json::from_str(&line(&mut out, &trace).await).unwrap();
    assert_eq!(cut["id"], 2);
    let message = cut["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("viel weg")
            && message.contains("niet opnieuw")
            && message.contains("akkoord_status"),
        "{message}"
    );
    // The client answers a request of EB MCP (an id, no method), then asks something: only the last gets a line.
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    let list = line(&mut out, &trace).await;
    assert!(
        list.contains("\"id\":3") && list.contains("tools"),
        "{list}"
    );
    drop(stdin);
    ended(&mut child, &trace).await;
    assert!(
        within("the end of the bridge's output", &trace, out.next_line())
            .await
            .unwrap()
            .is_none(),
        "nothing more was written"
    );
}

/// The body of the waiting call: `first`, then `last` once `wait` is released.
fn async_stream(
    first: String,
    wait: tokio::sync::oneshot::Receiver<()>,
    last: String,
) -> impl futures_util::Stream<Item = Result<String, std::convert::Infallible>> {
    futures_util::stream::unfold(
        (Some(first), Some(wait), Some(last)),
        |(first, wait, last)| async move {
            if let Some(first) = first {
                return Some((Ok(first), (None, wait, last)));
            }
            if let Some(wait) = wait {
                let _ = wait.await;
            }
            last.map(|last| (Ok(last), (None, None, None)))
        },
    )
}
