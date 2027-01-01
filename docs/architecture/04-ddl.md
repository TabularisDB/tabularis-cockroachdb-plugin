# 04 · DDL

The SQL builders are pure and can be unit-tested without a server. Generator
RPCs return previews for the host to show and run through `execute_query`.
A handler can still use a metadata connection to resolve an omitted schema
or read the existing primary key before generating an add-column preview.

## What the host sends, and what runs where

Read from the host's code and checked against the live plugin; this differs from
the plugin guide in a few places.

| Method | Request fields | Reply |
| --- | --- | --- |
| `get_create_table_sql` | `table_name`, `columns[]`, `schema` | array of statements |
| `get_add_column_sql` | `table`, `column`, `schema` | array of statements |
| `get_alter_column_sql` | `table`, `old_column`, `new_column`, `schema` | array of statements |
| `get_create_index_sql` | `table`, `index_name`, `columns[]`, `is_unique`, `schema` | array of one statement |
| `get_create_foreign_key_sql` | `table`, `fk_name`, `column`, `ref_table`, `ref_column`, `on_delete`, `on_update`, `schema` | array of one statement |
| `drop_index` | `table`, `index_name`, `schema` | `null` (the plugin runs it) |
| `drop_foreign_key` | `table`, `fk_name`, `schema` | `null` (the plugin runs it) |
| `create_view` / `alter_view` | `view_name`, `definition`, `schema` | `null` (the plugin runs it) |
| `drop_view` | `view_name`, `schema` | `null` (the plugin runs it) |

A column is `{name, data_type, is_nullable, is_pk, is_auto_increment,
default_value, comment}`. The generators are previews: the host shows the
statements and then runs **each one as its own `execute_query` call, on
whichever connection is free and without a session**. Three consequences:

- A `SET` cannot be returned as a statement of its own. It would not reach the
  next statement (and the plugin resets session state after every run).
- Every statement must be valid on its own, so a rename comes before the
  changes that use the new name.
- Free-form column types and defaults are validated before insertion into
  generated SQL; structural semicolons, comments and unclosed quotes or
  parentheses are not allowed. View definitions use a separate check: they
  allow comments and trim trailing semicolons, but reject an additional
  statement or an unterminated string, identifier or comment.
- Names are quoted, comment text is a quoted literal, and foreign key actions
  must be one of the five SQL actions.

## Verified on v24.3 and v26.3

| Behavior | Result |
| --- | --- |
| `ALTER COLUMN TYPE` that keeps the data shape (`VARCHAR(n)` wider, `DECIMAL` precision, `TIMESTAMP`→`TIMESTAMPTZ`, `JSON`→`JSONB`) | Runs in place on both |
| `ALTER COLUMN TYPE` that converts data (`INT8`↔`STRING`, `STRING`→`UUID`) | v26.3 runs it. **v24.3 refuses** with `XCEXF` unless `SET enable_experimental_alter_column_type_general = true` is set in the same session. |
| `STRING`→`INT8` without `USING` | Refused on both (`42804`), so a converting change always gets `USING col::type` |
| `ADD COLUMN .. PRIMARY KEY` on a table that has a key | Refused (`42611`). The column is added, then `ALTER PRIMARY KEY USING COLUMNS (<old key>, <new>)` runs. |
| `ADD COLUMN SERIAL`, `SERIAL4`, `SMALLSERIAL` | Work; the width is kept |
| `CREATE OR REPLACE VIEW` appending a column | Works |
| `CREATE OR REPLACE VIEW` changing or dropping a column | Refused with `42P16` on both |
| Incompatible view replacement | The plugin drops and recreates the view in a transaction with `SET LOCAL autocommit_before_ddl = off` so a failed replacement rolls back the drop. |
| `DROP INDEX schema.index` when two tables share the name | Ambiguous (`42P08`); `schema.table@index` is required |
| `DROP INDEX` for the index behind a referenced `UNIQUE` constraint | Refused (`2BP01`); `CASCADE` also drops the foreign keys |

## What the plugin does about it

- **Type changes.** Compatible changes (same family: integers, floats and
  decimals, strings, timestamps, times, JSON, bit strings) are one `ALTER COLUMN
  TYPE`. Anything else gets `USING col::type` and a leading SQL comment saying
  that v24.3 needs the session setting, to be run with the statement as one
  script. The setting is not emitted as a statement because of the execution
  model above; the server's own error names it too.
- **Primary key on an added column.** The table's current key is read from
  `information_schema` (hidden `rowid` excluded), so the new column extends it.
- **`alter_view`.** Tries `CREATE OR REPLACE VIEW`; on `42P16` it drops and
  creates the view in one transaction, so a failure in between restores the old
  view. The view is still invisible for a short moment (about 70 ms on v26.3.3)
  while the change is applied; a transaction does not hide that. A view that
  other views depend on cannot be dropped, and the error is returned as it is.
- **`drop_index`** never cascades. The `2BP01` error is returned with the exact
  `... CASCADE` statement to run in the SQL editor if that is really wanted.
- **Not offered by the host's dialogs, so not generated:** `STORING`,
  hash-sharded, inverted, vector and partial indexes, `NOT VALID` foreign keys,
  comments on tables and schemas, renames, and `LOCALITY` clauses. The host runs
  its own generic SQL for `DROP TABLE` and renames.

## How schema changes behave

- **Online and asynchronous.** Most schema changes (adding a column with a
  default, creating an index, changing the primary key) run as background
  jobs that backfill without locking the table. In an implicit transaction,
  the statement returns when the job is done.
- **Not transactional in the PostgreSQL sense.** Inside an explicit
  transaction, schema changes only start running at `COMMIT`, a failure at
  that point can leave part of the transaction applied, and mixing DDL with
  writes to the same table in one transaction is restricted. Run each
  generated DDL statement on its own, never inside a wrapping `BEGIN`.
  `supportsTransactionalDDL`-style behavior is **false** for this driver.
- **Long-running.** Backfills on large tables take minutes. The host's plugin
  call timeout applies; `SHOW JOBS` shows progress after a timeout. The job
  keeps running after the client gives up.

## `get_create_table_sql`

```sql
CREATE TABLE <schema>.<table> (
    id UUID NOT NULL DEFAULT gen_random_uuid(),
    name STRING NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT <table>_pkey PRIMARY KEY (id)
)
```

- **Always declare a primary key.** Without one, CockroachDB adds a hidden
  `rowid INT8 DEFAULT unique_rowid()` column and uses it as the key. That
  works, but it is rarely what the user wants and it complicates row editing.
  If the user defines no primary key, generate the statement anyway and
  warn in a SQL comment.
- **Auto-increment.** The manifest declares `serial_type: "SERIAL"`. The
  server normalizes it to `INT8 DEFAULT unique_rowid()`: unique and roughly
  ordered, but not sequential and not dense. Offer `UUID DEFAULT
  gen_random_uuid()` as the alternative in the default-value menu. Avoid
  sequence-backed keys: a monotonically increasing key writes every insert to
  the same range, a hotspot in a distributed cluster.
- Default-value menu: `gen_random_uuid()`, `unique_rowid()`, `now()`,
  `current_timestamp()`, `current_date`, `true`, `false`.
- Name the primary key constraint `<table>_pkey`, as CockroachDB does.
- Column comments are separate statements after the `CREATE TABLE`
  (`COMMENT ON COLUMN`).
- Multi-region tables: append `LOCALITY REGIONAL BY ROW`, `LOCALITY GLOBAL`
  or `LOCALITY REGIONAL BY TABLE IN <region>` when requested (phase 7).

## `get_add_column_sql`

```sql
ALTER TABLE <schema>.<table> ADD COLUMN <column> <type> [NOT NULL] [DEFAULT <expr>]
```

`NOT NULL` without a `DEFAULT` fails on a table with rows, as in PostgreSQL.
`ADD COLUMN IF NOT EXISTS` is supported.

## `get_alter_column_sql`

One statement per change:

```sql
ALTER TABLE <schema>.<table> RENAME COLUMN <old> TO <new>
ALTER TABLE <schema>.<table> ALTER COLUMN <column> SET DEFAULT <expr>
ALTER TABLE <schema>.<table> ALTER COLUMN <column> DROP DEFAULT
ALTER TABLE <schema>.<table> ALTER COLUMN <column> SET NOT NULL
ALTER TABLE <schema>.<table> ALTER COLUMN <column> DROP NOT NULL
ALTER TABLE <schema>.<table> ALTER COLUMN <column> TYPE <type> [USING <expr>]
```

- **Type changes.** Changes that do not rewrite data (widening `VARCHAR(n)`,
  `INT4` to `INT8`) run in place. Changes that rewrite data need a
  backfill. On older releases they also need
  `SET enable_experimental_alter_column_type_general = true` in the session
  and cannot run inside an explicit transaction. Verified: v24.3 needs it for
  data-converting changes and v26.3 does not. The plugin does not emit the
  `SET` (see "What the host sends"); it explains it in a comment instead.
- A column that is part of the primary key or of an index cannot change type
  in place. Report the server error; do not try to rebuild the table.

## Primary keys (`alter_primary_key`)

```sql
ALTER TABLE <schema>.<table> ALTER PRIMARY KEY USING COLUMNS (<col>, ...)
```

- `ALTER PRIMARY KEY` keeps the old primary key's columns as a new unique
  secondary index, unless the old key was the hidden `rowid`. To replace the
  key without leaving that index, emit both changes in one statement:

```sql
ALTER TABLE <schema>.<table>
    DROP CONSTRAINT <table>_pkey,
    ADD CONSTRAINT <table>_pkey PRIMARY KEY (<col>, ...)
```

- Primary key columns must be `NOT NULL`. Emit `ALTER COLUMN ... SET NOT NULL`
  first when needed.
- Hash-sharded primary key, for sequential keys:
  `... PRIMARY KEY (<col>) USING HASH`.

## Indexes

```sql
CREATE [UNIQUE] INDEX [IF NOT EXISTS] <index> ON <schema>.<table> (<col> [ASC|DESC], ...)
    [USING HASH]
    [STORING (<col>, ...)]
    [WHERE <predicate>]
CREATE INVERTED INDEX <index> ON <schema>.<table> (<jsonb_or_array_col>)
CREATE VECTOR INDEX <index> ON <schema>.<table> (<vector_col>)   -- v25.2+
```

- `STORING` is CockroachDB's equivalent of `INCLUDE` in editor-written SQL.
  The generator quotes the supplied key column names; it does not generate
  a `STORING` clause.
- `USING GIN` is accepted as a synonym for an inverted index.
- `CONCURRENTLY` is accepted and ignored: every index build is online.
- Expression indexes are supported (`(lower(email))`).

### `drop_index`

```sql
DROP INDEX <schema>.<table>@<index> [CASCADE]
```

Index names are unique per table, not per schema. `DROP INDEX
<schema>.<index>` is ambiguous when two tables share an index name, so always
use the `table@index` form. The same applies to renames:

```sql
ALTER INDEX <schema>.<table>@<index> RENAME TO <new>
```

A unique index that backs a `UNIQUE` constraint referenced by a foreign key
needs `CASCADE`.

## Foreign keys

```sql
ALTER TABLE <schema>.<table>
    ADD CONSTRAINT <fk> FOREIGN KEY (<col>, ...)
    REFERENCES <schema>.<ref_table> (<ref_col>, ...)
    [ON DELETE <action>] [ON UPDATE <action>]
    [NOT VALID]
```

- The referenced columns must be covered by a unique index or the primary
  key.
- `NOT VALID` skips validating existing rows; `ALTER TABLE ... VALIDATE
  CONSTRAINT <fk>` validates later.
- Cross-database foreign keys are rejected by the server by default. Do not
  offer tables from another database as targets.
- `drop_foreign_key`: `ALTER TABLE <schema>.<table> DROP CONSTRAINT <fk>`.

## Comments

```sql
COMMENT ON DATABASE <database> IS '<text>'
COMMENT ON SCHEMA <schema> IS '<text>'
COMMENT ON TABLE <schema>.<table> IS '<text>'
COMMENT ON COLUMN <schema>.<table>.<column> IS '<text>'
COMMENT ON INDEX <schema>.<table>@<index> IS '<text>'
COMMENT ON CONSTRAINT <constraint> ON <schema>.<table> IS '<text>'
```

`IS NULL` removes a comment. On releases that support `COMMENT ON VIEW`,
replacing an incompatible commented view stages and comments the replacement
before swapping it into place. CockroachDB requires `COMMENT ON VIEW` to run
outside that swap transaction. The plugin does not offer a view comment editor.

## Renames and drops

```sql
ALTER DATABASE <database> RENAME TO <new>
ALTER SCHEMA <schema> RENAME TO <new>
ALTER TABLE <schema>.<table> RENAME TO <new>       -- bare new name, same schema
ALTER TABLE <schema>.<table> SET SCHEMA <other>    -- move between schemas
ALTER VIEW <schema>.<view> RENAME TO <new>
DROP TABLE [IF EXISTS] <schema>.<table> [CASCADE]
DROP VIEW [IF EXISTS] <schema>.<view> [CASCADE]
DROP MATERIALIZED VIEW [IF EXISTS] <schema>.<view> [CASCADE]
DROP SCHEMA [IF EXISTS] <schema> [CASCADE]
DROP DATABASE [IF EXISTS] <database> [CASCADE]
CREATE SCHEMA [IF NOT EXISTS] <schema> [AUTHORIZATION <role>]
CREATE DATABASE [IF NOT EXISTS] <database>
```

`DROP DATABASE` cannot target the current database of the connection. Run it
from a connection to another database (`defaultdb`).

## Views

```sql
CREATE VIEW <schema>.<view> AS <select>
CREATE OR REPLACE VIEW <schema>.<view> AS <select>
CREATE MATERIALIZED VIEW <schema>.<view> AS <select>
```

- `alter_view` executes `CREATE OR REPLACE VIEW` first. CockroachDB has no
  `ALTER VIEW ... AS`. When the server rejects a changed column layout with
  `42P16`, the handler runs `SET LOCAL autocommit_before_ddl = off` in its
  fallback transaction before dropping and recreating the view. The setting
  matters: newer releases can commit before DDL even inside `BEGIN`. Do not
  treat a bare drop/create sequence as equivalent or rollback-safe.
- Materialized views cannot be replaced: drop and create.

## Routines (phase 7)

- `routine_create_template`:

  ```sql
  CREATE OR REPLACE FUNCTION <schema>.<name>(arg INT8)
  RETURNS INT8
  LANGUAGE SQL
  AS $$
    SELECT arg + 1
  $$
  ```

  `LANGUAGE PLpgSQL` from v23.2. Procedures (`CREATE PROCEDURE`, `CALL`)
  from v23.2.

- `drop_routine`: `DROP FUNCTION|PROCEDURE <schema>.<name>(<args>)`. The
  argument list is copied from the routine's own `CREATE` statement
  (`pg_get_functiondef(oid)` for a function, `SHOW CREATE PROCEDURE` for a
  procedure), not rebuilt from type names: `DROP` rejects `numeric` for a
  `DECIMAL(10,2)` argument, and an enum type is not found outside the search
  path. Names, modes, modifiers and qualified types are accepted verbatim on
  v24.3 and later. Never `CASCADE`.
- `build_routine_call_sql`: returns SQL without running it. A function uses
  `SELECT * FROM <schema>.<name>(...)`, a procedure uses `CALL`. Function
  `OUT` parameters are skipped; procedures receive `NULL` placeholders.
  When `identity_args` is provided, the plugin resolves the selected overload
  in the catalog and casts inputs to that signature's types. Older hosts
  without a signature get an untyped call. Only numbers, booleans and `NULL`
  are accepted as raw values; anything else is quoted as text.
- `routine_management` is `true` in the manifest.
