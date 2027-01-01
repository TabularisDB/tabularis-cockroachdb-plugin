# 09 · Testing

## Unit tests (no server)

Each pure function sits next to a sibling `_tests.rs` file and runs in
`cargo test --bins`.

| Area | What to assert |
| --- | --- |
| URI parsing | All four schemes; case-insensitive scheme; empty path gives `defaultdb`; missing port gives `26257`; `26258` is kept; empty credentials; `options=--cluster%3Dx` is decoded once; `sslrootcert` overrides the form |
| Version parsing | `CockroachDB CCL v24.3.4 (...)`, `CockroachDB OSS v23.1.0`, pre-release tags (`v25.2.0-beta.1`), a vanilla PostgreSQL `version()` returns `None` |
| Identifier quoting | Embedded `"` is doubled; mixed case kept; every catalog statement has exactly two name parts, with no database part |
| Catalog SQL | The requested schema is used, never replaced by `public`; the primary key join includes `tc.table_name = kcu.table_name`; the batch form adds `c.table_name` |
| Index grouping | `implicit` and `storing` rows dropped; `seq_in_index` order and renumbering; primary key detection |
| FK pairing | A two-column FK pairs columns by position |
| Binding cascade | Each step, and the order: enum before text, `DECIMAL` before numbers, `INT8` from string |
| Result encoding | `INT8` at 2^53 − 1 is a number, 2^53 and `unique_rowid()`-sized values are strings; `DECIMAL` is a string; `JSONB` is a JSON value |
| DDL generators | `table@index` in `DROP INDEX` and index renames; `ALTER PRIMARY KEY`; no `COMMENT ON VIEW`; `STORING` instead of `INCLUDE`; `CREATE OR REPLACE VIEW` for `alter_view` |
| Retry classifier | `40001` retried only outside a user transaction and before streaming; `40003` never retried |
| `runs_outside_transaction` (unit tests only) | Expect `true` for `SET CLUSTER SETTING` and non-detached `BACKUP`, `RESTORE`, `IMPORT`. Expect `false` for detached jobs. Also test leading comments and lower case. |
| EXPLAIN parser | The fixtures listed in [06](./06-explain.md) |
| TLS verifier | `verify-ca` accepts a valid chain with a mismatched hostname; `verify-full` rejects it (locally generated CA, no server) |

## Live-cluster tests

`tests/live_db.rs` drives the compiled binary over stdio, the way the host
does, against a real node. The decoding and binding tests inside the crate
(`src/extract_tests.rs`, `src/binding_tests.rs`) also need the node. CI runs
every test, with the node configured through these variables:

| Variable | Meaning | CI value |
| --- | --- | --- |
| `COCKROACH_HOST` | Node to test against. Without it, live tests skip. | `127.0.0.1` |
| `COCKROACH_PORT` | Node port. | `26257` (the default) |
| `REQUIRE_LIVE_DB` | Turns a missing `COCKROACH_HOST` into a failure. | `1` |

**Run live tests only on a disposable CockroachDB node.** The test nodes run
`--insecure`; tests connect as `root` to `defaultdb` and drop fixed-name
objects, including `DROP SCHEMA IF EXISTS live_introspection CASCADE` before
seeding. Existing objects with these names are not protected.

**A skipped test is reported as passed.** Rust has no "skipped" result, so a
live test with no node returns early and counts as a success. `REQUIRE_LIVE_DB`
is the guard: with it set, a missing host fails the test, and an unreachable
configured node fails on its first connection. CI sets it. Locally you can
leave it unset to run the pure tests without a node. The variable names are
read in two places only, `tests/live_db.rs` and `src/testenv.rs`; keep them in
step with `.github/workflows/ci.yml`.

Live coverage includes:

- `test_connection` returns the version string; a wrong port fails cleanly.
- Two tables in one schema that both have an index called `idx_name`;
  `get_indexes` and `drop_index` target the right one.
- Two tables whose primary keys are both `<table>_pkey`; `get_columns` marks
  only each table's own key columns.
- A table without a primary key: `rowid` is hidden from `get_columns`, and
  update/delete by `rowid` work.
- A table with a `SERIAL` key: the inserted key survives a round trip through
  `insert_record` → `update_record` → `delete_record` with no precision loss.
- Composite foreign key.
- Enum column: read as label, write via cast.
- `JSONB`, `DECIMAL`, `BYTES`, `UUID`, `INET`, `INTERVAL`, `STRING[]` round
  trips.
- A view and a materialized view: listing, definition, refresh.
- A forced `40001`. The server retries a plain implicit-transaction conflict
  itself, so the client never sees it. The error only surfaces once part of
  the result has been flushed (over 512 KiB), so the tests stream ~3 MB from a
  slow `SELECT ... FOR UPDATE` and abort it with a `PRIORITY HIGH` write,
  counting runs through `SHOW CLUSTER STATEMENTS`. The implicit statement is
  retried once and succeeds; with `retryMaxAttempts` set to N it runs N + 1
  times and then returns the error (0: one run); a user transaction gets the
  error without a retry.
- `cancel` on `SELECT pg_sleep(30)` returns a cancelled error within a
  second.
- `EXPLAIN` and `EXPLAIN ANALYZE` on a join parse into a tree with
  `relation` and row counts.
- `ALTER PRIMARY KEY` on a populated table.

## CI matrix

`.github/workflows/ci.yml` runs the live tests against:

- `cockroachdb/cockroach:latest-v24.3`: the oldest supported LTS line
- `cockroachdb/cockroach:latest`: the newest release

When a line goes out of support, bump the first entry and the "Supported
versions" note in [README](./README.md). Behavior marked "verify on the CI
matrix" in these documents gets a live test before the code depends on it.

## Secure-mode tests

CI runs an insecure node. `scripts/secure-mode/run.sh [image]` covers the TLS
side locally: it generates a CA, node and client certificates, starts a secure
node in Docker, and runs two Python files against the compiled plugin.

- `scenarios.py`: 21 connection cases. `verify-full` with a client certificate,
  with certificate auth for a second user and with a password; `verify-ca`
  against a certificate whose SAN lacks the host used (`::1`); `require`,
  `prefer` and the default mode; `disable` against a secure node; a wrong
  password, a missing or wrong CA, a missing key file, a key that does not
  match its certificate, a client certificate for another user; and the same
  through `cockroachdb://` and `postgresql://` URIs.
- `operations.py`: queries, writes, metadata, `EXPLAIN ANALYZE`, the schema
  snapshot, `insert_record` and query cancellation over `verify-full` with a
  client certificate, plus a check that two connections with different TLS
  settings never share a pool.

Run it on both CI images (`cockroachdb/cockroach:latest` and
`cockroachdb/cockroach:latest-v24.3`) and record the result in the release PR.
It needs Docker, Python 3 and a built plugin. Optional overrides are
`SECURE_PORT` (default `26260`) and `PLUGIN_BIN` (default
`target/debug/cockroachdb-plugin`).

## Cloud and port forwarding

The [plugin checks](../../README.md#known-limitations) passed on CockroachDB Cloud Basic
(v26.2) with password authentication and `verify-full` using the platform
certificate store. To repeat them, run `cargo build`, set `CRDB_CLOUD_URL`
to a Cloud connection string and run `python3 scripts/cloud-check/run.py`
against a disposable database. The script creates uniquely named table and
function fixtures in `public`. Cleanup attempts to drop only fixtures whose
`CREATE` the server acknowledged; a naming collision aborts setup rather than
replacing an existing object.
Optional overrides are `PLUGIN_BIN` (default `target/debug/cockroachdb-plugin`)
and `CANCEL_TRIALS` (default `5`). It checks metadata, pagination,
`EXPLAIN ANALYZE`, row edits,
routines and repeated cancellation. It also compares routing without
`options` by host name and by IP address (issue #39).

The plugin also connected through a real `ssh -L` tunnel to a secure node.
The local forwarder in `tests/live_db.rs` covers queries and cancellation,
pool selection after a port change and the `CANCEL QUERIES` fallback when
the forwarder drops a pgwire cancel request. These checks exercise the
plugin's connection to a forwarded port. They do not cover the SSH tab
in Tabularis.

## Manual checks in Tabularis

`just dev-install`, then in the app:

1. CockroachDB appears in the database picker with its icon and color.
2. The connection form defaults to port `26257` and user `root`.
3. The schema tree shows databases, schemas, tables, views, materialized
   views; `system` and `crdb_internal` are hidden.
4. Editing a row in a table with a `SERIAL` key saves the right row.
5. Visual EXPLAIN shows the plan tree.
6. Connect through the Tabularis SSH tab and run a query.

Take the registry screenshots during this pass and add them to `assets/` and
to `screenshots` in `.tabularium`.

### Registry screenshots

Create an empty, disposable database named `demo` on a local `--insecure`
node. From the repository root, load the data with the CockroachDB SQL CLI:

```bash
cockroach sql --insecure --database=demo < scripts/demo-data.sql
```

Use the CLI, not the SQL editor or any client that continues after an error.
The script uses the CLI's `\set errexit true` command to stop at the first
error. If `shop` already exists, the load stops without changing it. A load
that fails after creating `shop` can leave a partial schema because earlier
statements have already committed. Start again with a new disposable database.

The script creates the `shop` schema with 4 tables with foreign keys, an enum,
a view, a materialized view, 3 functions and a procedure, 2,000 customers and
6,000 orders, with statistics. Connect to `demo`, pick the `shop` schema, and
take these in a dark theme at one window size, with no personal data on screen:

| File | What it shows |
| --- | --- |
| `01-database-picker.png` | CockroachDB, with its icon, in the database picker |
| `02-connection-form.png` | The connection form with port `26257`, user `root` and the SSL modes |
| `03-schema-browser.png` | The explorer for `shop`: tables, a view, a materialized view and routines |
| `04-query-results.png` | `SELECT * FROM shop.orders ORDER BY id` with pagination |
| `05-visual-explain.png` | Visual Explain with Analyze on a join (graph view) |
| `06-er-diagram.png` | The ER diagram of `shop` (needs `get_schema_snapshot`) |
| `07-routines.png` | The Run dialog of `shop.add_tax`, or the routine list with overloads |

`01` to `05` and `07` are taken and listed in `.tabularium`; `02` was retaken on
`1.1.0`. `06` (the ER diagram) is still to add, on the `shop` data. `07` shows
the routine list with the overloaded `add_tax` and its definition rather than the
Run dialog. Retake `02` when the version or the manifest description changes.

Each entry in `.tabularium` needs `url` (the `raw.githubusercontent.com` path
on `main`), `caption` and `alt`.
