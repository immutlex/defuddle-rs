#![cfg(unix)]

use std::error::Error;
use std::path::{Path, PathBuf};

use rmcp::{
    ClientHandler, ServiceExt,
    model::{CallToolRequestParams, ClientInfo},
};
use serde_json::json;
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[derive(Debug, Clone, Default)]
struct DummyClient;

impl ClientHandler for DummyClient {
    fn get_info(&self) -> ClientInfo {
        ClientInfo::default()
    }
}

async fn spawn_client_and_server_with_workspace_root(
    workspace_root: Option<&Path>,
    broker_socket: Option<&Path>,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, DummyClient>, Box<dyn Error>> {
    let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
    let workspace_root = workspace_root.map(Path::to_path_buf);
    let broker_socket = broker_socket.map(Path::to_path_buf);

    tokio::spawn(async move {
        let server = defuddle_rs::mcp::DefuddleMcpServer::with_workspace_and_broker(
            workspace_root,
            broker_socket,
            defuddle_rs::FetchLimits {
                max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
                max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
            },
        );
        let running = server
            .serve(server_transport)
            .await
            .expect("server should start");
        running.waiting().await.expect("server should stay healthy");
    });

    Ok(DummyClient.serve(client_transport).await?)
}

struct BrokerFixture {
    url: String,
    socket: PathBuf,
    _dir: TempDir,
}

async fn spawn_fixture_server(fixture_name: &'static str) -> Result<BrokerFixture, Box<dyn Error>> {
    let dir = tempdir()?;
    let socket = dir.path().join("broker.sock");
    let path = format!(
        "{}/tests/fixtures/{fixture_name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let html = std::fs::read_to_string(path).expect("fixture should load");

    let listener = UnixListener::bind(&socket)?;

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
        url: "https://fixture.example/page".to_owned(),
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
async fn fetch_url_markdown_returns_plain_text_not_json() -> Result<(), Box<dyn Error>> {
    let fixture = spawn_fixture_server("fasterthanlime.html").await?;
    let client = spawn_client_and_server_with_workspace_root(None, Some(&fixture.socket)).await?;

    let result = client
        .call_tool(
            CallToolRequestParams::new("fetch_url_markdown")
                .with_arguments(json!({ "url": fixture.url }).as_object().unwrap().clone()),
        )
        .await?;

    assert_eq!(result.is_error, Some(false));

    // Must NOT return structured_content — plain text only avoids the CLI's /tmp save
    assert!(
        result.structured_content.is_none(),
        "fetch_url_markdown must return plain text, not Json<T>"
    );

    let text = first_text(&result);
    assert!(!text.is_empty(), "content_markdown must not be empty");
    assert!(
        text.starts_with("[untrusted external content]\n\n"),
        "fetched markdown must be visibly marked external: {text}"
    );

    // Must be plain markdown, not a JSON object literal
    assert!(
        serde_json::from_str::<serde_json::Value>(text)
            .map(|v| !v.is_object())
            .unwrap_or(true),
        "text content must not be a JSON object"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn fetch_url_markdown_fits_inline_for_typical_article() -> Result<(), Box<dyn Error>> {
    // rust_blog.html is a typical article-length page (~19 KB HTML)
    let fixture = spawn_fixture_server("rust_blog.html").await?;
    let client = spawn_client_and_server_with_workspace_root(None, Some(&fixture.socket)).await?;

    let result = client
        .call_tool(
            CallToolRequestParams::new("fetch_url_markdown")
                .with_arguments(json!({ "url": fixture.url }).as_object().unwrap().clone()),
        )
        .await?;

    assert_eq!(result.is_error, Some(false));
    let text = first_text(&result);
    assert!(
        text.len() < 25_000,
        "rust_blog markdown is {} bytes, exceeds 25 KB inline threshold",
        text.len()
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn fetch_and_save_markdown_writes_file_and_returns_confirmation() -> Result<(), Box<dyn Error>>
{
    let fixture = spawn_fixture_server("fasterthanlime.html").await?;
    let dir = tempdir()?;
    let client =
        spawn_client_and_server_with_workspace_root(Some(dir.path()), Some(&fixture.socket))
            .await?;
    let output_path = dir.path().join("out.md");

    let result = client
        .call_tool(
            CallToolRequestParams::new("fetch_and_save_markdown").with_arguments(
                json!({
                    "url": fixture.url,
                    "output_path": output_path.to_str().unwrap()
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert_eq!(result.is_error, Some(false));

    let written = std::fs::read_to_string(&output_path)?;
    assert!(!written.is_empty(), "written file must not be empty");
    assert!(
        written.starts_with("---\n"),
        "file must start with YAML frontmatter, got: {:?}",
        &written[..written.len().min(40)]
    );
    assert!(
        written.contains("title:"),
        "frontmatter must include title field"
    );
    assert!(
        written.contains("id:"),
        "frontmatter must include id field for watcher registration"
    );
    assert!(
        written.contains("untrusted_external: true"),
        "frontmatter must mark fetched content as untrusted"
    );
    // Frontmatter block must close before the markdown body
    let after_open = &written[4..];
    assert!(
        after_open.contains("\n---\n"),
        "frontmatter must be closed with ---"
    );

    let confirmation = first_text(&result);
    assert!(
        confirmation.len() < 200,
        "confirmation should be short, not the full markdown ({} bytes)",
        confirmation.len()
    );
    assert!(
        confirmation.contains("Saved"),
        "confirmation should say Saved, got: {confirmation}"
    );

    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn fetch_and_save_markdown_creates_missing_parent_dirs() -> Result<(), Box<dyn Error>> {
    let fixture = spawn_fixture_server("fasterthanlime.html").await?;
    let dir = tempdir()?;
    let client =
        spawn_client_and_server_with_workspace_root(Some(dir.path()), Some(&fixture.socket))
            .await?;
    // nested/deep does not exist — tool must create it
    let output_path = dir.path().join("nested").join("deep").join("out.md");

    let result = client
        .call_tool(
            CallToolRequestParams::new("fetch_and_save_markdown").with_arguments(
                json!({
                    "url": fixture.url,
                    "output_path": output_path.to_str().unwrap()
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert_eq!(
        result.is_error,
        Some(false),
        "tool must succeed even when parent dirs are missing"
    );
    assert!(
        output_path.exists(),
        "file must exist after tool call with missing parent dirs"
    );

    client.cancel().await?;
    Ok(())
}
