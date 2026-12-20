use serde_json::json;

use super::parse_batch_queries;

#[test]
fn batch_queries_keep_order_and_cardinality() {
    let params = json!({"queries": ["SELECT 1", "INSERT INTO t VALUES (1)", "SELECT 2"]});
    assert_eq!(
        parse_batch_queries(&params).unwrap(),
        ["SELECT 1", "INSERT INTO t VALUES (1)", "SELECT 2"]
    );
    assert_eq!(
        parse_batch_queries(&json!({"queries": []})).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn batch_queries_reject_non_string_entries_with_index() {
    for bad in [
        json!(null),
        json!(true),
        json!(42),
        json!({"sql": "SELECT 1"}),
        json!(["SELECT 1"]),
    ] {
        let params = json!({"queries": ["SELECT 1", bad, "INSERT INTO t VALUES (1)"]});
        assert_eq!(
            parse_batch_queries(&params).unwrap_err(),
            "queries[1] must be a string"
        );
    }
}

#[test]
fn batch_queries_reject_missing_or_non_array_queries() {
    for params in [
        json!({}),
        json!({"queries": null}),
        json!({"queries": "SELECT 1"}),
        json!({"queries": {"0": "SELECT 1"}}),
    ] {
        assert_eq!(
            parse_batch_queries(&params).unwrap_err(),
            "queries must be an array of strings"
        );
    }
}
