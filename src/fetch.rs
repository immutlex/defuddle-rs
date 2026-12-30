//! HTTP fetch through Kagmus's broker, with an optional standalone direct-fetch feature.

#[cfg(feature = "direct-fetch")]
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use flate2::read::MultiGzDecoder;
#[cfg(unix)]
use http_body_util::BodyExt;
use hyper::StatusCode;
use url::Url;

use crate::DefuddleError;

#[cfg(not(feature = "direct-fetch"))]
const DEFAULT_BROKER_SOCKET: &str = "/wing/broker.sock";

/// What one fetch may hold in memory and how far it follows redirects. The
/// caller gives both.
#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    /// Bytes of one response body, as received and as decoded.
    pub max_body_bytes: NonZeroUsize,
    /// Redirects followed before the fetch is refused.
    pub max_redirects: NonZeroUsize,
}

struct FetchResponse {
    status: StatusCode,
    location: Option<String>,
    content_encoding: Option<String>,
    body: Vec<u8>,
}

/// Fetch an HTML document, routing redirects through the same transport for every hop.
pub async fn get(url: &str, limits: FetchLimits) -> Result<String, DefuddleError> {
    let broker_socket = std::env::var_os("KAGMUS_BROKER_SOCKET").map(PathBuf::from);
    get_with_broker(url, broker_socket.as_deref(), limits).await
}

pub(crate) async fn get_with_broker(
    url: &str,
    broker_socket: Option<&std::path::Path>,
    limits: FetchLimits,
) -> Result<String, DefuddleError> {
    let max_body_bytes = limits.max_body_bytes.get();
    let max_redirects = limits.max_redirects.get();
    let mut current = parse_fetch_url(url)?;

    for redirect_count in 0..=max_redirects {
        let response = fetch_once(&current, broker_socket, max_body_bytes).await?;

        if response.status.is_redirection() {
            let location = response.location.ok_or_else(|| {
                DefuddleError::Fetch(format!("{} returned a redirect without Location", current))
            })?;
            if redirect_count == max_redirects {
                return Err(DefuddleError::Fetch(format!(
                    "redirect limit exceeded after {max_redirects} hops (--max-redirects)"
                )));
            }
            let joined = current.join(&location).map_err(|error| {
                DefuddleError::InvalidUrl(format!("redirect Location {location:?}: {error}"))
            })?;
            current = parse_fetch_url(joined.as_str())?;
            continue;
        }

        if !response.status.is_success() {
            return Err(DefuddleError::Fetch(format!(
                "fetch {} failed with HTTP {}",
                current, response.status
            )));
        }

        let body = decode_body(
            response.content_encoding.as_deref(),
            response.body,
            max_body_bytes,
        )?;
        return Ok(String::from_utf8_lossy(&body).into_owned());
    }

    unreachable!("redirect loop returns or errors")
}

fn parse_fetch_url(url: &str) -> Result<Url, DefuddleError> {
    let parsed = Url::parse(url).map_err(|error| DefuddleError::InvalidUrl(error.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(DefuddleError::InvalidUrl(format!(
            "unsupported URL scheme {:?}",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(DefuddleError::InvalidUrl("URL has no host".to_owned()));
    }
    Ok(parsed)
}

async fn fetch_once(
    url: &Url,
    broker_socket: Option<&std::path::Path>,
    max_body_bytes: usize,
) -> Result<FetchResponse, DefuddleError> {
    if let Some(socket) = broker_socket {
        return fetch_via_broker(url, socket.to_owned(), max_body_bytes).await;
    }

    #[cfg(feature = "direct-fetch")]
    {
        fetch_direct(url, max_body_bytes).await
    }

    #[cfg(not(feature = "direct-fetch"))]
    {
        fetch_via_broker(url, PathBuf::from(DEFAULT_BROKER_SOCKET), max_body_bytes).await
    }
}

#[cfg(unix)]
fn authority(url: &Url) -> Result<String, DefuddleError> {
    let host = url
        .host()
        .ok_or_else(|| DefuddleError::InvalidUrl("URL has no host".to_owned()))?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    Ok(authority)
}

#[cfg(unix)]
fn request_target(url: &Url) -> String {
    url.path().to_owned()
        + &url
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default()
}

#[cfg(unix)]
async fn fetch_via_broker(
    url: &Url,
    socket: PathBuf,
    max_body_bytes: usize,
) -> Result<FetchResponse, DefuddleError> {
    use bytes::Bytes;
    use http_body_util::Empty;
    use hyper::Request;
    use hyper::client::conn::http1;
    use hyper::header::{ACCEPT_ENCODING, HOST};
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(&socket).await.map_err(|error| {
        DefuddleError::Fetch(format!(
            "Kagmus broker {} is unavailable: {error}",
            socket.display()
        ))
    })?;
    let io = TokioIo::new(stream);
    let (mut sender, connection) = http1::handshake(io).await.map_err(|error| {
        DefuddleError::Fetch(format!("Kagmus broker handshake for {url} failed: {error}"))
    })?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::debug!(%error, "Kagmus broker connection closed");
        }
    });

    let request = Request::builder()
        .method("GET")
        .uri(request_target(url))
        .header(HOST, authority(url)?)
        .header(ACCEPT_ENCODING, "identity")
        .body(Empty::<Bytes>::new())
        .map_err(|error| {
            DefuddleError::Fetch(format!("build broker request for {url}: {error}"))
        })?;
    let response = sender.send_request(request).await.map_err(|error| {
        DefuddleError::Fetch(format!("broker request for {url} failed: {error}"))
    })?;
    collect_response(response, max_body_bytes).await
}

#[cfg(not(unix))]
async fn fetch_via_broker(
    _url: &Url,
    socket: PathBuf,
    _max_body_bytes: usize,
) -> Result<FetchResponse, DefuddleError> {
    Err(DefuddleError::Fetch(format!(
        "Kagmus Unix broker {} is unsupported on this platform",
        socket.display()
    )))
}

#[cfg(unix)]
async fn collect_response(
    response: hyper::Response<hyper::body::Incoming>,
    max_body_bytes: usize,
) -> Result<FetchResponse, DefuddleError> {
    use hyper::header::{CONTENT_ENCODING, LOCATION};

    let status = response.status();
    let location = response
        .headers()
        .get(LOCATION)
        .map(|value| {
            value.to_str().map(str::to_owned).map_err(|error| {
                DefuddleError::Fetch(format!("invalid redirect Location header: {error}"))
            })
        })
        .transpose()?;
    let content_encoding = response
        .headers()
        .get(CONTENT_ENCODING)
        .map(|value| {
            value.to_str().map(str::to_owned).map_err(|error| {
                DefuddleError::Fetch(format!("invalid Content-Encoding header: {error}"))
            })
        })
        .transpose()?;

    let mut body = Vec::new();
    let mut incoming = response.into_body();
    while let Some(frame) = incoming.frame().await {
        let frame =
            frame.map_err(|error| DefuddleError::Fetch(format!("read response body: {error}")))?;
        if let Ok(chunk) = frame.into_data() {
            if chunk.len() > max_body_bytes - body.len() {
                return Err(DefuddleError::Fetch(format!(
                    "encoded response body limit of {max_body_bytes} bytes (--max-body-bytes) exceeded"
                )));
            }
            body.extend_from_slice(&chunk);
        }
    }

    Ok(FetchResponse {
        status,
        location,
        content_encoding,
        body,
    })
}

/// The one place an HTTP client is built in this repository. No duration ends
/// a request: the library's idle-pool and unacknowledged-data clocks are off,
/// nothing is replayed, and TCP keepalive stays on.
#[cfg(feature = "direct-fetch")]
fn http_client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder()
        .pool_idle_timeout(None)
        .retry(reqwest::retry::never());
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let builder = builder.tcp_user_timeout(None);
    builder
}

#[cfg(feature = "direct-fetch")]
async fn fetch_direct(url: &Url, max_body_bytes: usize) -> Result<FetchResponse, DefuddleError> {
    use reqwest::header::ACCEPT_ENCODING as REQWEST_ACCEPT_ENCODING;
    use reqwest::redirect::Policy;

    let host = url
        .host_str()
        .ok_or_else(|| DefuddleError::InvalidUrl("URL has no host".to_owned()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| DefuddleError::InvalidUrl(format!("URL {} has no known port", url)))?;
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| {
            DefuddleError::Fetch(format!("resolve {host} for direct fetch: {error}"))
        })?;
    let mut selected = None;
    let mut rejected = None;
    for address in addresses {
        match validate_resolved_address(address.ip()) {
            Ok(()) => {
                selected = Some(address);
                break;
            }
            Err(error) => {
                rejected.get_or_insert(error);
            }
        }
    }
    let address = selected.ok_or_else(|| {
        rejected.unwrap_or_else(|| {
            DefuddleError::Fetch(format!("direct fetch of {host} produced no addresses"))
        })
    })?;

    let client = http_client_builder()
        .no_proxy()
        .redirect(Policy::none())
        .resolve(host, address)
        .use_rustls_tls()
        .tls_built_in_native_certs(true)
        .tls_built_in_webpki_certs(true)
        .user_agent(
            "Mozilla/5.0 (compatible; defuddle-rs/0.1; +https://github.com/npiesco/defuddle-rs)",
        )
        .build()
        .map_err(|error| DefuddleError::Fetch(format!("build direct client for {url}: {error}")))?;
    let mut response = client
        .get(url.clone())
        .header(REQWEST_ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|error| {
            DefuddleError::Fetch(format!("direct request for {url} at {address}: {error}"))
        })?;
    let status = StatusCode::from_u16(response.status().as_u16())
        .map_err(|error| DefuddleError::Fetch(format!("invalid response status: {error}")))?;
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .map(|value| {
            value.to_str().map(str::to_owned).map_err(|error| {
                DefuddleError::Fetch(format!("invalid redirect Location header: {error}"))
            })
        })
        .transpose()?;
    let content_encoding = response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .map(|value| {
            value.to_str().map(str::to_owned).map_err(|error| {
                DefuddleError::Fetch(format!("invalid Content-Encoding header: {error}"))
            })
        })
        .transpose()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        DefuddleError::Fetch(format!("read direct response body for {url}: {error}"))
    })? {
        if chunk.len() > max_body_bytes - body.len() {
            return Err(DefuddleError::Fetch(format!(
                "encoded response body limit of {max_body_bytes} bytes (--max-body-bytes) exceeded"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(FetchResponse {
        status,
        location,
        content_encoding,
        body,
    })
}

#[cfg(feature = "direct-fetch")]
fn validate_resolved_address(address: IpAddr) -> Result<(), DefuddleError> {
    let disallowed = match address {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000)
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                validate_resolved_address(IpAddr::V4(mapped)).is_err()
            } else {
                ip.is_loopback()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
                    || ip.is_unspecified()
                    || ip.is_multicast()
            }
        }
    };
    if disallowed {
        let kind = if address.is_loopback() {
            "loopback"
        } else if matches!(
            address,
            IpAddr::V4(ip)
                if ip.is_link_local()
                    || (ip.octets()[0] == 100
                        && (ip.octets()[1] & 0b1100_0000) == 0b0100_0000)
        ) {
            "link-local/CGNAT"
        } else {
            "local/private"
        };
        Err(DefuddleError::Fetch(format!(
            "resolved {kind} address {address} is not allowed for direct fetch"
        )))
    } else {
        Ok(())
    }
}

fn decode_body(
    content_encoding: Option<&str>,
    body: Vec<u8>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, DefuddleError> {
    let normalized = content_encoding
        .unwrap_or("identity")
        .trim()
        .to_ascii_lowercase();
    let decoded = match normalized.as_str() {
        "" | "identity" => body,
        "gzip" => {
            use std::io::Read;

            let decoder = MultiGzDecoder::new(body.as_slice());
            let mut decoded = Vec::new();
            decoder
                .take((max_body_bytes as u64).saturating_add(1))
                .read_to_end(&mut decoded)
                .map_err(|error| {
                    DefuddleError::Fetch(format!("decode gzip response body: {error}"))
                })?;
            decoded
        }
        other => {
            return Err(DefuddleError::Fetch(format!(
                "unsupported response Content-Encoding {other:?}"
            )));
        }
    };
    if decoded.len() > max_body_bytes {
        return Err(DefuddleError::Fetch(format!(
            "response body limit of {max_body_bytes} bytes (--max-body-bytes) exceeded"
        )));
    }
    Ok(decoded)
}
