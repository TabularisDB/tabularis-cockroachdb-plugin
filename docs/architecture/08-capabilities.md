# 08 · Capabilities

The manifest (`.tabularium`) declares what the finished driver supports. This
table lists, for each flag, the RPC methods that must work before the flag is
honest. Every flag set to `true` has all of them implemented.

## Capability flags

| Flag | Value | Requires | Phase |
| --- | --- | --- | --- |
| `schemas` | `true` | `get_schemas`, schema-aware metadata calls | 2 |
| `views` | `true` | `get_views`, `get_view_definition`, `get_view_columns`, `create_view`, `alter_view`, `drop_view` | 2 / 5 |
| `materialized_views` | `true` | `get_materialized_views`, `get_materialized_view_columns`, `get_materialized_view_definition`, `refresh_materialized_view` | 7 |
| `routines` | `true` | `get_routines`, `get_routine_parameters`, `get_routine_definition` (v22.2+) | 7 |
| `routine_management` | `true` | `build_routine_call_sql`, `routine_create_template`, `drop_routine` | 7 |
| `triggers` | `true` | `create_trigger` and `drop_trigger` need v24.3 or newer. `get_triggers` and `get_trigger_definition` need v24.3.3 or newer to browse. See [Triggers](./02-introspection.md#triggers). | 7 |
| `server_sessions` | `true` | `list_server_sessions`, `cancel_server_session`, `terminate_server_session` | |
| `file_based` | `false` | Network connection, not a database file | |
| `folder_based` | `false` | Network connection, not a database folder | |
| `no_connection_required` | `false` | A server connection is required | |
| `connection_string` | `true` | URI parsing, see [01](./01-connection.md) | 1 |
| `connection_uri_schemes` | `cockroachdb`, `cockroach` | | 1 |
| `identifier_quote` | `"` | | |
| `sql_dialect` | `postgres` | Lexing matches: `'` strings, `"` identifiers, `$$` quoting, nested comments | |
| `sql_syntax` | `extends: postgres`, `keywords`, `functions` | Autocomplete vocabulary only: the quote, comment and escape rules come from the PostgreSQL preset. Older hosts ignore it and keep `sql_dialect`. See [Autocomplete vocabulary](#autocomplete-vocabulary). | |
| `supports_ssl` | `true` | TLS modes, CA and client certificates | 1 |
| `explain` | `true` | `explain_query`, see [06](./06-explain.md) | 6 |
| `readonly` | `false` | `insert_record`, `update_record`, `delete_record` | 4 |
| `manage_tables` | `true` | `get_create_table_sql`, `get_add_column_sql`, drops | 5 |
| `alter_column` | `true` | `get_alter_column_sql` | 5 |
| `alter_primary_key` | `true` | `ALTER PRIMARY KEY`, see [04](./04-ddl.md) | 5 |
| `create_foreign_keys` | `true` | `get_create_foreign_key_sql`, `drop_foreign_key` | 5 |
| `column_comments` | `true` | Column comments read in `get_columns`, written with `COMMENT ON COLUMN` | 2 / 5 |
| `serial_type` | `SERIAL` | Normalized by the server to `INT8 DEFAULT unique_rowid()` | |
| `auto_increment_keyword` | empty | | |
| `inline_pk` | `false` | Primary key as a table constraint | |
| `table_query_templates` | `false` | Flip if CockroachDB-specific SELECT/UPDATE/DELETE templates are added (`AS OF SYSTEM TIME`, `UPSERT`) | later |
| `drop_table_sql` | `false` | Flip after `get_drop_table_sql` returns `DROP TABLE ... CASCADE` | later |

Not declared, so the host keeps its defaults: `in_memory`, `single_database`
(both false),
`connection_uri` (false: the decomposed fields are enough; the driver reads
`options` from `connection_uri` when it is present).

## Server sessions

The `server_sessions` capability enables three RPC methods:

- `list_server_sessions` lists cluster sessions using `SHOW CLUSTER SESSIONS`,
  excludes the observer session and marks the selected connection's live
  sessions as current.
- `cancel_server_session` cancels running queries for the specified session
  via `CANCEL QUERIES` and leaves the session connected.
- `terminate_server_session` ends the specified session via `CANCEL SESSION`.

The cancellation and termination handlers validate the session ID as
1–64 ASCII hexadecimal digits. Server permissions and errors still apply.

## Version-dependent capabilities

Manifest flags and type choices (including `VECTOR`) are static. Some
features do not exist on older servers. Version-gated RPCs report unsupported
versions; static type choices do not change when the connection changes.

Per-connection negotiation via `connection_metadata` is future work: the plugin
does not implement `get_connection_metadata` (it returns `-32601`). The host's
`CONNECTION_METADATA.md` describes that optional contract.

## Plugin settings

| Key | Type | Default | Used by |
| --- | --- | --- | --- |
| `poolMaxSize` | positive integer | `10` | Pool size, capped at `1000`. |
| `retryMaxAttempts` | nonnegative integer | `3` | Capped at `100`; `0` disables retries. On `40001`, retries implicit statements or the entire driver-owned CRUD transaction, not user transactions. |
| `applicationName` | string | `tabularis` | `application_name` startup parameter; trimmed, with blank keeping the default. |

Settings arrive in `initialize` and apply to pools created afterwards.
Missing or invalid values keep their defaults.

## Connection form

- `default_port`: `26257`, `default_username`: `root`.
- `connection_fields.database.placeholder`: `defaultdb`.
- CockroachDB Cloud routes by the TLS host name (SNI), so a connection to the
  cluster's `*.cockroachlabs.cloud` host needs nothing more. By IP address or
  through an SSH tunnel there is no host name, and Cloud Basic needs the
  cluster routing option (verified, issue #39). The plugin already reads
  `extra.cluster` in the nested connection parameters as a fallback when the
  URI omits `options`. A dedicated "Cluster" input in the host form is future
  UI work.

## Host features this driver does not offer

- Database size and server uptime (no `pg_database_size`,
  `pg_postmaster_start_time`).
- Disabling foreign key checks for a session.
- Server-side query progress.

These host features are not implemented by this driver. Unknown RPC method
names return JSON-RPC error code `-32601` with the message
`Method not found: {method}` rather than an empty result.

## Minimum host version

`min_runtime_version` is `0.29.0`, the first release with `column_comments`
and `connection_fields` in the manifest. Raise it when the driver starts
depending on a newer host feature (for example a raw EXPLAIN parser bundle).

## Autocomplete vocabulary

`capabilities.sql_syntax` adds words to the editor's completions. It extends the
`postgres` preset, so PostgreSQL entries, lexing and formatting stay as they are,
and it only exists in the manifest, so it applies to this plugin's connections.
No RPC method is involved.

The host drops a descriptor that breaks its limits (at most 1000 entries of up to
64 characters; an ASCII letter or `_` first, then letters, digits, `_`, `$`, `.`
or single inner spaces) and keeps the preset, so a bad entry loses all of it.
`src/manifest_tests.rs` checks those limits on every `cargo test`.

Adding a keyword or a function:

- **Keyword**: add it to `capabilities.sql_syntax.keywords` and a statement that
  uses it to `KEYWORD_STATEMENTS` in `tests/live_db.rs`. The live test sends the
  statement to the server and fails on a syntax error (SQLSTATE `42601`); any
  other failure (no multi-region setup, no such job) still proves the parser
  accepts it. A test fails when a keyword has no statement.
- **Function**: add it to `functions`. The live test checks that it exists in
  `pg_proc`. CI runs both tests on v24.3 and the latest release, so an entry
  that exists on only one of them fails.
- Leave out `crdb_internal` functions (blocked by default on newer releases:
  "unsupported in production"), `experimental_*` aliases (deprecated), and
  anything PostgreSQL already provides.
