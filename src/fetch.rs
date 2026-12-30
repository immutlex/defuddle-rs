//! HTTP fetch through Kagmus's broker, with an optional standalone direct-fetch feature.

use std::io::Write;
#[cfg(feature = "direct-fetch")]
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use flate2::write::MultiGzDecoder;
#[cfg(unix)]
use http_body_util::BodyExt;
use hyper::StatusCode;
use hyper::header::{CONTENT_ENCODING, HeaderMap, LOCATION};
#[cfg(feature = "direct-fetch")]
use url::Host;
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
    /// Decoded. Empty unless the status is a success: no other body is read.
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

        return text(response.body, max_body_bytes);
    }

    unreachable!("redirect loop returns or errors")
}

/// The body as text. One that is not UTF-8 is the only one that is copied, and
/// each fault in it takes more room as a replacement character than as a byte.
fn text(body: Vec<u8>, max_body_bytes: usize) -> Result<String, DefuddleError> {
    String::from_utf8(body).or_else(|error| {
        let body = error.into_bytes();
        let length: usize = body
            .utf8_chunks()
            .map(|chunk| {
                let fault = usize::from(!chunk.invalid().is_empty());
                chunk.valid().len() + fault * char::REPLACEMENT_CHARACTER.len_utf8()
            })
            .sum();
        if length > max_body_bytes {
            return Err(over_limit("response text", max_body_bytes));
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    })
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

fn location_of(headers: &HeaderMap) -> Result<Option<String>, DefuddleError> {
    headers
        .get(LOCATION)
        .map(|value| {
            value.to_str().map(str::to_owned).map_err(|error| {
                DefuddleError::Fetch(format!("invalid redirect Location header: {error}"))
            })
        })
        .transpose()
}

/// The coding a response body is in.
#[derive(Debug, Clone, Copy)]
enum Coding {
    Identity,
    Gzip,
}

/// Reads every `Content-Encoding` header of a response: each may list several
/// codings, and only `identity` changes nothing.
fn coding_of(headers: &HeaderMap) -> Result<Coding, DefuddleError> {
    let mut applied = Vec::new();
    for value in headers.get_all(CONTENT_ENCODING) {
        let value = value.to_str().map_err(|error| {
            DefuddleError::Fetch(format!("invalid Content-Encoding header: {error}"))
        })?;
        applied.extend(
            value
                .split(',')
                .map(|coding| coding.trim().to_ascii_lowercase())
                .filter(|coding| !coding.is_empty() && coding != "identity"),
        );
    }
    match applied.as_slice() {
        [] => Ok(Coding::Identity),
        [coding] if coding == "gzip" => Ok(Coding::Gzip),
        _ => Err(DefuddleError::Fetch(format!(
            "unsupported response Content-Encoding {:?}",
            applied.join(", ")
        ))),
    }
}

/// Bytes that are never more, held or reserved, than `max`.
struct Bounded {
    bytes: Vec<u8>,
    max: usize,
    /// A write was refused for passing `max`.
    over: bool,
}

impl Write for Bounded {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        let held = self.bytes.len();
        if chunk.len() > self.max - held {
            self.over = true;
            return Err(std::io::Error::other("body limit"));
        }
        let needed = held + chunk.len();
        if needed > self.bytes.capacity() {
            let capacity = self.bytes.capacity().saturating_mul(2);
            self.bytes
                .try_reserve_exact(capacity.clamp(needed, self.max) - held)?;
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The body of a successful response, decoded as it arrives, so that what was
/// received is never held beside what it decodes to.
struct Body {
    received: usize,
    sink: Sink,
}

enum Sink {
    Identity(Bounded),
    Gzip(Box<MultiGzDecoder<Bounded>>),
}

fn over_limit(what: &str, max_body_bytes: usize) -> DefuddleError {
    DefuddleError::Fetch(format!(
        "{what} body limit of {max_body_bytes} bytes (--max-body-bytes) exceeded"
    ))
}

fn held_error(held: &Bounded, error: std::io::Error) -> DefuddleError {
    if held.over {
        over_limit("response", held.max)
    } else {
        DefuddleError::Fetch(format!("hold response body: {error}"))
    }
}

fn gzip_error(decoded: &Bounded, error: std::io::Error) -> DefuddleError {
    if decoded.over {
        over_limit("response", decoded.max)
    } else {
        DefuddleError::Fetch(format!("decode gzip response body: {error}"))
    }
}

impl Body {
    fn new(coding: Coding, max_body_bytes: usize) -> Self {
        let held = Bounded {
            bytes: Vec::new(),
            max: max_body_bytes,
            over: false,
        };
        Self {
            received: 0,
            sink: match coding {
                Coding::Identity => Sink::Identity(held),
                Coding::Gzip => Sink::Gzip(Box::new(MultiGzDecoder::new(held))),
            },
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<(), DefuddleError> {
        let (what, max) = match &self.sink {
            Sink::Identity(held) => ("response", held.max),
            Sink::Gzip(decoder) => ("encoded response", decoder.get_ref().max),
        };
        if chunk.len() > max - self.received {
            return Err(over_limit(what, max));
        }
        self.received += chunk.len();
        match &mut self.sink {
            Sink::Identity(held) => held
                .write_all(chunk)
                .map_err(|error| held_error(held, error)),
            Sink::Gzip(decoder) => decoder
                .write_all(chunk)
                .map_err(|error| gzip_error(decoder.get_ref(), error)),
        }
    }

    fn finish(self) -> Result<Vec<u8>, DefuddleError> {
        match self.sink {
            Sink::Identity(held) => Ok(held.bytes),
            Sink::Gzip(mut decoder) => {
                decoder
                    .try_finish()
                    .map_err(|error| gzip_error(decoder.get_ref(), error))?;
                Ok(std::mem::take(&mut decoder.get_mut().bytes))
            }
        }
    }
}

#[cfg(unix)]
async fn collect_response(
    response: hyper::Response<hyper::body::Incoming>,
    max_body_bytes: usize,
) -> Result<FetchResponse, DefuddleError> {
    let status = response.status();
    let location = location_of(response.headers())?;
    if !status.is_success() {
        return Ok(FetchResponse {
            status,
            location,
            body: Vec::new(),
        });
    }

    let mut body = Body::new(coding_of(response.headers())?, max_body_bytes);
    let mut incoming = response.into_body();
    while let Some(frame) = incoming.frame().await {
        let frame =
            frame.map_err(|error| DefuddleError::Fetch(format!("read response body: {error}")))?;
        if let Ok(chunk) = frame.into_data() {
            body.push(&chunk)?;
        }
    }

    Ok(FetchResponse {
        status,
        location,
        body: body.finish()?,
    })
}

/// The one place an HTTP client is built in this repository. No duration ends
/// a request: the library's idle-pool and unacknowledged-data clocks are off,
/// nothing is replayed, and TCP keepalive stays on.
#[cfg(feature = "direct-fetch")]
fn http_client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder()
        .pool_idle_timeout(None)
        .retry(reqwest::retry::never())
        // The limit counts what is decoded here, whatever features another
        // crate turns on.
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate();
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
    let addresses: Vec<SocketAddr> = match url.host() {
        Some(Host::Ipv4(ip)) => vec![(ip, port).into()],
        Some(Host::Ipv6(ip)) => vec![(ip, port).into()],
        Some(Host::Domain(_)) | None => tokio::net::lookup_host((host, port))
            .await
            .map_err(|error| {
                DefuddleError::Fetch(format!("resolve {host} for direct fetch: {error}"))
            })?
            .collect(),
    };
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
    let location = location_of(response.headers())?;
    if !status.is_success() {
        return Ok(FetchResponse {
            status,
            location,
            body: Vec::new(),
        });
    }
    let mut body = Body::new(coding_of(response.headers())?, max_body_bytes);
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        DefuddleError::Fetch(format!("read direct response body for {url}: {error}"))
    })? {
        body.push(&chunk)?;
    }
    Ok(FetchResponse {
        status,
        location,
        body: body.finish()?,
    })
}

#[cfg(feature = "direct-fetch")]
fn validate_resolved_address(address: IpAddr) -> Result<(), DefuddleError> {
    match refused_kind(address) {
        None => Ok(()),
        Some(kind) => Err(DefuddleError::Fetch(format!(
            "resolved {kind} address {address} is not allowed for direct fetch"
        ))),
    }
}

/// What makes `address` one that is not on the public Internet, if anything
/// does: the special-purpose blocks of the IANA registries.
#[cfg(feature = "direct-fetch")]
fn refused_kind(address: IpAddr) -> Option<&'static str> {
    if address.is_loopback() {
        return Some("loopback");
    }
    match address {
        IpAddr::V4(ip) => match ip.octets() {
            [169, 254, ..] | [100, 64..=127, ..] => Some("link-local/CGNAT"),
            [0 | 10 | 224..=255, ..]
            | [172, 16..=31, ..]
            | [192, 168, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _] => Some("local/private"),
            _ => None,
        },
        IpAddr::V6(ip) => match ip.segments() {
            // IPv4 addresses in IPv6 form, as they are and behind NAT64.
            [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
                let [a, b] = high.to_be_bytes();
                let [c, d] = low.to_be_bytes();
                refused_kind(Ipv4Addr::new(a, b, c, d).into())
            }
            [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..] => {
                Some("local/private")
            }
            [0x2000..=0x3fff, ..] => None,
            _ => Some("local/private"),
        },
    }
}
