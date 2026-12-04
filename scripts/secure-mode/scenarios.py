import json,subprocess,sys,os
C=os.environ.get("CERTS_DIR","/tmp/crdb-certs")
PORT=int(os.environ.get("SECURE_PORT","26260"))
BIN=os.environ.get("PLUGIN_BIN","target/debug/cockroachdb-plugin")
def rpc(m,p,extra=None,timeout=40):
    body={"jsonrpc":"2.0","id":1,"method":m,"params":dict(extra or {})}
    body["params"]["params"]=p
    r=subprocess.run([BIN],input=json.dumps(body)+"\n",capture_output=True,text=True,timeout=timeout)
    return json.loads(r.stdout.splitlines()[0]) if r.stdout else {"error":{"message":"NO OUTPUT: "+r.stderr[:200]}}
def base(**kw):
    d={"driver":"cockroachdb","host":"127.0.0.1","port":PORT,"username":"root","database":"defaultdb"}
    d.update(kw); return d
FAILS=[]
def show(name,exp,p):
    r=rpc("test_connection",p)
    ok="result" in r and r["result"].get("success")
    msg=(r.get("result",{}).get("version") or r.get("error",{}).get("message") or str(r))[:150].replace("\n"," ")
    verdict="PASS" if ok==exp else "UNEXPECTED"
    if verdict!="PASS": FAILS.append(name)
    print(f"[{verdict}] {name}: expected {'success' if exp else 'failure'}, got {'success' if ok else 'failure'} -> {msg}")
ca=f"{C}/ca.crt"
show("verify-full + CA + root client cert",True,base(ssl_mode="verify-full",ssl_ca=ca,ssl_cert=f"{C}/client.root.crt",ssl_key=f"{C}/client.root.key"))
show("verify-full + CA + appuser client cert (cert auth)",True,base(username="appuser",ssl_mode="verify-full",ssl_ca=ca,ssl_cert=f"{C}/client.appuser.crt",ssl_key=f"{C}/client.appuser.key"))
show("verify-full + CA + password user (no client cert)",True,base(username="pwuser",password="secret123",ssl_mode="verify-full",ssl_ca=ca))
show("password user, wrong password",False,base(username="pwuser",password="nope",ssl_mode="verify-full",ssl_ca=ca))
show("verify-ca, host ::1 (SAN has no ::1), CA given",True,base(host="::1",username="pwuser",password="secret123",ssl_mode="verify-ca",ssl_ca=ca))
show("verify-full, host ::1 (SAN mismatch)",False,base(host="::1",username="pwuser",password="secret123",ssl_mode="verify-full",ssl_ca=ca))
show("verify-full, no CA given (platform store)",False,base(username="pwuser",password="secret123",ssl_mode="verify-full"))
show("require, no CA (no verification)",True,base(username="pwuser",password="secret123",ssl_mode="require"))
show("prefer (default) against a secure node",True,base(username="pwuser",password="secret123",ssl_mode="prefer"))
show("no ssl_mode set (default) against a secure node",True,base(username="pwuser",password="secret123"))
show("disable against a secure node",False,base(username="pwuser",password="secret123",ssl_mode="disable"))
show("root with no client cert and no password",False,base(ssl_mode="verify-full",ssl_ca=ca))
show("client cert for appuser but username root",False,base(username="root",ssl_mode="verify-full",ssl_ca=ca,ssl_cert=f"{C}/client.appuser.crt",ssl_key=f"{C}/client.appuser.key"))
show("missing CA file",False,base(username="pwuser",password="secret123",ssl_mode="verify-full",ssl_ca="/nope/ca.crt"))
show("missing client key file",False,base(ssl_mode="verify-full",ssl_ca=ca,ssl_cert=f"{C}/client.root.crt",ssl_key="/nope/k.key"))
show("client key from a different cert (mismatch)",False,base(ssl_mode="verify-full",ssl_ca=ca,ssl_cert=f"{C}/client.root.crt",ssl_key=f"{C}/client.appuser.key"))
show("wrong CA (node cert as CA)",False,base(username="pwuser",password="secret123",ssl_mode="verify-full",ssl_ca=f"{C}/client.root.crt"))
uri=f"cockroachdb://pwuser:secret123@127.0.0.1:{PORT}/defaultdb?sslmode=verify-full&sslrootcert={ca}"
show("connection URI with sslmode + sslrootcert",True,{"driver":"cockroachdb","connection_uri":uri})

uri2=f"postgresql://pwuser:secret123@127.0.0.1:{PORT}/defaultdb?sslmode=verify-full&sslrootcert={ca}"
show("postgresql:// URI with sslmode + sslrootcert",True,{"driver":"cockroachdb","connection_uri":uri2})
uri3=f"cockroachdb://root@127.0.0.1:{PORT}/defaultdb?sslmode=verify-full&sslrootcert={ca}&sslcert={C}/client.root.crt&sslkey={C}/client.root.key"
show("URI with client cert paths (cert auth)",True,{"driver":"cockroachdb","connection_uri":uri3})
uri4=f"cockroachdb://pwuser:secret123@[::1]:{PORT}/defaultdb?sslmode=verify-full&sslrootcert={ca}"
show("URI verify-full on ::1 (SAN mismatch)",False,{"driver":"cockroachdb","connection_uri":uri4})

sys.exit(1 if FAILS else 0)
