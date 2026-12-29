use super::pagination_params;
use serde_json::json;

#[test]
fn pagination_params_preserve_defaults_and_reject_oversized_values() {
    assert_eq!(pagination_params(&json!({})).unwrap(), (None, 1));
    assert_eq!(pagination_params(&json!({"page": 0})).unwrap(), (None, 1));
    assert_eq!(
        pagination_params(&json!({"limit": 1, "page": u32::MAX})).unwrap(),
        (Some(1), u32::MAX)
    );
    for name in ["limit", "page"] {
        let error = pagination_params(&json!({name: u64::from(u32::MAX) + 1})).unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(error.message.contains(name));
    }
}

#[test]
fn float4_projection_rejects_changed_columns_before_execution() {
    let Some((host, port)) = crate::testenv::live_node() else {
        return;
    };
    let conn = super::ConnectionParams::from_value(&json!({
        "host": host, "port": port, "username": "root", "database": "defaultdb", "ssl_mode": "disable"
    }));
    crate::client::block_on(async {
        let pool = crate::client::get_pool(&conn, super::PoolKind::Query).unwrap();
        let client = pool.pool.get().await.unwrap();
        let first = client.prepare("SELECT 1::FLOAT4 AS k").await.unwrap();
        for changed in [
            "SELECT 1::FLOAT4 AS k, 2 AS extra",
            "SELECT 1::FLOAT4 AS renamed",
            "SELECT 1::FLOAT8 AS k",
        ] {
            let error = super::project_float4(&client, changed, first.clone())
                .await
                .unwrap_err();
            assert!(error.message.contains("Result columns changed"));
        }
    });
}
