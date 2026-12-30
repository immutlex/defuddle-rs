//! What each write came to, for a client that never had its answer.
//!
//! An outcome is held in memory under the session that made the call and the
//! call's own JSON-RPC id, until `kept` newer ones push it out. Nothing of it
//! is logged, and a restart keeps none. It is read with `POST <path>/outcome`,
//! which like the MCP endpoint asks for no sign-in: the session's ID is what
//! only its client knows. A read of a call that still runs is answered when the
//! call ends.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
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

struct Ended {
    id: Id,
    error: bool,
    /// The JSON-RPC answer, unless it was too large to keep.
    answer: Option<String>,
}

impl Ended {
    fn told(&self) -> String {
        let error = self.error;
        match &self.answer {
            Some(answer) => {
                format!(r#"{{"state":"ended","error":{error},"answer":{answer}}}"#)
            }
            None => {
                let how = if error { "an error" } else { "success" };
                json!({
                    "state": "ended",
                    "error": error,
                    "message": format!("ended, with {how}, answer too large to keep"),
                })
                .to_string()
            }
        }
    }
}

#[derive(Default)]
struct Table {
    running: Vec<Id>,
    /// The longest kept first.
    ended: VecDeque<Ended>,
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

    /// The call `request` of `session` runs from now on.
    pub(crate) fn begin(self: &Arc<Self>, session: String, request: Value) -> Write {
        let id = Id { session, request };
        self.table.send_modify(|table| {
            // An id used again names the newer call.
            table.ended.retain(|ended| ended.id != id);
            table.running.push(id.clone());
        });
        Write {
            outcomes: Arc::clone(self),
            id,
            over: AtomicBool::new(false),
        }
    }

    fn over(&self, id: &Id, ended: Option<Ended>) {
        self.table.send_modify(|table| {
            if let Some(at) = table.running.iter().position(|running| running == id) {
                table.running.swap_remove(at);
            }
            if let Some(ended) = ended {
                table.ended.retain(|older| older.id != ended.id);
                table.ended.push_back(ended);
                if table.ended.len() > self.kept.get() {
                    table.ended.pop_front();
                }
            }
        });
    }

    /// What is kept of `id`, once it runs no more.
    async fn read(&self, id: &Id) -> Option<String> {
        let mut seen = self.table.subscribe();
        let table = seen
            .wait_for(|table| !table.running.contains(id))
            .await
            .ok()?;
        table
            .ended
            .iter()
            .find(|ended| ended.id == *id)
            .map(Ended::told)
    }
}

/// A call that runs. Dropped without an answer, such as a call that was
/// refused before its tool ran, it leaves nothing kept.
pub(crate) struct Write {
    outcomes: Arc<Outcomes>,
    id: Id,
    over: AtomicBool,
}

impl Write {
    pub(crate) fn answered(&self, result: &Result<CallToolResponse, ErrorData>) {
        let (member, value) = match result {
            Ok(response) => (
                "result",
                serde_json::to_value(ServerResult::from(response.clone())),
            ),
            Err(error) => ("error", serde_json::to_value(error)),
        };
        let Ok(value) = value else { return };
        let error = member == "error" || value["isError"] == true;
        let mut message = json!({"jsonrpc": "2.0", "id": self.id.request});
        message[member] = value;
        let message = message.to_string();
        let answer = (message.len() <= self.outcomes.bytes.get()).then_some(message);
        self.over.store(true, Ordering::Release);
        let id = self.id.clone();
        self.outcomes
            .over(&self.id, Some(Ended { id, error, answer }));
    }
}

impl Drop for Write {
    fn drop(&mut self) {
        if !self.over.load(Ordering::Acquire) {
            self.outcomes.over(&self.id, None);
        }
    }
}

fn said(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// `POST <path>/outcome`.
pub(crate) async fn read(State(outcomes): State<Arc<Outcomes>>, body: Bytes) -> Response {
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
