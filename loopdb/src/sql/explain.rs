//! `EXPLAIN`: render a plan as indented text lines, PostgreSQL style.

use super::ast::{BinOp, JoinKind};
use super::plan::*;
use super::value::Value;

pub fn render(p: &Plan) -> Vec<String> {
    let mut out = Vec::new();
    match &p.kind {
        PlanKind::Select(s) => select(s, &mut out),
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
            scan_line(
                &u.table.name,
                &u.table,
                &u.access,
                &u.filter.iter().cloned().collect::<Vec<_>>(),
                1,
                &[],
                &mut out,
            );
        }
        PlanKind::Delete(d) => {
            out.push(format!("Delete on {}", d.table.name));
            scan_line(
                &d.table.name,
                &d.table,
                &d.access,
                &d.filter.iter().cloned().collect::<Vec<_>>(),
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

fn select(s: &SelectPlan, out: &mut Vec<String>) {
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
    let mut depth = 0;
    let line = |out: &mut Vec<String>, depth: &mut usize, text: String| {
        out.push(format!("{}{text}", pad(*depth)));
        *depth += 1;
    };
    if s.limit.is_some() || s.offset.is_some() {
        line(out, &mut depth, "Limit".into());
    }
    if s.sort_needed {
        let keys: Vec<String> = s
            .order
            .iter()
            .map(|(k, desc)| {
                let base = match k {
                    SortKey::Output(i) => s.columns[*i].name.clone(),
                    SortKey::Expr(e) => expr(e, &names),
                };
                if *desc {
                    format!("{base} DESC")
                } else {
                    base
                }
            })
            .collect();
        line(out, &mut depth, format!("Sort  (key: {})", keys.join(", ")));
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
        line(out, &mut depth, t);
    }
    if s.sources.is_empty() {
        line(out, &mut depth, "Result".into());
        return;
    }
    sources(s, s.sources.len() - 1, depth, &names, out);
}

/// Left-deep join tree: Nested Loop(sources[..k], sources[k]).
fn sources(s: &SelectPlan, k: usize, depth: usize, names: &[String], out: &mut Vec<String>) {
    let src = &s.sources[k];
    if k > 0 {
        let kind = match src.kind {
            JoinKind::Inner => "Nested Loop",
            JoinKind::Left => "Nested Loop Left Join",
        };
        out.push(format!("{}{kind}", pad(depth)));
        sources(s, k - 1, depth + 1, names, out);
    }
    let d = if k > 0 { depth + 1 } else { depth };
    let mut conds = src.on.clone();
    conds.extend(src.filters.iter().cloned());
    scan_line(&src.alias, &src.table, &src.access, &conds, d, names, out);
}

fn pad(depth: usize) -> String {
    if depth == 0 {
        String::new()
    } else {
        format!("{}->  ", "      ".repeat(depth - 1))
    }
}

fn scan_line(
    alias: &str,
    t: &super::catalog::TableDef,
    access: &Access,
    conds: &[BExpr],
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
        Access::FullScan => out.push(format!("{pad}Seq Scan on {label}")),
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
                "{pad}Index Scan using {iname} on {label}  (cond: {})",
                parts.join(" AND ")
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
