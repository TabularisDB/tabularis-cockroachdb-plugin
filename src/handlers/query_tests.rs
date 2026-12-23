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
