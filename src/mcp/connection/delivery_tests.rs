//! What releases an owed answer, over the real MCP service on real sockets.

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::Response;
use hyper::body::Frame;
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::super::session_manager;
use super::{ClientConnection, ClientListener, Sessions, hold_sessions};

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"delivery","version":"1"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const CALL: &str =
    r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"wait","arguments":{}}}"#;
const CANCEL: &str =
    r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}"#;
/// The most a request's body may be here.
const LIMIT: usize = 1024;

/// A tool that answers when the test says so.
#[derive(Clone)]
struct Waiting(mpsc::UnboundedSender<oneshot::Sender<()>>);

impl rmcp::ServerHandler for Waiting {
    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let (go, told) = oneshot::channel();
        self.0.send(go).expect("the test is waiting");
        let _ = told.await;
        // Longer than any request may be here.
        let text = "x".repeat(2 * LIMIT);
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

/// A body, one byte to a frame.
struct Bytewise {
    body: Body,
    rest: Bytes,
}

impl HttpBody for Bytewise {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        while self.rest.is_empty() {
            match std::task::ready!(Pin::new(&mut self.body).poll_frame(context)) {
                Some(Ok(frame)) => self.rest = frame.into_data().unwrap_or_default(),
                other => return Poll::Ready(other),
            }
        }
        let byte = self.rest.split_to(1);
        Poll::Ready(Some(Ok(Frame::data(byte))))
    }
}

async fn one_byte_at_a_time(response: Response) -> Response {
    response.map(|body| {
        Body::new(Bytewise {
            body,
            rest: Bytes::new(),
        })
    })
}

struct Served {
    addr: SocketAddr,
    sessions: Arc<Sessions>,
    calls: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
}

impl Served {
    async fn start(cut_into_bytes: bool) -> Self {
        let manager = session_manager();
        let max = NonZeroUsize::new(4).unwrap();
        let sessions = Sessions::new(Arc::clone(&manager), max, LIMIT);
        let (called, calls) = mpsc::unbounded_channel();
        let service = StreamableHttpService::new(
            move || Ok(Waiting(called.clone())),
            manager,
            StreamableHttpServerConfig::default().with_legacy_session_mode(true),
        );
        let mut router = Router::new().nest_service("/mcp", service);
        if cut_into_bytes {
            router = router.layer(map_response(one_byte_at_a_time));
        }
        let router = router
            .layer(from_fn_with_state(Arc::clone(&sessions), hold_sessions))
            .into_make_service_with_connect_info::<ClientConnection>();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(ClientListener::new(listener), router)
                .await
                .expect("the server runs");
        });
        Self {
            addr,
            sessions,
            calls,
        }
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

    /// A running call, its stream read to its first event, and what ends it.
    async fn call(&mut self, session: &str) -> (Client, String, oneshot::Sender<()>) {
        let mut call = Client::connect(self.addr).await;
        call.send("POST", session, CALL).await.until("\n\n").await;
        let event = call
            .body
            .lines()
            .find_map(|line| line.strip_prefix("id:"))
            .expect("an event id")
            .trim()
            .to_owned();
        let go = self.calls.recv().await.expect("the tool is called");
        (call, event, go)
    }

    async fn resume(&self, session: &str, event: &str) -> Client {
        let mut resumed = Client::connect(self.addr).await;
        let headers = format!("{session}Last-Event-ID: {event}\r\n");
        resumed.send("GET", &headers, "").await;
        resumed
    }

    fn owed(&self) -> usize {
        let kept = self.sessions.kept();
        kept.sessions.values().map(|s| s.owed.len()).sum()
    }

    fn connections(&self) -> usize {
        let kept = self.sessions.kept();
        kept.sessions.values().map(|s| s.connections.len()).sum()
    }
}

/// One connection, and the answer to its last request as far as it was read.
struct Client {
    socket: BufReader<TcpStream>,
    head: String,
    body: String,
}

impl Client {
    async fn connect(addr: SocketAddr) -> Self {
        Self {
            socket: BufReader::new(TcpStream::connect(addr).await.unwrap()),
            head: String::new(),
            body: String::new(),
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
        self.body.clear();
        while !self.head.ends_with("\r\n\r\n") {
            assert_ne!(self.socket.read_line(&mut self.head).await.unwrap(), 0);
        }
        self
    }

    /// Reads one chunk of the body; `false` at its end.
    async fn chunk(&mut self) -> bool {
        let mut size = String::new();
        assert_ne!(self.socket.read_line(&mut size).await.unwrap(), 0, "broke");
        let size = usize::from_str_radix(size.trim(), 16).unwrap();
        let mut chunk = vec![0; size + 2];
        self.socket.read_exact(&mut chunk).await.unwrap();
        self.body
            .push_str(std::str::from_utf8(&chunk[..size]).unwrap());
        size > 0
    }

    async fn until(&mut self, text: &str) {
        while !self.body.contains(text) {
            assert!(self.chunk().await, "ended without {text:?}: {}", self.body);
        }
    }

    async fn end(&mut self) {
        if self.head.contains("transfer-encoding: chunked") {
            while self.chunk().await {}
            return;
        }
        let length = self
            .head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |length| length.parse().unwrap());
        let mut body = vec![0; length];
        self.socket.read_exact(&mut body).await.unwrap();
    }

    /// Returns once the server has let this connection go.
    async fn leave(mut self) {
        self.socket.get_mut().shutdown().await.unwrap();
        // A reset ends it as well as a close does.
        let _ = self.socket.read_to_end(&mut Vec::new()).await;
    }
}

/// The resume makes rmcp end the call's first stream, which never carried the
/// answer.
#[tokio::test]
async fn an_answer_is_owed_until_a_stream_carries_it() {
    let mut served = Served::start(false).await;
    let (_kept, session) = served.session().await;
    let (mut call, event, go) = served.call(&session).await;
    let mut resumed = served.resume(&session, &event).await;
    call.end().await;
    assert_eq!(served.owed(), 1);

    go.send(()).unwrap();
    resumed.end().await;
    assert!(resumed.body.contains("\"result\""), "{}", resumed.body);
    assert_eq!(served.owed(), 0);
}

#[tokio::test]
async fn an_answer_cut_into_single_bytes_is_still_found() {
    let mut served = Served::start(true).await;
    let (_kept, session) = served.session().await;
    let (call, event, go) = served.call(&session).await;
    call.leave().await;
    let mut resumed = served.resume(&session, &event).await;
    go.send(()).unwrap();
    resumed.end().await;
    assert_eq!(served.owed(), 0);
}

#[tokio::test]
async fn a_cancelled_call_is_owed_no_more() {
    let mut served = Served::start(false).await;
    let (mut kept, session) = served.session().await;
    let (_call, _, _go) = served.call(&session).await;
    kept.send("POST", &session, CANCEL).await;
    assert!(kept.head.starts_with("HTTP/1.1 202"), "{}", kept.head);
    assert_eq!(served.owed(), 0);
}

/// A resume that carries nothing has delivered nothing: the call still runs.
#[tokio::test]
async fn an_empty_resume_releases_nothing() {
    let mut served = Served::start(false).await;
    let (_kept, session) = served.session().await;
    let (_call, event, _go) = served.call(&session).await;
    let (_, stream) = event.split_once('/').expect("a request's stream");

    served.resume(&session, "0/9999").await.end().await;
    assert_eq!(served.owed(), 1);
    // An index rmcp never reached: it finds nothing to send.
    let never = format!("99/{stream}");
    served.resume(&session, &never).await.end().await;
    assert_eq!(served.owed(), 1);
}

#[tokio::test]
async fn a_refused_request_changes_nothing() {
    let served = Served::start(false).await;
    let (_kept, session) = served.session().await;
    let mut other = Client::connect(served.addr).await;
    let long = "x".repeat(LIMIT + 1);
    other.send("POST", &session, &long).await;
    assert!(other.head.starts_with("HTTP/1.1 413"), "{}", other.head);
    assert_eq!(served.connections(), 1);
}
