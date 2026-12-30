//! Query rewrites (docs/loopdb/20-rewrites.md): turn a bound SELECT into
//! an equivalent one that is cheaper to plan or to run, before the join
//! order search. Each rewrite keeps the result (as a multiset, and the
//! order where ORDER BY fixes it) exactly; the SQLite differential test
//! runs every query through them.
//!
//! In order:
//! 1. **Constant folding**: subexpressions without columns or parameters
//!    are evaluated once (`2 * 3` → `6`, `x AND TRUE` → `x`).
//! 2. **Outer join simplification**: a LEFT JOIN whose null-extended
//!    rows a later condition always rejects is an inner join (then the
//!    join order search may move it).
//! 3. **One-time filters**: conditions on no column (`WHERE $1`, `1 = 0`)
//!    are checked once, before reading any table.
//! 4. **Equivalence classes**: `a.x = b.y AND b.y = 5` → `a.x = 5 AND
//!    b.y = 5`, so both tables can use an index on the constant.
//! 5. **Join removal**: a LEFT JOIN on a unique key of a table none of
//!    whose columns are used changes nothing, and is dropped.
//! 6. **Unique semi-joins**: `x IN (SELECT id FROM t)` on a unique key of
//!    `t` matches at most one row, so it is an inner join, which the join
//!    order search may move (docs/loopdb/21-subqueries.md).

use std::ops::Range;

use super::ast::{BinOp, JoinKind};
use super::exec::eval;
use super::plan::{visit_cols, BExpr, Scalar, SelectPlan, SortKey, Source};
use super::value::{DataType, Value};

pub(super) fn rewrite(plan: &mut SelectPlan, types: &[DataType]) {
    fold_conditions(plan);
    simplify_outer_joins(plan);
    one_time_filters(plan);
    equivalence_classes(plan, types);
    remove_joins(plan);
    unique_semi_joins(plan);
}

// ------------------------------------------------------------ 1. folding

fn has_inputs(e: &BExpr) -> bool {
    match e {
        BExpr::Col(_) | BExpr::Param(_) => true,
        BExpr::Const(_) => false,
        BExpr::Neg(x) | BExpr::Not(x) | BExpr::IsNull(x, _) | BExpr::Cast(x, _) => has_inputs(x),
        BExpr::Bin(_, l, r) | BExpr::Like(l, r, _) => has_inputs(l) || has_inputs(r),
        BExpr::InList(x, list, _) => has_inputs(x) || list.iter().any(has_inputs),
        BExpr::Func(_, args) => args.iter().any(has_inputs),
    }
}

const TRUE: BExpr = BExpr::Const(Value::Bool(true));
const FALSE: BExpr = BExpr::Const(Value::Bool(false));

/// `e` with every input-free subexpression evaluated, and AND/OR/NOT
/// simplified where three-valued logic allows it. A subexpression whose
/// evaluation fails (`1 / 0`) is left as it is: the error, if the row
/// ever reaches it, stays a run-time error, as before the rewrite.
pub(super) fn fold(e: BExpr) -> BExpr {
    let e = match e {
        BExpr::Neg(x) => BExpr::Neg(Box::new(fold(*x))),
        BExpr::Not(x) => match fold(*x) {
            // NOT NOT x = x, also for NULL.
            BExpr::Not(y) => *y,
            y => BExpr::Not(Box::new(y)),
        },
        BExpr::IsNull(x, n) => BExpr::IsNull(Box::new(fold(*x)), n),
        BExpr::Cast(x, t) => BExpr::Cast(Box::new(fold(*x)), t),
        BExpr::Like(l, r, n) => BExpr::Like(Box::new(fold(*l)), Box::new(fold(*r)), n),
        BExpr::InList(x, list, n) => {
            BExpr::InList(Box::new(fold(*x)), list.into_iter().map(fold).collect(), n)
        }
        BExpr::Func(f, args) => BExpr::Func(f, args.into_iter().map(fold).collect()),
        BExpr::Bin(op, l, r) => {
            let (l, r) = (fold(*l), fold(*r));
            match (op, &l, &r) {
                // FALSE AND x = FALSE even when x is NULL; TRUE AND x = x.
                (BinOp::And, x, _) | (BinOp::And, _, x) if *x == FALSE => return FALSE,
                (BinOp::And, t, _) if *t == TRUE => return r,
                (BinOp::And, _, t) if *t == TRUE => return l,
                (BinOp::Or, x, _) | (BinOp::Or, _, x) if *x == TRUE => return TRUE,
                (BinOp::Or, f, _) if *f == FALSE => return r,
                (BinOp::Or, _, f) if *f == FALSE => return l,
                _ => BExpr::Bin(op, Box::new(l), Box::new(r)),
            }
        }
        e => e,
    };
    if matches!(e, BExpr::Const(_)) || has_inputs(&e) {
        return e;
    }
    match eval(&e, &[], &[]) {
        Ok(v) => BExpr::Const(v),
        Err(_) => e,
    }
}

/// Split `e` into AND-ed parts, as the planner keeps conditions.
fn conjuncts(e: BExpr, out: &mut Vec<BExpr>) {
    match e {
        BExpr::Bin(BinOp::And, l, r) => {
            conjuncts(*l, out);
            conjuncts(*r, out);
        }
        e => out.push(e),
    }
}

fn fold_list(list: &mut Vec<BExpr>) {
    let mut out = Vec::new();
    for c in std::mem::take(list) {
        conjuncts(fold(c), &mut out);
    }
    // A TRUE conjunct changes nothing.
    out.retain(|c| *c != TRUE);
    *list = out;
}

fn fold_conditions(plan: &mut SelectPlan) {
    for src in &mut plan.sources {
        fold_list(&mut src.on);
        fold_list(&mut src.filters);
    }
}

// ----------------------------------------------- 2. outer join simplification

/// True if `e` is NULL whenever every column in `cols` is NULL.
fn nullish(e: &BExpr, cols: &Range<usize>) -> bool {
    match e {
        BExpr::Col(i) => cols.contains(i),
        BExpr::Const(v) => v.is_null(),
        BExpr::Param(_) | BExpr::IsNull(..) => false,
        // NULL AND FALSE is FALSE, NULL OR TRUE is TRUE: both sides.
        BExpr::Bin(BinOp::And | BinOp::Or, l, r) => nullish(l, cols) && nullish(r, cols),
        // Every other operator is NULL if an operand is.
        BExpr::Bin(_, l, r) | BExpr::Like(l, r, _) => nullish(l, cols) || nullish(r, cols),
        BExpr::Neg(x) | BExpr::Not(x) | BExpr::Cast(x, _) => nullish(x, cols),
        // `NULL IN (...)` is NULL (or FALSE for an empty list, which the
        // parser does not accept).
        BExpr::InList(x, _, _) => nullish(x, cols),
        BExpr::Func(Scalar::Coalesce, args) => args.iter().all(|a| nullish(a, cols)),
        BExpr::Func(_, args) => args.iter().any(|a| nullish(a, cols)),
    }
}

/// True if `e` is never TRUE when every column in `cols` is NULL: as a
/// condition, it removes every row null-extended over `cols`.
fn rejects_nulls(e: &BExpr, cols: &Range<usize>) -> bool {
    nullish(e, cols)
        || *e == FALSE
        || match e {
            BExpr::Bin(BinOp::And, l, r) => rejects_nulls(l, cols) || rejects_nulls(r, cols),
            BExpr::Bin(BinOp::Or, l, r) => rejects_nulls(l, cols) && rejects_nulls(r, cols),
            // `x IS NOT NULL`
            BExpr::IsNull(x, true) => nullish(x, cols),
            _ => false,
        }
}

fn own_cols(src: &Source) -> Range<usize> {
    src.offset..src.offset + src.table.columns.len()
}

/// `a LEFT JOIN b ON p WHERE q` with `q` false or NULL on a NULL `b` row:
/// the rows the LEFT JOIN adds (no match, `b` all NULL) are all removed
/// by `q`, so it is `a JOIN b ON p WHERE q`. Conditions that see the
/// whole joined row: every WHERE conjunct, and the ON clause of a later
/// inner join. From the last join back, so that a LEFT JOIN made inner
/// by a condition on a later table makes its own ON clause count too
/// (`a LEFT JOIN b ... LEFT JOIN c ON c.x = b.x WHERE c.y = 1`: both).
fn simplify_outer_joins(plan: &mut SelectPlan) {
    for k in (1..plan.sources.len()).rev() {
        if plan.sources[k].kind != JoinKind::Left {
            continue;
        }
        let cols = own_cols(&plan.sources[k]);
        let rejected = plan.sources.iter().enumerate().any(|(j, s)| {
            s.filters.iter().any(|c| rejects_nulls(c, &cols))
                // A semi-join (EXISTS, IN) passes a row only if every ON
                // condition is TRUE for some inner row: one that a NULL
                // row makes never TRUE removes it too. Not an anti-join.
                || (j > k
                    && matches!(s.kind, JoinKind::Inner | JoinKind::Semi)
                    && s.on.iter().any(|c| rejects_nulls(c, &cols)))
        });
        if rejected {
            plan.sources[k].kind = JoinKind::Inner;
        }
    }
}

// ------------------------------------------------------- 3. one-time filters

fn has_cols(e: &BExpr) -> bool {
    let mut any = false;
    visit_cols(e, &mut |_| any = true);
    any
}

/// Conditions on no column at all, from WHERE or an inner join's ON
/// (both filter the whole row), are checked once before any table is
/// read: `WHERE 1 = 0` reads nothing. A LEFT JOIN's ON clause stays: `ON
/// FALSE` there means "no matches", not "no rows".
fn one_time_filters(plan: &mut SelectPlan) {
    if plan.sources.is_empty() {
        return; // no FROM: everything is a one-time filter already
    }
    let mut once: Vec<BExpr> = Vec::new();
    let mut take = |list: &mut Vec<BExpr>| {
        let (consts, rest): (Vec<_>, Vec<_>) =
            std::mem::take(list).into_iter().partition(|c| !has_cols(c));
        once.extend(consts);
        *list = rest;
    };
    for src in &mut plan.sources {
        take(&mut src.filters);
        if src.kind == JoinKind::Inner {
            take(&mut src.on);
        }
    }
    add_one_time(plan, once);
}

fn add_one_time(plan: &mut SelectPlan, conds: Vec<BExpr>) {
    for c in conds {
        plan.const_filter = Some(match plan.const_filter.take() {
            None => c,
            Some(prev) => fold(BExpr::Bin(BinOp::And, Box::new(prev), Box::new(c))),
        });
    }
}

// --------------------------------------------------- 4. equivalence classes

fn find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// An equality the classes are built from: two columns, or a column and
/// a non-NULL constant, of the same type (`Value` equality is SQL `=`
/// only then).
enum Equality {
    Cols(usize, usize),
    Const(usize, Value),
}

fn equality(e: &BExpr, types: &[DataType]) -> Option<Equality> {
    let BExpr::Bin(BinOp::Eq, l, r) = e else {
        return None;
    };
    match (&**l, &**r) {
        (BExpr::Col(a), BExpr::Col(b)) if types[*a] == types[*b] => Some(Equality::Cols(*a, *b)),
        (BExpr::Col(a), BExpr::Const(v)) | (BExpr::Const(v), BExpr::Col(a))
            if v.data_type() == Some(types[*a]) =>
        {
            Some(Equality::Const(*a, v.clone()))
        }
        _ => None,
    }
}

/// Columns made equal by `=` conditions on the whole row form classes;
/// a class with a constant fixes every member: `a.x = b.y AND b.y = 5` is
/// `a.x = 5 AND b.y = 5`. The rewrite replaces the class's equalities by
/// one `member = constant` per member, at the member's table, so every
/// table can use its index and the estimate counts each fact once. Two
/// different constants in one class (`x = 5 AND x = 6`) make the query
/// empty. Classes without a constant are left as written (exercise).
fn equivalence_classes(plan: &mut SelectPlan, types: &[DataType]) {
    let n = plan.width;
    let mut parent: Vec<usize> = (0..n).collect();
    let mut seen = vec![false; n];
    // Only conditions on the whole row, and only on inner tables (a
    // LEFT JOIN's columns may be NULL-extended; any equality on them in
    // WHERE would have made it inner, step 2).
    let inner: Vec<bool> = {
        let mut v = vec![false; n];
        for s in &plan.sources {
            if s.kind == JoinKind::Inner {
                for c in own_cols(s) {
                    v[c] = true;
                }
            }
        }
        v
    };
    let whole_row = |s: &Source| {
        let on: &[BExpr] = if s.kind == JoinKind::Inner {
            &s.on
        } else {
            &[]
        };
        on.iter().chain(&s.filters).cloned().collect::<Vec<_>>()
    };
    let mut consts: Vec<(usize, Value)> = Vec::new();
    for s in &plan.sources {
        for c in whole_row(s) {
            match equality(&c, types) {
                Some(Equality::Cols(a, b)) if inner[a] && inner[b] => {
                    seen[a] = true;
                    seen[b] = true;
                    let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
                    parent[ra.max(rb)] = ra.min(rb);
                }
                Some(Equality::Const(a, v)) if inner[a] => {
                    seen[a] = true;
                    consts.push((a, v));
                }
                _ => {}
            }
        }
    }
    // The constant of each class (the first one written), and whether a
    // class has two different ones.
    let mut class_const: Vec<Option<Value>> = vec![None; n];
    let mut contradiction = false;
    for (a, v) in consts {
        let r = find(&mut parent, a);
        match &class_const[r] {
            None => class_const[r] = Some(v),
            Some(w) if *w != v => contradiction = true,
            Some(_) => {}
        }
    }
    if contradiction {
        add_one_time(plan, vec![FALSE]);
        return;
    }
    let fixed = |parent: &mut [usize], c: usize| class_const[find(parent, c)].is_some();
    // Drop the equalities of fixed classes, wherever they are.
    for s in &mut plan.sources {
        let inner_src = s.kind == JoinKind::Inner;
        for (is_on, list) in [(true, &mut s.on), (false, &mut s.filters)] {
            if is_on && !inner_src {
                continue;
            }
            list.retain(|c| match equality(c, types) {
                Some(Equality::Cols(a, b)) if inner[a] && inner[b] => !fixed(&mut parent, a),
                Some(Equality::Const(a, _)) if inner[a] => !fixed(&mut parent, a),
                _ => true,
            });
        }
    }
    // One `member = constant` per member, at the member's table.
    for c in 0..n {
        if !seen[c] {
            continue;
        }
        let r = find(&mut parent, c);
        if let Some(v) = &class_const[r] {
            let cond = BExpr::Bin(
                BinOp::Eq,
                Box::new(BExpr::Col(c)),
                Box::new(BExpr::Const(v.clone())),
            );
            let src = plan
                .sources
                .iter_mut()
                .rfind(|s| s.offset <= c)
                .expect("a column of some table");
            src.filters.push(cond);
        }
    }
}

// ----------------------------------------------------------- 5. join removal

/// Columns the query reads outside `skip`'s own ON clause.
fn used_cols(plan: &SelectPlan, skip: usize) -> Vec<bool> {
    let mut used = vec![false; plan.width];
    let mut mark = |e: &BExpr| visit_cols(e, &mut |i| used[i] = true);
    match &plan.agg {
        // A grouped query's outputs, HAVING and ORDER BY refer to the
        // aggregated row; its inputs are the groups and the aggregates.
        Some(a) => {
            a.group_by.iter().for_each(&mut mark);
            a.aggs
                .iter()
                .filter_map(|g| g.arg.as_ref())
                .for_each(&mut mark);
        }
        None => {
            plan.outputs.iter().for_each(&mut mark);
            for (k, _) in &plan.order {
                if let SortKey::Expr(e) = k {
                    mark(e);
                }
            }
        }
    }
    for (j, s) in plan.sources.iter().enumerate() {
        if j != skip {
            s.on.iter().for_each(&mut mark);
        }
        s.filters.iter().for_each(&mut mark);
    }
    used
}

/// `a LEFT JOIN b ON b.id = a.b_id` where `b.id` is unique and no column
/// of `b` is used anywhere else: every `a` row comes out exactly once,
/// matched or not, with nothing of `b` in it. The join does nothing, so
/// it is dropped (PostgreSQL's join removal, `analyzejoins.c`). From the
/// last join back: removing one may leave an earlier one unused.
fn remove_joins(plan: &mut SelectPlan) {
    let mut k = plan.sources.len();
    while k > 1 {
        k -= 1;
        let s = &plan.sources[k];
        if s.kind != JoinKind::Left {
            continue;
        }
        let own = own_cols(s);
        if used_cols(plan, k)[own.clone()].iter().any(|&u| u) {
            continue;
        }
        if unique_on(s) {
            plan.sources.remove(k);
        }
    }
}

/// Whether `s`'s ON clause fixes a unique key of its table (the primary
/// key or a unique index, every column) to values from outside `s`:
/// then each row from before `s` matches at most one row of it.
fn unique_on(s: &Source) -> bool {
    let own = own_cols(s);
    // Columns of `s` fixed by the ON clause to something not from `s`.
    let mut bound: Vec<usize> = Vec::new();
    for c in &s.on {
        if let BExpr::Bin(BinOp::Eq, l, r) = c {
            for (x, y) in [(l, r), (r, l)] {
                if let BExpr::Col(i) = **x {
                    let mut outside = true;
                    visit_cols(y, &mut |j| outside &= !own.contains(&j));
                    if own.contains(&i) && outside {
                        bound.push(i - s.offset);
                    }
                }
            }
        }
    }
    let t = &s.table;
    let covers = |cols: &[usize]| !cols.is_empty() && cols.iter().all(|c| bound.contains(c));
    covers(&t.pk) || t.indexes.iter().any(|ix| ix.unique && covers(&ix.columns))
}

// ------------------------------------------------- 6. unique semi-joins

/// A semi-join passes an outer row once if it has a match; an inner join
/// passes it once per match. With at most one match (a unique key fixed
/// by the ON clause) they are the same, and an inner join may be
/// reordered: `orders WHERE cust_id IN (SELECT id FROM customers WHERE
/// region = 3)` can start from the 40 customers and probe the orders
/// index, as the JOIN written by hand would. The subquery's columns are
/// not visible outside it, so the extra columns change no output. (Not
/// for anti-joins: an inner join cannot express "no match".)
fn unique_semi_joins(plan: &mut SelectPlan) {
    for k in 1..plan.sources.len() {
        if plan.sources[k].kind == JoinKind::Semi && unique_on(&plan.sources[k]) {
            plan.sources[k].kind = JoinKind::Inner;
        }
    }
}
