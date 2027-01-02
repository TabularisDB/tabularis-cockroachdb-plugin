<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/TabularisDB/tabularis/main/.github/assets/banner-dark.png" />
    <img src="https://raw.githubusercontent.com/TabularisDB/tabularis/main/.github/assets/banner-light.png" alt="tabularis — the database client your AI agent can actually use" width="600" />
  </picture>

  <br/>

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/TabularisDB/tabularis-cockroachdb-plugin/main/assets/cockroachdb-banner-dark.png" />
    <img src="https://raw.githubusercontent.com/TabularisDB/tabularis-cockroachdb-plugin/main/assets/cockroachdb-banner-light.png" alt="Native CockroachDB support" width="600" />
  </picture>
</div>

# tabularis-cockroachdb-plugin

<p align="center">

![Release](https://img.shields.io/github/v/release/TabularisDB/tabularis-cockroachdb-plugin?include_prereleases&style=flat)
![Downloads](https://img.shields.io/github/downloads/TabularisDB/tabularis-cockroachdb-plugin/total.svg?style=flat)
![CI](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/workflows/CI/badge.svg)

</p>

A [CockroachDB](https://www.cockroachlabs.com/) driver plugin for
[Tabularis](https://github.com/TabularisDB/tabularis), the open-source database
client.

This plugin connects Tabularis to CockroachDB through a standalone Rust
executable that speaks JSON-RPC 2.0 over stdio. CockroachDB uses the PostgreSQL
wire protocol, but its catalog, type system, DDL, transaction model, and
`EXPLAIN` output differ from PostgreSQL in ways that a plain PostgreSQL driver
gets wrong. This plugin handles those differences natively.

> **Status: stable (`2.1.0`).** Connecting (including TLS and certificate
> auth), browsing the schema, running queries with cancellation and retries,
> editing rows, managing tables, columns, indexes, foreign keys and views,
> materialized views, `EXPLAIN` / `EXPLAIN ANALYZE` as visual plans, and
> browsing, running, creating and dropping functions and procedures, and
> creating and dropping triggers (v24.3+), and browsing them (v24.3.3+), all work.
> Sequences and database-level multi-region metadata are not available; see
> [Known limitations](#known-limitations). The `.tabularium` manifest
> advertises only what is implemented.
> Implementation follows [`docs/architecture`](./docs/architecture/README.md).
>
> **Requires Tabularis v0.29.0 or later** (column comments and connection
> field overrides in the manifest). Tested against CockroachDB v24.3 (the
> oldest supported LTS line) and the latest release.

## Table of Contents

- [Features](#features)
- [Known limitations](#known-limitations)
- [Connection Configuration](#connection-configuration)
- [Supported CockroachDB Data Types](#supported-cockroachdb-data-types)
- [Installation](#installation)
- [How It Works](#how-it-works)
- [Building from Source](#building-from-source)
- [Development](#development)
- [Start Here: Contributing](#start-here-contributing)
- [Architecture Documents](#architecture-documents)
- [Maintainers](#maintainers)
- [License](#license)

## Features

Available in this release:

- **Connection and TLS**: pooled connections, `disable`, `prefer`, `require`,
  `verify-ca` and `verify-full` modes with a custom CA and client certificates
  (PKCS#8, PKCS#1 and SEC1 keys, as `cockroach cert create-client` writes),
  `cockroachdb://`, `cockroach://`, `postgresql://` and `postgres://` connection
  strings, and `options=--cluster=...` passed through for CockroachDB Cloud.
  The plugin reads the real server version from `version()` and refuses to
  connect to a server that is not CockroachDB.
- **Schema browsing**: databases, schemas, tables (with comments and row
  estimates), views, materialized views (listing, columns, definition and
  `REFRESH`), columns (canonical types, comments, primary keys), indexes
  (explicit key columns and expressions, excluding `STORING` and implicit
  columns), foreign keys including
  composite ones, and the `SHOW CREATE TABLE` DDL. Hidden columns such as
  `rowid` and `crdb_region` are excluded by default.
- **Query execution**: pagination that understands comments, strings and
  `LIMIT`/`OFFSET`, script batches, transactions that span several runs of an
  editor tab, query cancellation, and automatic retry of implicit
  transactions on serialization failures (`SQLSTATE 40001`). Errors carry the
  SQLSTATE, `DETAIL` and `HINT`. `INT8` values beyond JavaScript's safe range
  arrive as strings, so `unique_rowid()` keys are never rounded.
- **Row editing**: insert, update and delete from the data grid with
  type-aware binding for `STRING`, `INT8`, `DECIMAL`, `UUID`, `JSONB`,
  `BYTES`, arrays, `INET`, enums and more. Composite keys, `NULL` keys, tables
  without a primary key (through the hidden `rowid`) and connections that
  default to read-only all work. An edit whose key would change more than one
  row is refused, and editing a row that no longer exists is reported as a
  conflict, not as a success.
- **BLOBs**: preview a `BYTES` cell, save it to a file, and upload a file into
  it (up to the host's `maxBlobSize`).
- **Schema management**: create tables (primary key named `<table>_pkey`,
  composite keys, `SERIAL` columns, column comments), add columns (including a
  primary key column, which extends the table's key), alter columns (rename,
  type, default, nullability, comment), create and drop indexes
  (`table@index`, so a name shared by two tables is never ambiguous), create and
  drop foreign keys, and create, replace and drop views. The host previews the
  generated SQL before it runs. Types, defaults and view queries are checked so
  they cannot end the statement or start a comment, names are always quoted, and
  drops never cascade.
- **Triggers** (CockroachDB v24.3+): creates and drops triggers. Listing a
  schema's triggers and viewing their `CREATE TRIGGER` text need v24.3.3 or
  newer. Server versions before v24.3 have no triggers, so the list is empty
  there. `DROP` never cascades.
- **Autocomplete vocabulary**: on top of the PostgreSQL completions, the editor
  suggests CockroachDB keywords (`AS OF SYSTEM TIME`, `REGIONAL BY ROW`,
  `STORING`, `UPSERT`, `RETURNING NOTHING`, `SHOW JOBS`, `SPLIT AT`, `BACKUP`
  and more) and functions (`unique_rowid`, `follower_read_timestamp`,
  `with_max_staleness`, `gateway_region`, ...). Every entry was checked against
  CockroachDB v24.3 and the latest release; `crdb_internal` functions are left
  out because newer releases block them by default. It needs a Tabularis that
  reads `capabilities.sql_syntax`; an older host ignores it and keeps the
  plain PostgreSQL completions.

Planned (see [Known limitations](#known-limitations)):

- **More metadata**: sequences and multi-region awareness (database regions,
  survival goals). The host has no call for them yet.

## Known limitations

These gaps are known and tracked in
[#16](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/issues/16):

- **`EXPLAIN` shows the plan tree only.** `EXPLAIN` and `EXPLAIN ANALYZE` render
  in Visual Explain. `EXPLAIN (DISTSQL)`, `(OPT)` and statement bundles are left
  to the SQL editor, and CockroachDB prints no costs, so cost columns are empty.
- **Schema management follows what the host's dialogs send.** CockroachDB
  options they do not offer are not generated: `STORING`, hash-sharded,
  inverted and partial indexes, `NOT VALID` foreign keys, comments on tables and
  schemas, and multi-region `LOCALITY`. Run those as SQL in the editor.
- **A type change that converts data needs a session setting on v24.3.** The
  generated `ALTER COLUMN .. TYPE .. USING` works as it is on v26.3. On v24.3 the
  server refuses it unless `SET enable_experimental_alter_column_type_general =
  true` runs in the same session, so run both together as one script. The host
  runs each generated statement separately, which is why the setting is explained
  in a comment and not emitted.
- **Replacing a view whose columns change** (not just appending one) drops and
  recreates it; it can be briefly unavailable. If the view has a comment, the
  replacement is staged and commented before the swap. A view that other views
  depend on cannot be replaced, and an index that backs a referenced
  `UNIQUE` constraint is not dropped: the error says so, and the exact
  `... CASCADE` statement is given for the SQL editor.
- **Triggers follow what CockroachDB supports.** There are no column lists
  (`UPDATE OF col`) on either supported release, and statement-level triggers
  (`FOR EACH STATEMENT`) exist only on newer releases than v24.3. CockroachDB
  cannot look up a trigger whose name needs quoting (mixed case or spaces) with
  `SHOW CREATE TRIGGER`: such a trigger is listed under its real name and can be
  dropped, its definition is shown on the latest release, and on v24.3 the
  entry has no definition.
- **Not yet listed in the sidebar**: sequences and database-level
  multi-region metadata (the host has no call for them). Routines (functions
  and procedures, v22.2+ and v23.2+) are listed with their parameters and
  definition, and can be run, created from a template, edited and dropped.
  Call previews cast arguments to the selected overload's declared types when
  the host supplies `identity_args`. Older hosts omit the signature and get
  untyped calls; if ambiguous, add casts in the editor.
- **SSH tunnels** are set up by Tabularis; the plugin only receives
  `127.0.0.1:<port>`. Checked against a real `ssh -L` tunnel to a secure
  node: connect, query, `EXPLAIN ANALYZE`, `cancel` of `pg_sleep(60)` and
  reconnecting through a new tunnel port (and after the tunnel came back on the
  same port) all work. The Tabularis SSH tab itself was not exercised. See
  [SSH tunnels](#ssh-tunnels) for the SSL mode to use.
- **CockroachDB Cloud**: checked on a Basic cluster (v26.2) with
  `verify-full`, the platform certificate store and password auth: metadata,
  pagination, `EXPLAIN ANALYZE`, row edits, routines and `cancel` work. Cloud's
  proxy drops pgwire cancel requests, so `cancel` falls back to `CANCEL QUERIES`
  after 500 ms (`scripts/cloud-check/run.py` repeats these checks). Cloud
  routes by the TLS host name, so `options=--cluster%3D<routing-id>` is only
  needed when connecting by IP address or through an SSH tunnel.
- **Pagination of an unusual `LIMIT` form** (`LIMIT ALL`, `FETCH FIRST`) wraps
  the statement in a subquery. CockroachDB orders such a subquery in practice,
  but SQL does not guarantee it.

## Connection Configuration

| Field | Default | Notes |
| --- | --- | --- |
| Host | `localhost` (form only) | Any node or load balancer. Direct RPC clients must supply a host field or a URI containing a host. |
| Port | `26257` | CockroachDB's SQL port, not PostgreSQL's `5432`. |
| Username | `root` | |
| Password | | Leave empty for certificate authentication or `--insecure` dev clusters. |
| Database | `defaultdb` | |
| SSL mode | `prefer` | Use `verify-full` for CockroachDB Cloud and `disable` for `--insecure` dev clusters. |

Connection strings are accepted with the `cockroachdb://`, `cockroach://`,
`postgresql://` and `postgres://` schemes:

```text
cockroachdb://root@localhost:26257/defaultdb?sslmode=disable
postgresql://root@localhost:26257/defaultdb?sslmode=verify-full
postgresql://user:pass@free-tier.gcp-us-central1.cockroachlabs.cloud:26257/defaultdb?sslmode=verify-full&options=--cluster%3Dmy-cluster-123
```

The `options=--cluster=<routing-id>` parameter is passed through unchanged for
CockroachDB Cloud (serverless/Basic) clusters.

`cockroachdb://` and `cockroach://` select this driver automatically. A
`postgresql://` string is handled by this driver once CockroachDB is picked as
the connection type.

### SSH tunnels

Tabularis opens the tunnel and passes the plugin a local endpoint, so the
plugin connects to `127.0.0.1` (or `localhost`), not to the cluster's own
name. That matters for TLS:

| SSL mode | Through a tunnel |
| --- | --- |
| `verify-ca` | Works. Checks the certificate chain against your CA, skips the host name. Use this when the node certificate does not list `127.0.0.1` or `localhost`. |
| `verify-full` | Works if the node certificate lists the name the plugin connects to (`127.0.0.1` or `localhost`); checked through a real tunnel with both. Otherwise the error is "The server certificate does not cover this host name"; switch to `verify-ca`. |
| `require`, `prefer` | Work, without verifying the certificate. |
| `disable` | Plain TCP; the SSH tunnel is the only encryption. |

A change to the tunnel's local host or port selects a different pool entry.
The cache does not track tunnel identity: a new tunnel with identical effective
connection settings can reuse an existing entry.

### Plugin settings

| Key | Default | Purpose |
| --- | --- | --- |
| `poolMaxSize` | `10` | Positive integer, capped at `1000`, for each of the separate query and metadata pools. |
| `retryMaxAttempts` | `3` | Nonnegative integer, capped at `100`; `0` disables retries. Applies on `40001` to implicit statements and whole driver-owned CRUD transactions, not user transactions. |
| `applicationName` | `tabularis` | `application_name` reported to the cluster. Whitespace is trimmed; blank keeps the default. |

Missing or invalid setting values keep their defaults.

## Supported CockroachDB Data Types

The column editor offers the types CockroachDB actually stores, using their
canonical names: `INT2`, `INT4`, `INT8`, `FLOAT4`, `FLOAT8`, `DECIMAL`,
`STRING`, `VARCHAR`, `CHAR`, `BOOL`, `DATE`, `TIME`, `TIMETZ`, `TIMESTAMP`,
`TIMESTAMPTZ`, `INTERVAL`, `UUID`, `JSONB`, `BYTES`, `BIT`, `VARBIT`, `INET`,
`GEOMETRY`, `GEOGRAPHY`, `TSVECTOR`, `TSQUERY`, `VECTOR`, and `OID`. Arrays of
any non-array type and user-defined `ENUM` types are read and written as well.

PostgreSQL aliases are accepted on input and normalized: `INTEGER` and `INT`
become `INT8`, `TEXT` becomes `STRING`, `JSON` becomes `JSONB`, `BYTEA` becomes
`BYTES`, and `SERIAL` becomes an `INT8` column with a `unique_rowid()` default. The
server widens `SERIAL4` and `SMALLSERIAL` to `INT8`, so the DDL generator emits
`INT4`/`INT2 GENERATED BY DEFAULT AS IDENTITY` for narrow auto-increment columns.
See [`docs/architecture/03-types.md`](./docs/architecture/03-types.md).

## Installation

### From the Tabularium registry

Once a release is published, open **Settings → Plugins** in Tabularis, search
for **CockroachDB**, and click **Install**.

### Manual installation

1. Download the archive for your platform from
   [Releases](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/releases):
   `cockroachdb-plugin-linux-x64.zip`, `-linux-arm64.zip`, `-darwin-x64.zip`,
   `-darwin-arm64.zip` or `-win-x64.zip`. Pre-releases such as `0.1.0-alpha.1`
   are marked as such on that page.
2. Extract it into the Tabularis plugins folder:

| OS | Path |
| --- | --- |
| Linux | `~/.local/share/tabularis/plugins/drivers/cockroachdb/` |
| macOS | `~/Library/Application Support/tabularis/plugins/drivers/cockroachdb/` |
| Windows | `%APPDATA%\tabularis\plugins\drivers\cockroachdb\` |

1. Restart Tabularis, or toggle the plugin in **Settings → Plugins**.

## How It Works

```text
Tabularis (host) ──stdin──▶ cockroachdb-plugin ──pgwire/TLS──▶ CockroachDB cluster
                 ◀─stdout──  (JSON-RPC 2.0)
```

Tabularis starts the executable and exchanges one JSON-RPC message per line.
The plugin keeps separate query and metadata pools for the effective connection
settings and translates each RPC
(`get_tables`, `execute_query`, `explain_query`, ...) into CockroachDB SQL.

## Building from Source

### Prerequisites

- Rust stable (`rust-toolchain.toml` selects the floating stable channel)
- [`just`](https://github.com/casey/just) 1.44 or newer (optional)
- Docker, for a local CockroachDB node

### Build and install locally

```bash
just build          # cargo build
just release        # cargo build --release
just dev-install    # build and copy into the Tabularis plugins folder
```

### Local CockroachDB node

```bash
docker run -d --name crdb -p 26257:26257 -p 8080:8080 \
  cockroachdb/cockroach:latest start-single-node --insecure
```

Connect with host `localhost`, port `26257`, user `root`, database
`defaultdb`, and SSL mode `disable`. The DB Console is at
<http://localhost:8080>.

## Development

```bash
just test           # Cargo unit and integration tests (live tests need a server)
just lint           # clippy -D warnings
just fmt            # rustfmt
just repl           # preview JSON-RPC requests without invoking the plugin
```

Manual JSON-RPC call:

```bash
echo '{"jsonrpc":"2.0","method":"initialize","id":1}' | ./target/debug/cockroachdb-plugin
```

Tests that need a server run against a real CockroachDB node: the integration
tests in `tests/live_db.rs`, and the decoding and binding tests inside the
crate. **Use only a disposable CockroachDB node.** The tests use `root` on
`defaultdb` and drop fixed-name objects, including `live_introspection`
with `CASCADE`. Point them at the disposable local node from above:

```bash
COCKROACH_HOST=127.0.0.1 cargo test
```

Without `COCKROACH_HOST` those tests skip, and Rust reports a skip as a pass.
CI therefore also sets `REQUIRE_LIVE_DB=1`, which turns a missing host into a
failure, and runs everything against the oldest supported LTS line and the
latest CockroachDB image. See
[`docs/architecture/09-testing.md`](./docs/architecture/09-testing.md).

## Start Here: Contributing

New to the plugin? Try one of these starter issues:

| Issue | Where to start | What done looks like |
| --- | --- | --- |
| [#178: Capability docs](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/issues/178) | [`08-capabilities.md`](./docs/architecture/08-capabilities.md) | Match the capability table to the manifest and document the session RPCs. |
| [#184: Test harness docs](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/issues/184) | [`09-testing.md`](./docs/architecture/09-testing.md) | Spell out the full Docker image name and list the harness overrides. |
| [#154: Index column validation](https://github.com/TabularisDB/tabularis-cockroachdb-plugin/issues/154) | [`src/handlers/ddl.rs`](./src/handlers/ddl.rs) | Reject malformed input and test that valid column lists keep their order. |

The docs tasks don't need Rust or a database. For #154, start with a Rust
regression test; you don't need CockroachDB to get started. If one of these
issues is closed, see the [open good first issues][good-first-issues].

Read the [contributor quickstart](./CONTRIBUTING.md) for setup and tests.
Draft PRs and setup questions are welcome.

[good-first-issues]: https://github.com/TabularisDB/tabularis-cockroachdb-plugin/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22

### Contributing: PR Titles & Versioning

PR titles must follow [Conventional Commits](https://www.conventionalcommits.org/)
(`type: subject`, `type(scope): subject`, or `type!: subject` for a breaking
change). CI enforces this on every PR. Add a `BREAKING CHANGE:` footer to the
PR description for breaking changes that don't fit in the title.

Version suggestions use the `stable` release channel by default, so no
prerelease label is needed for normal changes. Add `prerelease:alpha`,
`prerelease:beta`, or `prerelease:rc` to target a preview build of the next
version.

| PR title type | Version impact |
| --- | --- |
| `feat` | minor |
| `fix`, `refactor`, `perf` | patch |
| `docs`, `style`, `chore`, `test`, `ci`, `build` | none |
| any type with `!` or a `BREAKING CHANGE:` footer | major |

To cut a release, push a tag with `v` followed by the full `.tabularium`
version. A suffix such as `-rc.1` marks a prerelease. The release workflow
uses the section in `CHANGELOG.md` whose heading matches the tag without
its leading `v`, including any prerelease suffix. The section must contain
release notes. For example, `v0.1.0-rc.1` uses:

```markdown
## [0.1.0-rc.1]

- Describe a change included in this release candidate.
```

1. In one PR, set the version in `.tabularium` and `Cargo.toml` (then run
   `cargo build` so `Cargo.lock` follows). Move the `[Unreleased]` notes
   into the matching version section of `CHANGELOG.md`.
2. After it merges, tag that commit and push the matching tag. For a stable
   release, use `git tag vX.Y.Z && git push origin vX.Y.Z`.

## Architecture Documents

[`docs/architecture`](./docs/architecture/README.md) specifies what to build,
area by area: connection and detection, catalog introspection, types, DDL,
query execution and transactions, EXPLAIN, CRUD and export, capabilities, and
the test plan.

## [Changelog](./CHANGELOG.md)

## Maintainers

- [@1-DARK](https://github.com/1-DARK)

## License

Apache-2.0. CockroachDB is a trademark of Cockroach Labs, Inc. This project is
not affiliated with or endorsed by Cockroach Labs.
