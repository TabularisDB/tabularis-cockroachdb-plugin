#!/usr/bin/env python3
"""Checks against a real CockroachDB Cloud cluster (issue #39).

Needs an account, so CI does not run it. Usage:

    cargo build
    export CRDB_CLOUD_URL='postgresql://user:pass@<host>:26257/defaultdb?sslmode=verify-full'
    python3 scripts/cloud-check/run.py

Add `&options=--cluster%3D<routing-id>` to the URL if your cluster needs it.
Overrides: PLUGIN_BIN (target/debug/cockroachdb-plugin), CANCEL_TRIALS (5).
The script creates and drops a table and a function named `cloud_chk_*` in
the URL's database. It prints the exact server text for every failure so it
can be pasted into the issue. The password is never printed.
"""
import json, os, re, socket, subprocess, sys, time
from urllib.parse import urlsplit, urlunsplit, parse_qsl, urlencode

BIN = os.environ.get("PLUGIN_BIN", "target/debug/cockroachdb-plugin")
URL = os.environ.get("CRDB_CLOUD_URL")
CANCEL_TRIALS = int(os.environ.get("CANCEL_TRIALS", "5"))
if not URL:
    sys.exit("set CRDB_CLOUD_URL (see the header of this script)")
if not os.access(BIN, os.X_OK):
    sys.exit("build the plugin first: cargo build")

PASSWORD = urlsplit(URL).password or ""


def redact(s):
    s = str(s)
    return s.replace(PASSWORD, "***") if PASSWORD else s


def conn(url=URL):
    return {"driver": "cockroachdb", "connection_uri": url}


def rpc(method, extra=None, params=None, timeout=90):
    body = {"jsonrpc": "2.0", "id": 1, "method": method,
            "params": {**(extra or {}), "params": params or conn()}}
    r = subprocess.run([BIN], input=json.dumps(body) + "\n",
                       capture_output=True, text=True, timeout=timeout)
    if not r.stdout:
        return {"error": {"message": "NO OUTPUT: " + r.stderr[:300]}}
    return json.loads(r.stdout.splitlines()[0])


FAILS = []


def check(name, cond, detail=""):
    if not cond:
        FAILS.append(name)
    print(("[PASS] " if cond else "[FAIL] ") + name,
          redact(detail)[:300].replace("\n", " "))


def err(r):
    return (r.get("error") or {}).get("message", "")


def with_query(url, drop=(), set_=None):
    p = urlsplit(url)
    q = [(k, v) for k, v in parse_qsl(p.query, keep_blank_values=True) if k not in drop]
    q += list((set_ or {}).items())
    return urlunsplit(p._replace(query=urlencode(q)))


def with_host(url, host):
    p = urlsplit(url)
    auth = p.netloc.rsplit("@", 1)[0] + "@" if "@" in p.netloc else ""
    port = f":{p.port}" if p.port else ""
    return urlunsplit(p._replace(netloc=f"{auth}{host}{port}"))


print("== 1. connection")
r = rpc("test_connection")
check("test_connection (URL as given)", r.get("result", {}).get("success"),
      json.dumps(r.get("result") or r.get("error")))
if FAILS:
    sys.exit("cannot connect; fix the URL first")

r = rpc("execute_query", {"query": "SELECT version(), current_user, crdb_internal.cluster_id()::STRING"})
if "result" in r:
    print("       server:", r["result"]["rows"][0][0][:90])
r = rpc("execute_query", {"query": "SHOW ssl"})
check("session uses TLS", "result" in r and r["result"]["rows"][0][0] == "on", json.dumps(r)[:120])
has_ca = "sslrootcert" in URL
mode = dict(parse_qsl(urlsplit(URL).query)).get("sslmode", "")
print(f"       sslmode={mode or '(default)'}, sslrootcert={'given' if has_ca else 'none (platform verifier)'}")

print("== 2. schema browsing and queries")
rpc("execute_query", {"query": "DROP TABLE IF EXISTS cloud_chk_t"})
r = rpc("execute_query", {"query": "CREATE TABLE cloud_chk_t (id INT PRIMARY KEY, v STRING)"})
check("create table", "error" not in r, err(r))
r = rpc("execute_query", {"query": "INSERT INTO cloud_chk_t SELECT g, 'row ' || g::STRING FROM generate_series(1, 120) g"})
check("insert 120 rows", r.get("result", {}).get("affected_rows") == 120, json.dumps(r)[:150])
r = rpc("get_schemas")
check("get_schemas", "public" in json.dumps(r.get("result")), err(r))
r = rpc("get_tables", {"schema": "public"})
check("get_tables", any(t["name"] == "cloud_chk_t" for t in r.get("result", [])), err(r))
r = rpc("get_columns", {"schema": "public", "table": "cloud_chk_t"})
check("get_columns", len(r.get("result", [])) == 2, err(r))
r = rpc("get_schema_snapshot", {"schema": "public"})
check("get_schema_snapshot", any(t["name"] == "cloud_chk_t" for t in r.get("result", [])), err(r))

q = "SELECT * FROM cloud_chk_t ORDER BY id"
r1 = rpc("execute_query", {"query": q, "limit": 50, "page": 1})
r3 = rpc("execute_query", {"query": q, "limit": 50, "page": 3})
ok = ("result" in r1 and len(r1["result"]["rows"]) == 50 and r1["result"]["rows"][0][0] == 1
      and "result" in r3 and len(r3["result"]["rows"]) == 20 and r3["result"]["rows"][0][0] == 101)
check("pagination (page 1 and 3 of 50)", ok, err(r1) or err(r3))

r = rpc("explain_query", {"query": q, "analyze": True, "schema": "public"})
check("EXPLAIN ANALYZE", r.get("result", {}).get("has_analyze_data"), err(r) or json.dumps(r)[:150])

r = rpc("update_record", {"table": "cloud_chk_t", "schema": "public", "pk_map": {"id": 1},
                          "col_name": "v", "new_val": "edited"})
r2 = rpc("execute_query", {"query": "SELECT v FROM cloud_chk_t WHERE id = 1"})
check("update_record (row edit)", r.get("result") == 1 and r2["result"]["rows"][0][0] == "edited", err(r))

rpc("execute_query", {"query": "DROP FUNCTION IF EXISTS cloud_chk_f"})
r = rpc("execute_query", {"query": "CREATE FUNCTION cloud_chk_f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x * 2'"})
check("create function", "error" not in r, err(r))
r = rpc("get_routines", {"schema": "public"})
check("get_routines", "cloud_chk_f" in json.dumps(r.get("result")), err(r))
r = rpc("execute_query", {"query": "SELECT cloud_chk_f(21)"})
check("routine call", "result" in r and r["result"]["rows"][0][0] == 42, err(r))

print(f"== 3. cancel ({CANCEL_TRIALS} trials; the load balancer may pick another node each time)")
times = []
for i in range(CANCEL_TRIALS):
    pr = subprocess.Popen([BIN], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True)
    pr.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 7, "method": "execute_query",
                               "params": {"query": "SELECT pg_sleep(60)", "params": conn()}}) + "\n")
    pr.stdin.flush()
    time.sleep(3)
    t = time.time()
    pr.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 8, "method": "cancel", "params": {"id": 7}}) + "\n")
    pr.stdin.flush()
    q7 = None
    while q7 is None:
        line = pr.stdout.readline()
        if not line:
            break
        msg = json.loads(line)
        if msg.get("id") == 7:
            q7 = msg
    el = time.time() - t
    pr.kill()
    stderr = pr.stderr.read()
    text = json.dumps(q7)
    cancelled = q7 is not None and "error" in q7 and "cancel" in text.lower()
    times.append(el)
    detail = f"{el:.2f}s -> {text[:160]}"
    if "cancel:" in stderr:
        detail += " | plugin stderr: " + stderr.strip()[:160]
    check(f"cancel trial {i + 1} stops pg_sleep(60) within 5s", cancelled and el < 5, detail)
print(f"       cancel latency: min {min(times):.2f}s, max {max(times):.2f}s")
# A cancel that went to the wrong node leaves the statement running.
r = rpc("execute_query", {"query": "SELECT count(*) FROM [SHOW CLUSTER STATEMENTS] WHERE query LIKE '%pg_sleep(60)%' AND query NOT LIKE '%SHOW CLUSTER%'"})
if "result" in r:
    left = r["result"]["rows"][0][0]
    check("no pg_sleep left running", left == 0, f"{left} still running")

print("== 4. routing errors (record the exact text)")
no_opts = with_query(URL, drop=("options",))
r = rpc("test_connection", params=conn(no_opts))
ok = r.get("result", {}).get("success")
print(f"       without options, same host: {'SUCCESS (routed by SNI host name)' if ok else redact(err(r))}")

host = urlsplit(URL).hostname
try:
    ip = socket.gethostbyname(host)
except OSError as e:
    ip = None
    print("       cannot resolve host:", e)
if ip:
    # An IP sends no SNI, so the proxy can only route on `options`.
    by_ip = with_host(with_query(no_opts, drop=("sslmode", "sslrootcert"), set_={"sslmode": "require"}), ip)
    r = rpc("test_connection", params=conn(by_ip))
    msg = err(r)
    if r.get("result", {}).get("success"):
        print("       by IP without options: SUCCESS (no routing error to record)")
    else:
        print("       by IP without options:", redact(msg))
        check("routing error carries the --cluster hint", "--cluster" in msg, msg)

print("== cleanup")
rpc("execute_query", {"query": "DROP FUNCTION IF EXISTS cloud_chk_f"})
rpc("execute_query", {"query": "DROP TABLE IF EXISTS cloud_chk_t"})

print(f"\n{len(FAILS)} failure(s)" + (": " + ", ".join(FAILS) if FAILS else ""))
sys.exit(1 if FAILS else 0)
