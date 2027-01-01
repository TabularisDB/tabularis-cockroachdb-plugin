# CLAUDE.md

## Status

Stable (`2.0.3`). Connection and TLS, schema browsing, result decoding,
query execution (batches, sessions, cancellation, retries), row editing with
BLOBs, schema management (create/alter table and column, indexes, foreign
keys, views), materialized views (listing, columns, definition, refresh),
routines (list, parameters, definition, call SQL, create template, drop), the
schema snapshot and `explain_query` (text-tree parser) are implemented and
tested, as are triggers (create and drop on v24.3+, list and definition on
v24.3.3+). Not implemented: sequences and multi-region database metadata
(the host has no call for them). The `.tabularium` manifest declares the
driver's capabilities and advertises only what is implemented.
Tracked in issue #16. What to build, and in which order, is specified in
`docs/architecture/` (start at `docs/architecture/README.md`).

## Build & Test

```bash
cargo build              # Debug build
cargo build --release    # Release build
cargo test               # Unit and integration tests (live tests need a server)
cargo clippy --all-targets -- -D warnings  # Lint
cargo fmt --all          # Format
just dev-install         # Build and install into the local Tabularis plugins dir
```

Tests that need a server skip without `COCKROACH_HOST` (Rust reports a skip as
a pass). CI sets `REQUIRE_LIVE_DB=1` to make a missing host a failure.
**Use only a disposable node:** the tests use `root` on `defaultdb` and drop
fixed-name objects, including `live_introspection` with `CASCADE`. Run locally with
`COCKROACH_HOST=127.0.0.1 REQUIRE_LIVE_DB=1 cargo test`.

Local cluster for manual and live tests:

```bash
docker run -d --name crdb -p 26257:26257 -p 8080:8080 \
  cockroachdb/cockroach:latest start-single-node --insecure
```

## Architecture Rules

- All RPC handlers return `serde_json::Value`; dispatch lives in `src/rpc.rs`,
  handlers in `src/handlers/` by domain (metadata, query, crud, ddl).
- CockroachDB access goes through `src/client.rs`. The pool cache key must
  include every TLS parameter and the `options` / cluster routing value, not
  just `host:port:database:user`.
- Never assume PostgreSQL catalog behavior. CockroachDB's `pg_catalog` is an
  emulation: several columns are always empty or zero. Each catalog query in
  `docs/architecture/02-introspection.md` notes the source that is reliable.
- Treat `SQLSTATE 40001` as retryable only for implicit (single-statement)
  transactions. Inside a user `BEGIN`, surface the error.
- Never write to `stdout` outside the JSON-RPC response loop in `main.rs`.
  Any stray write corrupts the protocol stream. Log to stderr.

## Key Patterns

- **Adding an RPC method**: add it to `rpc.rs`'s dispatch table, implement it
  in the matching `handlers/` module, and check whether a capability flag in
  `.tabularium` depends on it (`docs/architecture/08-capabilities.md`).
- **Version gates**: features that depend on the server release (vector
  indexes, triggers, stored procedures, `ALTER PRIMARY KEY` details) check the
  parsed server version, never a feature probe that runs DDL.
- **Testing**: pure logic (SQL builders, value binding, version parsing, URL
  parsing, EXPLAIN parsing) gets unit tests in a sibling `_tests.rs` file.
  Behavior that depends on the server goes in `tests/live_db.rs`, which CI
  runs against a real CockroachDB node.
- **PR titles and versioning**: Use a Conventional Commits title. The version
  suggestion defaults to `stable`. Use `prerelease:alpha`, `prerelease:beta`,
  or `prerelease:rc` only to opt into a preview. See the README's
  "Contributing: PR Titles & Versioning".
