# 05 · Query execution

## RPC surface

| Method | Purpose |
| --- | --- |
| `execute_query` | One statement, paginated result |
| `execute_query_batch` | A script: every statement on one connection, in order |
| `release_session` | The host closed an editor session; roll back and return its pinned connection |
| `cancel` | Notification: cancel the request with `params.id` (no response) |

Copy the session and cancellation design from the PostgreSQL plugin
(`session.rs`, `cancel.rs`), then apply the differences below.

## Transactions and isolation

- Default isolation is `SERIALIZABLE`. `READ COMMITTED` exists from v23.2,
  but only when the cluster setting
  `sql.txn.read_committed_isolation.enabled` is on. Never assume it.
- `BEGIN` / `COMMIT` / `ROLLBACK` from the user's script run as written.
- Writes issued by the driver itself (CRUD saves, multi-row edits) start with
  `BEGIN READ WRITE`, not `BEGIN`. A cluster or role can set
  `default_transaction_read_only = on`; a plain `BEGIN` then fails on the
  first write.
- The driver classifies transaction-control statements during execution and
  checks `SHOW TRANSACTION STATUS` afterward, falling back to the classified
  state if the server check fails.
- Only requests with an editor `session_id` report `in_transaction`. Without
  it, single-query replies return the query result directly and batch replies
  return the statement array directly; errors use their usual RPC shapes.

## Retries (`SQLSTATE 40001`)

Under `SERIALIZABLE`, contention makes the server abort transactions with
`40001` (`restart transaction: TransactionRetryWithProtoRefreshError ...`).
CockroachDB retries some of these itself, but not after it has sent results
to the client. The driver has to handle the rest.

| Situation | What to do |
| --- | --- |
| Single statement, no open transaction (implicit transaction) | Retry up to `retryMaxAttempts` times, with exponential backoff and jitter (10 ms, 20 ms, 40 ms, ..., capped at 1 s). |
| Driver-owned write transaction (CRUD save) | Retry the whole driver-owned transaction, up to `retryMaxAttempts` times. |
| User's explicit transaction (`BEGIN` in the editor) | Do **not** retry. Return the error. The transaction is now aborted; only `ROLLBACK` works. |
| `40003` (`statement_completion_unknown`) | Never retry. The statement may or may not have committed; say so in the error. |

Each driver-owned CRUD attempt runs `BEGIN READ WRITE`, the write, then
`COMMIT`. After a `40001`, the driver rolls back before starting a new
attempt; it does not use a restart savepoint.

Retries apply to statements whose effect does not depend on what the client
saw. Never retry a statement after part of its result has been streamed to
the host.

Pure function, unit-tested: `is_retryable(sqlstate, in_user_txn, streamed) ->
bool`.

## Transaction boundaries in query batches

`execute_query_batch` runs the entries in `queries` in order on one
connection. The RPC has no option to wrap the batch in a transaction.
The caller sets explicit transaction boundaries in the SQL, for example
by sending `BEGIN`, two updates and `COMMIT` as separate entries.

Without an open transaction, an earlier statement can commit even if a
later one fails. The driver records each statement's result or error and
continues to the next entry.

The batch handler does not call `sqlkind::runs_outside_transaction`.
It does not move schema changes (see [04](./04-ddl.md)), `SET CLUSTER SETTING`
or other statements outside a caller's transaction. If a statement requires
autocommit, the caller must place it outside the explicit transaction.

## Session scope

- Schema: `SET search_path TO <schema>` when the host sends a schema.
- There is no request-level statement timeout. Issue SQL such as
  `SET statement_timeout = '500ms'` on the same connection as the work (for
  example, in the same batch or an open editor transaction).
- A connection is pinned across requests only while an editor session has an
  open transaction. `SET` alone does not pin it. Dirty connections are reset
  before reuse; releasing a pin rolls back and resets the connection. Idle
  pins become eligible for cleanup after 30 minutes.
- Temporary tables need `experimental_enable_temp_tables = on` in the
  session. Do not enable it on the user's behalf; let the server error say so.

## Cancellation

- Handle the `cancel` notification: look up the running request by
  `params.id` and cancel it. Ignore unknown ids. Never write a response.
- Keep reading `stdin` while a request runs. A strictly sequential loop only
  sees the cancel after the long call has finished.
- Mechanism: `tokio-postgres`'s `CancelToken::cancel_query`, which sends a
  pgwire cancel request on a new TCP connection. A self-hosted node honours
  it. CockroachDB Cloud's proxy drops it without an error (verified on a Basic
  cluster, issue #39), and behind any load balancer it may land on another
  node.
- Fallback: the pgwire request reports nothing, so if the statement is still
  running 500 ms later, a short-lived side connection with the same
  parameters runs

  ```sql
  CANCEL QUERIES IF EXISTS SELECT query_id FROM [SHOW CLUSTER STATEMENTS]
  WHERE session_id = '<session id>'
  ```

  `SessionManager::create` runs `SHOW session_id` once per physical connection
  and passes the server session ID to `cancel::remember_session`. The pool's
  `post_create` hook then runs connection bootstrap. If the lookup fails,
  pgwire cancellation is still available but the SQL fallback is not.
  The fallback checks that the ID is hexadecimal and skips finished requests.

When the server returns SQLSTATE `57014`, the reply to the original query
contains `Query cancelled (SQLSTATE 57014)`. The field depends on whether
the host supplied an editor `session_id`.

| Request | Without `session_id` | With `session_id` |
| --- | --- | --- |
| `execute_query` | `error.message` (JSON-RPC code `-32603`) | `result.error` |
| `execute_query_batch` | `result[i].error` | `result.results[i].error` |

Here `i` is the index of the cancelled statement in the batch.

## Results and pagination

Requests use `limit` (page size) and the one-based `page` (default `1`). For
example, the `execute_query` parameters for page 2 are:

```json
{"params":{"host":"127.0.0.1","ssl_mode":"disable"},"query":"SELECT generate_series AS n FROM generate_series(1, 5) ORDER BY n","limit":2,"page":2}
```

Without `session_id`, the successful JSON-RPC `result` is:

```json
{"columns":["n"],"rows":[[3],[4]],"affected_rows":0,"truncated":true,"pagination":{"page":2,"page_size":2,"total_rows":null,"has_more":true}}
```

For eligible read queries, the plugin rewrites SQL with an offset and asks
for one extra row to determine `has_more`. It does not issue a count query;
`total_rows` is always `null`. If it cannot safely rewrite the SQL, it runs the
original statement, buffers the result, and clips it to `limit` without
applying the requested offset. In that case `pagination` is `null`, and
`truncated` indicates whether any rows were clipped.

An `execute_query_batch` entry adds `result`, `error`, and the measured wall
time `execution_time_ms` around each statement result. The single-query
result does not include timing. With `session_id`, batch replies put that
array under `results` and single-query replies wrap the result under `result`;
both wrappers also include `in_transaction`.

## Errors

Include the SQLSTATE, the server message, `DETAIL` and `HINT` in the
JSON-RPC error. CockroachDB's hints often include a link to the docs (for
example for retry errors and unsupported features); keep them.
