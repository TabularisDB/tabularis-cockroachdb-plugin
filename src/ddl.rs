//! DDL generation for the schema-management dialogs: create table, add and
//! alter column, create index, create foreign key, and the statements behind
//! the drop and view operations.
//!
//! Pure: every function builds SQL text from its input and touches no database,
//! so it is unit-tested without a server. Two rules keep generated SQL safe:
//!
//! - Names are always quoted (`"` doubled), and comment text is a quoted
//!   literal (`'` doubled; `standard_conforming_strings` is always on).
//! - Column types and default expressions are validated before insertion.
//!   View definitions use a separate scanner check: comments are allowed;
//!   trailing semicolons are trimmed, but interior semicolons and unfinished
//!   quoted tokens or comments are rejected.
//!
//! What CockroachDB does differently from PostgreSQL, verified on v24.3 and
//! v26.3 (see `docs/architecture/04-ddl.md`):
//! - the primary key constraint is named `<table>_pkey`;
//! - Narrow auto-increment columns (`INT2`, `INT4`) use identity columns, because
//!   the server widens `SERIAL4`/`SMALLSERIAL` to `INT8`.
//! - `SERIAL` means `INT8 DEFAULT unique_rowid()`, and `SERIAL4`/`SMALLSERIAL`
//!   keep the narrower width;
//! - a column cannot be added with `PRIMARY KEY` when the table already has one:
//!   the column is added, then `ALTER PRIMARY KEY` replaces the key;
//! - `ALTER COLUMN TYPE` needs `USING` when the data is converted, and on
//!   v24.3 a conversion that rewrites data also needs
//!   `SET enable_experimental_alter_column_type_general = true`;
//! - `DROP INDEX` must name the table (`schema.table@index`), because index
//!   names are only unique per table;
//! - `CREATE OR REPLACE VIEW` can append columns but not change or drop them.

use std::collections::HashSet;

use serde_json::Value;

use crate::error::PluginError;
use crate::introspection::{qualified, quote_ident};
use crate::sqlscan::{scan, Kind};

/// A column as the host's dialogs describe it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: String,
    pub is_nullable: bool,
    pub is_pk: bool,
    pub is_auto_increment: bool,
    pub default_value: Option<String>,
    pub comment: Option<String>,
    /// Schema of a user-defined type reported as `ENUM(<name>)`.
    pub udt_schema: Option<String>,
    /// Modifiers reported separately by `get_columns`.
    pub length: Option<u64>,
    pub precision: Option<u64>,
    pub scale: Option<u64>,
    pub generation_expression: Option<String>,
    /// `STORED` or `VIRTUAL`.
    pub generation_storage: Option<String>,
    /// One-based position in the primary key, when the caller knows it.
    pub pk_position: Option<u64>,
}

fn invalid(msg: impl Into<String>) -> PluginError {
    PluginError::invalid_params(msg)
}

fn non_empty(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn non_blank_comment(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

impl ColumnDef {
    pub fn from_value(v: &Value) -> Result<Self, PluginError> {
        let obj = v
            .as_object()
            .ok_or_else(|| invalid("a column definition must be an object"))?;
        let flag =
            |key: &str, default: bool| obj.get(key).and_then(Value::as_bool).unwrap_or(default);
        let default_value = match obj.get("default_value") {
            None | Some(Value::Null) => None,
            value @ Some(Value::String(_)) => non_empty(value),
            _ => {
                return Err(invalid(
                    "default_value must be a SQL expression string or null",
                ))
            }
        };
        Ok(Self {
            name: obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| invalid("a column needs a name"))?
                .to_string(),
            data_type: non_empty(obj.get("data_type"))
                .ok_or_else(|| invalid("a column needs a data_type"))?,
            is_nullable: flag("is_nullable", true),
            is_pk: flag("is_pk", false),
            is_auto_increment: flag("is_auto_increment", false),
            default_value,
            comment: non_blank_comment(obj.get("comment")),
            udt_schema: non_empty(obj.get("udt_schema")),
            length: obj.get("character_maximum_length").and_then(Value::as_u64),
            precision: obj.get("numeric_precision").and_then(Value::as_u64),
            scale: obj.get("numeric_scale").and_then(Value::as_u64),
            generation_expression: non_empty(obj.get("generation_expression")),
            generation_storage: non_empty(obj.get("generation_storage"))
                .map(|s| s.to_ascii_uppercase()),
            pk_position: obj.get("pk_position").and_then(Value::as_u64),
        })
    }
}

// ---- validating free-form text ------------------------------------------------

/// A type such as `INT8`, `VARCHAR(255)`, `DECIMAL(10,2)`, `STRING[]`, an
/// enum name (`app.mood`, `"my type"`) or a collated string
/// (`STRING COLLATE "en-US"`). Only the characters those need are
/// accepted, with balanced parentheses and quotes. Hyphens and `@` are
/// allowed only inside a quoted identifier (locale names), never outside.
pub fn check_type(raw: &str) -> Result<String, PluginError> {
    let t = raw.trim();
    let mut in_quotes = false;
    let ok_chars = t.chars().all(|c| {
        if c == '"' {
            in_quotes = !in_quotes;
            return true;
        }
        c.is_ascii_alphanumeric()
            || matches!(c, ' ' | '_' | '(' | ')' | ',' | '[' | ']' | '.')
            || (in_quotes && matches!(c, '-' | '@'))
    });
    let scanned = scan(t);
    let mut depth = 0i32;
    for token in scanned.tokens {
        match token.kind {
            Kind::Open => depth += 1,
            Kind::Close => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            break;
        }
    }
    if t.is_empty()
        || t.len() > 200
        || !ok_chars
        || depth != 0
        || !scanned.complete
        || !valid_collation(t)
    {
        return Err(invalid(format!("'{raw}' is not a valid column type")));
    }
    Ok(t.to_string())
}

/// A `COLLATE` clause, when present, must end the declaration with exactly
/// one locale identifier: quoted (`"en-US"`, hyphens and `@` allowed) or
/// plain (`en`). Anything after the locale (`STRING COLLATE "en-US" extra`)
/// is a trailing token the generator would otherwise splice into the column
/// definition, so it is rejected. Types without `COLLATE` pass unchanged.
fn valid_collation(t: &str) -> bool {
    // Find COLLATE as a whole word outside any quoted identifier.
    let bytes = t.as_bytes();
    let mut in_quotes = false;
    let mut at = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_quotes = !in_quotes,
            _ if !in_quotes
                && t[i..].len() >= 7
                && t[i..i + 7].eq_ignore_ascii_case("collate")
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
                && (i + 7 == bytes.len()
                    || !(bytes[i + 7].is_ascii_alphanumeric() || bytes[i + 7] == b'_')) =>
            {
                at = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let Some(at) = at else { return true };
    if t[..at].trim().is_empty() {
        return false;
    }
    let locale = t[at + 7..].trim();
    if let Some(inner) = locale.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        !inner.is_empty()
            && inner
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '@' | '_' | '.'))
    } else {
        !locale.is_empty()
            && locale
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
            && locale.chars().next().is_some_and(|c| !c.is_ascii_digit())
    }
}

/// A default expression (`now()`, `'new'`, `gen_random_uuid()`, `(a + 1)`). It
/// must be one complete expression: no `;`, no comment, nothing left open.
pub fn check_expression(raw: &str, what: &str) -> Result<String, PluginError> {
    let e = raw.trim();
    let scanned = scan(e);
    let mut depth = 0i32;
    let mut bad = e.is_empty() || !scanned.complete;
    for t in &scanned.tokens {
        match t.kind {
            Kind::Semi | Kind::Comment => bad = true,
            Kind::Open => depth += 1,
            Kind::Close => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            bad = true;
        }
    }
    if bad || depth != 0 {
        return Err(invalid(format!(
            "{what} must be a single complete SQL expression (no ';', no comments, quotes and parentheses closed)"
        )));
    }
    Ok(e.to_string())
}

/// A view's `SELECT`. A trailing `;` is dropped; a `;` anywhere else would
/// start a second statement. Comments are fine (nothing follows the text).
pub fn check_definition(raw: &str) -> Result<String, PluginError> {
    let scanned = scan(raw);
    if !scanned.complete {
        return Err(invalid(
            "the view definition has an unterminated string, quoted name or comment",
        ));
    }
    let code: Vec<_> = scanned
        .tokens
        .iter()
        .filter(|t| t.kind != Kind::Comment)
        .collect();
    let mut end = code.len();
    while end > 0 && code[end - 1].kind == Kind::Semi {
        end -= 1;
    }
    if end == 0 {
        return Err(invalid("the view definition is empty"));
    }
    if code[..end].iter().any(|t| t.kind == Kind::Semi) {
        return Err(invalid("the view definition must be a single statement"));
    }
    Ok(raw[..code[end - 1].end].trim().to_string())
}

fn require_name(value: &str, what: &str) -> Result<(), PluginError> {
    if value.trim().is_empty() {
        Err(invalid(format!("{what} must not be empty")))
    } else {
        Ok(())
    }
}

pub(crate) fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

// ---- types ----------------------------------------------------------------------

/// Upper-cased type without its `(..)` modifiers: `varchar(50)` -> `VARCHAR`,
/// `decimal(10,2)[]` -> `DECIMAL[]`.
pub fn base_type(t: &str) -> String {
    let upper = t.trim().to_ascii_uppercase();
    match (upper.find('('), upper.rfind(')')) {
        (Some(open), Some(close)) if close > open => {
            format!("{}{}", upper[..open].trim_end(), &upper[close + 1..])
        }
        _ => upper,
    }
}

/// The `SERIAL` spelling for an integer column that is auto-incrementing, or
/// `None` for any other type (a UUID that defaults to `gen_random_uuid()` is
/// "auto-generated" too, but it is not a serial).
fn serial_type(data_type: &str) -> Option<&'static str> {
    match base_type(data_type).as_str() {
        "INT2" | "SMALLINT" | "SMALLSERIAL" | "SERIAL2" => Some("SMALLSERIAL"),
        "INT4" | "SERIAL4" => Some("SERIAL4"),
        "INT" | "INT8" | "INTEGER" | "BIGINT" | "INT64" | "SERIAL" | "SERIAL8" | "BIGSERIAL" => {
            Some("SERIAL")
        }
        _ => None,
    }
}

/// Types whose values convert to each other implicitly, so no `USING` is
/// needed and nothing is rewritten.
const COMPATIBLE_GROUPS: &[&[&str]] = &[
    &[
        "INT",
        "INT2",
        "INT4",
        "INT8",
        "INT64",
        "INTEGER",
        "SMALLINT",
        "BIGINT",
        "SERIAL",
        "SMALLSERIAL",
        "BIGSERIAL",
    ],
    &[
        "FLOAT",
        "FLOAT4",
        "FLOAT8",
        "REAL",
        "DOUBLE PRECISION",
        "DECIMAL",
        "NUMERIC",
        "DEC",
    ],
    &[
        "STRING",
        "TEXT",
        "VARCHAR",
        "CHAR",
        "CHARACTER",
        "CHARACTER VARYING",
        "NAME",
        "BPCHAR",
    ],
    &[
        "TIMESTAMP",
        "TIMESTAMPTZ",
        "TIMESTAMP WITH TIME ZONE",
        "TIMESTAMP WITHOUT TIME ZONE",
    ],
    &[
        "TIME",
        "TIMETZ",
        "TIME WITH TIME ZONE",
        "TIME WITHOUT TIME ZONE",
    ],
    &["JSON", "JSONB"],
    &["BIT", "VARBIT"],
];

fn same_family(a: &str, b: &str) -> bool {
    a == b
        || COMPATIBLE_GROUPS
            .iter()
            .any(|g| g.contains(&a) && g.contains(&b))
}

// ---- statements ------------------------------------------------------------------

/// `"name" TYPE [NOT NULL] [DEFAULT expr]`. A serial column carries its own
/// default and nullability. A primary key column is always `NOT NULL`.
/// `get_columns` reports an enum as `ENUM(<name>)`, which is not SQL. Turn it
/// into a quoted, schema-qualified type name.
fn enum_metadata_type(data_type: &str, schema: Option<&str>) -> Option<String> {
    let t = data_type.trim();
    let name = t.strip_prefix("ENUM(")?.strip_suffix(')')?;
    if name.is_empty() {
        return None;
    }
    Some(match schema.filter(|s| !s.is_empty()) {
        Some(s) => format!("{}.{}", quote_ident(s), quote_ident(name)),
        None => quote_ident(name),
    })
}

/// Add the length, precision and scale that `get_columns` returns in their own
/// fields to a bare base type. A type that already has modifiers is untouched.
fn with_modifiers(checked: String, col: &ColumnDef) -> String {
    let head = checked.trim_end_matches("[]");
    let suffix = &checked[head.len()..];
    if head.contains('(')
        || head.contains('"')
        || head.contains(' ') && !head.to_ascii_uppercase().starts_with("CHARACTER")
    {
        return checked;
    }
    let modifier = match head.to_ascii_uppercase().as_str() {
        "STRING" | "VARCHAR" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" | "BIT" | "VARBIT" => {
            col.length.map(|l| l.to_string())
        }
        "DECIMAL" | "NUMERIC" | "DEC" => match (col.precision, col.scale) {
            (Some(p), Some(s)) => Some(format!("{p},{s}")),
            (Some(p), None) => Some(p.to_string()),
            _ => None,
        },
        _ => None,
    };
    match modifier {
        Some(m) => format!("{head}({m}){suffix}"),
        None => checked,
    }
}

fn column_definition(col: &ColumnDef) -> Result<String, PluginError> {
    require_name(&col.name, "a column name")?;
    let data_type = enum_metadata_type(&col.data_type, col.udt_schema.as_deref())
        .unwrap_or_else(|| col.data_type.clone());
    let checked_type = with_modifiers(check_type(&data_type)?, col);
    let ty = if col.default_value.is_some() {
        // A supplied SERIAL spelling must not generate a second default either.
        match checked_type.to_ascii_uppercase().as_str() {
            "SMALLSERIAL" | "SERIAL2" => "INT2",
            "SERIAL4" => "INT4",
            "SERIAL" | "SERIAL8" | "BIGSERIAL" => "INT8",
            _ => &checked_type,
        }
    } else {
        &checked_type
    };
    let serial = if col.default_value.is_none() {
        let wanted = if col.is_auto_increment {
            serial_type(ty)
        } else {
            match ty.to_ascii_uppercase().as_str() {
                "SMALLSERIAL" | "SERIAL2" => Some("SMALLSERIAL"),
                "SERIAL4" => Some("SERIAL4"),
                _ => None,
            }
        };
        // Server-side rowid normalization turns SERIAL4 and SMALLSERIAL into
        // INT8, so narrow widths use an identity column that keeps the width.
        wanted.map(|s| match s {
            "SMALLSERIAL" => "INT2 GENERATED BY DEFAULT AS IDENTITY",
            "SERIAL4" => "INT4 GENERATED BY DEFAULT AS IDENTITY",
            other => other,
        })
    } else {
        None
    };
    if let Some(expr) = &col.generation_expression {
        if col.default_value.is_some() || col.is_auto_increment {
            return Err(invalid(
                "a generated column cannot have a default or auto-increment",
            ));
        }
        let storage = match col.generation_storage.as_deref() {
            Some(s @ ("STORED" | "VIRTUAL")) => s,
            _ => {
                return Err(invalid(format!(
                    "generated column \"{}\" needs generation_storage STORED or VIRTUAL",
                    col.name
                )))
            }
        };
        let expr = check_expression(expr, "a generation expression")?;
        let not_null = if !col.is_nullable || col.is_pk {
            " NOT NULL"
        } else {
            ""
        };
        return Ok(format!(
            "{} {ty}{not_null} AS ({expr}) {storage}",
            quote_ident(&col.name)
        ));
    }
    let mut def = format!("{} {}", quote_ident(&col.name), serial.unwrap_or(ty));
    if serial.is_none() {
        if !col.is_nullable || col.is_pk {
            def.push_str(" NOT NULL");
        }
        if let Some(d) = &col.default_value {
            def.push_str(&format!(
                " DEFAULT {}",
                check_expression(d, "a default value")?
            ));
        }
    }
    Ok(def)
}

fn comment_statement(schema: &str, table: &str, column: &str, comment: Option<&str>) -> String {
    format!(
        "COMMENT ON COLUMN {}.{} IS {}",
        qualified(schema, table),
        quote_ident(column),
        comment.map_or_else(|| "NULL".to_string(), quote_literal)
    )
}

/// `CREATE TABLE`, then one `COMMENT ON COLUMN` per described column. A table
/// without a primary key gets a warning comment: CockroachDB would add a hidden
/// `rowid` column and use it as the key.
pub fn build_create_table(
    schema: &str,
    table: &str,
    columns: &[ColumnDef],
) -> Result<Vec<String>, PluginError> {
    require_name(table, "the table name")?;
    if columns.is_empty() {
        return Err(invalid("a table needs at least one column"));
    }
    let mut seen = HashSet::new();
    for c in columns {
        require_name(&c.name, "a column name")?;
        if !seen.insert(c.name.as_str()) {
            return Err(invalid(format!(
                "column \"{}\" is defined more than once",
                c.name
            )));
        }
    }

    let mut lines = columns
        .iter()
        .map(column_definition)
        .collect::<Result<Vec<_>, _>>()?;
    // Key order is the declared position, not the physical column order. Columns
    // without a position keep their physical order, after the positioned ones.
    let mut keyed: Vec<(usize, &ColumnDef)> = columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_pk)
        .collect();
    keyed.sort_by_key(|(i, c)| (c.pk_position.unwrap_or(u64::MAX), *i));
    let pk: Vec<String> = keyed.iter().map(|(_, c)| quote_ident(&c.name)).collect();
    let has_pk = !pk.is_empty();
    if has_pk {
        lines.push(format!(
            "CONSTRAINT {} PRIMARY KEY ({})",
            quote_ident(&format!("{table}_pkey")),
            pk.join(", ")
        ));
    }

    let mut create = format!(
        "CREATE TABLE {} (\n  {}\n)",
        qualified(schema, table),
        lines.join(",\n  ")
    );
    if !has_pk {
        create = format!(
            "-- Warning: no primary key. CockroachDB will add a hidden rowid column and use it as the key.\n{create}"
        );
    }
    let mut out = vec![create];
    out.extend(columns.iter().filter_map(|c| {
        c.comment
            .as_deref()
            .map(|text| comment_statement(schema, table, &c.name, Some(text)))
    }));
    Ok(out)
}

/// `ALTER TABLE .. ADD COLUMN`. CockroachDB rejects `ADD COLUMN .. PRIMARY KEY`
/// on a table that already has a key, so a primary key column is added first and
/// then `ALTER PRIMARY KEY` makes it part of the key, next to `existing_pk` (the
/// table's current key columns, empty for a table keyed by the hidden `rowid`).
pub fn build_add_column(
    schema: &str,
    table: &str,
    column: &ColumnDef,
    existing_pk: &[(String, bool)],
) -> Result<Vec<String>, PluginError> {
    require_name(table, "the table name")?;
    let mut out = vec![format!(
        "ALTER TABLE {} ADD COLUMN {}",
        qualified(schema, table),
        column_definition(column)?
    )];
    if column.is_pk {
        let mut key: Vec<(String, bool)> = existing_pk.to_vec();
        if !key.iter().any(|(name, _)| name == &column.name) {
            key.push((column.name.clone(), false));
        }
        let cols: Vec<String> = key
            .iter()
            .map(|(c, desc)| {
                if *desc {
                    format!("{} DESC", quote_ident(c))
                } else {
                    quote_ident(c)
                }
            })
            .collect();
        out.push(format!(
            "ALTER TABLE {} ALTER PRIMARY KEY USING COLUMNS ({})",
            qualified(schema, table),
            cols.join(", ")
        ));
    }
    if let Some(text) = &column.comment {
        out.push(comment_statement(schema, table, &column.name, Some(text)));
    }
    Ok(out)
}

fn normalized(t: &str) -> String {
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

/// Compare SQL type tokens without folding or collapsing text inside quotes.
fn same_type(a: &str, b: &str) -> bool {
    let (left, right) = (scan(a), scan(b));
    left.complete
        && right.complete
        && left.tokens.len() == right.tokens.len()
        && left.tokens.iter().zip(&right.tokens).all(|(l, r)| {
            l.kind == r.kind
                && (matches!(l.kind, Kind::Word(_)) || a[l.start..l.end] == b[r.start..r.end])
        })
}

/// Quoted or qualified names can refer to user-defined types. In particular,
/// CockroachDB converts between enum types via their string labels, not a
/// direct cast. This check applies only to scalar names, not type expressions.
fn named_type(t: &str) -> bool {
    let scanned = scan(t);
    scanned.complete
        && scanned.tokens.iter().all(|token| match token.kind {
            Kind::Word(_) | Kind::Quoted => true,
            Kind::Other => &t[token.start..token.end] == ".",
            _ => false,
        })
        && (t.contains('"') || t.contains('.'))
}

/// Statements for rename, type, nullability, default and comment changes.
/// Fails with "No changes detected" when old and new are the same.
pub fn build_alter_column(
    schema: &str,
    table: &str,
    old: &ColumnDef,
    new: &ColumnDef,
) -> Result<Vec<String>, PluginError> {
    require_name(table, "the table name")?;
    require_name(&new.name, "a column name")?;
    if old.is_pk != new.is_pk {
        return Err(invalid(
            "changing whether an existing column is part of the primary key is not supported here; \
             use ALTER PRIMARY KEY in the SQL editor",
        ));
    }
    let target = qualified(schema, table);
    let col = quote_ident(&new.name);
    let mut out = Vec::new();

    if old.name != new.name {
        out.push(format!(
            "ALTER TABLE {target} RENAME COLUMN {} TO {col}",
            quote_ident(&old.name)
        ));
    }

    let default_changed = old.default_value != new.default_value;
    let mut dropped_default = false;
    if !same_type(&old.data_type, &new.data_type) {
        let new_type = check_type(&new.data_type)?;
        let compatible = !old.data_type.contains('"')
            && !new_type.contains('"')
            && same_family(&base_type(&old.data_type), &base_type(&new_type));
        let alter = format!("ALTER TABLE {target} ALTER COLUMN {col} TYPE {new_type}");
        if compatible {
            out.push(alter);
        } else {
            // USING converts stored values, not the default. Don't try to cast a
            // default that the edit is already replacing or removing.
            if default_changed && old.default_value.is_some() {
                out.push(format!(
                    "-- Run these statements in order. If the conversion fails after this step, the old default stays dropped; restore it before retrying.\nALTER TABLE {target} ALTER COLUMN {col} DROP DEFAULT"
                ));
                dropped_default = true;
            }
            let via_string = if named_type(&old.data_type) && named_type(&new_type) {
                "::STRING"
            } else {
                ""
            };
            // CockroachDB v24.3 needs an opt-in on the same connection for rewrites.
            out.push(format!(
                "-- Converts the column's data. On CockroachDB v24.3 this needs `SET enable_experimental_alter_column_type_general = true` in the same session; run both together as one script.\n{alter} USING {col}{via_string}::{new_type}"
            ));
        }
    }

    if old.is_nullable != new.is_nullable {
        let action = if new.is_nullable {
            "DROP NOT NULL"
        } else {
            "SET NOT NULL"
        };
        out.push(format!("ALTER TABLE {target} ALTER COLUMN {col} {action}"));
    }

    if default_changed && !(dropped_default && new.default_value.is_none()) {
        out.push(match &new.default_value {
            Some(d) => format!(
                "ALTER TABLE {target} ALTER COLUMN {col} SET DEFAULT {}",
                check_expression(d, "a default value")?
            ),
            None => format!("ALTER TABLE {target} ALTER COLUMN {col} DROP DEFAULT"),
        });
    }

    if old.comment != new.comment {
        out.push(comment_statement(
            schema,
            table,
            &new.name,
            new.comment.as_deref(),
        ));
    }

    if out.is_empty() {
        return Err(PluginError::internal("No changes detected"));
    }
    Ok(out)
}

pub fn build_create_index(
    schema: &str,
    table: &str,
    index_name: &str,
    columns: &[String],
    unique: bool,
) -> Result<String, PluginError> {
    require_name(table, "the table name")?;
    if columns.is_empty() || columns.iter().any(|c| c.trim().is_empty()) {
        return Err(invalid("an index needs at least one column"));
    }
    let cols: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
    let name = if index_name.trim().is_empty() {
        String::new()
    } else {
        format!("{} ", quote_ident(index_name))
    };
    Ok(format!(
        "CREATE {}INDEX {name}ON {} ({})",
        if unique { "UNIQUE " } else { "" },
        qualified(schema, table),
        cols.join(", ")
    ))
}

/// Canonical text of a foreign key action, or `None` when none was given.
pub fn normalize_action(raw: Option<&str>) -> Result<Option<&'static str>, PluginError> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match normalized(text).as_str() {
        "NO ACTION" => Ok(Some("NO ACTION")),
        "RESTRICT" => Ok(Some("RESTRICT")),
        "CASCADE" => Ok(Some("CASCADE")),
        "SET NULL" => Ok(Some("SET NULL")),
        "SET DEFAULT" => Ok(Some("SET DEFAULT")),
        _ => Err(invalid(format!(
            "'{text}' is not a foreign key action (NO ACTION, RESTRICT, CASCADE, SET NULL or SET DEFAULT)"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_create_foreign_key(
    schema: &str,
    table: &str,
    fk_name: &str,
    column: &str,
    ref_table: &str,
    ref_column: &str,
    on_delete: Option<&str>,
    on_update: Option<&str>,
) -> Result<String, PluginError> {
    require_name(table, "the table name")?;
    require_name(fk_name, "the constraint name")?;
    require_name(column, "the column")?;
    require_name(ref_table, "the referenced table")?;
    require_name(ref_column, "the referenced column")?;
    let mut sql = format!(
        "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
        qualified(schema, table),
        quote_ident(fk_name),
        quote_ident(column),
        qualified(schema, ref_table),
        quote_ident(ref_column)
    );
    if let Some(action) = normalize_action(on_delete)? {
        sql.push_str(&format!(" ON DELETE {action}"));
    }
    if let Some(action) = normalize_action(on_update)? {
        sql.push_str(&format!(" ON UPDATE {action}"));
    }
    Ok(sql)
}

/// `DROP INDEX schema.table@index`. Index names are only unique per table, so a
/// bare `schema.index` is ambiguous when two tables share the name.
pub fn build_drop_index(schema: &str, table: &str, index: &str) -> Result<String, PluginError> {
    require_name(table, "the table name")?;
    require_name(index, "the index name")?;
    Ok(format!(
        "DROP INDEX {}@{}",
        qualified(schema, table),
        quote_ident(index)
    ))
}

pub fn build_drop_foreign_key(
    schema: &str,
    table: &str,
    fk_name: &str,
) -> Result<String, PluginError> {
    require_name(table, "the table name")?;
    require_name(fk_name, "the constraint name")?;
    Ok(format!(
        "ALTER TABLE {} DROP CONSTRAINT {}",
        qualified(schema, table),
        quote_ident(fk_name)
    ))
}

pub fn build_create_view(
    schema: &str,
    view: &str,
    definition: &str,
) -> Result<String, PluginError> {
    require_name(view, "the view name")?;
    Ok(format!(
        "CREATE VIEW {} AS {}",
        qualified(schema, view),
        check_definition(definition)?
    ))
}

pub fn build_replace_view(
    schema: &str,
    view: &str,
    definition: &str,
) -> Result<String, PluginError> {
    require_name(view, "the view name")?;
    Ok(format!(
        "CREATE OR REPLACE VIEW {} AS {}",
        qualified(schema, view),
        check_definition(definition)?
    ))
}

pub fn build_drop_view(schema: &str, view: &str) -> Result<String, PluginError> {
    require_name(view, "the view name")?;
    Ok(format!("DROP VIEW IF EXISTS {}", qualified(schema, view)))
}

/// SQLSTATE CockroachDB reports when `CREATE OR REPLACE VIEW` would change or
/// drop an existing column (`invalid_table_definition`).
pub const VIEW_REPLACE_INCOMPATIBLE: &str = "42P16";

#[cfg(test)]
#[path = "ddl_tests.rs"]
mod tests;
