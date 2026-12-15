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
    assert!(tools.iter().any(|tool| tool.name == "search"));

    client.cancel().await?;
    handle.abort();
    let _ = handle.await;
    Ok(())
}

#[cfg(unix)]
mod inherited {
    use serde_json::{Value, json};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;
    use std::path::Path;
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::process::Child;

    fn spawn_binary(path: &Path) -> Child {
        let fd: OwnedFd = UnixListener::bind(path).unwrap().into();
        tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"))
            .args(["http", "--listen-stdin", "--stateless", "--json-response"])
            .stdin(Stdio::from(fd))
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    async fn request(path: &Path, body: Value) -> Value {
        let mut socket = tokio::net::UnixStream::connect(path).await.unwrap();
        let body = body.to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-03-26\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    #[tokio::test]
    async fn inherited_unix_listener_serves_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("defuddle.sock");
        let _child = spawn_binary(&path);
        let response = request(
            &path,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                           "clientInfo": {"name": "test", "version": "0"}}
            }),
        )
        .await;
        assert!(
            response["result"]["serverInfo"].is_object(),
            "MCP initialize must succeed on the inherited Unix listener: {response}",
        );
    }

    #[tokio::test]
    async fn inherited_unix_listener_search_returns_ranked_web_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("defuddle.sock");
        let _child = spawn_binary(&path);
        let listed = request(
            &path,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
        let tools = listed["result"]["tools"]
            .as_array()
            .expect("tools/list must return tools");
        assert!(
            tools.iter().any(|tool| tool["name"] == "search"),
            "tools/list must advertise search on the inherited Unix listener",
        );

        let called = request(
            &path,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "search", "arguments": {"query": "rust programming language"}}
            }),
        )
        .await;
        let results = called["result"]["structuredContent"]["results"]
            .as_array()
            .unwrap_or_else(|| panic!("search must succeed against the live provider: {called}"));
        assert!(
            results.len() >= 3,
            "expected several live hits: {results:?}"
        );
        assert!(
            results.iter().take(3).any(|hit| {
                url::Url::parse(hit["url"].as_str().unwrap()).is_ok_and(|url| {
                    url.domain().is_some_and(|host| {
                        host == "rust-lang.org" || host.ends_with(".rust-lang.org")
                    })
                })
            }),
            "expected an official Rust URL among the first three results: {results:?}"
        );
        for hit in results {
            let url = url::Url::parse(hit["url"].as_str().unwrap()).unwrap();
            assert!(matches!(url.scheme(), "http" | "https") && url.host().is_some());
            assert!(!hit["title"].as_str().unwrap().trim().is_empty());
            assert!(hit["snippet"].is_string());
        }
    }
}
