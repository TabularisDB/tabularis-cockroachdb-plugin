//! Parser for CockroachDB's text `EXPLAIN` output (`docs/architecture/06-explain.md`).
//!
//! Pure: it takes the `info` column lines and returns the plan shape the host
//! renders. `EXPLAIN (FORMAT JSON)` does not exist on CockroachDB, so the
//! indented text tree is the only source.

use serde_json::{json, Map, Value};

/// One plan node, in the host's field names.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PlanNode {
    pub node_type: String,
    pub relation: Option<String>,
    pub plan_rows: Option<u64>,
    pub actual_rows: Option<u64>,
    pub actual_time_ms: Option<f64>,
    pub filter: Option<String>,
    pub index_condition: Option<String>,
    pub join_type: Option<String>,
    pub hash_condition: Option<String>,
    pub extra: Map<String, Value>,
    pub children: Vec<PlanNode>,
}

impl PlanNode {
    /// `counter` numbers nodes in pre-order (`node_0`, `node_1`, ...). The host
    /// keys its graph and statistics on this id, so every node needs a unique one.
    fn to_value(&self, counter: &mut usize) -> Value {
        let id = format!("node_{counter}");
        *counter += 1;
        let children: Vec<Value> = self.children.iter().map(|c| c.to_value(counter)).collect();
        json!({
            "id": id,
            "node_type": self.node_type,
            "relation": self.relation,
            // CockroachDB prints no costs in EXPLAIN.
            "startup_cost": null,
            "total_cost": null,
            "plan_rows": self.plan_rows,
            "actual_rows": self.actual_rows,
            "actual_time_ms": self.actual_time_ms,
            "actual_loops": null,
            "buffers_hit": null,
            "buffers_read": null,
            "filter": self.filter,
            "index_condition": self.index_condition,
            "join_type": self.join_type,
            "hash_condition": self.hash_condition,
            "extra": Value::Object(self.extra.clone()),
            "children": children,
        })
    }

    fn has_analyze_data(&self) -> bool {
        self.actual_rows.is_some() || self.children.iter().any(PlanNode::has_analyze_data)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedPlan {
    pub root: PlanNode,
    pub planning_time_ms: Option<f64>,
    pub execution_time_ms: Option<f64>,
}

impl ParsedPlan {
    /// `raw_output` is the server's text, shown on the host's Raw Output tab.
    pub fn to_value(&self, query: &str, raw_output: &str) -> Value {
        json!({
            "root": self.root.to_value(&mut 0),
            "raw_output": raw_output,
            "planning_time_ms": self.planning_time_ms,
            "execution_time_ms": self.execution_time_ms,
            "original_query": query,
            "driver": "cockroachdb",
            "has_analyze_data": self.root.has_analyze_data() || self.execution_time_ms.is_some(),
        })
    }
}

const TREE_CHARS: &[char] = &[' ', '│', '├', '└', '─', '\t'];

/// Character offset of the `•` that starts a node, if the line has one.
fn bullet_offset(line: &str) -> Option<usize> {
    let prefix = line.trim_start_matches(TREE_CHARS);
    prefix
        .starts_with('•')
        .then(|| line[..line.len() - prefix.len()].chars().count())
}

/// Split `key: value` on the first colon followed by a space (or ending the line).
fn split_attr(text: &str) -> (String, String) {
    let bytes = text.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b':' && (i + 1 == bytes.len() || bytes[i + 1] == b' ') {
            return (
                text[..i].trim().to_string(),
                text[i + 1..].trim().to_string(),
            );
        }
    }
    (text.trim().to_string(), String::new())
}

/// `412µs`, `412us`, `2ms`, `1.5s`, `1m2s`, `1h2m3s` to milliseconds.
pub fn parse_duration_ms(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut total = 0.0;
    let mut rest = text;
    while !rest.is_empty() {
        let num_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if num_len == 0 {
            return None;
        }
        let value: f64 = rest[..num_len].parse().ok()?;
        rest = &rest[num_len..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let factor = match &rest[..unit_len] {
            "ns" => 1e-6,
            "µs" | "μs" | "us" => 1e-3,
            "ms" => 1.0,
            "s" => 1e3,
            "m" => 60e3,
            "h" => 3600e3,
            _ => return None,
        };
        total += value * factor;
        rest = &rest[unit_len..];
    }
    Some(total)
}

/// `1,000 (50% of the table; ...)` to `1000`. Only the leading number counts.
fn parse_count(text: &str) -> Option<u64> {
    let first = text.split_whitespace().next()?;
    let digits: String = first
        .trim_start_matches('~')
        .chars()
        .filter(|c| *c != ',')
        .collect();
    digits.parse::<u64>().ok().or_else(|| {
        digits
            .parse::<f64>()
            .ok()
            .map(|f| f.max(0.0).round() as u64)
    })
}

fn append(slot: &mut Option<String>, value: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&value);
        }
        None => *slot = Some(value),
    }
}

fn apply_attr(node: &mut PlanNode, key: &str, value: String) {
    match key {
        "estimated row count" => match parse_count(&value) {
            Some(n) => node.plan_rows = Some(n),
            None => {
                node.extra.insert(key.into(), Value::String(value));
            }
        },
        "actual row count" => match parse_count(&value) {
            Some(n) => node.actual_rows = Some(n),
            None => {
                node.extra.insert(key.into(), Value::String(value));
            }
        },
        "execution time" => match parse_duration_ms(&value) {
            Some(ms) => node.actual_time_ms = Some(ms),
            None => {
                node.extra.insert(key.into(), Value::String(value));
            }
        },
        "table" => {
            // CockroachDB prints `table@index`, but identifiers may contain `@`
            // too. With more than one `@` the boundary is ambiguous, so keep the
            // attribute whole instead of inventing a relation and an index.
            let (table, index) = match value.split_once('@') {
                Some((t, i)) if !i.contains('@') => (t.to_string(), Some(i.to_string())),
                _ => (value, None),
            };
            node.relation = Some(table);
            if let Some(i) = index {
                node.extra.insert("index".into(), Value::String(i));
            }
        }
        "filter" => node.filter = Some(value),
        "spans" | "constraint" => append(&mut node.index_condition, value),
        "equality" => append(&mut node.hash_condition, value),
        "type" if node.node_type.contains("join") => node.join_type = Some(value),
        _ if value.is_empty() => {
            node.extra.insert(key.into(), Value::Bool(true));
        }
        _ => {
            node.extra.insert(key.into(), Value::String(value));
        }
    }
}

struct Arena {
    node: PlanNode,
    parent: Option<usize>,
}

fn assemble(arena: &mut [Option<PlanNode>], parents: &[Option<usize>], idx: usize) -> PlanNode {
    let mut node = arena[idx].take().unwrap_or_default();
    // Children are numbered after their parent, so a forward scan finds them in order.
    for child in (idx + 1)..arena.len() {
        if parents[child] == Some(idx) {
            node.children.push(assemble(arena, parents, child));
        }
    }
    node
}

/// Parse the lines of an `EXPLAIN` / `EXPLAIN ANALYZE` result.
/// `Err` carries a message without the query; the caller adds it.
pub fn parse_plan(lines: &[String]) -> Result<ParsedPlan, String> {
    let mut header = Map::new();
    let mut planning = None;
    let mut execution = None;
    let mut nodes: Vec<Arena> = Vec::new();
    // Indices into `nodes`, with their bullet offsets: the path to the current node.
    let mut stack: Vec<(usize, usize)> = Vec::new();

    // A multi-line row is split so every line is handled alone.
    for line in lines.iter().flat_map(|l| l.split('\n')) {
        let line = line.trim_end();
        if let Some(offset) = bullet_offset(line) {
            let op: String = line
                .chars()
                .skip(offset + 1)
                .collect::<String>()
                .trim()
                .to_string();
            while stack.last().is_some_and(|(_, o)| *o >= offset) {
                stack.pop();
            }
            let parent = stack.last().map(|(i, _)| *i);
            nodes.push(Arena {
                node: PlanNode {
                    node_type: op,
                    ..PlanNode::default()
                },
                parent,
            });
            stack.push((nodes.len() - 1, offset));
            continue;
        }
        let text = line.trim_start_matches(TREE_CHARS);
        if text.is_empty() {
            continue;
        }
        let (key, value) = split_attr(text);
        match nodes.last_mut() {
            Some(last) => apply_attr(&mut last.node, &key, value),
            None => match key.as_str() {
                "planning time" => planning = parse_duration_ms(&value),
                "execution time" => execution = parse_duration_ms(&value),
                _ if value.is_empty() => {
                    header.insert(key, Value::Bool(true));
                }
                _ => {
                    header.insert(key, Value::String(value));
                }
            },
        }
    }

    if nodes.is_empty() {
        return Err("the server returned no plan nodes".to_string());
    }

    let parents: Vec<Option<usize>> = nodes.iter().map(|n| n.parent).collect();
    let mut arena: Vec<Option<PlanNode>> = nodes.into_iter().map(|n| Some(n.node)).collect();
    let mut tops: Vec<PlanNode> = Vec::new();
    for i in 0..arena.len() {
        if parents[i].is_none() {
            tops.push(assemble(&mut arena, &parents, i));
        }
    }

    let mut root = if tops.len() == 1 {
        tops.remove(0)
    } else {
        // Subqueries and post-queries are separate trees: keep them all.
        PlanNode {
            node_type: "root".into(),
            children: tops,
            ..PlanNode::default()
        }
    };
    for (k, v) in header {
        root.extra.entry(k).or_insert(v);
    }

    Ok(ParsedPlan {
        root,
        planning_time_ms: planning,
        execution_time_ms: execution,
    })
}

#[cfg(test)]
#[path = "explain_tests.rs"]
mod tests;
