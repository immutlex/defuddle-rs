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
        let _child = binary()
            .args(["http", "--listen-stdin", "--workspace-root"])
            .arg(&root)
            .env("DEFUDDLE_WORKSPACE_ROOT", &outside)
            .stdin(Stdio::from(fd))
            .spawn()?;
        let init = session.rpc("initialize", json!({
            "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}
        })).await?;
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

        let response = session.search(json!({"query": "CAFÉ orbital"})).await?;
        let results = response["result"]["structuredContent"]["results"]
            .as_array()
            .unwrap_or_else(|| panic!("missing search results: {response}"));
        let paths: Vec<_> = results
            .iter()
            .map(|hit| hit["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["pages/primary.md", "a.md", "loose.md", "z.md"]);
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
        let response = session.search(json!({"query": "unmatched-zyx"})).await?;
        assert_eq!(
            response["result"]["structuredContent"]["results"],
            json!([])
        );
        for arguments in [
            json!({"query": " \t "}),
            json!({"query": "orbital", "limit": 51}),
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
            (json!({"query": "quota"}), 10),
            (json!({"query": "quota", "limit": 50}), 50),
        ] {
            let response = session.search(arguments).await?;
            let results = response["result"]["structuredContent"]["results"]
                .as_array()
                .unwrap();
            assert_eq!(results.len(), count);
            assert_eq!(results[0]["snippet"], "quota-00");
        }
        Ok(())
    }
}

#[tokio::test]
async fn search_saved_finds_a_live_page_saved_over_stdio() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let mut command = binary();
    command
        .arg("stdio")
        .env("DEFUDDLE_WORKSPACE_ROOT", root.path());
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
                    json!({"url": "https://example.com", "output_path": "pages/example.md"}),
                )?,
            ),
        )
        .await?;
    assert_ne!(
        saved.is_error,
        Some(true),
        "live fetch and save failed: {saved:?}"
    );
    assert!(root.path().join("pages/example.md").is_file(), "{saved:?}");

    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("search_saved")
                .with_arguments(serde_json::from_value(json!({"query": "Example Domain"}))?),
        )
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
