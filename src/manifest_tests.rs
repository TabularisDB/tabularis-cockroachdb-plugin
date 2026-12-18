//! The manifest's `sql_syntax` descriptor against the host's published limits
//! (plugin guide, "SQL Syntax"): at most 1000 entries of up to 64 characters,
//! an ASCII letter or `_` first, then letters, digits, `_`, `$`, `.` or single
//! inner spaces. A descriptor that breaks a rule is logged and ignored by the
//! host, so autocomplete would silently lose the vocabulary.

use serde_json::Value;

fn manifest() -> Value {
    serde_json::from_str(include_str!("../.tabularium")).expect(".tabularium is valid JSON")
}

fn syntax() -> Value {
    manifest()["capabilities"]["sql_syntax"].clone()
}

fn words(list: &str) -> Vec<String> {
    syntax()[list]
        .as_array()
        .unwrap_or_else(|| panic!("sql_syntax.{list} is an array"))
        .iter()
        .map(|v| v.as_str().expect("entries are strings").to_string())
        .collect()
}

/// The host's entry rule.
fn valid_entry(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if word.len() > 64 || !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    let mut prev_space = false;
    for c in word.chars() {
        let space = c == ' ';
        if space && prev_space {
            return false;
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | ' ')) {
            return false;
        }
        prev_space = space;
    }
    !word.ends_with(' ')
}

#[test]
fn the_postgres_preset_is_extended_not_replaced() {
    let m = manifest();
    assert_eq!(m["capabilities"]["sql_dialect"], "postgres");
    // Same preset, so PostgreSQL completion entries and lexing stay as they are;
    // an older host ignores `sql_syntax` and still gets `sql_dialect`.
    assert_eq!(syntax()["extends"], "postgres");
}

#[test]
fn the_manifest_declares_server_sessions_capability() {
    assert_eq!(
        manifest()["capabilities"]["server_sessions"],
        serde_json::json!(true)
    );
}

#[test]
fn only_vocabulary_fields_are_overridden() {
    // Quotes, comments, escapes and literals come from the preset: the
    // descriptor adds words, it does not change how the host reads SQL.
    let s = syntax();
    let mut keys: Vec<&str> = s.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["extends", "functions", "keywords"]);
}

#[test]
fn entries_obey_the_host_limits() {
    for list in ["keywords", "functions"] {
        let entries = words(list);
        assert!(!entries.is_empty(), "{list} is empty");
        assert!(
            entries.len() <= 1000,
            "{list} has {} entries",
            entries.len()
        );
        for e in &entries {
            assert!(valid_entry(e), "{list}: '{e}' breaks the host's entry rule");
        }
    }
}

#[test]
fn entries_are_unique_ignoring_case() {
    for list in ["keywords", "functions"] {
        let entries = words(list);
        let mut seen = std::collections::BTreeSet::new();
        for e in &entries {
            assert!(
                seen.insert(e.to_ascii_lowercase()),
                "{list}: '{e}' is listed twice"
            );
        }
    }
}

#[test]
fn unsupported_or_deprecated_functions_stay_out() {
    // `crdb_internal` is blocked by default on newer releases ("unsupported in
    // production"); `experimental_*` names are deprecated aliases.
    for f in words("functions") {
        assert!(!f.starts_with("crdb_internal"), "{f}");
        assert!(!f.starts_with("experimental_"), "{f}");
    }
}

#[test]
fn the_entry_rule_matches_the_guide() {
    for ok in [
        "AS OF SYSTEM TIME",
        "unique_rowid",
        "SAFE.",
        "FOR SYSTEM_TIME AS OF",
        "a$b",
    ] {
        assert!(valid_entry(ok), "{ok}");
    }
    for bad in [
        "",
        " lead",
        "trail ",
        "two  spaces",
        "1st",
        "a-b",
        "a(b)",
        "[x]",
        &"x".repeat(65),
    ] {
        assert!(!valid_entry(bad), "'{bad}'");
    }
}
