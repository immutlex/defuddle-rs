//! What `--max-body-bytes` counts, seen through the built program and a broker
//! that answers with the bytes each test gives it.
#![cfg(unix)]

use std::error::Error;
use std::io::Write;
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;
use rmcp::{
    ClientHandler, ServiceError, ServiceExt,
    model::{CallToolRequestParams, CallToolResult},
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

const PAGE: &str = "<html><head><title>Arrived</title></head><body><article><p>Arrived at the page.</p></article></body></html>";

struct Client;
impl ClientHandler for Client {}

fn answer(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(body);
    answer
}

fn gzip(body: &str) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(body.as_bytes())?;
    encoder.finish()
}

/// Calls `tool` on a program whose broker gives `answers`, one to a connection.
/// `mode` is what comes before the limits on the command line.
async fn call(
    mode: &[&str],
    max_body_bytes: usize,
    workspace: &Path,
    answers: Vec<Vec<u8>>,
    tool: &'static str,
    arguments: Value,
) -> Result<Result<CallToolResult, ServiceError>, Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let socket = directory.path().join("broker.sock");
    let listener = UnixListener::bind(&socket)?;
    let broker = tokio::spawn(async move {
        for answer in answers {
            let (mut connection, _) = listener.accept().await.expect("accept the fetch");
            let mut request = Vec::new();
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = connection.read_buf(&mut request).await;
                assert_ne!(read.expect("read the request"), 0, "no request head");
            }
            // A program that does not want the whole answer hangs up on it.
            let _ = connection.write_all(&answer).await;
            let _ = connection.shutdown().await;
        }
    });
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"));
    command
        .args(mode)
        .args(["--max-body-bytes", &max_body_bytes.to_string()])
        .arg("--workspace-root")
        .arg(workspace)
        .env("KAGMUS_BROKER_SOCKET", &socket)
        .kill_on_drop(true);
    let client = Client.serve(TokioChildProcess::new(command)?).await?;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new(tool).with_arguments(
                arguments
                    .as_object()
                    .expect("arguments are an object")
                    .clone(),
            ),
        )
        .await;
    client.cancel().await?;
    broker.abort();
    Ok(outcome)
}

async fn fetch(
    max_body_bytes: usize,
    answers: Vec<Vec<u8>>,
) -> Result<Result<CallToolResult, ServiceError>, Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    call(
        &["stdio"],
        max_body_bytes,
        workspace.path(),
        answers,
        "fetch_url_markdown",
        json!({"url": "http://example.com/start"}),
    )
    .await
}

#[tokio::test]
async fn options_without_a_named_mode_are_those_of_stdio() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let fetched = call(
        &[],
        4096,
        workspace.path(),
        vec![answer("200 OK", "", PAGE.as_bytes())],
        "fetch_url_markdown",
        json!({"url": "http://example.com/start"}),
    )
    .await??;
    assert!(format!("{fetched:?}").contains("Arrived"), "{fetched:?}");
    Ok(())
}

#[tokio::test]
async fn a_redirect_is_followed_whatever_the_length_of_its_body() -> Result<(), Box<dyn Error>> {
    let fetched = fetch(
        1000,
        vec![
            answer(
                "302 Found",
                "Location: http://example.com/next\r\n",
                &[b'x'; 5000],
            ),
            answer("200 OK", "", PAGE.as_bytes()),
        ],
    )
    .await??;
    assert!(format!("{fetched:?}").contains("Arrived"), "{fetched:?}");
    Ok(())
}

#[tokio::test]
async fn a_long_body_that_was_not_encoded_is_not_called_encoded() -> Result<(), Box<dyn Error>> {
    let refused = fetch(20, vec![answer("200 OK", "", PAGE.as_bytes())])
        .await?
        .expect_err("a body over the limit is refused")
        .to_string();
    assert!(refused.contains("response body limit of 20"), "{refused}");
    assert!(!refused.contains("encoded"), "{refused}");
    Ok(())
}

#[tokio::test]
async fn a_body_that_grows_past_the_limit_is_refused() -> Result<(), Box<dyn Error>> {
    // Each byte that is no UTF-8 is three as text.
    let refused = fetch(1000, vec![answer("200 OK", "", &[0xff; 1000])])
        .await?
        .expect_err("text over the limit is refused")
        .to_string();
    assert!(refused.contains("text body limit of 1000"), "{refused}");
    fetch(3000, vec![answer("200 OK", "", &[0xff; 1000])]).await??;

    let bomb = gzip(&"x".repeat(1_000_000))?;
    assert!(bomb.len() < 4096, "{} encoded bytes", bomb.len());
    let refused = fetch(
        4096,
        vec![answer("200 OK", "Content-Encoding: gzip\r\n", &bomb)],
    )
    .await?
    .expect_err("a body over the limit once decoded is refused")
    .to_string();
    assert!(refused.contains("response body limit of 4096"), "{refused}");

    let mut unsized_answer =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n".to_vec();
    unsized_answer.extend_from_slice(&[b'x'; 5000]);
    let refused = fetch(4096, vec![unsized_answer])
        .await?
        .expect_err("a body of no stated length is counted")
        .to_string();
    assert!(refused.contains("response body limit of 4096"), "{refused}");
    Ok(())
}

#[tokio::test]
async fn a_page_that_cannot_take_its_place_leaves_no_file() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let output = workspace.path().join("page.md");
    std::fs::create_dir(&output)?;
    call(
        &["stdio"],
        4096,
        workspace.path(),
        vec![answer("200 OK", "", PAGE.as_bytes())],
        "fetch_and_save_markdown",
        json!({"url": "http://example.com/start", "output_path": output}),
    )
    .await?
    .expect_err("a folder is not replaced by a page");
    assert_eq!(std::fs::read_dir(workspace.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn every_content_encoding_header_is_read() -> Result<(), Box<dyn Error>> {
    let fetched = fetch(
        4096,
        vec![answer(
            "200 OK",
            "Content-Encoding: identity\r\nContent-Encoding: gzip\r\n",
            &gzip(PAGE)?,
        )],
    )
    .await??;
    assert!(format!("{fetched:?}").contains("Arrived"), "{fetched:?}");

    let refused = fetch(
        4096,
        vec![answer(
            "200 OK",
            "Content-Encoding: gzip\r\nContent-Encoding: gzip\r\n",
            &gzip(PAGE)?,
        )],
    )
    .await?
    .expect_err("a body encoded twice is refused")
    .to_string();
    assert!(refused.contains("gzip, gzip"), "{refused}");
    Ok(())
}

#[tokio::test]
async fn the_largest_limit_reads_a_gzip_body_and_a_cut_one_is_refused() -> Result<(), Box<dyn Error>>
{
    let encoded = gzip(PAGE)?;
    let fetched = fetch(
        usize::MAX,
        vec![answer("200 OK", "Content-Encoding: gzip\r\n", &encoded)],
    )
    .await??;
    assert!(format!("{fetched:?}").contains("Arrived"), "{fetched:?}");

    let cut = &encoded[..encoded.len() - 4];
    let refused = fetch(
        4096,
        vec![answer("200 OK", "Content-Encoding: gzip\r\n", cut)],
    )
    .await?
    .expect_err("a gzip body without its end is refused")
    .to_string();
    assert!(refused.contains("decode gzip"), "{refused}");
    Ok(())
}

#[tokio::test]
async fn markdown_that_search_could_not_read_is_not_saved() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let output = workspace.path().join("page.md");
    // The saved file names its source, so it is longer than the page.
    let url = format!("http://example.com/start?q={}", "a".repeat(500));
    let refused = call(
        &["stdio"],
        400,
        workspace.path(),
        vec![answer("200 OK", "", PAGE.as_bytes())],
        "fetch_and_save_markdown",
        json!({"url": url, "output_path": output}),
    )
    .await?
    .expect_err("Markdown over the limit is refused")
    .to_string();
    assert!(refused.contains("max_body_bytes"), "{refused}");
    assert_eq!(std::fs::read_dir(workspace.path())?.count(), 0);
    Ok(())
}
