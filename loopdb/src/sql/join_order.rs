//! Join order, join methods and access paths, by cost (docs/loopdb/19).
//!
//! The combined row keeps the FROM clause's layout whatever order the
//! tables are joined in (`exec::join_level` writes each table's own
//! column range), so reordering moves `Source`s around and never rewrites
//! an expression.
//!
//! What may move: the leading run of INNER joins, at most
//! `MAX_DP_TABLES` of them. A LEFT JOIN and every table after it stay
//! where they were written. Within the run, the ON conditions and WHERE
//! conjuncts are one pool (for inner joins they mean the same), and each
//! goes to the first level at which all its tables are joined.
//!
//! The search is dynamic programming over sets of tables (System R's,
//! left-deep). It is exact for this cost model because, once the first
//! table and its access path are fixed:
//! - the rows after joining a set of tables do not depend on the order
//!   or the methods (every method checks the same conditions);
//! - joining table `t` after set `S` adds a cost that depends only on
//!   `S`, `t` and the choice for `t` (`cost::join_step`);
//! - a merge join is valid or not depending only on the first table's
//!   order;
//! - with a LIMIT over a streaming join the target is
//!   `(1 - f) × startup + f × total` with the same `f` for every order:
//!   linear, so it adds up over the steps too.

use std::collections::HashMap;
use std::ops::Range;

use super::ast::JoinKind;
use super::cost::{self, Cost, PlanEnv, Stats};
use super::plan::{
    access_candidates, join_candidates, load_stats, merges_valid, order_satisfied, prune_dominated,
    scan_ordered_by, visit_cols, Access, BExpr, JoinMethod, SelectPlan, Source,
};
use super::value::DataType;
use crate::error::Result;
use crate::store::PageRead;

/// Tables ordered by the search at most, like PostgreSQL's
/// `join_collapse_limit` (8). The search costs about `2^n × n` steps;
/// tables past the limit are joined in the written order.
pub const MAX_DP_TABLES: usize = 8;

/// Conditions an access path of `src` may use: a LEFT JOIN's WHERE
/// conjuncts filter after null-extension, so only its ON clause.
fn usable(src: &Source) -> Vec<BExpr> {
    let mut u = src.on.clone();
    if src.kind == JoinKind::Inner {
        u.extend(src.filters.iter().cloned());
    }
    u
}

/// Choose every table's position, join method and access path, then
/// whether the result still needs sorting.
pub(super) fn choose(
    tx: &impl PageRead,
    env: &PlanEnv,
    plan: &mut SelectPlan,
    grouped: bool,
    types: &[DataType],
) -> Result<()> {
    match plan.sources.len() {
        0 => {}
        1 => single(tx, env, plan, grouped)?,
        _ => joins(tx, env, plan, types)?,
    }
    plan.sort_needed = !order_satisfied(plan, grouped);
    Ok(())
}

/// One table: the cheapest access path for the whole query (a path in
/// ORDER BY order saves the sort, and under a LIMIT stops early).
fn single(tx: &impl PageRead, env: &PlanEnv, plan: &mut SelectPlan, grouped: bool) -> Result<()> {
    let for_order = !grouped && !plan.order.is_empty();
    let src = &plan.sources[0];
    let mut cands = access_candidates(&src.table, src.offset, &usable(src), for_order, &|_| false);
    // One row by its unique key, or a primary-key range nothing else
    // competes with: chosen without statistics (`WHERE id = $1`).
    prune_dominated(&src.table, &env.settings, &mut cands);
    if cands.len() == 1 {
        plan.sources[0].access = cands.remove(0);
        return Ok(());
    }
    let mut stats = Stats::new();
    load_stats(tx, env, [&plan.sources[0].table], &mut stats)?;
    let mut best: Option<(f64, Access)> = None;
    for a in cands {
        plan.sources[0].access = a.clone();
        plan.sort_needed = !order_satisfied(plan, grouped);
        let total = cost::select_costs(plan, &stats, &env.settings).top.total;
        if best.as_ref().is_none_or(|(b, _)| total < *b) {
            best = Some((total, a));
        }
    }
    if let Some((_, a)) = best {
        plan.sources[0].access = a;
    }
    Ok(())
}

/// A way to join a table, and what it adds: `fixed + per_outer × outer`
/// (outer = rows joined so far), weighted `(1 - f) × startup + f ×
/// total`. Every method's cost is linear in the outer rows (a nested
/// loop runs its scan per outer row; hash and merge build once and then
/// do a fixed amount per outer row), so one costing serves every set of
/// tables the join may follow.
struct Opt {
    method: JoinMethod,
    access: Access,
    fixed: f64,
    per_outer: f64,
    /// A merge join: the outer key column, which the first table must be
    /// read in the order of.
    merge_outer: Option<usize>,
}

impl Opt {
    fn weight(&self, outer: f64) -> f64 {
        self.fixed + self.per_outer * outer
    }
}

/// The options for joining table `t` after a set of tables: the cheapest
/// that is not a merge join (always valid), and the merge joins (valid
/// only if the first table is read in the order of their outer key).
struct StepChoice {
    set: usize,
    plain: Option<(f64, usize)>,
    merges: Vec<(f64, usize, usize)>,
}

impl StepChoice {
    fn new(opts: &[Opt], set: usize, outer: f64) -> StepChoice {
        let mut plain: Option<(f64, usize)> = None;
        let mut merges = Vec::new();
        for (i, o) in opts.iter().enumerate() {
            let w = o.weight(outer);
            match o.merge_outer {
                Some(col) => merges.push((w, i, col)),
                None if plain.is_none_or(|(b, _)| w < b) => plain = Some((w, i)),
                None => {}
            }
        }
        StepChoice { set, plain, merges }
    }

    /// The cheapest valid option, ties to the earlier one.
    fn best(&self, ordered: &[bool]) -> Option<(f64, usize)> {
        let mut b = self.plain;
        for &(w, i, col) in &self.merges {
            if ordered[col] && b.is_none_or(|(bw, bi)| w < bw || (w == bw && i < bi)) {
                b = Some((w, i));
            }
        }
        b
    }
}

fn joins(
    tx: &impl PageRead,
    env: &PlanEnv,
    plan: &mut SelectPlan,
    types: &[DataType],
) -> Result<()> {
    let n = plan.sources.len();
    let settings = &env.settings;
    // The leading INNER joins move; a LEFT JOIN and what follows stay.
    let r = plan
        .sources
        .iter()
        .position(|s| s.kind == JoinKind::Left)
        .unwrap_or(n)
        .min(settings.join_collapse_limit.clamp(1, MAX_DP_TABLES));
    let ranges: Vec<Range<usize>> = plan
        .sources
        .iter()
        .map(|s| s.offset..s.offset + s.table.columns.len())
        .collect();
    let table_of = |col: usize| ranges.iter().position(|rg| rg.contains(&col));

    // One pool of the moving tables' conditions, each with the set of
    // tables it refers to (they all refer to moving tables only: a
    // condition sits at the last table it needs, as written).
    let mut pool: Vec<BExpr> = Vec::new();
    for src in &mut plan.sources[..r] {
        pool.append(&mut src.on);
        pool.append(&mut src.filters);
    }
    let masks: Vec<u32> = pool
        .iter()
        .map(|c| {
            let mut m = 0u32;
            visit_cols(c, &mut |col| {
                m |= 1 << table_of(col).expect("a column of some table")
            });
            m
        })
        .collect();
    // The conditions to check when table `t` joins the tables in `s`:
    // those it completes (constant ones go to the first table).
    let cond_ids = |s: u32, t: usize| -> Vec<usize> {
        let with = s | 1 << t;
        (0..pool.len())
            .filter(|&i| masks[i] & !with == 0 && (s == 0 || masks[i] & (1 << t) != 0))
            .collect()
    };
    let conds_for = |s: u32, t: usize| -> Vec<BExpr> {
        cond_ids(s, t)
            .into_iter()
            .map(|i| pool[i].clone())
            .collect()
    };

    let mut stats = Stats::new();
    load_stats(tx, env, plan.sources.iter().map(|s| &s.table), &mut stats)?;
    let e = cost::estimator_at(
        &stats,
        plan.width,
        plan.sources.iter().map(|s| (&s.table, s.offset)),
    );
    let scan_rows = |k: usize, conds: &[BExpr]| {
        let s = &plan.sources[k];
        cost::scan_rows(&e, &stats, &s.table, s.offset, &Access::FullScan, conds)
    };

    // Rows after joining each set of moving tables, one decomposition
    // per set (the highest table last), so every order sees the same
    // numbers.
    let full = (1u32 << r) - 1;
    let mut rows = vec![0.0f64; 1 << r];
    for mask in 1..=full {
        let hi = 31 - mask.leading_zeros() as usize;
        let rest = mask & !(1 << hi);
        rows[mask as usize] = if rest == 0 {
            scan_rows(hi, &conds_for(0, hi))
        } else {
            rows[rest as usize] * scan_rows(hi, &conds_for(rest, hi))
        };
    }
    // Rows before each later (fixed) table, and at the end.
    let mut before_tail = Vec::new();
    let mut out_rows = rows[full as usize];
    for k in r..n {
        before_tail.push(out_rows);
        let s = &plan.sources[k];
        let mut conds = s.on.clone();
        conds.extend(s.filters.iter().cloned());
        let per = scan_rows(k, &conds);
        out_rows = match s.kind {
            JoinKind::Inner => out_rows * per,
            JoinKind::Left => (out_rows * per).max(out_rows),
        };
    }
    // A LIMIT stops a streaming join early: weigh startup and total as
    // the LIMIT will. With an aggregate or a sort above, all of it counts.
    let streaming = plan.agg.is_none() && plan.order.is_empty();
    let f = if streaming && (plan.limit.is_some() || plan.offset.is_some()) {
        cost::limit_fraction(&plan.limit, &plan.offset, out_rows)
    } else {
        1.0
    };
    let weight = |c: Cost| (1.0 - f) * c.startup + f * c.total;
    let zero = Cost {
        startup: 0.0,
        total: 0.0,
    };

    // The first table: any moving table, any access path, including
    // whole-index scans in index order (a merge join may use the order).
    let mut first: Vec<Vec<(Access, f64)>> = Vec::new();
    for t in 0..r {
        let s = &plan.sources[t];
        let conds = conds_for(0, t);
        let mut accs = access_candidates(&s.table, s.offset, &conds, true, &|_| false);
        prune_dominated(&s.table, settings, &mut accs);
        first.push(
            accs.into_iter()
                .map(|a| {
                    let c = cost::scan_cost(&e, &stats, settings, &s.table, s.offset, &a, &conds);
                    (a, weight(c))
                })
                .collect(),
        );
    }

    // Every way to join `src` (checking `conds`, its access path using
    // `usable`) after the tables whose columns are `known`.
    let options =
        |src: &Source, usable: &[BExpr], conds: &[BExpr], known: &dyn Fn(usize) -> bool| {
            let mut nested = access_candidates(&src.table, src.offset, usable, false, known);
            prune_dominated(&src.table, settings, &mut nested);
            let mut tmp = src.clone();
            join_candidates(src, usable, types, settings, known, nested)
                .into_iter()
                .map(|(method, access)| {
                    tmp.method = method;
                    tmp.access = access;
                    let at = |outer: f64| {
                        weight(cost::join_step(&e, &stats, settings, &tmp, conds, outer, zero).cost)
                    };
                    let (w0, w1) = (at(0.0), at(1.0));
                    debug_assert!(
                        (at(1000.0) - (w0 + 1000.0 * (w1 - w0))).abs()
                            <= 1e-6 * at(1000.0).abs() + 1e-6,
                        "join cost not linear in the outer rows"
                    );
                    Opt {
                        method: tmp.method.clone(),
                        access: tmp.access.clone(),
                        fixed: w0,
                        per_outer: w1 - w0,
                        merge_outer: match &tmp.method {
                            JoinMethod::Merge { outer, .. } => Some(*outer),
                            _ => None,
                        },
                    }
                })
                .collect::<Vec<Opt>>()
        };
    // Costed once per (table, conditions): after different sets the same
    // table often checks the same conditions (always so for sets it has
    // no condition with, the cross products).
    let mut sets: Vec<Vec<Opt>> = Vec::new();
    let mut set_of: HashMap<(usize, Vec<usize>), usize> = HashMap::new();
    let mut steps: Vec<Vec<Option<StepChoice>>> = Vec::with_capacity(1 << r);
    steps.push(Vec::new());
    for mask in 1..=full {
        let mut row = Vec::with_capacity(r);
        for t in 0..r {
            if mask & (1 << t) != 0 {
                row.push(None);
                continue;
            }
            let ids = cond_ids(mask, t);
            let set = *set_of.entry((t, ids)).or_insert_with_key(|(_, ids)| {
                let conds: Vec<BExpr> = ids.iter().map(|&i| pool[i].clone()).collect();
                // Every condition's columns are in `mask` or `t`.
                let known = |col: usize| table_of(col).is_some_and(|i| i < r && i != t);
                let mut src = plan.sources[t].clone();
                src.on = Vec::new();
                src.filters = conds.clone();
                sets.push(options(&src, &conds, &conds, &known));
                sets.len() - 1
            });
            row.push(Some(StepChoice::new(&sets[set], set, rows[mask as usize])));
        }
        steps.push(row);
    }
    let tail: Vec<(Vec<Opt>, f64)> = (r..n)
        .map(|k| {
            let src = &plan.sources[k];
            let known = |col: usize| table_of(col).is_some_and(|i| i < k);
            let mut conds = src.on.clone();
            conds.extend(src.filters.iter().cloned());
            (
                options(src, &usable(src), &conds, &known),
                before_tail[k - r],
            )
        })
        .collect();

    // For each first table and path: the cheapest set-by-set extension.
    type Choice = (usize, usize, Vec<(usize, usize)>, Vec<usize>);
    let mut best: Option<(f64, Choice)> = None;
    let mut ordered = vec![false; plan.width];
    for f0 in 0..r {
        let first_table = &plan.sources[f0];
        for (ai, (a0, w0)) in first[f0].iter().enumerate() {
            // Which outer key columns a merge join may use: those the
            // first table is read in the order of.
            for (col, o) in ordered.iter_mut().enumerate() {
                *o = ranges[f0].contains(&col)
                    && scan_ordered_by(&first_table.table, a0, col - first_table.offset);
            }
            // dp[set] = (weight, previous set, table added, its option).
            let mut dp: Vec<Option<(f64, u32, usize, usize)>> = vec![None; 1 << r];
            dp[1 << f0] = Some((*w0, 0, f0, usize::MAX));
            for mask in 1..=full {
                let Some((w, ..)) = dp[mask as usize] else {
                    continue;
                };
                for t in 0..r {
                    let Some(step) = &steps[mask as usize][t] else {
                        continue;
                    };
                    let Some((sw, oi)) = step.best(&ordered) else {
                        continue;
                    };
                    let next = (mask | 1 << t) as usize;
                    if dp[next].is_none_or(|(b, ..)| w + sw < b) {
                        dp[next] = Some((w + sw, mask, t, oi));
                    }
                }
            }
            let Some((mut total, ..)) = dp[full as usize] else {
                continue;
            };
            let mut tail_choice = Vec::new();
            for (opts, outer) in &tail {
                let step = StepChoice::new(opts, 0, *outer);
                let (w, i) = step
                    .best(&ordered)
                    .expect("a nested loop is always possible");
                total += w;
                tail_choice.push(i);
            }
            if best.as_ref().is_some_and(|(b, _)| total >= *b) {
                continue;
            }
            // Walk back from the full set to the order.
            let mut chain = Vec::new();
            let mut mask = full;
            while mask != 1 << f0 {
                let (_, prev, t, oi) = dp[mask as usize].expect("on the path");
                chain.push((t, oi));
                mask = prev;
            }
            chain.reverse();
            best = Some((total, (f0, ai, chain, tail_choice)));
        }
    }
    let (_, (f0, ai, chain, tail_choice)) = best.expect("a nested loop is always possible");

    // Rebuild the sources in the chosen order.
    let mut slots: Vec<Option<Source>> = std::mem::take(&mut plan.sources)
        .into_iter()
        .map(Some)
        .collect();
    let mut take = |k: usize| slots[k].take().expect("each table once");
    let mut s0 = take(f0);
    s0.method = JoinMethod::NestedLoop;
    s0.access = first[f0][ai].0.clone();
    s0.filters = conds_for(0, f0);
    let mut sources = vec![s0];
    let mut mask = 1u32 << f0;
    for (t, oi) in chain {
        let set = steps[mask as usize][t].as_ref().expect("joinable").set;
        let o = &sets[set][oi];
        let mut s = take(t);
        s.method = o.method.clone();
        s.access = o.access.clone();
        s.filters = conds_for(mask, t);
        sources.push(s);
        mask |= 1 << t;
    }
    for (k, oi) in (r..n).zip(tail_choice) {
        let o = &tail[k - r].0[oi];
        let mut s = take(k);
        s.method = o.method.clone();
        s.access = o.access.clone();
        sources.push(s);
    }
    plan.sources = sources;
    debug_assert!(merges_valid(plan));
    Ok(())
}
