# Changelog

All notable changes to this project are documented in this file. The format
is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/).

Before pushing a release tag, add a nonempty section whose heading matches
that tag without its leading `v`. Use `## [X.Y.Z]` for `vX.Y.Z` and
`## [X.Y.Z-rc.1]` for `vX.Y.Z-rc.1`. The workflow publishes that section
as the GitHub release notes.

## [Unreleased]

### Fixed

- Reject a numeric string beyond the `FLOAT8` range (`1e400`) instead of binding
  it as infinity. As a row key it could update or delete the row stored under
  `Infinity` (#150).
- Keep native JSON numbers and booleans in generated routine calls instead of
  silently turning them into `NULL`; object and array argument values are now
  rejected (#203).

## [2.0.3] - 2026-12-28

### Changed

- Update Tokio to 1.55.0 (#199).

### Fixed

- Report the real `affected_rows` for `INSERT`/`UPDATE`/`DELETE`/`UPSERT`
  statements with `RETURNING` instead of always zero; a display limit caps
  the returned rows without shrinking the count (#142).
- Paginate queries whose unquoted CTE names contain non-ASCII characters or
  `$`. They were not recognized, so every page returned the first rows (#141).
- Bind an integer column from a JSON number with a decimal or exponent spelling
  (`9007199254740993.0`) as the exact integer, and reject a fraction or an
  out-of-range value, instead of rounding through a floating-point number
  (#114).
- Reject a `BIT`, `VARBIT` or string-array value that does not fit its column
  instead of storing a shortened one, and compare a row key without shortening
  or rounding it to the column's length or precision (`BIT(3)`, `DECIMAL(5,2)`,
  `TIMESTAMP(3)`). Such a key could update or delete a different row (#149).

## [2.0.2] - 2026-12-22

### Changed

- Update Tokio to 1.54.2 and rustls to 0.23.49 (#121, #122).

### Fixed

- Connect to the database named exactly as given. Surrounding spaces were
  trimmed, so `" db "` silently reached `db` when both existed (#134).
- Put the `BC` era after the time and zone of `TIMESTAMP` and `TIMESTAMPTZ`
  values before the common era, instead of inside the date-time separator
  (`0001-01-01T00:00:00 BC`, not `0001-01-01 BCT00:00:00`) (#125).
- Keep a Visual Explain `table` attribute whole when it contains more than one
  `@`, instead of splitting it into a wrong relation and index (#118).

## [2.0.1] - 2026-12-15

### Fixed

- Release pinned sessions even when the query queue is full (#96).
- Keep data-modifying CTEs at the top level when a display limit would
  otherwise wrap the query (#99).
- Keep bullets in relation names and other plan attributes from creating
  false Visual Explain nodes (#103).
- Bind collated strings for row edits, including primary-key comparisons (#100).
- Preserve `TIMESTAMPTZ` infinity, `TIMETZ` offset seconds, `BOX2D`
  coordinates, and escaped full-text lexemes on unchanged saves (#101, #102,
  #105, #106).
- Preserve explicit sequence defaults instead of replacing them with `SERIAL`
  (#98).
- Distinguish ordinary index keys from expressions using their catalog
  definitions (#104).
- Drop an incompatible old default before converting a column whose default is
  being replaced or cleared, and distinguish case-sensitive quoted types
  (#107, #109).
- Preserve view comments when an incompatible view must be replaced (#108).
- Generate casts for the selected routine overload when the host supplies its
  signature. The Run Routine dialog also needs the companion Tabularis host
  change (TabularisDB/tabularis#1890; plugin issue #97).

## [2.0.0] - 2026-12-12

### Changed

- **Breaking for direct JSON-RPC callers:** JSONB writes now preserve native
  strings. Calls to `insert_record` and `update_record` that send serialized
  JSON text in strings must set `jsonb_text: true`. Pass native JSON values
  without this flag. RPC `null` still means SQL `NULL` (#80).

### Fixed

- Reject incomplete scalar BLOB previews without overwriting the stored value (#79).
- Paginate grouped `SELECT` statements after `WITH` without fetching all rows (#81).
- Preserve vector dimensions and spatial constraints in column metadata (#82).
- Return a bounded busy error when `ping` cannot check out a query connection (#83).
- Report that trigger browsing needs v24.3.3 on older v24.3 patches (#84).
- Preserve significant spaces in quoted DDL identifiers (#85).
- Keep explicit index keys whose names resemble generated shard columns (#86).

## [1.2.5] - 2026-12-12

### Fixed

- Resolve procedure definitions and drop targets by exact overload (#69).
- Preserve JSONB numeric precision in plugin responses (#70).
- Keep all full-text query weight flags when decoding `TSQUERY` (#71).
- Page parenthesized queries without adding a conflicting SQL `LIMIT` (#72).
- Generate `NULL` placeholders for procedure `OUT` parameters (#73).

## [1.2.4] - 2026-12-12

### Fixed

- Roll back `EXPLAIN ANALYZE` even when a write is inside a `SELECT` CTE (#67).
- Preserve binary array elements on save and reject incomplete BLOB previews (#68).
- Bind arrays of enum types with quoted names (#74).
- Distinguish numeric and string request IDs in query cancellation (#75).
- Skip routine integration tests when no live database is configured (#76).

## [1.2.3] - 2026-12-12

Dependency maintenance release. No new plugin features.

### Changed

- Updated `rustls` to 0.23.48 (#61), `deadpool-postgres` to 0.15.0 (#62),
  `serde` to 1.0.230 (#63), and `tokio-postgres` to 0.7.19 (#65).
- Updated the `rcgen` test dependency to 0.14.12 (#64).

## [1.2.2] - 2026-12-07

Security release: updates `serde_json` to 1.0.157.

### Security

- **`serde_json` 1.0.157** (#57, #58): fixes RUSTSEC-2026-0649 (`RawValue`
  deserialized from a `Map` skipped JSON validation) and RUSTSEC-2026-0650
  (parsing a `Value` from untrusted input could overflow the stack).

## [1.2.1] - 2026-12-07

Fixes query cancellation on CockroachDB Cloud, found by checking the plugin
against a real Cloud Basic cluster (#39). Tested against v24.3, the latest
release and CockroachDB Cloud (v26.2).

### Fixed

- **Cancel on CockroachDB Cloud** (#39): Cloud's proxy drops the pgwire cancel
  request, so a cancelled statement ran to the end. If the statement is still
  running 500 ms after the pgwire request, the plugin now runs `CANCEL QUERIES`
  for its own session (found through `SHOW CLUSTER STATEMENTS`) on a side
  connection. This also covers a load balancer that sends the request to
  another node.

- **Cloud routing error hint**: it now says to connect with the cluster's host
  name first, and to add `options=--cluster%3D<routing-id>` only when
  connecting by IP address or through an SSH tunnel (Cloud routes by the TLS
  host name). Checked against the server's real message.

### Added

- `scripts/cloud-check/run.py`: checks against a real CockroachDB Cloud cluster
  (connection, metadata, pagination, `EXPLAIN ANALYZE`, row edit, routine call,
  repeated cancellation, routing errors).

## [1.2.0] - 2026-12-05

Adds triggers: the explorer lists, shows, creates and drops them on CockroachDB
v24.3 and later. Tested against v24.3 and the latest release.

### Added

- **Triggers** (#41), CockroachDB v24.3+: `get_triggers`, `get_trigger_definition`,
  `create_trigger` and `drop_trigger`, and `triggers` is now `true` in the manifest.
  - The list asks `SHOW TRIGGERS FROM <table>` for every table of the schema, in
    batches, and `SHOW CREATE TRIGGER` for each trigger. The catalogs are not used:
    `information_schema.triggers` and `pg_trigger` are empty on v24.3 and
    `pg_get_triggerdef` does not exist there.
  - A trigger whose name needs quoting (mixed case, spaces) is printed quoted by
    `SHOW TRIGGERS` and cannot be found by `SHOW CREATE TRIGGER`. It is listed under
    its real name and can be dropped; its definition comes from `pg_get_triggerdef`
    on the latest release, and is empty on v24.3.
  - v24.3 prints `ON db.public.t`; the database is removed so the host's
    editor reads `schema.table`.
  - `create_trigger` runs one `CREATE [OR REPLACE] TRIGGER` statement and refuses
    anything else; `drop_trigger` never cascades. Before v24.3 the list is empty and
    `create_trigger` names the version.

## [1.1.1] - 2026-12-04

A documentation and CI release: there is no change to the plugin binary's
behavior. It publishes three new registry screenshots (the registry reads the
manifest from a release) and repairs the version-suggestion comment on pull
requests.

### Fixed

- The "Version suggestion" workflow works again (#44). GitHub blocks
  `pull_request_target` on public repositories by default since 2026-12-02, so
  every run ended in `startup_failure`. The job is split in two: one runs on
  `pull_request` with a read-only token and saves the suggestion as an artifact,
  and a `workflow_run` workflow posts the comment with a writable token. The
  comment job never checks out PR code and validates every field of the artifact
  and the PR's head commit before posting. CI only; no change to the plugin.

### Added

- Registry screenshots of Visual Explain (`05`) and of the routines with their
  parameters and a definition (`07`); the connection form (`02`) is retaken on
  `1.1.0` with the current description.

## [1.1.0] - 2026-12-04

Adds CockroachDB-specific autocomplete in the SQL editor. Tested against
CockroachDB v24.3 and the latest release; a Tabularis that predates
`capabilities.sql_syntax` ignores the new descriptor and keeps the PostgreSQL
completions.

### Added

- **CockroachDB autocomplete vocabulary** (#24): `capabilities.sql_syntax`
  extends the PostgreSQL preset with 59 keywords (`AS OF SYSTEM TIME`,
  `REGIONAL BY ROW`, `STORING`, `UPSERT`, `RETURNING NOTHING`, `SHOW JOBS`,
  `SPLIT AT`, `BACKUP`, ...) and 19 functions (`unique_rowid`,
  `follower_read_timestamp`, `with_max_staleness`, `gateway_region`, ...).
  - Every keyword is sent to CockroachDB v24.3 and the latest release inside a
    real statement and must be accepted by the parser; every function must exist
    in `pg_proc`. The live tests run on both CI versions, and a keyword without a
    verifying statement fails a test.
  - `crdb_internal` functions are left out (newer releases block them by
    default) as are the deprecated `experimental_*` aliases.
  - Only vocabulary is declared; quotes, comments and escapes still come from the
    PostgreSQL preset. A host that predates `sql_syntax` ignores the descriptor
    and keeps the PostgreSQL completions.
  - `src/manifest_tests.rs` checks the host's entry limits on every
    `cargo test`.

### Fixed

- `just dev-install` no longer breaks the installed plugin on macOS: it
  overwrote the plugin file in place, so macOS killed the process on its next
  start (`Code Signature Invalid`, shown by the host as "Plugin process channel
  closed"). The old file is removed first, and the new one is signed on macOS.
  This affects development installs only, not the released binaries.

## [1.0.0] - 2026-12-04

The first stable release. Everything the manifest advertises is implemented and
tested against CockroachDB v24.3 and the latest release: connection and TLS,
schema browsing, query execution with cancellation and retries, row editing with
BLOBs, schema management, materialized views, `EXPLAIN`, functions and
procedures, and the schema snapshot.

Known gaps, listed in the README: sequences, triggers and database-level
multi-region metadata are not available (the host has no call for the first and
last). A CockroachDB Cloud cluster with `options=--cluster=...` and a connection
through an SSH tunnel have not been tested; the secure-mode script covers
certificate and password authentication on a local TLS cluster.

### Fixed

- The manifest description no longer promises sequences, which the plugin does
  not list (the host has no call for them); it names materialized views and
  routines instead.

### Changed

- Certificate failures now say what to do. An untrusted server certificate
  (including the macOS verifier's `not standards compliant: -67901`) points at
  `ssl_ca`; a host name that is not in the certificate points at `verify-ca`;
  a client key that does not match its certificate says so. The original error
  text is kept after the explanation.

### Added

- Registry screenshots in `assets/` and the `screenshots` list of the manifest:
  the database picker, the connection form, the schema browser and paginated
  query results.
- `scripts/demo-data.sql`: a demo schema (`shop`) for the registry screenshots,
  with foreign keys, an enum, views, routines and enough rows to paginate.
- `scripts/secure-mode/run.sh`: starts a secure local node and runs 21
  connection scenarios and the main operations (including query cancellation)
  over TLS. Run on CockroachDB `latest` and `v24.3`; all pass.

## [0.1.0-alpha.5] - 2026-12-04

Adds functions and procedures (browse, run, create from a template, edit, drop)
and the schema snapshot behind the ER diagram. Finishes phase 7: sequences and
database-level multi-region metadata have no call in the Tabularis host, so
there is nothing to wire up for them. Tested against CockroachDB v24.3 and the
latest release.

### Added

- **Routine management** (`routine_management` is now `true`):
  `build_routine_call_sql`, `routine_create_template` and `drop_routine`.
  - The call statement is `SELECT * FROM schema.fn(...)` for a function and
    `CALL schema.proc(...)` for a procedure. `OUT` parameters are skipped. A
    value marked raw is trusted only when it is a number, a boolean or `NULL`;
    anything else is quoted as text, so the value box cannot add statements.
  - The template is `CREATE OR REPLACE FUNCTION` or `PROCEDURE` in the chosen
    schema; procedures are refused before v23.2.
  - Dropping copies the argument list from the routine's own `CREATE`
    statement, because `DROP` rejects `numeric` for `DECIMAL(10,2)` and an enum
    type outside the search path. Only the chosen overload goes, and never
    with `CASCADE`.
  - Routine listing waits briefly while a just-dropped routine is still
    visible in the catalog, where newer servers fail with `function "x" is
    being dropped`; the host reloads the list right after a drop.
- **Routines**: `get_routines`, `get_routine_parameters` and
  `get_routine_definition` for user-defined functions and procedures
  (v22.2+). Overloads are told apart by `pg_proc` OID; `identity_args` is
  returned as the server prints it and passed back by the host to pick one
  overload. A function's definition comes from `pg_get_functiondef`, a
  procedure's from `SHOW CREATE PROCEDURE` (`pg_get_functiondef` returns only
  the body for procedures on v24.3). An unknown routine is an error, not an
  empty definition.
- **Schema snapshot**: `get_schema_snapshot` returns every table of the schema
  with its columns and foreign keys, for the ER diagram and the host's
  relationship detection.

## [0.1.0-alpha.4] - 2026-12-04

Adds `EXPLAIN`: the Explain Plan button now opens Visual Explain for
CockroachDB plans. Tested against CockroachDB v24.3 and the latest release.

### Added

- **`explain_query`** (#28): runs `EXPLAIN`, or `EXPLAIN ANALYZE` when the host
  asks for it, and parses CockroachDB's text plan into the host's plan tree.
  - Planning and execution times, estimated and actual row counts, per-node
    times, tables and indexes, filters, spans, join types and conditions are
    mapped; everything else lands in the node's `extra`. Costs are empty because
    CockroachDB does not print them.
  - Subqueries, CTEs and several top-level trees hang under a synthetic `root`
    node, so no branch is dropped.
  - Every node carries a unique `id` and the response includes `raw_output` for
    the host's graph and Raw Output tab.
  - `EXPLAIN ANALYZE` executes the statement, so anything other than a plain
    `SELECT` runs inside a transaction that is always rolled back.
  - Cancellation and the schema selector work as in `execute_query`.

### Changed

- Dependency: `bytes` 1.12.1 to 1.12.2 (#27).

## [0.1.0-alpha.3] - 2026-11-10

Adds materialized views: the explorer section the manifest has always
advertised now works. Tested against CockroachDB v24.3 and the latest release.

### Added

- **Materialized views** (#23): `get_materialized_views`,
  `get_materialized_view_columns`, `get_materialized_view_definition` and
  `refresh_materialized_view`.
  - Listing comes from `SHOW TABLES` filtered on `type = 'materialized view'`,
    with the `information_schema.tables` fallback when the role cannot run
    `SHOW TABLES`. Only the requested schema's views are returned.
  - Columns reuse the `get_columns` query, so canonical types, comments and
    hidden-column filtering (`rowid`) behave exactly as for tables.
  - The definition comes from `SHOW CREATE VIEW` (materialized views are
    absent from `information_schema.views`).
  - `REFRESH MATERIALIZED VIEW` quotes identifiers, and server errors
    (missing view, permissions) surface with their SQLSTATE.

### Fixed

- The `materialized_views: true` capability no longer points at `-32601`
  stubs: discovery previously degraded to a silently empty list and refresh
  to an unsupported-driver error.

## [0.1.0-alpha.2] - 2026-11-09

Adds schema management: creating and altering tables, columns, indexes, foreign
keys and views from Tabularis's dialogs. Tested against CockroachDB v24.3 and
the latest release.

### Added

- **Schema management**: `get_create_table_sql`, `get_add_column_sql`,
  `get_alter_column_sql`, `get_create_index_sql`, `get_create_foreign_key_sql`,
  `drop_index`, `drop_foreign_key`, `create_view`, `alter_view` and `drop_view`.
  - Primary keys are named `<table>_pkey`, composite keys work, and `SERIAL`
    columns keep their width (`SMALLSERIAL`, `SERIAL4`, `SERIAL`).
  - A new primary key column is added and then extends the table's key through
    `ALTER PRIMARY KEY` (CockroachDB rejects `ADD COLUMN .. PRIMARY KEY` on a
    table that already has a key). A table with no key still generates, with a
    warning comment.
  - Altering a column emits one statement per change (rename, type, nullability,
    default, description). A change that converts data gets `USING` and a note
    about the session setting CockroachDB v24.3 needs.
  - Indexes are dropped as `schema.table@index`, so an index name shared by two
    tables is never ambiguous.
  - A view whose columns change is replaced by dropping and creating it in one
    transaction, so a failure in between restores the old view. A view's query
    resolves unqualified table names in the view's own schema.
  - Types, default expressions and view queries are validated before they are
    used in SQL (no `;`, no comment, nothing left open), names are always quoted,
    foreign key actions are limited to the five SQL actions, and drops never
    cascade.

### Changed

- `docs/architecture/04-ddl.md` records the host's real request and reply shapes
  and what was verified on v24.3 and v26.3.

### Known limitations

Tracked in [#16](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/issues/16):

- `EXPLAIN` is not implemented; the explain button returns "Method not found".
- Materialized views, sequences, routines, triggers, multi-region metadata and
  the schema snapshot (ER diagram) are not provided yet.
- Schema management follows what the host's dialogs send. Options they do not
  offer are not generated: `STORING`, hash-sharded, inverted and partial indexes,
  `NOT VALID` foreign keys, comments on tables and schemas, and `LOCALITY`.
- On v24.3, a type change that converts data needs
  `SET enable_experimental_alter_column_type_general = true` in the same session.
  The host runs each generated statement separately, so the setting is explained
  in a comment and not emitted; v26.3 needs nothing.
- Replacing a view whose columns change makes it invisible for about 70 ms. A
  view other views depend on cannot be replaced, and an index behind a referenced
  `UNIQUE` constraint is not dropped (the error gives the `CASCADE` statement).
- Not exercised against a real CockroachDB Cloud cluster, nor query cancellation
  behind a load balancer; a real `40001` retry of an implicit statement could not
  be provoked on the tested releases.

## [0.1.0-alpha.1] - 2026-10-27

First public alpha. Connecting, browsing, querying and row editing work;
DDL generation and `EXPLAIN` are not implemented yet (see "Known limitations").
Tested against CockroachDB v24.3 and the latest release.

### Added

- **Connection and TLS**: pooled connections with keepalives and a 10 s connect
  timeout; TLS modes `disable`, `prefer`, `require`, `verify-ca` (hostname
  mismatch tolerated) and `verify-full`; custom CA and client certificates
  (PKCS#8, PKCS#1 and SEC1 keys); `cockroachdb://`, `cockroach://`,
  `postgresql://` and `postgres://` connection strings, including
  `options=--cluster=...` for CockroachDB Cloud. The server version is read
  from `version()`, other servers are refused with a pointer to the PostgreSQL
  driver, and common connection errors are explained.
- **Schema browsing**: databases, schemas, tables (comments, row estimates),
  views, columns (canonical types, comments, primary keys, hidden columns
  excluded), indexes (`STORING`, expression and hash-sharded columns handled),
  composite foreign keys, and `SHOW CREATE TABLE` DDL.
- **Result decoding**: exact `INT8` (a string beyond 2^53), `DECIMAL`, `JSONB`,
  `BYTES`, dates, times, intervals, UUID, `INET`, `BIT`, arrays, enums, spatial
  values, `VECTOR`, `TSVECTOR` and `TSQUERY`.
- **Query execution**: `execute_query` and `execute_query_batch` with
  pagination that understands comments, strings and `LIMIT`/`OFFSET`;
  transactions that span several runs of an editor tab (`session_id`,
  `release_session`); query cancellation; automatic retry of implicit
  transactions on `40001`; the transaction state is read from the server.
  Errors carry the SQLSTATE, `DETAIL` and `HINT`. A host display limit never
  changes what a statement writes, and session settings never leak to the next
  tab.
- **Row editing**: `insert_record`, `update_record` and `delete_record`, with
  type-aware binding, composite and `NULL` keys, the hidden `rowid` for tables
  without a primary key, and `BEGIN READ WRITE` so edits work on read-only
  default connections. A key that would change more than one row is refused,
  an empty key is refused, and editing a vanished row is a conflict.
- **BLOBs**: `fetch_blob_as_data_url`, `save_blob_to_file`, and upload of a
  picked file (`BLOB_FILE_REF`) within the host's `maxBlobSize`.
- Plugin settings `poolMaxSize`, `retryMaxAttempts` and `applicationName`.
- `.tabularium` manifest with CockroachDB metadata, icon, capabilities, data
  types, type mappings and plugin settings.
- CI (tests, clippy, rustfmt, manifest validation, markdownlint, cargo-audit,
  live CockroachDB tests on the oldest LTS line and the latest release),
  release and version-suggestion workflows, and the architecture documents in
  `docs/architecture`.

### Known limitations

Tracked in [#16](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/issues/16):

- `EXPLAIN` is not implemented; the explain button returns "Method not found".
- DDL helpers (`get_create_table_sql`, `get_add_column_sql`,
  `get_alter_column_sql`, `get_create_index_sql`,
  `get_create_foreign_key_sql`, `drop_index`, `drop_foreign_key`) and view
  mutations are not implemented. The manifest advertises them, so the UI
  offers them and they fail. Running DDL as SQL in the editor works.
- Materialized views, sequences, routines, triggers, multi-region metadata and
  the schema snapshot (ER diagram) are not provided yet.
- Not exercised against a real CockroachDB Cloud cluster, nor query
  cancellation behind a load balancer; a real `40001` retry of an implicit
  statement could not be provoked on the tested releases.
