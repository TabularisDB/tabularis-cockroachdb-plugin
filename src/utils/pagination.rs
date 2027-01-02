//! Pagination: turn a statement plus a host `limit` / `page` into the SQL for
//! that page.
//!
//! The statement is read with `sqlscan`, so a comment, a string literal or a
//! quoted identifier is never mistaken for a `LIMIT` and never swallows the
//! clause that is appended:
//!
//! - a trailing `-- note` would comment out an appended `LIMIT`, so page 2
//!   would repeat page 1;
//! - a trailing `/* note */` after the user's own `LIMIT` would hide it, so a
//!   second `LIMIT` was appended and the server rejected the SQL.
//!
//! Trailing comments and semicolons are cut before the clause is added.
//!
//! Two forms are tried, in order:
//!
//! 1. Append `LIMIT n+1 OFFSET m` to the statement itself, after removing its
//!    own trailing `LIMIT` / `OFFSET` (a user `LIMIT` still caps the total
//!    across pages). `ORDER BY` stays in place, so table-qualified columns
//!    stay valid. The extra row tells the host there is another page.
//! 2. When the statement has a limit-like clause this module cannot read
//!    (`LIMIT $1`, `FETCH FIRST ... ROWS ONLY`, `OFFSET n ROWS`),
//!    wrap it: `SELECT * FROM (<statement>) AS t LIMIT n+1 OFFSET m`. Without
//!    this, page 2 of such a query would repeat page 1.
//!
//! `None` means the statement cannot be rewritten safely (for example, a
//! data-modifying CTE that needs to stay at the top level); the caller then
//! caps the rows on its own side instead of changing the SQL. A snapshot
//! read (`AS OF SYSTEM TIME`) is never wrapped, since the outer query would
//! read at a different time, so its trailing `LIMIT ALL` / `LIMIT (n)` is
//! read in place; a snapshot limit this module cannot read is an error on
//! later pages instead of a silent repeat of page 1.
//! An out-of-range offset is an error. Falling back to a client-side cap
//! would return the first page instead of the requested one.

use crate::sqlscan::{scan, Kind, Token};

type PageSql = Result<Option<String>, &'static str>;

const OFFSET_OUT_OF_RANGE: &str =
    "Pagination OFFSET exceeds CockroachDB's maximum of 9223372036854775807";

/// CockroachDB evaluates OFFSET as a signed 64-bit integer. The host
/// numbers pages from one, with zero treated as the first page.
fn page_offset(page: u32, page_size: u32) -> Result<i64, &'static str> {
    i64::from(page.saturating_sub(1))
        .checked_mul(i64::from(page_size))
        .ok_or(OFFSET_OUT_OF_RANGE)
}

/// The code tokens of a statement (comments dropped) and how many of them
/// remain once trailing semicolons are removed. `None` if the text is not
/// completely tokenized, or holds more than one statement.
fn code_tokens(query: &str) -> Option<(Vec<Token>, usize, usize)> {
    let scanned = scan(query);
    if !scanned.complete {
        return None;
    }
    let mut code: Vec<Token> = scanned
        .tokens
        .into_iter()
        .filter(|t| t.kind != Kind::Comment)
        .collect();
    let leading = code.iter().take_while(|t| t.kind == Kind::Semi).count();
    let start = if leading > 0 {
        let start = code[leading - 1].end;
        code.drain(..leading);
        start
    } else {
        0
    };
    let mut end = code.len();
    while end > 0 && code[end - 1].kind == Kind::Semi {
        end -= 1;
    }
    if code[..end].iter().any(|t| t.kind == Kind::Semi) {
        return None;
    }
    Some((code, start, end))
}

fn digits(kind: &Kind) -> Option<&str> {
    match kind {
        Kind::Word(w) if !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()) => Some(w),
        _ => None,
    }
}

/// A `LIMIT` / `OFFSET` / `FETCH` keyword at the top level of the tokens.
fn has_top_level_limit_keyword(tokens: &[Token]) -> bool {
    let mut depth = 0usize;
    tokens.iter().any(|t| match &t.kind {
        Kind::Open => {
            depth += 1;
            false
        }
        Kind::Close => {
            depth = depth.saturating_sub(1);
            false
        }
        Kind::Word(w) => depth == 0 && matches!(w.as_str(), "LIMIT" | "OFFSET" | "FETCH"),
        _ => false,
    })
}

/// Bounds in a leading parenthesized SELECT can also be bounds of the whole
/// statement, except when that SELECT is an operand of a set operation.
fn starts_with_parenthesized_select(tokens: &[Token]) -> bool {
    if !tokens.first().is_some_and(|t| t.kind == Kind::Open) {
        return false;
    }
    let mut depth = 1;
    for (i, token) in tokens.iter().enumerate().skip(1) {
        match token.kind {
            Kind::Open => depth += 1,
            Kind::Close => {
                depth -= 1;
                if depth == 0 {
                    return !matches!(tokens.get(i + 1).map(|t| &t.kind),
                        Some(Kind::Word(w)) if matches!(w.as_str(), "UNION" | "INTERSECT" | "EXCEPT"));
                }
            }
            _ => {}
        }
    }
    true
}

/// Form 1: the statement with its own trailing `LIMIT n` / `OFFSET n`
/// replaced by this page's clause.
pub fn build_paginated_query(query: &str, page_size: u32, page: u32) -> PageSql {
    let Some((code, start, mut cut)) = code_tokens(query) else {
        return Ok(None);
    };
    // The main SELECT may also be grouped after a WITH clause. Its bounds
    // belong to the inner query, so apply the page outside the statement.
    if starts_with_parenthesized_select(&code[..cut])
        || (matches!(code.first().map(|t| &t.kind), Some(Kind::Word(w)) if w == "WITH")
            && crate::sqlkind::with_parenthesized_main(query))
    {
        return Ok(None);
    }

    // Trailing `LIMIT n` / `LIMIT ALL` / `LIMIT (n)` and `OFFSET n`, in
    // either order, each at most once. `LIMIT ALL` caps nothing, but reading
    // it here keeps historical reads (`AS OF SYSTEM TIME`) in place: wrapping
    // them would lose the snapshot, so they used to repeat page 1 (#267).
    let (mut user_limit, mut limit_seen, mut user_offset) = (None, false, None);
    while cut >= 2 {
        // `LIMIT (n)` / `OFFSET (n)`: four tokens.
        let parenthesized =
            cut >= 4 && code[cut - 3].kind == Kind::Open && code[cut - 1].kind == Kind::Close;
        let (keyword_at, width) = if parenthesized {
            (cut - 4, 4)
        } else {
            (cut - 2, 2)
        };
        let Kind::Word(keyword) = &code[keyword_at].kind else {
            break;
        };
        let value = &code[cut - 1 - usize::from(parenthesized)].kind;
        match (keyword.as_str(), value) {
            ("LIMIT", Kind::Word(all)) if all == "ALL" && !limit_seen && !parenthesized => {
                limit_seen = true;
            }
            ("LIMIT", _) if !limit_seen => {
                let Some(number) = digits(value) else { break };
                let Ok(limit) = number.parse::<u32>() else {
                    return Ok(None);
                };
                user_limit = Some(i64::from(limit));
                limit_seen = true;
            }
            ("OFFSET", _) if user_offset.is_none() => {
                let Some(number) = digits(value) else { break };
                user_offset = Some(number.parse::<i64>().map_err(|_| OFFSET_OUT_OF_RANGE)?);
            }
            _ => break,
        }
        cut -= width;
    }

    // Anything limit-like left at the top level is a form we cannot read.
    if cut == 0 || has_top_level_limit_keyword(&code[..cut]) {
        return Ok(None);
    }
    let base = query[start..code[cut - 1].end].trim_start();

    let skipped = page_offset(page, page_size)?;
    let offset = skipped
        .checked_add(user_offset.unwrap_or(0))
        .ok_or(OFFSET_OUT_OF_RANGE)?;
    let mut fetch_count = i64::from(page_size) + 1;
    if let Some(limit) = user_limit {
        fetch_count = fetch_count.min((limit - skipped).max(0));
    }
    Ok(Some(format!("{base} LIMIT {fetch_count} OFFSET {offset}")))
}

/// Whether the statement reads at a snapshot (`AS OF SYSTEM TIME ...`).
fn has_snapshot(tokens: &[Token]) -> bool {
    tokens.windows(4).any(|tokens| {
        tokens
            .iter()
            .zip(["AS", "OF", "SYSTEM", "TIME"])
            .all(|(t, word)| matches!(&t.kind, Kind::Word(w) if w == word))
    })
}

/// Strip trailing comments and semicolons before embedding a single statement.
pub(crate) fn subquery_body(query: &str) -> Option<&str> {
    let (code, start, end) = code_tokens(query)?;
    // CockroachDB only accepts data-modifying CTEs at the top level.
    if end == 0 || crate::sqlkind::with_ctes_require_top_level(query) {
        return None;
    }
    // AS OF SYSTEM TIME would also have to be repeated on the outer query.
    if has_snapshot(&code) {
        return None;
    }
    Some(query[start..code[end - 1].end].trim_start())
}

/// Form 2: the whole statement as a subquery. The statement goes on its own
/// lines, so a comment inside it cannot reach the clause that follows.
pub fn wrap_paginated_query(query: &str, page_size: u32, page: u32) -> PageSql {
    let Some(inner) = subquery_body(query) else {
        return Ok(None);
    };
    let offset = page_offset(page, page_size)?;
    Ok(Some(format!(
        "SELECT * FROM (\n{inner}\n) AS tabularis_page LIMIT {} OFFSET {offset}",
        i64::from(page_size) + 1
    )))
}

const SNAPSHOT_PAGE_UNSUPPORTED: &str = "Pagination is not supported for this AS OF SYSTEM TIME \
    query; remove its LIMIT clause or paginate in the SQL itself";

/// The SQL for one page, trying [`build_paginated_query`] and then
/// [`wrap_paginated_query`]. `None` when the statement cannot be rewritten,
/// except that a later page of a snapshot read whose limit cannot be read
/// is an error: the client-side cap would silently return page 1 (#267).
pub fn paginate_query(query: &str, page_size: u32, page: u32) -> PageSql {
    match build_paginated_query(query, page_size, page)? {
        Some(sql) => Ok(Some(sql)),
        None => match wrap_paginated_query(query, page_size, page)? {
            Some(sql) => Ok(Some(sql)),
            None if page > 1
                && code_tokens(query).is_some_and(|(code, _, _)| has_snapshot(&code)) =>
            {
                Err(SNAPSHOT_PAGE_UNSUPPORTED)
            }
            None => Ok(None),
        },
    }
}

#[cfg(test)]
#[path = "pagination_tests.rs"]
mod tests;
