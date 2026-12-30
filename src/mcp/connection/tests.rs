//! What the server records, where a client cannot see it: the order of a DELETE
//! against a request, sessions that end by themselves, and resumed answers.

use std::num::NonZeroUsize;
use std::sync::Arc;

use rmcp::transport::streamable_http_server::session::SessionManager;

use super::super::session_manager;
use super::{ClientConnection, Sessions};

const LIMIT: usize = 4_194_304;

fn sessions() -> Arc<Sessions> {
    Sessions::new(session_manager(), NonZeroUsize::MIN, LIMIT)
}

#[tokio::test]
async fn a_delete_under_a_request_leaves_the_connection_count_right() {
    let sessions = sessions();
    let (id, _worker) = sessions.manager.create_session().await.unwrap();
    let connection = ClientConnection::default();
    sessions.accept(&connection, &id, false).await.unwrap();
    // A DELETE on another connection forgets the session after this request
    // found it and before the request is recorded.
    sessions.forget(&id);
    sessions.accept(&connection, &id, false).await.unwrap();
    connection.close();

    assert_eq!(sessions.longest_unattended(), Some(id));
}

#[tokio::test]
async fn a_session_that_ended_by_itself_is_forgotten_when_asked_for() {
    let sessions = sessions();
    let (id, _worker) = sessions.manager.create_session().await.unwrap();
    let connection = ClientConnection::default();
    sessions.accept(&connection, &id, false).await.unwrap();
    sessions.manager.close_session(&id).await.unwrap();

    let after = sessions.accept(&connection, &id, false).await.unwrap();
    assert!(after.is_none());
    assert!(!sessions.kept().sessions.contains_key(&id));
    assert!(!connection.held().ids.contains(&id));
}

#[tokio::test]
async fn a_connection_lets_go_of_sessions_deleted_through_another() {
    let sessions = sessions();
    let (deleted, _first) = sessions.manager.create_session().await.unwrap();
    let (other, _second) = sessions.manager.create_session().await.unwrap();
    let connection = ClientConnection::default();
    sessions.accept(&connection, &deleted, false).await.unwrap();
    sessions.manager.close_session(&deleted).await.unwrap();
    sessions.forget(&deleted);
    sessions.accept(&connection, &other, false).await.unwrap();

    assert!(!connection.held().ids.contains(&deleted));
}

#[tokio::test]
async fn a_new_session_forgets_the_ones_that_ended_by_themselves() {
    let sessions = sessions();
    let (ended, _first) = sessions.manager.create_session().await.unwrap();
    let connection = ClientConnection::default();
    sessions.accept(&connection, &ended, false).await.unwrap();
    sessions.manager.close_session(&ended).await.unwrap();

    let (new, _second) = sessions.manager.create_session().await.unwrap();
    sessions.join(&connection, &new);
    assert!(sessions.admit(&new).await);

    assert!(!sessions.kept().sessions.contains_key(&ended));
}

#[cfg(unix)]
mod served {
    use std::future::Future;
    use std::net::SocketAddr;
    use std::num::NonZeroUsize;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use axum::Router;
    use axum::body::{Body, Bytes, HttpBody};
    use axum::extract::Request;
    use axum::http::{Method, StatusCode};
    use axum::middleware::from_fn_with_state;
    use axum::response::{IntoResponse, Response};
    use hyper::body::Frame;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
        session::{
            SessionId, SessionManager,
            local::{LocalSessionManager, SessionTransport},
        },
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;
    use tokio::sync::{mpsc, oneshot};

    use super::super::super::{DefuddleMcpServer, session_manager};
    use super::super::{ClientConnection, ClientListener, Running, Sessions, hold_sessions};
    use super::LIMIT;

    const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
    const FETCH: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_url_markdown","arguments":{"url":"https://approved.example/article"}}}"#;

    /// Sends one request on a new connection.
    async fn send(
        address: SocketAddr,
        method: &str,
        extra: &str,
        body: &str,
    ) -> BufReader<TcpStream> {
        let mut socket = BufReader::new(TcpStream::connect(address).await.unwrap());
        let request = format!(
            "{method} /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len(),
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        socket
    }

    /// Reads a response head that has `status`.
    async fn expect(socket: &mut BufReader<TcpStream>, status: u16) -> String {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(
                socket.read_line(&mut head).await.unwrap(),
                0,
                "no head: {head:?}"
            );
        }
        assert!(head.starts_with(&format!("HTTP/1.1 {status}")), "{head:?}");
        head
    }

    /// Sends one request on a new connection and reads the head of its success.
    async fn request(
        address: SocketAddr,
        method: &str,
        extra: &str,
        body: &str,
    ) -> (BufReader<TcpStream>, String) {
        let mut socket = send(address, method, extra, body).await;
        let head = expect(&mut socket, 200).await;
        (socket, head)
    }

    /// A body that holds its answer until the test gives it.
    struct Later(Option<oneshot::Receiver<&'static str>>);

    impl HttpBody for Later {
        type Data = Bytes;
        type Error = oneshot::error::RecvError;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            let Some(answer) = self.0.as_mut() else {
                return Poll::Ready(None);
            };
            let answer = std::task::ready!(Pin::new(answer).poll(context));
            self.0 = None;
            Poll::Ready(Some(answer.map(|text| Frame::data(Bytes::from(text)))))
        }
    }

    const SAVE: &str = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"fetch_and_save_markdown","arguments":{"url":"https://approved.example/article","output_path":"a.md"}}}"#;

    /// A GET, or a POST marked `x-held`, that the handler is holding: the test decides its status and, for a
    /// stream, when it ends.
    struct Get {
        status: oneshot::Sender<StatusCode>,
        end: oneshot::Sender<&'static str>,
    }

    /// One session of a server that keeps at most one, behind the real layer
    /// and listener. POSTs are answered at once; each GET, and each POST
    /// marked `x-held`, waits for the test.
    struct Held {
        manager: Arc<LocalSessionManager>,
        sessions: Arc<Sessions>,
        address: SocketAddr,
        arrived: mpsc::UnboundedReceiver<Get>,
        id: SessionId,
        _worker: SessionTransport,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for Held {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Held {
        async fn start() -> Self {
            let manager = session_manager();
            let sessions = Sessions::new(Arc::clone(&manager), NonZeroUsize::MIN, LIMIT);
            let (arrive, arrived) = mpsc::unbounded_channel::<Get>();
            let handler = move |request: Request| {
                let arrive = arrive.clone();
                async move {
                    let held = request.headers().contains_key("x-held");
                    if request.method() == Method::POST && !held {
                        return StatusCode::OK.into_response();
                    }
                    let (status, decided) = oneshot::channel();
                    let (end, ended) = oneshot::channel();
                    arrive
                        .send(Get { status, end })
                        .unwrap_or_else(|_| panic!("the test is waiting"));
                    let status = decided.await.expect("the test decides");
                    if !status.is_success() && !held {
                        return status.into_response();
                    }
                    (status, Body::new(Later(Some(ended)))).into_response()
                }
            };
            let router = Router::new()
                .fallback(handler)
                .layer(from_fn_with_state(Arc::clone(&sessions), hold_sessions))
                .into_make_service_with_connect_info::<ClientConnection>();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(ClientListener::new(listener), router)
                    .await
                    .expect("http server should run");
            });
            let (id, worker) = manager.create_session().await.unwrap();
            Self {
                manager,
                sessions,
                address,
                arrived,
                id,
                _worker: worker,
                server,
            }
        }

        /// Sends a request for the session on a connection of its own.
        async fn send(&self, method: &str) -> BufReader<TcpStream> {
            let session = format!("Mcp-Session-Id: {}\r\n", self.id);
            send(self.address, method, &session, "").await
        }

        /// A tool call that writes, held by the handler, and its client.
        async fn save(&mut self) -> (BufReader<TcpStream>, Get) {
            let marked = format!("Mcp-Session-Id: {}\r\nx-held: 1\r\n", self.id);
            let client = send(self.address, "POST", &marked, SAVE).await;
            (client, self.arrived.recv().await.unwrap())
        }

        /// A request whose answer's status is `status`, on a connection that
        /// stays open.
        async fn post(&self, status: u16) -> BufReader<TcpStream> {
            let mut socket = self.send("POST").await;
            expect(&mut socket, status).await;
            socket
        }

        /// Opens a listening stream, and returns it and what ends it.
        async fn listen(&mut self) -> (BufReader<TcpStream>, oneshot::Sender<&'static str>) {
            let mut socket = self.send("GET").await;
            let get = self.arrived.recv().await.unwrap();
            get.status.send(StatusCode::OK).unwrap();
            expect(&mut socket, 200).await;
            (socket, get.end)
        }

        /// Whether a new client can be given room.
        async fn admits_another(&self) -> bool {
            let (next, _worker) = self.manager.create_session().await.unwrap();
            self.sessions.join(&ClientConnection::default(), &next);
            self.sessions.admit(&next).await
        }
    }

    /// Closes this end and reads to the server's end of stream.
    async fn leave(mut socket: BufReader<TcpStream>) {
        socket.get_mut().shutdown().await.unwrap();
        // A reset ends the stream as well as an orderly close does.
        let _ = socket.read_to_end(&mut Vec::new()).await;
    }

    /// Reads a chunked body to its last chunk.
    async fn read_to_last_chunk(socket: &mut BufReader<TcpStream>) {
        let mut line = String::new();
        while line != "0\r\n" {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0, "it broke");
        }
    }

    /// A server of at most one session, whose handler makes one unless the
    /// request says otherwise, and says when a newcomer it holds has arrived.
    async fn one_place() -> (
        SocketAddr,
        mpsc::UnboundedReceiver<oneshot::Sender<()>>,
        tokio::task::JoinHandle<()>,
    ) {
        let manager = session_manager();
        let sessions = Sessions::new(Arc::clone(&manager), NonZeroUsize::MIN, LIMIT);
        let (arrive, arrived) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let workers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = move |request: Request| {
            let (manager, arrive) = (Arc::clone(&manager), arrive.clone());
            let workers = Arc::clone(&workers);
            async move {
                match request
                    .headers()
                    .get("x-newcomer")
                    .and_then(|how| how.to_str().ok())
                {
                    Some("panic") => panic!("the newcomer's handler panics"),
                    Some("none") => return StatusCode::OK.into_response(),
                    Some("hold") => {
                        let (release, released) = oneshot::channel();
                        arrive.send(release).expect("the test is waiting");
                        released.await.expect("the test releases");
                    }
                    _ => {}
                }
                let (id, worker) = manager.create_session().await.unwrap();
                workers.lock().unwrap().push(worker);
                [("mcp-session-id", id.to_string())].into_response()
            }
        };
        let router = Router::new()
            .fallback(handler)
            .layer(from_fn_with_state(sessions, hold_sessions))
            .into_make_service_with_connect_info::<ClientConnection>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(ClientListener::new(listener), router)
                .await
                .expect("http server should run");
        });
        (address, arrived, server)
    }

    #[tokio::test]
    async fn a_newcomer_has_its_place_before_its_session_is_made() {
        let (address, mut arrived, server) = one_place().await;
        let mut first = send(address, "POST", "x-newcomer: hold\r\n", INITIALIZE).await;
        let release = arrived.recv().await.unwrap();

        let mut second = send(address, "POST", "", INITIALIZE).await;
        expect(&mut second, 503).await;

        release.send(()).unwrap();
        expect(&mut first, 200).await;
        server.abort();
    }

    #[tokio::test]
    async fn a_newcomer_that_makes_no_session_gives_its_place_back() {
        let (address, _arrived, server) = one_place().await;
        let mut panicked = send(address, "POST", "x-newcomer: panic\r\n", INITIALIZE).await;
        expect(&mut panicked, 500).await;
        let mut none = send(address, "POST", "x-newcomer: none\r\n", INITIALIZE).await;
        expect(&mut none, 200).await;
        let mut next = send(address, "POST", "", INITIALIZE).await;
        let head = expect(&mut next, 200).await;
        assert!(head.contains("mcp-session-id"), "{head}");
        server.abort();
    }

    #[tokio::test]
    async fn an_old_stream_cut_after_the_new_one_was_recorded_leaves_no_cut() {
        let mut held = Held::start().await;
        let (old, _old_end) = held.listen().await;
        let (mut new, end) = held.listen().await;
        leave(old).await;

        end.send("done").unwrap();
        read_to_last_chunk(&mut new).await;
        leave(new).await;

        held.post(200).await;
    }

    #[tokio::test]
    async fn an_old_stream_cut_while_the_new_one_is_being_recorded_leaves_no_cut() {
        let mut held = Held::start().await;
        let (old, _old_end) = held.listen().await;
        let mut new = held.send("GET").await;
        let get = held.arrived.recv().await.unwrap();
        leave(old).await;
        assert!(
            !held.admits_another().await,
            "a session that is reconnecting was ended"
        );

        get.status.send(StatusCode::OK).unwrap();
        expect(&mut new, 200).await;
        get.end.send("done").unwrap();
        read_to_last_chunk(&mut new).await;
        leave(new).await;

        held.post(200).await;
    }

    #[tokio::test]
    async fn a_reconnect_whose_client_goes_before_it_is_recorded_is_a_cut() {
        let mut held = Held::start().await;
        // Stands for a proxy's pooled connection, which stays open.
        let _proxy = held.post(200).await;
        let (stream, _end) = held.listen().await;
        leave(stream).await;
        let reconnect = held.send("GET").await;
        let mut get = held.arrived.recv().await.unwrap();
        leave(reconnect).await;
        // The server has given the request up.
        get.status.closed().await;

        assert!(held.admits_another().await, "the cut session made no room");
        assert!(!held.manager.has_session(&held.id).await.unwrap());
    }

    #[tokio::test]
    async fn a_reconnect_that_is_refused_is_a_cut() {
        let mut held = Held::start().await;
        let _proxy = held.post(200).await;
        let (stream, _end) = held.listen().await;
        leave(stream).await;
        let mut reconnect = held.send("GET").await;
        let get = held.arrived.recv().await.unwrap();
        get.status.send(StatusCode::INTERNAL_SERVER_ERROR).unwrap();
        expect(&mut reconnect, 500).await;

        assert!(held.admits_another().await, "the cut session made no room");
        assert!(!held.manager.has_session(&held.id).await.unwrap());
    }

    #[tokio::test]
    async fn a_client_that_never_listened_keeps_its_session_after_a_refused_get() {
        let mut held = Held::start().await;
        leave(held.post(200).await).await;
        // The GET has a connection of its own.
        let mut refused = held.send("GET").await;
        let get = held.arrived.recv().await.unwrap();
        get.status.send(StatusCode::NOT_ACCEPTABLE).unwrap();
        expect(&mut refused, 406).await;
        leave(refused).await;

        held.post(200).await;
    }

    #[tokio::test]
    async fn a_client_that_never_listened_makes_no_room_after_a_refused_get() {
        let mut held = Held::start().await;
        // Stands for a proxy's pooled connection, which stays open.
        let _proxy = held.post(200).await;
        let mut refused = held.send("GET").await;
        let get = held.arrived.recv().await.unwrap();
        get.status.send(StatusCode::NOT_ACCEPTABLE).unwrap();
        expect(&mut refused, 406).await;

        assert!(!held.admits_another().await, "a client that never listened");
        held.post(200).await;
    }

    /// Without the owed outcome the newcomer is given the room.
    #[tokio::test]
    async fn a_write_whose_answer_never_reached_the_client_keeps_its_session() {
        let mut held = Held::start().await;
        let (client, mut call) = held.save().await;
        leave(client).await;
        // The server has given the request up.
        call.status.closed().await;

        assert!(
            !held.admits_another().await,
            "an owed write was passed over"
        );
        assert!(held.manager.has_session(&held.id).await.unwrap());
    }

    /// Without the owed outcome the session goes with its client's last
    /// connection.
    #[tokio::test]
    async fn a_listening_client_owed_a_write_keeps_its_session() {
        let mut held = Held::start().await;
        let (stream, _end) = held.listen().await;
        let (client, mut call) = held.save().await;
        leave(stream).await;
        leave(client).await;
        // The server has given the request up.
        call.status.closed().await;

        assert!(
            !held.admits_another().await,
            "a session owed a write was ended"
        );
        assert!(held.manager.has_session(&held.id).await.unwrap());
    }

    /// Without the release on a 4xx the write stays owed and there is no room.
    #[tokio::test]
    async fn a_refused_write_owes_nothing() {
        let mut held = Held::start().await;
        let (mut client, call) = held.save().await;
        call.status.send(StatusCode::NOT_ACCEPTABLE).unwrap();
        expect(&mut client, 406).await;
        leave(client).await;

        assert!(held.admits_another().await, "a refused write was owed");
    }

    /// Without the memory of the cut stream the POST makes the refused GET
    /// count for nothing, and there is no room.
    #[tokio::test]
    async fn a_reconnect_refused_after_a_post_is_a_cut() {
        let mut held = Held::start().await;
        let _proxy = held.post(200).await;
        let (stream, _end) = held.listen().await;
        leave(stream).await;
        let _posted = held.post(200).await;
        let mut reconnect = held.send("GET").await;
        let get = held.arrived.recv().await.unwrap();
        get.status.send(StatusCode::INTERNAL_SERVER_ERROR).unwrap();
        expect(&mut reconnect, 500).await;

        assert!(held.admits_another().await, "the cut session made no room");
        assert!(!held.manager.has_session(&held.id).await.unwrap());
    }

    /// Judged from the state it arrived in, the refused GET marks the session
    /// cut and the newcomer takes it.
    #[tokio::test]
    async fn a_reconnect_refused_after_the_stream_ended_is_not_a_cut() {
        let mut held = Held::start().await;
        let _proxy = held.post(200).await;
        let (mut first, end) = held.listen().await;
        let mut second = held.send("GET").await;
        let get = held.arrived.recv().await.unwrap();
        end.send("done").unwrap();
        read_to_last_chunk(&mut first).await;
        get.status.send(StatusCode::INTERNAL_SERVER_ERROR).unwrap();
        expect(&mut second, 500).await;

        assert!(!held.admits_another().await, "an ended stream was a cut");
        assert!(held.manager.has_session(&held.id).await.unwrap());
    }

    /// Counted as ended, the broken stream leaves no room.
    #[tokio::test]
    async fn a_stream_that_breaks_was_cut() {
        let mut held = Held::start().await;
        let _proxy = held.post(200).await;
        let (mut stream, end) = held.listen().await;
        // The body of the stream fails.
        drop(end);
        // A reset ends it as well as a close does.
        let _ = stream.read_to_end(&mut Vec::new()).await;

        assert!(held.admits_another().await, "the cut session made no room");
        assert!(!held.manager.has_session(&held.id).await.unwrap());
    }

    #[tokio::test]
    async fn a_last_event_id_that_is_not_text_is_refused() {
        let mut held = Held::start().await;
        let mut socket = BufReader::new(TcpStream::connect(held.address).await.unwrap());
        let mut request = format!(
            "GET /mcp HTTP/1.1\r\nHost: localhost\r\nMcp-Session-Id: {}\r\nLast-Event-ID: ",
            held.id
        )
        .into_bytes();
        request.extend_from_slice(b"\xff\r\n\r\n");
        socket.write_all(&request).await.unwrap();

        tokio::select! {
            _ = held.arrived.recv() => panic!("the request reached the server"),
            _ = expect(&mut socket, 400) => {}
        }
    }

    /// A POST that is no `initialize` takes no place from a newcomer.
    #[tokio::test]
    async fn a_post_that_is_no_initialize_takes_no_place() {
        let (address, mut arrived, server) = one_place().await;
        let _stray = send(address, "POST", "x-newcomer: hold\r\n", "{}").await;
        let _release = arrived.recv().await.unwrap();

        let mut newcomer = send(address, "POST", "", INITIALIZE).await;
        expect(&mut newcomer, 200).await;
        server.abort();
    }

    /// The handler has returned and the body of its answer is still open, then
    /// the client's stream is cut. A proxy holds the connection open.
    #[tokio::test]
    async fn a_cut_session_that_is_owed_an_answer_makes_no_room() {
        let manager = session_manager();
        let sessions = Sessions::new(Arc::clone(&manager), NonZeroUsize::MIN, LIMIT);
        let (arrive, mut arrived) = mpsc::unbounded_channel();
        let handler = move |_: Request| {
            let (answer, answered) = oneshot::channel();
            arrive.send(answer).expect("the test is waiting");
            std::future::ready(Response::new(Body::new(Later(Some(answered)))))
        };
        let router = Router::new()
            .fallback(handler)
            .layer(from_fn_with_state(Arc::clone(&sessions), hold_sessions))
            .into_make_service_with_connect_info::<ClientConnection>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(ClientListener::new(listener), router)
                .await
                .expect("http server should run");
        });
        let (id, _worker) = manager.create_session().await.unwrap();
        let session = format!("Mcp-Session-Id: {id}\r\n");

        let (mut proxy, _) = request(address, "POST", &session, "").await;
        let answer = arrived.recv().await.unwrap();
        let (mut stream, _) = request(address, "GET", &session, "").await;
        let _silent = arrived.recv().await.unwrap();
        stream.get_mut().shutdown().await.unwrap();
        // A reset ends the stream as well as an orderly close does.
        let _ = stream.read_to_end(&mut Vec::new()).await;

        let other = ClientConnection::default();
        let (refused, _refused) = manager.create_session().await.unwrap();
        sessions.join(&other, &refused);
        assert!(
            !sessions.admit(&refused).await,
            "an owed answer was passed over"
        );

        answer.send("done").unwrap();
        // The last chunk: the body is over and dropped.
        let mut line = String::new();
        while line != "0\r\n" {
            line.clear();
            assert_ne!(proxy.read_line(&mut line).await.unwrap(), 0, "it broke");
        }
        let (next, _next) = manager.create_session().await.unwrap();
        sessions.join(&other, &next);
        assert!(sessions.admit(&next).await, "the cut session made no room");
        assert!(!manager.has_session(&id).await.unwrap());
        server.abort();
        let _ = server.await;
    }

    /// The POST's answer is resumed while its request still runs. It is not the
    /// listening stream, although the client has had one.
    #[tokio::test]
    async fn a_resumed_answer_is_not_listening() {
        let directory = tempfile::tempdir().unwrap();
        let broker_path = directory.path().join("broker.sock");
        let broker = tokio::net::UnixListener::bind(&broker_path).unwrap();
        let manager = session_manager();
        let sessions = Sessions::new(Arc::clone(&manager), NonZeroUsize::MIN, LIMIT);
        let service = StreamableHttpService::new(
            move || {
                Ok(DefuddleMcpServer::with_workspace_and_broker(
                    None,
                    Some(broker_path.clone()),
                    crate::FetchLimits {
                        max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
                        max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
                    },
                ))
            },
            manager,
            StreamableHttpServerConfig::default()
                .with_sse_keep_alive(None)
                .with_sse_retry(None),
        );
        let router = Router::new()
            .nest_service("/mcp", service)
            .layer(from_fn_with_state(Arc::clone(&sessions), hold_sessions))
            .into_make_service_with_connect_info::<ClientConnection>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(ClientListener::new(listener), router)
                .await
                .expect("http server should run");
        });

        let (_posts, head) = request(address, "POST", "", INITIALIZE).await;
        let id = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| value.trim().to_owned())
            })
            .expect("a session id");
        let session = format!("Mcp-Session-Id: {id}\r\n");

        // The client listens, closes that stream, and goes on posting.
        let (mut stream, _) = request(address, "GET", &session, "").await;
        stream.get_mut().shutdown().await.unwrap();
        // A reset ends the stream as well as an orderly close does.
        let _ = stream.read_to_end(&mut Vec::new()).await;
        let (_running, _) = request(address, "POST", &session, FETCH).await;
        // The fetch is running for as long as the broker keeps its connection.
        let (_fetching, _) = broker.accept().await.unwrap();

        // The session's first request after `initialize` is number 0.
        let resume = format!("{session}Last-Event-ID: 0/0\r\n");
        let (_resumed, _) = request(address, "GET", &resume, "").await;

        let id = SessionId::from(id.as_str());
        assert_eq!(sessions.kept().sessions[&id].listening, 0);
        server.abort();
        let _ = server.await;
    }

    /// The request outlives its connection, as a tool call that holds its
    /// request's extensions does.
    #[tokio::test]
    async fn a_listening_client_that_goes_mid_request_keeps_its_session_until_the_request_is_over()
    {
        let manager = session_manager();
        let sessions = Sessions::new(Arc::clone(&manager), NonZeroUsize::MIN, LIMIT);
        let (take, mut taken) = mpsc::unbounded_channel::<Arc<Running>>();
        let (open, mut streams) = mpsc::unbounded_channel();
        let handler = move |request: Request| {
            let response = if let Some(running) = request.extensions().get::<Arc<Running>>() {
                take.send(Arc::clone(running))
                    .unwrap_or_else(|_| panic!("the test is waiting"));
                StatusCode::OK.into_response()
            } else {
                let (end, ended) = oneshot::channel();
                open.send(end).expect("the test is waiting");
                Response::new(Body::new(Later(Some(ended))))
            };
            std::future::ready(response)
        };
        let router = Router::new()
            .fallback(handler)
            .layer(from_fn_with_state(Arc::clone(&sessions), hold_sessions))
            .into_make_service_with_connect_info::<ClientConnection>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(ClientListener::new(listener), router)
                .await
                .expect("http server should run");
        });
        let (id, _worker) = manager.create_session().await.unwrap();
        let session = format!("Mcp-Session-Id: {id}\r\n");

        let (stream, _) = request(address, "GET", &session, "").await;
        let _open = streams.recv().await.unwrap();
        let (post, _) = request(address, "POST", &session, "").await;
        let running = taken.recv().await.unwrap();
        leave(stream).await;
        leave(post).await;

        let (next, _next) = manager.create_session().await.unwrap();
        sessions.join(&ClientConnection::default(), &next);
        assert!(!sessions.admit(&next).await, "a running request was ended");
        assert!(manager.has_session(&id).await.unwrap());

        drop(running);
        // Marked as the request ends; the close it starts has not run yet.
        assert!(
            sessions.kept().sessions[&id].ended,
            "the session outlived the request of a client that was gone"
        );
        server.abort();
        let _ = server.await;
    }
}
