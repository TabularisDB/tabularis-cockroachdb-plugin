use crate::models::ServerSession;
use crate::rpc::handle_line;

use super::{
    build_cancel_session_queries_sql, build_terminate_session_sql, finalize_sessions,
    non_empty_opt, parse_crdb_session_id, LIST_SESSIONS_SQL,
};

fn sample_session(id: &str) -> ServerSession {
    ServerSession {
        id: id.to_string(),
        user: "root".to_string(),
        host: Some("127.0.0.1:51000".to_string()),
        database: None,
        command: Some("tabularis".to_string()),
        duration_ms: Some(250),
        state: Some("ACTIVE".to_string()),
        query: Some("SELECT 1".to_string()),
        is_current: false,
    }
}

#[test]
fn parses_valid_cockroachdb_session_ids() {
    assert_eq!(
        parse_crdb_session_id("17e3c4a5b6d7e8f90000000000000001").unwrap(),
        "17e3c4a5b6d7e8f90000000000000001"
    );
    assert_eq!(
        parse_crdb_session_id("  17E3C4A5B6D7E8F9  ").unwrap(),
        "17e3c4a5b6d7e8f9"
    );
}

#[test]
fn rejects_invalid_or_injected_cockroachdb_session_ids() {
    for bad in [
        "",
        "   ",
        "not-hex!",
        "17e3c4a5'; DROP TABLE users;--",
        &"a".repeat(65),
    ] {
        assert!(
            parse_crdb_session_id(bad).is_err(),
            "expected error for {bad:?}"
        );
    }
}

#[test]
fn builds_expected_cancel_and_terminate_sql() {
    let id = "17e3c4a5b6d7e8f90000000000000001";
    assert_eq!(
        build_cancel_session_queries_sql(id),
        "CANCEL QUERIES (SELECT query_id FROM [SHOW CLUSTER QUERIES] WHERE session_id = '17e3c4a5b6d7e8f90000000000000001')"
    );
    assert_eq!(
        build_terminate_session_sql(id),
        "CANCEL SESSION '17e3c4a5b6d7e8f90000000000000001'"
    );
}

#[test]
fn finalize_sessions_excludes_observer_case_insensitively() {
    let sessions = vec![
        sample_session("17e3c4a500000001"),
        sample_session("17e3c4a500000002"),
    ];
    let filtered = finalize_sessions(sessions, Some("17E3C4A500000001"));
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "17e3c4a500000002");
}

#[test]
fn drops_empty_optional_strings() {
    assert_eq!(non_empty_opt(None), None);
    assert_eq!(non_empty_opt(Some("  ".into())), None);
    assert_eq!(
        non_empty_opt(Some(" ACTIVE ".into())),
        Some("ACTIVE".into())
    );
}

#[test]
fn list_sessions_sql_avoids_crdb_internal() {
    assert!(LIST_SESSIONS_SQL.contains("SHOW CLUSTER SESSIONS"));
    assert!(!LIST_SESSIONS_SQL.contains("crdb_internal"));
}

#[tokio::test]
async fn server_session_rpc_methods_are_dispatched() {
    for (id, method, payload) in [
        (30, "list_server_sessions", r#"{"params":"invalid"}"#),
        (
            31,
            "cancel_server_session",
            r#"{"params":{"host":"h","database":"d","username":"u"},"session_id":"bad-id!"}"#,
        ),
        (
            32,
            "terminate_server_session",
            r#"{"params":{"host":"h","database":"d","username":"u"}}"#,
        ),
    ] {
        let line =
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{payload}}}"#);
        let resp = handle_line(&line).await.expect("rpc response");
        assert_eq!(resp["id"], id);
        assert_eq!(
            resp["error"]["code"].as_i64(),
            Some(-32602),
            "expected -32602 invalid params (not -32601) for {method}: {resp}"
        );
    }
}
