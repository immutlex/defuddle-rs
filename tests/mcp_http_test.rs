use std::error::Error;

use axum::Router;
use rmcp::{
    ClientHandler, ServiceExt,
    model::ClientInfo,
    transport::{StreamableHttpClientTransport, StreamableHttpServerConfig},
};

#[derive(Debug, Clone, Default)]
struct DummyClient;

impl ClientHandler for DummyClient {
    fn get_info(&self) -> ClientInfo {
        ClientInfo::default()
    }
}

#[tokio::test]
async fn streamable_http_server_lists_defuddle_tools() -> Result<(), Box<dyn Error>> {
    let service = defuddle_rs::mcp::DefuddleMcpServer::streamable_http_service(
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_sse_keep_alive(None),
    );
    let router = Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("http server should run");
    });

    let transport = StreamableHttpClientTransport::from_uri(format!("http://{addr}/mcp"));
    let client = DummyClient.serve(transport).await?;
    let tools = client.peer().list_all_tools().await?;

    assert!(tools.iter().any(|tool| tool.name == "parse_html"));
    assert!(tools.iter().any(|tool| tool.name == "extract_markdown"));
    assert!(tools.iter().any(|tool| tool.name == "search_saved"));

    client.cancel().await?;
    handle.abort();
    let _ = handle.await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn inherited_unix_listener_serves_mcp() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("defuddle.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let fd: OwnedFd = listener.into();
    let mut socket = tokio::net::UnixStream::connect(&path).await.unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"))
        .args(["http", "--listen-stdin", "--stateless", "--json-response"])
        .stdin(Stdio::from(fd))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // The inherited-listener mode is silent on stderr. Any stderr line (for example the
    // TCP fallback's "serving ... on http://") or stderr EOF (the child exited) means the
    // inherited listener is not being served, so fail on that event instead of hanging.
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();

    let params = rmcp::model::InitializeRequestParams::new(
        rmcp::model::ClientCapabilities::default(),
        rmcp::model::Implementation::new("test", "0"),
    )
    .with_protocol_version(rmcp::model::ProtocolVersion::V_2025_03_26);
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": params,
    })
    .to_string();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    let mut response = String::new();
    let (write, read) = tokio::select! {
        line = stderr.next_line() => panic!(
            "defuddle-mcp did not serve the inherited Unix listener; stderr: {line:?}"
        ),
        exchange = async {
            let write = socket.write_all(request.as_bytes()).await;
            let read = socket.read_to_string(&mut response).await;
            (write, read)
        } => exchange,
    };
    assert!(
        response.starts_with("HTTP/1.1 200 OK") && response.contains("\"serverInfo\""),
        "MCP initialize must succeed on the inherited Unix listener: write={write:?}, read={read:?}, response={response:?}",
    );
    drop(child);
}

/// Spawn `http --listen-stdin` on `fd` and assert on events only: the first stderr line
/// must be the refusal, and the child must then exit unsuccessfully. A server that
/// accepted the socket (or fell back to TCP and announced itself) fails the assertion.
#[cfg(unix)]
async fn listen_stdin_rejects(fd: std::os::fd::OwnedFd, expected: &str) {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"))
        .args(["http", "--listen-stdin", "--stateless", "--json-response"])
        .stdin(Stdio::from(fd))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let first = stderr.next_line().await.unwrap();
    assert!(
        first.as_deref().is_some_and(|line| line.contains(expected)),
        "--listen-stdin must refuse this socket and explain why ({expected:?}); first stderr line: {first:?}"
    );
    let status = child.wait().await.unwrap();
    assert!(
        !status.success(),
        "--listen-stdin must exit unsuccessfully: {status}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn listen_stdin_refuses_a_connected_unix_stream() {
    let (server_end, _client_end) = std::os::unix::net::UnixStream::pair().unwrap();
    listen_stdin_rejects(server_end.into(), "SO_ACCEPTCONN=0").await;
}

#[cfg(unix)]
#[tokio::test]
async fn listen_stdin_refuses_a_unix_datagram_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = std::os::unix::net::UnixDatagram::bind(dir.path().join("dgram.sock")).unwrap();
    listen_stdin_rejects(socket.into(), "not a stream socket").await;
}

#[cfg(unix)]
#[tokio::test]
async fn listen_stdin_refuses_a_bound_but_not_listening_unix_stream() {
    use std::os::fd::AsFd;

    let dir = tempfile::tempdir().unwrap();
    let socket = tokio::net::UnixSocket::new_stream().unwrap();
    socket.bind(dir.path().join("unlistened.sock")).unwrap();
    let fd = socket.as_fd().try_clone_to_owned().unwrap();
    drop(socket);
    listen_stdin_rejects(fd, "SO_ACCEPTCONN=0").await;
}

/// Sends one request on `socket` and returns the response head and body.
#[cfg(unix)]
async fn exchange(
    socket: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    session: Option<&str>,
    close: bool,
    body: &str,
) -> (String, String) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    let session = session
        .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
        .unwrap_or_default();
    let close = if close { "Connection: close\r\n" } else { "" };
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{session}{close}Content-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(
            socket.read_line(&mut head).await.unwrap(),
            0,
            "no head: {head:?}"
        );
    }
    let lower = head.to_ascii_lowercase();
    let mut content = Vec::new();
    if lower.contains("transfer-encoding: chunked") {
        loop {
            let mut size = String::new();
            socket.read_line(&mut size).await.unwrap();
            let size = usize::from_str_radix(size.trim(), 16).unwrap();
            let mut chunk = vec![0; size + 2];
            socket.read_exact(&mut chunk).await.unwrap();
            if size == 0 {
                break;
            }
            content.extend_from_slice(&chunk[..size]);
        }
    } else {
        let length = lower
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |value| value.trim().parse().unwrap());
        content.resize(length, 0);
        socket.read_exact(&mut content).await.unwrap();
    }
    if !close.is_empty() {
        // The server's end of stream: it has let this connection go.
        socket.read_to_end(&mut Vec::new()).await.unwrap();
    }
    (head, String::from_utf8(content).unwrap())
}

/// A sessionful server on an inherited Unix listener, its socket path and the
/// directory that holds it.
#[cfg(unix)]
fn sessionful_server() -> (tokio::process::Child, std::path::PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let fd: std::os::fd::OwnedFd = listener.into();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"))
        .args(["http", "--listen-stdin"])
        .stdin(std::process::Stdio::from(fd))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    (child, path, dir)
}

#[cfg(unix)]
async fn connect(path: &std::path::Path) -> tokio::io::BufReader<tokio::net::UnixStream> {
    tokio::io::BufReader::new(tokio::net::UnixStream::connect(path).await.unwrap())
}

#[cfg(unix)]
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
#[cfg(unix)]
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

#[cfg(unix)]
fn session_id(head: &str) -> String {
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("mcp-session-id")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_else(|| panic!("no session id in {head:?}"))
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_ends_when_its_last_connection_ends() {
    let (_child, path, _dir) = sessionful_server();
    let (head, _) = exchange(&mut connect(&path).await, None, true, INITIALIZE).await;
    let id = session_id(&head);

    let (head, body) = exchange(&mut connect(&path).await, Some(&id), true, INITIALIZED).await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head:?} {body:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_lasts_while_one_of_its_connections_does() {
    let (_child, path, _dir) = sessionful_server();
    let mut held = connect(&path).await;
    let (head, _) = exchange(&mut held, None, false, INITIALIZE).await;
    let id = session_id(&head);

    let (head, body) = exchange(&mut connect(&path).await, Some(&id), true, INITIALIZED).await;
    assert!(head.starts_with("HTTP/1.1 202"), "{head:?} {body:?}");
    let (head, body) = exchange(&mut held, Some(&id), false, INITIALIZED).await;
    assert!(head.starts_with("HTTP/1.1 202"), "{head:?} {body:?}");
}
