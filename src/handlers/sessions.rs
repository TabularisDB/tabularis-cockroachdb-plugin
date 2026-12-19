//! CockroachDB cluster session listing, query cancellation, and session
//! termination (`list_server_sessions`, `cancel_server_session`, and
//! `terminate_server_session`).
//!
//! Uses standard CockroachDB SQL statements (`SHOW CLUSTER SESSIONS`,
//! `SHOW CLUSTER QUERIES`, `SHOW session_id`, `CANCEL QUERIES`, and
//! `CANCEL SESSION`) rather than `crdb_internal` tables so the handlers remain
//! supported across cluster configurations and CockroachDB releases.

use serde_json::{json, Value};

use super::metadata::str_param;
use crate::client::{self, PoolKind};
use crate::error::PluginError;
use crate::models::{inner_params, ConnectionParams, ServerSession};
use crate::rpc::result_response;

/// Standard CockroachDB cluster session query using `SHOW CLUSTER SESSIONS` as
/// a table source. Only running SQL (`active_queries`) is returned in `query`
/// so idle sessions that previously ran a query do not falsely match the
/// host's Active-only filter.
pub(crate) const LIST_SESSIONS_SQL: &str = r#"
SELECT
    session_id::STRING,
    COALESCE(user_name::STRING, ''),
    NULLIF(client_address::STRING, ''),
    NULLIF(status::STRING, ''),
    CASE
        WHEN active_query_start IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - active_query_start)) * 1000))::INT8
        ELSE NULL
    END AS duration_ms,
    NULLIF(active_queries::STRING, '') AS query
FROM [SHOW CLUSTER SESSIONS]
ORDER BY duration_ms DESC NULLS LAST, session_id ASC
"#;

/// Validate a CockroachDB session ID strictly: 1–64 ASCII hex digits.
/// Returns the canonical lowercase hex string.
pub(crate) fn parse_crdb_session_id(session_id: &str) -> Result<String, PluginError> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PluginError::invalid_params(format!(
            "Invalid CockroachDB session ID: '{session_id}'"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Build `CANCEL QUERIES` for the currently executing query(s) of `session_id`
/// without closing the session itself.
pub(crate) fn build_cancel_session_queries_sql(validated_session_id: &str) -> String {
    format!(
        "CANCEL QUERIES (SELECT query_id FROM [SHOW CLUSTER QUERIES] WHERE session_id = '{validated_session_id}')"
    )
}

/// Build `CANCEL SESSION` to terminate `session_id`.
pub(crate) fn build_terminate_session_sql(validated_session_id: &str) -> String {
    format!("CANCEL SESSION '{validated_session_id}'")
}

pub(crate) fn non_empty_opt(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Map CockroachDB session status + running SQL to a host-compatible activity
/// command (`"Query"` when executing, `"Idle"` when idle) so the host's
/// Active-only filter accurately distinguishes running vs. idle sessions.
pub(crate) fn command_for_session(state: Option<&str>, query: Option<&str>) -> Option<String> {
    let has_running_query = query.is_some_and(|q| !q.trim().is_empty());
    if has_running_query {
        return Some("Query".to_string());
    }
    let normalized_state = state.map(|s| s.trim().to_ascii_lowercase());
    match normalized_state.as_deref() {
        Some("active") => Some("Query".to_string()),
        Some(_) => Some("Idle".to_string()),
        None => None,
    }
}

/// Filter out the observer session itself from `SHOW CLUSTER SESSIONS` and mark
/// live Tabularis query and metadata sessions for the selected connection as
/// `is_current: true`.
pub(crate) fn finalize_sessions(
    sessions: Vec<ServerSession>,
    observer_session_id: Option<&str>,
    current_session_ids: &[String],
) -> Vec<ServerSession> {
    let observer = observer_session_id.map(str::trim);
    sessions
        .into_iter()
        .filter(|s| observer.is_none_or(|obs| !s.id.eq_ignore_ascii_case(obs)))
        .map(|mut s| {
            s.is_current = current_session_ids
                .iter()
                .any(|cid| s.id.eq_ignore_ascii_case(cid.trim()));
            s
        })
        .collect()
}

fn require_conn_params(params: &Value) -> Result<ConnectionParams, PluginError> {
    let raw = inner_params(params);
    if !raw.is_object() {
        return Err(PluginError::invalid_params(
            "Invalid connection params: expected JSON object",
        ));
    }
    Ok(ConnectionParams::from_value(raw))
}

async fn list_sessions_inner(params: &Value) -> Result<Value, PluginError> {
    let conn = require_conn_params(params)?;
    let entry = client::get_pool(&conn, PoolKind::Metadata)?;
    let db_client = entry.pool.get().await.map_err(client::pool_error)?;

    let observer_id = db_client
        .query_opt("SHOW session_id", &[])
        .await
        .ok()
        .flatten()
        .and_then(|row| row.try_get::<_, String>(0).ok());

    let rows = db_client.query(LIST_SESSIONS_SQL, &[]).await?;
    // The cluster can see sibling connections created while the query runs.
    let current_session_ids = client::live_connection_session_ids(&conn).await?;

    let raw_sessions = rows
        .into_iter()
        .map(|row| {
            let id: String = row.try_get(0).unwrap_or_default();
            let user: String = row.try_get(1).unwrap_or_default();
            let host: Option<String> = non_empty_opt(row.try_get(2).ok().flatten());
            let state: Option<String> = non_empty_opt(row.try_get(3).ok().flatten());
            let duration_ms: Option<u64> = row
                .try_get::<_, Option<i64>>(4)
                .ok()
                .flatten()
                .and_then(|v| u64::try_from(v).ok());
            let query: Option<String> = non_empty_opt(row.try_get(5).ok().flatten());
            let command = command_for_session(state.as_deref(), query.as_deref());

            ServerSession {
                id,
                user,
                host,
                database: None,
                command,
                duration_ms,
                state,
                query,
                is_current: false,
            }
        })
        .collect();

    let sessions = finalize_sessions(raw_sessions, observer_id.as_deref(), &current_session_ids);
    serde_json::to_value(sessions)
        .map_err(|e| PluginError::internal(format!("Failed to serialize sessions: {e}")))
}

async fn cancel_session_inner(params: &Value) -> Result<Value, PluginError> {
    let conn = require_conn_params(params)?;
    let raw_id = str_param(params, &["session_id", "sessionId"])?;
    let session_id = parse_crdb_session_id(raw_id)?;
    let sql = build_cancel_session_queries_sql(&session_id);

    let entry = client::get_pool(&conn, PoolKind::Metadata)?;
    let db_client = entry.pool.get().await.map_err(client::pool_error)?;
    db_client.batch_execute(&sql).await?;
    Ok(json!(null))
}

async fn terminate_session_inner(params: &Value) -> Result<Value, PluginError> {
    let conn = require_conn_params(params)?;
    let raw_id = str_param(params, &["session_id", "sessionId"])?;
    let session_id = parse_crdb_session_id(raw_id)?;
    let sql = build_terminate_session_sql(&session_id);

    let entry = client::get_pool(&conn, PoolKind::Metadata)?;
    let db_client = entry.pool.get().await.map_err(client::pool_error)?;
    db_client.batch_execute(&sql).await?;
    Ok(json!(null))
}

pub async fn list_server_sessions(id: Value, params: &Value) -> Value {
    result_response(id, list_sessions_inner(params).await)
}

pub async fn cancel_server_session(id: Value, params: &Value) -> Value {
    result_response(id, cancel_session_inner(params).await)
}

pub async fn terminate_server_session(id: Value, params: &Value) -> Value {
    result_response(id, terminate_session_inner(params).await)
}

#[cfg(test)]
#[path = "sessions_tests.rs"]
mod tests;
