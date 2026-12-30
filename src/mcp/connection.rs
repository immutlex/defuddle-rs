//! What ends an MCP session: its DELETE; the end of its listening stream
//! together with the client's last connection; and, at the limit of kept
//! sessions, a new client's need for the room. No duration ends one.
//!
//! A session with a running request is never ended to make room.
//!
//! A connection's end is recorded before its socket closes, so whatever the
//! client does on seeing it closed comes after.
//!
//! A resumed stream is the listening one when the ID of its last event names no
//! request; a resume of one request's answer is not listening.

use std::collections::{HashMap, HashSet};
use std::io::IoSlice;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::serve::{IncomingStream, Listener};
use hyper::body::Frame;
use rmcp::transport::streamable_http_server::session::{
    SessionId, SessionManager, local::LocalSessionManager,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const SESSION_HEADER: &str = "mcp-session-id";
const FULL: &str = "session capacity exceeded: each of the --max-sessions sessions has a \
                    connection or a running request";

/// The sessions of one server, and what each still has to do with a client.
pub(super) struct Sessions {
    manager: Arc<LocalSessionManager>,
    max: NonZeroUsize,
    kept: Mutex<Kept>,
    /// Held to accept a request, and to remove and close a session, so that a
    /// session is never closed under a request just accepted, and one that is
    /// gone is never recorded again.
    gate: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Kept {
    sessions: HashMap<SessionId, Session>,
    /// Orders the moments sessions were left without a connection.
    departures: u64,
}

#[derive(Default)]
struct Session {
    /// The open connections that have carried it.
    connections: HashSet<usize>,
    running: usize,
    /// Listening streams open now.
    listening: usize,
    /// A listening stream was cut and the client has sent nothing since.
    cut: bool,
    /// When its last connection closed.
    left: u64,
    ended: bool,
}

impl Session {
    fn unattended(&self) -> bool {
        self.connections.is_empty() && self.running == 0 && !self.ended
    }
}

/// One client connection, as the server from `streamable_http_router` sees it.
#[derive(Clone, Default)]
pub struct ClientConnection(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    ids: HashSet<SessionId>,
    /// The listening streams it carries now.
    streams: HashMap<u64, SessionId>,
    opened: u64,
    closed: bool,
    sessions: Option<Arc<Sessions>>,
}

impl ClientConnection {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells this connection from every other one that is open.
    fn key(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// The connection is ending: its streams are cut and its sessions left.
    fn close(&self) {
        let mut held = self.held();
        held.closed = true;
        let Some(sessions) = held.sessions.clone() else {
            return;
        };
        let cut: Vec<_> = held.streams.drain().map(|(_, id)| (id, true)).collect();
        let left: Vec<_> = held.ids.drain().collect();
        sessions.over(self.key(), &cut, &left);
    }

    /// One of its listening streams is over: it came to its own end, or was cut.
    fn stream_over(&self, stream: u64, cut: bool) {
        let mut held = self.held();
        let id = held.streams.remove(&stream);
        if let (Some(id), Some(sessions)) = (id, held.sessions.as_ref()) {
            sessions.over(self.key(), &[(id, cut)], &[]);
        }
    }
}

/// What a client connection runs over.
///
/// `keep_alive` has no default: a transport over TCP, such as TLS, has to pass it
/// on to its socket, or a peer that vanished is never reported.
///
/// ```compile_fail,E0046
/// use std::pin::Pin;
/// use std::task::{Context, Poll};
/// use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
///
/// struct Wrapped(DuplexStream);
/// # impl AsyncRead for Wrapped {
/// #     fn poll_read(
/// #         mut self: Pin<&mut Self>,
/// #         context: &mut Context<'_>,
/// #         buffer: &mut ReadBuf<'_>,
/// #     ) -> Poll<std::io::Result<()>> {
/// #         Pin::new(&mut self.0).poll_read(context, buffer)
/// #     }
/// # }
/// # impl AsyncWrite for Wrapped {
/// #     fn poll_write(
/// #         mut self: Pin<&mut Self>,
/// #         context: &mut Context<'_>,
/// #         buffer: &[u8],
/// #     ) -> Poll<std::io::Result<usize>> {
/// #         Pin::new(&mut self.0).poll_write(context, buffer)
/// #     }
/// #     fn poll_flush(
/// #         mut self: Pin<&mut Self>,
/// #         context: &mut Context<'_>,
/// #     ) -> Poll<std::io::Result<()>> {
/// #         Pin::new(&mut self.0).poll_flush(context)
/// #     }
/// #     fn poll_shutdown(
/// #         mut self: Pin<&mut Self>,
/// #         context: &mut Context<'_>,
/// #     ) -> Poll<std::io::Result<()>> {
/// #         Pin::new(&mut self.0).poll_shutdown(context)
/// #     }
/// # }
///
/// impl defuddle_rs::mcp::ClientSocket for Wrapped {}
/// ```
pub trait ClientSocket: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// Asks the operating system to report a peer that vanished without closing.
    fn keep_alive(&self);
}

impl ClientSocket for tokio::net::TcpStream {
    fn keep_alive(&self) {
        // With no duration ending a session, the operating system's keepalive
        // is what reports such a peer.
        set_keep_alive(self);
    }
}

#[cfg(unix)]
impl ClientSocket for tokio::net::UnixStream {
    /// Both ends are on this machine, whose kernel closes what a process leaves.
    fn keep_alive(&self) {}
}

/// The listener a server from this crate is served on: `axum::serve` it around
/// a TCP or Unix listener. It says when each connection ends, before its socket
/// closes.
pub struct ClientListener<L>(L);

impl<L> ClientListener<L> {
    pub fn new(listener: L) -> Self {
        Self(listener)
    }
}

impl<L> Listener for ClientListener<L>
where
    L: Listener,
    L::Io: ClientSocket,
{
    type Io = ClientIo<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, address) = self.0.accept().await;
        io.keep_alive();
        let connection = ClientConnection::default();
        (ClientIo { io, connection }, address)
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// A connection accepted by a [`ClientListener`].
pub struct ClientIo<S> {
    io: S,
    connection: ClientConnection,
}

impl<S> Drop for ClientIo<S> {
    /// Runs before `io` is dropped, which closes the socket.
    fn drop(&mut self) {
        self.connection.close();
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ClientIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(context, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ClientIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(context, buffer)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(context, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.connection.close();
        Pin::new(&mut self.io).poll_shutdown(context)
    }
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
            gate: tokio::sync::Mutex::default(),
        })
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn exists(&self, id: &SessionId) -> bool {
        matches!(self.manager.has_session(id).await, Ok(true))
    }

    fn join(self: &Arc<Self>, connection: &ClientConnection, id: &SessionId) {
        let mut held = connection.held();
        held.sessions.get_or_insert_with(|| Arc::clone(self));
        let mut kept = self.kept();
        held.ids.retain(|id| kept.sessions.contains_key(id));
        if held.closed {
            // The client hung up while its session was being made.
            kept.departures += 1;
            let departure = kept.departures;
            kept.sessions.entry(id.clone()).or_default().left = departure;
        } else {
            held.ids.insert(id.clone());
            let session = kept.sessions.entry(id.clone()).or_default();
            session.connections.insert(connection.key());
        }
    }

    /// Records that listening streams are over and connections have left their
    /// sessions: the streams first, then the leaving, and each session is
    /// judged once, under one lock.
    fn over(
        self: &Arc<Self>,
        connection: usize,
        streams: &[(SessionId, bool)],
        left: &[SessionId],
    ) {
        let mut kept = self.kept();
        for (id, cut) in streams {
            if let Some(session) = kept.sessions.get_mut(id) {
                session.listening -= 1;
                session.cut |= cut;
            }
        }
        for id in left {
            kept.departures += 1;
            let departure = kept.departures;
            if let Some(session) = kept.sessions.get_mut(id)
                && session.connections.remove(&connection)
                && session.connections.is_empty()
            {
                session.left = departure;
            }
        }
        for id in streams.iter().map(|(id, _)| id).chain(left) {
            self.settle(&mut kept, id);
        }
    }

    /// Accepts a request that names `id`, or answers that the session is over.
    async fn accept(
        self: &Arc<Self>,
        connection: &ClientConnection,
        id: &SessionId,
        runs: bool,
    ) -> Result<Option<Running>, StatusCode> {
        let _gate = self.gate.lock().await;
        let exists = self.exists(id).await;
        let mut held = connection.held();
        let mut kept = self.kept();
        if kept.sessions.get(id).is_some_and(|session| session.ended) {
            return Err(StatusCode::NOT_FOUND);
        }
        if !exists {
            // It ended without this server's doing, or was never made.
            kept.sessions.remove(id);
        }
        // What this connection carried and is gone leaves nothing behind.
        held.ids.retain(|id| kept.sessions.contains_key(id));
        if !exists {
            return Ok(None);
        }
        held.sessions.get_or_insert_with(|| Arc::clone(self));
        let session = kept.sessions.entry(id.clone()).or_default();
        if !held.closed {
            held.ids.insert(id.clone());
            session.connections.insert(connection.key());
        }
        // The client goes on, whatever became of its stream.
        session.cut = false;
        session.running += usize::from(runs);
        Ok(runs.then(|| Running {
            sessions: Arc::clone(self),
            id: id.clone(),
        }))
    }

    /// The session is listening for as long as `response`'s stream is open.
    fn listen(
        self: &Arc<Self>,
        connection: &ClientConnection,
        id: &SessionId,
        response: Response,
    ) -> Response {
        let mut held = connection.held();
        let mut kept = self.kept();
        let Some(session) = kept.sessions.get_mut(id) else {
            return response;
        };
        if held.closed {
            // Its connection ended before the stream could be carried.
            session.cut = true;
            self.settle(&mut kept, id);
            return response;
        }
        session.listening += 1;
        held.opened += 1;
        let stream = held.opened;
        held.streams.insert(stream, id.clone());
        let carried = Listening {
            connection: connection.clone(),
            stream,
        };
        response.map(|body| {
            Body::new(ListeningBody {
                body,
                session: carried,
            })
        })
    }

    fn forget(&self, id: &SessionId) {
        self.kept().sessions.remove(id);
    }

    /// Forgets a session its client deleted, not between a request's finding it
    /// and that request's being recorded.
    async fn deleted(&self, id: &SessionId) {
        let _gate = self.gate.lock().await;
        self.forget(id);
    }

    /// Ends the session if its listening client has gone.
    fn settle(self: &Arc<Self>, kept: &mut Kept, id: &SessionId) {
        match kept.sessions.get_mut(id) {
            Some(session) if session.cut && session.unattended() => session.ended = true,
            _ => return,
        }
        // Without a runtime the server is being torn down, sessions and all.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (sessions, id) = (Arc::clone(self), id.clone());
            runtime.spawn(async move {
                let _gate = sessions.gate.lock().await;
                sessions.close(&id).await;
            });
        }
    }

    /// Called with `gate` held.
    async fn close(&self, id: &SessionId) {
        if let Err(error) = self.manager.close_session(id).await {
            tracing::warn!(%error, "closing an MCP session failed");
        }
        self.forget(id);
    }

    /// The sessions that are over and not yet closed.
    fn ended(&self) -> Vec<SessionId> {
        let kept = self.kept();
        let ended = kept.sessions.iter().filter(|(_, session)| session.ended);
        ended.map(|(id, _)| id.clone()).collect()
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
        let _gate = self.gate.lock().await;
        {
            // Sessions that ended without this server's doing are forgotten.
            let live = self.manager.sessions.read().await;
            self.kept().sessions.retain(|id, _| live.contains_key(id));
        }
        // One that is over already gives its room without ending another.
        for over in self.ended() {
            self.close(&over).await;
        }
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

/// Held by the body of a listening stream.
struct Listening {
    connection: ClientConnection,
    stream: u64,
}

impl Drop for Listening {
    fn drop(&mut self) {
        // Still carried when its body is dropped, it was cut.
        self.connection.stream_over(self.stream, true);
    }
}

/// A listening stream's body, which says when it comes to its own end.
struct ListeningBody {
    body: Body,
    session: Listening,
}

impl HttpBody for ListeningBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(context);
        if matches!(frame, Poll::Ready(None | Some(Err(_)))) {
            self.session
                .connection
                .stream_over(self.session.stream, false);
        }
        frame
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut kept = self.sessions.kept();
        if let Some(session) = kept.sessions.get_mut(&self.id) {
            session.running -= 1;
        }
        self.sessions.settle(&mut kept, &self.id);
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
    // Taken out of the request: nothing downstream needs it.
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
    let method = request.method().clone();
    // A stream opened afresh is the listening one. So is a resumed one whose
    // last event's ID names no request.
    let listens = request
        .headers()
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .is_none_or(|event| !event.contains('/'));
    match sessions
        .accept(&connection, &id, method == Method::POST)
        .await
    {
        Ok(Some(running)) => {
            request.extensions_mut().insert(Arc::new(running));
        }
        Ok(None) => {}
        Err(status) => return status.into_response(),
    }
    let response = next.run(request).await;
    if response.status().is_success() {
        if method == Method::DELETE {
            sessions.deleted(&id).await;
        } else if method == Method::GET && listens {
            return sessions.listen(&connection, &id, response);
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

impl<L> Connected<IncomingStream<'_, ClientListener<L>>> for ClientConnection
where
    L: Listener,
    L::Io: ClientSocket,
{
    fn connect_info(stream: IncomingStream<'_, ClientListener<L>>) -> Self {
        stream.io().connection.clone()
    }
}

#[cfg(unix)]
fn set_keep_alive(stream: &tokio::net::TcpStream) {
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

#[cfg(windows)]
fn set_keep_alive(stream: &tokio::net::TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SO_KEEPALIVE, SOCKET, SOL_SOCKET, setsockopt};

    let on: i32 = 1;
    // SAFETY: the socket is open for the duration of the call, and `on` is a
    // readable i32 of the stated length.
    let result = unsafe {
        setsockopt(
            stream.as_raw_socket() as SOCKET,
            SOL_SOCKET,
            SO_KEEPALIVE,
            (&raw const on).cast(),
            std::mem::size_of::<i32>() as i32,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(%error, "TCP keepalive was not set on a client connection");
    }
}

#[cfg(test)]
mod tests;
