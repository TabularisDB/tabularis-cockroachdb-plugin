//! Live tests: drive the plugin binary over JSON-RPC against a real node.
//!
//! Set `COCKROACH_HOST` (and `COCKROACH_PORT` if not 26257) to run them; the
//! node is assumed to be started with `--insecure`. Without a host they skip,
//! and a skipped test is reported as passed, so CI sets `REQUIRE_LIVE_DB=1`,
//! which makes a missing host a failure instead of a silent skip.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

/// The node to test against, or `None` to skip. Panics when the host is
/// missing and `REQUIRE_LIVE_DB` is set. (Same rule as `src/testenv.rs`; an
/// integration test cannot import from the binary crate.)
fn live_node() -> Option<(String, u16)> {
    let host = std::env::var("COCKROACH_HOST")
        .ok()
        .filter(|h| !h.is_empty());
    let required = std::env::var("REQUIRE_LIVE_DB").is_ok_and(|v| !v.is_empty() && v != "0");
    match host {
        Some(host) => {
            let port = std::env::var("COCKROACH_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(26257);
            Some((host, port))
        }
        None if required => {
            panic!("REQUIRE_LIVE_DB is set but COCKROACH_HOST is not: refusing to skip a live test")
        }
        None => None,
    }
}

fn rpc(method: &str, params: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cockroachdb-plugin"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _ = child.wait();
    serde_json::from_str(&line).unwrap()
}

fn conn(ssl_mode: &str) -> Option<Value> {
    let (host, port) = live_node()?;
    Some(
        json!({"params": {"driver": "cockroachdb", "host": host, "port": port,
        "username": "root", "ssl_mode": ssl_mode}}),
    )
}

#[test]
fn test_connection_reports_version() {
    let Some(p) = conn("disable") else { return };
    let r = rpc("test_connection", p);
    assert_eq!(r["result"]["success"], true, "{r}");
    assert!(r["result"]["version"]
        .as_str()
        .unwrap()
        .starts_with("CockroachDB"));
}

#[test]
fn prefer_falls_back_on_insecure_cluster() {
    let Some(p) = conn("prefer") else { return };
    assert_eq!(rpc("test_connection", p)["result"]["success"], true);
}

#[test]
fn ping_succeeds() {
    let Some(p) = conn("disable") else { return };
    let r = rpc("ping", p);
    assert!(r.get("error").is_none(), "{r}");
}

#[test]
fn refused_connection_gives_readable_error() {
    let p = json!({"params": {"host": "127.0.0.1", "port": 1, "ssl_mode": "disable"}});
    let r = rpc("test_connection", p);
    assert!(
        r["error"]["message"].as_str().unwrap().contains("refused"),
        "{r}"
    );
}

// ---- Phase 2: introspection -------------------------------------------

use std::sync::Once;

const SCHEMA: &str = "live_introspection";

fn seed() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let (host, port) = live_node().expect("live node");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (client, conn) = tokio_postgres::Config::new()
                .host(&host)
                .port(port)
                .user("root")
                .dbname("defaultdb")
                .connect(tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(conn);
            // The previous run's functions and materialized views are dropped by
            // background jobs; until they finish, this batch can fail with `40001`
            // ("descriptor is undergoing another schema change"). It starts with
            // `DROP ... IF EXISTS`, so the whole batch is safe to run again.
            exec_retry(
                &client,
                &format!(
                    "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
                     CREATE SCHEMA {SCHEMA};
                     CREATE TYPE {SCHEMA}.mood AS ENUM ('sad','ok');
                     CREATE TABLE {SCHEMA}.users (id SERIAL PRIMARY KEY, email STRING NOT NULL,
                        name VARCHAR(50), price DECIMAL(10,2), m {SCHEMA}.mood,
                        INDEX idx_name (name) STORING (price), UNIQUE INDEX idx_email (email));
                     COMMENT ON TABLE {SCHEMA}.users IS 'User accounts';
                     COMMENT ON COLUMN {SCHEMA}.users.email IS 'login email';
                     CREATE TABLE {SCHEMA}.pair (a INT, b INT, PRIMARY KEY (a, b));
                     CREATE TABLE {SCHEMA}.nopk (a INT, b INT, INDEX idx_name (a));
                     CREATE TABLE {SCHEMA}.child (id INT PRIMARY KEY, a INT, b INT,
                        FOREIGN KEY (a, b) REFERENCES {SCHEMA}.pair (a, b) ON DELETE CASCADE);
                     CREATE VIEW {SCHEMA}.v_users AS SELECT id, email FROM {SCHEMA}.users;"
                ),
            )
            .await;
            // Materialized views start an async backfill job per statement;
            // bundling them into the batch above makes its implicit
            // transaction flaky with `40001: descriptor is undergoing
            // another schema change`. Run them one by one, with a retry.
            for stmt in [
                format!("CREATE FUNCTION {SCHEMA}.fn_add(x INT, y INT) RETURNS INT LANGUAGE SQL AS $$ SELECT x + y $$"),
                format!("CREATE FUNCTION {SCHEMA}.fn_add(x FLOAT, y FLOAT) RETURNS FLOAT LANGUAGE SQL AS $$ SELECT x + y $$"),
                format!("CREATE FUNCTION {SCHEMA}.fn_inout(IN a INT, OUT b INT, INOUT c INT) LANGUAGE SQL AS $$ SELECT a, c $$"),
                format!("CREATE PROCEDURE {SCHEMA}.pr_touch(IN n INT) LANGUAGE SQL AS $$ SELECT n $$"),
                format!("CREATE MATERIALIZED VIEW {SCHEMA}.mv_users AS SELECT id, email FROM {SCHEMA}.users"),
                format!("CREATE MATERIALIZED VIEW {SCHEMA}.\"Mv Quoted\" AS SELECT 1 AS one"),
                format!("DROP SCHEMA IF EXISTS {SCHEMA}_mv2 CASCADE"),
                format!("CREATE SCHEMA {SCHEMA}_mv2"),
                format!("CREATE MATERIALIZED VIEW {SCHEMA}_mv2.mv_other AS SELECT 2 AS two"),
            ] {
                exec_retry(&client, &stmt).await;
            }
        });
    });
}

/// Run one statement, retrying serialization failures (`40001`) that a
/// still-running async schema-change job can cause right after `seed`'s DDL.
async fn exec_retry(client: &tokio_postgres::Client, stmt: &str) {
    for _ in 0..40 {
        match client.batch_execute(stmt).await {
            Ok(()) => return,
            Err(e) if e.code().map(|c| c.code()) == Some("40001") => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(e) => panic!("{stmt}: {e}"),
        }
    }
    panic!("{stmt}: still failing with 40001 after 40 attempts");
}

fn call(method: &str, extra: Value) -> Option<Value> {
    let mut p = conn("disable")?;
    p["params"]["database"] = json!("defaultdb");
    p["schema"] = json!(SCHEMA);
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    seed();
    let r = rpc(method, p);
    assert!(r.get("error").is_none(), "{method}: {r}");
    Some(r["result"].clone())
}

fn names(v: &Value, key: &str) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x[key].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn lists_databases_and_hides_system() {
    let Some(r) = call("get_databases", json!({})) else {
        return;
    };
    let dbs: Vec<_> = r
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap())
        .collect();
    assert!(dbs.contains(&"defaultdb") && dbs.contains(&"postgres"));
    assert!(!dbs.contains(&"system"));
}

#[test]
fn lists_schemas_without_system_schemas() {
    let Some(r) = call("get_schemas", json!({})) else {
        return;
    };
    let s: Vec<_> = r
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap())
        .collect();
    assert!(s.contains(&"public") && s.contains(&SCHEMA));
    assert!(
        !s.contains(&"crdb_internal")
            && !s.contains(&"pg_catalog")
            && !s.contains(&"information_schema")
    );
}

#[test]
fn tables_use_requested_schema_and_real_comments_only() {
    let Some(r) = call("get_tables", json!({})) else {
        return;
    };
    let tables = r.as_array().unwrap();
    assert_eq!(names(&r, "name"), ["child", "nopk", "pair", "users"]);
    let comment = |n: &str| tables.iter().find(|t| t["name"] == n).unwrap()["comment"].clone();
    assert_eq!(comment("users"), "User accounts");
    // pg_description also holds built-in function comments with colliding OIDs.
    assert!(comment("child").is_null() && comment("pair").is_null());
    assert!(tables.iter().all(|t| t["schema"] == SCHEMA));
}

#[test]
fn index_expression_flags_follow_definitions_not_internal_name_prefixes() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_expression_lookalike";
    fresh_table(&mut p, table, "id INT PRIMARY KEY, crdb_internal_idx_expr_user STRING, INDEX plain_idx(crdb_internal_idx_expr_user), INDEX expr_idx(lower(crdb_internal_idx_expr_user))");
    let r = p.call("get_indexes", json!({"table":table}));
    let indexes = r["result"].as_array().unwrap();
    let key = |name| indexes.iter().find(|idx| idx["name"] == name).unwrap();
    assert_eq!(key("plain_idx")["is_expression"], false);
    assert_eq!(
        key("plain_idx")["column_name"],
        "crdb_internal_idx_expr_user"
    );
    assert_eq!(key("expr_idx")["is_expression"], true);
    assert_eq!(
        key("expr_idx")["column_name"],
        "(lower(crdb_internal_idx_expr_user))"
    );
}

#[test]
fn primary_keys_do_not_leak_across_tables() {
    let pk = |t: &str, col: &str| {
        let r = call("get_columns", json!({"table": t})).unwrap();
        r.as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == col)
            .unwrap()["is_pk"]
            .clone()
    };
    if conn("disable").is_none() {
        return;
    }
    // `pair` has PRIMARY KEY (a, b); `nopk` has same-named, non-key columns.
    assert_eq!(pk("pair", "a"), true);
    assert_eq!(pk("nopk", "a"), false);
    assert_eq!(pk("nopk", "b"), false);
}

#[test]
fn columns_report_types_comments_and_hide_rowid() {
    let Some(r) = call("get_columns", json!({"table": "users"})) else {
        return;
    };
    let cols = r.as_array().unwrap();
    let col = |n: &str| cols.iter().find(|c| c["name"] == n).unwrap().clone();
    assert_eq!(col("id")["data_type"], "INT8");
    assert_eq!(col("id")["is_auto_increment"], true);
    assert_eq!(col("name")["data_type"], "VARCHAR");
    assert_eq!(col("name")["character_maximum_length"], 50);
    assert_eq!(col("price")["numeric_precision"], 10);
    assert_eq!(col("email")["comment"], "login email");
    assert_eq!(col("m")["data_type"], "ENUM(mood)");
    let nopk = call("get_columns", json!({"table": "nopk"})).unwrap();
    assert_eq!(names(&nopk, "name"), ["a", "b"]);
}

#[test]
fn column_metadata_can_recreate_vector_and_spatial_constraints() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_type_modifiers",
        "id INT PRIMARY KEY, v VECTOR(3), g GEOMETRY(POINT,4326)",
    );
    let columns = p.call(
        "get_columns",
        json!({"schema":"public", "table":"live_type_modifiers"}),
    );
    assert_eq!(columns["result"][1]["data_type"], "VECTOR(3)", "{columns}");
    assert_eq!(
        columns["result"][2]["data_type"], "GEOMETRY(POINT,4326)",
        "{columns}"
    );
    p.query("DROP TABLE IF EXISTS live_type_modifiers_copy");
    let ddl = p.call("get_create_table_sql", json!({"schema":"public","table_name":"live_type_modifiers_copy","columns":columns["result"]}));
    for sql in ddl["result"].as_array().expect("generated SQL") {
        let r = p.query(sql.as_str().unwrap());
        assert!(r.get("error").is_none(), "{r}");
    }
    let r = p.query("INSERT INTO live_type_modifiers_copy (id, v) VALUES (1, '[1,2]'::VECTOR)");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("expected 3 dimensions"),
        "{r}"
    );
}

#[test]
fn composite_foreign_key_pairs_columns_by_position() {
    let Some(r) = call("get_foreign_keys", json!({"table": "child"})) else {
        return;
    };
    let fk = r.as_array().unwrap();
    assert_eq!(fk.len(), 2);
    assert_eq!(
        (fk[0]["column_name"].as_str(), fk[0]["ref_column"].as_str()),
        (Some("a"), Some("a"))
    );
    assert_eq!(
        (fk[1]["column_name"].as_str(), fk[1]["ref_column"].as_str()),
        (Some("b"), Some("b"))
    );
    assert_eq!(fk[0]["name"], fk[1]["name"]);
    assert_eq!(
        (fk[0]["seq_in_fk"].as_i64(), fk[1]["seq_in_fk"].as_i64()),
        (Some(1), Some(2))
    );
    assert_eq!(fk[0]["on_delete"], "CASCADE");
    assert_eq!(fk[0]["ref_table"], "pair");
}

#[test]
fn indexes_have_one_entry_per_key_column_in_the_host_shape() {
    let Some(r) = call("get_indexes", json!({"table": "users"})) else {
        return;
    };
    let entries = r.as_array().unwrap();
    for e in entries {
        // Fields the host requires; a missing one blanks the whole table.
        assert!(e["name"].is_string() && e["column_name"].is_string());
        assert!(e["is_unique"].is_boolean() && e["is_primary"].is_boolean());
        assert!(e["seq_in_index"].is_i64());
    }
    let of = |n: &str| -> Vec<&Value> { entries.iter().filter(|e| e["name"] == n).collect() };
    assert_eq!(of("users_pkey")[0]["is_primary"], true);
    assert_eq!(of("users_pkey")[0]["column_name"], "id");
    // STORING columns are not key columns.
    assert_eq!(of("idx_name").len(), 1);
    assert_eq!(of("idx_name")[0]["column_name"], "name");
    assert_eq!(of("idx_email")[0]["is_unique"], true);
    assert_eq!(of("idx_email")[0]["is_primary"], false);
    // Same index name on another table is independent.
    let other = call("get_indexes", json!({"table": "nopk"})).unwrap();
    let n = other
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "idx_name")
        .unwrap();
    assert_eq!(n["column_name"], "a");
}

#[test]
fn index_metadata_keeps_explicit_columns_that_look_like_shard_keys() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_shard_lookalike", "id INT PRIMARY KEY, email STRING, crdb_internal_email_shard_note STRING, INDEX manual_idx (crdb_internal_email_shard_note), INDEX hashed_idx (email) USING HASH");
    let r = p.call(
        "get_indexes",
        json!({"table":"live_shard_lookalike", "schema":"public"}),
    );
    let rows = r["result"].as_array().expect("index entries");
    for (index, column) in [
        ("manual_idx", "crdb_internal_email_shard_note"),
        ("hashed_idx", "email"),
    ] {
        let matches: Vec<_> = rows.iter().filter(|row| row["name"] == index).collect();
        assert_eq!(matches.len(), 1, "{r}");
        assert_eq!(matches[0]["column_name"], column, "{r}");
        assert_eq!(matches[0]["seq_in_index"], 1, "{r}");
    }
}

#[test]
fn batch_methods_key_results_by_table() {
    let Some(cols) = call("get_all_columns_batch", json!({"tables": ["pair", "nopk"]})) else {
        return;
    };
    assert_eq!(cols["pair"].as_array().unwrap().len(), 2);
    assert_eq!(cols["nopk"][0]["is_pk"], false);
    let fks = call(
        "get_all_foreign_keys_batch",
        json!({"tables": ["child", "pair"]}),
    )
    .unwrap();
    assert_eq!(fks["child"].as_array().unwrap().len(), 2);
    assert_eq!(fks["pair"].as_array().unwrap().len(), 0);
}

#[test]
fn views_and_ddl() {
    let Some(v) = call("get_views", json!({})) else {
        return;
    };
    assert_eq!(names(&v, "name"), ["v_users"]);
    let def = call("get_view_definition", json!({"view": "v_users"})).unwrap();
    assert!(def.as_str().unwrap().to_uppercase().starts_with("SELECT"));
    let cols = call("get_view_columns", json!({"view": "v_users"})).unwrap();
    assert_eq!(names(&cols, "name"), ["id", "email"]);
    let ddl = call("get_table_ddl", json!({"table": "users"})).unwrap();
    assert!(ddl.as_str().unwrap().contains("CREATE TABLE"));
}

#[test]
fn materialized_views_are_listed_with_columns_and_definition() {
    let Some(v) = call("get_materialized_views", json!({})) else {
        return;
    };
    let mut listed = names(&v, "name");
    listed.sort();
    // Only this schema's materialized views: not plain views, not tables,
    // and not {SCHEMA}_mv2.mv_other.
    assert_eq!(listed, ["Mv Quoted", "mv_users"]);
    assert_eq!(v[0]["schema"], SCHEMA);

    // Plain views do not leak into the materialized list or vice versa.
    let plain = call("get_views", json!({})).unwrap();
    assert_eq!(names(&plain, "name"), ["v_users"]);

    // Schema isolation: the sibling schema sees only its own view.
    let other = call(
        "get_materialized_views",
        json!({"schema": format!("{SCHEMA}_mv2")}),
    )
    .unwrap();
    assert_eq!(names(&other, "name"), ["mv_other"]);

    let cols = call(
        "get_materialized_view_columns",
        json!({"view_name": "mv_users"}),
    )
    .unwrap();
    assert_eq!(names(&cols, "name"), ["id", "email"]);

    let def = call(
        "get_materialized_view_definition",
        json!({"view_name": "mv_users"}),
    )
    .unwrap();
    assert!(
        def.as_str().unwrap().contains("CREATE MATERIALIZED VIEW"),
        "{def}"
    );

    // Quoted identifiers work end to end.
    let qcols = call(
        "get_materialized_view_columns",
        json!({"view_name": "Mv Quoted"}),
    )
    .unwrap();
    assert_eq!(names(&qcols, "name"), ["one"]);
    let qdef = call(
        "get_materialized_view_definition",
        json!({"view_name": "Mv Quoted"}),
    )
    .unwrap();
    assert!(qdef.as_str().unwrap().contains("Mv Quoted"), "{qdef}");
    let refreshed = call(
        "refresh_materialized_view",
        json!({"view_name": "Mv Quoted"}),
    )
    .unwrap();
    assert!(refreshed.is_null());
}

#[test]
fn refresh_materialized_view_shows_new_rows() {
    if live_node().is_none() {
        return;
    }
    seed();
    // A private schema: adding tables to the shared fixture schema would
    // race the other introspection tests.
    const MVR: &str = "live_introspection_mvr";
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (host, port) = live_node().unwrap();
    let client = rt.block_on(async {
        let (client, conn) = tokio_postgres::Config::new()
            .host(&host)
            .port(port)
            .user("root")
            .dbname("defaultdb")
            .connect(tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        // One statement at a time: in a single batch the materialized
        // view's backfill would run after the whole implicit transaction,
        // capturing the second row too.
        for stmt in [
            format!("DROP SCHEMA IF EXISTS {MVR} CASCADE"),
            format!("CREATE SCHEMA {MVR}"),
            format!("CREATE TABLE {MVR}.fresh_src (id INT PRIMARY KEY)"),
            format!("INSERT INTO {MVR}.fresh_src VALUES (1)"),
            format!("CREATE MATERIALIZED VIEW {MVR}.mv_fresh AS SELECT id FROM {MVR}.fresh_src"),
            format!("INSERT INTO {MVR}.fresh_src VALUES (2)"),
        ] {
            exec_retry(&client, &stmt).await;
        }
        client
    });
    let count = |client: &tokio_postgres::Client| -> i64 {
        rt.block_on(async {
            client
                .query_one(&format!("SELECT count(*) FROM {MVR}.mv_fresh"), &[])
                .await
                .unwrap()
                .get(0)
        })
    };
    assert_eq!(
        count(&client),
        1,
        "materialized data is stale before refresh"
    );
    let r = call(
        "refresh_materialized_view",
        json!({"view_name": "mv_fresh", "schema": MVR}),
    )
    .unwrap();
    assert!(r.is_null());
    assert_eq!(count(&client), 2, "refresh picks up the new source row");
}

#[test]
fn refresh_of_a_missing_materialized_view_surfaces_the_error() {
    let Some(mut p) = conn("disable") else { return };
    seed();
    p["params"]["database"] = json!("defaultdb");
    p["schema"] = json!(SCHEMA);
    p["view_name"] = json!("mv_missing");
    let r = rpc("refresh_materialized_view", p);
    let msg = r["error"]["message"].as_str().unwrap();
    assert!(msg.contains("does not exist"), "{r}");
}

// ---- Phase 3: query execution ------------------------------------------
//
// These talk to ONE long-lived plugin process, because pinned sessions and
// cancellation live inside it.

use std::process::{Child, ChildStdin};
use std::sync::mpsc;

struct Plugin {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    next_id: u64,
}

impl Plugin {
    fn start() -> Option<Self> {
        Self::start_with(json!({}))
    }

    /// Start with `initialize` settings (e.g. `{"poolMaxSize": 1}`).
    fn start_with(settings: Value) -> Option<Self> {
        let mut p = Self::spawn()?;
        let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"settings": settings}});
        writeln!(p.stdin, "{init}").unwrap();
        assert_eq!(p.recv(10).expect("initialize reply")["id"], 0);
        Some(p)
    }

    fn spawn() -> Option<Self> {
        live_node()?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_cockroachdb-plugin"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Some(Self {
            child,
            stdin,
            lines,
            next_id: 1,
        })
    }

    fn conn(&self) -> Value {
        let mut p = conn("disable").unwrap();
        p["params"]["database"] = json!("defaultdb");
        p
    }

    /// Send a request without waiting; returns its id.
    fn send(&mut self, method: &str, extra: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_with_id(json!(id), method, extra);
        id
    }

    fn send_with_id(&mut self, id: Value, method: &str, extra: Value) {
        let mut params = self.conn();
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{req}").unwrap();
    }

    fn recv(&self, secs: u64) -> Option<Value> {
        self.lines
            .recv_timeout(Duration::from_secs(secs))
            .ok()
            .map(|l| serde_json::from_str(&l).unwrap())
    }

    fn call(&mut self, method: &str, extra: Value) -> Value {
        let id = self.send(method, extra);
        let r = self.recv(20).expect("no response");
        assert_eq!(r["id"], id, "{r}");
        r
    }

    fn query(&mut self, sql: &str) -> Value {
        self.call("execute_query", json!({"query": sql}))
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[test]
fn query_decodes_values_and_keeps_big_ints_exact() {
    let Some(mut p) = Plugin::start() else { return };
    let r = p.query("SELECT 1152921504606846977::INT8 AS big, 42::INT8 AS small, 1.50::DECIMAL AS d, 'x' AS s, NULL::INT8 AS n");
    let res = &r["result"];
    assert_eq!(res["columns"], json!(["big", "small", "d", "s", "n"]));
    assert_eq!(
        res["rows"][0],
        json!(["1152921504606846977", 42, "1.50", "x", null])
    );
    assert_eq!(res["affected_rows"], 0);
}

#[test]
fn exact_jsonb_numbers_and_tsquery_weights_survive_query_results() {
    let Some(mut p) = Plugin::start() else { return };
    let literal = r#"{"large":123456789012345678901,"nested":[0.123456789012345678901]}"#;
    let query = format!(
        "SELECT '{literal}'::JSONB, 'foo:*AB | bar:D'::TSQUERY, 'foo:*AB | bar:D'::TSQUERY::STRING"
    );
    let r = p.query(&query);
    let row = &r["result"]["rows"][0];
    assert_eq!(row[0].to_string(), literal, "{r}");
    assert_eq!(row[1], row[2], "{r}");
    assert!(
        row[1].as_str().is_some_and(|query| query.contains("*AB")),
        "{r}"
    );
}

#[test]
fn pagination_preserves_a_parenthesized_limit_and_offset() {
    let Some(mut p) = Plugin::start() else { return };
    for query in [
        "(SELECT generate_series(1,8) AS n ORDER BY n LIMIT 4 OFFSET 1)",
        "((SELECT generate_series(1,8) AS n ORDER BY n LIMIT 4 OFFSET 1))",
        "WITH c AS (SELECT generate_series(1,8) AS n) (SELECT n FROM c ORDER BY n LIMIT 4 OFFSET 1)",
        "WITH c AS (SELECT generate_series(1,8) AS n) ((SELECT n FROM c ORDER BY n LIMIT 4 OFFSET 1))",
    ] {
        for (page, rows, more) in [(1, json!([[2], [3]]), true), (2, json!([[4], [5]]), false)] {
            let r = p.call(
                "execute_query",
                json!({"query":query, "limit":2, "page":page}),
            );
            assert_eq!(r["result"]["rows"], rows, "{r}");
            assert_eq!(r["result"]["pagination"]["has_more"], more, "{r}");
        }
    }
}

#[test]
fn pagination_handles_escaped_byte_literals() {
    let Some(mut p) = Plugin::start() else { return };
    let mut replies = Vec::new();
    for literal in [r"b'a\'b'", r"b'\x61\x27\x62'"] {
        let query = format!("SELECT {literal}, i FROM generate_series(1, 4) AS g(i) ORDER BY i");
        let r = p.call(
            "execute_query",
            json!({"query": query, "limit": 2, "page": 2}),
        );
        assert_eq!(r["result"]["rows"][0][1], 3, "{r}");
        assert_eq!(r["result"]["rows"][1][1], 4, "{r}");
        assert_eq!(r["result"]["pagination"]["page"], 2, "{r}");
        replies.push(r["result"]["rows"].clone());
    }
    assert_eq!(replies[0], replies[1]);
}

#[test]
fn pagination_ignores_leading_empty_statements() {
    let Some(mut p) = Plugin::start() else { return };
    for prefix in ["", ";", " ; ; ", "-- before\n; /* between */ ; "] {
        let query = format!("{prefix}SELECT i FROM generate_series(1, 4) AS g(i) ORDER BY i");
        let r = p.call(
            "execute_query",
            json!({"query": query, "limit": 2, "page": 2}),
        );
        assert_eq!(r["result"]["rows"], json!([[3], [4]]), "{r}");
        assert_eq!(r["result"]["pagination"]["page"], 2, "{r}");
    }
}

#[test]
fn pagination_fetches_one_extra_row_to_report_has_more() {
    let Some(mut p) = Plugin::start() else { return };
    let page = |p: &mut Plugin, n: u64| {
        p.call("execute_query", json!({"query": "SELECT generate_series(1, 25) AS n ORDER BY 1", "limit": 10, "page": n}))["result"].clone()
    };
    let first = page(&mut p, 1);
    assert_eq!(first["rows"].as_array().unwrap().len(), 10);
    assert_eq!(first["pagination"]["has_more"], true);
    assert_eq!(first["truncated"], true);
    assert_eq!(first["rows"][0], json!([1]));
    let last = page(&mut p, 3);
    assert_eq!(last["rows"].as_array().unwrap().len(), 5);
    assert_eq!(last["pagination"]["has_more"], false);
    assert_eq!(last["rows"][0], json!([21]));
    // A user LIMIT caps the total across pages.
    let r = p.call("execute_query", json!({"query": "SELECT generate_series(1, 25) AS n ORDER BY 1 LIMIT 12", "limit": 10, "page": 2}));
    assert_eq!(r["result"]["rows"].as_array().unwrap().len(), 2);
}

#[test]
fn statements_that_reject_limit_are_capped_client_side() {
    let Some(mut p) = Plugin::start() else { return };
    let r = p.call("execute_query", json!({"query": "SHOW TABLES", "limit": 5}));
    assert!(r.get("error").is_none(), "{r}");
    assert!(r["result"]["pagination"].is_null());
}

#[test]
fn dml_reports_affected_rows_and_returning_rows() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_q1");
    p.query("CREATE TABLE live_q1 (id INT8 PRIMARY KEY, v STRING)");
    let ins = p.query("INSERT INTO live_q1 VALUES (1,'a'),(2,'b'),(3,'c')");
    assert_eq!(ins["result"]["affected_rows"], 3, "{ins}");
    let upd = p.query("UPDATE live_q1 SET v = 'z' WHERE id < 3");
    assert_eq!(upd["result"]["affected_rows"], 2);
    // Every write verb with RETURNING reports the rows it changed, with and
    // without a display limit: the limit caps returned rows, not the count.
    let ret = p.query("INSERT INTO live_q1 VALUES (4,'d') RETURNING id, v");
    assert_eq!(ret["result"]["rows"], json!([[4, "d"]]), "{ret}");
    assert_eq!(ret["result"]["affected_rows"], 1, "{ret}");
    let capped = p.call(
        "execute_query",
        json!({"query": "INSERT INTO live_q1 VALUES (5,'e'),(6,'f'),(7,'g') RETURNING id", "limit": 1}),
    );
    assert_eq!(capped["result"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(capped["result"]["truncated"], true, "{capped}");
    assert_eq!(capped["result"]["affected_rows"], 3, "{capped}");

    let ret = p.query("UPDATE live_q1 SET v = 'y' WHERE id <= 3 RETURNING id");
    assert_eq!(ret["result"]["rows"].as_array().unwrap().len(), 3, "{ret}");
    assert_eq!(ret["result"]["affected_rows"], 3, "{ret}");
    let capped = p.call(
        "execute_query",
        json!({"query": "UPDATE live_q1 SET v = 'y' RETURNING id", "limit": 1}),
    );
    assert_eq!(capped["result"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(capped["result"]["truncated"], true, "{capped}");
    assert_eq!(capped["result"]["affected_rows"], 7, "{capped}");

    // UPSERT counts both the row it updates and the row it inserts.
    let ret = p.query("UPSERT INTO live_q1 VALUES (1,'u1'),(8,'h') RETURNING id");
    assert_eq!(ret["result"]["rows"].as_array().unwrap().len(), 2, "{ret}");
    assert_eq!(ret["result"]["affected_rows"], 2, "{ret}");
    let capped = p.call(
        "execute_query",
        json!({"query": "UPSERT INTO live_q1 VALUES (2,'u2'),(3,'u3'),(9,'i') RETURNING id", "limit": 1}),
    );
    assert_eq!(capped["result"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(capped["result"]["truncated"], true, "{capped}");
    assert_eq!(capped["result"]["affected_rows"], 3, "{capped}");

    // A DELETE ... RETURNING that actually deletes rows, not only a
    // zero-match one (which would pass even if it always reported zero).
    let ret = p.query("DELETE FROM live_q1 WHERE id >= 8 RETURNING id");
    assert_eq!(ret["result"]["rows"].as_array().unwrap().len(), 2, "{ret}");
    assert_eq!(ret["result"]["affected_rows"], 2, "{ret}");
    let capped = p.call(
        "execute_query",
        json!({"query": "DELETE FROM live_q1 WHERE id >= 5 RETURNING id", "limit": 1}),
    );
    assert_eq!(capped["result"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(capped["result"]["truncated"], true, "{capped}");
    assert_eq!(capped["result"]["affected_rows"], 3, "{capped}");
    let none = p.query("DELETE FROM live_q1 WHERE id = 99 RETURNING id");
    assert_eq!(none["result"]["affected_rows"], 0, "{none}");
    let del = p.query("DELETE FROM live_q1");
    assert_eq!(del["result"]["affected_rows"], 4);
    p.query("DROP TABLE live_q1");
}

#[test]
fn errors_carry_sqlstate_and_message() {
    let Some(mut p) = Plugin::start() else { return };
    let r = p.query("SELECT 1/0");
    let msg = r["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("division by zero") && msg.contains("SQLSTATE 22012"),
        "{msg}"
    );
    let r = p.query("SELECT * FROM table_that_does_not_exist");
    assert!(r["error"]["message"]
        .as_str()
        .unwrap()
        .contains("SQLSTATE 42P01"));
}

#[test]
fn narrow_auto_increment_columns_keep_their_width() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_narrow_serial");
    let cols = json!([
        {"name":"a","data_type":"INT4","is_pk":true,"is_auto_increment":true},
        {"name":"b","data_type":"INT2","is_auto_increment":true},
        {"name":"c","data_type":"INT8","is_auto_increment":true},
    ]);
    let r = p.call(
        "get_create_table_sql",
        json!({"table":"live_narrow_serial","columns":cols}),
    );
    for sql in r["result"].as_array().unwrap_or_else(|| panic!("{r}")) {
        let e = p.query(sql.as_str().unwrap());
        assert!(e.get("error").is_none(), "{e}");
    }
    let r = p.call("get_add_column_sql", json!({"table":"live_narrow_serial","column":{"name":"d","data_type":"INT4","is_auto_increment":true}}));
    for sql in r["result"].as_array().unwrap_or_else(|| panic!("{r}")) {
        let e = p.query(sql.as_str().unwrap());
        assert!(e.get("error").is_none(), "{e}");
    }
    let rows = rows_of(&mut p, "SELECT column_name, crdb_sql_type FROM information_schema.columns WHERE table_name = 'live_narrow_serial' AND column_name IN ('a','b','c','d') ORDER BY 1");
    assert_eq!(
        rows,
        [
            json!(["a", "INT4"]),
            json!(["b", "INT2"]),
            json!(["c", "INT8"]),
            json!(["d", "INT4"])
        ]
    );
    p.query("DROP TABLE live_narrow_serial");
}

#[test]
fn metadata_recreation_keeps_length_precision_and_scale() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_mod_src",
        "id INT PRIMARY KEY, a VARCHAR(3), b DECIMAL(5,2), c STRING(4)[]",
    );
    let cols = p.call("get_columns", json!({"table":"live_mod_src"}));
    let r = p.call(
        "get_create_table_sql",
        json!({"table":"live_mod_copy","columns":cols["result"]}),
    );
    p.query("DROP TABLE IF EXISTS live_mod_copy");
    for sql in r["result"].as_array().unwrap_or_else(|| panic!("{r}")) {
        let e = p.query(sql.as_str().unwrap());
        assert!(e.get("error").is_none(), "{e}");
    }
    let rows = rows_of(&mut p, "SELECT column_name, crdb_sql_type FROM information_schema.columns WHERE table_name = 'live_mod_copy' AND column_name IN ('a','b','c') ORDER BY 1");
    assert_eq!(
        rows,
        [
            json!(["a", "VARCHAR(3)"]),
            json!(["b", "DECIMAL(5,2)"]),
            json!(["c", "STRING(4)[]"])
        ]
    );
    p.query("DROP TABLE live_mod_copy");
    p.query("DROP TABLE live_mod_src");
}

#[test]
fn metadata_recreation_keeps_computed_columns() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_gen_src",
        "id INT PRIMARY KEY, a INT, b INT AS (a * 2) STORED, c INT AS (a * 3) VIRTUAL",
    );
    let cols = p.call("get_columns", json!({"table":"live_gen_src"}));
    let r = p.call(
        "get_create_table_sql",
        json!({"table":"live_gen_copy","columns":cols["result"]}),
    );
    p.query("DROP TABLE IF EXISTS live_gen_copy");
    for sql in r["result"].as_array().unwrap_or_else(|| panic!("{r}")) {
        let e = p.query(sql.as_str().unwrap());
        assert!(e.get("error").is_none(), "{e}");
    }
    let rows = rows_of(&mut p, "SELECT attname, attgenerated FROM pg_attribute WHERE attrelid = 'live_gen_copy'::REGCLASS AND attname IN ('b','c') ORDER BY 1");
    assert_eq!(rows, [json!(["b", "s"]), json!(["c", "v"])]);
    p.query("DROP TABLE live_gen_copy");
    p.query("DROP TABLE live_gen_src");
}

#[test]
fn metadata_recreation_keeps_composite_key_order() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_ck_copy");
    fresh_table(&mut p, "live_ck_src", "a INT, b INT, PRIMARY KEY (b, a)");
    let cols = p.call("get_columns", json!({"table":"live_ck_src"}));
    let r = p.call(
        "get_create_table_sql",
        json!({"table":"live_ck_copy","columns":cols["result"]}),
    );
    for sql in r["result"].as_array().unwrap_or_else(|| panic!("{r}")) {
        let e = p.query(sql.as_str().unwrap());
        assert!(e.get("error").is_none(), "{e}");
    }
    let r = p.query("SELECT create_statement FROM [SHOW CREATE TABLE live_ck_copy]");
    let ddl = r["result"]["rows"][0][0].as_str().unwrap().to_string();
    assert!(ddl.contains("PRIMARY KEY (b ASC, a ASC)"), "{ddl}");
    assert!(
        ddl.find("a INT8").unwrap() < ddl.find("b INT8").unwrap(),
        "{ddl}"
    );
    p.query("DROP TABLE live_ck_copy");
    p.query("DROP TABLE live_ck_src");
}

#[test]
fn batch_runs_in_order_and_reports_each_statement() {
    let Some(mut p) = Plugin::start() else { return };
    let r = p.call(
        "execute_query_batch",
        json!({"queries": ["SELECT 1", "SELECT 1/0", "SELECT 3"]}),
    );
    let results = r["result"]
        .as_array()
        .expect("bare array without a session_id");
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["result"]["rows"], json!([[1]]));
    assert!(
        results[1]["result"].is_null() && results[1]["error"].as_str().unwrap().contains("22012")
    );
    assert_eq!(
        results[2]["result"]["rows"],
        json!([[3]]),
        "later statements still run"
    );
    assert!(results[0]["execution_time_ms"].is_number());
}

#[test]
fn malformed_batch_executes_no_statements() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_bad_batch", "id INT PRIMARY KEY");
    for invalid in [Value::Null, json!(false), json!(42), json!({}), json!([])] {
        let r = p.call("execute_query_batch", json!({
            "queries": ["INSERT INTO live_bad_batch VALUES (1)", invalid, "INSERT INTO live_bad_batch VALUES (2)"]
        }));
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert!(r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("queries[1]"));
        assert!(r.get("result").is_none());
    }
    assert_eq!(
        rows_of(&mut p, "SELECT count(*) FROM live_bad_batch"),
        [json!([0])]
    );
    p.query("DROP TABLE live_bad_batch");
}

#[test]
fn explicit_transaction_in_one_batch_commits_together() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_q2");
    p.query("CREATE TABLE live_q2 (id INT8 PRIMARY KEY)");
    let r = p.call("execute_query_batch", json!({"queries": ["BEGIN", "INSERT INTO live_q2 VALUES (1)", "COMMIT"], "session_id": "t-batch"}));
    assert_eq!(r["result"]["in_transaction"], false, "{r}");
    let c = p.query("SELECT count(*) FROM live_q2");
    assert_eq!(c["result"]["rows"], json!([[1]]));
    p.query("DROP TABLE live_q2");
}

#[test]
fn session_keeps_a_transaction_open_across_runs() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_q3");
    p.query("CREATE TABLE live_q3 (id INT8 PRIMARY KEY)");
    let q = |p: &mut Plugin, sql: &str, sid: Option<&str>| match sid {
        Some(s) => p.call("execute_query", json!({"query": sql, "session_id": s})),
        None => p.query(sql),
    };

    let begin = q(&mut p, "BEGIN", Some("tab-1"));
    assert_eq!(begin["result"]["in_transaction"], true, "{begin}");
    q(&mut p, "INSERT INTO live_q3 VALUES (1)", Some("tab-1"));
    // The same tab sees its own uncommitted row on a later run: only possible
    // because the connection stayed pinned. (A second connection reading the
    // table would block on the open write, so it is not asserted here.)
    let own = q(&mut p, "SELECT count(*) FROM live_q3", Some("tab-1"));
    assert_eq!(own["result"]["result"]["rows"], json!([[1]]), "{own}");
    assert_eq!(own["result"]["in_transaction"], true);

    let commit = q(&mut p, "COMMIT", Some("tab-1"));
    assert_eq!(commit["result"]["in_transaction"], false);
    let after = q(&mut p, "SELECT count(*) FROM live_q3", None);
    assert_eq!(after["result"]["rows"], json!([[1]]));
    p.query("DROP TABLE live_q3");
}

#[test]
fn a_failed_statement_leaves_the_transaction_aborted_until_rollback() {
    let Some(mut p) = Plugin::start() else { return };
    let q = |p: &mut Plugin, sql: &str| {
        p.call(
            "execute_query",
            json!({"query": sql, "session_id": "tab-err"}),
        )
    };
    assert_eq!(q(&mut p, "BEGIN")["result"]["in_transaction"], true);
    let bad = q(&mut p, "SELECT 1/0");
    assert!(
        bad["result"]["error"].as_str().unwrap().contains("22012"),
        "{bad}"
    );
    assert_eq!(
        bad["result"]["in_transaction"], true,
        "an aborted transaction is still open: {bad}"
    );
    // Not retried and not hidden: the next statement says the transaction is aborted.
    let next = q(&mut p, "SELECT 1");
    assert!(
        next["result"]["error"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("abort"),
        "{next}"
    );
    let rb = q(&mut p, "ROLLBACK");
    assert_eq!(rb["result"]["in_transaction"], false, "{rb}");
    assert_eq!(
        q(&mut p, "SELECT 1")["result"]["result"]["rows"],
        json!([[1]])
    );
}

#[test]
fn ping_reports_a_busy_pool_without_waiting_for_the_editor() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize":1})) else {
        return;
    };
    let r = p.call(
        "execute_query",
        json!({"query":"BEGIN", "session_id":"ping-test"}),
    );
    assert_eq!(r["result"]["in_transaction"], true, "{r}");
    let id = p.send("ping", json!({}));
    let r = p
        .recv(5)
        .expect("ping must answer before releasing the session");
    assert_eq!(r["id"], id);
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("pool is busy"),
        "{r}"
    );
    let r = p.call(
        "execute_query",
        json!({"query":"SELECT 1", "session_id":"ping-test"}),
    );
    assert_eq!(r["result"]["in_transaction"], true, "{r}");
    p.call("release_session", json!({"session_id":"ping-test"}));
    let r = p.call("ping", json!({}));
    assert!(r.get("error").is_none(), "{r}");
}

#[test]
fn release_session_rolls_back_and_frees_the_connection() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_q4");
    p.query("CREATE TABLE live_q4 (id INT8 PRIMARY KEY)");
    p.call(
        "execute_query",
        json!({"query": "BEGIN", "session_id": "tab-rel"}),
    );
    p.call(
        "execute_query",
        json!({"query": "INSERT INTO live_q4 VALUES (1)", "session_id": "tab-rel"}),
    );
    let rel = p.call("release_session", json!({"session_id": "tab-rel"}));
    assert_eq!(rel["result"]["released"], true);
    let c = p.query("SELECT count(*) FROM live_q4");
    assert_eq!(
        c["result"]["rows"],
        json!([[0]]),
        "released session must roll back"
    );
    let missing = p.call("release_session", json!({}));
    assert_eq!(missing["error"]["code"], -32602);
    p.query("DROP TABLE live_q4");
}

#[test]
fn release_session_drains_a_saturated_request_queue() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize":1})) else {
        return;
    };
    let begin = p.call(
        "execute_query",
        json!({"query":"BEGIN", "session_id":"saturated"}),
    );
    assert_eq!(begin["result"]["in_transaction"], true, "{begin}");

    // More than the 16 ordinary request permits, all waiting for the same connection.
    let mut waiting: std::collections::HashSet<_> = (0..32)
        .map(|_| p.send("execute_query", json!({"query":"SELECT 1"})))
        .collect();
    let ping = p.call("ping", json!({}));
    assert!(ping["error"]["message"]
        .as_str()
        .unwrap()
        .contains("pool is busy"));
    let release = p.send("release_session", json!({"session_id":"saturated"}));
    let mut released = false;
    for _ in 0..=waiting.len() {
        let r = p.recv(5).expect("release must unblock the queued queries");
        if r["id"] == release {
            assert_eq!(r["result"]["released"], true, "{r}");
            released = true;
        } else {
            assert!(waiting.remove(&r["id"].as_u64().unwrap()), "{r}");
            assert_eq!(r["result"]["rows"], json!([[1]]), "{r}");
        }
    }
    assert!(released && waiting.is_empty());
}

#[test]
fn priority_release_still_waits_for_the_active_session_statement() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize":1})) else {
        return;
    };
    let mut observer = Plugin::start().unwrap();
    let session = "active-release";
    let begin = p.call(
        "execute_query",
        json!({"query":"BEGIN", "session_id":session}),
    );
    assert_eq!(begin["result"]["in_transaction"], true, "{begin}");
    let sql = "SELECT pg_sleep(60) AS active_release_test";
    let active = p.send("execute_query", json!({"query":sql, "session_id":session}));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let r = observer.query(&format!(
            "SELECT count(*) FROM [SHOW CLUSTER STATEMENTS] WHERE query = '{sql}'"
        ));
        if r["result"]["rows"] == json!([[1]]) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{r}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let release = p.send("release_session", json!({"session_id":session}));
    assert!(
        p.recv(1).is_none(),
        "release must wait for the session lock"
    );
    writeln!(
        p.stdin,
        "{}",
        json!({"jsonrpc":"2.0", "method":"cancel", "params":{"id":active}})
    )
    .unwrap();
    let mut replies = [p.recv(5).unwrap(), p.recv(5).unwrap()];
    replies.sort_by_key(|r| r["id"].as_u64().unwrap());
    assert_eq!(replies[0]["id"], active);
    assert!(replies[0]["result"]["error"]
        .as_str()
        .unwrap()
        .contains("57014"));
    assert_eq!(replies[1]["id"], release);
    assert_eq!(replies[1]["result"]["released"], true);
}

#[test]
fn an_unpinned_run_never_leaves_a_transaction_for_the_next_borrower() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_q5");
    p.query("CREATE TABLE live_q5 (id INT8 PRIMARY KEY)");
    // No session_id: a transaction left open is rolled back.
    let r = p.call(
        "execute_query_batch",
        json!({"queries": ["BEGIN", "INSERT INTO live_q5 VALUES (1)"]}),
    );
    assert!(r["result"].is_array());
    let c = p.query("SELECT count(*) FROM live_q5");
    assert_eq!(c["result"]["rows"], json!([[0]]));
    p.query("DROP TABLE live_q5");
}

#[test]
fn schema_is_applied_per_run_and_reset_before_the_connection_is_reused() {
    let Some(mut p) = Plugin::start() else { return };
    seed();
    let r = p.call(
        "execute_query",
        json!({"query": "SELECT count(*) FROM users", "schema": SCHEMA}),
    );
    assert!(
        r.get("error").is_none(),
        "table resolved through the schema: {r}"
    );
    let path = p.query("SHOW search_path");
    assert!(
        !path["result"]["rows"][0][0]
            .as_str()
            .unwrap()
            .contains(SCHEMA),
        "{path}"
    );
    // A user SET does not leak either, and the application name survives the reset.
    p.query("SET application_name = 'leaky'");
    let app = p.query("SHOW application_name");
    assert_eq!(app["result"]["rows"], json!([["tabularis"]]), "{app}");
}

#[test]
fn cancel_stops_a_running_query_and_gets_no_reply_of_its_own() {
    let Some(mut p) = Plugin::start() else { return };
    let slow = p.send("execute_query", json!({"query": "SELECT pg_sleep(60)"}));
    std::thread::sleep(Duration::from_millis(700));

    // The reader keeps reading while the query runs: a ping is answered at once.
    let ping = p.send("ping", json!({}));
    let r = p.recv(5).expect("ping must not wait for the slow query");
    assert_eq!(r["id"], ping, "{r}");

    let started = std::time::Instant::now();
    writeln!(
        p.stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": slow}})
    )
    .unwrap();
    let r = p.recv(10).expect("cancelled query must answer");
    assert_eq!(r["id"], slow, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("cancel"),
        "{r}"
    );
    assert!(started.elapsed() < Duration::from_secs(8));

    // The notification itself produced no line: the next line is the next reply.
    let next = p.send("ping", json!({}));
    assert_eq!(p.recv(5).unwrap()["id"], next);
    // Cancelling an id that is not running is harmless.
    writeln!(
        p.stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": 99999}})
    )
    .unwrap();
    let again = p.send("ping", json!({}));
    assert_eq!(p.recv(5).unwrap()["id"], again);
}

#[test]
fn cancelling_a_batch_skips_later_writes() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_cancel_batch", "id INT PRIMARY KEY");
    let batch = p.send(
        "execute_query_batch",
        json!({"queries": [
            "SELECT pg_sleep(60)",
            "INSERT INTO live_cancel_batch VALUES (1)",
        ]}),
    );
    std::thread::sleep(Duration::from_millis(700));
    writeln!(
        p.stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": batch}})
    )
    .unwrap();
    let r = p.recv(15).expect("batch must answer");
    let results = r["result"].as_array().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(results.len(), 2, "{r}");
    assert!(
        results[0]["error"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("cancel"),
        "{r}"
    );
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("cancel"),
        "{r}"
    );
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(
        rows_of(&mut p, "SELECT count(*) FROM live_cancel_batch"),
        [json!([0])]
    );
    p.query("DROP TABLE live_cancel_batch");
}

#[test]
fn cancel_distinguishes_numeric_and_string_request_ids() {
    let Some(mut p) = Plugin::start() else { return };
    let numeric = p.send(
        "execute_query",
        json!({"query": "SELECT pg_sleep(60) AS cancel_id_numeric"}),
    );
    let text = json!(numeric.to_string());
    p.send_with_id(
        text.clone(),
        "execute_query",
        json!({"query": "SELECT pg_sleep(60) AS cancel_id_string"}),
    );

    // Wait for both statements to be running so a cancel cannot arrive
    // before its request has registered a handler.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let r = p.query(
            "SELECT count(*) FROM [SHOW CLUSTER STATEMENTS] \
             WHERE query IN ('SELECT pg_sleep(60) AS cancel_id_numeric', \
                             'SELECT pg_sleep(60) AS cancel_id_string')",
        );
        if r["result"]["rows"] == json!([[2]]) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{r}");
        std::thread::sleep(Duration::from_millis(50));
    }

    for id in [text, json!(numeric)] {
        let notification = json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": id}});
        writeln!(p.stdin, "{notification}").unwrap();
        let r = p.recv(10).expect("cancelled query must answer");
        assert_eq!(r["id"], id, "{r}");
        assert!(
            r["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("SQLSTATE 57014")),
            "{r}"
        );
    }
}

// ---- Regression: a host display limit must never change what a write does --

#[test]
fn a_cte_insert_writes_every_row_whatever_the_host_limit() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_cte1");
    p.query("CREATE TABLE live_cte1 (n INT8)");
    let insert =
        "WITH src AS (SELECT generate_series(1,5) AS n) INSERT INTO live_cte1 SELECT n FROM src";

    // The reported case: limit 2 used to become `LIMIT 3` on the INSERT's source.
    let r = p.call(
        "execute_query",
        json!({"query": insert, "limit": 2, "page": 1}),
    );
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["affected_rows"], 5, "{r}");
    let c = p.query("SELECT count(*) FROM live_cte1");
    assert_eq!(
        c["result"]["rows"],
        json!([[5]]),
        "a display limit must not truncate a write: {c}"
    );

    // And with no limit, as before.
    p.query("TRUNCATE live_cte1");
    let r = p.call("execute_query", json!({"query": insert}));
    assert_eq!(r["result"]["affected_rows"], 5);
    p.query("DROP TABLE live_cte1");
}

#[test]
fn cte_writes_with_returning_write_everything_and_only_trim_the_display() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_cte2");
    p.query("CREATE TABLE live_cte2 (n INT8)");
    let r = p.call(
        "execute_query",
        json!({"query": "WITH src AS (SELECT generate_series(1,5) AS n) INSERT INTO live_cte2 SELECT n FROM src RETURNING n", "limit": 2, "page": 1}),
    );
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(
        r["result"]["rows"].as_array().unwrap().len(),
        2,
        "display capped: {r}"
    );
    assert_eq!(r["result"]["truncated"], true);
    assert!(
        r["result"]["pagination"].is_null(),
        "no pagination on a write: {r}"
    );
    let c = p.query("SELECT count(*) FROM live_cte2");
    assert_eq!(
        c["result"]["rows"],
        json!([[5]]),
        "all rows were still written: {c}"
    );
    p.query("DROP TABLE live_cte2");
}

#[test]
fn cte_update_and_delete_touch_every_row_whatever_the_host_limit() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_cte3");
    p.query("CREATE TABLE live_cte3 (n INT8, flag BOOL DEFAULT false)");
    p.query("INSERT INTO live_cte3 (n) SELECT generate_series(1,6)");
    let upd = p.call(
        "execute_query",
        json!({"query": "WITH ids AS (SELECT n FROM live_cte3) UPDATE live_cte3 SET flag = true WHERE n IN (SELECT n FROM ids)", "limit": 2, "page": 1}),
    );
    assert_eq!(upd["result"]["affected_rows"], 6, "{upd}");
    let flagged = p.query("SELECT count(*) FROM live_cte3 WHERE flag");
    assert_eq!(flagged["result"]["rows"], json!([[6]]));

    let del = p.call(
        "execute_query",
        json!({"query": "WITH ids AS (SELECT n FROM live_cte3) DELETE FROM live_cte3 WHERE n IN (SELECT n FROM ids)", "limit": 2, "page": 1}),
    );
    assert_eq!(del["result"]["affected_rows"], 6, "{del}");
    let left = p.query("SELECT count(*) FROM live_cte3");
    assert_eq!(left["result"]["rows"], json!([[0]]));
    p.query("DROP TABLE live_cte3");
}

#[test]
fn a_data_modifying_cte_feeding_a_select_still_runs_to_completion() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS live_cte4");
    p.query("CREATE TABLE live_cte4 (n INT8)");
    // Pagination may trim the outer SELECT, but the INSERT inside the CTE writes everything.
    let r = p.call(
        "execute_query",
        json!({"query": "WITH ins AS (INSERT INTO live_cte4 SELECT generate_series(1,5) RETURNING n) SELECT n FROM ins ORDER BY n", "limit": 2, "page": 1}),
    );
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(r["result"]["pagination"]["has_more"], true);
    let c = p.query("SELECT count(*) FROM live_cte4");
    assert_eq!(c["result"]["rows"], json!([[5]]), "{c}");
    p.query("DROP TABLE live_cte4");
}

#[test]
fn a_data_modifying_cte_that_cannot_be_wrapped_is_capped_client_side() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_cte_no_wrapper", "id INT PRIMARY KEY");
    // Bounds the scanner cannot read in place, so wrapping is the only
    // rewrite and a data-modifying CTE forbids it. (`LIMIT ALL` and
    // `LIMIT (3)` are read in place since #267.)
    for (prefix, bounds) in [
        ("", "FETCH FIRST 3 ROWS ONLY"),
        ("WITH unused AS (SELECT 1) ", "FETCH FIRST 3 ROWS ONLY"),
    ] {
        assert!(p
            .query("TRUNCATE live_cte_no_wrapper")
            .get("error")
            .is_none());
        let sql = format!("WITH w AS ({prefix}INSERT INTO live_cte_no_wrapper VALUES (10), (20), (30) RETURNING id) SELECT id FROM w ORDER BY id {bounds}");
        let r = p.call("execute_query", json!({"query":sql, "limit":1}));
        assert_eq!(r["result"]["rows"], json!([[10]]), "{r}");
        assert_eq!(r["result"]["truncated"], true, "{r}");
        assert!(r["result"]["pagination"].is_null(), "{r}");
        let r = p.query("SELECT id FROM live_cte_no_wrapper ORDER BY id");
        assert_eq!(r["result"]["rows"], json!([[10], [20], [30]]), "{r}");
    }
    let r = p.call("execute_query", json!({"query":"WITH w AS (SELECT generate_series(1,3) AS id) SELECT id FROM w ORDER BY id LIMIT ALL", "limit":1, "page":2}));
    assert_eq!(r["result"]["rows"], json!([[2]]), "{r}");
    assert_eq!(r["result"]["pagination"]["has_more"], true, "{r}");
}

#[test]
fn a_read_only_cte_is_still_paginated() {
    let Some(mut p) = Plugin::start() else { return };
    let q = "WITH src AS (SELECT generate_series(1,25) AS n) SELECT n FROM src ORDER BY n";
    let page = |p: &mut Plugin, n: u64| {
        p.call("execute_query", json!({"query": q, "limit": 10, "page": n}))["result"].clone()
    };
    let first = page(&mut p, 1);
    assert_eq!(first["rows"].as_array().unwrap().len(), 10);
    assert_eq!(first["pagination"]["has_more"], true);
    let last = page(&mut p, 3);
    assert_eq!(last["rows"], json!([[21], [22], [23], [24], [25]]));
    assert_eq!(last["pagination"]["has_more"], false);
}

// ---- Regression: session state must not leak to the next borrower ----------
//
// `poolMaxSize: 1` makes the reproduction deterministic: every run, from any
// tab, gets the same physical connection.

fn tab(p: &mut Plugin, session: &str, sql: &str) -> Value {
    p.call(
        "execute_query",
        json!({"query": sql, "schema": "public", "session_id": session}),
    )
}

fn app_name(p: &mut Plugin, session: &str) -> Value {
    let r = tab(p, session, "SHOW application_name");
    r["result"]["result"]["rows"][0][0].clone()
}

#[test]
fn set_in_a_transaction_does_not_outlive_commit_across_separate_calls() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    assert_eq!(app_name(&mut p, "tab-base"), "tabularis", "baseline");

    assert_eq!(
        tab(&mut p, "tab-a", "BEGIN")["result"]["in_transaction"],
        true
    );
    tab(
        &mut p,
        "tab-a",
        "SET application_name = 'repro-leaked-state'",
    );
    // The setting is visible to its own transaction...
    assert_eq!(app_name(&mut p, "tab-a"), "repro-leaked-state");
    let commit = tab(&mut p, "tab-a", "COMMIT");
    assert_eq!(commit["result"]["in_transaction"], false, "{commit}");

    // ...and gone before another tab borrows the connection.
    assert_eq!(
        app_name(&mut p, "tab-b"),
        "tabularis",
        "state leaked to the next tab"
    );
}

#[test]
fn set_in_a_transaction_does_not_outlive_rollback_across_separate_calls() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    tab(&mut p, "tab-a", "BEGIN");
    tab(
        &mut p,
        "tab-a",
        "SET application_name = 'leaked-by-rollback-tab'",
    );
    let rb = tab(&mut p, "tab-a", "ROLLBACK");
    assert_eq!(rb["result"]["in_transaction"], false);
    assert_eq!(app_name(&mut p, "tab-b"), "tabularis");
}

#[test]
fn set_does_not_outlive_release_session() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    tab(&mut p, "tab-a", "BEGIN");
    tab(
        &mut p,
        "tab-a",
        "SET application_name = 'leaked-by-release'",
    );
    let rel = p.call("release_session", json!({"session_id": "tab-a"}));
    assert_eq!(rel["result"]["released"], true);
    assert_eq!(app_name(&mut p, "tab-b"), "tabularis");
}

#[test]
fn set_left_in_an_unpinned_open_transaction_is_cleaned_up() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    // No session_id: the open transaction is rolled back, and nothing leaks.
    let r = p.call(
        "execute_query_batch",
        json!({"queries": ["BEGIN", "SET application_name = 'leaked-unpinned'"], "schema": "public"}),
    );
    assert!(r["result"].is_array());
    assert_eq!(app_name(&mut p, "tab-b"), "tabularis");
}

#[test]
fn a_set_in_a_run_with_no_transaction_does_not_leak_either() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    tab(
        &mut p,
        "tab-a",
        "SET application_name = 'leaked-autocommit'",
    );
    assert_eq!(app_name(&mut p, "tab-b"), "tabularis");
}

#[test]
fn set_config_does_not_leak() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    tab(
        &mut p,
        "tab-a",
        "SELECT set_config('application_name', 'leaked-set-config', false)",
    );
    assert_eq!(app_name(&mut p, "tab-b"), "tabularis");
}

#[test]
fn a_session_keeps_its_settings_for_the_whole_transaction() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    tab(&mut p, "tab-a", "BEGIN");
    tab(&mut p, "tab-a", "SET application_name = 'mine'");
    // Several more runs inside the same transaction keep seeing it.
    for _ in 0..3 {
        assert_eq!(app_name(&mut p, "tab-a"), "mine");
    }
    tab(&mut p, "tab-a", "COMMIT");
    assert_eq!(app_name(&mut p, "tab-b"), "tabularis");
}

#[test]
fn set_config_does_not_leak_when_no_schema_masks_it() {
    // With a schema, the per-run search_path cleanup would hide a missed
    // `set_config`; without one, only the statement classifier catches it.
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    p.call(
        "execute_query",
        json!({"query": "SELECT set_config('application_name', 'leaked-bare', false)"}),
    );
    let r = p.call("execute_query", json!({"query": "SHOW application_name"}));
    assert_eq!(r["result"]["rows"][0][0], "tabularis", "{r}");
}

// ---- Regression: pagination must understand comments, strings and clauses --

/// The first column of every row, or the error text.
fn page_of(
    p: &mut Plugin,
    query: &str,
    limit: u64,
    page: u64,
) -> Result<(Vec<Value>, bool), String> {
    let r = p.call(
        "execute_query",
        json!({"query": query, "limit": limit, "page": page, "schema": "public"}),
    );
    if let Some(e) = r.get("error") {
        return Err(e["message"].as_str().unwrap().to_string());
    }
    let res = &r["result"];
    let rows = res["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[0].clone())
        .collect();
    Ok((rows, res["pagination"]["has_more"] == true))
}

fn ints(from: i64, to: i64) -> Vec<Value> {
    (from..=to).map(|n| json!(n)).collect()
}

#[test]
fn a_trailing_line_comment_does_not_make_page_two_repeat_page_one() {
    let Some(mut p) = Plugin::start() else { return };
    // The reported case: no newline after the comment.
    let q = "SELECT generate_series(1,25) AS n ORDER BY 1 -- note";
    assert_eq!(page_of(&mut p, q, 10, 1).unwrap(), (ints(1, 10), true));
    assert_eq!(
        page_of(&mut p, q, 10, 2).unwrap(),
        (ints(11, 20), true),
        "page 2 must advance"
    );
    assert_eq!(page_of(&mut p, q, 10, 3).unwrap(), (ints(21, 25), false));
}

#[test]
fn a_block_comment_after_a_user_limit_is_accepted_and_the_limit_still_caps() {
    let Some(mut p) = Plugin::start() else { return };
    // The reported case: used to fail with SQLSTATE 42601.
    let q = "SELECT generate_series(1,25) AS n ORDER BY 1 LIMIT 2 /* note */";
    assert_eq!(page_of(&mut p, q, 10, 1).unwrap(), (ints(1, 2), false));
    // The user's LIMIT caps the total across pages.
    let q = "SELECT generate_series(1,25) AS n ORDER BY 1 LIMIT 12 /* note */";
    assert_eq!(page_of(&mut p, q, 10, 1).unwrap(), (ints(1, 10), true));
    assert_eq!(page_of(&mut p, q, 10, 2).unwrap(), (ints(11, 12), false));
}

#[test]
fn comments_with_a_limit_and_offset_in_every_position() {
    let Some(mut p) = Plugin::start() else { return };
    let base = "SELECT generate_series(1,25) AS n ORDER BY 1";
    let cases = [
        format!("{base} LIMIT 5 -- cap"),
        format!("{base} LIMIT 5 /* cap */"),
        format!("{base} LIMIT /* c */ 5"),
        format!("{base} /* a */ LIMIT 5 /* b */"),
        format!("{base} LIMIT 5 -- cap\n"),
        format!("{base} LIMIT 5; -- cap"),
    ];
    for q in &cases {
        assert_eq!(
            page_of(&mut p, q, 10, 1).unwrap(),
            (ints(1, 5), false),
            "{q}"
        );
    }
    let q = format!("{base} LIMIT 5 OFFSET 3 /* skip */");
    assert_eq!(page_of(&mut p, &q, 10, 1).unwrap(), (ints(4, 8), false));
    // A trailing comment with a user OFFSET, page 2.
    let q = format!("{base} OFFSET 3 -- skip");
    assert_eq!(page_of(&mut p, &q, 10, 2).unwrap(), (ints(14, 23), true));
}

#[test]
fn strings_and_quoted_identifiers_containing_limit_are_preserved() {
    let Some(mut p) = Plugin::start() else { return };
    let q = "SELECT 'LIMIT 5 -- not a clause' AS \"limit\", generate_series(1,25) AS n ORDER BY 2";
    let r = p.call("execute_query", json!({"query": q, "limit": 10, "page": 2}));
    assert!(r.get("error").is_none(), "{r}");
    let rows = r["result"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0], json!(["LIMIT 5 -- not a clause", 11]));
    assert_eq!(r["result"]["columns"][0], "limit");
}

#[test]
fn clauses_the_scanner_cannot_read_fall_back_to_wrapping_and_still_page() {
    let Some(mut p) = Plugin::start() else { return };
    for tail in ["LIMIT ALL", "FETCH FIRST 100 ROWS ONLY", "OFFSET 0 ROWS"] {
        let q = format!("SELECT generate_series(1,25) AS n ORDER BY 1 {tail}");
        assert_eq!(
            page_of(&mut p, &q, 10, 1).unwrap(),
            (ints(1, 10), true),
            "{tail}"
        );
        assert_eq!(
            page_of(&mut p, &q, 10, 2).unwrap(),
            (ints(11, 20), true),
            "page 2 must advance: {tail}"
        );
        assert_eq!(
            page_of(&mut p, &q, 10, 3).unwrap(),
            (ints(21, 25), false),
            "{tail}"
        );
    }
    // A trailing comment on a wrapped statement cannot reach the outer clause.
    let q = "SELECT generate_series(1,25) AS n ORDER BY 1 LIMIT ALL -- note";
    assert_eq!(page_of(&mut p, q, 10, 2).unwrap(), (ints(11, 20), true));
}

#[test]
fn historical_reads_page_in_place_instead_of_repeating_page_one() {
    // Issue #267: wrapping would lose the snapshot, so `LIMIT ALL` and
    // `LIMIT (n)` historical reads used to return page 1 for every page.
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_history_page", "n INT PRIMARY KEY");
    p.query("INSERT INTO live_history_page VALUES (1), (2), (3)");
    let timestamp = &rows_of(&mut p, "SELECT cluster_logical_timestamp()")[0][0];
    let timestamp = timestamp.as_str().unwrap().to_owned();
    for tail in ["LIMIT ALL", "LIMIT (3)"] {
        let q = format!(
            "SELECT n FROM live_history_page AS OF SYSTEM TIME '{timestamp}' ORDER BY n {tail}"
        );
        assert_eq!(
            page_of(&mut p, &q, 1, 1).unwrap(),
            (vec![json!(1)], true),
            "{tail}"
        );
        assert_eq!(
            page_of(&mut p, &q, 1, 2).unwrap(),
            (vec![json!(2)], true),
            "{tail}"
        );
        assert_eq!(
            page_of(&mut p, &q, 1, 3).unwrap(),
            (vec![json!(3)], false),
            "{tail}"
        );
        assert_eq!(
            page_of(&mut p, &q, 1, 4).unwrap(),
            (Vec::<Value>::new(), false),
            "{tail}"
        );
    }
    // A plain numeric limit at the same snapshot is the control.
    let q = format!(
        "SELECT n FROM live_history_page AS OF SYSTEM TIME '{timestamp}' ORDER BY n LIMIT 3"
    );
    assert_eq!(page_of(&mut p, &q, 1, 2).unwrap(), (vec![json!(2)], true));
    p.query("DROP TABLE live_history_page");
}

#[test]
fn a_limit_inside_a_subquery_is_not_the_users_limit() {
    let Some(mut p) = Plugin::start() else { return };
    let q = "SELECT n FROM (SELECT generate_series(1,25) AS n LIMIT 15) AS s ORDER BY n";
    assert_eq!(page_of(&mut p, q, 10, 2).unwrap(), (ints(11, 15), false));
}

#[test]
fn a_comment_only_or_broken_statement_is_not_rewritten() {
    let Some(mut p) = Plugin::start() else { return };
    // An unterminated comment must still be an error, not silently "fixed".
    let err = page_of(&mut p, "SELECT 1 /* never closed", 10, 1).unwrap_err();
    assert!(
        err.to_lowercase().contains("comment") || err.contains("SQLSTATE"),
        "{err}"
    );
}

// ---- Phase 4: row editing (insert_record, update_record, delete_record) ----

impl Plugin {
    /// A call whose connection object is replaced (e.g. to add a connection URI).
    fn call_with_connection(&mut self, method: &str, connection: Value, extra: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut params = json!({ "params": connection });
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{req}").unwrap();
        let r = self.recv(20).expect("no response");
        assert_eq!(r["id"], id, "{r}");
        r
    }
}

fn fresh_table(p: &mut Plugin, name: &str, ddl: &str) {
    p.query(&format!("DROP TABLE IF EXISTS {name}"));
    let r = p.query(&format!("CREATE TABLE {name} ({ddl})"));
    assert!(r.get("error").is_none(), "{r}");
}

fn rows_of(p: &mut Plugin, sql: &str) -> Vec<Value> {
    let r = p.query(sql);
    assert!(r.get("error").is_none(), "{sql}: {r}");
    r["result"]["rows"].as_array().unwrap().clone()
}

fn count(p: &mut Plugin, table: &str) -> i64 {
    rows_of(p, &format!("SELECT count(*) FROM {table}"))[0][0]
        .as_i64()
        .unwrap()
}

#[test]
fn crud_round_trip_with_a_big_int8_key_sent_as_a_string() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_c1",
        "id INT8 PRIMARY KEY DEFAULT unique_rowid(), name STRING, price DECIMAL(10,2), active BOOL",
    );

    // Columns left out get their server default (unique_rowid()).
    let r = p.call(
        "insert_record",
        json!({"table": "live_c1", "data": {"name": "Ann", "price": "12.50", "active": true}}),
    );
    assert_eq!(r["result"], 1, "the reply is the affected-row count: {r}");
    let row = &rows_of(&mut p, "SELECT id, name, price, active FROM live_c1")[0];
    let id = row[0]
        .as_str()
        .expect("a unique_rowid() key is above 2^53, so it travels as a string");
    assert_eq!(
        row.as_array().unwrap()[1..],
        [json!("Ann"), json!("12.50"), json!(true)]
    );

    // The key goes back as the same string and finds the row exactly.
    let r = p.call(
        "update_record",
        json!({"table": "live_c1", "pk_map": {"id": id}, "col_name": "name", "new_val": "Bob"}),
    );
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(rows_of(&mut p, "SELECT name FROM live_c1")[0][0], "Bob");

    let r = p.call(
        "delete_record",
        json!({"table": "live_c1", "pk_map": {"id": id}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(count(&mut p, "live_c1"), 0);
    p.query("DROP TABLE live_c1");
}

/// An `update_record` without `new_val` is refused and changes nothing; an
/// explicit `null` still clears the cell, values that are false-like in JSON
/// are written as given, and the DEFAULT sentinel still works (#136).
#[test]
fn update_record_requires_new_val() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_update_new_val";
    fresh_table(
        &mut p,
        table,
        "id INT PRIMARY KEY, note STRING DEFAULT 'dflt', n INT, b BOOL",
    );
    let r = p.query(&format!(
        "INSERT INTO {table} VALUES (1, 'keep', 5, true), (2, 'keep', 5, true)"
    ));
    assert!(r.get("error").is_none(), "{r}");
    let row_1 = |p: &mut Plugin| {
        rows_of(p, &format!("SELECT note, n, b FROM {table} WHERE id = 1"))[0].clone()
    };

    let r = p.call(
        "update_record",
        json!({"table":table, "pk_map":{"id":1}, "col_name":"note"}),
    );
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert_eq!(
        rows_of(&mut p, &format!("SELECT id, note FROM {table} ORDER BY id")),
        vec![json!([1, "keep"]), json!([2, "keep"])]
    );

    for (col, new_val, expected) in [
        ("note", json!(null), json!([null, 5, true])),
        ("note", json!("written"), json!(["written", 5, true])),
        ("note", json!(""), json!(["", 5, true])),
        ("n", json!(0), json!(["", 0, true])),
        ("b", json!(false), json!(["", 0, false])),
        ("note", json!("__USE_DEFAULT__"), json!(["dflt", 0, false])),
    ] {
        let r = p.call(
            "update_record",
            json!({"table":table, "pk_map":{"id":1}, "col_name":col, "new_val":new_val}),
        );
        assert_eq!(r["result"], 1, "{col} = {new_val}: {r}");
        assert_eq!(row_1(&mut p), expected, "{col} = {new_val}");
    }
    assert_eq!(
        rows_of(
            &mut p,
            &format!("SELECT note, n, b FROM {table} WHERE id = 2")
        )[0],
        json!(["keep", 5, true]),
        "the other row is untouched"
    );
    p.query(&format!("DROP TABLE {table}"));
}

#[test]
fn collated_values_and_primary_keys_are_bound_as_text() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_collated_write";
    fresh_table(
        &mut p,
        table,
        r#"id VARCHAR(20) COLLATE "en-US" PRIMARY KEY, v STRING COLLATE en, plain STRING"#,
    );
    let r = p.call(
        "insert_record",
        json!({"table":table, "data":{"id":"a'b", "v":"Alice", "plain":"Plain"}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    for (col, value) in [("v", "Bob"), ("plain", "Updated")] {
        let r = p.call(
            "update_record",
            json!({"table":table, "pk_map":{"id":"a'b"}, "col_name":col, "new_val":value}),
        );
        assert_eq!(r["result"], 1, "{r}");
    }
    assert_eq!(
        rows_of(
            &mut p,
            &format!("SELECT id::STRING, v::STRING, plain FROM {table}")
        ),
        vec![json!(["a'b", "Bob", "Updated"])]
    );
    let r = p.call(
        "delete_record",
        json!({"table":table, "pk_map":{"id":"a'b"}}),
    );
    assert_eq!(r["result"], 1, "{r}");
}

#[test]
fn binary_values_round_trip_through_unchanged_row_edits() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_binary_value_edits";
    fresh_table(
        &mut p,
        table,
        "id INT PRIMARY KEY, tz TIMESTAMPTZ, t TIMETZ, b BOX2D, v TSVECTOR, q TSQUERY",
    );
    for (typ, column, literals) in [
        (
            "TIMESTAMPTZ",
            "tz",
            &["infinity", "-infinity", "2024-03-05T12:30:45.5Z"][..],
        ),
        (
            "TIMETZ",
            "t",
            &[
                "12:00:00+05:30:45",
                "12:00:00-05:30:45",
                "12:00:00+00:00",
                "12:00:00+05:30",
            ],
        ),
        ("BOX2D", "b", &["BOX(-5.25 -2.5,3.75 4.25)"]),
        ("TSVECTOR", "v", &[r"'a\\b':1A,2 'c\'d':3B 'regular':4"]),
        ("TSQUERY", "q", &[r"'a\\b':*AB & 'c\'d' | 'regular':D"]),
    ] {
        for (i, literal) in literals.iter().enumerate() {
            let literal = format!("$test${literal}$test$::{typ}");
            let row = &rows_of(
                &mut p,
                &format!(
                    "UPSERT INTO {table} (id, {column}) VALUES ({i}, {literal}) RETURNING {column}"
                ),
            )[0];
            assert!(row[0].is_string(), "{row}");
            let r = p.call(
                "update_record",
                json!({"table":table,"pk_map":{"id":i},"col_name":column,"new_val":row[0]}),
            );
            assert_eq!(r["result"], 1, "{typ} {row}: {r}");
            // BOX2D doesn't define equality, so compare its server text instead.
            let comparison = if typ == "BOX2D" {
                format!("{column}::STRING = ({literal})::STRING")
            } else {
                format!("{column} = {literal}")
            };
            assert_eq!(
                rows_of(
                    &mut p,
                    &format!("SELECT {comparison} FROM {table} WHERE id = {i}")
                ),
                vec![json!([true])],
                "{typ} {row}"
            );
        }
    }
    assert_eq!(
        rows_of(
            &mut p,
            "SELECT 'POINT(1 2)'::GEOMETRY, 'POINT(1 2)'::GEOGRAPHY"
        ),
        vec![json!([
            "0101000000000000000000f03f0000000000000040",
            "0101000020e6100000000000000000f03f0000000000000040"
        ])]
    );
}

#[test]
fn updating_a_row_that_no_longer_exists_is_a_conflict_not_success() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_c2", "id INT8 PRIMARY KEY, name STRING");
    p.query("INSERT INTO live_c2 VALUES (1, 'a')");
    let r = p.call(
        "update_record",
        json!({"table": "live_c2", "pk_map": {"id": 999}, "col_name": "name", "new_val": "x"}),
    );
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("row not found"),
        "{r}"
    );
    // Deleting an already-deleted row is just 0 affected rows.
    let r = p.call(
        "delete_record",
        json!({"table": "live_c2", "pk_map": {"id": 999}}),
    );
    assert_eq!(r["result"], 0, "{r}");
    assert_eq!(count(&mut p, "live_c2"), 1);
    p.query("DROP TABLE live_c2");
}

#[test]
fn composite_keys_and_null_key_values() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_c3",
        "a INT8, b STRING, v STRING, PRIMARY KEY (a, b)",
    );
    p.query("INSERT INTO live_c3 VALUES (1,'x','one-x'), (1,'y','one-y'), (2,'x','two-x')");
    // Only the row matching BOTH key columns changes.
    let r = p.call("update_record", json!({"table": "live_c3", "pk_map": {"a": 1, "b": "y"}, "col_name": "v", "new_val": "changed"}));
    assert_eq!(r["result"], 1, "{r}");
    let all = rows_of(&mut p, "SELECT a, b, v FROM live_c3 ORDER BY a, b");
    assert_eq!(
        all,
        [
            json!([1, "x", "one-x"]),
            json!([1, "y", "changed"]),
            json!([2, "x", "two-x"])
        ]
    );
    let r = p.call(
        "delete_record",
        json!({"table": "live_c3", "pk_map": {"b": "x", "a": 2}}),
    );
    assert_eq!(r["result"], 1);
    assert_eq!(count(&mut p, "live_c3"), 2);
    p.query("DROP TABLE live_c3");

    // A NULL key value matches with IS NULL, not `= NULL`.
    fresh_table(&mut p, "live_c3n", "k STRING, v STRING");
    p.query("INSERT INTO live_c3n VALUES (NULL, 'n'), ('a', 'a')");
    let r = p.call(
        "update_record",
        json!({"table": "live_c3n", "pk_map": {"k": null}, "col_name": "v", "new_val": "was-null"}),
    );
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT v FROM live_c3n WHERE k IS NULL")[0][0],
        "was-null"
    );
    p.query("DROP TABLE live_c3n");
}

#[test]
fn values_that_do_not_fit_the_column_are_refused_not_shortened() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_len",
        "id INT8 PRIMARY KEY, b BIT(3), v VARBIT(3), a VARCHAR(3)[], c CHAR(3)[], ba BIT(3)[], d DECIMAL(5,2)",
    );
    let before = json!({"id": 1, "b": "101", "v": "10", "a": ["abc", null, "日本語"], "c": ["abc"], "ba": ["101", null], "d": "1.25"});
    let r = p.call(
        "insert_record",
        json!({"table": "live_len", "data": before}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let read = "SELECT id, b, v, a, c, ba, d FROM live_len";
    let kept = rows_of(&mut p, read);
    assert_eq!(
        kept,
        [json!([
            1,
            "101",
            "10",
            ["abc", null, "日本語"],
            ["abc"],
            ["101", null],
            "1.25"
        ])]
    );

    for (column, value, reason) in [
        ("b", json!("10001"), "bit string length 5"),
        ("b", json!("10"), "bit string length 2"),
        ("v", json!("1000"), "bit string length 4"),
        ("a", json!(["abcde"]), "value too long"),
        ("a", json!(["日本語学"]), "value too long"),
        ("c", json!(["abcd"]), "value too long"),
        ("ba", json!(["10111"]), "bit string length 5"),
        ("d", json!("99999.5"), "DECIMAL(5,2)"),
    ] {
        let r = p.call(
            "update_record",
            json!({"table": "live_len", "pk_map": {"id": 1}, "col_name": column, "new_val": value}),
        );
        let msg = r["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains(reason), "{column} = {value}: {r}");
        let r = p.call(
            "insert_record",
            json!({"table": "live_len", "data": {"id": 2, column: value}}),
        );
        assert!(r.get("error").is_some(), "{column} = {value}: {r}");
        assert_eq!(rows_of(&mut p, read), kept, "{column} = {value}");
    }

    for (column, value) in [
        ("b", json!("010")),
        ("v", json!("")),
        ("v", json!("111")),
        ("a", json!(["é", "", null])),
        ("ba", json!([])),
    ] {
        let r = p.call(
            "update_record",
            json!({"table": "live_len", "pk_map": {"id": 1}, "col_name": column, "new_val": value}),
        );
        assert_eq!(r["result"], 1, "{column} = {value}: {r}");
        let stored = rows_of(&mut p, &format!("SELECT {column} FROM live_len"));
        assert_eq!(stored[0][0], value, "{column}");
    }
    p.query("DROP TABLE live_len");
}

#[test]
fn float4_keys_keep_their_stored_precision() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_float_keys",
        "k FLOAT4 PRIMARY KEY, note STRING",
    );
    p.query("INSERT INTO live_float_keys VALUES (16777216, 'first'), (16777217, 'second')");

    let read = "SELECT note FROM live_float_keys ORDER BY k";
    for (key, note) in [(json!(16777217), "number"), (json!("16777217"), "string")] {
        let r = p.call(
            "update_record",
            json!({"table": "live_float_keys", "pk_map": {"k": key}, "col_name": "note", "new_val": note}),
        );
        assert_eq!(r["result"], 1, "{r}");
        assert_eq!(rows_of(&mut p, read), [json!(["first"]), json!([note])]);
    }
    p.query("DROP TABLE live_float_keys");
}

#[test]
fn a_float4_key_from_the_grid_cannot_delete_its_neighbour() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_float_grid",
        "n INT8, k FLOAT4, note STRING, PRIMARY KEY (n, k)",
    );
    p.query(
        "INSERT INTO live_float_grid VALUES (1, 16777216, 'first'), (1, 16777217, 'second'), \
         (2, 16777216, 'other')",
    );

    let grid = rows_of(
        &mut p,
        "SELECT n, k FROM live_float_grid ORDER BY n, k; -- grid",
    );
    assert_eq!(grid[0][1].as_f64(), Some(16777216.0));
    assert_eq!(grid[1][1].as_f64(), Some(16777217.0));
    let r = p.call(
        "delete_record",
        json!({"table": "live_float_grid", "pk_map": {"n": grid[1][0], "k": grid[1][1]}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT note FROM live_float_grid ORDER BY n, k"),
        [json!(["first"]), json!(["other"])]
    );
    p.query("DROP TABLE live_float_grid");
}

#[test]
fn float4_projection_preserves_order_column_names_and_pagination() {
    let Some(mut p) = Plugin::start() else { return };
    let sql = "SELECT k::FLOAT4 AS k, k AS k FROM (VALUES (16777216), (16777217), (16777218)) \
               AS t(k) ORDER BY 2 DESC";
    let result = p.call("execute_query", json!({"query": sql, "limit": 2}));
    let page = &result["result"];
    assert_eq!(page["columns"], json!(["k", "k"]));
    assert_eq!(
        page["rows"],
        json!([[16777218.0, 16777218], [16777217.0, 16777217]])
    );
    assert_eq!(page["pagination"]["has_more"], true);
    let next = p.call(
        "execute_query",
        json!({"query": sql, "limit": 2, "page": 2}),
    );
    assert_eq!(next["result"]["rows"], json!([[16777216.0, 16777216]]));
    assert_eq!(next["result"]["pagination"]["has_more"], false);
}

fn assert_approximate_float4_key_is_refused(p: &mut Plugin, table: &str, key: &Value) {
    assert_eq!(key, "<approximate FLOAT4: 16777216.0>");
    let update = p.call(
        "update_record",
        json!({"table": table, "pk_map": {"k": key}, "col_name": "note", "new_val": "wrong"}),
    );
    let delete = p.call(
        "delete_record",
        json!({"table": table, "pk_map": {"k": key}}),
    );
    for response in [update, delete] {
        assert!(response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("approximate FLOAT4 result cannot be used")), "{response}");
    }
}

#[test]
fn float4_historical_reads_cannot_supply_a_rounded_key() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_float_history";
    fresh_table(&mut p, table, "k FLOAT4 PRIMARY KEY, note STRING");
    p.query("INSERT INTO live_float_history VALUES (16777216, 'first'), (16777217, 'second')");
    let timestamp = &rows_of(&mut p, "SELECT cluster_logical_timestamp()")[0][0];
    let timestamp = timestamp.as_str().unwrap();
    p.query("UPDATE live_float_history SET note = 'current' WHERE k = 16777217");

    let historical = rows_of(
        &mut p,
        &format!(
            "SELECT k, k::FLOAT8 AS exact_k, note, NULL::FLOAT4 FROM live_float_history \
         AS /* snapshot */ OF SYSTEM TIME '{timestamp}' ORDER BY k",
        ),
    );
    assert_eq!(historical[1][1], json!(16777217.0));
    assert_eq!(historical[1][2], "second");
    assert!(historical[1][3].is_null());
    assert_approximate_float4_key_is_refused(&mut p, table, &historical[1][0]);
    assert_eq!(
        rows_of(
            &mut p,
            "SELECT k::FLOAT8, note FROM live_float_history ORDER BY k"
        ),
        [json!([16777216.0, "first"]), json!([16777217.0, "current"])]
    );
    p.query("DROP TABLE live_float_history");
}

#[test]
fn float4_write_results_cannot_supply_a_rounded_key() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_float_returning";
    fresh_table(&mut p, table, "k FLOAT4 PRIMARY KEY, note STRING");
    p.query("INSERT INTO live_float_returning VALUES (16777216, 'first'), (16777217, 'second')");

    let write = "UPDATE live_float_returning SET note = note || '!' WHERE k = 16777217 \
                 RETURNING k, k::FLOAT8 AS exact_k";
    let returned = p.query(write);
    assert_eq!(returned["result"]["affected_rows"], 1, "{returned}");
    let cte = p.query(&format!("WITH changed AS ({write}) SELECT * FROM changed"));
    assert_eq!(cte["result"]["affected_rows"], 0, "{cte}");
    for response in [returned, cte] {
        let row = &response["result"]["rows"][0];
        assert_eq!(row[1], json!(16777217.0), "{response}");
        assert_approximate_float4_key_is_refused(&mut p, table, &row[0]);
    }
    assert_eq!(
        rows_of(
            &mut p,
            "SELECT k::FLOAT8, note FROM live_float_returning ORDER BY k"
        ),
        [
            json!([16777216.0, "first"]),
            json!([16777217.0, "second!!"])
        ]
    );
    p.query("DROP TABLE live_float_returning");
}

#[test]
fn a_float_beyond_the_float8_range_does_not_become_infinity() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_float",
        "k FLOAT8 PRIMARY KEY, v FLOAT8, note STRING",
    );
    for (key, note) in [("Infinity", "plus"), ("-Infinity", "minus"), ("NaN", "nan")] {
        let r = p.call(
            "insert_record",
            json!({"table": "live_float", "data": {"k": key, "v": 1.5, "note": note}}),
        );
        assert_eq!(r["result"], 1, "{key}: {r}");
    }
    let read = "SELECT k, v, note FROM live_float ORDER BY note";
    let kept = rows_of(&mut p, read);

    for text in ["1e400", "-1e400"] {
        for (method, params) in [
            (
                "update_record",
                json!({"pk_map": {"k": text}, "col_name": "note", "new_val": "wrong"}),
            ),
            ("delete_record", json!({"pk_map": {"k": text}})),
            (
                "update_record",
                json!({"pk_map": {"k": "Infinity"}, "col_name": "v", "new_val": text}),
            ),
            (
                "insert_record",
                json!({"data": {"k": text, "note": "wrong"}}),
            ),
            ("insert_record", json!({"data": {"k": 1, "v": text}})),
        ] {
            let mut params = params;
            params["table"] = json!("live_float");
            let r = p.call(method, params.clone());
            let msg = r["error"]["message"].as_str().unwrap_or_default();
            assert!(msg.contains("out of range"), "{method} {params}: {r}");
            assert_eq!(rows_of(&mut p, read), kept, "{method} {params}");
        }
    }

    for (key, value) in [
        ("Infinity", "1.7976931348623157e308"),
        ("-Infinity", "-Infinity"),
        ("NaN", "NaN"),
    ] {
        let r = p.call(
            "update_record",
            json!({"table": "live_float", "pk_map": {"k": key}, "col_name": "v", "new_val": value}),
        );
        assert_eq!(r["result"], 1, "{key}: {r}");
    }
    assert_eq!(
        rows_of(&mut p, "SELECT v::STRING FROM live_float ORDER BY note"),
        [
            json!(["-Infinity"]),
            json!(["NaN"]),
            json!(["1.7976931348623157e+308"])
        ]
    );
    p.query("DROP TABLE live_float");
}

#[test]
fn a_row_key_that_does_not_fit_the_column_matches_no_row() {
    let Some(mut p) = Plugin::start() else { return };
    for (sql_type, stored, others) in [
        ("BIT", "1", &["10"][..]),
        ("BIT(3)", "100", &["10001", "1", ""]),
        ("VARBIT(3)", "100", &["1000", "10"]),
        ("VARCHAR(3)[]", "{abc}", &["{abcde}"]),
        ("DECIMAL(5,2)", "1.24", &["1.239"]),
        (
            "TIMESTAMP(3)",
            "2020-01-01 00:00:00.124",
            &["2020-01-01 00:00:00.123987"],
        ),
        ("TIME(0)", "10:00:01", &["10:00:00.9"]),
    ] {
        fresh_table(
            &mut p,
            "live_key",
            &format!("n INT8, k {sql_type}, note STRING, data BYTES, PRIMARY KEY (n, k)"),
        );
        let r = p.call(
            "insert_record",
            json!({"table": "live_key", "data": {"n": 1, "k": stored, "note": "original", "data": "BLOB:2:text/plain:aGk="}}),
        );
        assert_eq!(r["result"], 1, "{sql_type}: {r}");
        let read = "SELECT n, k::STRING, note FROM live_key";
        let kept = rows_of(&mut p, read);

        for other in others {
            let key = json!({"n": 1, "k": other});
            let r = p.call(
                "update_record",
                json!({"table": "live_key", "pk_map": key, "col_name": "note", "new_val": "wrong"}),
            );
            let msg = r["error"]["message"].as_str().unwrap_or_default();
            assert!(msg.contains("row not found"), "{sql_type} {other}: {r}");
            let r = p.call(
                "fetch_blob_as_data_url",
                json!({"table": "live_key", "col_name": "data", "pk_map": key}),
            );
            assert!(r.get("error").is_some(), "{sql_type} {other}: {r}");
            let r = p.call("delete_record", json!({"table": "live_key", "pk_map": key}));
            assert_eq!(r["result"], 0, "{sql_type} {other}: {r}");
            assert_eq!(rows_of(&mut p, read), kept, "{sql_type} {other}");
        }

        let key = json!({"n": 1, "k": stored});
        let r = p.call(
            "fetch_blob_as_data_url",
            json!({"table": "live_key", "col_name": "data", "pk_map": key}),
        );
        assert!(r.get("error").is_none(), "{sql_type}: {r}");
        let r = p.call(
            "update_record",
            json!({"table": "live_key", "pk_map": key, "col_name": "note", "new_val": "right"}),
        );
        assert_eq!(r["result"], 1, "{sql_type}: {r}");
        assert_eq!(rows_of(&mut p, "SELECT note FROM live_key")[0][0], "right");
        let r = p.call("delete_record", json!({"table": "live_key", "pk_map": key}));
        assert_eq!(r["result"], 1, "{sql_type}: {r}");
    }
    p.query("DROP TABLE live_key");
}

#[test]
fn a_table_without_a_primary_key_is_edited_through_the_hidden_rowid() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_c4", "name STRING, qty INT8");
    p.call(
        "insert_record",
        json!({"table": "live_c4", "data": {"name": "a", "qty": 1}}),
    );
    p.call(
        "insert_record",
        json!({"table": "live_c4", "data": {"name": "b", "qty": 2}}),
    );
    let rows = rows_of(&mut p, "SELECT rowid, name FROM live_c4 ORDER BY name");
    let rowid = rows[0][0].clone(); // `rowid` is above 2^53: a string
    assert!(rowid.is_string(), "{rowid}");
    let r = p.call(
        "update_record",
        json!({"table": "live_c4", "pk_map": {"rowid": rowid}, "col_name": "qty", "new_val": 99}),
    );
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT name, qty FROM live_c4 ORDER BY name"),
        [json!(["a", 99]), json!(["b", 2])]
    );
    p.query("DROP TABLE live_c4");
}

#[test]
fn a_key_that_matches_several_rows_changes_nothing() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_c5", "tag STRING, v STRING");
    p.query("INSERT INTO live_c5 VALUES ('dup','a'), ('dup','b'), ('solo','c')");

    let r = p.call(
        "update_record",
        json!({"table": "live_c5", "pk_map": {"tag": "dup"}, "col_name": "v", "new_val": "X"}),
    );
    let msg = r["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("refusing to change 2 rows") && msg.contains("Nothing was changed"),
        "{r}"
    );
    assert_eq!(
        rows_of(&mut p, "SELECT count(*) FROM live_c5 WHERE v = 'X'")[0][0],
        0,
        "the update must be rolled back"
    );

    let r = p.call(
        "delete_record",
        json!({"table": "live_c5", "pk_map": {"tag": "dup"}}),
    );
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("refusing to change 2 rows"),
        "{r}"
    );
    assert_eq!(
        count(&mut p, "live_c5"),
        3,
        "the delete must be rolled back"
    );
    p.query("DROP TABLE live_c5");
}

#[test]
fn an_empty_row_key_can_never_touch_every_row() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_c6", "id INT8 PRIMARY KEY, v STRING");
    p.query("INSERT INTO live_c6 VALUES (1,'a'), (2,'b')");
    for extra in [json!({"pk_map": {}}), json!({})] {
        let mut upd = json!({"table": "live_c6", "col_name": "v", "new_val": "X"});
        let mut del = json!({"table": "live_c6"});
        for (k, v) in extra.as_object().unwrap() {
            upd[k] = v.clone();
            del[k] = v.clone();
        }
        let u = p.call("update_record", upd);
        assert_eq!(u["error"]["code"], -32602, "{u}");
        let d = p.call("delete_record", del);
        assert_eq!(d["error"]["code"], -32602, "{d}");
    }
    assert_eq!(count(&mut p, "live_c6"), 2);
    assert_eq!(
        rows_of(&mut p, "SELECT count(*) FROM live_c6 WHERE v = 'X'")[0][0],
        0
    );
    p.query("DROP TABLE live_c6");
}

#[test]
fn unknown_tables_and_columns_are_reported_not_guessed() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_c7", "id INT8 PRIMARY KEY, v STRING");
    let r = p.call(
        "insert_record",
        json!({"table": "live_no_such_table", "data": {"a": 1}}),
    );
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("was not found"),
        "{r}"
    );
    let r = p.call(
        "insert_record",
        json!({"table": "live_c7", "data": {"nope": 1}}),
    );
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("column \"nope\" does not exist"),
        "{r}"
    );
    let r = p.call(
        "update_record",
        json!({"table": "live_c7", "pk_map": {"idd": 1}, "col_name": "v", "new_val": "x"}),
    );
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("column \"idd\" does not exist"),
        "{r}"
    );
    let r = p.call("insert_record", json!({}));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    p.query("DROP TABLE live_c7");
}

#[test]
fn bytes_arrays_round_trip_and_refuse_truncated_previews() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_bytes_array", "id INT PRIMARY KEY, b BYTES[]");
    let r = p.query("INSERT INTO live_bytes_array VALUES (1, ARRAY[decode('deadbeef','hex'), NULL, decode('','hex')]), (2, ARRAY[decode(repeat('ab', 11000),'hex')])");
    assert!(r.get("error").is_none(), "{r}");
    let rows = rows_of(&mut p, "SELECT b FROM live_bytes_array ORDER BY id");
    let r = p.call(
        "insert_record",
        json!({"table":"live_bytes_array", "data":{"id":3,"b":rows[0][0]}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let r = p.call("update_record", json!({"table":"live_bytes_array", "pk_map":{"id":1}, "col_name":"b", "new_val":rows[0][0].to_string()}));
    assert_eq!(r["result"], 1, "{r}");
    let r = p.call("update_record", json!({"table":"live_bytes_array", "pk_map":{"id":1}, "col_name":"b", "new_val":rows[1][0]}));
    assert!(
        r["error"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("incomplete BLOB")),
        "{r}"
    );
    let actual = rows_of(&mut p, "SELECT encode(b[1],'hex'), b[2] IS NULL, encode(b[3],'hex') FROM live_bytes_array WHERE id IN (1,3) ORDER BY id");
    assert_eq!(
        actual,
        json!([["deadbeef", true, ""], ["deadbeef", true, ""]])
            .as_array()
            .unwrap()
            .clone()
    );
}

#[test]
fn jsonb_native_strings_round_trip_and_raw_text_is_explicit() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_jsonb_strings", "id INT PRIMARY KEY, j JSONB");
    for (id, text) in ["true", "42", "null", "[]", "{}"].into_iter().enumerate() {
        let r = p.call(
            "insert_record",
            json!({"table":"live_jsonb_strings", "data":{"id":id,"j":text}}),
        );
        assert_eq!(r["result"], 1, "{r}");
        let value = rows_of(
            &mut p,
            &format!("SELECT j FROM live_jsonb_strings WHERE id={id}"),
        )[0][0]
            .clone();
        assert_eq!(value, text);
        let r = p.call("update_record", json!({"table":"live_jsonb_strings", "pk_map":{"id":id}, "col_name":"j", "new_val":value}));
        assert_eq!(r["result"], 1, "{r}");
    }
    let types = rows_of(
        &mut p,
        "SELECT DISTINCT jsonb_typeof(j) FROM live_jsonb_strings",
    );
    assert_eq!(types, [json!(["string"])]);
    let r = p.call("update_record", json!({"table":"live_jsonb_strings", "pk_map":{"id":0}, "col_name":"j", "new_val":"null", "jsonb_text":true}));
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(
        rows_of(
            &mut p,
            "SELECT j IS NULL, jsonb_typeof(j) FROM live_jsonb_strings WHERE id=0"
        ),
        [json!([false, "null"])]
    );
}

#[test]
fn ddl_accepts_parentheses_inside_quoted_type_names() {
    let Some(mut p) = Plugin::start() else { return };
    for sql in [
        r#"DROP TABLE IF EXISTS public.live_parenthesized_type"#,
        r#"DROP TYPE IF EXISTS public."mood(""#,
        r#"CREATE TYPE public."mood(" AS ENUM ('ok')"#,
    ] {
        let r = p.query(sql);
        assert!(r.get("error").is_none(), "{r}");
    }
    let r = p.call(
        "get_create_table_sql",
        json!({
            "schema": "public", "table": "live_parenthesized_type",
            "columns": [{"name": "m", "data_type": "public.\"mood(\""}]
        }),
    );
    let sql = r["result"][0].as_str().unwrap_or_else(|| panic!("{r}"));
    let created = p.query(sql);
    assert!(created.get("error").is_none(), "{created}");
    for sql in [
        r#"DROP TABLE public.live_parenthesized_type"#,
        r#"DROP TYPE public."mood(""#,
    ] {
        let r = p.query(sql);
        assert!(r.get("error").is_none(), "{r}");
    }
}

#[test]
fn quoted_enum_arrays_can_be_inserted_and_updated() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("CREATE SCHEMA IF NOT EXISTS live_enum_array");
    p.query("DROP TABLE IF EXISTS live_enum_array.t");
    p.query("DROP TYPE IF EXISTS live_enum_array.\"Mood Type\"");
    let r = p.query("CREATE TYPE live_enum_array.\"Mood Type\" AS ENUM ('sad','ok')");
    assert!(r.get("error").is_none(), "{r}");
    let r = p.query(
        "CREATE TABLE live_enum_array.t (id INT PRIMARY KEY, m live_enum_array.\"Mood Type\"[])",
    );
    assert!(r.get("error").is_none(), "{r}");
    let r = p.call(
        "insert_record",
        json!({"schema":"live_enum_array", "table":"t", "data":{"id":1,"m":["ok",null]}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let r = p.call("update_record", json!({"schema":"live_enum_array", "table":"t", "pk_map":{"id":1}, "col_name":"m", "new_val":["sad",null]}));
    assert_eq!(r["result"], 1, "{r}");
    let r = p.call("update_record", json!({"schema":"live_enum_array", "table":"t", "pk_map":{"id":1}, "col_name":"m", "new_val":["invalid"]}));
    assert!(r.get("error").is_some(), "{r}");
    let r = p.query("SELECT m FROM live_enum_array.t");
    assert_eq!(r["result"]["rows"], json!([[["sad", null]]]), "{r}");
}

#[test]
fn scalar_enum_named_like_an_array_can_be_inserted_and_updated() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("CREATE SCHEMA IF NOT EXISTS live_scalar_enum");
    p.query("DROP TABLE IF EXISTS live_scalar_enum.t");
    p.query("DROP TYPE IF EXISTS live_scalar_enum.array_state");
    let r = p.query("CREATE TYPE live_scalar_enum.array_state AS ENUM ('ok','pending')");
    assert!(r.get("error").is_none(), "{r}");
    let r = p.query(
        "CREATE TABLE live_scalar_enum.t (id INT PRIMARY KEY, state live_scalar_enum.array_state)",
    );
    assert!(r.get("error").is_none(), "{r}");
    // The catalog type CRUD looks up: a scalar enum, not an array type.
    let rows = rows_of(
        &mut p,
        "SELECT crdb_sql_type::STRING FROM information_schema.columns \
         WHERE table_schema = 'live_scalar_enum' AND table_name = 't' \
         AND column_name = 'state'",
    );
    let reported = rows[0][0].as_str().unwrap();
    assert!(reported.contains("array_state"), "{reported}");
    assert!(!reported.ends_with("[]"), "{reported}");
    let r = p.call(
        "insert_record",
        json!({"schema":"live_scalar_enum", "table":"t", "data":{"id":1,"state":"ok"}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT state FROM live_scalar_enum.t"),
        [json!(["ok"])]
    );
    let r = p.call("update_record", json!({"schema":"live_scalar_enum", "table":"t", "pk_map":{"id":1}, "col_name":"state", "new_val":"pending"}));
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT state FROM live_scalar_enum.t"),
        [json!(["pending"])]
    );
    p.query("DROP TABLE live_scalar_enum.t");
    p.query("DROP TYPE live_scalar_enum.array_state");
}

#[test]
fn every_value_type_survives_an_insert_and_a_read_back() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TYPE IF EXISTS live_c8_mood");
    p.query("CREATE TYPE live_c8_mood AS ENUM ('sad', 'happy')");
    fresh_table(
        &mut p,
        "live_c8",
        "id INT8 PRIMARY KEY, i2 INT2, d DECIMAL(30,3), f FLOAT8, b BOOL, s STRING, y BYTES, u UUID, j JSONB, \
         ts TIMESTAMPTZ, iv INTERVAL, ip INET, a INT8[], sa STRING[], m live_c8_mood",
    );
    let blob = "BLOB:3:application/octet-stream:AAH/"; // bytes 0x00 0x01 0xFF
    let r = p.call(
        "insert_record",
        json!({"table": "live_c8", "data": {
            "id": "1152921504606846977", "i2": 7, "d": "123456789012345678901234567.890", "f": "Infinity", "b": "t",
            "s": "it's \"quoted\"", "y": blob, "u": "DEADBEEF-0001-0203-0405-060708090A0B", "j": {"k": [1, 2]},
            "ts": "2024-03-05T12:30:45.5Z", "iv": "1 day 02:00:00", "ip": "10.0.0.0/24",
            "a": [1, null, 3], "sa": ["a b", "q\"x", "b\\s"], "m": "happy"}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let row = &rows_of(&mut p, "SELECT * FROM live_c8")[0];
    assert_eq!(row[0], "1152921504606846977");
    assert_eq!(row[1], 7);
    assert_eq!(row[2], "123456789012345678901234567.890");
    assert_eq!(row[3], "Infinity");
    assert_eq!(row[4], true);
    assert_eq!(row[5], "it's \"quoted\"");
    assert!(row[6].as_str().unwrap().starts_with("BLOB:3:"));
    assert_eq!(row[7], "deadbeef-0001-0203-0405-060708090a0b");
    assert_eq!(row[8], json!({"k": [1, 2]}));
    assert_eq!(row[9], "2024-03-05T12:30:45.5Z");
    assert_eq!(row[10], "1 day 02:00:00");
    assert_eq!(row[11], "10.0.0.0/24");
    assert_eq!(row[12], json!([1, null, 3]));
    assert_eq!(row[13], json!(["a b", "q\"x", "b\\s"]));
    assert_eq!(row[14], "happy");

    // The same types through update_record, keyed by the exact string key.
    let key = json!({"id": "1152921504606846977"});
    for (col, val, expect) in [
        ("d", json!("0.001"), json!("0.001")),
        ("m", json!("sad"), json!("sad")),
        ("a", json!([9]), json!([9])),
        ("j", json!({"x": true}), json!({"x": true})),
        ("b", json!(false), json!(false)),
        ("s", Value::Null, Value::Null),
    ] {
        let r = p.call(
            "update_record",
            json!({"table": "live_c8", "pk_map": key, "col_name": col, "new_val": val}),
        );
        assert_eq!(r["result"], 1, "{col}: {r}");
        assert_eq!(
            rows_of(&mut p, &format!("SELECT {col} FROM live_c8"))[0][0],
            expect,
            "{col}"
        );
    }
    p.query("DROP TABLE live_c8");
    p.query("DROP TYPE live_c8_mood");
}

#[test]
fn the_default_sentinel_resets_a_column_to_its_default() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_c9",
        "id INT8 PRIMARY KEY, status STRING DEFAULT 'new'",
    );
    p.query("INSERT INTO live_c9 VALUES (1, 'old')");
    let r = p.call("update_record", json!({"table": "live_c9", "pk_map": {"id": 1}, "col_name": "status", "new_val": "__USE_DEFAULT__"}));
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(rows_of(&mut p, "SELECT status FROM live_c9")[0][0], "new");
    // An insert with no columns takes every default.
    p.call(
        "insert_record",
        json!({"table": "live_c9", "data": {"id": 2}}),
    );
    assert_eq!(
        rows_of(&mut p, "SELECT status FROM live_c9 WHERE id = 2")[0][0],
        "new"
    );
    p.query("DROP TABLE live_c9");
}

#[test]
fn edits_work_on_a_connection_that_defaults_to_read_only() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_c10", "id INT8 PRIMARY KEY, v STRING");
    let (host, port) = live_node().unwrap();
    let uri = format!("cockroachdb://root@{host}:{port}/defaultdb?sslmode=disable&options=-c%20default_transaction_read_only%3Don");
    let mut conn = p.conn();
    conn["params"]["connection_uri"] = json!(uri);
    let connection = conn["params"].clone();

    // Proof the setup is real: a plain statement is refused by the server.
    let plain = p.call_with_connection(
        "execute_query",
        connection.clone(),
        json!({"query": "INSERT INTO live_c10 VALUES (1, 'x')"}),
    );
    assert!(
        plain["error"]["message"]
            .as_str()
            .unwrap()
            .contains("25006"),
        "{plain}"
    );

    // A driver-owned `BEGIN READ WRITE` transaction still saves the edit.
    let r = p.call_with_connection(
        "insert_record",
        connection.clone(),
        json!({"table": "live_c10", "data": {"id": 1, "v": "a"}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let r = p.call_with_connection(
        "update_record",
        connection.clone(),
        json!({"table": "live_c10", "pk_map": {"id": 1}, "col_name": "v", "new_val": "b"}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let r = p.call_with_connection(
        "delete_record",
        connection,
        json!({"table": "live_c10", "pk_map": {"id": 1}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    p.query("DROP TABLE live_c10");
}

#[test]
fn a_failed_write_leaves_the_connection_clean_for_the_next_one() {
    // One connection in the pool: if a failure left a transaction open, the
    // next edit would fail or run inside it.
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    fresh_table(&mut p, "live_c11", "id INT8 PRIMARY KEY, v STRING NOT NULL");
    p.call(
        "insert_record",
        json!({"table": "live_c11", "data": {"id": 1, "v": "a"}}),
    );
    let dup = p.call(
        "insert_record",
        json!({"table": "live_c11", "data": {"id": 1, "v": "b"}}),
    );
    assert!(
        dup["error"]["message"].as_str().unwrap().contains("23505"),
        "{dup}"
    );
    let null = p.call(
        "insert_record",
        json!({"table": "live_c11", "data": {"id": 2, "v": null}}),
    );
    assert!(
        null["error"]["message"].as_str().unwrap().contains("23502"),
        "{null}"
    );
    let bad = p.call(
        "insert_record",
        json!({"table": "live_c11", "data": {"id": "not-a-number", "v": "z"}}),
    );
    assert_eq!(bad["error"]["code"], -32602, "{bad}");

    let ok = p.call(
        "insert_record",
        json!({"table": "live_c11", "data": {"id": 3, "v": "c"}}),
    );
    assert_eq!(ok["result"], 1, "{ok}");
    assert_eq!(count(&mut p, "live_c11"), 2);
    p.query("DROP TABLE live_c11");
}

#[test]
fn the_schema_defaults_to_the_current_one_and_can_be_named() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP SCHEMA IF EXISTS live_c12s CASCADE");
    p.query("CREATE SCHEMA live_c12s");
    p.query("CREATE TABLE live_c12s.t (id INT8 PRIMARY KEY, v STRING)");
    let r = p.call(
        "insert_record",
        json!({"table": "t", "schema": "live_c12s", "data": {"id": 1, "v": "in-schema"}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT v FROM live_c12s.t")[0][0],
        "in-schema"
    );
    // Without a schema the table is looked up in `public`, where `t` does not exist.
    let r = p.call("insert_record", json!({"table": "t", "data": {"id": 2}}));
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("was not found"),
        "{r}"
    );
    p.query("DROP SCHEMA live_c12s CASCADE");
}

// ---- BLOBs ----------------------------------------------------------------

fn temp_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("live-blob-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

#[test]
fn scalar_blob_writes_refuse_previews_and_accept_full_values() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_scalar_blob", "id INT PRIMARY KEY, b BYTES");
    let r = p.query("INSERT INTO live_scalar_blob VALUES (1, decode(repeat('ab', 11000), 'hex'))");
    assert!(r.get("error").is_none(), "{r}");
    let preview = rows_of(&mut p, "SELECT b FROM live_scalar_blob")[0][0].clone();
    let r = p.call(
        "update_record",
        json!({"table":"live_scalar_blob", "pk_map":{"id":1}, "col_name":"b", "new_val":preview}),
    );
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("not a preview"),
        "{r}"
    );
    let full = p.call(
        "fetch_blob_as_data_url",
        json!({"table":"live_scalar_blob", "pk_map":{"id":1}, "col_name":"b"}),
    );
    assert!(full.get("error").is_none(), "{full}");
    let r = p.call(
        "insert_record",
        json!({"table":"live_scalar_blob", "data":{"id":2,"b":full["result"]}}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let rows = rows_of(&mut p, "SELECT length(b), b = decode(repeat('ab', 11000), 'hex') FROM live_scalar_blob ORDER BY id");
    assert_eq!(rows, vec![json!([11000, true]), json!([11000, true])]);
}

#[test]
fn blob_cells_can_be_previewed_and_saved_to_a_file() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_b1",
        "id INT8 PRIMARY KEY, data BYTES, label STRING",
    );
    let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let b64 = base64_of(&png);
    let wire = format!("BLOB:{}:image/png:{b64}", png.len());
    p.call(
        "insert_record",
        json!({"table": "live_b1", "data": {"id": 1, "data": wire, "label": "pic"}}),
    );
    p.call(
        "insert_record",
        json!({"table": "live_b1", "data": {"id": 2, "label": "no data"}}),
    );

    let r = p.call(
        "fetch_blob_as_data_url",
        json!({"table": "live_b1", "col_name": "data", "pk_map": {"id": 1}}),
    );
    assert_eq!(
        r["result"],
        format!("BLOB:{}:image/png:{b64}", png.len()),
        "{r}"
    );

    let path = temp_path("out.png");
    let r = p.call("save_blob_to_file", json!({"table": "live_b1", "col_name": "data", "pk_map": {"id": 1}, "file_path": path.display().to_string()}));
    assert!(r.get("error").is_none() && r["result"].is_null(), "{r}");
    assert_eq!(std::fs::read(&path).unwrap(), png);

    // Failure modes name the problem.
    let e = |r: &Value| {
        r["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let null = p.call(
        "fetch_blob_as_data_url",
        json!({"table": "live_b1", "col_name": "data", "pk_map": {"id": 2}}),
    );
    assert!(e(&null).contains("is NULL"), "{null}");
    let missing = p.call(
        "fetch_blob_as_data_url",
        json!({"table": "live_b1", "col_name": "data", "pk_map": {"id": 99}}),
    );
    assert!(e(&missing).contains("row not found"), "{missing}");
    let not_bytes = p.call(
        "fetch_blob_as_data_url",
        json!({"table": "live_b1", "col_name": "label", "pk_map": {"id": 1}}),
    );
    assert!(e(&not_bytes).contains("not BYTES"), "{not_bytes}");
    let no_key = p.call(
        "fetch_blob_as_data_url",
        json!({"table": "live_b1", "col_name": "data", "pk_map": {}}),
    );
    assert_eq!(no_key["error"]["code"], -32602, "{no_key}");
    let bad_path = p.call("save_blob_to_file", json!({"table": "live_b1", "col_name": "data", "pk_map": {"id": 1}, "file_path": "/no/such/dir/x.bin"}));
    assert!(e(&bad_path).contains("does not exist"), "{bad_path}");
    p.query("DROP TABLE live_b1");
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_picked_file_is_stored_as_bytes_and_respects_the_size_cap() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_b2", "id INT8 PRIMARY KEY, data BYTES");
    let file = temp_path("upload.bin");
    let content: Vec<u8> = (0..=255u8).collect();
    std::fs::write(&file, &content).unwrap();
    let file_ref = format!(
        "BLOB_FILE_REF:{}:application/octet-stream:{}",
        content.len(),
        file.display()
    );

    let r = p.call(
        "insert_record",
        json!({"table": "live_b2", "data": {"id": 1, "data": file_ref}, "max_blob_size": 1024}),
    );
    assert_eq!(r["result"], 1, "{r}");
    let back = p.call(
        "fetch_blob_as_data_url",
        json!({"table": "live_b2", "col_name": "data", "pk_map": {"id": 1}}),
    );
    assert!(
        back["result"].as_str().unwrap().starts_with("BLOB:256:"),
        "{back}"
    );

    // Over the host's cap: refused, and nothing is stored (not even the path as text).
    let r = p.call(
        "insert_record",
        json!({"table": "live_b2", "data": {"id": 2, "data": file_ref}, "max_blob_size": 100}),
    );
    assert!(
        r["error"]["message"].as_str().unwrap().contains("exceeds"),
        "{r}"
    );
    // Update from a picked file too.
    let r = p.call("update_record", json!({"table": "live_b2", "pk_map": {"id": 1}, "col_name": "data", "new_val": file_ref, "max_blob_size": 1024}));
    assert_eq!(r["result"], 1, "{r}");
    assert_eq!(count(&mut p, "live_b2"), 1);
    let missing = p.call(
        "insert_record",
        json!({"table": "live_b2", "data": {"id": 3, "data": "BLOB_FILE_REF:1:x/y:/no/such/file"}}),
    );
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot read"),
        "{missing}"
    );
    assert_eq!(count(&mut p, "live_b2"), 1);
    p.query("DROP TABLE live_b2");
    let _ = std::fs::remove_file(file);
}

/// Standard base64, enough for test data (no dependency in the test crate).
fn base64_of(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

// ---- Phase 5: DDL ----------------------------------------------------------
//
// The host asks for statements and then runs each one as its own `execute_query`
// call, with no session, so these tests do exactly that.

fn run_statements(p: &mut Plugin, reply: &Value) {
    let list = reply["result"]
        .as_array()
        .unwrap_or_else(|| panic!("expected a statement list: {reply}"));
    assert!(!list.is_empty(), "{reply}");
    for sql in list {
        let r = p.query(sql.as_str().unwrap());
        assert!(r.get("error").is_none(), "{sql}: {r}");
    }
}

fn column_of(p: &mut Plugin, table: &str, name: &str) -> Value {
    let cols = p.call("get_columns", json!({"table": table}));
    cols["result"]
        .as_array()
        .unwrap_or_else(|| panic!("{cols}"))
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no column {name} in {table}: {cols}"))
        .clone()
}

fn index_names(p: &mut Plugin, table: &str) -> Vec<String> {
    let r = p.call("get_indexes", json!({"table": table}));
    let mut names: Vec<String> = r["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect();
    names.dedup();
    names
}

fn pk_columns(p: &mut Plugin, table: &str) -> Vec<String> {
    rows_of(
        p,
        &format!(
            "SELECT kcu.column_name FROM information_schema.table_constraints tc \
             JOIN information_schema.key_column_usage kcu ON tc.constraint_name = kcu.constraint_name \
              AND tc.table_schema = kcu.table_schema AND tc.table_name = kcu.table_name \
             WHERE tc.constraint_type = 'PRIMARY KEY' AND tc.table_name = '{table}' AND kcu.column_name <> 'rowid' \
             ORDER BY kcu.ordinal_position"
        ),
    )
    .iter()
    .map(|r| r[0].as_str().unwrap().to_string())
    .collect()
}

fn drop_tables(p: &mut Plugin, names: &[&str]) {
    for n in names {
        p.query(&format!("DROP TABLE IF EXISTS {n} CASCADE"));
    }
}

fn error_text(r: &Value) -> String {
    r["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn major_version(p: &mut Plugin) -> u32 {
    let v = p.call("test_connection", json!({}));
    let text = v["result"]["version"].as_str().unwrap().to_string();
    let after = text.split(" v").nth(1).unwrap();
    after.split('.').next().unwrap().parse().unwrap()
}

#[test]
fn a_created_table_has_what_was_asked_for() {
    let Some(mut p) = Plugin::start() else { return };
    drop_tables(&mut p, &["live_d1"]);
    let reply = p.call(
        "get_create_table_sql",
        json!({"table_name": "live_d1", "columns": [
            {"name": "id", "data_type": "UUID", "is_nullable": false, "is_pk": true, "is_auto_increment": false, "default_value": "gen_random_uuid()"},
            {"name": "email", "data_type": "VARCHAR(255)", "is_nullable": false, "is_pk": false, "is_auto_increment": false, "default_value": null, "comment": "login address"},
            {"name": "created_at", "data_type": "TIMESTAMPTZ", "is_nullable": false, "is_pk": false, "is_auto_increment": false, "default_value": "now()"},
            {"name": "score", "data_type": "DECIMAL(10,2)", "is_nullable": true, "is_pk": false, "is_auto_increment": false, "default_value": null}]}),
    );
    run_statements(&mut p, &reply);

    let id = column_of(&mut p, "live_d1", "id");
    assert_eq!(
        (
            id["data_type"].as_str(),
            id["is_pk"].as_bool(),
            id["is_nullable"].as_bool()
        ),
        (Some("UUID"), Some(true), Some(false))
    );
    assert_eq!(id["default_value"], "gen_random_uuid()");
    let email = column_of(&mut p, "live_d1", "email");
    assert_eq!(
        (
            email["data_type"].as_str(),
            email["character_maximum_length"].as_i64()
        ),
        (Some("VARCHAR"), Some(255))
    );
    assert_eq!(email["comment"], "login address");
    let score = column_of(&mut p, "live_d1", "score");
    assert_eq!(
        (
            score["numeric_precision"].as_i64(),
            score["numeric_scale"].as_i64(),
            score["is_nullable"].as_bool()
        ),
        (Some(10), Some(2), Some(true))
    );
    assert_eq!(
        column_of(&mut p, "live_d1", "created_at")["default_value"],
        "now()"
    );
    // The primary key constraint is named after the table, as CockroachDB names it.
    assert_eq!(index_names(&mut p, "live_d1"), ["live_d1_pkey"]);
    // The defaults work: only the required columns are given.
    p.call(
        "insert_record",
        json!({"table": "live_d1", "data": {"email": "a@x.com"}}),
    );
    let row = &rows_of(&mut p, "SELECT id, created_at FROM live_d1")[0];
    assert!(row[0].as_str().unwrap().len() == 36 && row[1].is_string());
    drop_tables(&mut p, &["live_d1"]);
}

#[test]
fn collated_string_columns_are_created_and_malformed_types_are_refused() {
    let Some(mut p) = Plugin::start() else { return };
    drop_tables(&mut p, &["live_collation"]);
    // The generator preserves both the quoted hyphenated locale and the
    // ordinary one, and the generated DDL executes as-is.
    let reply = p.call(
        "get_create_table_sql",
        json!({"schema": "public", "table_name": "live_collation", "columns": [
            {"name": "id", "data_type": "INT8", "is_nullable": false, "is_pk": true},
            {"name": "b", "data_type": "STRING COLLATE \"en-US\"", "is_nullable": true, "is_pk": false},
            {"name": "c", "data_type": "STRING COLLATE en", "is_nullable": true, "is_pk": false}]}),
    );
    let generated = reply["result"][0].as_str().unwrap_or_default().to_string();
    assert!(generated.contains("STRING COLLATE \"en-US\""), "{reply}");
    assert!(generated.contains("STRING COLLATE en"), "{reply}");
    run_statements(&mut p, &reply);
    let shown = rows_of(&mut p, "SHOW CREATE TABLE live_collation")[0][1]
        .as_str()
        .unwrap_or_default()
        .to_string();
    // v24.3 renders the locale as en_US in SHOW CREATE TABLE.
    assert!(
        shown.contains("en-US") || shown.contains("en_US"),
        "{shown}"
    );
    // Malformed declarations are a validation error through the RPC, not SQL.
    for bad_type in [
        "STRING COLLATE \"en-US\" extra",
        "STRING COLLATE en-US",
        "STRING COLLATE \"en-US\"; DROP TABLE live_collation",
    ] {
        let r = p.call(
            "get_create_table_sql",
            json!({"schema": "public", "table_name": "live_collation_bad", "columns": [
                {"name": "b", "data_type": bad_type, "is_nullable": true, "is_pk": false}]}),
        );
        assert_eq!(r["error"]["code"], -32602, "{bad_type}: {r}");
    }
    drop_tables(&mut p, &["live_collation"]);
}

#[test]
fn serial_and_composite_keys_and_the_no_key_warning() {
    let Some(mut p) = Plugin::start() else { return };
    drop_tables(&mut p, &["live_d2", "live_d2b", "live_d2c"]);
    let serial = p.call("get_create_table_sql", json!({"table_name": "live_d2", "columns": [
        {"name": "n", "data_type": "INT8", "is_nullable": false, "is_pk": true, "is_auto_increment": true},
        {"name": "small", "data_type": "INT4", "is_nullable": true, "is_pk": false, "is_auto_increment": false}]}));
    run_statements(&mut p, &serial);
    assert_eq!(
        column_of(&mut p, "live_d2", "n")["default_value"],
        "unique_rowid()"
    );
    assert_eq!(column_of(&mut p, "live_d2", "n")["is_auto_increment"], true);
    p.call(
        "insert_record",
        json!({"table": "live_d2", "data": {"small": 1}}),
    );
    assert_eq!(count(&mut p, "live_d2"), 1);

    let composite = p.call(
        "get_create_table_sql",
        json!({"table_name": "live_d2b", "columns": [
        {"name": "a", "data_type": "INT8", "is_nullable": false, "is_pk": true},
        {"name": "b", "data_type": "STRING", "is_nullable": false, "is_pk": true},
        {"name": "v", "data_type": "STRING", "is_nullable": true, "is_pk": false}]}),
    );
    run_statements(&mut p, &composite);
    assert_eq!(pk_columns(&mut p, "live_d2b"), ["a", "b"]);

    // No primary key: still generated, with a warning; CockroachDB adds the hidden rowid.
    let none = p.call("get_create_table_sql", json!({"table_name": "live_d2c", "columns": [{"name": "a", "data_type": "INT8", "is_nullable": true, "is_pk": false}]}));
    assert!(
        none["result"][0]
            .as_str()
            .unwrap()
            .starts_with("-- Warning: no primary key"),
        "{none}"
    );
    run_statements(&mut p, &none);
    assert_eq!(rows_of(&mut p, "SELECT count(*) FROM information_schema.columns WHERE table_name = 'live_d2c' AND column_name = 'rowid'")[0][0], 1);
    drop_tables(&mut p, &["live_d2", "live_d2b", "live_d2c"]);
}

#[test]
fn creating_a_table_from_metadata_keeps_its_sequence_default() {
    let Some(mut p) = Plugin::start() else { return };
    drop_tables(&mut p, &["live_seq_source", "live_seq_copy"]);
    for sql in ["DROP SEQUENCE IF EXISTS live_shared_seq", "CREATE SEQUENCE live_shared_seq START 100 INCREMENT 10", "CREATE TABLE live_seq_source (id INT8 PRIMARY KEY DEFAULT nextval('public.live_shared_seq'))"] {
        let r = p.query(sql);
        assert!(r.get("error").is_none(), "{r}");
    }
    let cols = p.call("get_columns", json!({"table":"live_seq_source"}));
    assert_eq!(cols["result"][0]["is_auto_increment"], true, "{cols}");
    let reply = p.call(
        "get_create_table_sql",
        json!({"table_name":"live_seq_copy", "columns":cols["result"]}),
    );
    run_statements(&mut p, &reply);
    for (table, id) in [("live_seq_source", 100), ("live_seq_copy", 110)] {
        assert_eq!(
            rows_of(
                &mut p,
                &format!("INSERT INTO {table} DEFAULT VALUES RETURNING id")
            ),
            vec![json!([id])]
        );
    }
}

#[test]
fn added_columns_arrive_with_their_type_default_and_comment() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_d3", "id INT8 PRIMARY KEY");
    p.query("INSERT INTO live_d3 VALUES (1), (2)");
    let reply = p.call("get_add_column_sql", json!({"table": "live_d3", "column": {
        "name": "status", "data_type": "STRING", "is_nullable": false, "is_pk": false, "default_value": "'new'", "comment": "workflow state"}}));
    run_statements(&mut p, &reply);
    let c = column_of(&mut p, "live_d3", "status");
    assert_eq!(
        (c["is_nullable"].as_bool(), c["comment"].as_str()),
        (Some(false), Some("workflow state"))
    );
    assert_eq!(
        rows_of(&mut p, "SELECT DISTINCT status FROM live_d3")[0][0],
        "new",
        "existing rows take the default"
    );

    // An auto-increment integer becomes a serial.
    let serial = p.call("get_add_column_sql", json!({"table": "live_d3", "column": {"name": "seq", "data_type": "INT8", "is_nullable": false, "is_auto_increment": true}}));
    run_statements(&mut p, &serial);
    assert_eq!(
        column_of(&mut p, "live_d3", "seq")["default_value"],
        "unique_rowid()"
    );
    p.query("DROP TABLE live_d3");
}

#[test]
fn a_new_primary_key_column_extends_the_key_or_replaces_the_hidden_rowid() {
    let Some(mut p) = Plugin::start() else { return };
    // A table that already has a key: the new column joins it (composite).
    fresh_table(&mut p, "live_d4", "id INT8 PRIMARY KEY, v STRING");
    p.query("INSERT INTO live_d4 VALUES (1, 'a')");
    let reply = p.call("get_add_column_sql", json!({"table": "live_d4", "column": {"name": "tenant", "data_type": "INT8", "is_nullable": false, "is_pk": true, "default_value": "0"}}));
    assert_eq!(
        reply["result"].as_array().unwrap().len(),
        2,
        "add the column, then alter the key: {reply}"
    );
    run_statements(&mut p, &reply);
    assert_eq!(pk_columns(&mut p, "live_d4"), ["id", "tenant"]);
    assert_eq!(
        count(&mut p, "live_d4"),
        1,
        "existing data survives the key change"
    );

    // A table keyed by the hidden rowid: the new column becomes the whole key.
    fresh_table(&mut p, "live_d4b", "name STRING");
    p.query("INSERT INTO live_d4b VALUES ('x')");
    let reply = p.call("get_add_column_sql", json!({"table": "live_d4b", "column": {"name": "id", "data_type": "INT8", "is_nullable": false, "is_pk": true, "default_value": "1"}}));
    run_statements(&mut p, &reply);
    assert_eq!(pk_columns(&mut p, "live_d4b"), ["id"]);
    drop_tables(&mut p, &["live_d4", "live_d4b"]);
}

#[test]
fn generated_rename_keeps_spaces_in_quoted_names() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP TABLE IF EXISTS public.\" live rename \"");
    let r =
        p.query("CREATE TABLE public.\" live rename \" (id INT PRIMARY KEY, \" padded \" STRING)");
    assert!(r.get("error").is_none(), "{r}");
    let ddl = p.call("get_alter_column_sql", json!({"schema":"public", "table":" live rename ", "old_column":{"name":" padded ","data_type":"STRING"}, "new_column":{"name":" renamed ","data_type":"STRING"}}));
    assert_eq!(
        ddl["result"],
        json!([
            "ALTER TABLE \"public\".\" live rename \" RENAME COLUMN \" padded \" TO \" renamed \""
        ])
    );
    let r = p.query(ddl["result"][0].as_str().unwrap());
    assert!(r.get("error").is_none(), "{r}");
    let r = p.query("SELECT \" renamed \" FROM public.\" live rename \"");
    assert_eq!(r["result"]["columns"], json!([" renamed "]), "{r}");
}

#[test]
fn altering_a_column_renames_retypes_and_changes_constraints() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_d5",
        "id INT8 PRIMARY KEY, name VARCHAR(50) NOT NULL DEFAULT 'x', note STRING",
    );
    p.query("INSERT INTO live_d5 (id, name) VALUES (1, 'a')");
    let old = json!({"name": "name", "data_type": "VARCHAR(50)", "is_nullable": false, "is_pk": false, "default_value": "'x'"});
    let new = json!({"name": "title", "data_type": "VARCHAR(100)", "is_nullable": true, "is_pk": false, "default_value": null, "comment": "display name"});
    let reply = p.call(
        "get_alter_column_sql",
        json!({"table": "live_d5", "old_column": old, "new_column": new}),
    );
    assert_eq!(reply["result"].as_array().unwrap().len(), 5, "{reply}");
    run_statements(&mut p, &reply);
    let c = column_of(&mut p, "live_d5", "title");
    assert_eq!(c["character_maximum_length"], 100);
    assert_eq!(
        (
            c["is_nullable"].as_bool(),
            c["default_value"].is_null(),
            c["comment"].as_str()
        ),
        (Some(true), true, Some("display name"))
    );
    assert_eq!(
        rows_of(&mut p, "SELECT title FROM live_d5")[0][0],
        "a",
        "the data is kept"
    );

    // Setting and clearing the other attributes, and clearing a comment.
    let back = json!({"name": "title", "data_type": "VARCHAR(100)", "is_nullable": false, "is_pk": false, "default_value": "'y'"});
    let reply = p.call(
        "get_alter_column_sql",
        json!({"table": "live_d5", "old_column": new, "new_column": back}),
    );
    run_statements(&mut p, &reply);
    let c = column_of(&mut p, "live_d5", "title");
    assert_eq!(
        (
            c["is_nullable"].as_bool(),
            c["default_value"].as_str(),
            c["comment"].is_null()
        ),
        (Some(false), Some("'y'"), true)
    );

    // Nothing to do is reported, not turned into an empty statement.
    let same = p.call(
        "get_alter_column_sql",
        json!({"table": "live_d5", "old_column": back, "new_column": back}),
    );
    assert!(error_text(&same).contains("No changes detected"), "{same}");
    p.query("DROP TABLE live_d5");
}

#[test]
fn type_changes_that_keep_the_data_shape_run_in_place_on_every_release() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(
        &mut p,
        "live_d6",
        "id INT8 PRIMARY KEY, ts TIMESTAMP, j JSON, d DECIMAL(10,2), s VARCHAR(10)",
    );
    p.query("INSERT INTO live_d6 VALUES (1, '2024-01-01 10:00:00', '{\"a\":1}', 1.50, 'abc')");
    for (name, from, to) in [
        ("ts", "TIMESTAMP", "TIMESTAMPTZ"),
        ("j", "JSON", "JSONB"),
        ("d", "DECIMAL(10,2)", "DECIMAL(12,2)"),
        ("s", "VARCHAR(10)", "VARCHAR(40)"),
    ] {
        let reply = p.call(
            "get_alter_column_sql",
            json!({"table": "live_d6",
            "old_column": {"name": name, "data_type": from, "is_nullable": true, "is_pk": false},
            "new_column": {"name": name, "data_type": to, "is_nullable": true, "is_pk": false}}),
        );
        assert_eq!(
            reply["result"].as_array().unwrap().len(),
            1,
            "{name}: {reply}"
        );
        assert!(
            !reply["result"][0].as_str().unwrap().contains("USING"),
            "{name}: no conversion needed"
        );
        run_statements(&mut p, &reply);
    }
    assert_eq!(
        column_of(&mut p, "live_d6", "s")["character_maximum_length"],
        40
    );
    assert_eq!(rows_of(&mut p, "SELECT s FROM live_d6")[0][0], "abc");
    p.query("DROP TABLE live_d6");
}

#[test]
fn converting_a_column_needs_using_and_on_v24_3_the_experimental_setting() {
    let Some(mut p) = Plugin::start() else { return };
    let major = major_version(&mut p);
    fresh_table(&mut p, "live_d7", "id INT8 PRIMARY KEY, n INT8, s STRING");
    p.query("INSERT INTO live_d7 VALUES (1, 42, '7')");
    for (col, from, to, expected) in [
        ("n", "INT8", "STRING", json!("42")),
        ("s", "STRING", "INT8", json!(7)),
    ] {
        let reply = p.call(
            "get_alter_column_sql",
            json!({"table": "live_d7",
            "old_column": {"name": col, "data_type": from, "is_nullable": true, "is_pk": false},
            "new_column": {"name": col, "data_type": to, "is_nullable": true, "is_pk": false}}),
        );
        let sql = reply["result"][0].as_str().unwrap();
        assert!(
            sql.contains(&format!("USING \"{col}\"::{to}")) && sql.starts_with("--"),
            "{sql}"
        );
        let r = p.query(sql);
        if r.get("error").is_none() {
            assert_eq!(
                rows_of(&mut p, &format!("SELECT {col} FROM live_d7"))[0][0],
                expected,
                "converted data"
            );
        } else {
            // v24.3 refuses without the setting, and the server's own error names it.
            assert!(major < 25, "a release this new needs no setting: {r}");
            assert!(
                error_text(&r).contains("enable_experimental_alter_column_type_general"),
                "{r}"
            );
        }
    }
    p.query("DROP TABLE live_d7");
}

#[test]
fn type_conversion_drops_a_replaced_or_removed_default_first() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_retype_default";
    fresh_table(
        &mut p,
        table,
        "id INT PRIMARY KEY, v STRING DEFAULT '5', w STRING DEFAULT '5'",
    );
    assert!(p
        .query("INSERT INTO live_retype_default VALUES (1, '7', '8')")
        .get("error")
        .is_none());
    let old = major_version(&mut p) < 25;
    for (name, default) in [("v", Some("6")), ("w", None)] {
        let reply = p.call("get_alter_column_sql", json!({"table":table, "old_column":{"name":name,"data_type":"STRING","default_value":"'5'"}, "new_column":{"name":name,"data_type":"INT8","default_value":default}}));
        let mut sql: Vec<_> = reply["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        assert!(sql[0].contains("DROP DEFAULT"), "{reply}");
        if old {
            sql.insert(
                0,
                "SET enable_experimental_alter_column_type_general = true",
            );
        }
        let batch = p.call("execute_query_batch", json!({"queries":sql}));
        assert!(
            batch["result"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["error"].is_null()),
            "{batch}"
        );
    }
    assert!(p
        .query("INSERT INTO live_retype_default (id) VALUES (2)")
        .get("error")
        .is_none());
    assert_eq!(
        rows_of(&mut p, "SELECT v, w FROM live_retype_default ORDER BY id"),
        vec![json!([7, 8]), json!([6, null])]
    );
}

#[test]
fn type_conversion_distinguishes_case_sensitive_enums() {
    let Some(mut p) = Plugin::start() else { return };
    let schema = "live_quoted_retype";
    for sql in [
        r#"DROP SCHEMA IF EXISTS live_quoted_retype CASCADE"#,
        r#"CREATE SCHEMA live_quoted_retype"#,
        r#"CREATE TYPE live_quoted_retype."Mood" AS ENUM ('ok')"#,
        r#"CREATE TYPE live_quoted_retype."mood" AS ENUM ('ok')"#,
        r#"CREATE TABLE live_quoted_retype.t (id INT PRIMARY KEY, v live_quoted_retype."Mood")"#,
        "INSERT INTO live_quoted_retype.t VALUES (1,'ok')",
    ] {
        let r = p.query(sql);
        assert!(r.get("error").is_none(), "{r}");
    }
    let reply = p.call("get_alter_column_sql", json!({"schema":schema,"table":"t", "old_column":{"name":"v","data_type":r#"live_quoted_retype."Mood""#}, "new_column":{"name":"v","data_type":r#"live_quoted_retype."mood""#}}));
    let mut sql = vec![reply["result"][0].as_str().unwrap()];
    if major_version(&mut p) < 25 {
        sql.insert(
            0,
            "SET enable_experimental_alter_column_type_general = true",
        );
    }
    let batch = p.call("execute_query_batch", json!({"queries":sql}));
    assert!(
        batch["result"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["error"].is_null()),
        "{batch}"
    );
    assert_eq!(
        rows_of(
            &mut p,
            "SELECT v::STRING, pg_typeof(v)::STRING IN ('mood', 'live_quoted_retype.mood') FROM live_quoted_retype.t"
        ),
        vec![json!(["ok", true])]
    );
}

#[test]
fn an_index_name_used_by_two_tables_drops_only_the_named_one() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_d8a", "id INT8 PRIMARY KEY, c STRING");
    fresh_table(&mut p, "live_d8b", "id INT8 PRIMARY KEY, c STRING");
    for t in ["live_d8a", "live_d8b"] {
        let reply = p.call("get_create_index_sql", json!({"table": t, "index_name": "idx_c", "columns": ["c"], "is_unique": t == "live_d8a"}));
        assert_eq!(reply["result"].as_array().unwrap().len(), 1);
        run_statements(&mut p, &reply);
    }
    let a = p.call("get_indexes", json!({"table": "live_d8a"}));
    assert_eq!(
        a["result"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == "idx_c")
            .unwrap()["is_unique"],
        true
    );

    let r = p.call(
        "drop_index",
        json!({"table": "live_d8a", "index_name": "idx_c"}),
    );
    assert!(r.get("error").is_none() && r["result"].is_null(), "{r}");
    assert!(!index_names(&mut p, "live_d8a").contains(&"idx_c".to_string()));
    assert!(
        index_names(&mut p, "live_d8b").contains(&"idx_c".to_string()),
        "the other table's index of the same name must survive"
    );
    drop_tables(&mut p, &["live_d8a", "live_d8b"]);
}

#[test]
fn an_index_behind_a_referenced_unique_constraint_is_not_dropped_silently() {
    let Some(mut p) = Plugin::start() else { return };
    drop_tables(&mut p, &["live_d9b", "live_d9a"]);
    p.query("CREATE TABLE live_d9a (id INT8 PRIMARY KEY, email STRING UNIQUE)");
    p.query("CREATE TABLE live_d9b (id INT8 PRIMARY KEY, e STRING REFERENCES live_d9a (email))");
    let r = p.call(
        "drop_index",
        json!({"table": "live_d9a", "index_name": "live_d9a_email_key"}),
    );
    let msg = error_text(&r);
    assert!(
        msg.contains("2BP01") && msg.contains("Nothing was dropped") && msg.contains("CASCADE"),
        "{r}"
    );
    assert!(index_names(&mut p, "live_d9a").contains(&"live_d9a_email_key".to_string()));
    let fk = p.call("get_foreign_keys", json!({"table": "live_d9b"}));
    assert_eq!(
        fk["result"].as_array().unwrap().len(),
        1,
        "the foreign key is untouched"
    );
    drop_tables(&mut p, &["live_d9b", "live_d9a"]);
}

#[test]
fn foreign_keys_are_created_with_their_actions_and_dropped_by_name() {
    let Some(mut p) = Plugin::start() else { return };
    drop_tables(&mut p, &["live_d10b", "live_d10a"]);
    p.query("CREATE TABLE live_d10a (id INT8 PRIMARY KEY)");
    p.query("CREATE TABLE live_d10b (id INT8 PRIMARY KEY, a_id INT8)");
    let reply = p.call("get_create_foreign_key_sql", json!({"table": "live_d10b", "fk_name": "fk_a", "column": "a_id", "ref_table": "live_d10a", "ref_column": "id", "on_delete": "cascade", "on_update": "NO ACTION"}));
    run_statements(&mut p, &reply);
    let fk = &p.call("get_foreign_keys", json!({"table": "live_d10b"}))["result"][0];
    assert_eq!(
        (
            fk["name"].as_str(),
            fk["ref_table"].as_str(),
            fk["on_delete"].as_str(),
            fk["on_update"].as_str()
        ),
        (
            Some("fk_a"),
            Some("live_d10a"),
            Some("CASCADE"),
            Some("NO ACTION")
        )
    );

    // An action that is not one of the five is refused before any SQL is built.
    let bad = p.call("get_create_foreign_key_sql", json!({"table": "live_d10b", "fk_name": "x", "column": "a_id", "ref_table": "live_d10a", "ref_column": "id", "on_delete": "CASCADE; DROP TABLE live_d10a"}));
    assert_eq!(bad["error"]["code"], -32602, "{bad}");

    let r = p.call(
        "drop_foreign_key",
        json!({"table": "live_d10b", "fk_name": "fk_a"}),
    );
    assert!(r.get("error").is_none() && r["result"].is_null(), "{r}");
    assert_eq!(
        p.call("get_foreign_keys", json!({"table": "live_d10b"}))["result"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    drop_tables(&mut p, &["live_d10b", "live_d10a"]);
}

#[test]
fn views_can_be_created_replaced_and_dropped() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP VIEW IF EXISTS live_v1");
    fresh_table(&mut p, "live_v0", "id INT8 PRIMARY KEY, name STRING");
    p.query("INSERT INTO live_v0 VALUES (1, 'a')");

    let r = p.call(
        "create_view",
        json!({"view_name": "live_v1", "definition": "SELECT id, name FROM live_v0;"}),
    );
    assert!(r.get("error").is_none() && r["result"].is_null(), "{r}");
    assert!(p.call("get_views", json!({}))["result"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["name"] == "live_v1"));
    let dup = p.call(
        "create_view",
        json!({"view_name": "live_v1", "definition": "SELECT 1"}),
    );
    assert!(error_text(&dup).contains("already exists"), "{dup}");

    // Appending a column replaces the view in place.
    let r = p.call("alter_view", json!({"view_name": "live_v1", "definition": "SELECT id, name, id + 1 AS next FROM live_v0"}));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT * FROM live_v1")[0],
        json!([1, "a", 2])
    );

    // Dropping a column cannot be done in place: the view is dropped and created again.
    let r = p.call(
        "alter_view",
        json!({"view_name": "live_v1", "definition": "SELECT name FROM live_v0"}),
    );
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(rows_of(&mut p, "SELECT * FROM live_v1")[0], json!(["a"]));

    let r = p.call("drop_view", json!({"view_name": "live_v1"}));
    assert!(r.get("error").is_none() && r["result"].is_null(), "{r}");
    assert!(!p.call("get_views", json!({}))["result"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["name"] == "live_v1"));
    // Dropping a view that is already gone is not an error.
    assert!(p
        .call("drop_view", json!({"view_name": "live_v1"}))
        .get("error")
        .is_none());
    p.query("DROP TABLE live_v0");
}

#[test]
fn recreating_an_incompatible_view_preserves_its_comment() {
    let Some(mut p) = Plugin::start() else { return };
    let view = "Live Commented View";
    for sql in [
        "DROP VIEW IF EXISTS live_comment_dependent",
        r#"DROP VIEW IF EXISTS "Live Commented View""#,
        r#"CREATE VIEW "Live Commented View" AS SELECT 1 AS a, 2 AS b"#,
    ] {
        let r = p.query(sql);
        assert!(r.get("error").is_none(), "{r}");
    }
    let comment = r"it's quoted; a \ slash";
    let r = p.query(r#"COMMENT ON VIEW "Live Commented View" IS $$it's quoted; a \ slash$$"#);
    if r.get("error").is_some() {
        assert!(major_version(&mut p) < 26, "{r}");
        return; // The uncommented fallback is covered on these releases too.
    }
    let r = p.call(
        "alter_view",
        json!({"view_name":view,"definition":"SELECT 6 AS a"}),
    );
    assert!(r.get("error").is_none(), "{r}");
    let read = r#"SELECT a, obj_description('public."Live Commented View"'::REGCLASS::OID, 'pg_class') FROM "Live Commented View""#;
    assert_eq!(rows_of(&mut p, read), vec![json!([6, comment])]);

    // A failed swap cleans up the staging view and leaves the original intact.
    let r = p.query(r#"CREATE VIEW live_comment_dependent AS SELECT a FROM "Live Commented View""#);
    assert!(r.get("error").is_none(), "{r}");
    let r = p.call(
        "alter_view",
        json!({"view_name":view,"definition":"SELECT 'new' AS a"}),
    );
    assert!(r.get("error").is_some(), "{r}");
    assert_eq!(rows_of(&mut p, read), vec![json!([6, comment])]);
    assert_eq!(rows_of(&mut p, "SELECT count(*) FROM information_schema.views WHERE left(table_name, 15) = 'tabularis_view_'"), vec![json!([0])]);
    p.query("DROP VIEW live_comment_dependent");
    p.query(r#"DROP VIEW "Live Commented View""#);
}

#[test]
fn a_view_that_fails_to_replace_keeps_its_old_definition() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    p.query("DROP VIEW IF EXISTS live_v2");
    fresh_table(&mut p, "live_v2t", "id INT8 PRIMARY KEY, name STRING");
    p.query("INSERT INTO live_v2t VALUES (1, 'a')");
    p.call(
        "create_view",
        json!({"view_name": "live_v2", "definition": "SELECT id, name FROM live_v2t"}),
    );

    // A syntax error, once for the in-place path...
    let bad = p.call(
        "alter_view",
        json!({"view_name": "live_v2", "definition": "SELEKT 1"}),
    );
    assert!(error_text(&bad).contains("syntax error"), "{bad}");
    // ...and once where the drop-and-create path is taken (a dropped column), where the
    // transaction must roll the DROP back.
    let bad = p.call(
        "alter_view",
        json!({"view_name": "live_v2", "definition": "SELECT name FROM live_v2t WHERE nope = 1"}),
    );
    assert!(bad.get("error").is_some(), "{bad}");
    assert_eq!(
        rows_of(&mut p, "SELECT * FROM live_v2")[0],
        json!([1, "a"]),
        "the old view survives both failures"
    );
    // With one connection in the pool, a failure must not have left a transaction behind.
    assert_eq!(count(&mut p, "live_v2t"), 1);

    // A view another view depends on cannot be dropped and recreated; nothing changes.
    p.call(
        "create_view",
        json!({"view_name": "live_v2d", "definition": "SELECT id FROM live_v2"}),
    );
    let blocked = p.call(
        "alter_view",
        json!({"view_name": "live_v2", "definition": "SELECT name FROM live_v2t"}),
    );
    assert!(blocked.get("error").is_some(), "{blocked}");
    assert_eq!(rows_of(&mut p, "SELECT * FROM live_v2")[0], json!([1, "a"]));
    p.call("drop_view", json!({"view_name": "live_v2d"}));
    p.call("drop_view", json!({"view_name": "live_v2"}));
    p.query("DROP TABLE live_v2t");
}

#[test]
fn text_that_could_carry_sql_is_refused_before_any_statement_exists() {
    let Some(mut p) = Plugin::start() else { return };
    fresh_table(&mut p, "live_d11", "id INT8 PRIMARY KEY");
    let attempts = [
        p.call("get_add_column_sql", json!({"table": "live_d11", "column": {"name": "x", "data_type": "INT8); DROP TABLE live_d11; --", "is_nullable": true}})),
        p.call("get_add_column_sql", json!({"table": "live_d11", "column": {"name": "x", "data_type": "INT8", "is_nullable": true, "default_value": "1; DROP TABLE live_d11"}})),
        p.call("get_create_table_sql", json!({"table_name": "live_d11x", "columns": [{"name": "a", "data_type": "STRING", "default_value": "'x' -- c"}]})),
        p.call("create_view", json!({"view_name": "live_v3", "definition": "SELECT 1; DROP TABLE live_d11"})),
        p.call("alter_view", json!({"view_name": "live_v3", "definition": "SELECT 1 /* open"})),
    ];
    for r in &attempts {
        assert_eq!(r["error"]["code"], -32602, "{r}");
    }
    assert_eq!(count(&mut p, "live_d11"), 0, "the table is still there");
    // Hostile names are quoted, not interpreted.
    let r = p.call("get_create_index_sql", json!({"table": "live_d11", "index_name": "i\"; DROP TABLE live_d11; --", "columns": ["id"]}));
    assert!(
        r["result"][0]
            .as_str()
            .unwrap()
            .contains("\"i\"\"; DROP TABLE live_d11; --\""),
        "{r}"
    );
    p.query("DROP TABLE live_d11");
}

#[test]
fn a_failed_ddl_call_leaves_the_connection_clean_for_the_next() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    fresh_table(&mut p, "live_d12", "id INT8 PRIMARY KEY");
    let missing = p.call(
        "drop_index",
        json!({"table": "live_d12", "index_name": "no_such_index"}),
    );
    assert!(missing.get("error").is_some(), "{missing}");
    let missing_fk = p.call(
        "drop_foreign_key",
        json!({"table": "live_d12", "fk_name": "no_such_fk"}),
    );
    assert!(missing_fk.get("error").is_some(), "{missing_fk}");
    let ok = p.call(
        "create_view",
        json!({"view_name": "live_v4", "definition": "SELECT id FROM live_d12"}),
    );
    assert!(ok.get("error").is_none(), "{ok}");
    p.call("drop_view", json!({"view_name": "live_v4"}));
    p.query("DROP TABLE live_d12");
}

#[test]
fn the_schema_defaults_to_the_current_one_and_can_be_named_for_ddl() {
    let Some(mut p) = Plugin::start() else { return };
    p.query("DROP SCHEMA IF EXISTS live_d13s CASCADE");
    p.query("CREATE SCHEMA live_d13s");
    let reply = p.call("get_create_table_sql", json!({"table_name": "t", "schema": "live_d13s", "columns": [{"name": "id", "data_type": "INT8", "is_nullable": false, "is_pk": true}]}));
    assert!(
        reply["result"][0]
            .as_str()
            .unwrap()
            .contains("\"live_d13s\".\"t\""),
        "{reply}"
    );
    run_statements(&mut p, &reply);
    assert_eq!(rows_of(&mut p, "SELECT count(*) FROM live_d13s.t")[0][0], 0);
    // No schema named: the session's current schema, `public`.
    let reply = p.call(
        "get_create_table_sql",
        json!({"table_name": "t", "columns": [{"name": "id", "data_type": "INT8", "is_pk": true}]}),
    );
    assert!(
        reply["result"][0]
            .as_str()
            .unwrap()
            .contains("\"public\".\"t\""),
        "{reply}"
    );
    p.query("DROP SCHEMA live_d13s CASCADE");
}

#[test]
fn a_view_query_resolves_unqualified_names_in_the_schema_it_is_created_in() {
    // A user working in a schema writes `FROM customers`, not `FROM schema.customers`.
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    p.query("DROP SCHEMA IF EXISTS live_vs CASCADE");
    p.query("CREATE SCHEMA live_vs");
    p.query("CREATE TABLE live_vs.customers (id INT8 PRIMARY KEY, name STRING)");
    p.query("INSERT INTO live_vs.customers VALUES (1, 'a')");

    let r = p.call("create_view", json!({"schema": "live_vs", "view_name": "names", "definition": "SELECT id, name FROM customers"}));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT * FROM live_vs.names")[0],
        json!([1, "a"])
    );

    // In place (a column appended) and by drop-and-create (a column dropped).
    let r = p.call("alter_view", json!({"schema": "live_vs", "view_name": "names", "definition": "SELECT id, name, id + 1 AS next FROM customers"}));
    assert!(r.get("error").is_none(), "{r}");
    let r = p.call("alter_view", json!({"schema": "live_vs", "view_name": "names", "definition": "SELECT name FROM customers"}));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(
        rows_of(&mut p, "SELECT * FROM live_vs.names")[0],
        json!(["a"])
    );

    // The search path was only for those calls: the single pooled connection is back to its default.
    let path = rows_of(&mut p, "SHOW search_path");
    assert!(
        !path[0][0].as_str().unwrap().contains("live_vs"),
        "the search path leaked: {path:?}"
    );
    // And a failing call does not leave it set either.
    let bad = p.call("create_view", json!({"schema": "live_vs", "view_name": "broken", "definition": "SELECT x FROM no_such_table"}));
    assert!(bad.get("error").is_some(), "{bad}");
    let path = rows_of(&mut p, "SHOW search_path");
    assert!(
        !path[0][0].as_str().unwrap().contains("live_vs"),
        "the search path leaked after a failure: {path:?}"
    );
    p.query("DROP SCHEMA live_vs CASCADE");
}

#[test]
fn explain_parses_a_join_into_a_tree() {
    let sql = format!(
        "SELECT * FROM {SCHEMA}.users u JOIN {SCHEMA}.child c ON c.id = u.id WHERE u.id > 0"
    );
    let Some(plan) = call("explain_query", json!({"query": sql})) else {
        return;
    };
    assert_eq!(plan["has_analyze_data"], false);
    fn relations(n: &Value, out: &mut Vec<String>) {
        if let Some(r) = n["relation"].as_str() {
            out.push(r.to_string());
        }
        for c in n["children"].as_array().unwrap() {
            relations(c, out);
        }
    }
    let mut rels = Vec::new();
    relations(&plan["root"], &mut rels);
    assert!(rels.contains(&"users".to_string()), "{plan}");
    assert!(rels.contains(&"child".to_string()), "{plan}");
}

#[test]
fn explain_analyze_has_timings_and_rolls_back_writes() {
    let Some(plan) = call(
        "explain_query",
        json!({"query": format!("SELECT * FROM {SCHEMA}.users"), "analyze": true}),
    ) else {
        return;
    };
    assert_eq!(plan["has_analyze_data"], true, "{plan}");
    assert!(plan["execution_time_ms"].is_number(), "{plan}");

    let ins = format!("INSERT INTO {SCHEMA}.pair VALUES (-999, -999)");
    call(
        "explain_query",
        json!({"query": ins.clone(), "analyze": true}),
    )
    .unwrap();
    let rows = call(
        "execute_query",
        json!({"query": format!("SELECT * FROM {SCHEMA}.pair WHERE a = -999")}),
    )
    .unwrap();
    assert_eq!(rows["rows"].as_array().unwrap().len(), 0, "insert leaked");
}

#[test]
fn explain_analyze_rolls_back_writes_inside_a_select_cte() {
    let Some(mut p) = Plugin::start_with(json!({"poolMaxSize": 1})) else {
        return;
    };
    fresh_table(&mut p, "live_explain_cte", "id INT PRIMARY KEY, v INT");
    let r = p.query("INSERT INTO live_explain_cte VALUES (1,10)");
    assert!(r.get("error").is_none(), "{r}");
    for write in [
        "INSERT INTO live_explain_cte VALUES (2,20)",
        "UPDATE live_explain_cte SET v=20 WHERE id=1",
        "DELETE FROM live_explain_cte WHERE id=1",
    ] {
        let r = p.call("explain_query", json!({"query":format!("WITH w AS ({write} RETURNING id) SELECT * FROM w"), "analyze":true}));
        assert_eq!(r["result"]["has_analyze_data"], true, "{r}");
        let r = p.query("SELECT id, v FROM live_explain_cte ORDER BY id");
        assert_eq!(r["result"]["rows"], json!([[1, 10]]), "{r}");
    }
    let r = p.call(
        "explain_query",
        json!({"query":"INSERT INTO live_explain_cte VALUES (1,99)", "analyze":true}),
    );
    assert!(r.get("error").is_some(), "{r}");
    let r = p.call(
        "execute_query",
        json!({"session_id":"after-explain", "query":"SELECT v FROM live_explain_cte"}),
    );
    assert_eq!(r["result"]["result"]["rows"], json!([[10]]), "{r}");
    assert_eq!(r["result"]["in_transaction"], false, "{r}");
}

#[test]
fn routines_list_functions_and_procedures_with_overloads() {
    let Some(r) = call("get_routines", json!({})) else {
        return;
    };
    let rows = r.as_array().unwrap();
    let adds: Vec<_> = rows.iter().filter(|x| x["name"] == "fn_add").collect();
    assert_eq!(adds.len(), 2, "{r}");
    // The text of `identity_args` differs between releases (bare types on v24.3,
    // names and modes later), but the two overloads must never look alike.
    assert_ne!(adds[0]["identity_args"], adds[1]["identity_args"], "{r}");
    assert!(
        adds.iter()
            .all(|x| !x["identity_args"].as_str().unwrap().is_empty()),
        "{r}"
    );
    let pr = rows
        .iter()
        .find(|x| x["name"] == "pr_touch")
        .expect("procedure listed");
    assert_eq!(pr["routine_type"], "PROCEDURE");
    assert!(
        rows.iter().all(|x| x["schema"] == SCHEMA),
        "only this schema: {r}"
    );
}

#[test]
fn routine_parameters_follow_the_chosen_overload() {
    let Some(list) = call("get_routines", json!({})) else {
        return;
    };
    let float_overload = list
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == "fn_add" && x["return_type"] == "float8")
        .expect("float overload listed")["identity_args"]
        .clone();
    let p = call(
        "get_routine_parameters",
        json!({"routine_name": "fn_add", "identity_args": float_overload}),
    )
    .unwrap();
    let types: Vec<_> = p
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["data_type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["double precision", "double precision"], "{p}");

    let io = call(
        "get_routine_parameters",
        json!({"routine_name": "fn_inout"}),
    )
    .unwrap();
    let modes: Vec<_> = io
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["mode"].as_str().unwrap())
        .collect();
    assert_eq!(modes, ["IN", "OUT", "INOUT"], "{io}");
    assert_eq!(io[0]["name"], "a");
    assert_eq!(io[0]["ordinal_position"], 1);
}

#[test]
fn routine_definition_is_the_full_statement_of_one_overload() {
    let Some(list) = call("get_routines", json!({})) else {
        return;
    };
    let float_overload = list
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == "fn_add" && x["return_type"] == "float8")
        .expect("float overload listed")["identity_args"]
        .clone();
    let d = call(
        "get_routine_definition",
        json!({"routine_name": "fn_add", "identity_args": float_overload}),
    )
    .unwrap();
    let d = d.as_str().unwrap();
    assert!(
        d.starts_with("CREATE FUNCTION") && d.contains("FLOAT8"),
        "{d}"
    );
    assert!(!d.contains("INT8"), "other overload leaked: {d}");

    let p = call(
        "get_routine_definition",
        json!({"routine_name": "pr_touch", "routineType": "PROCEDURE"}),
    )
    .unwrap();
    assert!(p.as_str().unwrap().starts_with("CREATE PROCEDURE"), "{p}");
}

#[test]
fn unknown_routine_is_an_error_not_an_empty_definition() {
    let Some(mut p) = conn("disable") else {
        return;
    };
    p["params"]["database"] = json!("defaultdb");
    p["schema"] = json!(SCHEMA);
    p["routine_name"] = json!("no_such_routine");
    seed();
    let r = rpc("get_routine_definition", p);
    assert!(r.get("error").is_some(), "{r}");
}

#[test]
fn schema_snapshot_has_columns_and_foreign_keys_per_table() {
    let Some(r) = call("get_schema_snapshot", json!({})) else {
        return;
    };
    let tables = r.as_array().unwrap();
    let child = tables
        .iter()
        .find(|t| t["name"] == "child")
        .expect("child in snapshot");
    assert!(child["columns"].as_array().unwrap().len() >= 3, "{child}");
    let fks = child["foreign_keys"].as_array().unwrap();
    assert!(fks.iter().any(|f| f["ref_table"] == "pair"), "{child}");
    let users = tables.iter().find(|t| t["name"] == "users").unwrap();
    assert!(users["foreign_keys"].as_array().unwrap().is_empty());
    // Views are not tables.
    assert!(tables.iter().all(|t| t["name"] != "v_users"), "{r}");
}

/// Run `sql` through `execute_query` against the live node, in `SCHEMA`.
fn run_sql(sql: &str) -> Value {
    call("execute_query", json!({"query": sql})).expect("live node")
}

fn routine_names(name: &str) -> Vec<String> {
    call("get_routines", json!({}))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["name"] == name)
        .map(|r| r["identity_args"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn typed_routine_calls_invoke_the_selected_overload() {
    if live_node().is_none() {
        return;
    }
    seed();
    run_sql(&format!(
        r#"CREATE TYPE {SCHEMA}."Run Mood" AS ENUM ('it''s fine')"#
    ));
    for (name, ty, result) in [
        ("fn_typed_number", "INT8", 101),
        ("fn_typed_number", "DECIMAL", 202),
        ("fn_typed_literal", "STRING", 303),
        ("fn_typed_literal", r#""Run Mood""#, 404),
    ] {
        let ty = if result == 404 {
            format!("{SCHEMA}.{ty}")
        } else {
            ty.into()
        };
        run_sql(&format!("CREATE FUNCTION {SCHEMA}.{name}(x {ty}) RETURNS INT LANGUAGE SQL AS $$ SELECT {result} $$"));
    }
    for (name, ty, expected, literal, raw) in [
        ("fn_typed_number", "int8", 101, "1", true),
        ("fn_typed_number", "numeric", 202, "1", true),
        ("fn_typed_literal", "text", 303, "it's fine", false),
        ("fn_typed_literal", "Run Mood", 404, "it's fine", false),
    ] {
        let identity = routine_names(name)
            .into_iter()
            .find(|id| id.contains(ty))
            .unwrap();
        let sql = call("build_routine_call_sql", json!({"routine_name":name,"identity_args":identity,"args":[{"value":literal,"is_raw":raw}]})).unwrap();
        let r = run_sql(sql.as_str().unwrap());
        assert_eq!(r["rows"], json!([[expected]]), "{sql} -> {r}");
    }
}

#[test]
fn routine_call_sql_runs_a_function_and_a_procedure() {
    let Some(sql) = call(
        "build_routine_call_sql",
        json!({"routine_name": "fn_add", "routine_type": "FUNCTION",
               "args": [{"name": "x", "mode": "IN", "value": "20", "is_raw": true},
                        {"name": "y", "mode": "IN", "value": "22", "is_raw": true}]}),
    ) else {
        return;
    };
    let sql = sql.as_str().unwrap();
    assert!(sql.starts_with("SELECT * FROM"), "{sql}");
    let r = run_sql(sql);
    assert_eq!(r["rows"][0][0], 42, "{sql} -> {r}");

    // `OUT` is a result, `INOUT` is an input.
    let sql = call(
        "build_routine_call_sql",
        json!({"routine_name": "fn_inout", "routineType": "FUNCTION",
               "args": [{"name": "a", "mode": "IN", "value": "1", "is_raw": true},
                        {"name": "b", "mode": "OUT", "value": null, "is_raw": true},
                        {"name": "c", "mode": "INOUT", "value": "5", "is_raw": true}]}),
    )
    .unwrap();
    let r = run_sql(sql.as_str().unwrap());
    assert!(r["rows"].as_array().unwrap().len() == 1, "{sql} -> {r}");

    let sql = call(
        "build_routine_call_sql",
        json!({"routine_name": "pr_touch", "routine_type": "PROCEDURE",
               "args": [{"name": "n", "mode": "IN", "value": "7", "is_raw": true}]}),
    )
    .unwrap();
    let sql = sql.as_str().unwrap();
    assert!(sql.starts_with("CALL "), "{sql}");
    let _ = run_sql(sql);
}

#[test]
fn routine_template_is_valid_sql_for_functions_and_procedures() {
    for (kind, head) in [
        ("FUNCTION", "CREATE OR REPLACE FUNCTION"),
        ("PROCEDURE", "CREATE OR REPLACE PROCEDURE"),
    ] {
        let Some(t) = call("routine_create_template", json!({"routine_type": kind})) else {
            return;
        };
        let t = t.as_str().unwrap();
        assert!(t.starts_with(head) && t.contains(SCHEMA), "{t}");
        // The template must run as it is.
        let r = run_sql(t);
        assert!(r.get("error").is_none(), "{t} -> {r}");
    }
    call(
        "drop_routine",
        json!({"routine_name": "new_function", "routine_type": "FUNCTION"}),
    );
    call(
        "drop_routine",
        json!({"routine_name": "new_procedure", "routine_type": "PROCEDURE"}),
    );
    assert!(routine_names("new_function").is_empty());
    assert!(routine_names("new_procedure").is_empty());
}

#[test]
fn same_arity_procedures_use_the_selected_definition_and_drop_signature() {
    if live_node().is_none() {
        return;
    }
    seed();
    run_sql(&format!(
        "CREATE PROCEDURE {SCHEMA}.pr_exact(x INT8) LANGUAGE SQL AS $$ SELECT 101 $$"
    ));
    run_sql(&format!(
        "CREATE PROCEDURE {SCHEMA}.pr_exact(x STRING DEFAULT '(') LANGUAGE SQL AS $$ SELECT 202 $$"
    ));
    let ids = routine_names("pr_exact");
    assert_eq!(ids.len(), 2, "{ids:?}");
    let text = ids.iter().find(|s| s.contains("text")).unwrap();
    for identity in &ids {
        let expected = if identity == text {
            "SELECT 202"
        } else {
            "SELECT 101"
        };
        let def = call(
            "get_routine_definition",
            json!({"routine_name":"pr_exact", "identity_args":identity}),
        )
        .unwrap();
        assert!(def.as_str().is_some_and(|s| s.contains(expected)), "{def}");
    }
    call(
        "drop_routine",
        json!({"routine_name":"pr_exact", "identity_args":text}),
    )
    .unwrap();
    let remaining = routine_names("pr_exact");
    assert_eq!(
        remaining,
        ids.iter()
            .filter(|id| *id != text)
            .cloned()
            .collect::<Vec<_>>()
    );
}

#[test]
fn generated_procedure_call_supplies_out_placeholders_in_order() {
    if live_node().is_none() {
        return;
    }
    seed();
    run_sql(&format!("CREATE PROCEDURE {SCHEMA}.pr_out(IN a INT, OUT b INT, INOUT c INT) LANGUAGE SQL AS $$ SELECT a + 1, c + 2 $$"));
    let identity = routine_names("pr_out").remove(0);
    for identity in [None, Some(identity)] {
        let sql = call("build_routine_call_sql", json!({"routine_name":"pr_out", "routine_type":"PROCEDURE", "identity_args":identity, "args":[
            {"mode":"IN", "value":"7", "is_raw":true}, {"mode":"OUT", "value":"99"}, {"mode":"INOUT", "value":"20", "is_raw":true}
        ]})).unwrap();
        assert!(sql.as_str().unwrap().contains(", NULL, "), "{sql}");
        let r = run_sql(sql.as_str().unwrap());
        assert_eq!(r["rows"], json!([[8, 22]]), "{sql} -> {r}");
    }
}

#[test]
fn drop_routine_removes_only_the_chosen_overload() {
    if live_node().is_none() {
        return;
    }
    seed();
    run_sql(&format!(
        "CREATE FUNCTION {SCHEMA}.fn_drop(a INT) RETURNS INT LANGUAGE SQL AS $$ SELECT a $$"
    ));
    run_sql(&format!(
        "CREATE FUNCTION {SCHEMA}.fn_drop(a FLOAT) RETURNS FLOAT LANGUAGE SQL AS $$ SELECT a $$"
    ));
    let list = call("get_routines", json!({})).unwrap();
    let float_one = list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "fn_drop" && r["return_type"] == "float8")
        .expect("float overload")["identity_args"]
        .clone();
    call(
        "drop_routine",
        json!({"routine_name": "fn_drop", "routine_type": "FUNCTION", "identity_args": float_one}),
    );
    let left = routine_names("fn_drop");
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(
        left[0] != float_one.as_str().unwrap(),
        "wrong overload dropped"
    );
    // The last one goes without an identity.
    call("drop_routine", json!({"routine_name": "fn_drop"}));
    assert!(routine_names("fn_drop").is_empty());
}

#[test]
fn drop_routine_handles_decimal_enum_and_out_arguments_and_procedures() {
    if live_node().is_none() {
        return;
    }
    seed();
    run_sql(&format!(
        "CREATE FUNCTION {SCHEMA}.fn_hard(d DECIMAL(10,2), m {SCHEMA}.mood, OUT o INT) LANGUAGE SQL AS $$ SELECT 1 $$"
    ));
    run_sql(&format!(
        "CREATE PROCEDURE {SCHEMA}.pr_hard(IN n INT, s STRING) LANGUAGE SQL AS $$ SELECT n $$"
    ));
    assert_eq!(routine_names("fn_hard").len(), 1);
    call("drop_routine", json!({"routine_name": "fn_hard"}));
    call(
        "drop_routine",
        json!({"routine_name": "pr_hard", "routine_type": "PROCEDURE"}),
    );
    assert!(routine_names("fn_hard").is_empty());
    assert!(routine_names("pr_hard").is_empty());
}

#[test]
fn drop_of_an_unknown_routine_is_an_error() {
    let Some(mut p) = conn("disable") else {
        return;
    };
    p["params"]["database"] = json!("defaultdb");
    p["schema"] = json!(SCHEMA);
    p["routine_name"] = json!("no_such_routine");
    seed();
    assert!(rpc("drop_routine", p).get("error").is_some());
}

// ---- `sql_syntax` vocabulary (issue #24) ------------------------------------

/// Every manifest keyword, with a statement that uses it. The statement must be accepted by the parser
/// (any failure but SQLSTATE 42601); `{DB}` and `{S}` are the scratch database and schema.
const KEYWORD_STATEMENTS: &[(&str, &str)] = &[
    ("AS OF SYSTEM TIME", "SELECT * FROM {S}.t AS OF SYSTEM TIME '-1s'"),
    ("REGIONAL BY ROW", "ALTER TABLE {S}.t SET LOCALITY REGIONAL BY ROW"),
    ("REGIONAL BY TABLE", "ALTER TABLE {S}.t SET LOCALITY REGIONAL BY TABLE IN PRIMARY REGION"),
    ("SET LOCALITY", "ALTER TABLE {S}.t SET LOCALITY GLOBAL"),
    ("LOCALITY GLOBAL", "CREATE TABLE {S}.g (a INT PRIMARY KEY) LOCALITY GLOBAL"),
    ("PRIMARY REGION", "ALTER DATABASE {DB} SET PRIMARY REGION \"us-east1\""),
    ("ADD REGION", "ALTER DATABASE {DB} ADD REGION \"us-east1\""),
    ("DROP REGION", "ALTER DATABASE {DB} DROP REGION \"us-east1\""),
    ("SURVIVE REGION FAILURE", "ALTER DATABASE {DB} SURVIVE REGION FAILURE"),
    ("SURVIVE ZONE FAILURE", "ALTER DATABASE {DB} SURVIVE ZONE FAILURE"),
    ("PLACEMENT RESTRICTED", "ALTER DATABASE {DB} PLACEMENT RESTRICTED"),
    ("STORING", "CREATE INDEX i_storing ON {S}.t (b) STORING (c)"),
    ("USING HASH", "CREATE INDEX i_hash ON {S}.t (b) USING HASH"),
    ("INVERTED INDEX", "CREATE INVERTED INDEX i_inv ON {S}.j (data)"),
    ("NOT VISIBLE", "CREATE INDEX i_nv ON {S}.t (c) NOT VISIBLE"),
    ("RETURNING NOTHING", "INSERT INTO {S}.t VALUES (900, 1, 'x') RETURNING NOTHING"),
    ("UPSERT", "UPSERT INTO {S}.t VALUES (901, 1, 'x')"),
    ("SHOW JOBS", "SHOW JOBS"),
    ("SHOW RANGES", "SHOW RANGES FROM TABLE {S}.t"),
    ("SHOW REGIONS", "SHOW REGIONS"),
    ("SHOW SURVIVAL GOAL", "SHOW SURVIVAL GOAL FROM DATABASE {DB}"),
    ("SHOW CREATE", "SHOW CREATE TABLE {S}.t"),
    ("SHOW COLUMNS", "SHOW COLUMNS FROM {S}.t"),
    ("SHOW INDEXES", "SHOW INDEXES FROM {S}.t"),
    ("SHOW CONSTRAINTS", "SHOW CONSTRAINTS FROM {S}.t"),
    ("SHOW STATISTICS", "SHOW STATISTICS FOR TABLE {S}.t"),
    ("SHOW SESSIONS", "SHOW SESSIONS"),
    ("SHOW CLUSTER SETTING", "SHOW CLUSTER SETTING version"),
    ("SHOW ZONE CONFIGURATION", "SHOW ZONE CONFIGURATION FROM TABLE {S}.t"),
    ("SHOW ENUMS", "SHOW ENUMS"),
    ("SHOW GRANTS", "SHOW GRANTS ON TABLE {S}.t"),
    ("SHOW SCHEDULES", "SHOW SCHEDULES"),
    ("SHOW TRANSACTION STATUS", "SHOW TRANSACTION STATUS"),
    ("SHOW CHANGEFEED JOBS", "SHOW CHANGEFEED JOBS"),
    ("SHOW BACKUP", "SHOW BACKUP FROM LATEST IN 'nodelocal://1/live_syntax_none'"),
    ("CANCEL JOB", "CANCEL JOB 1"),
    ("PAUSE JOB", "PAUSE JOB 1"),
    ("RESUME JOB", "RESUME JOB 1"),
    ("CANCEL QUERY", "CANCEL QUERY '00000000000000000000000000000000'"),
    ("CANCEL SESSION", "CANCEL SESSION '00000000000000000000000000000000'"),
    ("SET CLUSTER SETTING", "SET CLUSTER SETTING no.such.setting = 1"),
    ("CREATE STATISTICS", "CREATE STATISTICS st_demo FROM {S}.t"),
    ("CREATE CHANGEFEED", "CREATE CHANGEFEED FOR TABLE {S}.nope INTO 'null://'"),
    ("CREATE SCHEDULE FOR BACKUP", "CREATE SCHEDULE FOR BACKUP TABLE {S}.nope INTO 'nodelocal://1/live_syntax_sched' RECURRING '@daily'"),
    ("SPLIT AT", "ALTER TABLE {S}.t SPLIT AT VALUES (5)"),
    ("UNSPLIT AT", "ALTER TABLE {S}.t UNSPLIT AT VALUES (5)"),
    ("SCATTER", "ALTER TABLE {S}.t SCATTER"),
    ("CONFIGURE ZONE", "ALTER TABLE {S}.t CONFIGURE ZONE USING gc.ttlseconds = 90000"),
    ("ALTER PRIMARY KEY", "ALTER TABLE {S}.t ALTER PRIMARY KEY USING COLUMNS (a)"),
    ("FAMILY", "CREATE TABLE {S}.f (a INT PRIMARY KEY, b INT, FAMILY f1 (a), FAMILY f2 (b))"),
    ("DISTSQL", "EXPLAIN (DISTSQL) SELECT 1"),
    ("BACKUP", "BACKUP DATABASE {DB} INTO 'nodelocal://1/live_syntax_bk'"),
    ("RESTORE", "RESTORE DATABASE {DB} FROM LATEST IN 'nodelocal://1/live_syntax_bk'"),
    ("IMPORT INTO", "IMPORT INTO {S}.t CSV DATA ('nodelocal://1/live_syntax_none.csv')"),
    ("EXPORT INTO", "EXPORT INTO CSV 'nodelocal://1/live_syntax_exp' FROM SELECT 1"),
    ("SET TRANSACTION PRIORITY", "SET TRANSACTION PRIORITY HIGH"),
    ("BEGIN PRIORITY", "BEGIN PRIORITY HIGH"),
    ("ttl_expire_after", "ALTER TABLE {S}.t SET (ttl_expire_after = '3 months')"),
    ("bucket_count", "CREATE INDEX i_bc ON {S}.t (b) USING HASH WITH (bucket_count = 8)"),
];

const SYNTAX_DB: &str = "live_syntax_db";

fn manifest_syntax() -> Value {
    let m: Value = serde_json::from_str(include_str!("../.tabularium")).unwrap();
    m["capabilities"]["sql_syntax"].clone()
}

fn manifest_words(list: &str) -> Vec<String> {
    manifest_syntax()[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

/// A statement through the plugin, without asserting on the outcome.
fn run_raw(sql: &str) -> Option<Value> {
    let mut p = conn("disable")?;
    p["params"]["database"] = json!("defaultdb");
    p["query"] = json!(sql);
    Some(rpc("execute_query", p))
}

/// Every manifest keyword has a statement, and no statement outlives its keyword.
/// Needs no server, so a new keyword cannot be added without a check.
#[test]
fn every_sql_syntax_keyword_has_a_verifying_statement() {
    let mut in_manifest = manifest_words("keywords");
    let mut covered: Vec<String> = KEYWORD_STATEMENTS
        .iter()
        .map(|(k, _)| k.to_string())
        .collect();
    in_manifest.sort();
    covered.sort();
    assert_eq!(in_manifest, covered);
}

/// The parser of every supported release accepts each keyword in a real
/// statement. A statement may fail for any other reason (no multi-region
/// setup, no such job); only a syntax error (SQLSTATE 42601) fails the test.
#[test]
fn sql_syntax_keywords_are_accepted_by_the_server_parser() {
    if live_node().is_none() {
        return;
    }
    let s = format!("{SYNTAX_DB}.public");
    for setup in [
        format!("DROP DATABASE IF EXISTS {SYNTAX_DB} CASCADE"),
        format!("CREATE DATABASE {SYNTAX_DB}"),
        format!("CREATE TABLE {s}.t (a INT PRIMARY KEY, b INT, c STRING)"),
        format!("CREATE TABLE {s}.j (id INT PRIMARY KEY, data JSONB)"),
    ] {
        let r = run_raw(&setup).unwrap();
        assert!(r.get("error").is_none(), "{setup}: {r}");
    }
    let mut rejected = Vec::new();
    for (keyword, template) in KEYWORD_STATEMENTS {
        let sql = template.replace("{DB}", SYNTAX_DB).replace("{S}", &s);
        let r = run_raw(&sql).unwrap();
        let text = r["error"]["message"].as_str().unwrap_or("");
        if text.contains("SQLSTATE 42601") {
            rejected.push(format!("{keyword}: {sql} -> {text}"));
        }
    }
    let _ = run_raw(&format!("DROP DATABASE IF EXISTS {SYNTAX_DB} CASCADE"));
    assert!(
        rejected.is_empty(),
        "the parser rejected:\n{}",
        rejected.join("\n")
    );
}

#[test]
fn sql_syntax_functions_exist_on_the_server() {
    let Some(r) = run_raw(
        "SELECT DISTINCT p.proname FROM pg_catalog.pg_proc p \
         JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = 'pg_catalog'",
    ) else {
        return;
    };
    let known: std::collections::BTreeSet<String> = r["result"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("no rows: {r}"))
        .iter()
        .map(|row| row[0].as_str().unwrap().to_string())
        .collect();
    let missing: Vec<String> = manifest_words("functions")
        .into_iter()
        .filter(|f| !known.contains(f))
        .collect();
    assert!(missing.is_empty(), "not found in pg_proc: {missing:?}");
}

// ---- triggers (issue #41) ---------------------------------------------------

const TRG_SCHEMA: &str = "live_triggers";

/// A schema of its own, so these tests neither disturb nor depend on the shared one.
/// Tables and trigger functions are created once; each test makes its own triggers.
fn trigger_seed() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let (host, port) = live_node().expect("live node");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (client, conn) = tokio_postgres::Config::new()
                .host(&host)
                .port(port)
                .user("root")
                .dbname("defaultdb")
                .connect(tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(conn);
            let s = TRG_SCHEMA;
            let mut stmts = vec![
                format!("DROP SCHEMA IF EXISTS {s} CASCADE"),
                format!("CREATE SCHEMA {s}"),
                format!("CREATE TABLE {s}.audit (n INT, msg STRING)"),
                format!("CREATE TABLE {s}.quiet (id INT PRIMARY KEY)"),
                format!("CREATE TABLE {s}.t_list (id INT PRIMARY KEY, v INT)"),
                format!("CREATE TABLE {s}.t_make (id INT PRIMARY KEY, v INT)"),
                format!("CREATE TABLE {s}.t_quote (id INT PRIMARY KEY, v INT)"),
                format!("CREATE TABLE {s}.t_drop (id INT PRIMARY KEY, v INT)"),
                format!(
                    "CREATE FUNCTION {s}.audit_fn() RETURNS TRIGGER LANGUAGE PLpgSQL AS $$ \
                     BEGIN INSERT INTO {s}.audit VALUES (1, TG_OP); RETURN NEW; END $$"
                ),
            ];
            // More tables than one `SHOW TRIGGERS` batch holds (50), a trigger on the last.
            for i in 1..=55 {
                stmts.push(format!("CREATE TABLE {s}.b{i:02} (id INT PRIMARY KEY)"));
            }
            for stmt in stmts {
                exec_retry(&client, &stmt).await;
            }
        });
    });
}

/// A trigger RPC in the trigger schema; the raw response, errors included.
fn trg_raw(method: &str, extra: Value) -> Option<Value> {
    let mut p = conn("disable")?;
    p["params"]["database"] = json!("defaultdb");
    p["schema"] = json!(TRG_SCHEMA);
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    trigger_seed();
    Some(rpc(method, p))
}

fn trg_ok(method: &str, extra: Value) -> Option<Value> {
    let r = trg_raw(method, extra)?;
    assert!(r.get("error").is_none(), "{method}: {r}");
    Some(r["result"].clone())
}

/// One statement in the trigger schema, which must succeed.
fn trg_sql(sql: &str) -> Value {
    trg_ok("execute_query", json!({"query": sql})).expect("live node")
}

fn trigger_entries() -> Vec<Value> {
    trg_ok("get_triggers", json!({}))
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn find_trigger(name: &str) -> Option<Value> {
    trigger_entries().into_iter().find(|t| t["name"] == name)
}

fn create_audit_trigger(name: &str, table: &str, events: &str) {
    let sql = format!(
        "CREATE TRIGGER \"{name}\" AFTER {events} ON {TRG_SCHEMA}.\"{table}\" \
         FOR EACH ROW EXECUTE FUNCTION {TRG_SCHEMA}.audit_fn();"
    );
    trg_ok("create_trigger", json!({"triggerSql": sql})).expect("live node");
}

fn server_is_v24() -> bool {
    let r = trg_raw("test_connection", json!({})).expect("live node");
    r["result"]["version"]
        .as_str()
        .unwrap_or("")
        .contains(" v24.")
}

fn server_is_early_v24_3() -> bool {
    let r = trg_raw("test_connection", json!({})).expect("live node");
    let version = r["result"]["version"].as_str().expect("server version");
    version
        .split_whitespace()
        .any(|v| matches!(v, "v24.3.0" | "v24.3.1" | "v24.3.2"))
}

#[test]
fn early_v24_3_reports_unavailable_trigger_metadata() {
    if live_node().is_none() || !server_is_early_v24_3() {
        return;
    }
    create_audit_trigger("trg_early", "quiet", "INSERT");
    for (method, args) in [
        ("get_triggers", json!({})),
        (
            "get_trigger_definition",
            json!({"table_name":"quiet", "trigger_name":"trg_early"}),
        ),
    ] {
        let r = trg_raw(method, args).unwrap();
        assert!(
            r["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("browsing them needs v24.3.3"),
            "{r}"
        );
    }
    trg_ok(
        "drop_trigger",
        json!({"table_name":"quiet", "trigger_name":"trg_early"}),
    )
    .unwrap();
}

#[test]
fn triggers_are_listed_with_timing_event_and_a_definition_the_host_can_read() {
    if live_node().is_none() || server_is_early_v24_3() {
        return;
    }
    create_audit_trigger("trg_list", "t_list", "INSERT OR UPDATE");
    let t = find_trigger("trg_list").expect("listed");
    assert_eq!(t["table_name"], "t_list");
    assert_eq!(t["schema"], TRG_SCHEMA);
    assert_eq!(t["timing"], "AFTER");
    assert_eq!(t["event"], "INSERT OR UPDATE");
    assert_eq!(t["enabled"], true);
    // The host reads `schema.table`: no database part, on either release.
    let def = t["definition"].as_str().unwrap();
    assert!(
        def.starts_with("CREATE TRIGGER trg_list AFTER INSERT OR UPDATE ON"),
        "{def}"
    );
    assert!(def.contains(&format!("ON {TRG_SCHEMA}.t_list ")), "{def}");
    assert!(
        def.contains(&format!("EXECUTE FUNCTION {TRG_SCHEMA}.audit_fn()")),
        "{def}"
    );
    assert!(
        !def.contains("defaultdb."),
        "database prefix left in: {def}"
    );
    // A table with no trigger contributes nothing.
    assert!(trigger_entries().iter().all(|t| t["table_name"] != "quiet"));
    // `get_trigger_definition` returns the same text.
    let d = trg_ok(
        "get_trigger_definition",
        json!({"trigger_name": "trg_list", "table_name": "t_list"}),
    )
    .unwrap();
    assert_eq!(d.as_str().unwrap(), def);
}

#[test]
fn a_trigger_on_a_table_past_the_first_batch_is_found() {
    if live_node().is_none() || server_is_early_v24_3() {
        return;
    }
    create_audit_trigger("trg_late", "b55", "DELETE");
    create_audit_trigger("trg_early", "b01", "INSERT");
    let late = find_trigger("trg_late").expect("trigger on the 55th table");
    assert_eq!(
        (late["table_name"].as_str(), late["event"].as_str()),
        (Some("b55"), Some("DELETE"))
    );
    assert!(find_trigger("trg_early").is_some());
}

#[test]
fn created_triggers_fire_and_unknown_ones_are_errors() {
    if live_node().is_none() {
        return;
    }
    // What the host does: the function first (execute_query), then one CREATE TRIGGER.
    trg_sql(&format!(
        "CREATE OR REPLACE FUNCTION {TRG_SCHEMA}.\"made_fn\"() RETURNS TRIGGER AS $$ \
         BEGIN INSERT INTO {TRG_SCHEMA}.audit VALUES (7, TG_OP); RETURN NEW; END; $$ LANGUAGE plpgsql;"
    ));
    let sql = format!(
        "CREATE TRIGGER \"trg_made\" AFTER INSERT ON {TRG_SCHEMA}.\"t_make\" \
         FOR EACH ROW EXECUTE FUNCTION {TRG_SCHEMA}.\"made_fn\"();"
    );
    assert!(trg_ok("create_trigger", json!({"trigger_sql": sql}))
        .unwrap()
        .is_null());
    trg_sql(&format!("INSERT INTO {TRG_SCHEMA}.t_make VALUES (1, 1)"));
    let r = trg_sql(&format!(
        "SELECT count(*) FROM {TRG_SCHEMA}.audit WHERE n = 7"
    ));
    assert_eq!(r["rows"][0][0], 1, "the trigger did not fire: {r}");

    // A name that already exists is the server's error, with its SQLSTATE.
    let again = trg_raw("create_trigger", json!({"triggerSql": sql})).unwrap();
    assert!(
        again["error"]["message"]
            .as_str()
            .unwrap()
            .contains("42710"),
        "{again}"
    );
    // `create_trigger` runs a trigger statement and nothing else.
    for not_a_trigger in [
        format!("DROP TABLE {TRG_SCHEMA}.t_make"),
        format!("CREATE TABLE {TRG_SCHEMA}.sneaky (a INT)"),
    ] {
        let r = trg_raw("create_trigger", json!({"triggerSql": not_a_trigger})).unwrap();
        assert!(r.get("error").is_some(), "{r}");
    }
    let tables = trg_ok("get_tables", json!({})).unwrap();
    assert!(
        names(&tables, "name").contains(&"t_make".to_string()),
        "t_make was dropped"
    );
    assert!(!names(&tables, "name").contains(&"sneaky".to_string()));
    // Unknown trigger.
    let r = trg_raw(
        "get_trigger_definition",
        json!({"trigger_name": "nope", "table_name": "t_make"}),
    )
    .unwrap();
    assert!(r.get("error").is_some(), "{r}");
}

#[test]
fn drop_trigger_removes_only_that_trigger_and_missing_ones_are_errors() {
    if live_node().is_none() || server_is_early_v24_3() {
        return;
    }
    create_audit_trigger("trg_keep", "t_drop", "INSERT");
    create_audit_trigger("trg_gone", "t_drop", "DELETE");
    let r = trg_ok(
        "drop_trigger",
        json!({"trigger_name": "trg_gone", "table_name": "t_drop"}),
    )
    .unwrap();
    assert!(r.is_null());
    assert!(find_trigger("trg_gone").is_none());
    assert!(
        find_trigger("trg_keep").is_some(),
        "the other trigger went too"
    );
    let again = trg_raw(
        "drop_trigger",
        json!({"triggerName": "trg_gone", "tableName": "t_drop"}),
    )
    .unwrap();
    assert!(
        again["error"]["message"]
            .as_str()
            .unwrap()
            .contains("42704"),
        "{again}"
    );
}

/// The host quotes the names it creates, so `Mixed Case` and spaces are normal.
/// CockroachDB prints such a name quoted from `SHOW TRIGGERS` and cannot look it up
/// with `SHOW CREATE TRIGGER`; the plugin has to list it under its real name and
/// still drop it. The definition comes from `pg_get_triggerdef` where that exists.
#[test]
fn a_trigger_name_that_needs_quoting_is_listed_under_its_real_name_and_dropped() {
    if live_node().is_none() || server_is_early_v24_3() {
        return;
    }
    create_audit_trigger("Mixed Trg", "t_quote", "INSERT");
    let t = find_trigger("Mixed Trg").expect("listed under the unquoted name");
    assert_eq!(t["table_name"], "t_quote");
    let def = t["definition"].as_str().unwrap();
    if server_is_v24() {
        // v24.3 has no way to show it; it is still listed so it can be dropped.
        assert!(def.is_empty() || def.starts_with("CREATE TRIGGER"), "{def}");
    } else {
        assert!(
            def.starts_with("CREATE TRIGGER \"Mixed Trg\" AFTER INSERT ON"),
            "{def}"
        );
        assert_eq!(t["event"], "INSERT");
        let d = trg_ok(
            "get_trigger_definition",
            json!({"trigger_name": "Mixed Trg", "table_name": "t_quote"}),
        )
        .unwrap();
        assert_eq!(d.as_str().unwrap(), def);
    }
    trg_ok(
        "drop_trigger",
        json!({"trigger_name": "Mixed Trg", "table_name": "t_quote"}),
    )
    .unwrap();
    assert!(find_trigger("Mixed Trg").is_none());
}

// ---- Real 40001 on an implicit statement --------------------------------
//
// CockroachDB retries an implicit transaction itself, unless part of the
// result was already flushed to the client (`sql.defaults.results_buffer.size`,
// 512 KiB). So the statement below streams ~3 MB, slowly, with row locks held;
// a high-priority writer then aborts it, and the server answers `40001`
// ("error encountered after some results were delivered").

const CONTENDED_ROWS: u32 = 1500;
const ROW_SLEEP_MS: u64 = 4;

/// Reads every row of `table` `FOR UPDATE`, ~2 KB a row and `ROW_SLEEP_MS` a row.
fn slow_streaming_read(table: &str) -> String {
    format!(
        "SELECT id, repeat('x', 2000) AS pad, pg_sleep(0.00{ROW_SLEEP_MS}) FROM {table} FOR UPDATE"
    )
}

fn make_contended_table(table: &str) {
    let (host, port) = live_node().expect("live node");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (client, conn) = tokio_postgres::Config::new()
            .host(&host)
            .port(port)
            .user("root")
            .dbname("defaultdb")
            .connect(tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        client
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS {table};
                 CREATE TABLE {table} (id INT PRIMARY KEY, v INT);
                 INSERT INTO {table} SELECT g, 0 FROM generate_series(1, {CONTENDED_ROWS}) g;"
            ))
            .await
            .unwrap();
    });
}

/// After `delay`, abort whatever holds locks on row 1 with a high-priority write.
fn abort_lock_holder_after(table: &str, delay: Duration) -> std::thread::JoinHandle<()> {
    let (host, port) = live_node().expect("live node");
    let table = table.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (client, conn) = tokio_postgres::Config::new()
                .host(&host)
                .port(port)
                .user("root")
                .dbname("defaultdb")
                .connect(tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(conn);
            client
                .batch_execute(&format!(
                    "BEGIN PRIORITY HIGH; UPDATE {table} SET v = 1 WHERE id = 1; COMMIT;"
                ))
                .await
                .unwrap();
        });
    })
}

/// Watches the cluster for runs of the slow read on `table`. Every new run
/// (a new query id) is counted; once it has been running for 2 s, so more than
/// the results buffer is flushed, the first `aborts` runs are aborted with a
/// high-priority write. Returns the number of runs seen after `stop` is set.
fn watch_and_abort(
    table: &str,
    aborts: usize,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<usize> {
    use std::sync::atomic::Ordering;
    let (host, port) = live_node().expect("live node");
    let table = table.to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (client, conn) = tokio_postgres::Config::new()
                .host(&host)
                .port(port)
                .user("root")
                .dbname("defaultdb")
                .connect(tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(conn);
            let mut seen: Vec<String> = Vec::new();
            let mut aborted = 0;
            let mut pending: Option<std::time::Instant> = None;
            while !stop.load(Ordering::SeqCst) {
                let rows = client
                    .query(
                        "SELECT query_id, query FROM [SHOW CLUSTER STATEMENTS]",
                        &[],
                    )
                    .await
                    .unwrap();
                let current = rows.iter().find_map(|r| {
                    let q: String = r.get(1);
                    (q.contains(&format!("FROM {table} FOR UPDATE"))
                        && !q.contains("CLUSTER STATEMENTS"))
                    .then(|| r.get::<_, String>(0))
                });
                if let Some(id) = current {
                    if !seen.contains(&id) {
                        seen.push(id);
                        pending = Some(std::time::Instant::now());
                    }
                }
                if pending.is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
                    && aborted < aborts
                {
                    client
                        .batch_execute(&format!(
                            "BEGIN PRIORITY HIGH; UPDATE {table} SET v = v + 1 WHERE id = 1; COMMIT;"
                        ))
                        .await
                        .unwrap();
                    aborted += 1;
                    pending = None;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            seen.len()
        })
    })
}

#[test]
fn implicit_statement_is_retried_after_a_real_40001() {
    use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_retry_implicit";
    make_contended_table(table);

    let stop = Arc::new(AtomicBool::new(false));
    let watcher = watch_and_abort(table, 1, stop.clone());
    let id = p.send(
        "execute_query",
        json!({"query": slow_streaming_read(table)}),
    );
    let r = p.recv(120).expect("no response");
    stop.store(true, Ordering::SeqCst);
    let runs = watcher.join().unwrap();

    assert_eq!(r["id"], id, "{r}");
    assert!(
        r.get("error").is_none() && r["result"]["error"].is_null(),
        "the retry should have succeeded: {r}"
    );
    assert_eq!(
        r["result"]["rows"].as_array().map_or(0, Vec::len),
        CONTENDED_ROWS as usize
    );
    // The server aborted the first run; the plugin ran the statement again.
    assert_eq!(runs, 2, "expected one aborted run and one retry");
    // The writer committed, and the retried read did not undo it.
    let v = p.query(&format!("SELECT v FROM {table} WHERE id = 1"));
    assert_eq!(v["result"]["rows"], json!([[1]]), "{v}");
    p.query(&format!("DROP TABLE {table}"));
}

#[test]
fn retries_stop_at_retry_max_attempts_and_the_40001_surfaces() {
    use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
    // Every run is aborted, so the plugin must give up after 2 retries.
    let Some(mut p) = Plugin::start_with(json!({"retryMaxAttempts": 2})) else {
        return;
    };
    let table = "live_retry_capped";
    make_contended_table(table);

    let stop = Arc::new(AtomicBool::new(false));
    let watcher = watch_and_abort(table, usize::MAX, stop.clone());
    p.send(
        "execute_query",
        json!({"query": slow_streaming_read(table)}),
    );
    let r = p.recv(180).expect("no response");
    stop.store(true, Ordering::SeqCst);
    let runs = watcher.join().unwrap();

    assert!(r.to_string().contains("40001"), "expected 40001: {r}");
    assert_eq!(runs, 3, "1 first run + retryMaxAttempts retries");
    p.query(&format!("DROP TABLE {table}"));
}

#[test]
fn retry_max_attempts_zero_surfaces_the_40001() {
    use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
    let Some(mut p) = Plugin::start_with(json!({"retryMaxAttempts": 0})) else {
        return;
    };
    let table = "live_retry_off";
    make_contended_table(table);

    let stop = Arc::new(AtomicBool::new(false));
    let watcher = watch_and_abort(table, usize::MAX, stop.clone());
    p.send(
        "execute_query",
        json!({"query": slow_streaming_read(table)}),
    );
    let r = p.recv(120).expect("no response");
    // Give a (wrongly) retried run time to show up before counting.
    std::thread::sleep(Duration::from_secs(1));
    stop.store(true, Ordering::SeqCst);
    let runs = watcher.join().unwrap();

    assert!(r.to_string().contains("40001"), "expected 40001: {r}");
    assert_eq!(runs, 1, "no retry with retryMaxAttempts 0");
    p.query(&format!("DROP TABLE {table}"));
}

#[test]
fn user_transaction_gets_the_40001_and_is_not_retried() {
    let Some(mut p) = Plugin::start() else { return };
    let table = "live_retry_user_txn";
    make_contended_table(table);
    let q = |p: &mut Plugin, sql: &str| {
        p.call(
            "execute_query",
            json!({"query": sql, "session_id": "tab-40001"}),
        )
    };
    assert_eq!(q(&mut p, "BEGIN")["result"]["in_transaction"], true);
    // Read a row inside the user transaction, then let another session change
    // it: updating it now cannot be refreshed past the other write.
    q(&mut p, &format!("SELECT v FROM {table} WHERE id = 1"));
    abort_lock_holder_after(table, Duration::ZERO)
        .join()
        .unwrap();

    // Outside a transaction this statement would be retried; inside it the
    // error must come back as is.
    let r = q(
        &mut p,
        &format!("UPDATE {table} SET v = v + 1 WHERE id = 1"),
    );
    assert!(
        r["result"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("40001")),
        "the error must surface: {r}"
    );
    assert_eq!(r["result"]["in_transaction"], true, "{r}");
    let rb = q(&mut p, "ROLLBACK");
    assert_eq!(rb["result"]["in_transaction"], false, "{rb}");
    p.query(&format!("DROP TABLE {table}"));
}

// ---- Connection through a local forward (stand-in for an SSH tunnel) ------
//
// The host sets up an SSH tunnel and gives the plugin `127.0.0.1:<port>`; the
// plugin never sees the tunnel. A TCP forwarder is the same thing to it.

/// Forward `127.0.0.1:<returned port>` to the live node until `stop` is set.
fn start_forwarder(stop: std::sync::Arc<std::sync::atomic::AtomicBool>) -> u16 {
    forward(stop, false)
}

/// Like [`start_forwarder`], but closes every pgwire cancel request without
/// passing it on, as CockroachDB Cloud's proxy does (issue #39).
fn start_cancel_dropping_forwarder(stop: std::sync::Arc<std::sync::atomic::AtomicBool>) -> u16 {
    forward(stop, true)
}

/// pgwire `CancelRequest` code (`1234 << 16 | 5678`).
const CANCEL_REQUEST_CODE: u32 = 80_877_102;

fn forward(stop: std::sync::Arc<std::sync::atomic::AtomicBool>, drop_cancel: bool) -> u16 {
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::Ordering;
    let (host, port) = live_node().expect("live node");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let local = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((client, _)) => {
                    client.set_nonblocking(false).unwrap();
                    if drop_cancel {
                        let mut head = [0u8; 8];
                        let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
                        let is_cancel = client.peek(&mut head).is_ok_and(|n| n == 8)
                            && u32::from_be_bytes([head[4], head[5], head[6], head[7]])
                                == CANCEL_REQUEST_CODE;
                        let _ = client.set_read_timeout(None);
                        if is_cancel {
                            drop(client);
                            continue;
                        }
                    }
                    let Ok(server) = TcpStream::connect((host.as_str(), port)) else {
                        continue;
                    };
                    for (mut from, mut to) in [
                        (client.try_clone().unwrap(), server.try_clone().unwrap()),
                        (server, client),
                    ] {
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut from, &mut to);
                            let _ = to.shutdown(std::net::Shutdown::Both);
                        });
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    local
}

fn tunnel_params(p: &Plugin, port: u16) -> Value {
    let mut c = p.conn();
    c["params"]["host"] = json!("127.0.0.1");
    c["params"]["port"] = json!(port);
    c
}

#[test]
fn queries_and_cancel_work_through_a_forwarded_port() {
    use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
    let Some(mut p) = Plugin::start() else { return };
    let stop = Arc::new(AtomicBool::new(false));
    let port = start_forwarder(stop.clone());
    let params = tunnel_params(&p, port);

    let r = p.call(
        "execute_query",
        json!({"params": params["params"], "query": "SELECT 1"}),
    );
    assert_eq!(r["result"]["rows"], json!([[1]]), "{r}");

    // `cancel` opens a second connection to the same local endpoint.
    let slow = p.send(
        "execute_query",
        json!({"params": params["params"], "query": "SELECT pg_sleep(60)"}),
    );
    std::thread::sleep(Duration::from_millis(1500));
    writeln!(
        p.stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": slow}})
    )
    .unwrap();
    let r = p.recv(10).expect("cancelled query must answer");
    assert_eq!(r["id"], slow, "{r}");
    assert!(r.to_string().contains("57014"), "{r}");
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn cancel_falls_back_to_cancel_queries_when_the_pgwire_request_is_dropped() {
    use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
    let Some(mut p) = Plugin::start() else { return };
    let stop = Arc::new(AtomicBool::new(false));
    let port = start_cancel_dropping_forwarder(stop.clone());
    let params = tunnel_params(&p, port);

    let slow = p.send(
        "execute_query",
        json!({"params": params["params"], "query": "SELECT pg_sleep(60)"}),
    );
    std::thread::sleep(Duration::from_millis(1500));
    let started = std::time::Instant::now();
    writeln!(
        p.stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": slow}})
    )
    .unwrap();
    let r = p.recv(15).expect("cancelled query must answer");
    assert_eq!(r["id"], slow, "{r}");
    assert!(r.to_string().contains("57014"), "{r}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the fallback must stop the statement, not let it finish"
    );

    // The connection goes back to the pool healthy.
    let r = p.call(
        "execute_query",
        json!({"params": params["params"], "query": "SELECT 1"}),
    );
    assert_eq!(r["result"]["rows"], json!([[1]]), "{r}");
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn a_new_tunnel_port_gets_its_own_pool() {
    use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
    let Some(mut p) = Plugin::start() else { return };
    let stop_a = Arc::new(AtomicBool::new(false));
    let port_a = start_forwarder(stop_a.clone());
    let a = tunnel_params(&p, port_a);
    let r = p.call(
        "execute_query",
        json!({"params": a["params"], "query": "SELECT 1"}),
    );
    assert_eq!(r["result"]["rows"], json!([[1]]), "{r}");

    // The first tunnel goes away; the next session gets another port.
    stop_a.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(100));
    let stop_b = Arc::new(AtomicBool::new(false));
    let port_b = start_forwarder(stop_b.clone());
    assert_ne!(port_a, port_b);
    let b = tunnel_params(&p, port_b);
    let r = p.call(
        "execute_query",
        json!({"params": b["params"], "query": "SELECT 2"}),
    );
    assert_eq!(r["result"]["rows"], json!([[2]]), "{r}");
    stop_b.store(true, Ordering::SeqCst);
}

fn server_session_id(plugin: &mut Plugin) -> String {
    let response = plugin.query("SHOW session_id");
    response["result"]["rows"][0][0]
        .as_str()
        .expect("server session ID")
        .to_owned()
}

fn wait_for_server_sessions(observer: &mut Plugin, ready: impl Fn(&[Value]) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let response = observer.call("list_server_sessions", json!({}));
        let sessions = response["result"].as_array().expect("session list");
        if ready(sessions) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "unexpected session list: {response}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn cancel_server_session_interrupts_query_but_preserves_connection() {
    let Some(mut observer) = Plugin::start() else {
        return;
    };
    let mut target = Plugin::start().unwrap();
    let id = server_session_id(&mut target);
    let slow = target.send(
        "execute_query",
        json!({"query":"SELECT pg_sleep(60) AS server_cancel_test"}),
    );
    wait_for_server_sessions(&mut observer, |sessions| {
        sessions.iter().any(|s| {
            s["id"] == id
                && s["query"]
                    .as_str()
                    .is_some_and(|sql| sql.contains("server_cancel_test"))
        })
    });

    let response = observer.call("cancel_server_session", json!({"session_id": id}));
    assert_eq!(response.get("result"), Some(&Value::Null), "{response}");
    let cancelled = target.recv(10).expect("cancelled query response");
    assert_eq!(cancelled["id"], slow);
    assert!(
        cancelled["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("SQLSTATE 57014")),
        "{cancelled}"
    );
    assert_eq!(server_session_id(&mut target), id);
}

#[test]
fn terminate_server_session_closes_only_the_target() {
    let Some(mut observer) = Plugin::start() else {
        return;
    };
    let mut target = Plugin::start().unwrap();
    let mut other = Plugin::start().unwrap();
    let id = server_session_id(&mut target);
    let other_id = server_session_id(&mut other);
    assert_ne!(id, other_id);
    wait_for_server_sessions(&mut observer, |sessions| {
        sessions.iter().any(|s| s["id"] == id)
    });

    let response = observer.call("terminate_server_session", json!({"session_id": id}));
    assert_eq!(response.get("result"), Some(&Value::Null), "{response}");
    wait_for_server_sessions(&mut observer, |sessions| {
        !sessions.iter().any(|s| s["id"] == id) && sessions.iter().any(|s| s["id"] == other_id)
    });
    assert_eq!(server_session_id(&mut other), other_id);
}

#[test]
fn list_server_sessions_marks_other_metadata_sessions_current_and_excludes_observer() {
    let Some(mut p) = Plugin::start() else { return };
    let Some(mut external) = Plugin::start() else {
        return;
    };

    // Open an external session in a separate plugin process and capture its session ID.
    let external_sid = server_session_id(&mut external);

    // A warm observer can list sessions while its siblings are still connecting.
    let warm = p.call("list_server_sessions", json!({}));
    assert!(warm["result"].is_array(), "{warm}");
    let burst = 8;
    let mut responses = Vec::new();
    for _ in 0..burst {
        p.send("list_server_sessions", json!({}));
    }
    for _ in 0..burst {
        let resp = p
            .recv(15)
            .expect("concurrent list_server_sessions response");
        assert!(resp["result"].is_array(), "burst response failed: {resp}");
        responses.push(resp);
    }

    let listed = p.call("list_server_sessions", json!({}));
    let sessions = listed["result"]
        .as_array()
        .expect("list_server_sessions result array");

    // Observer session itself must not appear in the returned list.
    assert!(
        !sessions.iter().any(|s| s["query"]
            .as_str()
            .is_some_and(|q| q.contains("SHOW CLUSTER SESSIONS"))),
        "observer session leaked into list: {sessions:?}"
    );

    // At least one sibling plugin-owned metadata session must be marked Current.
    assert!(
        sessions
            .iter()
            .any(|s| s["is_current"].as_bool() == Some(true)),
        "expected at least one sibling metadata session marked is_current=true: {sessions:?}"
    );

    // Compare the actual burst results against ownership once the pool settles.
    // A listing omits its observer, so only compare IDs present in both snapshots.
    for resp in &responses {
        for row in resp["result"].as_array().unwrap() {
            if sessions
                .iter()
                .any(|s| s["is_current"] == true && s["id"] == row["id"])
            {
                assert_eq!(
                    row["is_current"], true,
                    "owned session marked external during burst: {row}"
                );
            }
        }
    }

    // External session must be present and NOT marked Current.
    let ext_row = sessions
        .iter()
        .find(|s| {
            s["id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&external_sid))
        })
        .expect("external session must appear in list_server_sessions");
    assert_eq!(
        ext_row["is_current"],
        json!(false),
        "external session must not be marked is_current: {ext_row}"
    );
}
