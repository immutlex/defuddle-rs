#![cfg(all(unix, not(feature = "direct-fetch")))]

use std::error::Error;
use std::process::Stdio;
use std::sync::Arc;

use serde_json::Value;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Notify;

async fn send_json(
    stdin: &mut tokio::process::ChildStdin,
    value: &Value,
) -> Result<(), Box<dyn Error>> {
    stdin.write_all(value.to_string().as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_until_id(
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    id: i64,
) -> Result<Vec<i64>, Box<dyn Error>> {
    let mut line = String::new();
    let mut ids = Vec::new();
    loop {
        line.clear();
        let read = stdout.read_line(&mut line).await?;
        assert_ne!(read, 0, "defuddle-mcp closed stdout before response {id}");
        let message: Value = serde_json::from_str(&line)?;
        if let Some(message_id) = message.get("id").and_then(Value::as_i64) {
            ids.push(message_id);
            if message_id == id {
                return Ok(ids);
            }
        }
    }
}

#[tokio::test]
async fn cancelled_fetch_closes_the_broker_stream() -> Result<(), Box<dyn Error>> {
    let dir = tempdir()?;
    let socket = dir.path().join("broker.sock");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let broker_accepted = Arc::new(Notify::new());
    let broker_release = Arc::new(Notify::new());
    let accepted = Arc::clone(&broker_accepted);
    let release = Arc::clone(&broker_release);
    let (delivered_tx, delivered) = tokio::sync::oneshot::channel();
    let listener = UnixListener::bind(&socket)?;
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept broker connection");
        let mut request = vec![0_u8; 8192];
        let read = stream
            .read(&mut request)
            .await
            .expect("read broker request");
        assert!(read > 0);
        accepted.notify_one();

        // Answer with a body far larger than the socket buffer. A server that honoured
        // the cancellation dropped the stream unread, so the write fails (EPIPE or
        // ECONNRESET). A server that disregarded it keeps reading, so the write completes.
        release.notified().await;
        let body = vec![b'a'; 8 * 1024 * 1024];
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(&body);
        let _ = delivered_tx.send(stream.write_all(&response).await);
    });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"))
        .args([
            "stdio",
            "--max-body-bytes",
            "4194304",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "8388608",
            "--workspace-root",
        ])
        .arg(&workspace)
        .env("KAGMUS_BROKER_SOCKET", &socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout);

    let params = rmcp::model::InitializeRequestParams::new(
        rmcp::model::ClientCapabilities::default(),
        rmcp::model::Implementation::new("defuddle-cancellation-test", "1"),
    )
    .with_protocol_version(rmcp::model::ProtocolVersion::V_2024_11_05);
    send_json(
        &mut stdin,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": params
        }),
    )
    .await?;
    let initialized = read_until_id(&mut stdout, 1).await?;
    assert_eq!(initialized, [1]);
    send_json(
        &mut stdin,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )
    .await?;

    send_json(
        &mut stdin,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "fetch_url_markdown",
                "arguments": {
                    "url": "https://approved.example/article"
                }
            }
        }),
    )
    .await?;
    broker_accepted.notified().await;

    send_json(
        &mut stdin,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {
                "requestId": 2
            }
        }),
    )
    .await?;
    send_json(
        &mut stdin,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "ping"
        }),
    )
    .await?;

    let seen = read_until_id(&mut stdout, 3).await?;
    assert!(seen.contains(&3));
    assert!(!seen.contains(&2), "cancelled call received a response");
    broker_release.notify_one();
    let delivered = delivered.await?;
    assert!(
        delivered.is_err(),
        "cancelled fetch kept the broker stream open and read the whole response"
    );

    drop(stdin);
    let status = child.wait().await?;
    assert!(status.success(), "defuddle-mcp exit status: {status}");
    Ok(())
}
