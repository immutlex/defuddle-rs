use std::error::Error;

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
    let router = defuddle_rs::mcp::DefuddleMcpServer::stateless_http_router(
        "/mcp",
        StreamableHttpServerConfig::default().with_json_response(true),
        None,
        defuddle_rs::FetchLimits {
            max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
            max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let handle = tokio::spawn(async move {
        axum::serve(defuddle_rs::mcp::ClientListener::new(listener), router)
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
        .args([
            "http",
            "--listen-stdin",
            "--max-body-bytes",
            "4194304",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "8388608",
            "--stateless",
            "--json-response",
        ])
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
        .args([
            "http",
            "--listen-stdin",
            "--max-body-bytes",
            "4194304",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "8388608",
            "--stateless",
            "--json-response",
        ])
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

/// Writes one request on `socket`.
#[cfg(unix)]
async fn send(
    socket: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    method: &str,
    session: Option<&str>,
    close: bool,
    body: &str,
) {
    use tokio::io::AsyncWriteExt;

    let session = session
        .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
        .unwrap_or_default();
    let close = if close { "Connection: close\r\n" } else { "" };
    let request = format!(
        "{method} /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{session}{close}Content-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    socket.write_all(request.as_bytes()).await.unwrap();
}

#[cfg(unix)]
async fn read_head(socket: &mut tokio::io::BufReader<tokio::net::UnixStream>) -> String {
    use tokio::io::AsyncBufReadExt;

    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(
            socket.read_line(&mut head).await.unwrap(),
            0,
            "no head: {head:?}"
        );
    }
    head
}

#[cfg(unix)]
async fn read_body(
    socket: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    head: &str,
) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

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
    String::from_utf8(content).unwrap()
}

/// Sends one POST on `socket` and returns the response head and body.
#[cfg(unix)]
async fn exchange(
    socket: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    session: Option<&str>,
    close: bool,
    body: &str,
) -> (String, String) {
    use tokio::io::AsyncReadExt;

    send(socket, "POST", session, close, body).await;
    let head = read_head(socket).await;
    let content = read_body(socket, &head).await;
    if close {
        // The server's end of stream: it has let this connection go.
        socket.read_to_end(&mut Vec::new()).await.unwrap();
    }
    (head, content)
}

/// Closes this end and reads to the server's end of stream.
#[cfg(unix)]
async fn leave(mut socket: tokio::io::BufReader<tokio::net::UnixStream>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    socket.get_mut().shutdown().await.unwrap();
    // A reset ends the stream as well as an orderly close does.
    let _ = socket.read_to_end(&mut Vec::new()).await;
}

/// A sessionful server on an inherited Unix listener, its socket path and the
/// directory that holds it.
#[cfg(unix)]
fn sessionful_server(
    arguments: &[&str],
    broker: Option<&std::path::Path>,
) -> (tokio::process::Child, std::path::PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let fd: std::os::fd::OwnedFd = listener.into();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"));
    command
        .args([
            "http",
            "--listen-stdin",
            "--max-body-bytes",
            "4194304",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "8388608",
        ])
        .args(arguments)
        .stdin(std::process::Stdio::from(fd))
        .kill_on_drop(true);
    if let Some(broker) = broker {
        command.env("KAGMUS_BROKER_SOCKET", broker);
    }
    (command.spawn().unwrap(), path, dir)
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
const PING: &str = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
#[cfg(unix)]
const FETCH: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_url_markdown","arguments":{"url":"https://approved.example/article"}}}"#;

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

/// Initializes on a connection that closes, and returns the session.
#[cfg(unix)]
async fn initialize(path: &std::path::Path) -> String {
    let (head, _) = exchange(&mut connect(path).await, None, true, INITIALIZE).await;
    session_id(&head)
}

/// The status line of a ping for `session` on a connection of its own.
#[cfg(unix)]
async fn ping(path: &std::path::Path, session: &str) -> String {
    let (head, _) = exchange(&mut connect(path).await, Some(session), true, PING).await;
    head.lines().next().unwrap().to_owned()
}

#[cfg(unix)]
#[tokio::test]
async fn a_client_that_only_posts_on_separate_connections_keeps_its_session() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "8"], None);
    let id = initialize(&path).await;

    let (head, body) = exchange(&mut connect(&path).await, Some(&id), true, INITIALIZED).await;
    assert!(head.starts_with("HTTP/1.1 202"), "{head:?} {body:?}");
    assert!(ping(&path, &id).await.contains("200"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_listening_session_ends_with_its_last_connection() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "8"], None);
    let id = initialize(&path).await;
    let mut stream = connect(&path).await;
    send(&mut stream, "GET", Some(&id), false, "").await;
    assert!(read_head(&mut stream).await.starts_with("HTTP/1.1 200"));
    leave(stream).await;

    assert!(ping(&path, &id).await.contains("404"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_listening_session_lasts_while_one_of_its_connections_does() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "8"], None);
    let mut held = connect(&path).await;
    let (head, _) = exchange(&mut held, None, false, INITIALIZE).await;
    let id = session_id(&head);
    let mut stream = connect(&path).await;
    send(&mut stream, "GET", Some(&id), false, "").await;
    assert!(read_head(&mut stream).await.starts_with("HTTP/1.1 200"));
    leave(stream).await;

    let (head, body) = exchange(&mut held, Some(&id), false, PING).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?} {body:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn delete_ends_a_session() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "8"], None);
    let id = initialize(&path).await;
    let mut socket = connect(&path).await;
    send(&mut socket, "DELETE", Some(&id), true, "").await;
    assert!(read_head(&mut socket).await.starts_with("HTTP/1.1 2"));

    assert!(ping(&path, &id).await.contains("404"));
}

#[cfg(unix)]
#[tokio::test]
async fn at_the_limit_the_session_longest_without_a_connection_is_ended() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "2"], None);
    let first = initialize(&path).await;
    let second = initialize(&path).await;
    // The first leaves a connection again, after the second did.
    assert!(ping(&path, &first).await.contains("200"));
    let third = initialize(&path).await;

    assert!(ping(&path, &second).await.contains("404"));
    assert!(ping(&path, &first).await.contains("200"));
    assert!(ping(&path, &third).await.contains("200"));
}

#[cfg(unix)]
#[tokio::test]
async fn at_the_limit_a_new_client_is_refused_while_every_session_is_connected() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "1"], None);
    let mut held = connect(&path).await;
    let (head, _) = exchange(&mut held, None, false, INITIALIZE).await;
    let id = session_id(&head);

    let (head, body) = exchange(&mut connect(&path).await, None, true, INITIALIZE).await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head:?} {body:?}");
    assert!(body.contains("--max-sessions"), "{body:?}");

    let (head, body) = exchange(&mut held, Some(&id), false, PING).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?} {body:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_with_a_running_request_is_never_ended() {
    let broker_dir = tempfile::tempdir().unwrap();
    let broker_path = broker_dir.path().join("broker.sock");
    let broker = tokio::net::UnixListener::bind(&broker_path).unwrap();
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "1"], Some(&broker_path));
    let id = initialize(&path).await;

    let mut running = connect(&path).await;
    send(&mut running, "POST", Some(&id), false, FETCH).await;
    // The fetch is running for as long as the broker keeps its connection.
    let (_fetching, _) = broker.accept().await.unwrap();
    leave(running).await;

    let (head, body) = exchange(&mut connect(&path).await, None, true, INITIALIZE).await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head:?} {body:?}");
    assert!(body.contains("running request"), "{body:?}");
}

/// The refusal comes from reading the arguments, before the socket is looked at:
/// the connected stream stops a build that has a default from serving.
#[cfg(unix)]
#[tokio::test]
async fn a_sessionful_server_without_a_session_limit_is_refused_by_name() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let (server_end, _client_end) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"))
        .args([
            "http",
            "--listen-stdin",
            "--max-body-bytes",
            "4194304",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "8388608",
        ])
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(server_end)))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let first = stderr.next_line().await.unwrap();
    assert!(
        first
            .as_deref()
            .is_some_and(|line| line.contains("--max-sessions")),
        "the missing limit must be named; first stderr line: {first:?}"
    );
    assert!(!child.wait().await.unwrap().success());
}

#[cfg(unix)]
#[tokio::test]
async fn a_client_that_closes_its_stream_and_goes_on_posting_keeps_its_session() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "8"], None);
    let mut posting = connect(&path).await;
    let (head, _) = exchange(&mut posting, None, false, INITIALIZE).await;
    let id = session_id(&head);
    let mut stream = connect(&path).await;
    send(&mut stream, "GET", Some(&id), false, "").await;
    assert!(read_head(&mut stream).await.starts_with("HTTP/1.1 200"));
    leave(stream).await;

    let (head, body) = exchange(&mut posting, Some(&id), false, PING).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?} {body:?}");
    leave(posting).await;
    assert!(ping(&path, &id).await.contains("200"));
}

/// Served the plainest way, the library's sessionful server still holds its limit.
#[tokio::test]
async fn an_embedded_server_keeps_to_its_session_limit() -> Result<(), Box<dyn Error>> {
    let router = defuddle_rs::mcp::DefuddleMcpServer::streamable_http_router(
        "/mcp",
        StreamableHttpServerConfig::default(),
        None,
        std::num::NonZeroUsize::MIN,
        defuddle_rs::FetchLimits {
            max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
            max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
        },
        defuddle_rs::mcp::OutcomeLimits {
            kept_outcomes: std::num::NonZeroUsize::MIN,
            kept_outcome_bytes: std::num::NonZeroUsize::MIN,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(defuddle_rs::mcp::ClientListener::new(listener), router)
            .await
            .expect("http server should run");
    });

    let url = format!("http://{address}/mcp");
    let first = DummyClient
        .serve(StreamableHttpClientTransport::from_uri(url.clone()))
        .await?;
    let second = DummyClient
        .serve(StreamableHttpClientTransport::from_uri(url))
        .await;
    assert!(
        second.is_err(),
        "a second session was kept beside the first"
    );

    first.cancel().await?;
    server.abort();
    let _ = server.await;
    Ok(())
}

/// A Unix socket whose closing the test holds: it says that the server is
/// closing it, and stays open until the test lets it go.
#[cfg(unix)]
struct HeldSocket {
    socket: tokio::net::UnixStream,
    hold: Option<Hold>,
}

#[cfg(unix)]
struct Hold {
    closing: tokio::sync::oneshot::Sender<()>,
    released: std::sync::mpsc::Receiver<()>,
}

#[cfg(unix)]
impl Drop for HeldSocket {
    fn drop(&mut self) {
        if let Some(hold) = self.hold.take() {
            let _ = hold.closing.send(());
            // An error says the test is over, and the socket may close.
            tokio::task::block_in_place(|| {
                let _ = hold.released.recv();
            });
        }
    }
}

#[cfg(unix)]
impl defuddle_rs::mcp::ClientSocket for HeldSocket {
    /// A Unix socket: there is nothing to ask for.
    fn keep_alive(&self) {}
}

#[cfg(unix)]
impl tokio::io::AsyncRead for HeldSocket {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.socket).poll_read(context, buffer)
    }
}

#[cfg(unix)]
impl tokio::io::AsyncWrite for HeldSocket {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.socket).poll_write(context, buffer)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.socket).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.socket).poll_shutdown(context)
    }
}

/// Holds the closing of the second connection it accepts.
#[cfg(unix)]
struct HoldingListener {
    listener: tokio::net::UnixListener,
    accepted: usize,
    hold: Option<Hold>,
}

#[cfg(unix)]
impl axum::serve::Listener for HoldingListener {
    type Io = HeldSocket;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (socket, address) = axum::serve::Listener::accept(&mut self.listener).await;
        self.accepted += 1;
        let hold = if self.accepted == 2 {
            self.hold.take()
        } else {
            None
        };
        (HeldSocket { socket, hold }, address)
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// What the server knows of a listening stream it knows before the stream's
/// socket closes, so a request the client sends afterwards comes after it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closing_stream_is_known_before_its_socket_closes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("held.sock");
    let (closing_sender, closing) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let listener = HoldingListener {
        listener: tokio::net::UnixListener::bind(&path).unwrap(),
        accepted: 0,
        hold: Some(Hold {
            closing: closing_sender,
            released,
        }),
    };
    let router = defuddle_rs::mcp::DefuddleMcpServer::streamable_http_router(
        "/mcp",
        StreamableHttpServerConfig::default(),
        None,
        std::num::NonZeroUsize::MIN,
        defuddle_rs::FetchLimits {
            max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
            max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
        },
        defuddle_rs::mcp::OutcomeLimits {
            kept_outcomes: std::num::NonZeroUsize::MIN,
            kept_outcome_bytes: std::num::NonZeroUsize::MIN,
        },
    );
    let server = tokio::spawn(async move {
        axum::serve(defuddle_rs::mcp::ClientListener::new(listener), router)
            .await
            .expect("http server should run");
    });

    let mut posts = connect(&path).await;
    let (head, _) = exchange(&mut posts, None, false, INITIALIZE).await;
    let id = session_id(&head);
    let mut stream = connect(&path).await;
    send(&mut stream, "GET", Some(&id), false, "").await;
    assert!(read_head(&mut stream).await.starts_with("HTTP/1.1 200"));
    drop(stream);
    closing.await.unwrap();

    // The server is closing the stream's socket and has not closed it. The
    // client goes on, which keeps its session.
    let (head, _) = exchange(&mut posts, Some(&id), false, PING).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?}");
    release.send(()).unwrap();
    leave(posts).await;

    assert!(ping(&path, &id).await.contains("200"));
    server.abort();
    let _ = server.await;
}

/// A stream the server itself ends was not cut: the session is kept when the
/// client's last connection closes.
#[cfg(unix)]
#[tokio::test]
async fn a_stream_the_server_ends_leaves_the_session_without_its_client() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "8"], None);
    let mut posts = connect(&path).await;
    let (head, _) = exchange(&mut posts, None, false, INITIALIZE).await;
    let id = session_id(&head);

    // The client has listened, and goes on without that stream.
    let mut stream = connect(&path).await;
    send(&mut stream, "GET", Some(&id), false, "").await;
    assert!(read_head(&mut stream).await.starts_with("HTTP/1.1 200"));
    leave(stream).await;
    let (head, _) = exchange(&mut posts, Some(&id), false, PING).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?}");

    // It resumes after an event the server never sent, and the server ends
    // that stream at once.
    let mut resumed = connect(&path).await;
    let request = format!(
        "GET /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nMcp-Session-Id: {id}\r\nLast-Event-ID: never-sent\r\nConnection: close\r\n\r\n"
    );
    resumed.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    resumed.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
    leave(posts).await;

    assert!(ping(&path, &id).await.contains("200"));
}

/// A resume of the listening stream is listening, whether or not this server saw
/// the stream it resumes.
#[cfg(unix)]
#[tokio::test]
async fn a_resumed_listening_stream_counts_as_listening() {
    use tokio::io::AsyncWriteExt;

    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "8"], None);
    let id = initialize(&path).await;
    let mut resumed = connect(&path).await;
    // An event ID that names no request is the listening stream's.
    let request = format!(
        "GET /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nMcp-Session-Id: {id}\r\nLast-Event-ID: 0\r\n\r\n"
    );
    resumed.write_all(request.as_bytes()).await.unwrap();
    assert!(read_head(&mut resumed).await.starts_with("HTTP/1.1 200"));
    leave(resumed).await;

    assert!(ping(&path, &id).await.contains("404"));
}

// In the tests below `proxy` stands for a proxy's pooled connection: the clients'
// requests go over it and it stays open whatever becomes of them. `leave` returns
// once the server has seen a stream cut.

/// Initializes on a connection that stays open.
#[cfg(unix)]
async fn initialize_on(socket: &mut tokio::io::BufReader<tokio::net::UnixStream>) -> String {
    let (head, _) = exchange(socket, None, false, INITIALIZE).await;
    session_id(&head)
}

/// The status line of a ping for `session` on a connection that stays open.
#[cfg(unix)]
async fn ping_on(
    socket: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    session: &str,
) -> String {
    let (head, _) = exchange(socket, Some(session), false, PING).await;
    head.lines().next().unwrap().to_owned()
}

/// Opens `session`'s listening stream on a connection of its own.
#[cfg(unix)]
async fn listen(
    path: &std::path::Path,
    session: &str,
) -> tokio::io::BufReader<tokio::net::UnixStream> {
    let mut stream = connect(path).await;
    send(&mut stream, "GET", Some(session), false, "").await;
    assert!(read_head(&mut stream).await.starts_with("HTTP/1.1 200"));
    stream
}

#[cfg(unix)]
#[tokio::test]
async fn at_the_limit_the_session_cut_longest_ago_is_ended() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "2"], None);
    let mut proxy = connect(&path).await;
    let older = initialize_on(&mut proxy).await;
    let newer = initialize_on(&mut proxy).await;
    let older_stream = listen(&path, &older).await;
    let newer_stream = listen(&path, &newer).await;
    // The one made last is the one cut first.
    leave(newer_stream).await;
    leave(older_stream).await;

    let third = initialize(&path).await;

    assert!(ping_on(&mut proxy, &newer).await.contains("404"));
    assert!(ping_on(&mut proxy, &older).await.contains("200"));
    assert!(ping_on(&mut proxy, &third).await.contains("200"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_without_a_connection_is_ended_before_a_cut_one() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "2"], None);
    let mut proxy = connect(&path).await;
    let cut = initialize_on(&mut proxy).await;
    leave(listen(&path, &cut).await).await;
    // Left without a connection, after the other's stream was cut.
    let left = initialize(&path).await;

    let mut held = connect(&path).await;
    initialize_on(&mut held).await;
    assert!(ping(&path, &left).await.contains("404"));
    // Only the cut one is left to take.
    initialize(&path).await;
    assert!(ping_on(&mut proxy, &cut).await.contains("404"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_cut_session_with_a_running_request_is_ended_only_once_it_is_answered() {
    let broker_dir = tempfile::tempdir().unwrap();
    let broker_path = broker_dir.path().join("broker.sock");
    let broker = tokio::net::UnixListener::bind(&broker_path).unwrap();
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "1"], Some(&broker_path));
    let mut proxy = connect(&path).await;
    let id = initialize_on(&mut proxy).await;
    let stream = listen(&path, &id).await;
    send(&mut proxy, "POST", Some(&id), false, FETCH).await;
    let answer = read_head(&mut proxy).await;
    // The fetch is running for as long as the broker keeps its connection.
    let (fetching, _) = broker.accept().await.unwrap();
    leave(stream).await;

    let (head, body) = exchange(&mut connect(&path).await, None, true, INITIALIZE).await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head:?} {body:?}");

    drop(fetching);
    read_body(&mut proxy, &answer).await;
    initialize(&path).await;
    assert!(ping_on(&mut proxy, &id).await.contains("404"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_cut_session_that_has_sent_something_since_is_not_ended() {
    let (_child, path, _dir) = sessionful_server(&["--max-sessions", "1"], None);
    let mut proxy = connect(&path).await;
    let id = initialize_on(&mut proxy).await;
    leave(listen(&path, &id).await).await;
    assert!(ping_on(&mut proxy, &id).await.contains("200"));

    let (head, body) = exchange(&mut connect(&path).await, None, true, INITIALIZE).await;

    assert!(head.starts_with("HTTP/1.1 503"), "{head:?} {body:?}");
    assert!(ping_on(&mut proxy, &id).await.contains("200"));
}

/// A call that saves a page: a write.
#[cfg(unix)]
const SAVE: &str = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"fetch_and_save_markdown","arguments":{"url":"https://approved.example/article","output_path":"a.md"}}}"#;

/// Starts a save for `session` whose client goes away once its fetch runs, and
/// returns the broker's end of that fetch, which is over when this is dropped.
#[cfg(unix)]
async fn abandoned_save(
    path: &std::path::Path,
    broker: &tokio::net::UnixListener,
    session: &str,
) -> tokio::net::UnixStream {
    let mut client = connect(path).await;
    send(&mut client, "POST", Some(session), false, SAVE).await;
    let (fetching, _) = broker.accept().await.unwrap();
    leave(client).await;
    fetching
}

/// `POST /mcp/outcome` for request 4 of `session`.
#[cfg(unix)]
async fn outcome(path: &std::path::Path, session: &str) -> (String, String) {
    use tokio::io::AsyncWriteExt;

    let mut socket = connect(path).await;
    let body = format!(r#"{{"sessionId":"{session}","requestId":4}}"#);
    let request = format!(
        "POST /mcp/outcome HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let head = read_head(&mut socket).await;
    let told = read_body(&mut socket, &head).await;
    (head, told)
}

#[cfg(unix)]
#[tokio::test]
async fn a_write_whose_client_vanished_gives_up_its_place_and_is_read_by_its_id() {
    let broker_dir = tempfile::tempdir().unwrap();
    let broker_path = broker_dir.path().join("broker.sock");
    let broker = tokio::net::UnixListener::bind(&broker_path).unwrap();
    let workspace = broker_dir.path().to_str().unwrap();
    let (_child, path, _dir) = sessionful_server(
        &["--max-sessions", "2", "--workspace-root", workspace],
        Some(&broker_path),
    );
    let mut sessions = Vec::new();
    let mut fetches = Vec::new();
    for _ in 0..2 {
        let id = initialize(&path).await;
        fetches.push(abandoned_save(&path, &broker, &id).await);
        sessions.push(id);
    }
    let (head, body) = exchange(&mut connect(&path).await, None, true, INITIALIZE).await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head:?} {body:?}");

    // Each fetch fails, which ends its save.
    drop(fetches);

    for id in &sessions {
        let (head, told) = outcome(&path, id).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head:?} {told:?}");
        assert!(
            told.starts_with(r#"{"state":"ended","error":true,"answer":"#),
            "{told:?}"
        );
    }
    initialize(&path).await;
    initialize(&path).await;
    let (head, body) = exchange(&mut connect(&path).await, Some(&sessions[0]), true, PING).await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head:?}");
    assert!(body.contains("POST <endpoint>/outcome"), "{body:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_full_store_drops_the_outcome_kept_longest_and_keeps_no_large_answer() {
    let broker_dir = tempfile::tempdir().unwrap();
    let broker_path = broker_dir.path().join("broker.sock");
    let broker = tokio::net::UnixListener::bind(&broker_path).unwrap();
    let workspace = broker_dir.path().to_str().unwrap();
    let (_child, path, _dir) = sessionful_server(
        &[
            "--max-sessions",
            "8",
            "--workspace-root",
            workspace,
            "--kept-outcomes",
            "1",
            "--kept-outcome-bytes",
            "1",
        ],
        Some(&broker_path),
    );
    let first = initialize(&path).await;
    let second = initialize(&path).await;
    for id in [&first, &second] {
        drop(abandoned_save(&path, &broker, id).await);
        // Answered once the save is over.
        let (head, told) = outcome(&path, id).await;
        assert!(
            told.contains("ended, with an error: answer too large to keep"),
            "{head:?} {told:?}"
        );
    }

    let (head, told) = outcome(&path, &first).await;

    assert!(head.starts_with("HTTP/1.1 404"), "{head:?} {told:?}");
    assert!(
        told.contains("does not say that nothing was written"),
        "{told:?}"
    );
}

/// A save by request `request`, a JSON value.
#[cfg(unix)]
fn save(request: &str) -> String {
    SAVE.replacen(r#""id":4"#, &format!(r#""id":{request}"#), 1)
}

/// The broker's end of the next fetch. A server that exits instead fails the
/// test rather than leaving it waiting.
#[cfg(unix)]
async fn next_fetch(
    broker: &tokio::net::UnixListener,
    child: &mut tokio::process::Child,
) -> tokio::net::UnixStream {
    tokio::select! {
        fetch = broker.accept() => fetch.unwrap().0,
        status = child.wait() => panic!("defuddle-mcp exited: {status:?}"),
    }
}

/// Answers the fetch on `fetch` with a page, so that its save succeeds.
#[cfg(unix)]
async fn serve_page(mut fetch: tokio::net::UnixStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    assert_ne!(fetch.read(&mut [0; 8192]).await.unwrap(), 0);
    let page = "<html><head><title>T</title></head><body><article><p>words of the page</p></article></body></html>";
    let answer = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{page}",
        page.len(),
    );
    fetch.write_all(answer.as_bytes()).await.unwrap();
}

/// Sends a read of request `request` of `session` under `host`.
#[cfg(unix)]
async fn ask(
    path: &std::path::Path,
    host: &str,
    session: &str,
    request: &str,
) -> tokio::io::BufReader<tokio::net::UnixStream> {
    use tokio::io::AsyncWriteExt;

    let mut socket = connect(path).await;
    let body = format!(r#"{{"sessionId":"{session}","requestId":{request}}}"#);
    let asked = format!(
        "POST /mcp/outcome HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    socket.write_all(asked.as_bytes()).await.unwrap();
    socket
}

#[cfg(unix)]
async fn answer_on(socket: &mut tokio::io::BufReader<tokio::net::UnixStream>) -> (String, String) {
    let head = read_head(socket).await;
    let told = read_body(socket, &head).await;
    (head, told)
}

#[cfg(unix)]
async fn outcome_of(path: &std::path::Path, session: &str, request: &str) -> (String, String) {
    answer_on(&mut ask(path, "localhost", session, request).await).await
}

/// A sessionful server that fetches through a broker the test holds.
#[cfg(unix)]
struct Saving {
    child: tokio::process::Child,
    path: std::path::PathBuf,
    broker: tokio::net::UnixListener,
    session: String,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

#[cfg(unix)]
async fn saving(arguments: &[&str]) -> Saving {
    let workspace = tempfile::tempdir().unwrap();
    let socket = workspace.path().join("broker.sock");
    let broker = tokio::net::UnixListener::bind(&socket).unwrap();
    let root = workspace.path().to_str().unwrap().to_owned();
    let mut all = vec!["--max-sessions", "8", "--workspace-root", &root];
    all.extend_from_slice(arguments);
    let (child, path, dir) = sessionful_server(&all, Some(&socket));
    let session = initialize(&path).await;
    Saving {
        child,
        path,
        broker,
        session,
        _dirs: (workspace, dir),
    }
}

/// Runs the save `request` of `session` to success, its client present.
#[cfg(unix)]
async fn saved(server: &mut Saving, session: &str, request: &str) {
    let mut client = connect(&server.path).await;
    send(&mut client, "POST", Some(session), true, &save(request)).await;
    serve_page(next_fetch(&server.broker, &mut server.child).await).await;
    let (head, body) = answer_on(&mut client).await;
    assert!(body.contains("Saved "), "{head:?} {body:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_successful_write_is_read_back() {
    let mut server = saving(&[]).await;
    let session = server.session.clone();
    saved(&mut server, &session, "4").await;

    let (head, told) = outcome_of(&server.path, &session, "4").await;

    assert!(head.starts_with("HTTP/1.1 200"), "{head:?} {told:?}");
    assert!(
        told.starts_with(r#"{"state":"ended","error":false,"answer":"#),
        "{told:?}"
    );
    assert!(told.contains("Saved "), "{told:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_read_of_a_running_write_is_answered_when_it_ends_and_its_id_is_not_taken_again() {
    let mut server = saving(&[]).await;
    let mut client = connect(&server.path).await;
    send(&mut client, "POST", Some(&server.session), true, SAVE).await;
    let fetch = next_fetch(&server.broker, &mut server.child).await;

    let mut second = connect(&server.path).await;
    send(&mut second, "POST", Some(&server.session), true, SAVE).await;
    let head = read_head(&mut second).await;
    assert!(head.starts_with("HTTP/1.1 409"), "{head:?}");

    let mut read = ask(&server.path, "localhost", &server.session, "4").await;
    serve_page(fetch).await;

    let (head, told) = answer_on(&mut read).await;
    assert!(
        told.starts_with(r#"{"state":"ended","error":false,"#),
        "{head:?} {told:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_cancelled_write_is_kept_as_ended_with_an_error() {
    let mut server = saving(&[]).await;
    let mut client = connect(&server.path).await;
    send(&mut client, "POST", Some(&server.session), false, SAVE).await;
    // Held: the fetch ends because the call is cancelled.
    let _fetch = next_fetch(&server.broker, &mut server.child).await;
    let cancel = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}"#;
    let (head, body) = exchange(
        &mut connect(&server.path).await,
        Some(&server.session),
        true,
        cancel,
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 202"), "{head:?} {body:?}");

    let (head, told) = outcome_of(&server.path, &server.session, "4").await;

    assert!(
        told.starts_with(r#"{"state":"ended","error":true,"#),
        "{head:?} {told:?}"
    );
    assert!(told.contains("request cancelled"), "{told:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_write_is_told_as_refused_and_not_as_the_older_one() {
    use tokio::io::AsyncWriteExt;

    let mut server = saving(&[]).await;
    let session = server.session.clone();
    saved(&mut server, &session, "4").await;
    let mut socket = connect(&server.path).await;
    // No Accept: the MCP service refuses it before any tool.
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nMcp-Session-Id: {session}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{SAVE}",
        SAVE.len(),
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let head = read_head(&mut socket).await;
    assert!(head.starts_with("HTTP/1.1 406"), "{head:?}");

    let (head, told) = outcome_of(&server.path, &session, "4").await;

    assert!(head.starts_with("HTTP/1.1 200"), "{head:?} {told:?}");
    assert!(told.contains(r#""state":"refused""#), "{told:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_name_the_server_does_not_list_is_not_kept() {
    let server = saving(&[]).await;
    let call = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}"#;
    exchange(
        &mut connect(&server.path).await,
        Some(&server.session),
        true,
        call,
    )
    .await;

    let (head, told) = outcome_of(&server.path, &server.session, "4").await;

    assert!(head.starts_with("HTTP/1.1 404"), "{head:?} {told:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_request_id_longer_than_an_outcome_is_refused() {
    let server = saving(&["--kept-outcome-bytes", "8"]).await;
    let mut client = connect(&server.path).await;
    send(
        &mut client,
        "POST",
        Some(&server.session),
        true,
        &save(r#""a-long-request-id""#),
    )
    .await;

    let head = read_head(&mut client).await;

    assert!(head.starts_with("HTTP/1.1 400"), "{head:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn an_outcome_is_not_read_under_another_host_name() {
    let server = saving(&[]).await;

    let (head, told) =
        answer_on(&mut ask(&server.path, "attacker.example", &server.session, "4").await).await;

    assert!(head.starts_with("HTTP/1.1 403"), "{head:?} {told:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_full_store_takes_from_the_session_that_holds_the_most() {
    let mut server = saving(&["--kept-outcomes", "2"]).await;
    let busy = server.session.clone();
    let quiet = initialize(&server.path).await;
    saved(&mut server, &quiet, "4").await;
    saved(&mut server, &busy, "4").await;
    saved(&mut server, &busy, "5").await;

    let (head, _) = outcome_of(&server.path, &quiet, "4").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?}");
    let (head, _) = outcome_of(&server.path, &busy, "4").await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head:?}");
    let (head, _) = outcome_of(&server.path, &busy, "5").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_write_makes_way_before_an_ended_one() {
    use tokio::io::AsyncWriteExt;

    let mut server = saving(&["--kept-outcomes", "1"]).await;
    let quiet = server.session.clone();
    let busy = initialize(&server.path).await;
    saved(&mut server, &quiet, "4").await;
    let mut socket = connect(&server.path).await;
    // No Accept: the MCP service refuses it before any tool.
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nMcp-Session-Id: {busy}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{SAVE}",
        SAVE.len(),
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let head = read_head(&mut socket).await;
    assert!(head.starts_with("HTTP/1.1 406"), "{head:?}");

    let (head, told) = outcome_of(&server.path, &quiet, "4").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?} {told:?}");
    let (head, told) = outcome_of(&server.path, &busy, "4").await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head:?} {told:?}");
}

/// The first line of the answer to `request`, sent to `address`.
async fn status_line(address: std::net::SocketAddr, request: &str) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let mut socket =
        tokio::io::BufReader::new(tokio::net::TcpStream::connect(address).await.unwrap());
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    line
}

/// An allowed origin that names no port takes any port, on both routes.
#[tokio::test]
async fn the_outcome_route_takes_the_origins_the_mcp_route_takes() {
    let router = defuddle_rs::mcp::DefuddleMcpServer::streamable_http_router(
        "/mcp",
        StreamableHttpServerConfig::default().with_allowed_origins(["http://app.test"]),
        None,
        std::num::NonZeroUsize::MIN,
        defuddle_rs::FetchLimits {
            max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
            max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
        },
        defuddle_rs::mcp::OutcomeLimits {
            kept_outcomes: std::num::NonZeroUsize::MIN,
            kept_outcome_bytes: std::num::NonZeroUsize::new(64).unwrap(),
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(defuddle_rs::mcp::ClientListener::new(listener), router)
            .await
            .expect("http server should run");
    });
    let post = |path: &str, origin: &str, body: &str| {
        format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        )
    };
    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
    let asked = r#"{"sessionId":"none","requestId":4}"#;

    let mcp = status_line(address, &post("/mcp", "http://app.test:8080", initialize)).await;
    let taken = status_line(
        address,
        &post("/mcp/outcome", "http://app.test:8080", asked),
    )
    .await;
    let other = status_line(address, &post("/mcp/outcome", "http://other.test", asked)).await;
    server.abort();
    let _ = server.await;

    assert!(mcp.starts_with("HTTP/1.1 200"), "{mcp:?}");
    assert!(taken.starts_with("HTTP/1.1 404"), "{taken:?}");
    assert!(other.starts_with("HTTP/1.1 403"), "{other:?}");
}
