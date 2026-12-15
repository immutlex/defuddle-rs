use std::collections::BTreeSet;
use std::error::Error;
#[cfg(unix)]
use std::path::{Path, PathBuf};

use rmcp::{
    ClientHandler, ServiceExt,
    model::{CallToolRequestParams, ClientInfo},
};
use serde_json::json;
#[cfg(unix)]
use tempfile::{TempDir, tempdir};
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixListener;

use defuddle_rs::DefuddleResult;

fn no_boolean_schemas(value: &serde_json::Value, path: &str) -> Vec<String> {
    let mut violations = Vec::new();
    match value {
        serde_json::Value::Bool(_) => {
            violations.push(format!(
                "{path}: boolean schema (true/false) — Copilot rejects these"
            ));
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                no_boolean_schemas(v, &format!("{path}.{k}"))
                    .into_iter()
                    .for_each(|v| violations.push(v));
            }
        }
        serde_json::Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                no_boolean_schemas(v, &format!("{path}[{i}]"))
                    .into_iter()
                    .for_each(|v| violations.push(v));
            }
        }
        _ => {}
    }
    violations
}

#[derive(Debug, Clone, Default)]
struct DummyClient;

impl ClientHandler for DummyClient {
    fn get_info(&self) -> ClientInfo {
        ClientInfo::default()
    }
}

async fn spawn_client_and_server()
-> Result<rmcp::service::RunningService<rmcp::RoleClient, DummyClient>, Box<dyn Error>> {
    let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);

    tokio::spawn(async move {
        let server = defuddle_rs::mcp::DefuddleMcpServer::new();
        let running = server
            .serve(server_transport)
            .await
            .expect("server should start");
        running.waiting().await.expect("server should stay healthy");
    });

    Ok(DummyClient.serve(client_transport).await?)
}

fn example_html() -> String {
    let path = format!("{}/tests/fixtures/example.html", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).expect("fixture should load")
}

#[cfg(unix)]
async fn spawn_client_and_server_with_broker(
    broker_socket: &Path,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, DummyClient>, Box<dyn Error>> {
    let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
    let broker_socket = broker_socket.to_owned();
    tokio::spawn(async move {
        let server = defuddle_rs::mcp::DefuddleMcpServer::with_workspace_and_broker(
            None,
            Some(broker_socket),
        );
        let running = server
            .serve(server_transport)
            .await
            .expect("server should start");
        running.waiting().await.expect("server should stay healthy");
    });
    Ok(DummyClient.serve(client_transport).await?)
}

#[cfg(unix)]
struct BrokerFixture {
    url: String,
    socket: PathBuf,
    _dir: TempDir,
}

#[cfg(unix)]
async fn spawn_fixture_server() -> Result<BrokerFixture, Box<dyn Error>> {
    let dir = tempdir()?;
    let socket = dir.path().join("broker.sock");
    let listener = UnixListener::bind(&socket)?;
    let html = example_html();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = html.clone();
            tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    Ok(BrokerFixture {
        url: "https://fixture.example/example".to_owned(),
        socket,
        _dir: dir,
    })
}

fn first_text(result: &rmcp::model::CallToolResult) -> &str {
    result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.as_str())
        .expect("tool result should include text content")
}

#[tokio::test]
async fn tool_output_schemas_contain_no_boolean_schemas() -> Result<(), Box<dyn Error>> {
    let client = spawn_client_and_server().await?;
    let tools = client.peer().list_all_tools().await?;

    let mut all_violations: Vec<String> = Vec::new();
    for tool in &tools {
        if let Some(schema) = &tool.output_schema {
            let v = serde_json::to_value(schema.as_ref()).unwrap();
            let violations = no_boolean_schemas(&v, &format!("tool({}).outputSchema", tool.name));
            all_violations.extend(violations);
        }
    }

    assert!(
        all_violations.is_empty(),
        "Boolean schemas found in output schemas (break Copilot renderer):\n{}",
        all_violations.join("\n")
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn mcp_lists_expected_defuddle_tools() -> Result<(), Box<dyn Error>> {
    let client = spawn_client_and_server().await?;
    let tools = client.peer().list_all_tools().await?;
    let names = tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<BTreeSet<_>>();

    assert_eq!(
        names,
        BTreeSet::from([
            "extract_markdown".to_string(),
            "extract_metadata".to_string(),
            "fetch_and_parse_url".to_string(),
            "fetch_and_save_markdown".to_string(),
            "fetch_url_markdown".to_string(),
            "parse_html".to_string(),
            "search".to_string(),
        ])
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn search_rejects_a_blank_query() -> Result<(), Box<dyn Error>> {
    let client = spawn_client_and_server().await?;
    let error =
        client
            .call_tool(CallToolRequestParams::new("search").with_arguments(
                serde_json::Map::from_iter([("query".into(), json!("  \t"))]),
            ))
            .await
            .expect_err("search must reject a blank query");
    assert!(error.to_string().contains("search query must not be empty"));
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn parse_html_tool_returns_full_defuddle_result() -> Result<(), Box<dyn Error>> {
    let client = spawn_client_and_server().await?;
    let html = example_html();

    let result = client
        .call_tool(
            CallToolRequestParams::new("parse_html").with_arguments(
                json!({
                    "html": html,
                    "url": "https://example.com"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert_eq!(result.is_error, Some(false));
    let structured = result
        .structured_content
        .clone()
        .expect("parse_html should return structured content");
    let parsed: DefuddleResult = serde_json::from_value(structured)?;
    assert_eq!(parsed.title, "Example Domain");
    assert!(!parsed.untrusted_external);
    assert!(parsed.content_markdown.contains("documentation examples"));
    let text_json: serde_json::Value = serde_json::from_str(first_text(&result))?;
    assert_eq!(text_json, serde_json::to_value(&parsed)?);

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn extract_metadata_tool_returns_metadata_only() -> Result<(), Box<dyn Error>> {
    let client = spawn_client_and_server().await?;
    let html = example_html();

    let result = client
        .call_tool(
            CallToolRequestParams::new("extract_metadata").with_arguments(
                json!({
                    "html": html,
                    "url": "https://example.com"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert_eq!(result.is_error, Some(false));
    let structured = result
        .structured_content
        .clone()
        .expect("extract_metadata should return structured content");

    assert_eq!(structured["title"], "Example Domain");
    assert_eq!(structured["language"], "en");
    assert_eq!(structured["site"], "example.com");
    assert!(structured.get("content_html").is_none());
    assert!(structured.get("content_markdown").is_none());
    assert!(structured.get("word_count").is_none());

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn extract_markdown_tool_returns_markdown_without_html() -> Result<(), Box<dyn Error>> {
    let client = spawn_client_and_server().await?;
    let html = example_html();

    let result = client
        .call_tool(
            CallToolRequestParams::new("extract_markdown").with_arguments(
                json!({
                    "html": html,
                    "url": "https://example.com"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert_eq!(result.is_error, Some(false));
    let structured = result
        .structured_content
        .clone()
        .expect("extract_markdown should return structured content");

    assert_eq!(structured["title"], "Example Domain");
    assert_eq!(structured["word_count"], 17);
    assert!(
        structured["content_markdown"]
            .as_str()
            .expect("markdown should be a string")
            .contains("documentation examples")
    );
    assert!(structured.get("content_html").is_none());

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn fetch_and_parse_url_tool_fetches_and_parses_remote_html() -> Result<(), Box<dyn Error>> {
    let fixture = spawn_fixture_server().await?;
    let client = spawn_client_and_server_with_broker(&fixture.socket).await?;

    let result = client
        .call_tool(
            CallToolRequestParams::new("fetch_and_parse_url")
                .with_arguments(json!({ "url": fixture.url }).as_object().unwrap().clone()),
        )
        .await?;

    assert_eq!(result.is_error, Some(false));
    let structured = result
        .structured_content
        .clone()
        .expect("fetch_and_parse_url should return structured content");
    let parsed: DefuddleResult = serde_json::from_value(structured)?;
    assert_eq!(parsed.title, "Example Domain");
    assert!(parsed.untrusted_external);

    client.cancel().await?;
    Ok(())
}
