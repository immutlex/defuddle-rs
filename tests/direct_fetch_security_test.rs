#![cfg(feature = "direct-fetch")]

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn direct_fetch_rejects_resolved_loopback_before_connecting() -> Result<(), Box<dyn Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_by_server = Arc::clone(&accepted);
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept direct request");
        accepted_by_server.fetch_add(1, Ordering::SeqCst);
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut request = vec![0_u8; 4096];
        let read = socket
            .read(&mut request)
            .await
            .expect("read direct request");
        assert!(read > 0);
        let body = "<html><head><title>Loopback</title></head><body><article>private</article></body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write direct response");
    });

    let error = defuddle_rs::Defuddle::fetch_and_parse(
        &format!("http://localhost:{}/private", address.port()),
        defuddle_rs::FetchLimits {
            max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
            max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
        },
    )
    .await
    .expect_err("direct fetch must reject loopback DNS resolution");

    assert!(
        error.to_string().contains("loopback"),
        "unexpected fetch error: {error}"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "direct fetch connected before validating the resolved address"
    );
    Ok(())
}

#[tokio::test]
async fn direct_fetch_refuses_every_address_that_is_not_public() -> Result<(), Box<dyn Error>> {
    for host in [
        "0.0.0.1",
        "255.255.255.255",
        "192.88.99.1",
        "[::1]",
        "[::127.0.0.1]",
        "[::ffff:127.0.0.1]",
        "[64:ff9b::7f00:1]",
        "[2002:7f00:1::1]",
        "[fd00::1]",
    ] {
        let error = defuddle_rs::Defuddle::fetch_and_parse(
            &format!("http://{host}/private"),
            defuddle_rs::FetchLimits {
                max_body_bytes: std::num::NonZeroUsize::new(4_194_304).unwrap(),
                max_redirects: std::num::NonZeroUsize::new(5).unwrap(),
            },
        )
        .await
        .expect_err("an address that is not public is refused")
        .to_string();
        assert!(
            error.contains("is not allowed for direct fetch"),
            "{host}: {error}"
        );
    }
    Ok(())
}
