//! What the server records, where a client cannot see it: the order of a DELETE
//! against a request, sessions that end by themselves, and resumed answers.

use std::num::NonZeroUsize;
use std::sync::Arc;

use rmcp::transport::streamable_http_server::session::SessionManager;

use super::super::session_manager;
use super::{ClientConnection, Sessions};

fn sessions() -> Arc<Sessions> {
    Sessions::new(session_manager(), NonZeroUsize::MIN)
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
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use axum::Router;
    use axum::middleware::from_fn_with_state;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::SessionId,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    use super::super::super::{DefuddleMcpServer, session_manager};
    use super::super::{ClientConnection, ClientListener, Sessions, hold_sessions};

    const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
    const FETCH: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fetch_url_markdown","arguments":{"url":"https://approved.example/article"}}}"#;

    /// Sends one request on a new connection and reads the response head.
    async fn request(
        address: std::net::SocketAddr,
        method: &str,
        extra: &str,
        body: &str,
    ) -> (BufReader<TcpStream>, String) {
        let mut socket = BufReader::new(TcpStream::connect(address).await.unwrap());
        let request = format!(
            "{method} /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{extra}Content-Length: {}\r\n\r\n{body}",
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
        assert!(head.starts_with("HTTP/1.1 200"), "{head:?}");
        (socket, head)
    }

    /// The POST's answer is resumed while its request still runs. It is not the
    /// listening stream, although the client has had one.
    #[tokio::test]
    async fn a_resumed_answer_is_not_listening() {
        let directory = tempfile::tempdir().unwrap();
        let broker_path = directory.path().join("broker.sock");
        let broker = tokio::net::UnixListener::bind(&broker_path).unwrap();
        let manager = session_manager();
        let sessions = Sessions::new(Arc::clone(&manager), NonZeroUsize::MIN);
        let service = StreamableHttpService::new(
            move || {
                Ok(DefuddleMcpServer::with_workspace_and_broker(
                    None,
                    Some(broker_path.clone()),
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
}
