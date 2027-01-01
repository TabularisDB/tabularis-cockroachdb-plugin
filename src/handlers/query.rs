//! Connection checks and query execution.
//!
//! Design notes (see `docs/architecture/05-query-execution.md`):
//! - A batch runs every statement on ONE connection, in order, so `BEGIN ...
//!   COMMIT` inside a script works. With a `session_id`, a run that leaves a
//!   transaction open keeps its connection pinned (`session.rs`).
//! - The transaction state after a run comes from the server
//!   (`SHOW TRANSACTION STATUS`), not from guessing at keywords. Keyword
//!   tracking only decides whether a statement may be retried.
//! - `40001` is retried only for a statement that runs alone outside any
//!   transaction (`retry.rs`).
//! - A connection goes back to the pool only outside a transaction, and after
//!   `RESET ALL` if the run changed session state or the search path.

use std::time::Instant;

use serde_json::{json, Value};
use tokio_postgres::{types::Type, Statement};

use crate::cancel;
use crate::client::{self, Connection, Object, PoolKind};
use crate::error::{describe_pg_error, pg_sqlstate, PluginError};
use crate::explain;
use crate::extract;
use crate::models::{inner_params, ConnectionParams};
use crate::retry;
use crate::rpc::{error_response, ok_response};
use crate::session;
use crate::settings;
use crate::sqlkind::{self, TransactionEffect};
use crate::utils::identifiers::quote_identifier;
use crate::utils::pagination::{paginate_query, subquery_body};

pub async fn test_connection(id: Value, params: &Value) -> Value {
    let conn = ConnectionParams::from_value(inner_params(params));
    let schema = params.get("schema").and_then(Value::as_str);
    match client::test_connection(&conn, schema).await {
        Ok(info) => ok_response(
            id,
            json!({ "success": true, "version": info.version_string }),
        ),
        Err(e) => error_response(id, e.code, &e.message),
    }
}

pub async fn ping(id: Value, params: &Value) -> Value {
    let conn = ConnectionParams::from_value(inner_params(params));
    match client::ping(&conn).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(e) => error_response(id, e.code, &e.message),
    }
}

/// A statement failure: the text for the host, and the SQLSTATE (if the
/// server sent one) for the retry decision.
#[derive(Debug)]
pub struct QueryError {
    pub message: String,
    pub sqlstate: Option<String>,
}

impl From<tokio_postgres::Error> for QueryError {
    fn from(e: tokio_postgres::Error) -> Self {
        Self {
            message: describe_pg_error(&e),
            sqlstate: pg_sqlstate(&e),
        }
    }
}

/// Result shape the host reads as a `QueryResult`.
fn result_value(
    columns: Vec<String>,
    rows: Vec<Value>,
    affected: u64,
    truncated: bool,
    pagination: Value,
) -> Value {
    json!({
        "columns": columns,
        "rows": rows,
        "affected_rows": affected,
        "truncated": truncated,
        "pagination": pagination,
    })
}

/// CockroachDB stores FLOAT4 at double precision, but its binary result
/// rounds to f32. Append widened copies on the server before losing a key.
async fn project_float4(
    client: &Object,
    sql: &str,
    stmt: Statement,
) -> Result<(Statement, Option<Vec<usize>>), QueryError> {
    let columns = stmt.columns();
    if !columns.iter().any(|c| c.type_() == &Type::FLOAT4) || !sqlkind::supports_trailing_limit(sql)
    {
        return Ok((stmt, None));
    }
    let Some(inner) = subquery_body(sql) else {
        return Ok((stmt, None));
    };
    // Column labels can repeat, even "ordinality". Use positions for both
    // the widened fields and the ordinal that preserves the input order.
    let ordinal = columns.len() + 1;
    let mut casts = Vec::new();
    let mut indices: Vec<_> = (0..columns.len()).collect();
    for (i, column) in columns.iter().enumerate() {
        if column.type_() == &Type::FLOAT4 {
            casts.push(format!("(t.*).@{}::FLOAT8", i + 1));
            indices[i] = columns.len() + casts.len();
        }
    }
    let query = format!(
        "SELECT t.*, {} FROM (\n{inner}\n) WITH ORDINALITY AS t ORDER BY {ordinal}",
        casts.join(", ")
    );
    let widened = client.prepare(&query).await?;
    // A SELECT * may have changed shape between the two preparations.
    if widened.columns().len() != ordinal + casts.len()
        || columns
            .iter()
            .zip(widened.columns())
            .any(|(a, b)| a.name() != b.name() || a.type_() != b.type_())
    {
        return Err(QueryError {
            message: "Result columns changed while preparing the query".to_owned(),
            sqlstate: None,
        });
    }
    Ok((widened, Some(indices)))
}

fn cancelled() -> QueryError {
    QueryError {
        message: "Query cancelled (SQLSTATE 57014)".to_owned(),
        sqlstate: Some("57014".to_owned()),
    }
}

/// Run one statement once. A statement that describes no columns is a
/// command (`affected_rows` from the command tag); otherwise its rows are
/// decoded. Pagination appends `LIMIT n+1 OFFSET m` to statements whose
/// grammar accepts it; the extra row tells the host there is another page.
/// Other statements are capped client-side by `limit`.
async fn exec_once(
    client: &Object,
    query: &str,
    limit: Option<u32>,
    page: u32,
    cancellation: &cancel::CancelGuard,
) -> Result<Value, QueryError> {
    // Pagination rewrites the SQL, so it applies only to statements that read
    // and whose text can be rewritten safely (see `utils::pagination`). Anything
    // else is capped on this side instead.
    let page_sql = if let Some(size) = limit.filter(|_| sqlkind::supports_trailing_limit(query)) {
        paginate_query(query, size, page)
            .map_err(|message| QueryError {
                message: message.to_owned(),
                sqlstate: None,
            })?
            .map(|sql| (sql, size))
    } else {
        None
    };
    let paginated = page_sql.is_some();
    let (sql, page_size) = page_sql.unwrap_or_else(|| (query.to_string(), 0));
    let manual_limit = if paginated { None } else { limit };

    let stmt = client.prepare(&sql).await?;
    if cancellation.requested() {
        return Err(cancelled());
    }
    if stmt.columns().is_empty() {
        let affected = client.execute(&stmt, &[]).await?;
        return Ok(result_value(vec![], vec![], affected, false, Value::Null));
    }

    let columns: Vec<String> = stmt
        .columns()
        .iter()
        .map(|c| c.name().to_string())
        .collect();
    let (stmt, indices) = project_float4(client, &sql, stmt).await?;
    let rows = client.query(&stmt, &[]).await?;

    let cap = if paginated {
        Some(page_size as usize)
    } else {
        manual_limit.map(|l| l as usize)
    };
    let truncated = cap.is_some_and(|c| rows.len() > c);
    let kept = match cap {
        Some(c) if truncated => &rows[..c],
        _ => &rows[..],
    };
    let json_rows: Vec<Value> = kept
        .iter()
        .map(|r| {
            Value::Array(match &indices {
                Some(map) => map.iter().map(|&i| extract::cell_to_json(r, i)).collect(),
                None => extract::row_to_json(r),
            })
        })
        .collect();
    let pagination = if paginated {
        json!({ "page": page, "page_size": page_size, "total_rows": null, "has_more": truncated })
    } else {
        Value::Null
    };
    // `RETURNING` yields one row per changed row, so count before the cap:
    // a display limit must not shrink the affected-row count. Plain reads
    // keep reporting zero, as the host expects.
    let affected = if sqlkind::affected_rows_from_returned_rows(query) {
        rows.len() as u64
    } else {
        0
    };
    Ok(result_value(
        columns, json_rows, affected, truncated, pagination,
    ))
}

/// [`exec_once`] with the `40001` retry policy. `in_txn_before` is whether the
/// batch had a transaction open when this statement started.
async fn exec_with_retry(
    client: &Object,
    query: &str,
    limit: Option<u32>,
    page: u32,
    in_txn_before: bool,
    cancellation: &cancel::CancelGuard,
) -> Result<Value, QueryError> {
    let max_attempts = settings::get().retry_max_attempts;
    // `BEGIN`, `COMMIT` and friends are transaction control, never retried.
    let in_user_txn =
        in_txn_before || sqlkind::transaction_effect(query) != TransactionEffect::None;
    let mut attempt = 0;
    loop {
        if cancellation.requested() {
            return Err(cancelled());
        }
        match exec_once(client, query, limit, page, cancellation).await {
            Err(e)
                if attempt < max_attempts
                    && retry::is_retryable(e.sqlstate.as_deref(), in_user_txn, false) =>
            {
                tokio::time::sleep(retry::backoff_delay(attempt, retry::jitter_from_clock())).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// Whether the connection still has a transaction open, from the server. A
/// failed statement leaves it `Aborted`, which still has to be rolled back.
/// Falls back to `guess` if the server cannot answer.
async fn transaction_open(client: &Object, guess: bool) -> bool {
    match client.simple_query("SHOW TRANSACTION STATUS").await {
        Ok(messages) => messages
            .iter()
            .find_map(|m| match m {
                tokio_postgres::SimpleQueryMessage::Row(r) => r.get(0).map(|s| s != "NoTxn"),
                _ => None,
            })
            .unwrap_or(guess),
        Err(_) => guess,
    }
}

/// Run `queries` on one connection, reusing the session's pinned connection
/// when it left a transaction open, and re-pinning it if one is still open
/// after. Returns one result object per statement plus whether a transaction
/// is still open.
///
/// A run that leaves a transaction open with no session to pin it to is
/// rolled back: the pool recycles with `RecyclingMethod::Fast`, so the next
/// borrower would otherwise inherit the transaction and its locks.
async fn run_batch(
    conn_params: &ConnectionParams,
    queries: &[String],
    limit: Option<u32>,
    page: u32,
    schema: Option<&str>,
    session_id: Option<&str>,
    request_id: &Value,
) -> Result<(Vec<Value>, bool), PluginError> {
    // Everything that can fail before a connection is in hand happens first, so
    // an error can never drop a pinned connection (and its open transaction)
    // into the pool.
    let entry = client::get_pool(conn_params, PoolKind::Query)?;
    let connection = Connection::resolve(conn_params, &settings::get())?;

    // Held for the whole run, so an overlapping call for the same session waits.
    let mut slot = match session_id {
        Some(sid) => Some(session::lock(sid).await),
        None => None,
    };
    let pinned = slot.as_mut().and_then(|s| s.take());
    let reused = pinned.is_some();
    // A pinned connection exists only because its transaction is still open.
    let mut in_transaction = reused;
    // Session state set by this or any earlier run that has not been reset
    // yet. It travels with a pinned connection: a `COMMIT` run applies no
    // schema and runs no `SET`, but it is the run that frees the connection.
    let mut dirty = pinned.as_ref().is_some_and(|(_, dirty)| *dirty);

    let client = match pinned {
        Some((c, _)) => c,
        None => entry.pool.get().await.map_err(client::pool_error)?,
    };
    let guard = cancel::CancelGuard::register(request_id, &client, connection);

    // On a reused connection the search path would change inside the open
    // transaction, and what the rest of it sees.
    if let Some(s) = schema.filter(|s| !s.is_empty() && !reused) {
        let sql = format!("SET search_path TO {}", quote_identifier(s, '"'));
        if let Err(e) = client.batch_execute(&sql).await {
            guard.finish().await;
            return Err(e.into());
        }
        dirty = true;
    }

    let mut results = Vec::with_capacity(queries.len());
    for query in queries {
        if guard.requested() {
            results.push(json!({ "result": null, "error": "Query cancelled: statement not started", "execution_time_ms": 0.0 }));
            continue;
        }
        let start = Instant::now();
        let outcome = exec_with_retry(&client, query, limit, page, in_transaction, &guard).await;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

        in_transaction = sqlkind::transaction_effect(query)
            .in_transaction_after(outcome.is_ok(), in_transaction);
        if outcome.is_ok() && sqlkind::sets_session_state(query) {
            dirty = true;
        }
        results.push(match outcome {
            Ok(result) => {
                json!({ "result": result, "error": null, "execution_time_ms": elapsed_ms })
            }
            Err(e) => {
                json!({ "result": null, "error": e.message, "execution_time_ms": elapsed_ms })
            }
        });
    }
    // Wait out any in-flight cancellation before cleanup or pool return.
    guard.finish().await;

    in_transaction = transaction_open(&client, in_transaction).await;
    if in_transaction {
        match slot.as_mut() {
            // Keep the flag with the connection: the run that ends the
            // transaction may be a bare `COMMIT` that knows nothing about it.
            Some(slot) => slot.pin(client, dirty),
            None => session::rollback_and_release(client).await,
        }
    } else if dirty {
        // The pool does not reset connections: undo `SET`s and the search path
        // before the next borrower gets this one. If that fails the connection
        // is not trustworthy, so close it rather than return it.
        if client.batch_execute("RESET ALL").await.is_err() {
            drop(Object::take(client));
        }
    }
    Ok((results, in_transaction))
}

fn pagination_params(params: &Value) -> Result<(Option<u32>, u32), PluginError> {
    // Clamping either field would send distinct requests to the same page.
    let read = |name: &str| {
        let Some(Value::Number(value)) = params.get(name) else {
            return Ok(None);
        };
        let number = value.as_u64().and_then(|n| u32::try_from(n).ok());
        number.map(Some).ok_or_else(|| {
            PluginError::invalid_params(format!(
                "{name} must be an integer between 0 and {}",
                u32::MAX
            ))
        })
    };
    Ok((read("limit")?, read("page")?.unwrap_or(1).max(1)))
}

pub async fn execute_query(id: Value, params: &Value) -> Value {
    let conn = ConnectionParams::from_value(inner_params(params));
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    let schema = params.get("schema").and_then(Value::as_str);
    let session_id = params.get("session_id").and_then(Value::as_str);
    let queries = [query.to_string()];
    let (limit, page) = match pagination_params(params) {
        Ok(bounds) => bounds,
        Err(e) => return error_response(id, e.code, &e.message),
    };

    match run_batch(&conn, &queries, limit, page, schema, session_id, &id).await {
        Ok((mut results, in_transaction)) => {
            let statement = results.pop().unwrap_or(Value::Null);
            let error = statement
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string);
            match (session_id, error) {
                // A session-aware reply still carries the state a failed COMMIT left.
                (Some(_), Some(e)) => {
                    ok_response(id, json!({ "error": e, "in_transaction": in_transaction }))
                }
                (Some(_), None) => ok_response(
                    id,
                    json!({ "result": statement.get("result").cloned().unwrap_or(Value::Null), "in_transaction": in_transaction }),
                ),
                (None, Some(e)) => error_response(id, -32603, &e),
                (None, None) => {
                    ok_response(id, statement.get("result").cloned().unwrap_or(Value::Null))
                }
            }
        }
        Err(e) => error_response(id, e.code, &e.message),
    }
}

pub async fn execute_query_batch(id: Value, params: &Value) -> Value {
    let conn = ConnectionParams::from_value(inner_params(params));
    let Some(entries) = params.get("queries").and_then(Value::as_array) else {
        return error_response(id, -32602, "queries must be an array of SQL strings");
    };
    let mut queries = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let Some(query) = entry.as_str() else {
            return error_response(id, -32602, &format!("queries[{i}] must be a SQL string"));
        };
        queries.push(query.to_owned());
    }
    let schema = params.get("schema").and_then(Value::as_str);
    let session_id = params.get("session_id").and_then(Value::as_str);
    let (limit, page) = match pagination_params(params) {
        Ok(bounds) => bounds,
        Err(e) => return error_response(id, e.code, &e.message),
    };

    match run_batch(&conn, &queries, limit, page, schema, session_id, &id).await {
        // Only a session-aware call gets the richer shape; a host that sent no
        // session_id still receives the bare array it expects.
        Ok((results, in_transaction)) => match session_id {
            Some(_) => ok_response(
                id,
                json!({ "results": results, "in_transaction": in_transaction }),
            ),
            None => ok_response(id, json!(results)),
        },
        Err(e) => error_response(id, e.code, &e.message),
    }
}

/// The host closed an editor session: roll back and return its connection.
pub async fn release_session(id: Value, params: &Value) -> Value {
    match params.get("session_id").and_then(Value::as_str) {
        Some(sid) => {
            session::release(sid).await;
            ok_response(id, json!({ "released": true }))
        }
        None => error_response(id, -32602, "session_id is required"),
    }
}

/// `cancel`: stop the in-flight statement of the request named by `params.id`.
/// Unknown ids are ignored. As a notification it gets no reply (see `rpc.rs`).
pub async fn cancel(id: Value, params: &Value) -> Value {
    match params.get("id") {
        Some(target) if !target.is_null() => {
            cancel::cancel(target).await;
            ok_response(id, Value::Null)
        }
        _ => error_response(id, -32602, "id is required"),
    }
}

/// The statement to run for a plan. `EXPLAIN ANALYZE` executes the statement.
fn explain_sql(query: &str, analyze: bool) -> String {
    let body = query.trim().trim_end_matches(';').trim_end();
    if analyze {
        format!("EXPLAIN ANALYZE {body}")
    } else {
        format!("EXPLAIN {body}")
    }
}

/// `explain_query`: run `EXPLAIN` (or `EXPLAIN ANALYZE` with `analyze: true`)
/// and return the parsed plan tree.
pub async fn explain_query(id: Value, params: &Value) -> Value {
    let conn = ConnectionParams::from_value(inner_params(params));
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    if query.trim().is_empty() {
        return error_response(id, -32602, "query is required");
    }
    let analyze = params
        .get("analyze")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let schema = params
        .get("schema")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let entry = match client::get_pool(&conn, PoolKind::Query) {
        Ok(e) => e,
        Err(e) => return error_response(id, e.code, &e.message),
    };
    let connection = match Connection::resolve(&conn, &settings::get()) {
        Ok(c) => c,
        Err(e) => return error_response(id, e.code, &e.message),
    };
    let client = match entry.pool.get().await {
        Ok(c) => c,
        Err(e) => {
            let e = client::pool_error(e);
            return error_response(id, e.code, &e.message);
        }
    };
    let guard = cancel::CancelGuard::register(&id, &client, connection);

    let mut dirty = false;
    if let Some(s) = schema {
        let sql = format!("SET search_path TO {}", quote_identifier(s, '"'));
        if let Err(e) = client.batch_execute(&sql).await {
            return error_response(id, -32603, &QueryError::from(e).message);
        }
        dirty = true;
    }

    let started = Instant::now();
    let outcome = async {
        // Even SELECT can write through a CTE or a volatile function. Do not
        // infer read-only behavior from the outer keyword.
        if analyze {
            client.batch_execute("BEGIN").await?;
        }
        client
            .query(explain_sql(query, analyze).as_str(), &[])
            .await
    }
    .await;
    drop(guard);
    if analyze && client.batch_execute("ROLLBACK").await.is_err() {
        drop(Object::take(client));
        return error_response(id, -32603, "could not roll back after EXPLAIN ANALYZE");
    }
    if (dirty || analyze) && client.batch_execute("RESET ALL").await.is_err() {
        drop(Object::take(client));
    }

    match outcome {
        Err(e) => error_response(id, -32603, &describe_pg_error(&e)),
        Ok(rows) => {
            let lines: Vec<String> = rows.iter().filter_map(|r| r.try_get(0).ok()).collect();
            match explain::parse_plan(&lines) {
                Ok(mut plan) => {
                    if plan.execution_time_ms.is_none() && analyze {
                        plan.execution_time_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                    }
                    ok_response(id, plan.to_value(query, &lines.join("\n")))
                }
                Err(e) => error_response(
                    id,
                    -32603,
                    &format!("Could not read the plan for `{}`: {e}", query.trim()),
                ),
            }
        }
    }
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
