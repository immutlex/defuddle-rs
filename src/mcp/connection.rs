//! An MCP session lasts as long as a connection that carries it.
//!
//! No duration ends a session. Each connection holds the sessions its requests
//! named or opened; when the last connection holding a session ends, the
//! session is closed.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::serve::IncomingStream;
use rmcp::transport::streamable_http_server::session::{
    SessionId, SessionManager, local::LocalSessionManager,
};

const SESSION_HEADER: &str = "mcp-session-id";

/// The sessions of one server and how many connections hold each.
pub(super) struct Sessions {
    manager: Arc<LocalSessionManager>,
    holders: Mutex<HashMap<SessionId, usize>>,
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

impl Sessions {
    pub(super) fn new(manager: Arc<LocalSessionManager>) -> Arc<Self> {
        Arc::new(Self {
            manager,
            holders: Mutex::default(),
        })
    }

    async fn hold(self: &Arc<Self>, connection: &ClientConnection, id: &str) {
        let id: SessionId = id.into();
        if !matches!(self.manager.has_session(&id).await, Ok(true)) {
            return;
        }
        let mut held = connection.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.sessions.get_or_insert_with(|| Arc::clone(self));
        if held.ids.insert(id.clone()) {
            let mut holders = self.holders.lock().unwrap_or_else(PoisonError::into_inner);
            *holders.entry(id).or_default() += 1;
        }
    }

    /// Returns whether no connection holds the session any more.
    fn release(&self, id: &SessionId) -> bool {
        let mut holders = self.holders.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(count) = holders.get_mut(id) else {
            return false;
        };
        *count -= 1;
        if *count > 0 {
            return false;
        }
        holders.remove(id);
        true
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(sessions) = self.sessions.take() else {
            return;
        };
        // Without a runtime the server is being torn down, sessions and all.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        for id in self.ids.drain() {
            if sessions.release(&id) {
                let manager = Arc::clone(&sessions.manager);
                runtime.spawn(async move {
                    if let Err(error) = manager.close_session(&id).await {
                        tracing::warn!(%error, "closing an abandoned MCP session failed");
                    }
                });
            }
        }
    }
}

/// Records which sessions a request's connection carries.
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
    let named = request
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if let Some(id) = &named {
        sessions.hold(&connection, id).await;
    }
    let response = next.run(request).await;
    if let Some(id) = response
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
    {
        sessions.hold(&connection, id).await;
    }
    response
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
