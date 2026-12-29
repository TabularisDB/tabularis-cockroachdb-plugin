use serde_json::json;

use super::*;

#[test]
fn call_args_keep_native_numbers_and_booleans() {
    let args = call_args_param(&json!({"args": [
        {"value": 42, "is_raw": true},
        {"value": -1.5, "is_raw": true},
        {"value": false, "is_raw": true},
        {"value": "42", "is_raw": true},
        {"value": null, "is_raw": true},
        {"mode": "OUT"},
    ]}))
    .unwrap();
    let values: Vec<_> = args.iter().map(|a| a.value.as_deref()).collect();
    assert_eq!(
        values,
        [
            Some("42"),
            Some("-1.5"),
            Some("false"),
            Some("42"),
            None,
            None
        ]
    );
    // The generated call carries the values instead of NULL placeholders.
    assert_eq!(
        intro::call_routine_sql("f", "public", "f", &args[..4]),
        "SELECT * FROM \"public\".\"f\"(42, -1.5, false, 42);"
    );
}

#[test]
fn call_args_reject_objects_and_arrays() {
    for value in [json!([1]), json!({"x": 1})] {
        let err = call_args_param(&json!({"args": [{"value": value}]})).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(
            err.message.contains("routine argument 1"),
            "{}",
            err.message
        );
    }
}
