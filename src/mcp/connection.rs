//! What ends an MCP session: its DELETE; for a client that was listening on the
//! event stream, the close of its last connection; and, at the limit of kept
//! sessions, a new client's need for the room. No duration ends one.
//!
//! A session with a running request is never ended to make room.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::serve::IncomingStream;
use rmcp::transport::streamable_http_server::session::{
    SessionId, SessionManager, local::LocalSessionManager,
};

const SESSION_HEADER: &str = "mcp-session-id";
const FULL: &str = "session capacity exceeded: each of the --max-sessions sessions has a \
                    connection or a running request";

/// The sessions of one server, and what each still has to do with a client.
pub(super) struct Sessions {
    manager: Arc<LocalSessionManager>,
    max: NonZeroUsize,
    kept: Mutex<Kept>,
    /// One new session is admitted at a time.
    admitting: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Kept {
    sessions: HashMap<SessionId, Session>,
    /// Orders the moments sessions were left without a connection.
    departures: u64,
}

#[derive(Default)]
struct Session {
    connections: usize,
    running: usize,
    listening: bool,
    /// When its last connection closed.
    left: u64,
    ended: bool,
}

impl Session {
    fn unattended(&self) -> bool {
        self.connections == 0 && self.running == 0 && !self.ended
    }
}

/// One client connection. Serve the router from `streamable_http_router` with
/// `into_make_service_with_connect_info::<ClientConnection>()`.
#[derive(Clone, Default)]
pub struct ClientConnection(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    ids: HashSet<SessionId>,
    sessions: Option<Arc<Sessions>>,
}

/// Lives in a request's extensions for as long as the server works on it.
struct Running {
    sessions: Arc<Sessions>,
    id: SessionId,
}

impl Sessions {
    pub(super) fn new(manager: Arc<LocalSessionManager>, max: NonZeroUsize) -> Arc<Self> {
        Arc::new(Self {
            manager,
            max,
            kept: Mutex::default(),
            admitting: tokio::sync::Mutex::default(),
        })
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn exists(&self, id: &SessionId) -> bool {
        matches!(self.manager.has_session(id).await, Ok(true))
    }

    fn has_ended(&self, id: &SessionId) -> bool {
        self.kept().sessions.get(id).is_some_and(|s| s.ended)
    }

    fn join(self: &Arc<Self>, connection: &ClientConnection, id: &SessionId) {
        let mut held = connection.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.sessions.get_or_insert_with(|| Arc::clone(self));
        if held.ids.insert(id.clone()) {
            self.kept()
                .sessions
                .entry(id.clone())
                .or_default()
                .connections += 1;
        }
    }

    fn leave(self: &Arc<Self>, id: &SessionId) {
        let mut kept = self.kept();
        kept.departures += 1;
        let departure = kept.departures;
        if let Some(session) = kept.sessions.get_mut(id) {
            session.connections -= 1;
            if session.connections == 0 {
                session.left = departure;
            }
        }
        drop(kept);
        self.settle(id);
    }

    fn run(self: &Arc<Self>, id: &SessionId) -> Running {
        self.kept().sessions.entry(id.clone()).or_default().running += 1;
        Running {
            sessions: Arc::clone(self),
            id: id.clone(),
        }
    }

    fn listen(&self, id: &SessionId) {
        if let Some(session) = self.kept().sessions.get_mut(id) {
            session.listening = true;
        }
    }

    fn forget(&self, id: &SessionId) {
        self.kept().sessions.remove(id);
    }

    /// Ends the session if its listening client has gone.
    fn settle(self: &Arc<Self>, id: &SessionId) {
        match self.kept().sessions.get_mut(id) {
            Some(session) if session.listening && session.unattended() => session.ended = true,
            _ => return,
        }
        // Without a runtime the server is being torn down, sessions and all.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (sessions, id) = (Arc::clone(self), id.clone());
            runtime.spawn(async move { sessions.close(&id).await });
        }
    }

    async fn close(&self, id: &SessionId) {
        if let Err(error) = self.manager.close_session(id).await {
            tracing::warn!(%error, "closing an MCP session failed");
        }
        self.forget(id);
    }

    /// The session that has been without a connection the longest.
    fn longest_unattended(&self) -> Option<SessionId> {
        let mut kept = self.kept();
        let id = kept
            .sessions
            .iter()
            .filter(|(_, session)| session.unattended())
            .min_by_key(|(_, session)| session.left)
            .map(|(id, _)| id.clone())?;
        kept.sessions.remove(&id);
        Some(id)
    }

    /// Makes room for the new session `id`, or ends it and says it cannot.
    async fn admit(&self, id: &SessionId) -> bool {
        let _one_at_a_time = self.admitting.lock().await;
        while self.manager.sessions.read().await.len() > self.max.get() {
            let Some(oldest) = self.longest_unattended() else {
                self.close(id).await;
                return false;
            };
            self.close(&oldest).await;
        }
        true
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(sessions) = self.sessions.take() {
            for id in self.ids.drain() {
                sessions.leave(&id);
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(session) = self.sessions.kept().sessions.get_mut(&self.id) {
            session.running -= 1;
        }
        self.sessions.settle(&self.id);
    }
}

fn session_of(headers: &axum::http::HeaderMap) -> Option<SessionId> {
    headers
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(SessionId::from)
}

/// Records what each request says about its session and its connection.
pub(super) async fn hold_sessions(
    State(sessions): State<Arc<Sessions>>,
    mut request: Request,
    next: Next,
) -> Response {
    // Taken out of the request, so that nothing downstream can keep the
    // connection alive past its end.
    let connection = request
        .extensions_mut()
        .remove::<ConnectInfo<ClientConnection>>()
        .map(|ConnectInfo(connection)| connection);
    let Some(connection) = connection else {
        return next.run(request).await;
    };
    match session_of(request.headers()) {
        Some(id) => named(sessions, connection, id, request, next).await,
        None => opening(sessions, connection, request, next).await,
    }
}

/// A request that names its session.
async fn named(
    sessions: Arc<Sessions>,
    connection: ClientConnection,
    id: SessionId,
    mut request: Request,
    next: Next,
) -> Response {
    if sessions.has_ended(&id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let method = request.method().clone();
    let resumed = request.headers().contains_key("last-event-id");
    if sessions.exists(&id).await {
        sessions.join(&connection, &id);
        if method == Method::POST {
            let running = Arc::new(sessions.run(&id));
            request.extensions_mut().insert(running);
        }
    }
    let response = next.run(request).await;
    if response.status().is_success() {
        if method == Method::DELETE {
            sessions.forget(&id);
        } else if method == Method::GET && !resumed {
            // A stream opened afresh says this client is listening.
            sessions.listen(&id);
        }
    }
    response
}

/// A request that names no session, and may open one.
///
/// It runs in a task of its own: a client that hangs up while its session is
/// being made still leaves one that is known, and so can be ended.
async fn opening(
    sessions: Arc<Sessions>,
    connection: ClientConnection,
    request: Request,
    next: Next,
) -> Response {
    let task = tokio::spawn(async move {
        let response = next.run(request).await;
        if let Some(id) = session_of(response.headers())
            && sessions.exists(&id).await
        {
            sessions.join(&connection, &id);
            if !sessions.admit(&id).await {
                return (StatusCode::SERVICE_UNAVAILABLE, FULL).into_response();
            }
        }
        response
    });
    task.await.unwrap_or_else(|error| {
        tracing::error!(%error, "opening an MCP session failed");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
}

impl Connected<IncomingStream<'_, tokio::net::TcpListener>> for ClientConnection {
    fn connect_info(stream: IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        // With no duration ending a session, the operating system's keepalive
        // is what reports a peer that vanished without closing.
        #[cfg(unix)]
        keep_alive(stream.io());
        #[cfg(not(unix))]
        let _ = stream;
        Self::default()
    }
}

#[cfg(unix)]
impl Connected<IncomingStream<'_, tokio::net::UnixListener>> for ClientConnection {
    fn connect_info(_: IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        Self::default()
    }
}

#[cfg(unix)]
fn keep_alive(stream: &tokio::net::TcpStream) {
    use std::os::fd::AsRawFd;

    let on: libc::c_int = 1;
    // SAFETY: the descriptor is open for the duration of the call, and `on` is
    // a readable c_int of the stated length.
    let result = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&raw const on).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(%error, "TCP keepalive was not set on a client connection");
    }
}
