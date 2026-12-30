use std::error::Error;
use std::path::Path;

use rmcp::{ClientHandler, ServiceExt, model::CallToolRequestParams, transport::TokioChildProcess};
use serde_json::{Value, json};
use tokio::process::Command;

struct Client;
impl ClientHandler for Client {}

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"));
    command
        .env_remove("KAGMUS_BROKER_SOCKET")
        .kill_on_drop(true);
    command
}

fn saved_page(root: &Path, path: &str, title: &str, body: &str) -> std::io::Result<()> {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap())?;
    let id = path.file_stem().unwrap().to_str().unwrap();
    std::fs::write(
        &path,
        format!(
            "---\nid: {id}\ntitle: '{title}'\nsource: https://example.com/\nuntrusted_external: true\n---\n\n{body}"
        ),
    )
}

#[cfg(unix)]
mod inherited {
    use super::*;
    use http_body_util::{BodyExt, Full};
    use hyper::{Request, Response, StatusCode, body::Incoming};
    use hyper_util::rt::TokioIo;
    use std::{os::fd::OwnedFd, os::unix::fs::symlink, path::PathBuf, process::Stdio};

    struct Session {
        socket: PathBuf,
        id: Option<String>,
        next_request: u64,
    }

    impl Session {
        async fn post(&self, message: Value) -> Result<Response<Incoming>, Box<dyn Error>> {
            let socket = tokio::net::UnixStream::connect(&self.socket).await?;
            let (mut client, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(socket)).await?;
            tokio::spawn(connection);
            let mut request = Request::post("/mcp")
                .header("Host", "localhost")
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .header("MCP-Protocol-Version", "2025-03-26");
            if let Some(id) = &self.id {
                request = request.header("Mcp-Session-Id", id);
            }
            Ok(client
                .send_request(request.body(Full::new(bytes::Bytes::from(message.to_string())))?)
                .await?)
        }

        async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
            self.next_request += 1;
            let id = self.next_request;
            let mut response = self
                .post(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
                .await?;
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            if method == "initialize" {
                self.id = Some(response.headers()["mcp-session-id"].to_str()?.to_owned());
            }
            let mut pending = Vec::new();
            while let Some(frame) = response.body_mut().frame().await {
                if let Ok(data) = frame?.into_data() {
                    pending.extend_from_slice(&data);
                    while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<_> = pending.drain(..=end).collect();
                        let line = std::str::from_utf8(&line)?.trim();
                        if let Some(data) =
                            line.strip_prefix("data:").filter(|s| !s.trim().is_empty())
                        {
                            let message: Value = serde_json::from_str(data)?;
                            if message["id"] == id {
                                return Ok(message);
                            }
                        }
                    }
                }
            }
            Err(format!("SSE stream ended without a response for {method}").into())
        }

        async fn search(&mut self, arguments: Value) -> Result<Value, Box<dyn Error>> {
            self.rpc(
                "tools/call",
                json!({"name": "search_saved", "arguments": arguments}),
            )
            .await
        }
    }

    #[tokio::test]
    async fn search_saved_lists_and_ranks_confined_markdown_on_inherited_http()
    -> Result<(), Box<dyn Error>> {
        let parent = tempfile::tempdir()?;
        let root = parent.path().join("workspace");
        saved_page(
            &root,
            "pages/primary.md",
            "Café orbital: guide",
            &format!(
                "# Ignored heading\n{}The CAFÉ orbital observatory.{}",
                "unrelated ".repeat(120),
                " distant".repeat(120)
            ),
        )?;
        for path in ["z.md", "a.md"] {
            std::fs::write(
                root.join(path),
                "# Observation notes\nA café orbital observatory.",
            )?;
        }
        std::fs::write(
            root.join("loose.md"),
            "Observation notes\nA café orbital observatory.",
        )?;
        std::fs::write(root.join("not-markdown.txt"), "Café orbital")?;
        std::fs::write(
            root.join("oversized.md"),
            format!("Café orbital\n{}", "x".repeat(2 * 1024 * 1024)),
        )?;
        let outside = parent.path().join("workspace-outside");
        saved_page(&outside, "external.md", "Café orbital", "Café orbital")?;
        symlink(outside.join("external.md"), root.join("leak.md"))?;
        symlink(&outside, root.join("escape"))?;

        let mut session = Session {
            socket: parent.path().join("defuddle.sock"),
            id: None,
            next_request: 0,
        };
        let fd: OwnedFd = std::os::unix::net::UnixListener::bind(&session.socket)?.into();
        let mut child = binary()
            .args([
                "http",
                "--listen-stdin",
                "--max-body-bytes",
                "1048576",
                "--max-redirects",
                "5",
                "--max-message-bytes",
                "8388608",
                "--max-sessions",
                "8",
                "--workspace-root",
            ])
            .arg(&root)
            .env("DEFUDDLE_WORKSPACE_ROOT", &outside)
            .stdin(Stdio::from(fd))
            .stderr(Stdio::piped())
            .spawn()?;
        // The inherited-listener mode is silent on stderr: a stderr line (the TCP
        // fallback announcing itself) or stderr EOF (the child exited) fails the test.
        let mut stderr = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(
            child.stderr.take().unwrap(),
        ));
        let params = rmcp::model::InitializeRequestParams::new(
            rmcp::model::ClientCapabilities::default(),
            rmcp::model::Implementation::new("test", "0"),
        )
        .with_protocol_version(rmcp::model::ProtocolVersion::V_2025_03_26);
        let init = tokio::select! {
            line = stderr.next_line() => panic!(
                "defuddle-mcp did not serve the inherited Unix listener; stderr: {line:?}"
            ),
            init = session.rpc("initialize", serde_json::to_value(params)?) => init?,
        };
        assert!(init["result"]["serverInfo"].is_object(), "{init}");
        let ack = session
            .post(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await?;
        assert_eq!(ack.status(), StatusCode::ACCEPTED);

        let listed = session.rpc("tools/list", json!({})).await?;
        let tool = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "search_saved")
            .expect("tools/list must advertise search_saved on the inherited Unix listener");
        assert_eq!(tool["inputSchema"]["properties"]["query"]["type"], "string");

        let response = session
            .search(json!({"query": "CAFÉ orbital", "limit": 10}))
            .await?;
        let results = response["result"]["structuredContent"]["results"]
            .as_array()
            .unwrap_or_else(|| panic!("missing search results: {response}"));
        let paths: Vec<_> = results
            .iter()
            .map(|hit| hit["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["pages/primary.md", "a.md", "loose.md", "z.md"]);
        assert_eq!(
            response["result"]["structuredContent"]["over_max_body_bytes"],
            json!(["oversized.md"])
        );
        assert_eq!(results[0]["title"], "Café orbital: guide");
        assert_eq!(results[1]["title"], "Observation notes");
        assert_eq!(results[2]["title"], "loose");
        let snippet = results[0]["snippet"].as_str().unwrap();
        assert!(snippet.contains("CAFÉ orbital observatory"));
        assert!(snippet.chars().count() <= 240);

        let response = session
            .search(json!({"query": "orbital", "limit": 1}))
            .await?;
        assert_eq!(
            response["result"]["structuredContent"]["results"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let response = session
            .search(json!({"query": "unmatched-zyx", "limit": 10}))
            .await?;
        assert_eq!(
            response["result"]["structuredContent"]["results"],
            json!([])
        );
        for arguments in [
            json!({"query": " \t ", "limit": 10}),
            json!({"query": "orbital", "limit": 0}),
            json!({"query": "orbital"}),
        ] {
            let response = session.search(arguments).await?;
            assert!(
                response["result"]["isError"] == true || response["error"].is_object(),
                "{response}"
            );
        }
        for index in 0..51 {
            std::fs::write(root.join(format!("quota-{index:02}.md")), "capacity")?;
        }
        for (arguments, count) in [
            (json!({"query": "quota", "limit": 10}), 10),
            (json!({"query": "quota", "limit": 51}), 51),
        ] {
            let response = session.search(arguments).await?;
            let results = response["result"]["structuredContent"]["results"]
                .as_array()
                .unwrap();
            assert_eq!(results.len(), count);
            let content = &response["result"]["structuredContent"];
            assert_eq!(content["total_matches"], 51);
            assert_eq!(content["notice"].is_string(), count < 51, "{content}");
            assert_eq!(results[0]["snippet"], "quota-00");
        }
        Ok(())
    }
}

/// A loopback HTTP origin serving the example.com fixture page. Returns its URL and a
/// counter of the requests it answered.
#[cfg(unix)]
async fn serve_loopback_page()
-> Result<(String, std::sync::Arc<std::sync::atomic::AtomicUsize>), Box<dyn Error>> {
    use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let page = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/example.html"
    ))?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let served = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&served);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("accept origin request");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).await.expect("read origin request");
                assert_ne!(read, 0, "origin request ended before its headers");
                request.extend_from_slice(&buffer[..read]);
            }
            assert!(request.starts_with(b"GET / HTTP/1.1\r\n"), "{request:?}");
            counter.fetch_add(1, Ordering::SeqCst);
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                page.len()
            )
            .into_bytes();
            response.extend_from_slice(&page);
            stream
                .write_all(&response)
                .await
                .expect("write origin response");
            stream.shutdown().await.expect("close origin response");
        }
    });
    Ok((format!("http://{address}/"), served))
}

/// A Unix-socket egress broker, the transport the shipped broker-only build uses: it
/// reads the request head, connects to the `Host` authority, and relays both directions.
#[cfg(unix)]
fn serve_forwarding_broker(
    socket: &Path,
) -> Result<std::sync::Arc<std::sync::atomic::AtomicUsize>, Box<dyn Error>> {
    use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::UnixListener::bind(socket)?;
    let forwarded = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&forwarded);
    tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await.expect("accept broker request");
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = client.read(&mut buffer).await.expect("read broker request");
                    assert_ne!(read, 0, "broker request ended before its headers");
                    head.extend_from_slice(&buffer[..read]);
                }
                let host = std::str::from_utf8(&head)
                    .expect("request head is UTF-8")
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|line| line.strip_prefix("host:"))
                    .map(|value| value.trim().to_owned())
                    .expect("broker request has a Host header");
                let mut upstream = tokio::net::TcpStream::connect(&host)
                    .await
                    .expect("connect upstream");
                upstream
                    .write_all(&head)
                    .await
                    .expect("forward request head");
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    Ok(forwarded)
}

#[cfg(unix)]
#[tokio::test]
async fn search_saved_finds_a_brokered_loopback_page_saved_over_stdio() -> Result<(), Box<dyn Error>>
{
    use std::sync::atomic::Ordering;

    let root = tempfile::tempdir()?;
    let broker_dir = tempfile::tempdir()?;
    let broker_socket = broker_dir.path().join("broker.sock");
    let (page_url, served) = serve_loopback_page().await?;
    let forwarded = serve_forwarding_broker(&broker_socket)?;
    let mut command = binary();
    command
        .args([
            "stdio",
            "--max-body-bytes",
            "1048576",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "8388608",
        ])
        .env("DEFUDDLE_WORKSPACE_ROOT", root.path())
        .env("KAGMUS_BROKER_SOCKET", &broker_socket);
    let client = Client.serve(TokioChildProcess::new(command)?).await?;
    let tools = client.peer().list_all_tools().await?;
    assert!(
        tools.iter().any(|tool| tool.name == "search_saved"),
        "tools/list must advertise search_saved over stdio"
    );

    let saved = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("fetch_and_save_markdown").with_arguments(
                serde_json::from_value(
                    json!({"url": page_url, "output_path": "pages/example.md"}),
                )?,
            ),
        )
        .await?;
    assert_ne!(
        saved.is_error,
        Some(true),
        "brokered fetch and save failed: {saved:?}"
    );
    assert!(root.path().join("pages/example.md").is_file(), "{saved:?}");
    assert_eq!(
        forwarded.load(Ordering::SeqCst),
        1,
        "fetch must use the broker"
    );
    assert_eq!(
        served.load(Ordering::SeqCst),
        1,
        "broker must reach the origin"
    );

    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("search_saved").with_arguments(
            serde_json::from_value(json!({"query": "Example Domain", "limit": 10}))?,
        ))
        .await?;
    let content = result
        .structured_content
        .unwrap_or_else(|| panic!("missing search results: {:?}", result.content));
    assert_eq!(content["results"][0]["path"], "pages/example.md");
    assert_eq!(content["results"][0]["title"], "Example Domain");
    assert!(
        !content["results"][0]["snippet"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn every_limit_is_required_and_zero_is_refused_by_name() -> Result<(), Box<dyn Error>> {
    for (arguments, named) in [
        (
            &["stdio"][..],
            &["--max-body-bytes", "--max-redirects", "--max-message-bytes"][..],
        ),
        (
            &["http", "--stateless", "--bind", "unbindable"],
            &["--max-body-bytes", "--max-redirects", "--max-message-bytes"],
        ),
        (
            &["stdio", "--max-message-bytes", "0"],
            &["--max-message-bytes"],
        ),
        (
            &["stdio", "--max-body-bytes", "0", "--max-redirects", "5"],
            &["--max-body-bytes"],
        ),
        (
            &["stdio", "--max-body-bytes", "1024", "--max-redirects", "0"],
            &["--max-redirects"],
        ),
    ] {
        let output = binary()
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .output()
            .await?;
        assert!(!output.status.success(), "{arguments:?}");
        let diagnostic = String::from_utf8(output.stderr)?;
        for flag in named {
            assert!(diagnostic.contains(flag), "{flag}: {diagnostic}");
        }
    }
    Ok(())
}
