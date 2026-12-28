//! Forgets the MCP sessions nobody uses, for `eb-mcp-server`. A gateway opens new sessions all day, checks for one,
//! and need not close them.
//!
//! rmcp has a time limit of its own, but that counts messages: it would also end a session whose call still runs or
//! whose stream is still open. Here a session is in use from the start of a request until its answer is sent to the
//! end and the call is done, also when the client went away meanwhile. Only the time after that counts.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use rmcp::transport::streamable_http_server::session::{
    SessionManager, local::LocalSessionManager,
};
use tokio::time::Instant;

const SESSION_HEADER: &str = "mcp-session-id";

#[derive(Default)]
pub(super) struct Usage(Mutex<HashMap<String, Session>>);

struct Session {
    /// The requests that still run or whose answer is not sent to the end.
    open: usize,
    /// When the last of those ended, or when the session was first seen.
    since: Instant,
    /// Set when it is chosen to be forgotten: a request that comes in from then on must not start.
    forgotten: bool,
}

impl Session {
    fn new() -> Self {
        Self {
            open: 0,
            since: Instant::now(),
            forgotten: false,
        }
    }
}

/// One request that uses a session, until the last copy of this is dropped.
struct InUse {
    usage: Arc<Usage>,
    id: String,
}

impl Drop for InUse {
    fn drop(&mut self) {
        if let Some(session) = self.usage.lock().get_mut(&self.id) {
            session.open -= 1;
            session.since = Instant::now();
        }
    }
}

impl Usage {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Session>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `None` for a session that is being forgotten.
    fn enter(self: &Arc<Self>, id: &str) -> Option<InUse> {
        let mut sessions = self.lock();
        let session = sessions.entry(id.to_owned()).or_insert_with(Session::new);
        if session.forgotten {
            return None;
        }
        session.open += 1;
        Some(InUse {
            usage: self.clone(),
            id: id.to_owned(),
        })
    }

    /// The sessions of `known` that nobody used for `idle`. They take no request any more from here on.
    fn unused(&self, known: HashSet<String>, idle: Duration) -> Vec<String> {
        let mut sessions = self.lock();
        sessions.retain(|id, session| session.open > 0 || known.contains(id));
        let mut unused = Vec::new();
        for id in known {
            let session = sessions.entry(id.clone()).or_insert_with(Session::new);
            if session.open == 0 && session.since.elapsed() >= idle {
                session.forgotten = true;
                unused.push(id);
            }
        }
        unused
    }
}

/// Keeps count of the requests per session.
pub(super) async fn count(
    State(usage): State<Arc<Usage>>,
    mut request: Request,
    next: Next,
) -> Response {
    let id = request
        .headers()
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let Some(id) = id else {
        return next.run(request).await;
    };
    let Some(in_use) = usage.enter(&id) else {
        // What rmcp answers on a session it does not know: the client starts a new one.
        return (StatusCode::NOT_FOUND, "Not Found: Session not found").into_response();
    };
    // rmcp gives what is in the request to the call, and `call_tool` (tools.rs) keeps it until the tool is done.
    let in_use = Arc::new(in_use);
    request.extensions_mut().insert(in_use.clone());
    let response = next.run(request).await;
    let stream = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
    if !stream {
        return response;
    }
    // The answer of a call comes in a stream that ends with the call.
    response.map(|body| {
        Body::from_stream(body.into_data_stream().map(move |part| {
            let _until_the_end = &in_use;
            part
        }))
    })
}

/// Closes the sessions that were not used for `idle`, for as long as the router with this `usage` stands.
pub(super) fn forget(usage: &Arc<Usage>, manager: Arc<LocalSessionManager>, idle: Duration) {
    let usage = Arc::downgrade(usage);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(idle / 60).await;
            let Some(usage) = usage.upgrade() else {
                return;
            };
            let known = {
                // Let go of before a session is closed: that takes the same lock.
                let sessions = manager.sessions.read().await;
                sessions.keys().map(|id| id.to_string()).collect()
            };
            let unused = usage.unused(known, idle);
            for id in &unused {
                if let Err(e) = manager.close_session(&id.as_str().into()).await {
                    log::warn!("an unused MCP session did not close: {e}");
                }
            }
            if !unused.is_empty() {
                log::info!("{} unused MCP session(s) forgotten", unused.len());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn known(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_time_after_the_last_answer_counts() {
        let usage = Arc::new(Usage::default());
        assert!(usage.unused(known(&["a", "b"]), HOUR).is_empty());
        let (one, two) = (usage.enter("a").unwrap(), usage.enter("a").unwrap());
        tokio::time::advance(HOUR * 30).await;
        assert_eq!(usage.unused(known(&["a", "b"]), HOUR), ["b"]);
        drop(one);
        tokio::time::advance(HOUR * 2).await;
        assert!(usage.unused(known(&["a"]), HOUR).is_empty(), "one is left");
        drop(two);
        tokio::time::advance(HOUR - Duration::from_secs(1)).await;
        assert!(usage.unused(known(&["a"]), HOUR).is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(usage.unused(known(&["a"]), HOUR), ["a"]);
        // Chosen to be forgotten: nothing starts in it any more, also before it is closed.
        assert!(usage.enter("a").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_gone_leaves_nothing_behind() {
        let usage = Arc::new(Usage::default());
        let open = usage.enter("closed by the client, with a call that still runs");
        drop(usage.enter("never existed"));
        assert!(usage.unused(known(&[]), HOUR).is_empty());
        assert_eq!(usage.lock().len(), 1);
        drop(open);
        assert!(usage.unused(known(&[]), HOUR).is_empty());
        assert_eq!(usage.lock().len(), 0);
    }
}
