//! That a refused request changes nothing, over the real MCP service on real
//! sockets.

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::super::session_manager;
use super::{ClientConnection, ClientListener, Sessions, hold_sessions};

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"delivery","version":"1"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
/// The most a request's body may be here.
const LIMIT: usize = 1024;

#[derive(Clone)]
struct Quiet;

impl rmcp::ServerHandler for Quiet {}

struct Served {
    addr: SocketAddr,
    sessions: Arc<Sessions>,
}

impl Served {
    async fn start() -> Self {
        let manager = session_manager();
        let max = NonZeroUsize::new(4).unwrap();
        let sessions = Sessions::new(Arc::clone(&manager), max, LIMIT);
        let service = StreamableHttpService::new(
            || Ok(Quiet),
            manager,
            StreamableHttpServerConfig::default().with_legacy_session_mode(true),
        );
        let router = Router::new()
            .nest_service("/mcp", service)
            .layer(from_fn_with_state(Arc::clone(&sessions), hold_sessions))
            .into_make_service_with_connect_info::<ClientConnection>();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(ClientListener::new(listener), router)
                .await
                .expect("the server runs");
        });
        Self { addr, sessions }
    }

    /// A session, the connection that made it, and the header that names it.
    async fn session(&self) -> (Client, String) {
        let mut client = Client::connect(self.addr).await;
        client.send("POST", "", INITIALIZE).await.end().await;
        let id = client
            .head
            .lines()
            .find_map(|line| line.strip_prefix("mcp-session-id: "))
            .expect("a session id");
        let session = format!("mcp-session-id: {id}\r\n");
        client.send("POST", &session, INITIALIZED).await.end().await;
        (client, session)
    }

    fn connections(&self) -> usize {
        let kept = self.sessions.kept();
        kept.sessions.values().map(|s| s.connections.len()).sum()
    }
}

/// One connection, and the head of the answer to its last request.
struct Client {
    socket: BufReader<TcpStream>,
    head: String,
}

impl Client {
    async fn connect(addr: SocketAddr) -> Self {
        Self {
            socket: BufReader::new(TcpStream::connect(addr).await.unwrap()),
            head: String::new(),
        }
    }

    /// Sends a request and reads the head of its answer.
    async fn send(&mut self, method: &str, headers: &str, message: &str) -> &mut Self {
        let request = format!(
            "{method} /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n{headers}\
             Content-Length: {}\r\n\r\n{message}",
            message.len()
        );
        self.socket.write_all(request.as_bytes()).await.unwrap();
        self.head.clear();
        while !self.head.ends_with("\r\n\r\n") {
            assert_ne!(self.socket.read_line(&mut self.head).await.unwrap(), 0);
        }
        self
    }

    /// Reads the body to its end.
    async fn end(&mut self) {
        if self.head.contains("transfer-encoding: chunked") {
            loop {
                let mut size = String::new();
                assert_ne!(self.socket.read_line(&mut size).await.unwrap(), 0, "broke");
                let size = usize::from_str_radix(size.trim(), 16).unwrap();
                let mut chunk = vec![0; size + 2];
                self.socket.read_exact(&mut chunk).await.unwrap();
                if size == 0 {
                    return;
                }
            }
        }
        let length = self
            .head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |length| length.parse().unwrap());
        let mut body = vec![0; length];
        self.socket.read_exact(&mut body).await.unwrap();
    }
}

#[tokio::test]
async fn a_refused_request_changes_nothing() {
    let served = Served::start().await;
    let (_kept, session) = served.session().await;
    let mut other = Client::connect(served.addr).await;
    let long = "x".repeat(LIMIT + 1);
    other.send("POST", &session, &long).await;
    assert!(other.head.starts_with("HTTP/1.1 413"), "{}", other.head);
    assert_eq!(served.connections(), 1);
}
