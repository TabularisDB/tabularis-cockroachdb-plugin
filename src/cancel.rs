//! Registry of in-flight statements, keyed by JSON-RPC request id, so the
//! host's `cancel` notification can stop the one it names.
//!
//! The query handlers register a cancel action before running a statement
//! and a [`CancelGuard`] removes it when the statement finishes (success,
//! error, or early return), so the map cannot grow and a late cancel can
//! never hit a later statement that reused an id.
//!
//! Two mechanisms, in order:
//!
//! 1. `tokio-postgres`'s `CancelToken::cancel_query`, a pgwire cancel request
//!    on a new TCP connection. A self-hosted node honours it.
//! 2. If the statement is still running, `CANCEL QUERIES` for the session's
//!    statements, found through `SHOW CLUSTER STATEMENTS`, on a short-lived
//!    side connection. CockroachDB Cloud's proxy drops the pgwire request
//!    (verified on a Basic cluster, issue #39), and behind any load balancer
//!    it can reach another node; `CANCEL QUERY` works from every node.
//!
//! `SessionManager::create` runs `SHOW session_id` once per physical connection
//! and registers the server session id with [`remember_session`] for the SQL
//! fallback. A failed lookup leaves pgwire cancellation available.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use deadpool_postgres::{ClientWrapper, StatementCache};
use serde_json::{Number, Value};

use crate::client::{Connection, Object, PoolKind};

/// How long a pgwire cancel gets to stop the statement before the SQL
/// fallback runs (10 x 50 ms).
const FALLBACK_GRACE_STEPS: u32 = 10;
const FALLBACK_GRACE_STEP: std::time::Duration = std::time::Duration::from_millis(50);

type CancelAction = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// A JSON-RPC number and string with the same text are different IDs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RequestId {
    Number(Number),
    String(String),
}

#[derive(Default)]
struct CancelState {
    requested: AtomicBool,
    done: AtomicBool,
    action_finished: tokio::sync::Notify,
}

struct CancelHandle {
    state: Arc<CancelState>,
    action: CancelAction,
}

static HANDLES: LazyLock<Mutex<HashMap<RequestId, CancelHandle>>> = LazyLock::new(Default::default);

/// Session id per physical connection. deadpool gives a connection no id, but
/// its statement cache is one `Arc` for the connection's whole life, so its
/// address is the key and the `Weak` proves the entry is not a reused address.
type SessionMap = HashMap<usize, (Weak<StatementCache>, String)>;
static SESSIONS: LazyLock<Mutex<SessionMap>> = LazyLock::new(Default::default);

fn cache_key(cache: &Arc<StatementCache>) -> usize {
    Arc::as_ptr(cache) as usize
}

/// Record the server session id of a new pooled connection.
pub fn remember_session(client: &ClientWrapper, session_id: String) {
    if let Ok(mut m) = SESSIONS.lock() {
        m.retain(|_, (weak, _)| weak.strong_count() > 0);
        m.insert(
            cache_key(&client.statement_cache),
            (Arc::downgrade(&client.statement_cache), session_id),
        );
    }
}

fn session_of(client: &ClientWrapper) -> Option<String> {
    let m = SESSIONS.lock().ok()?;
    let (weak, sid) = m.get(&cache_key(&client.statement_cache))?;
    let live = weak.upgrade()?;
    Arc::ptr_eq(&live, &client.statement_cache).then(|| sid.clone())
}

/// `CANCEL QUERIES` for every statement the session is running. `None` for a
/// session id that is not the hex string CockroachDB reports, so nothing from
/// outside can reach the SQL text.
pub fn cancel_session_sql(session_id: &str) -> Option<String> {
    let valid = !session_id.is_empty()
        && session_id.len() <= 64
        && session_id.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| {
        format!(
            "CANCEL QUERIES IF EXISTS SELECT query_id FROM [SHOW CLUSTER STATEMENTS] \
             WHERE session_id = '{session_id}'"
        )
    })
}

async fn cancel_by_sql(conn: &Connection, session_id: &str) -> Result<(), String> {
    let sql = cancel_session_sql(session_id).ok_or("unexpected session id")?;
    let tls = conn.connector().map_err(|e| e.message)?;
    let (client, connection) = conn
        .pg_config(PoolKind::Metadata)
        .connect(tls)
        .await
        .map_err(|e| crate::error::describe_pg_error(&e))?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let result = client
        .batch_execute(&sql)
        .await
        .map_err(|e| crate::error::describe_pg_error(&e));
    drop(client);
    let _ = driver.await;
    result
}

fn key_for(id: &Value) -> Option<RequestId> {
    match id {
        Value::Number(n) => Some(RequestId::Number(n.clone())),
        Value::String(s) => Some(RequestId::String(s.clone())),
        _ => None,
    }
}

fn insert(key: RequestId, state: Arc<CancelState>, action: CancelAction) {
    if let Ok(mut h) = HANDLES.lock() {
        h.insert(key, CancelHandle { state, action });
    }
}

/// Deregisters on drop. A guard without a key does nothing.
pub struct CancelGuard {
    key: Option<RequestId>,
    state: Arc<CancelState>,
}

impl CancelGuard {
    /// Register a cancel action for `client`'s backend under `request_id`.
    pub fn register(request_id: &Value, client: &Object, conn: Connection) -> Self {
        let key = key_for(request_id);
        let state = Arc::new(CancelState::default());
        if let Some(k) = &key {
            let token = client.cancel_token();
            let session_id = session_of(client);
            let finished = state.clone();
            insert(
                k.clone(),
                state.clone(),
                Box::new(move || {
                    Box::pin(async move {
                        if finished.done.load(Ordering::SeqCst) {
                            return;
                        }
                        let tls = match conn.connector() {
                            Ok(t) => t,
                            Err(e) => {
                                eprintln!("cancel: cannot build TLS connector: {}", e.message);
                                return;
                            }
                        };
                        if let Err(e) = token.cancel_query(tls).await {
                            eprintln!(
                                "cancel: request failed: {}",
                                crate::error::describe_pg_error(&e)
                            );
                        }
                        // The pgwire request reports nothing either way, so
                        // a statement still running after a short grace
                        // period gets the SQL fallback.
                        for _ in 0..FALLBACK_GRACE_STEPS {
                            if finished.done.load(Ordering::SeqCst) {
                                return;
                            }
                            tokio::time::sleep(FALLBACK_GRACE_STEP).await;
                        }
                        if finished.done.load(Ordering::SeqCst) {
                            return;
                        }
                        let Some(sid) = session_id else {
                            eprintln!("cancel: no session id for the SQL fallback");
                            return;
                        };
                        if let Err(e) = cancel_by_sql(&conn, &sid).await {
                            eprintln!("cancel: CANCEL QUERIES fallback failed: {e}");
                        }
                    })
                }),
            );
        }
        Self { key, state }
    }

    pub fn requested(&self) -> bool {
        self.state.requested.load(Ordering::SeqCst)
    }

    /// Stop accepting cancel requests, then wait for any cancellation already
    /// in flight before the connection is used again (including cleanup SQL).
    pub async fn finish(self) {
        let state = self.state.clone();
        drop(self);
        if state.requested.load(Ordering::SeqCst) {
            state.action_finished.notified().await;
        }
    }

    /// A guard around an arbitrary action (used by tests).
    #[cfg(test)]
    fn with_action(request_id: &Value, action: CancelAction) -> Self {
        let key = key_for(request_id);
        let state = Arc::new(CancelState::default());
        if let Some(k) = &key {
            insert(k.clone(), state.clone(), action);
        }
        Self { key, state }
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.state.done.store(true, Ordering::SeqCst);
        if let Some(k) = &self.key {
            if let Ok(mut handles) = HANDLES.lock() {
                if handles
                    .get(k)
                    .is_some_and(|h| Arc::ptr_eq(&h.state, &self.state))
                {
                    handles.remove(k);
                }
            }
        }
    }
}

/// Run and consume the action registered for `request_id`. An unknown id
/// (already finished, never cancellable) is a no-op, never an error.
pub async fn cancel(request_id: &Value) {
    let handle = key_for(request_id).and_then(|key| {
        let mut handles = HANDLES.lock().ok()?;
        let handle = handles.remove(&key)?;
        // Claim the action and record cancellation under the same lock that
        // finish uses to unregister, so it cannot miss an in-flight action.
        handle.state.requested.store(true, Ordering::SeqCst);
        Some(handle)
    });
    if let Some(CancelHandle { state, action }) = handle {
        struct NotifyOnDrop(Arc<CancelState>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                self.0.action_finished.notify_one();
            }
        }
        let _notify = NotifyOnDrop(state);
        action().await;
    }
}

#[cfg(test)]
#[path = "cancel_tests.rs"]
mod tests;
