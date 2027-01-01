//! `EXPLAIN`: render a plan as indented text lines, PostgreSQL style, each
//! node with its estimated cost and row count `(cost=S..T rows=N)`.
//!
//! `S` is the cost before the node returns its first row, `T` the cost of
//! all of them, in the unit of `cost` (one row of a cached full scan). Both
//! come from `cost::select_costs`, the function the planner used to choose
//! this plan, so what is shown is what was compared.
//!
//! A table never analyzed is assumed to hold `DEFAULT_ROWS` rows and every
//! condition gets PostgreSQL's default selectivity.

use super::ast::{BinOp, JoinKind};
use super::catalog::TableDef;
use super::cost::{self, Cost, SelectCosts, Settings, Stats};
use super::plan::*;
use super::value::Value;

pub fn render(p: &Plan, stats: &Stats, settings: &Settings) -> Vec<String> {
    let mut out = Vec::new();
    match &p.kind {
        PlanKind::Select(s) => select(s, stats, settings, &mut out),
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
            dml_scan(&u.table, &u.access, &conds, stats, settings, &mut out);
        }
        PlanKind::Delete(d) => {
            out.push(format!("Delete on {}", d.table.name));
            let conds: Vec<BExpr> = d.filter.iter().cloned().collect();
            dml_scan(&d.table, &d.access, &conds, stats, settings, &mut out);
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

fn dml_scan(
    t: &TableDef,
    access: &Access,
    conds: &[BExpr],
    stats: &Stats,
    settings: &Settings,
    out: &mut Vec<String>,
) {
    let e = cost::estimator(stats, [t]);
    let rows = cost::scan_rows(&e, stats, t, 0, access, conds);
    let c = cost::scan_cost(&e, stats, settings, t, 0, access, conds);
    scan_line(&t.name, None, t, access, conds, rows, c, 1, &[], out);
}

/// PostgreSQL's `clamp_row_est`: a whole number, at least 1 (an estimate of
/// 0 would make every plan above it look free).
fn shown(cost: Cost, rows: f64) -> String {
    format!(
        "  (cost={:.2}..{:.2} rows={})",
        cost.startup,
        cost.total,
        rows.round().max(1.0) as u64
    )
}

// ------------------------------------------------------------------ select

fn select(s: &SelectPlan, stats: &Stats, settings: &Settings, out: &mut Vec<String>) {
    // By offset: the row keeps the FROM layout whatever the join order.
    let mut names = vec![String::new(); s.width];
    for src in &s.sources {
        for (i, c) in src.table.columns.iter().enumerate() {
            names[src.offset + i] = format!("{}.{}", src.alias, c.name);
        }
    }
    let c = cost::select_costs(s, stats, settings);

    let mut depth = 0;
    let line = |out: &mut Vec<String>, depth: &mut usize, text: String| {
        out.push(format!("{}{text}", pad(*depth)));
        *depth += 1;
    };
    if let Some((rows, cost)) = c.limit {
        line(out, &mut depth, format!("Limit{}", shown(cost, rows)));
    }
    if let Some((rows, cost)) = c.sort {
        // In a grouped query the sort runs on the aggregated row: the group
        // columns, then one column per aggregate (see `Binder::bind`).
        let sort_names = post_names(s, &names);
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
            format!("Sort  (key: {}){}", keys.join(", "), shown(cost, rows)),
        );
    }
    if let (Some(agg), Some((rows, cost))) = (&s.agg, c.agg) {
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
        t += &shown(cost, rows);
        line(out, &mut depth, t);
    }
    if s.sources.is_empty() {
        let zero = Cost {
            startup: 0.0,
            total: 0.0,
        };
        line(out, &mut depth, format!("Result{}", shown(zero, 1.0)));
        return;
    }
    // Conditions on no column, checked once before any table is read
    // (`rewrite::one_time_filters`), as PostgreSQL shows them.
    if let Some(f) = &s.const_filter {
        line(out, &mut depth, "Result".to_string());
        let indent = if depth == 1 { 2 } else { 6 * (depth - 2) + 6 };
        out.push(format!(
            "{}One-Time Filter: {}",
            " ".repeat(indent),
            expr(f, &names)
        ));
    }
    sources(s, s.sources.len() - 1, depth, &names, &c, out);
    // Which executor runs the plan (docs/loopdb/22): a footer, like
    // PostgreSQL's "Planning Time", so the plan lines above are the same.
    if s.vectorized {
        out.push(format!(
            "Execution: vectorized (batches of up to {} rows)",
            super::vector::BATCH
        ));
    } else if s.decode.is_some() && s.sources.len() > 1 {
        // A join (docs/loopdb/23): the scans that read a table once.
        out.push(format!(
            "Execution: batched scans of the first table and of hash/merge build sides \
             (up to {} rows), joins row by row",
            super::vector::BATCH
        ));
    }
    subplans(s, &names, stats, settings, out);
}

/// Each subquery the executor runs (docs/loopdb/24), after the plan that
/// uses it: what it is for, the outer values it reads (`$oN` inside it),
/// and its own plan.
fn subplans(
    s: &SelectPlan,
    names: &[String],
    stats: &Stats,
    settings: &Settings,
    out: &mut Vec<String>,
) {
    let post = post_names(s, names);
    let mut args: Vec<Option<(&Vec<BExpr>, &[String])>> = vec![None; s.subplans.len()];
    for src in &s.sources {
        if let Some(d) = &src.derived {
            args[d.id] = Some((&d.args, names));
        }
    }
    let (before, after) = plan_exprs(s);
    for e in before {
        find_subs(e, &mut |x| args[x.id] = Some((&x.args, names)));
    }
    for e in after {
        find_subs(e, &mut |x| args[x.id] = Some((&x.args, &post[..])));
    }
    for (i, sp) in s.subplans.iter().enumerate() {
        let what = match sp.kind {
            SubKind::Scalar => "scalar".to_string(),
            SubKind::Exists => "EXISTS".to_string(),
            SubKind::In => "IN".to_string(),
            SubKind::Rows => format!("FROM {}", sp.name),
        };
        let reads: Vec<String> = match args[i] {
            None => Vec::new(),
            Some((a, n)) => a
                .iter()
                .enumerate()
                .map(|(k, a)| format!("$o{} = {}", k + 1, expr(a, n)))
                .collect(),
        };
        let reads = if reads.is_empty() {
            String::new()
        } else {
            format!(", correlated: {}", reads.join(", "))
        };
        out.push(format!("SubPlan {} ({what}{reads})", i + 1));
        let mut inner = Vec::new();
        select(&sp.plan, stats, settings, &mut inner);
        out.extend(inner.into_iter().map(|l| format!("  {l}")));
    }
}

/// Every expression of `s` outside its subplans: those on the FROM row,
/// and those after aggregation.
fn plan_exprs(s: &SelectPlan) -> (Vec<&BExpr>, Vec<&BExpr>) {
    let mut v: Vec<&BExpr> = Vec::new();
    for src in &s.sources {
        v.extend(src.on.iter().chain(&src.filters));
        if let Access::Key {
            eq, lower, upper, ..
        } = &src.access
        {
            v.extend(eq.iter());
            v.extend(lower.iter().chain(upper).map(|(_, e)| e));
        }
        if let JoinMethod::Hash { build_filter, .. } | JoinMethod::Merge { build_filter, .. } =
            &src.method
        {
            v.extend(build_filter.iter());
        }
    }
    if let Some(a) = &s.agg {
        v.extend(a.group_by.iter());
        v.extend(a.aggs.iter().filter_map(|g| g.arg.as_ref()));
    }
    v.extend(s.const_filter.iter().chain(&s.limit).chain(&s.offset));
    let mut after: Vec<&BExpr> = s.having.iter().chain(&s.outputs).collect();
    after.extend(s.order.iter().filter_map(|(k, _)| match k {
        SortKey::Expr(e) => Some(e),
        SortKey::Output(_) => None,
    }));
    (v, after)
}

fn find_subs<'a>(e: &'a BExpr, f: &mut dyn FnMut(&'a SubExpr)) {
    match e {
        BExpr::Sub(x) => {
            f(x);
            x.args.iter().chain(&x.test).for_each(|a| find_subs(a, f));
        }
        BExpr::Const(_) | BExpr::Col(_) | BExpr::Param(_) | BExpr::Outer(..) => {}
        BExpr::Neg(x) | BExpr::Not(x) | BExpr::IsNull(x, _) | BExpr::Cast(x, _) => find_subs(x, f),
        BExpr::Bin(_, l, r) | BExpr::Like(l, r, _) => {
            find_subs(l, f);
            find_subs(r, f);
        }
        BExpr::InList(x, l, _) => {
            find_subs(x, f);
            l.iter().for_each(|i| find_subs(i, f));
        }
        BExpr::Func(_, args) => args.iter().for_each(|a| find_subs(a, f)),
        BExpr::Case(b, o) => {
            for (c, v) in b {
                find_subs(c, f);
                find_subs(v, f);
            }
            find_subs(o, f);
        }
    }
}

/// Names of the row the expressions after aggregation see (HAVING, the
/// output list, ORDER BY): the group columns, then one per aggregate (see
/// `Binder::bind`). Without aggregation, the FROM row's.
fn post_names(s: &SelectPlan, names: &[String]) -> Vec<String> {
    match &s.agg {
        None => names.to_vec(),
        Some(a) => a
            .group_by
            .iter()
            .map(|g| expr(g, names))
            .chain(a.aggs.iter().map(|g| {
                let f = format!("{:?}", g.func).to_lowercase();
                match &g.arg {
                    None => "count(*)".to_string(),
                    Some(x) if g.func == AggFunc::CountDistinct => {
                        format!("count(DISTINCT {})", expr(x, names))
                    }
                    Some(x) => format!("{f}({})", expr(x, names)),
                }
            }))
            .collect(),
    }
}

/// Left-deep join tree: Nested Loop(sources[..k], sources[k]).
fn sources(
    s: &SelectPlan,
    k: usize,
    depth: usize,
    names: &[String],
    c: &SelectCosts,
    out: &mut Vec<String>,
) {
    let src = &s.sources[k];
    let mut conds = src.on.clone();
    conds.extend(src.filters.iter().cloned());
    if k == 0 {
        let (rows, cost) = (c.per_loop_rows[0], c.per_loop_cost[0]);
        scan_line(
            &src.alias,
            src.derived.as_ref(),
            &src.table,
            &src.access,
            &conds,
            rows,
            cost,
            depth,
            names,
            out,
        );
        return;
    }
    let left = match src.kind {
        JoinKind::Inner => "",
        JoinKind::Left => " Left",
        JoinKind::Semi => " Semi",
        JoinKind::Anti => " Anti",
    };
    let key = |o: usize, i: usize| {
        format!(
            "{} = {}",
            expr(&BExpr::Col(o), names),
            expr(&BExpr::Col(src.offset + i), names)
        )
    };
    let (title, pairs, read_with): (String, Vec<(usize, usize)>, &Vec<BExpr>) = match &src.method {
        JoinMethod::NestedLoop => {
            let title = if left.is_empty() {
                "Nested Loop".to_string()
            } else {
                format!("Nested Loop{left} Join")
            };
            (title, Vec::new(), &conds)
        }
        JoinMethod::Hash {
            outer,
            inner,
            build_filter,
        } => (
            format!("Hash{left} Join"),
            outer.iter().copied().zip(inner.iter().copied()).collect(),
            build_filter,
        ),
        JoinMethod::Merge {
            outer,
            inner,
            build_filter,
        } => (
            format!("Merge{left} Join"),
            vec![(*outer, *inner)],
            build_filter,
        ),
    };
    let cond = if pairs.is_empty() {
        String::new()
    } else {
        let keys: Vec<String> = pairs.iter().map(|&(o, i)| key(o, i)).collect();
        format!("  (cond: {})", keys.join(" AND "))
    };
    let is_key = |e: &BExpr| {
        pairs.iter().any(|&(o, i)| {
            let k = BExpr::Bin(
                BinOp::Eq,
                Box::new(BExpr::Col(o)),
                Box::new(BExpr::Col(src.offset + i)),
            );
            cost::same_condition(&k, e)
        })
    };
    out.push(format!(
        "{}{title}{cond}{}",
        pad(depth),
        shown(c.joined_cost[k], c.joined_rows[k])
    ));
    if !matches!(src.method, JoinMethod::NestedLoop) {
        // Checked on each candidate row, beyond the keys and what reading
        // the table once applies (the executor checks those again too).
        let rest: Vec<String> = conds
            .iter()
            .filter(|e| !is_key(e) && !read_with.iter().any(|b| b == *e))
            .map(|e| expr(e, names))
            .collect();
        if !rest.is_empty() {
            let indent = if depth == 0 { 2 } else { 6 * (depth - 1) + 6 };
            out.push(format!(
                "{}Join Filter: {}",
                " ".repeat(indent),
                rest.join(" AND ")
            ));
        }
    }
    sources(s, k - 1, depth + 1, names, c, out);
    let mut d = depth + 1;
    match (&src.method, &c.build[k]) {
        (JoinMethod::Hash { .. }, Some((rows, cost))) => {
            out.push(format!("{}Hash{}", pad(d), shown(*cost, *rows)));
            d += 1;
        }
        (JoinMethod::Merge { inner, .. }, Some((rows, cost))) => {
            let col = expr(&BExpr::Col(src.offset + inner), names);
            out.push(format!(
                "{}Sort  (key: {col}){}",
                pad(d),
                shown(*cost, *rows)
            ));
            d += 1;
        }
        _ => {}
    }
    let (rows, cost) = (c.per_loop_rows[k], c.per_loop_cost[k]);
    scan_line(
        &src.alias,
        src.derived.as_ref(),
        &src.table,
        &src.access,
        read_with,
        rows,
        cost,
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
    derived: Option<&Derived>,
    t: &TableDef,
    access: &Access,
    conds: &[BExpr],
    rows: f64,
    cost: Cost,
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
        Access::FullScan if derived.is_some() => out.push(format!(
            "{pad}Subquery Scan on {alias} (SubPlan {}){}",
            derived.unwrap().id + 1,
            shown(cost, rows)
        )),
        Access::FullScan => out.push(format!("{pad}Seq Scan on {label}{}", shown(cost, rows))),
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
            // A whole-index scan (read for its order) has no condition.
            let cond = if parts.is_empty() {
                String::new()
            } else {
                format!("  (cond: {})", parts.join(" AND "))
            };
            out.push(format!(
                "{pad}Index Scan using {iname} on {label}{cond}{}",
                shown(cost, rows)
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
        BExpr::Outer(k, _) => format!("$o{}", k + 1),
        BExpr::Sub(s) => match &s.test {
            Some(t) => format!("{} IN (SubPlan {})", expr(t, names), s.id + 1),
            None => format!("(SubPlan {})", s.id + 1),
        },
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
        BExpr::Case(branches, otherwise) => {
            let mut s = "CASE".to_string();
            for (c, v) in branches {
                s += &format!(" WHEN {} THEN {}", expr(c, names), expr(v, names));
            }
            format!("{s} ELSE {} END", expr(otherwise, names))
        }
    }
}
