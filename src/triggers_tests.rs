use super::*;

// The statements below are what the two releases print (checked on a live node).
const LATEST: &str =
    "CREATE TRIGGER t_audit AFTER INSERT OR UPDATE ON public.t FOR EACH ROW EXECUTE FUNCTION public.audit_fn()";
const V243: &str = "CREATE TRIGGER t_audit AFTER INSERT OR UPDATE ON trg.public.t FOR EACH ROW EXECUTE FUNCTION trg.public.audit_fn()";

#[test]
fn quoted_trigger_names_are_unquoted() {
    assert_eq!(unquote_identifier("t_audit"), "t_audit");
    assert_eq!(unquote_identifier("\"My Trigger\""), "My Trigger");
    assert_eq!(unquote_identifier("\"a\"\"b\""), "a\"b");
    assert_eq!(unquote_identifier("  \"x y\"  "), "x y");
    // Only a pair of outer quotes counts.
    assert_eq!(unquote_identifier("\""), "\"");
    assert_eq!(unquote_identifier("a\"b"), "a\"b");
}

#[test]
fn header_gives_timing_and_events() {
    let h = parse_header(LATEST).unwrap();
    assert_eq!(
        (h.timing.as_str(), h.events.as_str()),
        ("AFTER", "INSERT OR UPDATE")
    );
    let h = parse_header(
        "CREATE TRIGGER x BEFORE UPDATE OR DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION f()",
    )
    .unwrap();
    assert_eq!(
        (h.timing.as_str(), h.events.as_str()),
        ("BEFORE", "UPDATE OR DELETE")
    );
}

#[test]
fn header_handles_names_that_need_quoting_and_lower_case_input() {
    let s = "CREATE TRIGGER \"My ON Trigger\" AFTER INSERT ON s.\"Mixed Case\" FOR EACH ROW EXECUTE FUNCTION s.f()";
    let h = parse_header(s).unwrap();
    assert_eq!((h.timing.as_str(), h.events.as_str()), ("AFTER", "INSERT"));
    let h = parse_header(
        "create or replace trigger x instead of insert on v for each row execute function f()",
    )
    .unwrap();
    assert_eq!(
        (h.timing.as_str(), h.events.as_str()),
        ("INSTEAD OF", "INSERT")
    );
}

#[test]
fn header_is_none_for_other_text() {
    assert!(parse_header("").is_none());
    assert!(parse_header("SELECT 1").is_none());
    assert!(parse_header("CREATE TABLE t (a INT)").is_none());
    assert!(parse_header("CREATE TRIGGER x").is_none());
    assert!(parse_header("CREATE TRIGGER x SOMETIMES INSERT ON t").is_none());
}

#[test]
fn v243_database_prefix_is_removed_from_the_table_and_the_function() {
    let s = strip_database_prefix(V243, "trg");
    assert_eq!(s, LATEST);
    // The latest release prints no database, so nothing changes.
    assert_eq!(strip_database_prefix(LATEST, "trg"), LATEST);
}

#[test]
fn only_the_connections_own_database_is_removed() {
    assert_eq!(strip_database_prefix(V243, "other"), V243);
    // A schema that happens to share the database's name keeps its own part.
    let s = "CREATE TRIGGER x AFTER INSERT ON trg.trg.t FOR EACH ROW EXECUTE FUNCTION trg.trg.f()";
    assert_eq!(
        strip_database_prefix(s, "trg"),
        "CREATE TRIGGER x AFTER INSERT ON trg.t FOR EACH ROW EXECUTE FUNCTION trg.f()"
    );
}

#[test]
fn quoted_database_and_object_names_are_handled() {
    let s = "CREATE TRIGGER \"a.b\" AFTER INSERT ON \"My DB\".s.\"Mixed Case\" FOR EACH ROW EXECUTE FUNCTION \"My DB\".s.guard()";
    assert_eq!(
        strip_database_prefix(s, "My DB"),
        "CREATE TRIGGER \"a.b\" AFTER INSERT ON s.\"Mixed Case\" FOR EACH ROW EXECUTE FUNCTION s.guard()"
    );
    // The trigger's own name is never touched, even when it starts with the database.
    let s = "CREATE TRIGGER trg.x AFTER INSERT ON db.s.t FOR EACH ROW EXECUTE FUNCTION db.s.f()";
    assert!(strip_database_prefix(s, "trg").contains("CREATE TRIGGER trg.x"));
}

#[test]
fn two_part_names_with_the_database_name_as_schema_are_unchanged() {
    let bare = "CREATE TRIGGER x AFTER INSERT ON trg.t FOR EACH ROW EXECUTE FUNCTION trg.f()";
    assert_eq!(strip_database_prefix(bare, "trg"), bare);

    // Periods and escaped quotes inside an identifier do not add name parts.
    let quoted = r#"CREATE TRIGGER x AFTER INSERT ON "My DB"."t.part" FOR EACH ROW EXECUTE FUNCTION "My DB"."f"".part"()"#;
    assert_eq!(strip_database_prefix(quoted, "My DB"), quoted);
}

#[test]
fn legacy_prefix_is_removed_before_quoted_schema_and_object_names() {
    let legacy = r#"CREATE TRIGGER x AFTER INSERT ON "My DB"."s.part"."t.part" FOR EACH ROW EXECUTE PROCEDURE "My DB"."s.part"."f"".part"()"#;
    let modern = r#"CREATE TRIGGER x AFTER INSERT ON "s.part"."t.part" FOR EACH ROW EXECUTE PROCEDURE "s.part"."f"".part"()"#;
    assert_eq!(strip_database_prefix(legacy, "My DB"), modern);
}

#[test]
fn text_that_is_not_a_trigger_is_left_alone() {
    assert_eq!(
        strip_database_prefix("SELECT trg.public.t", "trg"),
        "SELECT trg.public.t"
    );
    assert_eq!(strip_database_prefix("", "trg"), "");
}

#[test]
fn create_trigger_accepts_only_a_trigger_statement() {
    assert!(is_create_trigger(
        "CREATE TRIGGER x AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
    ));
    assert!(is_create_trigger("  create trigger x ..."));
    assert!(is_create_trigger(
        "CREATE OR REPLACE TRIGGER x AFTER INSERT ON t ..."
    ));
    assert!(is_create_trigger(
        "-- note\nCREATE TRIGGER \"Mixed\" AFTER INSERT ON t ..."
    ));
    assert!(!is_create_trigger("DROP TABLE t"));
    assert!(!is_create_trigger("CREATE TABLE t (a INT)"));
    assert!(!is_create_trigger(
        "CREATE FUNCTION f() RETURNS TRIGGER ...; CREATE TRIGGER x ..."
    ));
    assert!(!is_create_trigger("SELECT 'CREATE TRIGGER x'"));
    assert!(!is_create_trigger(""));
}

#[test]
fn statements_quote_every_name_and_never_cascade() {
    assert_eq!(
        show_triggers_sql("my s", "T 1"),
        "SHOW TRIGGERS FROM \"my s\".\"T 1\""
    );
    assert_eq!(
        show_create_sql("public", "t", "My \"Trg\""),
        "SHOW CREATE TRIGGER \"My \"\"Trg\"\"\" ON \"public\".\"t\""
    );
    let drop = drop_sql("public", "t", "t_audit");
    assert_eq!(drop, "DROP TRIGGER \"t_audit\" ON \"public\".\"t\"");
    assert!(!drop.to_ascii_uppercase().contains("CASCADE"));
}

#[test]
fn trigger_json_carries_the_host_fields() {
    let v = trigger_json("t_audit", "t", "public", true, Some(LATEST));
    assert_eq!(v["name"], "t_audit");
    assert_eq!(v["table_name"], "t");
    assert_eq!(v["event"], "INSERT OR UPDATE");
    assert_eq!(v["timing"], "AFTER");
    assert_eq!(v["definition"], LATEST);
    assert_eq!(v["enabled"], true);
    // A trigger the server cannot show is still listed, so it can be dropped.
    let v = trigger_json("My Trigger", "t", "public", true, None);
    assert_eq!(v["name"], "My Trigger");
    assert_eq!(v["definition"], "");
    assert_eq!(v["event"], "");
    assert_eq!(v["timing"], "");
}
