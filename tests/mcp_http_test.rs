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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("defuddle.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let fd: OwnedFd = listener.into();
    let mut socket = tokio::net::UnixStream::connect(&path).await.unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"))
        .args(["http", "--listen-stdin", "--stateless", "--json-response"])
        .stdin(Stdio::from(fd))
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    let mut response = String::new();
    let write = socket.write_all(request.as_bytes()).await;
    let read = socket.read_to_string(&mut response).await;
    assert!(
        response.starts_with("HTTP/1.1 200 OK") && response.contains("\"serverInfo\""),
        "MCP initialize must succeed on the inherited Unix listener: write={write:?}, read={read:?}, response={response:?}",
    );
    drop(child);
}
