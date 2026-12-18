//! Pure helpers for triggers (v24.3+): SQL builders, the identifier and
//! `CREATE TRIGGER` text CockroachDB returns, and the JSON the host reads.
//!
//! What CockroachDB actually does, checked on v24.3 and the latest release:
//! - `SHOW TRIGGERS FROM <table>` and `SHOW CREATE TRIGGER <name> ON <table>` work
//!   on both. `information_schema.triggers` and `pg_trigger` are empty on v24.3,
//!   and `pg_get_triggerdef` does not exist there, so those are not a source.
//! - `SHOW TRIGGERS` prints a name that needs quoting in quoted form (`"My Trigger"`).
//! - `SHOW CREATE TRIGGER` cannot find such a trigger under any spelling. On the
//!   latest release `pg_get_triggerdef` can; on v24.3 nothing can.
//! - v24.3 prints the database in the table and function names
//!   (`ON db.public.t`); the latest release does not.

use serde_json::{json, Value};

use crate::introspection::{qualified, quote_ident};
use crate::sqlkind;

/// `"My ""x"""` to `My "x"`. A name that is not quoted comes back unchanged.
pub fn unquote_identifier(text: &str) -> String {
    let t = text.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].replace("\"\"", "\"")
    } else {
        t.to_string()
    }
}

/// Timing and events from the head of a `CREATE TRIGGER` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerHeader {
    /// `BEFORE`, `AFTER` or `INSTEAD OF`.
    pub timing: String,
    /// `INSERT OR UPDATE`, in the order CockroachDB prints them.
    pub events: String,
}

/// The next token of `s` from `*pos`: a quoted identifier as a whole, or a run
/// of characters up to whitespace. Commas stay attached to the word before them.
fn next_token<'a>(s: &'a str, pos: &mut usize) -> Option<&'a str> {
    let bytes = s.as_bytes();
    while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
    if *pos >= bytes.len() {
        return None;
    }
    let start = *pos;
    if bytes[*pos] == b'"' {
        *pos += 1;
        while *pos < bytes.len() {
            if bytes[*pos] == b'"' {
                if bytes.get(*pos + 1) == Some(&b'"') {
                    *pos += 2;
                    continue;
                }
                *pos += 1;
                break;
            }
            *pos += 1;
        }
        // A qualified name keeps going after the closing quote (`"a"."b"`).
        while *pos < bytes.len() && !bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
    } else {
        while *pos < bytes.len() && !bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
    }
    Some(&s[start..*pos])
}

/// Skip `CREATE [OR REPLACE] TRIGGER <name>`; the position is left after the name.
fn skip_to_timing(s: &str, pos: &mut usize) -> Option<()> {
    let mut t = next_token(s, pos)?;
    if !t.eq_ignore_ascii_case("CREATE") {
        return None;
    }
    t = next_token(s, pos)?;
    if t.eq_ignore_ascii_case("OR") {
        if !next_token(s, pos)?.eq_ignore_ascii_case("REPLACE") {
            return None;
        }
        t = next_token(s, pos)?;
    }
    if !t.eq_ignore_ascii_case("TRIGGER") {
        return None;
    }
    next_token(s, pos)?; // the name
    Some(())
}

/// `BEFORE | AFTER | INSTEAD OF` and the events up to `ON`.
pub fn parse_header(statement: &str) -> Option<TriggerHeader> {
    let mut pos = 0;
    skip_to_timing(statement, &mut pos)?;
    let first = next_token(statement, &mut pos)?;
    let timing = if first.eq_ignore_ascii_case("INSTEAD") {
        if !next_token(statement, &mut pos)?.eq_ignore_ascii_case("OF") {
            return None;
        }
        "INSTEAD OF".to_string()
    } else if first.eq_ignore_ascii_case("BEFORE") || first.eq_ignore_ascii_case("AFTER") {
        first.to_ascii_uppercase()
    } else {
        return None;
    };
    let mut events: Vec<String> = Vec::new();
    loop {
        let t = next_token(statement, &mut pos)?;
        if t.eq_ignore_ascii_case("ON") {
            break;
        }
        events.push(t.to_ascii_uppercase());
    }
    if events.is_empty() {
        return None;
    }
    Some(TriggerHeader {
        timing,
        events: events.join(" "),
    })
}

/// The database names a candidate prefix can take: bare when it is a plain
/// lower-case identifier, and always in quoted form.
fn database_prefixes(database: &str) -> Vec<String> {
    let plain = !database.is_empty()
        && database
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$')
        && !database.starts_with(|c: char| c.is_ascii_digit());
    let mut out = vec![format!("{}.", quote_ident(database))];
    if plain {
        out.push(format!("{database}."));
    }
    out
}

/// Return the text after the leading identifier, respecting quoted names.
fn after_identifier(text: &str) -> Option<&str> {
    if let Some(quoted) = text.strip_prefix('"') {
        let mut rest = quoted;
        while let Some(quote) = rest.find('"') {
            rest = &rest[quote + 1..];
            if let Some(escaped) = rest.strip_prefix('"') {
                rest = escaped;
            } else {
                return Some(rest);
            }
        }
        return None;
    }
    let end = text
        .find(|c: char| {
            !(c.is_ascii_alphanumeric()
                || c == '_'
                || c == '$'
                || (!c.is_ascii() && !c.is_whitespace()))
        })
        .unwrap_or(text.len());
    (end != 0).then_some(&text[end..])
}

/// A matching database prefix belongs only to a three-part name.
fn database_prefix_len(text: &str, prefixes: &[String]) -> Option<usize> {
    let prefix = prefixes.iter().find(|p| text.starts_with(p.as_str()))?;
    let after_schema = after_identifier(&text[prefix.len()..])?;
    let after_object = after_identifier(after_schema.strip_prefix('.')?)?;
    (!after_object.starts_with('.')).then_some(prefix.len())
}

/// Remove `<database>.` from the table after `ON` and the function after
/// `EXECUTE FUNCTION|PROCEDURE` only in three-part names. Preserve modern
/// `schema.object` names, even when the schema matches the database.
pub fn strip_database_prefix(statement: &str, database: &str) -> String {
    let prefixes = database_prefixes(database);
    let mut remove: Vec<(usize, usize)> = Vec::new();

    // The table: the token after the first top-level `ON`, past the events.
    let mut pos = 0;
    if skip_to_timing(statement, &mut pos).is_some() {
        loop {
            match next_token(statement, &mut pos) {
                Some(t) if t.eq_ignore_ascii_case("ON") => {
                    while statement
                        .as_bytes()
                        .get(pos)
                        .is_some_and(u8::is_ascii_whitespace)
                    {
                        pos += 1;
                    }
                    if let Some(len) = database_prefix_len(&statement[pos..], &prefixes) {
                        remove.push((pos, len));
                    }
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
    }

    // The function: right after the last `EXECUTE FUNCTION` / `EXECUTE PROCEDURE`.
    let upper = statement.to_ascii_uppercase();
    let tail = ["EXECUTE FUNCTION ", "EXECUTE PROCEDURE "]
        .iter()
        .filter_map(|k| upper.rfind(k).map(|i| i + k.len()))
        .max();
    if let Some(at) = tail {
        if let Some(len) = database_prefix_len(&statement[at..], &prefixes) {
            remove.push((at, len));
        }
    }

    remove.sort_unstable();
    remove.dedup();
    let mut out = String::with_capacity(statement.len());
    let mut last = 0;
    for (at, len) in remove {
        out.push_str(&statement[last..at]);
        last = at + len;
    }
    out.push_str(&statement[last..]);
    out
}

/// `create_trigger` runs a trigger statement only, not whatever text it is given.
pub fn is_create_trigger(sql: &str) -> bool {
    let words = sqlkind::leading_keywords(sql, 4);
    match words.as_slice() {
        [a, b, ..] if a == "CREATE" && b == "TRIGGER" => true,
        [a, b, c, d] => a == "CREATE" && b == "OR" && c == "REPLACE" && d == "TRIGGER",
        _ => false,
    }
}

pub fn show_triggers_sql(schema: &str, table: &str) -> String {
    format!("SHOW TRIGGERS FROM {}", qualified(schema, table))
}

pub fn show_create_sql(schema: &str, table: &str, name: &str) -> String {
    format!(
        "SHOW CREATE TRIGGER {} ON {}",
        quote_ident(name),
        qualified(schema, table)
    )
}

/// Never `CASCADE`: nothing else depends on a trigger, and a drop should not take more.
pub fn drop_sql(schema: &str, table: &str, name: &str) -> String {
    format!(
        "DROP TRIGGER {} ON {}",
        quote_ident(name),
        qualified(schema, table)
    )
}

/// Definition by name from `pg_trigger`, for a trigger `SHOW CREATE TRIGGER` cannot
/// find (a name that needs quoting). Only the latest release has it.
pub const TRIGGER_DEF_FALLBACK_SQL: &str = "\
    SELECT pg_get_triggerdef(t.oid)::STRING \
    FROM pg_catalog.pg_trigger t \
    JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname = $1 AND c.relname = $2 AND t.tgname = $3";

/// One entry of `get_triggers`. `definition` is empty when the server cannot show it.
pub fn trigger_json(
    name: &str,
    table: &str,
    schema: &str,
    enabled: bool,
    definition: Option<&str>,
) -> Value {
    let definition = definition.unwrap_or("");
    let header = parse_header(definition);
    json!({
        "name": name,
        "table_name": table,
        "schema": schema,
        "event": header.as_ref().map_or("", |h| h.events.as_str()),
        "timing": header.as_ref().map_or("", |h| h.timing.as_str()),
        "enabled": enabled,
        "definition": definition,
    })
}

#[cfg(test)]
#[path = "triggers_tests.rs"]
mod tests;
