//! `--max-message-bytes` bounds what one MCP message holds in memory, on both
//! transports.

use std::error::Error;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

fn server(mode: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"));
    command
        .args(mode)
        .args([
            "--max-body-bytes",
            "4194304",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "1024",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn a_stdio_message_over_the_bound_is_refused_by_name() -> Result<(), Box<dyn Error>> {
    let mut child = server(&["stdio"]).spawn()?;
    let mut input = child.stdin.take().expect("piped stdin");
    // No newline: without a bound the server keeps reading until end of input.
    input.write_all(&[b'x'; 4096]).await?;
    let mut diagnostic = String::new();
    child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut diagnostic)
        .await?;
    assert!(!child.wait().await?.success(), "{diagnostic}");
    assert!(diagnostic.contains("--max-message-bytes"), "{diagnostic}");
    drop(input);
    Ok(())
}

#[tokio::test]
async fn an_http_body_over_the_bound_is_answered_413() -> Result<(), Box<dyn Error>> {
    let mut child = server(&["http", "--stateless", "--bind", "127.0.0.1:0"]).spawn()?;
    let mut lines = BufReader::new(child.stderr.take().expect("piped stderr")).lines();
    let line = lines.next_line().await?.expect("the listening line");
    let address = line
        .split("http://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .expect("an address in the listening line");
    let mut socket = tokio::net::TcpStream::connect(address).await?;
    let body = "x".repeat(4096);
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(request.as_bytes()).await?;
    let mut status = String::new();
    BufReader::new(socket).read_line(&mut status).await?;
    assert!(status.starts_with("HTTP/1.1 413"), "{status}");
    Ok(())
}
