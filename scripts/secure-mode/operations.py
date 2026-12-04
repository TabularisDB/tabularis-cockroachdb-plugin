import json,subprocess,sys,time
import os
C=os.environ.get("CERTS_DIR","/tmp/crdb-certs")
PORT=int(os.environ.get("SECURE_PORT","26260"))
BIN=os.environ.get("PLUGIN_BIN","target/debug/cockroachdb-plugin")
def P(**kw):
    d={"driver":"cockroachdb","host":"127.0.0.1","port":PORT,"username":"root","database":"defaultdb","ssl_mode":"verify-full","ssl_ca":f"{C}/ca.crt","ssl_cert":f"{C}/client.root.crt","ssl_key":f"{C}/client.root.key"}
    d.update(kw); return d
def rpc(m,extra,p=None):
    b={"jsonrpc":"2.0","id":1,"method":m,"params":{**extra,"params":p or P()}}
    r=subprocess.run([BIN],input=json.dumps(b)+"\n",capture_output=True,text=True,timeout=60)
    return json.loads(r.stdout.splitlines()[0])
FAILS=[]
def ok(name,cond,detail=""):
    if not cond: FAILS.append(name)
    print(("[PASS] " if cond else "[FAIL] ")+name,detail[:150])
r=rpc("execute_query",{"query":"CREATE TABLE IF NOT EXISTS sec_t(id INT PRIMARY KEY, v STRING)"}); ok("DDL over verify-full + client cert","error" not in r,str(r.get("error")))
r=rpc("execute_query",{"query":"UPSERT INTO sec_t VALUES (1,'a'),(2,'b')"}); ok("write",r.get("result",{}).get("affected_rows")==2,str(r))
r=rpc("execute_query",{"query":"SELECT * FROM sec_t ORDER BY id"}); ok("read rows",len(r["result"]["rows"])==2,str(r))
r=rpc("get_tables",{"schema":"public"}); ok("get_tables",any(t["name"]=="sec_t" for t in r["result"]),str(r)[:100])
r=rpc("get_columns",{"schema":"public","table":"sec_t"}); ok("get_columns",len(r["result"])==2,str(r)[:100])
r=rpc("explain_query",{"query":"SELECT * FROM sec_t","analyze":True,"schema":"public"}); ok("explain analyze",r["result"]["has_analyze_data"],str(r)[:100])
r=rpc("get_schema_snapshot",{"schema":"public"}); ok("schema snapshot",any(t["name"]=="sec_t" for t in r["result"]),str(r)[:100])
r=rpc("insert_record",{"table":"sec_t","schema":"public","data":{"id":3,"v":"c"}}); ok("insert_record",r.get("error") is None,str(r)[:120])
# password user over TLS without client cert
pw=P(username="pwuser",password="secret123",ssl_cert=None,ssl_key=None)
r=rpc("execute_query",{"query":"SELECT current_user"},pw); ok("password user over verify-full",r["result"]["rows"][0][0]=="pwuser",str(r)[:100])
# two connections with the same host/user but different TLS must not share a pool
bad=P(ssl_ca=f"{C}/client.root.crt")
r=rpc("execute_query",{"query":"SELECT 1"},bad); ok("different CA is a different connection (fails)","error" in r,str(r)[:120])
# cancel over TLS (a second connection with the same TLS settings)
pr=subprocess.Popen([BIN],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
pr.stdin.write(json.dumps({"jsonrpc":"2.0","id":7,"method":"execute_query","params":{"query":"SELECT pg_sleep(30)","params":P()}})+"\n"); pr.stdin.flush()
time.sleep(2); t=time.time()
pr.stdin.write(json.dumps({"jsonrpc":"2.0","id":8,"method":"cancel","params":{"id":7}})+"\n"); pr.stdin.flush()
lines=[json.loads(pr.stdout.readline()) for _ in range(2)]; el=time.time()-t; pr.kill()
q=[l for l in lines if l["id"]==7][0]
ok("cancel over verify-full + client cert",("error" in q and "cancel" in json.dumps(q).lower()) and el<3,f"{el:.2f}s {json.dumps(q)[:120]}")
rpc("execute_query",{"query":"DROP TABLE IF EXISTS sec_t"})

sys.exit(1 if FAILS else 0)
