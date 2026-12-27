//! `EXPLAIN`: render a plan as indented text lines, PostgreSQL style, each
//! node with its estimated row count `(rows=N)`.
//!
//! The estimates come from `ANALYZE` statistics (`stats`); a table never
//! analyzed is assumed to hold `DEFAULT_ROWS` rows and every condition gets
//! PostgreSQL's default selectivity. The planner does not use the estimates
//! yet (its choice of access path is rule-based); they are shown so they can
//! be checked against reality before a cost model relies on them.

use std::collections::HashMap;

use super::ast::{BinOp, JoinKind};
use super::catalog::TableDef;
use super::plan::*;
use super::stats::{Estimator, TableStats, DEFAULT_NUM_DISTINCT, DEFAULT_ROWS};
use super::value::Value;

/// Statistics of the tables in the plan, by table name.
pub type Stats = HashMap<String, TableStats>;

pub fn render(p: &Plan, stats: &Stats) -> Vec<String> {
    let mut out = Vec::new();
    match &p.kind {
        PlanKind::Select(s) => select(s, stats, &mut out),
        PlanKind::Insert(i) => {
            out.push(format!(
                "Insert on {} ({} row(s))",
                i.table.name,
                i.rows.len()
            ));
            if i.on_conflict_do_nothing {
                out.push("  Conflict Resolution: NOTHING".into());
            }
        }
        PlanKind::Update(u) => {
            out.push(format!("Update on {}", u.table.name));
            let conds: Vec<BExpr> = u.filter.iter().cloned().collect();
            let rows = scan_rows(
                &estimator(stats, [&u.table]),
                stats,
                &u.table,
                0,
                &u.access,
                &conds,
            );
            scan_line(
                &u.table.name,
                &u.table,
                &u.access,
                &conds,
                rows,
                1,
                &[],
                &mut out,
            );
        }
        PlanKind::Delete(d) => {
            out.push(format!("Delete on {}", d.table.name));
            let conds: Vec<BExpr> = d.filter.iter().cloned().collect();
            let rows = scan_rows(
                &estimator(stats, [&d.table]),
                stats,
                &d.table,
                0,
                &d.access,
                &conds,
            );
            scan_line(
                &d.table.name,
                &d.table,
                &d.access,
                &conds,
                rows,
                1,
                &[],
                &mut out,
            );
        }
        PlanKind::CreateTable { def, .. } => out.push(format!("Create Table {}", def.name)),
        PlanKind::CreateIndex { name, table, .. } => {
            out.push(format!("Create Index {name} on {table}"))
        }
        PlanKind::DropTable { name, .. } => out.push(format!("Drop Table {name}")),
        PlanKind::Explain(lines) => out.extend(lines.iter().cloned()),
    }
    out
}

// ---------------------------------------------------------------- estimates

/// Column statistics for every position of the combined row of `tables`.
fn estimator<'a, 'b>(
    stats: &'a Stats,
    tables: impl IntoIterator<Item = &'b TableDef>,
) -> Estimator<'a> {
    let mut columns = Vec::new();
    for t in tables {
        let s = stats.get(&t.name);
        for i in 0..t.columns.len() {
            columns.push(s.map(|s| &s.columns[i]));
        }
    }
    Estimator { columns }
}

fn table_rows(stats: &Stats, t: &TableDef) -> f64 {
    stats.get(&t.name).map_or(DEFAULT_ROWS, |s| s.rows as f64)
}

/// The access path's conditions as expressions over the combined row: an
/// index scan on `a = 5 AND b >= 2` filters exactly like that WHERE clause.
fn access_conds(t: &TableDef, offset: usize, access: &Access) -> Vec<BExpr> {
    let Access::Key {
        index,
        eq,
        lower,
        upper,
    } = access
    else {
        return Vec::new();
    };
    let cols = match index {
        None => &t.pk,
        Some(i) => &t.indexes[*i].columns,
    };
    let col = |c: usize| Box::new(BExpr::Col(offset + c));
    let mut out: Vec<BExpr> = eq
        .iter()
        .zip(cols)
        .map(|(e, &c)| BExpr::Bin(BinOp::Eq, col(c), Box::new(e.clone())))
        .collect();
    if let Some(&c) = cols.get(eq.len()) {
        if let Some((inc, e)) = lower {
            let op = if *inc { BinOp::GtEq } else { BinOp::Gt };
            out.push(BExpr::Bin(op, col(c), Box::new(e.clone())));
        }
        if let Some((inc, e)) = upper {
            let op = if *inc { BinOp::LtEq } else { BinOp::Lt };
            out.push(BExpr::Bin(op, col(c), Box::new(e.clone())));
        }
    }
    out
}

/// Equality on every column of the primary key or of a unique index: at
/// most one row, whatever the statistics say.
fn unique_lookup(t: &TableDef, access: &Access) -> bool {
    match access {
        Access::Key {
            index: None, eq, ..
        } => !t.pk.is_empty() && eq.len() == t.pk.len(),
        Access::Key {
            index: Some(i), eq, ..
        } => t.indexes[*i].unique && eq.len() == t.indexes[*i].columns.len(),
        Access::FullScan => false,
    }
}

/// Rows one scan of `t` returns: in a join, per row of the outer side.
fn scan_rows(
    e: &Estimator,
    stats: &Stats,
    t: &TableDef,
    offset: usize,
    access: &Access,
    conds: &[BExpr],
) -> f64 {
    let mut all = access_conds(t, offset, access);
    // The planner keeps a condition it turned into the access path among
    // the filters too (the executor checks it again, harmlessly). Counted
    // twice it would square the selectivity: `ON a.id = b.a_id` as 1/1000
    // twice is a million times too few rows.
    let used = all.clone();
    all.extend(
        conds
            .iter()
            .filter(|c| !used.iter().any(|u| same_condition(u, c)))
            .cloned(),
    );
    let refs: Vec<&BExpr> = all.iter().collect();
    let rows = table_rows(stats, t) * e.conjuncts(&refs);
    if unique_lookup(t, access) {
        rows.min(1.0)
    } else {
        rows
    }
}

/// `a op b` and `b flip(op) a` are one condition.
fn same_condition(x: &BExpr, y: &BExpr) -> bool {
    if x == y {
        return true;
    }
    match (x, y) {
        (BExpr::Bin(o1, l1, r1), BExpr::Bin(o2, l2, r2)) if o1.is_comparison() => {
            o1.flip() == *o2 && l1 == r2 && r1 == l2
        }
        _ => false,
    }
}

/// Groups of a GROUP BY: the product of the distinct counts of the grouped
/// columns (independence again), never more than the input rows.
fn group_rows(e: &Estimator, group_by: &[BExpr], input: f64) -> f64 {
    if group_by.is_empty() {
        return 1.0;
    }
    let groups: f64 = group_by
        .iter()
        .map(|g| match g {
            BExpr::Col(i) => match e.columns.get(*i).copied().flatten() {
                // NULL is a group of its own.
                Some(c) => c.ndv.max(1.0) + if c.null_frac > 0.0 { 1.0 } else { 0.0 },
                None => DEFAULT_NUM_DISTINCT,
            },
            _ => DEFAULT_NUM_DISTINCT,
        })
        .product();
    groups.min(input)
}

/// PostgreSQL's `clamp_row_est`: a whole number, at least 1 (an estimate of
/// 0 would make every plan above it look free).
fn shown(rows: f64) -> String {
    format!("  (rows={})", rows.round().max(1.0) as u64)
}

fn const_int(e: &Option<BExpr>) -> Option<f64> {
    match e {
        Some(BExpr::Const(Value::Int(n))) => Some((*n).max(0) as f64),
        _ => None,
    }
}

// ------------------------------------------------------------------ select

fn select(s: &SelectPlan, stats: &Stats, out: &mut Vec<String>) {
    let names: Vec<String> = s
        .sources
        .iter()
        .flat_map(|src| {
            src.table
                .columns
                .iter()
                .map(move |c| format!("{}.{}", src.alias, c.name))
        })
        .collect();

    // Estimates, bottom-up: per_loop[k] = rows of one scan of sources[k];
    // joined[k] = rows of sources[..=k] joined.
    let e = estimator(stats, s.sources.iter().map(|src| &src.table));
    let mut per_loop = Vec::new();
    let mut joined: Vec<f64> = Vec::new();
    for src in &s.sources {
        let mut conds = src.on.clone();
        conds.extend(src.filters.iter().cloned());
        let r = scan_rows(&e, stats, &src.table, src.offset, &src.access, &conds);
        let total = match joined.last() {
            None => r,
            Some(&outer) => match src.kind {
                JoinKind::Inner => outer * r,
                // Every outer row comes out at least once.
                JoinKind::Left => (outer * r).max(outer),
            },
        };
        per_loop.push(r);
        joined.push(total);
    }
    let input = joined.last().copied().unwrap_or(1.0);
    let agg_rows = s.agg.as_ref().map(|a| group_rows(&e, &a.group_by, input));
    let sorted = agg_rows.unwrap_or(input);
    let limited = if s.limit.is_some() || s.offset.is_some() {
        let offset = const_int(&s.offset).unwrap_or(0.0);
        let after_offset = (sorted - offset).max(0.0);
        match (&s.limit, const_int(&s.limit)) {
            (None, _) => after_offset,
            (Some(_), Some(n)) => n.min(after_offset),
            // `LIMIT $1`: PostgreSQL assumes 10% of the rows.
            (Some(_), None) => after_offset * 0.1,
        }
    } else {
        sorted
    };

    let mut depth = 0;
    let line = |out: &mut Vec<String>, depth: &mut usize, text: String| {
        out.push(format!("{}{text}", pad(*depth)));
        *depth += 1;
    };
    if s.limit.is_some() || s.offset.is_some() {
        line(out, &mut depth, format!("Limit{}", shown(limited)));
    }
    if s.sort_needed {
        // In a grouped query the sort runs on the aggregated row: the group
        // columns, then one column per aggregate (see `Binder::bind`).
        let sort_names: Vec<String> = match &s.agg {
            None => names.clone(),
            Some(a) => a
                .group_by
                .iter()
                .map(|g| expr(g, &names))
                .chain(a.aggs.iter().map(|g| {
                    let f = format!("{:?}", g.func).to_lowercase();
                    match &g.arg {
                        None => "count(*)".to_string(),
                        Some(x) => format!("{f}({})", expr(x, &names)),
                    }
                }))
                .collect(),
        };
        let keys: Vec<String> = s
            .order
            .iter()
            .map(|(k, desc)| {
                let base = match k {
                    SortKey::Output(i) => s.columns[*i].name.clone(),
                    SortKey::Expr(e) => expr(e, &sort_names),
                };
                if *desc {
                    format!("{base} DESC")
                } else {
                    base
                }
            })
            .collect();
        line(
            out,
            &mut depth,
            format!("Sort  (key: {}){}", keys.join(", "), shown(sorted)),
        );
    }
    if let Some(agg) = &s.agg {
        let kind = if agg.group_by.is_empty() {
            "Aggregate"
        } else {
            "HashAggregate"
        };
        let mut t = kind.to_string();
        if !agg.group_by.is_empty() {
            let g: Vec<String> = agg.group_by.iter().map(|e| expr(e, &names)).collect();
            t += &format!("  (group: {})", g.join(", "));
        }
        t += &shown(agg_rows.unwrap_or(1.0));
        line(out, &mut depth, t);
    }
    if s.sources.is_empty() {
        line(out, &mut depth, format!("Result{}", shown(1.0)));
        return;
    }
    let est = Est {
        per_loop: &per_loop,
        joined: &joined,
    };
    sources(s, s.sources.len() - 1, depth, &names, &est, out);
}

struct Est<'a> {
    per_loop: &'a [f64],
    joined: &'a [f64],
}

/// Left-deep join tree: Nested Loop(sources[..k], sources[k]).
fn sources(
    s: &SelectPlan,
    k: usize,
    depth: usize,
    names: &[String],
    est: &Est,
    out: &mut Vec<String>,
) {
    let src = &s.sources[k];
    if k > 0 {
        let kind = match src.kind {
            JoinKind::Inner => "Nested Loop",
            JoinKind::Left => "Nested Loop Left Join",
        };
        out.push(format!("{}{kind}{}", pad(depth), shown(est.joined[k])));
        sources(s, k - 1, depth + 1, names, est, out);
    }
    let d = if k > 0 { depth + 1 } else { depth };
    let mut conds = src.on.clone();
    conds.extend(src.filters.iter().cloned());
    scan_line(
        &src.alias,
        &src.table,
        &src.access,
        &conds,
        est.per_loop[k],
        d,
        names,
        out,
    );
}

fn pad(depth: usize) -> String {
    if depth == 0 {
        String::new()
    } else {
        format!("{}->  ", "      ".repeat(depth - 1))
    }
}

/// `rows`: per loop, as PostgreSQL shows the inner side of a nested loop.
#[allow(clippy::too_many_arguments)]
fn scan_line(
    alias: &str,
    t: &TableDef,
    access: &Access,
    conds: &[BExpr],
    rows: f64,
    depth: usize,
    names: &[String],
    out: &mut Vec<String>,
) {
    let fallback: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
    let names = if names.is_empty() {
        &fallback[..]
    } else {
        names
    };
    let pad = pad(depth);
    let label = if alias == t.name {
        t.name.clone()
    } else {
        format!("{} {}", t.name, alias)
    };
    match access {
        Access::FullScan => out.push(format!("{pad}Seq Scan on {label}{}", shown(rows))),
        Access::Key {
            index,
            eq,
            lower,
            upper,
        } => {
            let (iname, cols) = match index {
                None => (format!("{}_pkey", t.name), &t.pk),
                Some(i) => (t.indexes[*i].name.clone(), &t.indexes[*i].columns),
            };
            let mut parts = Vec::new();
            for (e, &c) in eq.iter().zip(cols) {
                parts.push(format!("{} = {}", t.columns[c].name, expr(e, names)));
            }
            if let Some(&c) = cols.get(eq.len()) {
                if let Some((inc, e)) = lower {
                    parts.push(format!(
                        "{} {} {}",
                        t.columns[c].name,
                        if *inc { ">=" } else { ">" },
                        expr(e, names)
                    ));
                }
                if let Some((inc, e)) = upper {
                    parts.push(format!(
                        "{} {} {}",
                        t.columns[c].name,
                        if *inc { "<=" } else { "<" },
                        expr(e, names)
                    ));
                }
            }
            out.push(format!(
                "{pad}Index Scan using {iname} on {label}  (cond: {}){}",
                parts.join(" AND "),
                shown(rows)
            ));
        }
    }
    if !conds.is_empty() {
        let c: Vec<String> = conds.iter().map(|e| expr(e, names)).collect();
        let indent = if depth == 0 { 2 } else { 6 * (depth - 1) + 6 };
        out.push(format!("{}Filter: {}", " ".repeat(indent), c.join(" AND ")));
    }
}

fn expr(e: &BExpr, names: &[String]) -> String {
    match e {
        BExpr::Const(v) => match v {
            Value::Null => "NULL".into(),
            other => other.to_string(),
        },
        BExpr::Col(i) => names.get(*i).cloned().unwrap_or_else(|| format!("#{i}")),
        BExpr::Param(i) => format!("${}", i + 1),
        BExpr::Neg(x) => format!("-{}", expr(x, names)),
        BExpr::Not(x) => format!("NOT {}", expr(x, names)),
        BExpr::Bin(op, l, r) => {
            let s = format!("{} {} {}", expr(l, names), op.symbol(), expr(r, names));
            if matches!(op, BinOp::And | BinOp::Or) {
                format!("({s})")
            } else {
                s
            }
        }
        BExpr::IsNull(x, neg) => format!(
            "{} IS {}NULL",
            expr(x, names),
            if *neg { "NOT " } else { "" }
        ),
        BExpr::InList(x, l, neg) => format!(
            "{} {}IN ({})",
            expr(x, names),
            if *neg { "NOT " } else { "" },
            l.iter()
                .map(|i| expr(i, names))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        BExpr::Like(x, p, neg) => format!(
            "{} {}LIKE {}",
            expr(x, names),
            if *neg { "NOT " } else { "" },
            expr(p, names)
        ),
        BExpr::Func(f, args) => format!(
            "{}({})",
            format!("{f:?}").to_lowercase(),
            args.iter()
                .map(|a| expr(a, names))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        BExpr::Cast(x, ty) => format!("{}::{}", expr(x, names), ty.name()),
    }
}
