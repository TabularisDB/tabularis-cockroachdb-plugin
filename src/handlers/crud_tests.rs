use crate::rpc::handle_line;

/// An `update_record` without `new_val` is refused as invalid params before
/// any connection is made, so it cannot write NULL over the cell (#136).
#[tokio::test]
async fn update_record_without_new_val_is_invalid_params() {
    let line = r#"{"jsonrpc":"2.0","id":7,"method":"update_record","params":{"params":{"host":"h","database":"d","username":"u"},"table":"edits","pk_map":{"id":1},"col_name":"note"}}"#;
    let resp = handle_line(line).await.expect("rpc response");
    assert_eq!(resp["id"], 7);
    assert_eq!(resp["error"]["code"].as_i64(), Some(-32602), "{resp}");
    assert!(
        resp["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("new_val")),
        "{resp}"
    );
}
