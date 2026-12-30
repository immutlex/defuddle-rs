//! When an MCP session ends. No clock ends one.
//!
//! It ends on the client's DELETE. A session whose listening stream is open or
//! was cut also ends when the client's last connection closes.
//!
//! When `max_sessions` are held and a new client comes, one session is ended:
//! the one longest without a connection; if every one has a connection, the one
//! whose listening stream was cut longest ago and that has sent nothing since
//! (a proxy can keep its connection open for a client that is gone). A session
//! with a running request, or whose answer to a request has not been handed to
//! its connection, is never ended for room. A call of a tool that may change
//! something is a write: its outcome is owed, and the session not ended for room, until its
//! answer is handed over, from the request or from a resume of its stream. An
//! event stream delivers it only if it carried the call's JSON-RPC response or
//! error and came to its end. A call refused with a 4xx ran nothing and owes
//! nothing, a call the client cancels is owed no longer, and neither is one whose
//! resume finds nothing, as its answer cannot be fetched any more. A client that
//! only posts and never comes back for an answer keeps its session until the
//! server restarts.
//!
//! A request refused before it reaches the service changes nothing here.
//!
//! A session that is listening, or that
//! never listened and has a connection, is not ended either. When there is none
//! to end, the new client is refused. The order of events decides, not a time.
//!
//! A listening GET counts from the moment it is accepted. Until its stream is
//! recorded the session is running, and recording it forgets an earlier cut. A
//! GET that is dropped or answered with an error before that is a cut only if the
//! client by then has had a stream that did not come to its own end, whether or
//! not it has posted since; an open one says so itself. A stream that breaks
//! with an error was cut. A client that
//! never listened keeps its session whatever its GET is answered. An old
//! stream's cut says nothing while another stream of the session is open.
//!
//! A new client takes its place with its `initialize`, before its session is
//! made, and gives it back if none is made.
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
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::serve::{IncomingStream, Listener};
use hyper::body::{Frame, SizeHint};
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
    /// The most a request's body may be.
    max_request_bytes: usize,
    /// The tools that change nothing; a call of any other is a write.
    read_only: HashSet<String>,
    kept: Mutex<Kept>,
    /// Held to accept a request, and to remove and close a session, so that a
    /// session is never closed under a request just accepted, and one that is
    /// gone is never recorded again.
    gate: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Kept {
    sessions: HashMap<SessionId, Session>,
    /// Orders the moments sessions were left without a connection, and the
    /// moments their listening streams were cut.
    order: u64,
    /// Places taken by newcomers whose sessions are not recorded yet.
    reserved: usize,
}

impl Kept {
    /// The next place in the order of events, never zero.
    fn next(&mut self) -> u64 {
        self.order += 1;
        self.order
    }
}

#[derive(Default)]
struct Session {
    /// The open connections that have carried it.
    connections: HashSet<usize>,
    running: usize,
    /// Listening streams open now.
    listening: usize,
    /// When a listening stream was cut, if the client has sent nothing since.
    cut: Option<u64>,
    /// When its last connection closed.
    left: u64,
    /// The last listening stream to be over was cut, and none was opened since.
    lost: bool,
    /// Writes whose answer the client does not have.
    owed: HashMap<u64, Owed>,
    ended: bool,
}

impl Session {
    fn unattended(&self) -> bool {
        self.connections.is_empty() && self.running == 0 && !self.ended
    }

    /// It may give its room for being without a connection.
    fn idle(&self) -> bool {
        self.unattended() && self.owed.is_empty()
    }

    /// When its listening stream was cut, if it may be ended for room on that
    /// account: it has sent nothing since, listens on no other stream, runs
    /// nothing and owes nothing.
    fn cut_since(&self) -> Option<u64> {
        let held = self.running > 0 || !self.owed.is_empty();
        let quiet = self.listening == 0 && !held && !self.ended;
        self.cut.filter(|_| quiet)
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

/// A newcomer's place, given back when this is dropped.
struct Place(Arc<Sessions>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.kept().reserved -= 1;
    }
}

/// Lives in a request's extensions for as long as the server works on it, and in
/// a tool's call until the call is over.
pub(super) struct Running {
    sessions: Arc<Sessions>,
    id: SessionId,
}

impl Sessions {
    pub(super) fn new(
        manager: Arc<LocalSessionManager>,
        max: NonZeroUsize,
        max_request_bytes: usize,
    ) -> Arc<Self> {
        let read_only = super::DefuddleMcpServer::tool_router()
            .list_all()
            .into_iter()
            .filter(|tool| {
                tool.annotations
                    .as_ref()
                    .is_some_and(|annotations| annotations.read_only_hint == Some(true))
            })
            .map(|tool| tool.name.into_owned())
            .collect();
        Arc::new(Self {
            manager,
            max,
            max_request_bytes,
            read_only,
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
            let departure = kept.next();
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
            let moment = cut.then(|| kept.next());
            if let Some(session) = kept.sessions.get_mut(id) {
                session.listening -= 1;
                if session.listening == 0 {
                    session.cut = moment.or(session.cut);
                    session.lost = *cut;
                }
            }
        }
        for id in left {
            let departure = kept.next();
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

    /// Counts a request of a kept session as running, and changes nothing
    /// else: it may yet be refused.
    fn hold(self: &Arc<Self>, id: &SessionId) -> Option<Running> {
        let mut kept = self.kept();
        let session = kept.sessions.get_mut(id).filter(|session| !session.ended)?;
        session.running += 1;
        Some(Running {
            sessions: Arc::clone(self),
            id: id.clone(),
        })
    }

    /// The client of `id` cancelled `call`, and waits for no answer to it.
    fn cancelled(&self, id: &SessionId, call: &serde_json::Value) {
        if let Some(session) = self.kept().sessions.get_mut(id) {
            session.owed.retain(|_, owed| owed.call != *call);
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
        // The client goes on, whatever became of its stream. That it was cut
        // is kept until it listens again.
        session.cut = None;
        session.running += usize::from(runs);
        Ok(runs.then(|| Running {
            sessions: Arc::clone(self),
            id: id.clone(),
        }))
    }

    /// Whether the message calls a tool that may change something.
    fn writes(&self, message: &serde_json::Value) -> bool {
        message["method"] == "tools/call"
            && message["params"]["name"]
                .as_str()
                .is_some_and(|name| !self.read_only.contains(name))
    }

    /// Owes the client of `id` the answer to the write `call`.
    fn owe(self: &Arc<Self>, id: &SessionId, call: serde_json::Value) -> Option<Outcome> {
        let mut kept = self.kept();
        let key = kept.next();
        let owed = Owed { call, stream: None };
        kept.sessions.get_mut(id)?.owed.insert(key, owed);
        Some(Outcome::new(self, id, Answer::Write(key)))
    }

    /// Records the stream `opening` was waiting for: the session is listening
    /// for as long as `response`'s stream is open.
    fn listen(
        &self,
        connection: &ClientConnection,
        id: &SessionId,
        response: Response,
        mut opening: Opening,
    ) -> Response {
        let mut held = connection.held();
        // A connection that has ended cannot carry the stream: `opening` is left
        // to drop.
        if held.closed {
            return response;
        }
        let mut kept = self.kept();
        let Some(session) = kept.sessions.get_mut(id) else {
            return response;
        };
        session.listening += 1;
        session.cut = None;
        session.lost = false;
        drop(kept);
        // Handed over: nothing was cut, and the request is over.
        drop(opening.0.take());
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
            Some(session) if session.cut.is_some() && session.unattended() => session.ended = true,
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
            .filter(|(_, session)| session.idle())
            .min_by_key(|(_, session)| session.left)
            .map(|(id, _)| id.clone())?;
        kept.sessions.remove(&id);
        Some(id)
    }

    /// The session whose listening stream was cut longest ago.
    fn cut_longest_ago(&self) -> Option<SessionId> {
        let mut kept = self.kept();
        let id = kept
            .sessions
            .iter()
            .filter_map(|(id, session)| Some((session.cut_since()?, id)))
            .min_by_key(|(cut, _)| *cut)
            .map(|(_, id)| id.clone())?;
        kept.sessions.remove(&id);
        Some(id)
    }

    /// Takes a place for a new session before the server makes one.
    async fn claim(self: &Arc<Self>) -> Option<Place> {
        let _gate = self.gate.lock().await;
        let live = self.manager.sessions.read().await;
        let mut kept = self.kept();
        kept.sessions.retain(|id, _| live.contains_key(id));
        let spare = kept
            .sessions
            .values()
            .filter(|session| session.ended || session.idle() || session.cut_since().is_some())
            .count();
        let free = self.max.get().saturating_sub(live.len());
        if kept.reserved >= free + spare {
            return None;
        }
        kept.reserved += 1;
        Some(Place(Arc::clone(self)))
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
            let spare = self.longest_unattended();
            let Some(spare) = spare.or_else(|| self.cut_longest_ago()) else {
                self.close(id).await;
                return false;
            };
            self.close(&spare).await;
        }
        true
    }
}

/// A listening GET from the moment it is accepted until its stream is recorded,
/// running until then. Dropped before that (the client gone, the stream reset,
/// an error answered) it is a cut, if the session by then has had a stream that
/// did not come to its own end and listens on none.
struct Opening(Option<Running>);

impl Drop for Opening {
    fn drop(&mut self) {
        let Some(running) = self.0.take() else {
            return;
        };
        let mut kept = running.sessions.kept();
        let moment = kept.next();
        if let Some(session) = kept.sessions.get_mut(&running.id)
            && session.listening == 0
            && session.lost
        {
            session.cut = Some(moment);
        }
        drop(kept);
        // `running` ends here, which ends the session if its client has gone.
    }
}

/// A write whose answer the client does not have.
struct Owed {
    /// The call's JSON-RPC id.
    call: serde_json::Value,
    /// Its request stream, once an event has named it.
    stream: Option<String>,
}

/// The lines of an event stream, however its bytes are cut into chunks.
struct Lines {
    /// The start of a line whose end has not come yet.
    carried: Vec<u8>,
    /// That line is longer than a message may be: it is passed over.
    over: bool,
    limit: usize,
}

impl Lines {
    fn new(limit: usize) -> Self {
        Self {
            carried: Vec::new(),
            over: false,
            limit,
        }
    }

    fn read(&mut self, mut bytes: &[u8], mut line: impl FnMut(&str)) {
        while let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
            let head = &bytes[..end];
            bytes = &bytes[end + 1..];
            if std::mem::take(&mut self.over) {
                continue;
            }
            let whole = if self.carried.is_empty() {
                head
            } else {
                self.carried.extend_from_slice(head);
                &self.carried
            };
            line(String::from_utf8_lossy(whole).trim_end_matches('\r'));
            self.carried.clear();
        }
        if !self.over && bytes.len() <= self.limit.saturating_sub(self.carried.len()) {
            self.carried.extend_from_slice(bytes);
        } else {
            self.over = true;
            self.carried.clear();
        }
    }
}

/// Which owed writes an answer's body can deliver.
enum Answer {
    /// The write owed under this key.
    Write(u64),
    /// A resume of the request stream of this id.
    Resume(String),
}

impl Answer {
    fn is(&self, key: u64, owed: &Owed) -> bool {
        match self {
            Self::Write(mine) => *mine == key,
            Self::Resume(stream) => owed.stream.as_deref() == Some(stream.as_str()),
        }
    }
}

/// What one answer's body delivers, as far as it has been read.
struct Outcome {
    sessions: Arc<Sessions>,
    id: SessionId,
    answer: Answer,
    lines: Lines,
    /// The body is an event stream.
    events: bool,
    /// The body has had bytes.
    read: bool,
    /// The body has had the call's response.
    answered: bool,
}

impl Outcome {
    fn new(sessions: &Arc<Sessions>, id: &SessionId, answer: Answer) -> Self {
        Self {
            sessions: Arc::clone(sessions),
            id: id.clone(),
            answer,
            lines: Lines::new(sessions.max_request_bytes),
            events: false,
            read: false,
            answered: false,
        }
    }

    /// Records which stream carries a write's answer, and whether this body has
    /// carried the answer itself.
    fn take(&mut self, frame: &[u8]) {
        self.read |= !frame.is_empty();
        let Self {
            sessions,
            id,
            answer,
            lines,
            answered,
            ..
        } = self;
        lines.read(frame, |line| {
            if let Some(event) = line.strip_prefix("id:") {
                if let Answer::Write(key) = answer
                    && let Some(stream) = request_stream(event.trim())
                    && let Some(session) = sessions.kept().sessions.get_mut(id)
                    && let Some(owed) = session.owed.get_mut(key)
                {
                    owed.stream = Some(stream.to_owned());
                }
            } else if let Some(data) = line.strip_prefix("data:")
                && let Ok(reply) = serde_json::from_str::<serde_json::Value>(data)
                && (reply.get("result").is_some() || reply.get("error").is_some())
                && let Some(session) = sessions.kept().sessions.get(id)
            {
                *answered |= session
                    .owed
                    .iter()
                    .any(|(key, owed)| answer.is(*key, owed) && owed.call == reply["id"]);
            }
        });
    }

    /// The body came to its end. An event stream delivers only the response it
    /// carried; a resume that carried nothing shows that the answer is gone.
    fn ended(&self) {
        let gone = matches!(self.answer, Answer::Resume(_)) && !self.read;
        if !self.events || self.answered || gone {
            self.release();
        }
    }

    fn release(&self) {
        if let Some(session) = self.sessions.kept().sessions.get_mut(&self.id) {
            session.owed.retain(|key, owed| !self.answer.is(*key, owed));
        }
    }
}

/// The request stream a `Last-Event-ID` names, if it is not one of the
/// listening stream.
fn request_stream(last_event_id: &str) -> Option<&str> {
    last_event_id.split_once('/').map(|(_, stream)| stream)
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
        // One that breaks with an error is left to its drop, as a cut.
        if matches!(frame, Poll::Ready(None)) {
            self.session
                .connection
                .stream_over(self.session.stream, false);
        }
        frame
    }
}

/// The body of an answer: its request is running until this has been handed to
/// the connection or dropped.
struct OwedBody {
    body: Body,
    outcome: Option<Outcome>,
    _running: Option<Arc<Running>>,
}

impl HttpBody for OwedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(context);
        if let Some(outcome) = &mut self.outcome {
            match &frame {
                Poll::Ready(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref() {
                        outcome.take(data);
                    }
                }
                Poll::Ready(None) => outcome.ended(),
                _ => {}
            }
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for OwedBody {
    fn drop(&mut self) {
        // A body of known length is not asked for its end.
        if self.body.is_end_stream()
            && let Some(outcome) = &self.outcome
        {
            outcome.ended();
        }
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

/// The whole of a request's body, or the answer that says why it is not had.
async fn read_body(body: Body, limit: usize) -> Result<Vec<u8>, (StatusCode, String)> {
    let mut body = std::pin::pin!(body);
    let mut read = Vec::new();
    while let Some(frame) = std::future::poll_fn(|context| body.as_mut().poll_frame(context)).await
    {
        let frame = frame.map_err(|error| {
            let why = format!("Failed to read request body: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, why)
        })?;
        if let Ok(data) = frame.into_data() {
            if data.len() > limit.saturating_sub(read.len()) {
                let why = format!("Payload Too Large: request body exceeds {limit} bytes");
                return Err((StatusCode::PAYLOAD_TOO_LARGE, why));
            }
            read.extend_from_slice(&data);
        }
    }
    Ok(read)
}

/// A POST with its body read, and the message it holds; null if it holds none.
async fn message_of(
    request: Request,
    limit: usize,
) -> Result<(Request, serde_json::Value), (StatusCode, String)> {
    let (parts, body) = request.into_parts();
    let read = read_body(body, limit).await?;
    let message = serde_json::from_slice(&read).unwrap_or_default();
    Ok((Request::from_parts(parts, Body::from(read)), message))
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
    let resumed = match request
        .headers()
        .get("last-event-id")
        .map(|value| value.to_str())
    {
        None => None,
        Some(Ok(event)) => request_stream(event).map(str::to_owned),
        Some(Err(_)) => {
            let why = "last-event-id is not visible ASCII text";
            return (StatusCode::BAD_REQUEST, why).into_response();
        }
    };
    // A stream opened afresh is the listening one. So is a resumed one whose
    // last event's ID names no request.
    let listens = method == Method::GET && resumed.is_none();
    // An answer, to a POST or on a resumed stream, is owed until its body ends.
    // A listening GET is running until its stream is recorded.
    let runs = method == Method::POST || method == Method::GET;
    // A body is read before the request is accepted: one that is refused
    // changes nothing.
    let mut message = serde_json::Value::Null;
    let held = sessions.hold(&id);
    if method == Method::POST {
        (request, message) = match message_of(request, sessions.max_request_bytes).await {
            Ok(read) => read,
            Err(refusal) => return refusal.into_response(),
        };
    }
    let accepted = match sessions.accept(&connection, &id, runs).await {
        Ok(running) => running,
        Err(status) => return status.into_response(),
    };
    drop(held);
    let (running, opening) = if listens {
        (None, Some(Opening(accepted)))
    } else {
        (accepted.map(Arc::new), None)
    };
    let mut outcome = None;
    if let Some(running) = &running
        && method == Method::POST
    {
        if sessions.writes(&message) {
            // Owed before it runs: a client that goes now never has its answer.
            outcome = sessions.owe(&id, message["id"].clone());
        }
        request.extensions_mut().insert(Arc::clone(running));
    }
    let response = next.run(request).await;
    // A refused call ran nothing.
    if response.status().is_client_error()
        && let Some(refused) = outcome.take()
    {
        refused.release();
    }
    if response.status().is_success() {
        if message["method"] == "notifications/cancelled" {
            sessions.cancelled(&id, &message["params"]["requestId"]);
        }
        if method == Method::DELETE {
            sessions.deleted(&id).await;
        } else if let Some(opening) = opening {
            return sessions.listen(&connection, &id, response, opening);
        } else if method == Method::GET {
            outcome = resumed.map(|stream| Outcome::new(&sessions, &id, Answer::Resume(stream)));
        }
    }
    if running.is_none() && outcome.is_none() {
        return response;
    }
    if let Some(outcome) = &mut outcome {
        outcome.events = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
    }
    response.map(|body| {
        Body::new(OwedBody {
            body,
            outcome,
            _running: running,
        })
    })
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
    // Only an `initialize` makes a session.
    let mut place = None;
    let request = if request.method() == Method::POST {
        let (request, message) = match message_of(request, sessions.max_request_bytes).await {
            Ok(read) => read,
            Err(refusal) => return refusal.into_response(),
        };
        if message["method"] == "initialize" {
            let Some(claimed) = sessions.claim().await else {
                return (StatusCode::SERVICE_UNAVAILABLE, FULL).into_response();
            };
            place = Some(claimed);
        }
        request
    } else {
        request
    };
    let task = tokio::spawn(async move {
        // Given back when the task ends, however it ends.
        let _place = place;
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
mod delivery_tests;
#[cfg(test)]
mod tests;
