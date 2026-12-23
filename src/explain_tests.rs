use super::*;

fn lines(text: &str) -> Vec<String> {
    text.lines().map(String::from).collect()
}

const SCAN: &str = "distribution: local
vectorized: true

• scan
  estimated row count: 100 (100% of the table; stats collected 3 minutes ago)
  table: users@users_pkey
  spans: FULL SCAN";

const FILTER_SCAN: &str = "distribution: local
vectorized: true

• filter
│ estimated row count: 33
│ filter: age > 30
│
└── • scan
      estimated row count: 100 (100% of the table; stats collected 3 minutes ago)
      table: users@users_pkey
      spans: FULL SCAN";

const ANALYZE: &str = "planning time: 412µs
execution time: 2ms
distribution: local
vectorized: true
rows decoded from KV: 100 (7.4 KiB, 1 gRPC calls)
maximum memory usage: 20 KiB
network usage: 0 B (0 messages)

• filter
│ nodes: n1
│ actual row count: 31
│ estimated row count: 33
│ filter: age > 30
│
└── • scan
      nodes: n1
      actual row count: 100
      KV time: 1ms
      KV rows decoded: 100
      estimated row count: 100 (100% of the table; stats collected 3 minutes ago)
      table: users@users_pkey
      spans: FULL SCAN";

const HASH_JOIN: &str = "distribution: full
vectorized: true

• hash join
│ estimated row count: 1,000
│ equality: (user_id) = (id)
│ type: inner
│
├── • scan
│     estimated row count: 5,000 (100% of the table)
│     table: orders@orders_pkey
│     spans: FULL SCAN
│
└── • scan
      estimated row count: 200
      table: users@users_pkey
      spans: FULL SCAN";

const SUBQUERY: &str = "distribution: local
vectorized: true

• root
│
├── • render
│   │ estimated row count: 1
│   │
│   └── • scan
│         table: t@t_pkey
│         spans: FULL SCAN
│
└── • subquery
    │ id: @S1
    │ original sql: (SELECT max(a) FROM u)
    │
    └── • group (scalar)
        │ estimated row count: 1
        │
        └── • scan
              table: u@u_pkey
              spans: FULL SCAN";

#[test]
fn scan_has_relation_index_rows_and_spans() {
    let plan = parse_plan(&lines(SCAN)).unwrap();
    let n = &plan.root;
    assert_eq!(n.node_type, "scan");
    assert_eq!(n.relation.as_deref(), Some("users"));
    assert_eq!(n.extra["index"], "users_pkey");
    assert_eq!(n.plan_rows, Some(100));
    assert_eq!(n.index_condition.as_deref(), Some("FULL SCAN"));
    assert_eq!(n.extra["distribution"], "local");
    assert_eq!(n.extra["vectorized"], "true");
    assert!(plan.planning_time_ms.is_none());
}

#[test]
fn filter_over_scan_nests() {
    let root = parse_plan(&lines(FILTER_SCAN)).unwrap().root;
    assert_eq!(root.node_type, "filter");
    assert_eq!(root.filter.as_deref(), Some("age > 30"));
    assert_eq!(root.plan_rows, Some(33));
    assert_eq!(root.children.len(), 1);
    assert_eq!(root.children[0].node_type, "scan");
    assert_eq!(root.children[0].relation.as_deref(), Some("users"));
}

#[test]
fn bullets_in_attributes_do_not_start_nodes() {
    let fixture = FILTER_SCAN
        .replace("age > 30", "label = '•'")
        .replace("users", "plan•table");
    let root = parse_plan(&lines(&fixture)).unwrap().root;
    assert_eq!(root.filter.as_deref(), Some("label = '•'"));
    assert_eq!(root.children.len(), 1);
    let scan = &root.children[0];
    assert_eq!(scan.relation.as_deref(), Some("plan•table"));
    assert_eq!(scan.extra["index"], "plan•table_pkey");
    assert_eq!(scan.index_condition.as_deref(), Some("FULL SCAN"));
    assert!(scan.children.is_empty());
}

#[test]
fn analyze_reads_timings_and_actual_counts() {
    let plan = parse_plan(&lines(ANALYZE)).unwrap();
    assert!((plan.planning_time_ms.unwrap() - 0.412).abs() < 1e-9);
    assert_eq!(plan.execution_time_ms, Some(2.0));
    assert_eq!(plan.root.actual_rows, Some(31));
    assert_eq!(plan.root.children[0].actual_rows, Some(100));
    assert_eq!(plan.root.extra["maximum memory usage"], "20 KiB");
    let v = plan.to_value("SELECT 1", "raw");
    assert_eq!(v["has_analyze_data"], true);
    assert_eq!(v["root"]["children"][0]["extra"]["KV time"], "1ms");
}

#[test]
fn hash_join_keeps_both_inputs_and_condition() {
    let root = parse_plan(&lines(HASH_JOIN)).unwrap().root;
    assert_eq!(root.node_type, "hash join");
    assert_eq!(root.join_type.as_deref(), Some("inner"));
    assert_eq!(root.hash_condition.as_deref(), Some("(user_id) = (id)"));
    let rels: Vec<_> = root
        .children
        .iter()
        .map(|c| c.relation.clone().unwrap())
        .collect();
    assert_eq!(rels, ["orders", "users"]);
}

#[test]
fn thousands_separators_are_stripped() {
    let root = parse_plan(&lines(HASH_JOIN)).unwrap().root;
    assert_eq!(root.plan_rows, Some(1000));
    assert_eq!(root.children[0].plan_rows, Some(5000));
}

#[test]
fn plan_without_analyze_data_says_so() {
    let v = parse_plan(&lines(FILTER_SCAN))
        .unwrap()
        .to_value("q", "raw");
    assert_eq!(v["has_analyze_data"], false);
    assert!(v["root"]["total_cost"].is_null());
    assert_eq!(v["original_query"], "q");
}

#[test]
fn empty_and_header_only_plans_are_errors() {
    assert!(parse_plan(&[]).is_err());
    assert!(parse_plan(&lines("distribution: local\nvectorized: true")).is_err());
}

#[test]
fn single_node_plan() {
    let plan = parse_plan(&lines(
        "distribution: local\n\n• insert fast path\n  into: t(a)",
    ))
    .unwrap();
    assert_eq!(plan.root.node_type, "insert fast path");
    assert_eq!(plan.root.extra["into"], "t(a)");
}

#[test]
fn subquery_plan_keeps_every_branch() {
    let root = parse_plan(&lines(SUBQUERY)).unwrap().root;
    assert_eq!(root.node_type, "root");
    let kinds: Vec<_> = root.children.iter().map(|c| c.node_type.as_str()).collect();
    assert_eq!(kinds, ["render", "subquery"]);
    let sub = &root.children[1];
    assert_eq!(sub.extra["id"], "@S1");
    assert_eq!(sub.children[0].node_type, "group (scalar)");
    assert_eq!(sub.children[0].children[0].relation.as_deref(), Some("u"));
}

#[test]
fn an_at_sign_in_a_table_attribute_is_not_split_unless_it_is_unambiguous() {
    let relation = |table: &str| {
        let plan = parse_plan(&lines(&format!("• scan\n  table: {table}"))).unwrap();
        (
            plan.root.relation.clone(),
            plan.root.extra.get("index").cloned(),
        )
    };
    // The ordinary `table@index` form fills both fields.
    assert_eq!(
        relation("users@users_pkey"),
        (Some("users".into()), Some(json!("users_pkey")))
    );
    // An `@` in the table name and in the index name makes the split ambiguous:
    // the raw attribute is kept as the relation and no index is reported.
    assert_eq!(
        relation("orders@2026@orders@2026_pkey"),
        (Some("orders@2026@orders@2026_pkey".into()), None)
    );
    assert_eq!(
        relation("users@my@index"),
        (Some("users@my@index".into()), None)
    );
    // A name without an `@` has no index.
    assert_eq!(relation("users"), (Some("users".into()), None));
}

#[test]
fn several_top_level_trees_get_a_synthetic_root() {
    let plan = parse_plan(&lines(
        "• scan\n  table: a@a_pkey\n\n• scan\n  table: b@b_pkey",
    ))
    .unwrap();
    assert_eq!(plan.root.node_type, "root");
    assert_eq!(plan.root.children.len(), 2);
}

#[test]
fn multi_line_rows_are_split() {
    let rows = vec![SCAN.to_string()];
    assert_eq!(parse_plan(&rows).unwrap().root.node_type, "scan");
}

#[test]
fn durations_convert_to_milliseconds() {
    assert_eq!(parse_duration_ms("2ms"), Some(2.0));
    assert!((parse_duration_ms("412µs").unwrap() - 0.412).abs() < 1e-9);
    assert!((parse_duration_ms("412us").unwrap() - 0.412).abs() < 1e-9);
    assert_eq!(parse_duration_ms("1.5s"), Some(1500.0));
    assert_eq!(parse_duration_ms("1m2s"), Some(62_000.0));
    assert_eq!(parse_duration_ms("nonsense"), None);
    assert_eq!(parse_duration_ms(""), None);
}

#[test]
fn flag_attributes_without_a_value_are_kept() {
    let plan = parse_plan(&lines(
        "• lookup join\n│ type: inner\n│ left cols are key\n",
    ))
    .unwrap();
    assert_eq!(plan.root.join_type.as_deref(), Some("inner"));
    assert_eq!(plan.root.extra["left cols are key"], true);
}

#[test]
fn every_node_has_a_unique_id_and_the_raw_text_is_kept() {
    let v = parse_plan(&lines(SUBQUERY))
        .unwrap()
        .to_value("q", "the raw text");
    fn ids(n: &Value, out: &mut Vec<String>) {
        out.push(n["id"].as_str().unwrap().to_string());
        for c in n["children"].as_array().unwrap() {
            ids(c, out);
        }
    }
    let mut all = Vec::new();
    ids(&v["root"], &mut all);
    assert_eq!(all[0], "node_0");
    let mut dedup = all.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), all.len(), "ids repeat: {all:?}");
    assert_eq!(v["raw_output"], "the raw text");
}
