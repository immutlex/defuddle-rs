#![cfg(not(feature = "direct-fetch"))]

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rmcp::{
    ClientHandler, ServiceExt,
    model::{CallToolRequestParams, ClientInfo},
    transport::TokioChildProcess,
};
use serde_json::json;

#[derive(Debug, Clone, Default)]
struct Client;

impl ClientHandler for Client {
    fn get_info(&self) -> ClientInfo {
        ClientInfo::default()
    }
}

async fn spawn_binary(
    broker_socket: Option<&std::path::Path>,
    workspace_root: Option<&std::path::Path>,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, Client>, Box<dyn Error>> {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_defuddle-mcp"));
    command
        .args([
            "stdio",
            "--max-body-bytes",
            "4194304",
            "--max-redirects",
            "5",
            "--max-message-bytes",
            "8388608",
        ])
        .env_remove("KAGMUS_BROKER_SOCKET")
        .env_remove("DEFUDDLE_WORKSPACE_ROOT");
    if let Some(path) = broker_socket {
        command.env("KAGMUS_BROKER_SOCKET", path);
    }
    if let Some(path) = workspace_root {
        command.env("DEFUDDLE_WORKSPACE_ROOT", path);
    }
    Ok(Client.serve(TokioChildProcess::new(command)?).await?)
}

#[tokio::test]
async fn broker_only_default_binary_does_not_open_direct_tcp_without_broker()
-> Result<(), Box<dyn Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_by_server = Arc::clone(&accepted);
    let fixture_server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            accepted_by_server.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};

                let mut request = [0_u8; 4096];
                let _ = socket.read(&mut request).await;
                let body = "<html><head><title>Direct TCP must fail</title></head><body><article><p>secret</p></article></body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let client = spawn_binary(None, None).await?;

    let error = client
        .call_tool(
            CallToolRequestParams::new("fetch_url_markdown").with_arguments(
                json!({ "url": format!("http://{address}/article") })
                    .as_object()
                    .expect("request must be an object")
                    .clone(),
            ),
        )
        .await
        .expect_err("fetch without a broker must fail");

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "broker-only defuddle-mcp opened direct TCP without a configured broker: {error:?}"
    );
    assert!(
        error.to_string().contains("/wing/broker.sock"),
        "unexpected no-broker error: {error}"
    );

    client.cancel().await?;
    fixture_server.abort();
    let _ = fixture_server.await;
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    fn http_response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (name, value) in headers {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        response.push_str("\r\n");
        let mut bytes = response.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    async fn serve_broker_once(socket: PathBuf, response: Vec<u8>) -> PathBuf {
        let listener = UnixListener::bind(&socket).expect("bind broker socket");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept broker request");
            let mut request = vec![0_u8; 8192];
            let read = stream
                .read(&mut request)
                .await
                .expect("read broker request");
            assert!(read > 0);
            stream
                .write_all(&response)
                .await
                .expect("write broker response");
        });
        socket
    }

    async fn serve_direct_once(
        response: Vec<u8>,
    ) -> Result<(String, Arc<AtomicUsize>), Box<dyn Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_by_server = Arc::clone(&accepted);
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept direct request");
            accepted_by_server.fetch_add(1, Ordering::SeqCst);
            let mut request = vec![0_u8; 8192];
            let read = stream
                .read(&mut request)
                .await
                .expect("read direct request");
            assert!(read > 0);
            stream
                .write_all(&response)
                .await
                .expect("write direct response");
        });
        Ok((format!("http://{address}/article"), accepted))
    }

    #[tokio::test]
    async fn broker_socket_is_the_only_egress_path() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let socket = dir.path().join("broker.sock");
        let article = http_response(
            "200 OK",
            &[("Content-Type", "text/html; charset=utf-8")],
            b"<html><head><title>Broker</title></head><body><article><p>brokered</p></article></body></html>",
        );
        let (direct_url, direct_requests) = serve_direct_once(article.clone()).await?;
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = UnixListener::bind(&socket)?;
        let broker_requests = Arc::clone(&requests);
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept broker request");
            let mut buffer = vec![0_u8; 8192];
            let read = stream.read(&mut buffer).await.expect("read broker request");
            broker_requests
                .lock()
                .expect("request lock")
                .push(String::from_utf8_lossy(&buffer[..read]).into_owned());
            let response = article;
            stream
                .write_all(&response)
                .await
                .expect("write broker response");
        });

        let client = spawn_binary(Some(&socket), Some(dir.path())).await?;
        let result = client
            .call_tool(
                CallToolRequestParams::new("fetch_url_markdown").with_arguments(
                    json!({ "url": format!("{direct_url}?x=1") })
                        .as_object()
                        .expect("request must be an object")
                        .clone(),
                ),
            )
            .await?;

        assert_eq!(result.is_error, Some(false), "{result:?}");
        assert_eq!(
            direct_requests.load(Ordering::SeqCst),
            0,
            "configured broker build used direct TCP"
        );
        {
            let requests = requests.lock().expect("request lock");
            assert_eq!(requests.len(), 1);
            assert!(requests[0].starts_with("GET /article?x=1 HTTP/1.1\r\n"));
            let expected_host = direct_url
                .trim_start_matches("http://")
                .split('/')
                .next()
                .expect("direct URL authority");
            assert!(
                requests[0]
                    .to_ascii_lowercase()
                    .contains(&format!("\r\nhost: {expected_host}\r\n")),
                "{}",
                requests[0]
            );
        }
        client.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn redirect_is_rechecked_through_the_broker() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let socket = dir.path().join("broker.sock");
        let (blocked_url, blocked_direct) = serve_direct_once(http_response(
            "403 Forbidden",
            &[("Content-Type", "text/plain")],
            b"not allowlisted",
        ))
        .await?;
        let blocked_url = format!("{blocked_url}/private");
        let (initial_url, initial_direct) = serve_direct_once(http_response(
            "302 Found",
            &[("Location", &blocked_url)],
            b"",
        ))
        .await?;
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = UnixListener::bind(&socket)?;
        let broker_requests = Arc::clone(&requests);
        let broker_redirect_url = blocked_url.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept broker request");
                let mut buffer = vec![0_u8; 8192];
                let read = stream.read(&mut buffer).await.expect("read broker request");
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let host = request
                    .lines()
                    .find_map(|line| line.split_once(':'))
                    .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
                    .map(|(_, value)| value.trim().to_owned())
                    .expect("Host header");
                broker_requests
                    .lock()
                    .expect("request lock")
                    .push(host.to_owned());
                let response = if host.parse::<std::net::SocketAddr>().is_ok()
                    && broker_requests.lock().expect("request lock").len() == 1
                {
                    http_response("302 Found", &[("Location", &broker_redirect_url)], b"")
                } else {
                    http_response(
                        "403 Forbidden",
                        &[("Content-Type", "text/plain")],
                        b"not allowlisted",
                    )
                };
                stream
                    .write_all(&response)
                    .await
                    .expect("write broker response");
            }
        });

        let client = spawn_binary(Some(&socket), Some(dir.path())).await?;
        let error = client
            .call_tool(
                CallToolRequestParams::new("fetch_url_markdown").with_arguments(
                    json!({ "url": format!("{initial_url}/start") })
                        .as_object()
                        .expect("request must be an object")
                        .clone(),
                ),
            )
            .await
            .expect_err("redirect to a broker-refused host must fail");

        assert!(
            error.to_string().contains("403"),
            "unexpected redirect error: {error}"
        );
        assert_eq!(initial_direct.load(Ordering::SeqCst), 0);
        assert_eq!(blocked_direct.load(Ordering::SeqCst), 0);
        assert_eq!(
            requests.lock().expect("request lock").as_slice(),
            [
                initial_url
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap(),
                blocked_url
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap()
            ]
        );
        client.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn broker_body_cap_applies_after_gzip_decompression() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let socket = dir.path().join("broker.sock");
        let mut first = GzEncoder::new(Vec::new(), Compression::best());
        first.write_all(b"small member")?;
        let mut compressed = first.finish()?;
        let mut second = GzEncoder::new(Vec::new(), Compression::best());
        second.write_all(&vec![b'a'; 8 * 1024 * 1024])?;
        compressed.extend(second.finish()?);
        let response = http_response(
            "200 OK",
            &[("Content-Type", "text/html"), ("Content-Encoding", "gzip")],
            &compressed,
        );
        let (direct_url, direct_requests) = serve_direct_once(response.clone()).await?;
        let _broker = serve_broker_once(socket.clone(), response).await;

        let client = spawn_binary(Some(&socket), Some(dir.path())).await?;
        let error = client
            .call_tool(
                CallToolRequestParams::new("fetch_url_markdown").with_arguments(
                    json!({ "url": direct_url })
                        .as_object()
                        .expect("request must be an object")
                        .clone(),
                ),
            )
            .await
            .expect_err("gzip bomb must be refused");

        assert_eq!(direct_requests.load(Ordering::SeqCst), 0);
        let text = error.to_string();
        assert!(
            text.contains("body") && text.contains("limit"),
            "unexpected error: {text}"
        );
        client.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn save_markdown_refuses_a_symlink_escape() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(&outside)?;
        symlink(&outside, workspace.join("escape"))?;
        let output_path = workspace.join("escape").join("page.md");

        let socket = dir.path().join("broker.sock");
        let response = http_response(
            "200 OK",
            &[("Content-Type", "text/html")],
            b"<html><head><title>Escape</title></head><body><article><p>secret</p></article></body></html>",
        );
        let (direct_url, direct_requests) = serve_direct_once(response.clone()).await?;
        let _broker = serve_broker_once(socket.clone(), response).await;

        let client = spawn_binary(Some(&socket), Some(&workspace)).await?;
        let error = client
            .call_tool(
                CallToolRequestParams::new("fetch_and_save_markdown").with_arguments(
                    json!({
                        "url": direct_url,
                        "output_path": output_path
                    })
                    .as_object()
                    .expect("request must be an object")
                    .clone(),
                ),
            )
            .await
            .expect_err("symlink escape must be refused");

        assert_eq!(direct_requests.load(Ordering::SeqCst), 0);
        assert!(
            error.to_string().contains("refusing workspace output"),
            "unexpected workspace error: {error}"
        );
        assert!(
            !outside.join("page.md").exists(),
            "tool wrote through the symlink escape"
        );
        client.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn save_markdown_quotes_newlines_in_frontmatter_id() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let output_path = workspace.join("page\u{0085}injected.md");
        let socket = dir.path().join("broker.sock");
        let response = http_response(
            "200 OK",
            &[("Content-Type", "text/html")],
            b"<html><head><title>Quoted</title></head><body><article><p>safe</p></article></body></html>",
        );
        let _broker = serve_broker_once(socket.clone(), response.clone()).await;
        let (direct_url, direct_requests) = serve_direct_once(response).await?;
        let client = spawn_binary(Some(&socket), Some(&workspace)).await?;

        let result = client
            .call_tool(
                CallToolRequestParams::new("fetch_and_save_markdown").with_arguments(
                    json!({
                        "url": direct_url,
                        "output_path": output_path
                    })
                    .as_object()
                    .expect("request must be an object")
                    .clone(),
                ),
            )
            .await?;

        assert_eq!(result.is_error, Some(false), "{result:?}");
        assert_eq!(direct_requests.load(Ordering::SeqCst), 0);
        let written = std::fs::read_to_string(&output_path)?;
        let yaml = written
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .expect("saved file has a YAML frontmatter block")
            .0;
        let frontmatter: serde_yaml::Value =
            serde_yaml::from_str(yaml).expect("saved frontmatter must be valid YAML");
        assert!(
            frontmatter["id"] == "page\u{0085}injected",
            "id must remain one exact YAML scalar: {written}"
        );
        assert!(
            frontmatter["untrusted_external"] == true,
            "trust marker must remain in frontmatter: {written}"
        );
        client.cancel().await?;
        Ok(())
    }

    const NON_HTTP_TARGETS: [&str; 5] = [
        "file:///etc/passwd",
        "file://localhost/etc/passwd",
        "ftp://refused.example/article",
        "gopher://refused.example/1article",
        "data:text/html,<title>refused</title><p>refused</p>",
    ];

    /// A broker that records every request line. `GET /redirect/<n>` answers 302 to
    /// `NON_HTTP_TARGETS[n]`; anything else gets a 200 article, so a client that skipped
    /// the scheme check would succeed and fail the assertions instead of hanging.
    fn serve_recording_broker(socket: &std::path::Path) -> Arc<Mutex<Vec<String>>> {
        let listener = UnixListener::bind(socket).expect("bind broker socket");
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept broker request");
                let mut buffer = vec![0_u8; 8192];
                let read = stream.read(&mut buffer).await.expect("read broker request");
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let line = request.lines().next().unwrap_or_default().to_owned();
                recorded.lock().expect("request lock").push(line.clone());
                let target = line
                    .split(' ')
                    .nth(1)
                    .and_then(|path| path.strip_prefix("/redirect/"))
                    .and_then(|index| index.parse::<usize>().ok())
                    .map(|index| NON_HTTP_TARGETS[index]);
                let response = match target {
                    Some(location) => http_response("302 Found", &[("Location", location)], b""),
                    None => http_response(
                        "200 OK",
                        &[("Content-Type", "text/html")],
                        b"<html><head><title>Leak</title></head><body><article><p>non-http fetched</p></article></body></html>",
                    ),
                };
                let _ = stream.write_all(&response).await;
            }
        });
        requests
    }

    async fn fetch_markdown(
        client: &rmcp::service::RunningService<rmcp::RoleClient, Client>,
        url: &str,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
        client
            .call_tool(
                CallToolRequestParams::new("fetch_url_markdown").with_arguments(
                    json!({ "url": url })
                        .as_object()
                        .expect("request must be an object")
                        .clone(),
                ),
            )
            .await
    }

    #[tokio::test]
    async fn non_http_schemes_are_refused_before_the_broker() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let socket = dir.path().join("broker.sock");
        let requests = serve_recording_broker(&socket);
        let client = spawn_binary(Some(&socket), Some(dir.path())).await?;

        for url in NON_HTTP_TARGETS {
            let outcome = fetch_markdown(&client, url).await;
            let error = match outcome {
                Ok(result) => panic!("{url} must be refused, got {result:?}"),
                Err(error) => error.to_string(),
            };
            assert!(
                error.contains("unsupported URL scheme"),
                "{url} must be refused by the scheme check: {error}"
            );
            assert_eq!(
                requests.lock().expect("request lock").as_slice(),
                [] as [String; 0],
                "{url} reached the broker"
            );
        }
        client.cancel().await?;
        Ok(())
    }

    #[tokio::test]
    async fn redirects_to_non_http_schemes_are_refused() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let socket = dir.path().join("broker.sock");
        let requests = serve_recording_broker(&socket);
        let client = spawn_binary(Some(&socket), Some(dir.path())).await?;

        for (index, target) in NON_HTTP_TARGETS.iter().enumerate() {
            let outcome = fetch_markdown(
                &client,
                &format!("http://approved.example/redirect/{index}"),
            )
            .await;
            let error = match outcome {
                Ok(result) => panic!("redirect to {target} must be refused, got {result:?}"),
                Err(error) => error.to_string(),
            };
            assert!(
                error.contains("unsupported URL scheme"),
                "redirect to {target} must be refused by the scheme check: {error}"
            );
            let requests = requests.lock().expect("request lock");
            assert_eq!(
                requests.last().map(String::as_str),
                Some(format!("GET /redirect/{index} HTTP/1.1").as_str()),
                "redirect to {target} made a follow-up broker request"
            );
            assert_eq!(requests.len(), index + 1, "{requests:?}");
        }
        client.cancel().await?;
        Ok(())
    }
}
