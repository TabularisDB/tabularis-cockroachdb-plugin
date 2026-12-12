//! Triggers (CockroachDB v24.3+): list, show, create and drop.
//!
//! Source and quirks are in `crate::triggers`. In short: `SHOW TRIGGERS FROM
//! <table>` and `SHOW CREATE TRIGGER` are the only sources that exist on both
//! supported releases, and `SHOW TRIGGERS` has no schema-wide form, so the
//! tables of the schema are asked, in batches.

use deadpool_postgres::Object;
use serde_json::{json, Value};
use tokio_postgres::SimpleQueryMessage;

use super::metadata::{ctx, list_relations, str_param, Ctx};
use crate::client::{self, PoolKind};
use crate::error::{pg_sqlstate, PluginError};
use crate::introspection::RelKind;
use crate::models::{inner_params, ConnectionParams};
use crate::retry;
use crate::rpc::result_response;
use crate::settings;
use crate::triggers as t;
use crate::utils::identifiers::quote_identifier;
use crate::version::CrdbVersion;

/// Tables asked per round trip. One statement per table keeps a failure local,
/// and a failing batch falls back to one table at a time.
const SHOW_BATCH: usize = 50;

const TRIGGERS_NEED: &str = "Triggers need CockroachDB v24.3 or newer";

const TRIGGER_METADATA_NEEDS: &str =
    "CockroachDB supports creating triggers on this release, but browsing them needs v24.3.3 or newer";

/// The server version is known once the metadata connection exists.
fn server_version(params: &Value) -> Option<CrdbVersion> {
    let conn = ConnectionParams::from_value(inner_params(params));
    client::get_pool(&conn, PoolKind::Metadata)
        .ok()
        .and_then(|e| e.server_info())
        .map(|i| i.version)
}

fn supported(params: &Value) -> bool {
    server_version(params).is_none_or(|v| v.supports_triggers())
}

fn check_introspection(params: &Value) -> Result<(), PluginError> {
    if server_version(params).is_some_and(|v| !v.supports_trigger_introspection()) {
        return Err(PluginError::invalid_params(TRIGGER_METADATA_NEEDS));
    }
    Ok(())
}

fn trigger_name(params: &Value) -> Result<&str, PluginError> {
    str_param(params, &["trigger_name", "triggerName"])
}

fn table_name(params: &Value) -> Result<&str, PluginError> {
    str_param(params, &["table_name", "tableName"])
}

/// Trigger names of one table, with `enabled`, from the rows of one `SHOW TRIGGERS`.
fn collect_rows(rows: &[tokio_postgres::SimpleQueryRow]) -> Vec<(String, bool)> {
    rows.iter()
        .filter_map(|r| {
            let name = t::unquote_identifier(r.get(0)?);
            let enabled = r.get(1).is_none_or(|v| v == "t" || v == "true");
            Some((name, enabled))
        })
        .collect()
}

/// `SHOW TRIGGERS` for every table, in batches. Result entries are `(table,
/// triggers)` in table order, skipping tables that have none.
async fn triggers_by_table(c: &Ctx, tables: &[String]) -> Vec<(String, Vec<(String, bool)>)> {
    let mut out = Vec::new();
    for chunk in tables.chunks(SHOW_BATCH) {
        let sql = chunk
            .iter()
            .map(|tb| t::show_triggers_sql(&c.schema, tb))
            .collect::<Vec<_>>()
            .join("; ");
        let mut per_table: Vec<Vec<tokio_postgres::SimpleQueryRow>> = Vec::new();
        match c.client.simple_query(&sql).await {
            Ok(messages) => {
                let mut current = Vec::new();
                for m in messages {
                    match m {
                        SimpleQueryMessage::Row(r) => current.push(r),
                        SimpleQueryMessage::CommandComplete(_) => {
                            per_table.push(std::mem::take(&mut current));
                        }
                        _ => {}
                    }
                }
            }
            // One bad table (dropped meanwhile) fails the whole batch: ask again one by one.
            Err(_) => {
                for tb in chunk {
                    let one = t::show_triggers_sql(&c.schema, tb);
                    let rows = match c.client.simple_query(&one).await {
                        Ok(ms) => ms
                            .into_iter()
                            .filter_map(|m| match m {
                                SimpleQueryMessage::Row(r) => Some(r),
                                _ => None,
                            })
                            .collect(),
                        Err(_) => Vec::new(),
                    };
                    per_table.push(rows);
                }
            }
        }
        for (tb, rows) in chunk.iter().zip(per_table) {
            let found = collect_rows(&rows);
            if !found.is_empty() {
                out.push((tb.clone(), found));
            }
        }
    }
    out
}

/// The `CREATE TRIGGER` text of one trigger, as the host reads it (`schema.table`,
/// no database part). `None` when the server cannot show it: `SHOW CREATE TRIGGER`
/// does not find a name that needs quoting, and only the latest release has
/// `pg_get_triggerdef` to fall back on.
async fn definition(c: &Ctx, table: &str, name: &str) -> Option<String> {
    let sql = t::show_create_sql(&c.schema, table, name);
    let text: Option<String> = match c.client.query(&sql, &[]).await {
        Ok(rows) => rows.first().and_then(|r| r.try_get(1).ok()),
        Err(_) => None,
    };
    let text = match text {
        Some(text) => Some(text),
        None => c
            .client
            .query_opt(t::TRIGGER_DEF_FALLBACK_SQL, &[&c.schema, &table, &name])
            .await
            .ok()
            .flatten()
            .and_then(|r| r.try_get::<_, String>(0).ok()),
    };
    text.map(|s| t::strip_database_prefix(&s, &c.database))
}

/// Triggers of one schema. Older servers have none.
pub async fn get_triggers(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            if !supported(params) {
                return Ok(json!([]));
            }
            check_introspection(params)?;
            let tables: Vec<String> = list_relations(&c, RelKind::Table)
                .await?
                .into_iter()
                .map(|(name, _, _)| name)
                .collect();
            let mut out = Vec::new();
            for (table, triggers) in triggers_by_table(&c, &tables).await {
                for (name, enabled) in triggers {
                    let def = definition(&c, &table, &name).await;
                    out.push(t::trigger_json(
                        &name,
                        &table,
                        &c.schema,
                        enabled,
                        def.as_deref(),
                    ));
                }
            }
            Ok(Value::Array(out))
        }
        .await,
    )
}

pub async fn get_trigger_definition(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let name = trigger_name(params)?;
            let table = table_name(params)?;
            let c = ctx(params).await?;
            if !supported(params) {
                return Err(PluginError::invalid_params(TRIGGERS_NEED));
            }
            check_introspection(params)?;
            match definition(&c, table, name).await {
                Some(text) => Ok(Value::String(text)),
                None => Err(PluginError::internal(format!(
                    "CockroachDB cannot show the definition of trigger '{name}' on table '{table}': \
                     the trigger does not exist, or its name needs quoting (mixed case or spaces), \
                     which SHOW CREATE TRIGGER cannot look up (the latest release can through \
                     pg_get_triggerdef; v24.3 cannot). The trigger can still be dropped."
                ))),
            }
        }
        .await,
    )
}

/// Run one `CREATE TRIGGER` statement. The host builds it (and the trigger function
/// it calls, which it creates with `execute_query` first). `schema` is the search
/// path for names the statement leaves unqualified; it is reset afterwards, and a
/// connection that cannot be reset is closed instead of returned to the pool.
pub async fn create_trigger(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let sql = str_param(params, &["trigger_sql", "triggerSql"])?;
            if !t::is_create_trigger(sql) {
                return Err(PluginError::invalid_params(
                    "create_trigger runs one CREATE TRIGGER statement",
                ));
            }
            let c = ctx(params).await?;
            if !supported(params) {
                return Err(PluginError::invalid_params(TRIGGERS_NEED));
            }
            let Ctx { client, schema, .. } = c;
            run_in_schema(client, &schema, sql).await?;
            Ok(Value::Null)
        }
        .await,
    )
}

/// `sql` with `schema` as the search path, retrying `40001` (the statement is one
/// implicit transaction, so a retry cannot apply it twice).
async fn run_in_schema(client: Object, schema: &str, sql: &str) -> Result<(), PluginError> {
    let set = format!("SET search_path TO {}", quote_identifier(schema, '"'));
    client.batch_execute(&set).await?;
    let max = settings::get().retry_max_attempts;
    let mut attempt = 0;
    let outcome = loop {
        match client.batch_execute(sql).await {
            Err(e)
                if attempt < max
                    && retry::is_retryable(pg_sqlstate(&e).as_deref(), false, false) =>
            {
                tokio::time::sleep(retry::backoff_delay(attempt, retry::jitter_from_clock())).await;
                attempt += 1;
            }
            other => break other,
        }
    };
    if client.batch_execute("RESET search_path").await.is_err() {
        drop(Object::take(client));
    }
    Ok(outcome?)
}

/// Drop one trigger. Never `CASCADE`.
pub async fn drop_trigger(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let name = trigger_name(params)?;
            let table = table_name(params)?;
            let c = ctx(params).await?;
            c.client
                .batch_execute(&t::drop_sql(&c.schema, table, name))
                .await?;
            Ok(Value::Null)
        }
        .await,
    )
}
