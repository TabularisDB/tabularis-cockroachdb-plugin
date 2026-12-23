use serde_json::json;

use super::*;

fn conn(v: serde_json::Value) -> Connection {
    Connection::resolve(&ConnectionParams::from_value(&v), &Settings::default()).unwrap()
}

#[test]
fn applies_defaults() {
    let c = conn(json!({"host": "h"}));
    assert_eq!(
        (c.port, c.database.as_str(), c.user.as_str()),
        (26257, "defaultdb", "root")
    );
    assert_eq!(c.ssl_mode, SslMode::Prefer);
    assert_eq!(c.application_name, "tabularis");
}

#[test]
fn requires_host() {
    assert!(Connection::resolve(
        &ConnectionParams::from_value(&json!({})),
        &Settings::default()
    )
    .is_err());
}

#[test]
fn uri_fills_gaps_and_overrides_tls() {
    let c = conn(json!({
        "host": "form-host", "ssl_mode": "require", "ssl_ca": "/form-ca",
        "connection_uri": "cockroachdb://u:p@uri-host:1234/db?sslmode=verify-full&sslrootcert=/uri-ca&options=--cluster%3Dabc&application_name=app"
    }));
    assert_eq!(c.host, "form-host");
    assert_eq!(c.port, 1234);
    assert_eq!(c.database, "db");
    assert_eq!((c.user.as_str(), c.password.as_str()), ("u", "p"));
    assert_eq!(c.ssl_mode, SslMode::VerifyFull);
    assert_eq!(c.ssl_ca.as_deref(), Some("/uri-ca"));
    assert_eq!(c.options.as_deref(), Some("--cluster=abc"));
    assert_eq!(c.application_name, "app");
}

#[test]
fn extra_cluster_becomes_options() {
    let c = conn(json!({"host": "h", "extra": {"cluster": "my-cluster-1"}}));
    assert_eq!(c.options.as_deref(), Some("--cluster=my-cluster-1"));
}

#[test]
fn pool_key_covers_tls_options_and_kind() {
    let base = conn(json!({"host": "h", "ssl_mode": "verify-full", "ssl_ca": "/a"}));
    let k = |c: &Connection| c.pool_key(PoolKind::Query, 10);
    let mut other = base.clone();
    other.ssl_ca = Some("/b".into());
    assert_ne!(k(&base), k(&other));
    let mut other = base.clone();
    other.ssl_cert = Some("/c".into());
    assert_ne!(k(&base), k(&other));
    let mut other = base.clone();
    other.options = Some("--cluster=x".into());
    assert_ne!(k(&base), k(&other));
    let mut other = base.clone();
    other.password = "pw".into();
    assert_ne!(k(&base), k(&other));
    let mut other = base.clone();
    other.ssl_mode = SslMode::Require;
    assert_ne!(k(&base), k(&other));
    assert_ne!(
        base.pool_key(PoolKind::Query, 10),
        base.pool_key(PoolKind::Metadata, 10)
    );
    assert_eq!(k(&base), k(&base.clone()));
}

/// An SSH tunnel set up by the host listens on a new local port each session;
/// a pool made for an earlier tunnel must not be reused for the next one.
#[test]
fn pool_key_changes_with_the_tunnel_port() {
    let a = conn(json!({"host": "127.0.0.1", "port": 55001}));
    let b = conn(json!({"host": "127.0.0.1", "port": 55002}));
    let k = |c: &Connection| c.pool_key(PoolKind::Query, 10);
    assert_ne!(k(&a), k(&b));
    assert_eq!(k(&a), k(&conn(json!({"host": "127.0.0.1", "port": 55001}))));
}

#[test]
fn pg_config_carries_routing_and_app_name() {
    let c = conn(json!({"host": "h", "extra": {"cluster": "c1"}}));
    let cfg = c.pg_config(PoolKind::Metadata);
    assert_eq!(cfg.get_options(), Some("--cluster=c1"));
    assert_eq!(cfg.get_application_name(), Some("tabularis metadata"));
}

#[test]
fn database_name_keeps_surrounding_spaces() {
    let c = conn(json!({"host": "h", "database": " testdb "}));
    assert_eq!(c.database, " testdb ");
    let plain = conn(json!({"host": "h", "database": "testdb"}));
    assert_ne!(
        c.pool_key(PoolKind::Query, 1),
        plain.pool_key(PoolKind::Query, 1)
    );
    assert_eq!(c.pg_config(PoolKind::Query).get_dbname(), Some(" testdb "));
}

#[test]
fn percent_encoded_uri_database_keeps_surrounding_spaces() {
    let c = conn(json!({"host": "h", "connection_uri": "postgres://h/%20testdb%20"}));
    assert_eq!(c.database, " testdb ");
}

#[test]
fn empty_database_field_still_falls_back() {
    let c = conn(json!({"host": "h", "database": "", "connection_uri": "postgres://h/db"}));
    assert_eq!(c.database, "db");
    let c = conn(json!({"host": "h", "database": ""}));
    assert_eq!(c.database, "defaultdb");
}
