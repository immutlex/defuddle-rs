//! What each write came to, for a client that never had its answer.
//!
//! An outcome is held in memory under the session that made the call and the
//! call's own JSON-RPC id. When more than `kept` are held, a refused call's makes
//! way first, then the oldest of the session that has the most. This store logs nothing, and a restart keeps none.
//! It is read with `POST <path>/outcome`, which like the MCP endpoint asks for
//! no sign-in: the session's ID is what only its client knows. A read of a call
//! that still runs is answered when the call ends.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use rmcp::ErrorData;
use rmcp::model::{CallToolResponse, ServerResult};
use serde_json::{Value, json};
use tokio::sync::watch;

/// What a client is told of where to read an outcome.
pub(crate) const HOW_TO_READ: &str = "a write's outcome is read with POST <endpoint>/outcome and {\"sessionId\": ..., \"requestId\": ...}";

const NOT_KEPT: &str =
    "no outcome is kept under this id, which does not say that nothing was written";

#[derive(Clone, PartialEq)]
struct Id {
    session: String,
    request: Value,
}

/// What a call came to.
enum Came {
    /// Its tool never ran.
    Refused,
    /// Its tool ended, with its JSON-RPC answer or why none is kept.
    Ended {
        error: bool,
        answer: Result<String, &'static str>,
    },
}

const TOO_LARGE: &str = "answer too large to keep";
const NO_ANSWER: &str = "the tool stopped without an answer, and what it did before is not known";

impl Came {
    fn told(&self) -> String {
        match self {
            Self::Refused => json!({
                "state": "refused",
                "error": true,
                "message": "refused before its tool ran",
            })
            .to_string(),
            Self::Ended {
                error,
                answer: Ok(answer),
            } => format!(r#"{{"state":"ended","error":{error},"answer":{answer}}}"#),
            Self::Ended {
                error,
                answer: Err(why),
            } => {
                let how = if *error { "an error" } else { "success" };
                json!({
                    "state": "ended",
                    "error": error,
                    "message": format!("ended, with {how}: {why}"),
                })
                .to_string()
            }
        }
    }
}

struct Call {
    id: Id,
    /// Until what it came to is kept and its session's place is free.
    running: bool,
    came: Option<Came>,
}

/// The calls in the order they began.
#[derive(Default)]
struct Table(Vec<Call>);

impl Table {
    fn running(&mut self, id: &Id) -> Option<&mut Call> {
        self.0
            .iter_mut()
            .find(|call| call.running && call.id == *id)
    }

    /// Drop outcomes until no more than `kept` are held: a refused call's before
    /// an ended one's, then from the session that has the most, its oldest first.
    fn make_room(&mut self, kept: usize) {
        let ended = self.0.iter().filter(|call| !call.running).count();
        if ended <= kept {
            return;
        }
        let mut held: HashMap<String, usize> = HashMap::new();
        for call in self.0.iter().filter(|call| !call.running) {
            *held.entry(call.id.session.clone()).or_default() += 1;
        }
        for _ in kept..ended {
            let Some((at, _)) = self
                .0
                .iter()
                .enumerate()
                .filter(|(_, call)| !call.running)
                .max_by_key(|(at, call)| {
                    let refused = matches!(call.came, Some(Came::Refused));
                    (refused, held[call.id.session.as_str()], Reverse(*at))
                })
            else {
                return;
            };
            let gone = self.0.remove(at);
            if let Some(count) = held.get_mut(&gone.id.session) {
                *count -= 1;
            }
        }
    }
}

pub(crate) struct Outcomes {
    kept: NonZeroUsize,
    bytes: NonZeroUsize,
    table: watch::Sender<Table>,
}

impl Outcomes {
    pub(crate) fn new(kept: NonZeroUsize, bytes: NonZeroUsize) -> Arc<Self> {
        Arc::new(Self {
            kept,
            bytes,
            table: watch::Sender::default(),
        })
    }

    /// The call `request` of `session` runs from now on, or the answer that
    /// says why it may not. An id used again names the newer call, once the
    /// older one has ended.
    pub(crate) fn begin(
        self: &Arc<Self>,
        session: String,
        request: Value,
    ) -> Result<Write, Box<Response>> {
        let bytes = self.bytes;
        if request.to_string().len() > bytes.get() {
            let why = format!("the request id is longer than the {bytes} bytes kept of an outcome");
            return Err(Box::new((StatusCode::BAD_REQUEST, why).into_response()));
        }
        let id = Id { session, request };
        let begun = self.table.send_if_modified(|table| {
            if table.running(&id).is_some() {
                return false;
            }
            table.0.retain(|call| call.id != id);
            table.0.push(Call {
                id: id.clone(),
                running: true,
                came: None,
            });
            true
        });
        if !begun {
            let why = "a call with this request id is still running in this session";
            return Err(Box::new((StatusCode::CONFLICT, why).into_response()));
        }
        Ok(Write {
            outcomes: Arc::clone(self),
            id,
            started: AtomicBool::new(false),
        })
    }

    /// `id` came to `came`. That is kept before `held`, the session's place,
    /// is let go, and a reader is told when both are done.
    fn over<T>(&self, id: &Id, came: Came, held: T) {
        self.table.send_if_modified(|table| {
            if let Some(call) = table.running(id) {
                call.came = Some(came);
            }
            false
        });
        drop(held);
        self.table.send_modify(|table| {
            if let Some(call) = table.running(id) {
                call.running = false;
            }
            table.make_room(self.kept.get());
        });
    }

    /// What is kept of `id`, once it runs no more.
    async fn read(&self, id: &Id) -> Option<String> {
        let mut seen = self.table.subscribe();
        let table = seen
            .wait_for(|table| !table.0.iter().any(|call| call.running && call.id == *id))
            .await
            .ok()?;
        table
            .0
            .iter()
            .find(|call| call.id == *id)
            .and_then(|call| call.came.as_ref())
            .map(Came::told)
    }
}

/// A call on its way to its tool. Dropped before that, it was refused.
pub(crate) struct Write {
    outcomes: Arc<Outcomes>,
    id: Id,
    started: AtomicBool,
}

impl Write {
    /// Its tool runs from now on and holds `held`, the session's place.
    pub(crate) fn start<T>(self: Arc<Self>, held: T) -> Started<T> {
        self.started.store(true, Ordering::Release);
        Started {
            write: self,
            held: Some(held),
        }
    }
}

impl Drop for Write {
    fn drop(&mut self) {
        if !self.started.load(Ordering::Acquire) {
            self.outcomes.over(&self.id, Came::Refused, ());
        }
    }
}

/// A call whose tool runs. Dropped without an answer, its tool stopped.
pub(crate) struct Started<T> {
    write: Arc<Write>,
    held: Option<T>,
}

impl<T> Started<T> {
    pub(crate) fn answered(mut self, result: &Result<CallToolResponse, ErrorData>) {
        let (member, value) = match result {
            Ok(response) => (
                "result",
                serde_json::to_value(ServerResult::from(response.clone())),
            ),
            Err(error) => ("error", serde_json::to_value(error)),
        };
        let Ok(value) = value else { return };
        let error = member == "error" || value["isError"] == true;
        let Write { outcomes, id, .. } = &*self.write;
        let mut message = json!({"jsonrpc": "2.0", "id": id.request});
        message[member] = value;
        let message = message.to_string();
        let answer = if message.len() <= outcomes.bytes.get() {
            Ok(message)
        } else {
            Err(TOO_LARGE)
        };
        if let Some(held) = self.held.take() {
            outcomes.over(id, Came::Ended { error, answer }, held);
        }
    }
}

impl<T> Drop for Started<T> {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            let came = Came::Ended {
                error: true,
                answer: Err(NO_ANSWER),
            };
            self.write.outcomes.over(&self.write.id, came, held);
        }
    }
}

/// The host and port `text` names; a bare IPv6 address has no port.
fn host_and_port(text: &str) -> (String, Option<u16>) {
    let (host, port) = match text.parse::<Authority>() {
        Ok(authority) => (authority.host().to_owned(), authority.port_u16()),
        Err(_) => (text.to_owned(), None),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (host.to_ascii_lowercase(), port)
}

/// The names the MCP endpoint takes a request under.
pub(crate) struct Allowed {
    pub(crate) hosts: Vec<String>,
    pub(crate) origins: Vec<String>,
}

/// The scheme, host and port of an origin, read as rmcp reads it: a port left
/// out stays left out.
fn origin_parts(text: &str) -> Option<(String, String, Option<u16>)> {
    let uri = text.trim().parse::<Uri>().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.to_ascii_lowercase();
    Some((scheme, host, uri.port_u16()))
}

/// Whether `allowed` names `origin`; one that names no port takes any.
fn origin_is(origin: &str, allowed: &str) -> bool {
    let null = |text: &str| text.trim().eq_ignore_ascii_case("null");
    match origin_parts(origin) {
        Some((scheme, host, port)) => origin_parts(allowed).is_some_and(|allowed| {
            allowed.0 == scheme
                && allowed.1 == host
                && allowed.2.is_none_or(|named| port == Some(named))
        }),
        None => null(origin) && null(allowed),
    }
}

/// The checks rmcp makes of `Host` and `Origin` on its own route, for the route
/// beside it: a page a browser was led to by another name reads nothing.
pub(crate) async fn check_route(
    State(allowed): State<Arc<Allowed>>,
    request: Request,
    next: Next,
) -> Response {
    let named = match request.headers().get(header::HOST) {
        Some(host) => host.to_str().ok().map(str::to_owned),
        None => request.uri().authority().map(ToString::to_string),
    };
    let Some((host, port)) = named.as_deref().map(host_and_port) else {
        return (StatusCode::BAD_REQUEST, "no readable Host header").into_response();
    };
    let known =
        allowed
            .hosts
            .iter()
            .map(|text| host_and_port(text))
            .any(|(allowed_host, allowed_port)| {
                allowed_host == host && allowed_port.is_none_or(|allowed| port == Some(allowed))
            });
    if !allowed.hosts.is_empty() && !known {
        return (StatusCode::FORBIDDEN, "Host header is not allowed").into_response();
    }
    if !allowed.origins.is_empty()
        && let Some(origin) = request.headers().get(header::ORIGIN)
    {
        let origin = origin.to_str().unwrap_or_default();
        if !allowed.origins.iter().any(|text| origin_is(origin, text)) {
            return (StatusCode::FORBIDDEN, "Origin header is not allowed").into_response();
        }
    }
    next.run(request).await
}

fn said(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
}

/// `POST <path>/outcome`.
pub(crate) async fn read(
    State(outcomes): State<Arc<Outcomes>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !is_json(&headers) {
        let why = "Content-Type must be application/json";
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, why).into_response();
    }
    let asked: Value = serde_json::from_slice(&body).unwrap_or_default();
    let session = asked["sessionId"].as_str();
    let request = &asked["requestId"];
    let Some(session) = session.filter(|_| request.is_string() || request.is_number()) else {
        return (StatusCode::BAD_REQUEST, HOW_TO_READ).into_response();
    };
    let id = Id {
        session: session.to_owned(),
        request: request.clone(),
    };
    let found = outcomes.read(&id).await;
    match found {
        Some(told) => said(StatusCode::OK, told),
        None => said(
            StatusCode::NOT_FOUND,
            json!({"state": "not kept", "message": NOT_KEPT}).to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No tool of this server can be made to panic from outside, so a task
    /// panics while it holds a started call, as a tool's would.
    #[tokio::test]
    async fn a_tool_that_panics_is_kept_as_ended_without_an_answer() {
        let outcomes = Outcomes::new(NonZeroUsize::MIN, NonZeroUsize::MAX);
        let Ok(write) = outcomes.begin("session".to_owned(), json!(1)) else {
            panic!("the call was refused");
        };
        let started = Arc::new(write).start(());
        let call: tokio::task::JoinHandle<()> = tokio::spawn(async move {
            let _started = started;
            panic!("the tool panics");
        });
        assert!(call.await.unwrap_err().is_panic());

        let id = Id {
            session: "session".to_owned(),
            request: json!(1),
        };
        let told = outcomes.read(&id).await.unwrap();

        assert!(told.contains(NO_ANSWER), "{told}");
    }
}
