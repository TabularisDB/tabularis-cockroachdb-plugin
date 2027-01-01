"""Own only the Cloud smoke fixtures whose CREATE calls succeeded."""
from contextlib import ExitStack, contextmanager
from uuid import uuid4


@contextmanager
def smoke_fixtures(query, check):
    token = uuid4().hex
    table, function = f"cloud_chk_t_{token}", f"cloud_chk_f_{token}"

    def run(label, sql):
        reply = query(sql)
        check(label, "result" in reply, (reply.get("error") or {}).get("message", ""))
        return "result" in reply

    with ExitStack() as cleanup:
        if not run("create table", f"CREATE TABLE public.{table} (id INT PRIMARY KEY, v STRING)"):
            yield None
            return
        cleanup.callback(run, "drop test table", f"DROP TABLE public.{table}")
        if not run("create function", f"CREATE FUNCTION public.{function}(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x * 2'"):
            yield None
            return
        cleanup.callback(run, "drop test function", f"DROP FUNCTION public.{function}(INT)")
        yield table, function
