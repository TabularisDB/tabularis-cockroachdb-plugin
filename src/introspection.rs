//! Catalog SQL builders and pure row shaping for the metadata handlers.
//! See `docs/architecture/02-introspection.md`.
//!
//! Everything here is free of I/O so it can be unit-tested. Numeric and
//! boolean-ish catalog columns are cast in SQL (`::INT8`, `::STRING`) so the
//! typed `tokio-postgres` decoders always see the types they expect.

use serde_json::{json, Value};

/// Schemas never shown in the sidebar. `defaultdb` and `postgres` are
/// databases, not schemas, and are never hidden.
pub const HIDDEN_SCHEMAS: [&str; 4] = [
    "crdb_internal",
    "information_schema",
    "pg_catalog",
    "pg_extension",
];

pub const DATABASES_SQL: &str = "SELECT database_name::STRING FROM [SHOW DATABASES] \
     WHERE database_name <> 'system' ORDER BY database_name";

pub const SCHEMAS_SQL: &str = "SELECT schema_name::STRING FROM information_schema.schemata \
     WHERE schema_name NOT IN ('crdb_internal', 'information_schema', 'pg_catalog', 'pg_extension') \
       AND schema_name NOT LIKE 'pg!_temp!_%' ESCAPE '!' \
     ORDER BY schema_name";

/// Table comments for a whole schema (`$1`). `pg_description` also holds the
/// comments of built-in functions, whose OIDs collide with table OIDs, so the
/// catalog (`classoid`) must be pinned.
pub const TABLE_COMMENTS_SQL: &str = "SELECT c.relname::STRING, d.description::STRING \
     FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     JOIN pg_catalog.pg_description d ON d.objoid = c.oid AND d.objsubid = 0 \
            AND d.classoid = 'pg_catalog.pg_class'::REGCLASS \
     WHERE n.nspname = $1";

/// Name of a table's primary key constraint (`$1` schema, `$2` table).
pub const PK_NAME_SQL: &str =
    "SELECT constraint_name::STRING FROM information_schema.table_constraints \
     WHERE constraint_type = 'PRIMARY KEY' AND table_schema = $1 AND table_name = $2";

pub const VIEW_DEFINITION_SQL: &str =
    "SELECT view_definition::STRING FROM information_schema.views \
     WHERE table_schema = $1 AND table_name = $2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelKind {
    Table,
    View,
    MaterializedView,
}

impl RelKind {
    /// `type` value in `SHOW TABLES`.
    pub fn show_type(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::View => "view",
            Self::MaterializedView => "materialized view",
        }
    }

    /// `table_type` value in `information_schema.tables` (fallback source).
    pub fn info_schema_type(self) -> &'static str {
        match self {
            Self::Table => "BASE TABLE",
            Self::View => "VIEW",
            Self::MaterializedView => "MATERIALIZED VIEW",
        }
    }
}

/// `SHOW ... FROM` statements cannot bind, so identifiers are quoted.
pub fn quote_ident(name: &str) -> String {
    crate::utils::identifiers::quote_identifier(name, '"')
}

pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

pub fn show_tables_sql(database: &str, schema: &str) -> String {
    format!(
        "SELECT table_name::STRING, type::STRING, estimated_row_count::INT8, locality::STRING \
         FROM [SHOW TABLES FROM {}.{}] WHERE type = $1 ORDER BY table_name",
        quote_ident(database),
        quote_ident(schema)
    )
}

pub const INFO_SCHEMA_TABLES_SQL: &str =
    "SELECT table_name::STRING FROM information_schema.tables \
     WHERE table_schema = $1 AND table_type = $2 ORDER BY table_name";

/// Which tables a column / foreign-key query covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableFilter {
    /// `$2` is one table name.
    One,
    /// `$2` is an array of table names.
    Any,
    /// Every table in the schema.
    All,
}

impl TableFilter {
    fn predicate(self, column: &str) -> String {
        match self {
            Self::One => format!("{column} = $2"),
            Self::Any => format!("{column} = ANY($2)"),
            Self::All => "TRUE".to_string(),
        }
    }
}

/// Column query. Result columns, in order:
/// 0 table_name, 1 name, 2 crdb_sql_type, 3 data_type, 4 udt_name,
/// 5 is_nullable, 6 default, 7 is_identity, 8 is_generated,
/// 9 generation_expression, 10 char length, 11 numeric precision,
/// 12 numeric scale, 13 comment, 14 is_pk, 15 udt_schema, 16 attgenerated,
/// 17 primary-key position.
///
/// The primary-key sub-select joins `key_column_usage` on **table name as
/// well as constraint name**: every primary key is called `<table>_pkey`, so
/// without the table predicate each table's key marks columns of every other
/// table with a same-named column.
pub fn columns_sql(filter: TableFilter) -> String {
    format!(
        "SELECT c.table_name::STRING, c.column_name::STRING, c.crdb_sql_type::STRING, \
                c.data_type::STRING, c.udt_name::STRING, c.is_nullable::STRING, \
                c.column_default::STRING, c.is_identity::STRING, c.is_generated::STRING, \
                c.generation_expression::STRING, c.character_maximum_length::INT8, \
                c.numeric_precision::INT8, c.numeric_scale::INT8, d.description::STRING, \
                (pk.column_name IS NOT NULL) AS is_pk, c.udt_schema::STRING, att.attgenerated::STRING, pk.ordinal_position \
         FROM information_schema.columns c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = c.table_schema \
         LEFT JOIN pg_catalog.pg_class cls ON cls.relname = c.table_name AND cls.relnamespace = n.oid \
         LEFT JOIN pg_catalog.pg_description d ON d.objoid = cls.oid AND d.objsubid = c.ordinal_position \
                AND d.classoid = 'pg_catalog.pg_class'::REGCLASS \
         LEFT JOIN pg_catalog.pg_attribute att ON att.attrelid = cls.oid AND att.attname = c.column_name \
         LEFT JOIN ( \
             SELECT kcu.table_name, kcu.column_name, kcu.ordinal_position::INT8 AS ordinal_position \
             FROM information_schema.table_constraints tc \
             JOIN information_schema.key_column_usage kcu \
               ON tc.constraint_name = kcu.constraint_name \
              AND tc.table_schema = kcu.table_schema \
              AND tc.table_name = kcu.table_name \
             WHERE tc.constraint_type = 'PRIMARY KEY' \
               AND tc.table_schema = $1 \
               AND {pk_filter} \
         ) pk ON pk.column_name = c.column_name AND pk.table_name = c.table_name \
         WHERE c.table_schema = $1 AND {col_filter} AND c.is_hidden = 'NO' \
         ORDER BY c.table_name, c.ordinal_position",
        pk_filter = filter.predicate("tc.table_name"),
        col_filter = filter.predicate("c.table_name"),
    )
}

/// Foreign-key query. Result columns, in order:
/// 0 table, 1 constraint, 2 ref_schema, 3 ref_table, 4 update action,
/// 5 delete action, 6 position, 7 column, 8 ref column.
///
/// `conkey` and `confkey` are unnested together so column `i` pairs with
/// referenced column `i` (two independent joins would produce a cross
/// product for composite keys).
pub fn foreign_keys_sql(filter: TableFilter) -> String {
    format!(
        "SELECT cl.relname::STRING, c.conname::STRING, ref_ns.nspname::STRING, ref_cl.relname::STRING, \
                c.confupdtype::STRING, c.confdeltype::STRING, k.ord::INT8, \
                a.attname::STRING, ra.attname::STRING \
         FROM pg_catalog.pg_constraint c \
         JOIN pg_catalog.pg_class cl ON cl.oid = c.conrelid \
         JOIN pg_catalog.pg_namespace ns ON ns.oid = cl.relnamespace \
         JOIN pg_catalog.pg_class ref_cl ON ref_cl.oid = c.confrelid \
         JOIN pg_catalog.pg_namespace ref_ns ON ref_ns.oid = ref_cl.relnamespace \
         CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(col, ref_col, ord) \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.col \
         JOIN pg_catalog.pg_attribute ra ON ra.attrelid = c.confrelid AND ra.attnum = k.ref_col \
         WHERE c.contype = 'f' AND ns.nspname = $1 AND {} \
         ORDER BY cl.relname, c.conname, k.ord",
        filter.predicate("cl.relname")
    )
}

pub fn fk_action(code: &str) -> &'static str {
    match code {
        "r" => "RESTRICT",
        "c" => "CASCADE",
        "n" => "SET NULL",
        "d" => "SET DEFAULT",
        _ => "NO ACTION",
    }
}

pub fn is_yes(s: &str) -> bool {
    s.eq_ignore_ascii_case("YES")
}

/// A defaulted value the server generates: `unique_rowid()`, a sequence, a
/// random UUID, or an identity column.
pub fn is_auto_increment(default: Option<&str>, is_identity: bool) -> bool {
    if is_identity {
        return true;
    }
    default.is_some_and(|d| {
        let d = d.trim_start();
        d.starts_with("unique_rowid(")
            || d.starts_with("nextval(")
            || d.starts_with("gen_random_uuid(")
    })
}

/// `DECIMAL(10,2)` -> `DECIMAL`, `VARCHAR(50)[]` -> `VARCHAR[]`. The length
/// and precision travel in their own fields; leaving them in the name makes
/// the host emit them twice.
pub fn base_type_name(sql_type: &str) -> String {
    match (sql_type.find('('), sql_type.rfind(')')) {
        (Some(open), Some(close)) if close > open => {
            format!("{}{}", &sql_type[..open], &sql_type[close + 1..])
        }
        _ => sql_type.to_string(),
    }
}

/// Raw row of the column query.
#[derive(Debug, Clone, Default)]
pub struct ColumnRow {
    pub table: String,
    pub name: String,
    pub sql_type: String,
    pub data_type: String,
    pub udt_name: String,
    pub nullable: String,
    pub default: Option<String>,
    pub is_identity: String,
    pub is_generated: String,
    pub generation_expression: Option<String>,
    pub char_len: Option<i64>,
    pub num_precision: Option<i64>,
    pub num_scale: Option<i64>,
    pub comment: Option<String>,
    pub is_pk: bool,
    pub udt_schema: Option<String>,
    pub attgenerated: Option<String>,
    pub pk_position: Option<i64>,
}

pub fn column_json(r: &ColumnRow) -> Value {
    let data_type = if r.data_type.eq_ignore_ascii_case("USER-DEFINED") {
        format!("ENUM({})", r.udt_name)
    } else {
        let base = base_type_name(&r.sql_type);
        let base_element = base.trim_end_matches("[]").to_ascii_uppercase();
        // Strip only modifiers represented elsewhere in the response. The
        // catalog's length/precision fields cannot describe, for example,
        // VECTOR dimensions, spatial subtype/SRID or timestamp precision.
        let has_structured_modifier = (base_element == "DECIMAL" && r.num_precision.is_some())
            || (r.char_len.is_some()
                && matches!(
                    base_element.as_str(),
                    "STRING"
                        | "VARCHAR"
                        | "CHAR"
                        | "CHARACTER"
                        | "CHARACTER VARYING"
                        | "BIT"
                        | "VARBIT"
                ));
        if has_structured_modifier {
            base
        } else {
            r.sql_type.clone()
        }
    };
    // Precision and scale are only modifiers on DECIMAL; integer and float
    // columns report their bit width there, which must not reach the DDL.
    let keep_precision = data_type.to_ascii_uppercase().starts_with("DECIMAL");
    let generated = is_yes(&r.is_generated) || r.is_generated.eq_ignore_ascii_case("ALWAYS");
    json!({
        "name": r.name,
        "data_type": data_type,
        "is_nullable": is_yes(&r.nullable),
        "default_value": r.default,
        "is_pk": r.is_pk,
        "is_auto_increment": is_auto_increment(r.default.as_deref(), is_yes(&r.is_identity)),
        "character_maximum_length": r.char_len,
        "numeric_precision": r.num_precision.filter(|_| keep_precision),
        "numeric_scale": r.num_scale.filter(|_| keep_precision),
        "comment": r.comment.as_deref().filter(|c| !c.is_empty()),
        "udt_schema": r.udt_schema.as_deref().filter(|_| r.data_type.eq_ignore_ascii_case("USER-DEFINED")),
        "generation_storage": match r.attgenerated.as_deref() {
            Some("s") => Some("STORED"),
            Some("v") => Some("VIRTUAL"),
            _ => None,
        },
        "pk_position": r.pk_position.filter(|_| r.is_pk),
        "is_generated": generated,
        "generation_expression": r.generation_expression.as_deref().filter(|g| !g.is_empty()),
    })
}

/// Raw row of the foreign-key query.
#[derive(Debug, Clone, Default)]
pub struct FkRow {
    pub table: String,
    pub name: String,
    pub ref_schema: String,
    pub ref_table: String,
    pub on_update: String,
    pub on_delete: String,
    pub position: i64,
    pub column: String,
    pub ref_column: String,
}

pub fn fk_json(r: &FkRow) -> Value {
    json!({
        "name": r.name,
        "column_name": r.column,
        "ref_schema": r.ref_schema,
        "ref_table": r.ref_table,
        "ref_column": r.ref_column,
        "on_update": fk_action(&r.on_update),
        "on_delete": fk_action(&r.on_delete),
        "seq_in_fk": r.position,
    })
}

// ---- Routines ------------------------------------------------------------

/// User-defined functions and procedures of one schema. `pg_proc` carries the
/// OID, which tells overloads apart; `information_schema.routines` only has a
/// `specific_name` suffix. Built-ins live in `pg_catalog`, never in a user schema.
pub const ROUTINES_SQL: &str = "\
    SELECT p.proname::STRING, p.prokind::STRING, \
           pg_get_function_identity_arguments(p.oid)::STRING, \
           pg_get_function_result(p.oid)::STRING \
    FROM pg_catalog.pg_proc p \
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
    WHERE n.nspname = $1 AND p.prokind IN ('f', 'p') \
    ORDER BY p.proname, p.oid";

/// OID and kind of one routine. `$3` is the identity arguments, or `NULL` to take
/// the first overload.
pub const ROUTINE_OID_SQL: &str = "\
    SELECT p.oid::INT8, p.prokind::STRING \
    FROM pg_catalog.pg_proc p \
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
    WHERE n.nspname = $1 AND p.proname = $2 AND p.prokind IN ('f', 'p') \
      AND ($3::STRING IS NULL OR pg_get_function_identity_arguments(p.oid) = $3) \
    ORDER BY p.oid LIMIT 1";

/// Parameters of one routine. CockroachDB names the routine's
/// `specific_name` `<name>_<oid>`.
pub const ROUTINE_PARAMS_SQL: &str = "\
    SELECT parameter_name::STRING, data_type::STRING, parameter_mode::STRING, \
           ordinal_position::INT8 \
    FROM information_schema.parameters \
    WHERE specific_schema = $1 AND specific_name = $2 \
    ORDER BY ordinal_position";

/// Cast targets for a selected routine, in call order. `format_type` handles
/// built-ins; user types (including array elements) are schema-qualified so
/// generated SQL doesn't rely on the editor's search path.
pub const ROUTINE_CALL_TYPES_SQL: &str = "\
    SELECT COALESCE(p.proargmodes[a.pos], 'i')::STRING, \
           CASE WHEN n.nspname = 'pg_catalog' THEN pg_catalog.format_type(t.oid, NULL) \
                WHEN e.oid IS NOT NULL THEN pg_catalog.quote_ident(en.nspname) || '.' || pg_catalog.quote_ident(e.typname) || '[]' \
                ELSE pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(t.typname) END::STRING \
    FROM pg_catalog.pg_proc p \
    CROSS JOIN LATERAL unnest(COALESCE(p.proallargtypes, p.proargtypes::OID[])) WITH ORDINALITY AS a(id, pos) \
    JOIN pg_catalog.pg_type t ON t.oid = a.id \
    JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
    LEFT JOIN pg_catalog.pg_type e ON e.oid = t.typelem \
    LEFT JOIN pg_catalog.pg_namespace en ON en.oid = e.typnamespace \
    WHERE p.oid = $1::INT8::OID ORDER BY a.pos";

pub fn routine_type(prokind: &str) -> &'static str {
    if prokind == "p" {
        "PROCEDURE"
    } else {
        "FUNCTION"
    }
}

pub fn routine_json(
    name: &str,
    prokind: &str,
    identity_args: &str,
    schema: &str,
    return_type: Option<&str>,
) -> Value {
    json!({
        "name": name,
        "routine_type": routine_type(prokind),
        "schema": schema,
        "identity_args": identity_args,
        "return_type": return_type.filter(|r| !r.is_empty() && *r != "void"),
    })
}

pub fn routine_param_json(name: Option<&str>, data_type: &str, mode: &str, position: i64) -> Value {
    let name = name
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("arg{position}"));
    json!({
        "name": name,
        "data_type": data_type,
        "mode": if mode.is_empty() { "IN" } else { mode },
        "ordinal_position": position,
    })
}

/// Argument list of a `CREATE FUNCTION|PROCEDURE name(args)` statement.
/// Quoted names and default expressions may contain parentheses of their own.
pub fn header_args(statement: &str) -> Option<&str> {
    use crate::sqlscan::{scan, Kind};
    let mut tokens = scan(statement).tokens.into_iter();
    let start = tokens.find(|t| t.kind == Kind::Open)?.end;
    let mut depth = 1;
    for token in tokens {
        match token.kind {
            Kind::Open => depth += 1,
            Kind::Close => {
                depth -= 1;
                if depth == 0 {
                    return Some(&statement[start..token.start]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Keep names, modes and exact types, but omit defaults, which are not part
/// of a routine reference. CockroachDB can resolve the result with regprocedure.
pub fn signature_args(header: &str) -> String {
    use crate::sqlscan::{scan, Kind};
    let (mut start, mut end, mut depth) = (0, None, 0usize);
    let mut args = Vec::new();
    for token in scan(header).tokens {
        match token.kind {
            Kind::Comma if depth == 0 => {
                args.push(header[start..end.take().unwrap_or(token.start)].trim());
                start = token.end;
            }
            Kind::Word(ref w) if depth == 0 && w == "DEFAULT" => {
                end.get_or_insert(token.start);
            }
            Kind::Open => depth += 1,
            Kind::Close => depth = depth.saturating_sub(1),
            Kind::Other => match &header[token.start..token.end] {
                "[" => depth += 1,
                "]" => depth = depth.saturating_sub(1),
                "=" if depth == 0 => {
                    end.get_or_insert(token.start);
                }
                _ => {}
            },
            _ => {}
        }
    }
    args.push(header[start..end.unwrap_or(header.len())].trim());
    args.join(", ")
}

/// `DROP FUNCTION|PROCEDURE schema.name(args)`. Never `CASCADE`: a routine other
/// objects depend on is reported by the server instead of taking them along.
pub fn drop_routine_sql(prokind: &str, schema: &str, name: &str, args: &str) -> String {
    let kind = if prokind == "p" {
        "PROCEDURE"
    } else {
        "FUNCTION"
    };
    format!("DROP {kind} {}({args})", qualified(schema, name))
}

/// One argument the user filled in for a routine call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallArg {
    pub mode: String,
    pub value: Option<String>,
    pub is_raw: bool,
}

/// SQL text for one argument. A raw value is only trusted when it is a number,
/// a boolean or `NULL`: the host marks numeric types raw, but a value typed into
/// that box must not be able to add statements.
pub fn call_arg_literal(arg: &CallArg) -> String {
    let Some(value) = arg.value.as_deref() else {
        return "NULL".to_string();
    };
    let trimmed = value.trim();
    if arg.is_raw {
        let is_number = !trimmed.is_empty()
            && trimmed.parse::<f64>().is_ok()
            && trimmed
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'));
        let lower = trimmed.to_ascii_lowercase();
        return match lower.as_str() {
            "" => "NULL".to_string(),
            "true" | "false" | "null" => lower,
            _ if is_number => trimmed.to_string(),
            _ => format!("'{}'", value.replace('\'', "''")),
        };
    }
    format!("'{}'", value.replace('\'', "''"))
}

/// A function omits OUT parameters, but CALL requires NULL placeholders for
/// them in signature order. INOUT parameters still take the caller's value.
pub fn call_routine_sql(prokind: &str, schema: &str, name: &str, args: &[CallArg]) -> String {
    let list = args
        .iter()
        .filter_map(|a| {
            if a.mode.eq_ignore_ascii_case("OUT") {
                (prokind == "p").then(|| "NULL".into())
            } else {
                Some(call_arg_literal(a))
            }
        })
        .collect::<Vec<_>>();
    render_routine_call(prokind, schema, name, &list)
}

/// Generate a typed call using catalog types and parameter modes rather than
/// trusting the UI to describe each SQL cast target or place OUT placeholders.
pub fn typed_routine_call_sql(
    prokind: &str,
    schema: &str,
    name: &str,
    args: &[CallArg],
    signature: &[(String, String)],
) -> Option<String> {
    let mut inputs = args
        .iter()
        .filter(|arg| !arg.mode.eq_ignore_ascii_case("OUT"));
    let mut list = Vec::new();
    for (mode, ty) in signature {
        if mode == "o" {
            if prokind == "p" {
                list.push("NULL".to_string());
            }
        } else {
            let literal = call_arg_literal(inputs.next()?);
            list.push(format!("CAST({literal} AS {ty})"));
        }
    }
    inputs
        .next()
        .is_none()
        .then(|| render_routine_call(prokind, schema, name, &list))
}

fn render_routine_call(prokind: &str, schema: &str, name: &str, arguments: &[String]) -> String {
    let list = arguments.join(", ");
    let target = qualified(schema, name);
    if prokind == "p" {
        format!("CALL {target}({list});")
    } else {
        format!("SELECT * FROM {target}({list});")
    }
}

/// Starting text for "new function" / "new procedure" in the host.
pub fn routine_template(prokind: &str, schema: &str) -> String {
    if prokind == "p" {
        format!(
            "CREATE OR REPLACE PROCEDURE {}.new_procedure(arg INT8)\nLANGUAGE SQL\nAS $$\n  SELECT arg;\n$$;\n",
            quote_ident(schema)
        )
    } else {
        format!(
            "CREATE OR REPLACE FUNCTION {}.new_function(arg INT8)\nRETURNS INT8\nLANGUAGE SQL\nAS $$\n  SELECT arg + 1;\n$$;\n",
            quote_ident(schema)
        )
    }
}

/// Raw row of `SHOW INDEXES`.
#[derive(Debug, Clone, Default)]
pub struct IndexRow {
    pub name: String,
    pub non_unique: bool,
    pub seq: i64,
    pub column: String,
    /// The expression for expression indexes (`(lower(email))`).
    pub definition: String,
    pub storing: bool,
    pub implicit: bool,
}

/// True when `index_name` is the primary key index. Prefer the constraint
/// name looked up from `information_schema`; fall back to the naming
/// convention (`<table>_pkey`, or `primary` on old clusters).
pub fn is_primary_index(index_name: &str, pk_constraint: Option<&str>) -> bool {
    match pk_constraint {
        Some(pk) => index_name == pk,
        None => index_name == "primary" || index_name.ends_with("_pkey"),
    }
}

/// Shape `SHOW INDEXES` rows the way the host expects: **one entry per key
/// column** (`name`, `column_name`, `seq_in_index`, `is_unique`, `is_primary`,
/// `is_expression`); the host groups them by `name`. A response with a
/// different shape fails to deserialize and blanks the whole table in the
/// sidebar, so do not nest columns into arrays here.
///
/// Skip `STORING` (covering) columns and columns CockroachDB marked as
/// implicit, including the generated key of a hash-sharded index.
pub fn index_entries(mut rows: Vec<IndexRow>, pk_constraint: Option<&str>) -> Vec<Value> {
    rows.sort_by(|a, b| a.name.cmp(&b.name).then(a.seq.cmp(&b.seq)));
    let mut position: std::collections::HashMap<String, i64> = Default::default();
    let mut out = Vec::new();
    for r in rows {
        if r.implicit || r.storing {
            continue;
        }
        // SHOW INDEXES returns a bare column's exact name in `definition`,
        // even when the identifier needs quoting in SQL. Expression keys
        // instead have a parenthesized definition unlike their column name.
        let is_expression = r.definition != r.column
            && r.definition.starts_with('(')
            && r.definition.ends_with(')');
        let column_name = if is_expression {
            r.definition.clone()
        } else {
            r.column.clone()
        };
        // Renumber so that skipped columns leave no gaps.
        let seq = position.entry(r.name.clone()).or_insert(0);
        *seq += 1;
        out.push(json!({
            "name": r.name,
            "column_name": column_name,
            "is_unique": !r.non_unique,
            "is_primary": is_primary_index(&r.name, pk_constraint),
            "seq_in_index": *seq,
            "is_expression": is_expression,
        }));
    }
    out
}

#[cfg(test)]
#[path = "introspection_tests.rs"]
mod tests;
