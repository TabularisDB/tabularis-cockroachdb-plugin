//! Schema metadata: databases, schemas, tables, columns, indexes, FKs,
//! views, DDL. SQL and row shaping live in `crate::introspection`.
//!
//! Materialized views, routines and the schema snapshot are implemented.
//!
//! Full reference: https://github.com/TabularisDB/tabularis/blob/main/plugins/PLUGIN_GUIDE.md#5-required-methods

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Value};

use crate::client::{self, Object, PoolKind};
use crate::error::PluginError;
use crate::introspection::{self as intro, ColumnRow, FkRow, IndexRow, RelKind, TableFilter};
use crate::models::{inner_params, ConnectionParams};
use crate::rpc::result_response;

/// A checked-out metadata connection plus the resolved schema.
pub(super) struct Ctx {
    pub(super) client: Object,
    pub(super) database: String,
    pub(super) schema: String,
}

pub(super) async fn ctx(params: &Value) -> Result<Ctx, PluginError> {
    let conn = ConnectionParams::from_value(inner_params(params));
    let entry = client::get_pool(&conn, PoolKind::Metadata)?;
    let client = entry.pool.get().await.map_err(client::pool_error)?;
    let schema = match params
        .get("schema")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(s) => s.to_string(),
        None => entry
            .server_info()
            .map(|i| i.current_schema)
            .unwrap_or_else(|| "public".to_string()),
    };
    Ok(Ctx {
        client,
        database: entry.database.clone(),
        schema,
    })
}

pub(super) fn str_param<'a>(params: &'a Value, keys: &[&str]) -> Result<&'a str, PluginError> {
    keys.iter()
        .find_map(|k| params.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PluginError::invalid_params(format!("missing parameter '{}'", keys[0])))
}

/// The requested schema, or the connection's current one. Used by the methods
/// that only build text and need no connection of their own.
fn schema_or_default(params: &Value) -> Result<String, PluginError> {
    if let Some(s) = params
        .get("schema")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(s.to_string());
    }
    let conn = ConnectionParams::from_value(inner_params(params));
    Ok(client::get_pool(&conn, PoolKind::Metadata)?
        .server_info()
        .map(|i| i.current_schema)
        .unwrap_or_else(|| "public".to_string()))
}

fn tables_param(params: &Value) -> Option<Vec<String>> {
    params.get("tables").and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

/// Names of tables or views in the schema, with the row estimate and
/// locality from `SHOW TABLES`. Falls back to `information_schema` when
/// `SHOW TABLES` is unavailable to the role.
pub(super) async fn list_relations(
    c: &Ctx,
    kind: RelKind,
) -> Result<Vec<(String, Option<i64>, Option<String>)>, PluginError> {
    let sql = intro::show_tables_sql(&c.database, &c.schema);
    match c.client.query(&sql, &[&kind.show_type()]).await {
        Ok(rows) => Ok(rows
            .iter()
            .map(|r| (r.get(0), r.get(2), r.get(3)))
            .collect()),
        Err(_) => {
            let rows = c
                .client
                .query(
                    intro::INFO_SCHEMA_TABLES_SQL,
                    &[&c.schema, &kind.info_schema_type()],
                )
                .await?;
            Ok(rows.iter().map(|r| (r.get(0), None, None)).collect())
        }
    }
}

async fn table_comments(c: &Ctx) -> HashMap<String, String> {
    match c
        .client
        .query(intro::TABLE_COMMENTS_SQL, &[&c.schema])
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|r| {
                let d: Option<String> = r.get(1);
                d.filter(|d| !d.is_empty()).map(|d| (r.get(0), d))
            })
            .collect(),
        Err(_) => HashMap::new(),
    }
}

pub async fn get_databases(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let rows = c.client.query(intro::DATABASES_SQL, &[]).await?;
            Ok(Value::Array(
                rows.iter().map(|r| json!(r.get::<_, String>(0))).collect(),
            ))
        }
        .await,
    )
}

pub async fn get_schemas(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let rows = c.client.query(intro::SCHEMAS_SQL, &[]).await?;
            Ok(Value::Array(
                rows.iter().map(|r| json!(r.get::<_, String>(0))).collect(),
            ))
        }
        .await,
    )
}

pub async fn get_tables(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let comments = table_comments(&c).await;
            let tables = list_relations(&c, RelKind::Table).await?;
            Ok(Value::Array(
                tables
                    .into_iter()
                    .map(|(name, estimate, locality)| {
                        json!({
                            "comment": comments.get(&name),
                            "name": name,
                            "schema": c.schema,
                            "estimated_row_count": estimate,
                            "locality": locality,
                        })
                    })
                    .collect(),
            ))
        }
        .await,
    )
}

async fn fetch_columns(
    c: &Ctx,
    filter: TableFilter,
    tables: &[String],
    table: &str,
) -> Result<Vec<ColumnRow>, PluginError> {
    let sql = intro::columns_sql(filter);
    let rows = match filter {
        TableFilter::One => c.client.query(&sql, &[&c.schema, &table]).await?,
        TableFilter::Any => c.client.query(&sql, &[&c.schema, &tables]).await?,
        TableFilter::All => c.client.query(&sql, &[&c.schema]).await?,
    };
    Ok(rows
        .iter()
        .map(|r| ColumnRow {
            table: r.get(0),
            name: r.get(1),
            sql_type: r.get(2),
            data_type: r.get(3),
            udt_name: r.get(4),
            nullable: r.get(5),
            default: r.get(6),
            is_identity: r.get(7),
            is_generated: r.get(8),
            generation_expression: r.get(9),
            char_len: r.get(10),
            num_precision: r.get(11),
            num_scale: r.get(12),
            comment: r.get(13),
            is_pk: r.get(14),
            udt_schema: r.get(15),
            attgenerated: r.get(16),
            pk_position: r.get(17),
        })
        .collect())
}

async fn columns_of(params: &Value, keys: &[&str]) -> Result<Value, PluginError> {
    let table = str_param(params, keys)?;
    let c = ctx(params).await?;
    let rows = fetch_columns(&c, TableFilter::One, &[], table).await?;
    Ok(Value::Array(rows.iter().map(intro::column_json).collect()))
}

pub async fn get_columns(id: Value, params: &Value) -> Value {
    result_response(id, columns_of(params, &["table"]).await)
}

pub async fn get_view_columns(id: Value, params: &Value) -> Value {
    result_response(id, columns_of(params, &["view", "table"]).await)
}

pub async fn get_all_columns_batch(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let tables = tables_param(params);
            let rows = match &tables {
                Some(t) => fetch_columns(&c, TableFilter::Any, t, "").await?,
                None => fetch_columns(&c, TableFilter::All, &[], "").await?,
            };
            let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for t in tables.iter().flatten() {
                out.entry(t.clone()).or_default();
            }
            for r in &rows {
                out.entry(r.table.clone())
                    .or_default()
                    .push(intro::column_json(r));
            }
            Ok(json!(out))
        }
        .await,
    )
}

async fn fetch_fks(
    c: &Ctx,
    filter: TableFilter,
    tables: &[String],
    table: &str,
) -> Result<Vec<FkRow>, PluginError> {
    let sql = intro::foreign_keys_sql(filter);
    let rows = match filter {
        TableFilter::One => c.client.query(&sql, &[&c.schema, &table]).await?,
        TableFilter::Any => c.client.query(&sql, &[&c.schema, &tables]).await?,
        TableFilter::All => c.client.query(&sql, &[&c.schema]).await?,
    };
    Ok(rows
        .iter()
        .map(|r| FkRow {
            table: r.get(0),
            name: r.get(1),
            ref_schema: r.get(2),
            ref_table: r.get(3),
            on_update: r.get(4),
            on_delete: r.get(5),
            position: r.get(6),
            column: r.get(7),
            ref_column: r.get(8),
        })
        .collect())
}

pub async fn get_foreign_keys(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let table = str_param(params, &["table"])?;
            let c = ctx(params).await?;
            let rows = fetch_fks(&c, TableFilter::One, &[], table).await?;
            Ok(Value::Array(rows.iter().map(intro::fk_json).collect()))
        }
        .await,
    )
}

pub async fn get_all_foreign_keys_batch(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let tables = tables_param(params);
            let rows = match &tables {
                Some(t) => fetch_fks(&c, TableFilter::Any, t, "").await?,
                None => fetch_fks(&c, TableFilter::All, &[], "").await?,
            };
            let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for t in tables.iter().flatten() {
                out.entry(t.clone()).or_default();
            }
            for r in &rows {
                out.entry(r.table.clone())
                    .or_default()
                    .push(intro::fk_json(r));
            }
            Ok(json!(out))
        }
        .await,
    )
}

pub async fn get_indexes(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let table = str_param(params, &["table"])?;
            let c = ctx(params).await?;
            let pk: Option<String> = c
                .client
                .query_opt(intro::PK_NAME_SQL, &[&c.schema, &table])
                .await?
                .map(|r| r.get(0));
            let sql = format!(
                "SELECT index_name::STRING, non_unique, seq_in_index::INT8, column_name::STRING, \
                        definition::STRING, storing, implicit \
                 FROM [SHOW INDEXES FROM {}]",
                intro::qualified(&c.schema, table)
            );
            let rows = c.client.query(&sql, &[]).await?;
            let index_rows = rows
                .iter()
                .map(|r| IndexRow {
                    name: r.get(0),
                    non_unique: r.get(1),
                    seq: r.get(2),
                    column: r.get(3),
                    definition: r.get::<_, Option<String>>(4).unwrap_or_default(),
                    storing: r.get(5),
                    implicit: r.get(6),
                })
                .collect();
            Ok(Value::Array(intro::index_entries(
                index_rows,
                pk.as_deref(),
            )))
        }
        .await,
    )
}

pub async fn get_views(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let views = list_relations(&c, RelKind::View).await?;
            Ok(Value::Array(
                views
                    .into_iter()
                    .map(|(name, _, _)| json!({ "name": name, "schema": c.schema }))
                    .collect(),
            ))
        }
        .await,
    )
}

pub async fn get_materialized_views(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let views = list_relations(&c, RelKind::MaterializedView).await?;
            Ok(Value::Array(
                views
                    .into_iter()
                    .map(|(name, _, _)| json!({ "name": name, "schema": c.schema }))
                    .collect(),
            ))
        }
        .await,
    )
}

pub async fn get_materialized_view_columns(id: Value, params: &Value) -> Value {
    result_response(
        id,
        columns_of(params, &["view_name", "view", "table"]).await,
    )
}

/// `SHOW CREATE VIEW` returns the definition of both plain and materialized
/// views; materialized views are absent from `information_schema.views`, so
/// there is no cheaper source.
pub async fn get_materialized_view_definition(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let view = str_param(params, &["view_name", "view", "table"])?;
            let c = ctx(params).await?;
            show_create(&c, "VIEW", view).await
        }
        .await,
    )
}

pub async fn refresh_materialized_view(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let view = str_param(params, &["view_name", "view", "table"])?;
            let c = ctx(params).await?;
            let sql = format!(
                "REFRESH MATERIALIZED VIEW {}",
                intro::qualified(&c.schema, view)
            );
            c.client.execute(&sql, &[]).await?;
            Ok(Value::Null)
        }
        .await,
    )
}

pub async fn get_view_definition(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let view = str_param(params, &["view", "table"])?;
            let c = ctx(params).await?;
            let body: Option<String> = c
                .client
                .query_opt(intro::VIEW_DEFINITION_SQL, &[&c.schema, &view])
                .await?
                .and_then(|r| r.get(0));
            match body.filter(|b| !b.is_empty()) {
                Some(b) => Ok(Value::String(b)),
                None => show_create(&c, "VIEW", view).await,
            }
        }
        .await,
    )
}

async fn show_create(c: &Ctx, kind: &str, name: &str) -> Result<Value, PluginError> {
    let sql = format!(
        "SELECT create_statement::STRING FROM [SHOW CREATE {kind} {}]",
        intro::qualified(&c.schema, name)
    );
    let row = c.client.query_one(&sql, &[]).await?;
    Ok(Value::String(row.get(0)))
}

pub async fn get_table_ddl(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let table = str_param(params, &["table"])?;
            let c = ctx(params).await?;
            show_create(&c, "TABLE", table).await
        }
        .await,
    )
}

/// A routine catalog query. Right after `DROP FUNCTION`, newer servers keep the
/// descriptor visible in `pg_proc` for a moment and fail any query that evaluates
/// `pg_get_function_identity_arguments` on it with `function "x" is being dropped`.
/// The host reloads its routine list immediately after a drop, so wait it out.
async fn query_routines(
    c: &Ctx,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Vec<tokio_postgres::Row>, PluginError> {
    let mut attempt = 0;
    loop {
        match c.client.query(sql, params).await {
            Err(e) if attempt < 40 && is_being_dropped(&e) => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            other => return Ok(other?),
        }
    }
}

fn is_being_dropped(e: &tokio_postgres::Error) -> bool {
    e.as_db_error()
        .is_some_and(|d| d.message().contains("is being dropped"))
}

fn routine_name_param(params: &Value) -> Result<&str, PluginError> {
    str_param(params, &["routine_name", "routineName", "name"])
}

/// The overload the host selected. An empty string is a routine with no
/// arguments, so only a missing key means "any".
fn identity_args_param(params: &Value) -> Option<&str> {
    ["identity_args", "identityArgs"]
        .iter()
        .find_map(|k| params.get(*k).and_then(Value::as_str))
}

/// `(oid, kind)` of the requested routine.
async fn find_routine(
    c: &Ctx,
    name: &str,
    identity: Option<&str>,
) -> Result<(i64, String), PluginError> {
    let rows = query_routines(c, intro::ROUTINE_OID_SQL, &[&c.schema, &name, &identity]).await?;
    match rows.first() {
        Some(r) => Ok((r.get(0), r.get(1))),
        None => Err(PluginError::invalid_params(format!(
            "routine '{}' not found in schema '{}'",
            name, c.schema
        ))),
    }
}

/// User-defined functions and procedures (v22.2+; procedures v23.2+).
pub async fn get_routines(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let conn = ConnectionParams::from_value(inner_params(params));
            let supported = client::get_pool(&conn, PoolKind::Metadata)?
                .server_info()
                .is_none_or(|i| i.version.supports_udf());
            if !supported {
                return Ok(json!([]));
            }
            let c = ctx(params).await?;
            let rows = query_routines(&c, intro::ROUTINES_SQL, &[&c.schema]).await?;
            Ok(Value::Array(
                rows.iter()
                    .map(|r| {
                        let ret: Option<String> = r.get(3);
                        intro::routine_json(
                            &r.get::<_, String>(0),
                            &r.get::<_, String>(1),
                            &r.get::<_, String>(2),
                            &c.schema,
                            ret.as_deref(),
                        )
                    })
                    .collect(),
            ))
        }
        .await,
    )
}

pub async fn get_routine_parameters(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let name = routine_name_param(params)?;
            let c = ctx(params).await?;
            let (oid, _) = find_routine(&c, name, identity_args_param(params)).await?;
            let specific = format!("{name}_{oid}");
            let rows = c
                .client
                .query(intro::ROUTINE_PARAMS_SQL, &[&c.schema, &specific])
                .await?;
            Ok(Value::Array(
                rows.iter()
                    .map(|r| {
                        let pname: Option<String> = r.get(0);
                        let mode: Option<String> = r.get(2);
                        intro::routine_param_json(
                            pname.as_deref(),
                            &r.get::<_, String>(1),
                            mode.as_deref().unwrap_or("IN"),
                            r.get(3),
                        )
                    })
                    .collect(),
            ))
        }
        .await,
    )
}

/// The full `CREATE` statement of one routine. A function comes from
/// `pg_get_functiondef(oid)`, which names exactly one overload. For a procedure
/// it returns only the body on v24.3, so resolve the signatures returned by
/// `SHOW CREATE PROCEDURE` back to OIDs before choosing a statement.
async fn routine_statement(
    c: &Ctx,
    name: &str,
    oid: i64,
    kind: &str,
) -> Result<String, PluginError> {
    if kind == "p" {
        let qualified = intro::qualified(&c.schema, name);
        let sql =
            format!("SELECT create_statement::STRING FROM [SHOW CREATE PROCEDURE {qualified}]");
        for row in c.client.query(&sql, &[]).await? {
            let statement: String = row.get(0);
            let Some(args) = intro::header_args(&statement) else {
                continue;
            };
            let signature = format!("{qualified}({})", intro::signature_args(args));
            let resolved: Option<i64> = c
                .client
                .query_one(
                    "SELECT pg_catalog.to_regprocedure($1)::OID::INT8",
                    &[&signature],
                )
                .await?
                .get(0);
            if resolved == Some(oid) {
                return Ok(statement);
            }
        }
        return Err(PluginError::invalid_params(format!(
            "could not resolve the selected overload of procedure '{name}'"
        )));
    }
    // The OID came from the catalog as an integer, so it is safe to inline;
    // the server would otherwise infer an `oid` parameter that `i64` cannot bind.
    let sql = format!("SELECT pg_get_functiondef({oid}::OID)::STRING");
    let row = c.client.query_one(&sql, &[]).await?;
    Ok(row.get(0))
}

pub async fn get_routine_definition(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let name = routine_name_param(params)?;
            let identity = identity_args_param(params);
            let c = ctx(params).await?;
            let (oid, kind) = find_routine(&c, name, identity).await?;
            Ok(Value::String(
                routine_statement(&c, name, oid, &kind).await?,
            ))
        }
        .await,
    )
}

/// Arguments of a `build_routine_call_sql` request: `{name, mode, value, is_raw}`.
fn call_args_param(params: &Value) -> Result<Vec<intro::CallArg>, PluginError> {
    let Some(args) = params.get("args").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    args.iter()
        .enumerate()
        .map(|(i, x)| {
            // A native number or boolean keeps its value; anything else
            // non-string is rejected instead of silently becoming NULL.
            let value = match x.get("value") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(v @ (Value::Number(_) | Value::Bool(_))) => Some(v.to_string()),
                Some(_) => {
                    return Err(PluginError::invalid_params(format!(
                        "routine argument {} value must be a string, number, boolean or null",
                        i + 1
                    )))
                }
            };
            Ok(intro::CallArg {
                mode: x
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("IN")
                    .to_string(),
                value,
                is_raw: x.get("is_raw").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

fn routine_kind_param(params: &Value) -> &'static str {
    let t = ["routine_type", "routineType"]
        .iter()
        .find_map(|k| params.get(*k).and_then(Value::as_str))
        .unwrap_or("FUNCTION");
    if t.eq_ignore_ascii_case("PROCEDURE") {
        "p"
    } else {
        "f"
    }
}

/// Text only: the host puts the statement in the editor, the user runs it.
pub async fn build_routine_call_sql(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let name = routine_name_param(params)?;
            let args = call_args_param(params)?;
            let requested_kind = routine_kind_param(params);
            let Some(identity) = identity_args_param(params) else {
                // Older hosts didn't send a signature. Keep their text-only behavior.
                let schema = schema_or_default(params)?;
                return Ok(Value::String(intro::call_routine_sql(
                    requested_kind,
                    &schema,
                    name,
                    &args,
                )));
            };
            let c = ctx(params).await?;
            let (oid, kind) = find_routine(&c, name, Some(identity)).await?;
            if kind != requested_kind {
                return Err(PluginError::invalid_params(
                    "selected routine has a different kind",
                ));
            }
            let rows = c
                .client
                .query(intro::ROUTINE_CALL_TYPES_SQL, &[&oid])
                .await?;
            let signature: Vec<_> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
            intro::typed_routine_call_sql(&kind, &c.schema, name, &args, &signature)
                .map(Value::String)
                .ok_or_else(|| {
                    PluginError::invalid_params(
                        "argument count does not match the selected routine",
                    )
                })
        }
        .await,
    )
}

/// Starting text for a new function or procedure. Procedures need v23.2.
pub async fn routine_create_template(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let kind = routine_kind_param(params);
            let conn = ConnectionParams::from_value(inner_params(params));
            let version = client::get_pool(&conn, PoolKind::Metadata)?
                .server_info()
                .map(|i| i.version);
            if let Some(v) = version {
                if kind == "p" && !v.supports_procedures() {
                    return Err(PluginError::invalid_params(
                        "Stored procedures need CockroachDB v23.2 or newer",
                    ));
                }
                if kind == "f" && !v.supports_udf() {
                    return Err(PluginError::invalid_params(
                        "User-defined functions need CockroachDB v22.2 or newer",
                    ));
                }
            }
            let schema = schema_or_default(params)?;
            Ok(Value::String(intro::routine_template(kind, &schema)))
        }
        .await,
    )
}

/// Drop one overload. The argument list comes from the routine's own `CREATE`
/// statement, because `DROP` rejects plain type names for `DECIMAL(10,2)` and
/// for enum types outside the search path. Never `CASCADE`.
pub async fn drop_routine(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let name = routine_name_param(params)?;
            let identity = identity_args_param(params);
            let c = ctx(params).await?;
            let (oid, kind) = find_routine(&c, name, identity).await?;
            let statement = routine_statement(&c, name, oid, &kind).await?;
            let args = intro::header_args(&statement).ok_or_else(|| {
                PluginError::invalid_params(format!(
                    "could not read the argument list of routine '{name}'"
                ))
            })?;
            let sql = intro::drop_routine_sql(&kind, &c.schema, name, &intro::signature_args(args));
            c.client.execute(&sql, &[]).await?;
            Ok(Value::Null)
        }
        .await,
    )
}

/// Every table of the schema with its columns and foreign keys, for the ER
/// diagram and the host's relationship detection.
pub async fn get_schema_snapshot(id: Value, params: &Value) -> Value {
    result_response(
        id,
        async {
            let c = ctx(params).await?;
            let tables = list_relations(&c, RelKind::Table).await?;
            let columns = fetch_columns(&c, TableFilter::All, &[], "").await?;
            let fks = fetch_fks(&c, TableFilter::All, &[], "").await?;
            let mut by_table: BTreeMap<String, (Vec<Value>, Vec<Value>)> = tables
                .into_iter()
                .map(|(name, _, _)| (name, (Vec::new(), Vec::new())))
                .collect();
            for r in &columns {
                if let Some(entry) = by_table.get_mut(&r.table) {
                    entry.0.push(intro::column_json(r));
                }
            }
            for r in &fks {
                if let Some(entry) = by_table.get_mut(&r.table) {
                    entry.1.push(intro::fk_json(r));
                }
            }
            Ok(Value::Array(
                by_table
                    .into_iter()
                    .map(|(name, (columns, foreign_keys))| {
                        json!({ "name": name, "columns": columns, "foreign_keys": foreign_keys })
                    })
                    .collect(),
            ))
        }
        .await,
    )
}

#[cfg(test)]
#[path = "metadata_tests.rs"]
mod tests;
