//! Cost model: how much work a plan does, in one unit = reading one row in
//! a full scan of a cached table. The planner compares the costs of the
//! access paths it can use and keeps the cheapest; `EXPLAIN` shows the same
//! numbers, computed by the same functions.
//!
//! Like PostgreSQL's `costsize.c`, two kinds of work are counted:
//!
//! - CPU per row: decode a row, check each condition, step through an
//!   index entry, descend a B+tree to find a row by its key;
//! - pages that are not in the page cache and must be read from the file
//!   (`pread`, checksum, cache insert). A table that fits in the cache is
//!   assumed warm: the cost of a page then is CPU, already in the row cost.
//!
//! The constants were measured with `examples/cost_calibrate.rs` on Linux
//! (docs/loopdb/17-cost-model.md has the numbers and how to rerun it).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use super::ast::{BinOp, JoinKind};
use super::catalog::{self, TableDef};
use super::plan::{Access, BExpr, SelectPlan};
use super::stats::{Estimator, TableStats, DEFAULT_NUM_DISTINCT, DEFAULT_ROWS};
use super::value::DataType;
use super::value::Value;
use crate::error::Result;
use crate::store::PageRead;

/// Statistics of the tables in a plan, by table name.
pub type Stats = HashMap<String, Arc<TableStats>>;

// --------------------------------------------------------------- constants

/// Read and decode one row of a cached page, in key order.
pub const ROW: f64 = 0.8;
/// Evaluate one condition on a row.
pub const OPERATOR: f64 = 0.2;
/// Step to the next entry of a secondary index.
pub const INDEX_ENTRY: f64 = 0.5;
/// One level of a B+tree descent (binary search in a cached page).
pub const DESCENT_LEVEL: f64 = 2.5;
/// A page missing from the cache, read during a scan in key order.
pub const SEQ_PAGE_MISS: f64 = 160.0;
/// A page missing from the cache, read to find one row by its key.
pub const RANDOM_PAGE_MISS: f64 = 170.0;
/// Sorting: per row, per log2 of the row count (materialize + compare).
pub const SORT: f64 = 0.2;
/// Added to a path the session disabled (`SET enable_seqscan = off`):
/// PostgreSQL's `disable_cost`. Not infinite, so a query that has no other
/// path still runs.
pub const DISABLED: f64 = 1e10;

/// Rows per leaf page assumed when the page count is unknown (statistics
/// written before version 2, or a table never analyzed).
const ROWS_PER_PAGE_GUESS: f64 = 50.0;
/// Children per internal page: 8 KiB of short keys.
const FANOUT: f64 = 300.0;
/// Entries per secondary-index leaf page (key + primary key, no row).
const INDEX_ENTRIES_PER_PAGE: f64 = 200.0;

/// What the session lets the planner use, and how big its cache is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub enable_seqscan: bool,
    pub enable_indexscan: bool,
    pub enable_sort: bool,
    /// Pages the shared cache holds (PostgreSQL's `effective_cache_size`).
    pub cache_pages: u64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            enable_seqscan: true,
            enable_indexscan: true,
            enable_sort: true,
            cache_pages: 4096,
        }
    }
}

// ---------------------------------------------------------------- estimates

/// Column statistics for every position of the combined row of `tables`.
pub fn estimator<'a, 'b>(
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

pub fn table_rows(stats: &Stats, t: &TableDef) -> f64 {
    stats.get(&t.name).map_or(DEFAULT_ROWS, |s| s.rows as f64)
}

/// Leaf pages of the table: measured by ANALYZE, else guessed from rows.
pub fn table_pages(stats: &Stats, t: &TableDef) -> f64 {
    match stats.get(&t.name) {
        Some(s) if s.pages > 0 => s.pages as f64,
        _ => (table_rows(stats, t) / ROWS_PER_PAGE_GUESS).ceil().max(1.0),
    }
}

/// Levels of a B+tree with `leaves` leaf pages (a single leaf is level 1).
pub fn depth(leaves: f64) -> f64 {
    if leaves <= 1.0 {
        1.0
    } else {
        1.0 + (leaves.ln() / FANOUT.ln()).ceil()
    }
}

/// Fraction of page reads that miss the cache when reading a table of
/// `pages` pages. A table that fits is assumed resident. A larger one keeps
/// only `cache / pages` of itself cached at best (the cache is shared, so
/// this is optimistic; PostgreSQL makes the same simplification with
/// `effective_cache_size`).
pub fn miss_fraction(pages: f64, cache_pages: u64) -> f64 {
    let cache = cache_pages as f64;
    if pages <= cache {
        0.0
    } else {
        1.0 - cache / pages
    }
}

/// The access path's conditions as expressions over the combined row: an
/// index scan on `a = 5 AND b >= 2` filters exactly like that WHERE clause.
pub fn access_conds(t: &TableDef, offset: usize, access: &Access) -> Vec<BExpr> {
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
pub fn unique_lookup(t: &TableDef, access: &Access) -> bool {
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

/// `conds` without the ones the access path already applies.
fn extra_conds<'c>(used: &[BExpr], conds: &'c [BExpr]) -> Vec<&'c BExpr> {
    conds
        .iter()
        .filter(|c| !used.iter().any(|u| same_condition(u, c)))
        .collect()
}

/// Rows one scan of `t` returns: in a join, per row of the outer side.
pub fn scan_rows(
    e: &Estimator,
    stats: &Stats,
    t: &TableDef,
    offset: usize,
    access: &Access,
    conds: &[BExpr],
) -> f64 {
    // The planner keeps a condition it turned into the access path among
    // the filters too (the executor checks it again, harmlessly). Counted
    // twice it would square the selectivity: `ON a.id = b.a_id` as 1/1000
    // twice is a million times too few rows.
    let used = access_conds(t, offset, access);
    let mut all: Vec<&BExpr> = used.iter().collect();
    all.extend(extra_conds(&used, conds));
    let rows = table_rows(stats, t) * e.conjuncts(&all);
    if unique_lookup(t, access) {
        rows.min(1.0)
    } else {
        rows
    }
}

/// Rows the access path itself visits, before the other filters.
fn visited_rows(e: &Estimator, stats: &Stats, t: &TableDef, offset: usize, access: &Access) -> f64 {
    let used = access_conds(t, offset, access);
    let refs: Vec<&BExpr> = used.iter().collect();
    let rows = table_rows(stats, t) * e.conjuncts(&refs);
    if unique_lookup(t, access) {
        rows.min(1.0)
    } else {
        rows
    }
}

/// `a op b` and `b flip(op) a` are one condition.
pub fn same_condition(x: &BExpr, y: &BExpr) -> bool {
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
pub fn group_rows(e: &Estimator, group_by: &[BExpr], input: f64) -> f64 {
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

pub fn const_int(e: &Option<BExpr>) -> Option<f64> {
    match e {
        Some(BExpr::Const(Value::Int(n))) => Some((*n).max(0) as f64),
        _ => None,
    }
}

/// Rows a LIMIT/OFFSET lets through out of `rows`.
pub fn limited_rows(limit: &Option<BExpr>, offset: &Option<BExpr>, rows: f64) -> f64 {
    let after_offset = (rows - const_int(offset).unwrap_or(0.0)).max(0.0);
    match (limit, const_int(limit)) {
        (None, _) => after_offset,
        (Some(_), Some(n)) => n.min(after_offset),
        // `LIMIT $1`: PostgreSQL assumes 10% of the rows.
        (Some(_), None) => after_offset * 0.1,
    }
}

/// Fraction of its input a streaming plan reads before LIMIT stops it.
pub fn limit_fraction(limit: &Option<BExpr>, offset: &Option<BExpr>, rows: f64) -> f64 {
    if limit.is_none() || rows <= 0.0 {
        return 1.0;
    }
    let needed = limited_rows(limit, offset, rows) + const_int(offset).unwrap_or(0.0);
    (needed / rows).clamp(0.0, 1.0)
}

// -------------------------------------------------------------------- costs

/// Cost of a node: `startup` before the first row, `total` for all rows
/// (PostgreSQL's two numbers). A LIMIT that stops after a fraction `f` of
/// the rows costs `startup + f * (total - startup)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cost {
    pub startup: f64,
    pub total: f64,
}

impl Cost {
    pub fn partial(&self, fraction: f64) -> f64 {
        self.startup + fraction * (self.total - self.startup)
    }
}

/// One scan of `t` through `access`, checking `conds` (ON + filters) on
/// every visited row. In a join this is the cost per outer row.
pub fn scan_cost(
    e: &Estimator,
    stats: &Stats,
    settings: &Settings,
    t: &TableDef,
    offset: usize,
    access: &Access,
    conds: &[BExpr],
) -> Cost {
    let pages = table_pages(stats, t);
    let rows = table_rows(stats, t);
    let miss = miss_fraction(pages, settings.cache_pages);
    let per_row = ROW + OPERATOR * conds.len() as f64;
    let mut cost = match access {
        Access::FullScan => {
            let total = rows * per_row + pages * miss * SEQ_PAGE_MISS;
            Cost {
                startup: 0.0,
                total,
            }
        }
        Access::Key { index: None, .. } => {
            let visited = visited_rows(e, stats, t, offset, access);
            let startup = depth(pages) * DESCENT_LEVEL;
            let pages_read = (visited / rows.max(1.0) * pages).ceil().max(1.0);
            Cost {
                startup,
                total: startup + visited * per_row + pages_read * miss * SEQ_PAGE_MISS,
            }
        }
        Access::Key { index: Some(_), .. } => {
            // Every index entry costs a lookup of its row by primary key:
            // a descent through the table's tree, landing on a page in
            // primary-key order, not index order, so a page at random.
            let visited = visited_rows(e, stats, t, offset, access);
            let index_pages = (rows / INDEX_ENTRIES_PER_PAGE).ceil().max(1.0);
            let startup = depth(index_pages) * DESCENT_LEVEL;
            let lookup = depth(pages) * DESCENT_LEVEL + miss * RANDOM_PAGE_MISS;
            Cost {
                startup,
                total: startup + visited * (INDEX_ENTRY + lookup + per_row),
            }
        }
    };
    let disabled = match access {
        Access::FullScan => !settings.enable_seqscan,
        Access::Key { .. } => !settings.enable_indexscan,
    };
    if disabled {
        cost.startup += DISABLED;
        cost.total += DISABLED;
    }
    cost
}

/// Sorting `rows` rows (all of them are read before the first comes out).
pub fn sort_cost(rows: f64, settings: &Settings) -> f64 {
    let n = rows.max(1.0);
    let c = n * n.log2().max(1.0) * SORT;
    if settings.enable_sort {
        c
    } else {
        c + DISABLED
    }
}

/// Hash aggregation: evaluate the group keys and aggregate arguments once
/// per input row.
pub fn agg_cost(input: f64, exprs: usize) -> f64 {
    input * OPERATOR * exprs.max(1) as f64
}

// ------------------------------------------------------------------ queries

/// Rows and cost of every node of a SELECT, bottom-up. `EXPLAIN` prints
/// these; the planner compares the `top` cost of the plans it considers.
#[derive(Debug, Clone)]
pub struct SelectCosts {
    /// One scan of `sources[k]` (per outer row in a join).
    pub per_loop_rows: Vec<f64>,
    pub per_loop_cost: Vec<Cost>,
    /// `sources[..=k]` joined.
    pub joined_rows: Vec<f64>,
    pub joined_cost: Vec<Cost>,
    pub agg: Option<(f64, Cost)>,
    pub sort: Option<(f64, Cost)>,
    pub limit: Option<(f64, Cost)>,
    pub top_rows: f64,
    pub top: Cost,
}

pub fn select_costs(s: &SelectPlan, stats: &Stats, settings: &Settings) -> SelectCosts {
    let e = estimator(stats, s.sources.iter().map(|src| &src.table));
    let mut c = SelectCosts {
        per_loop_rows: Vec::new(),
        per_loop_cost: Vec::new(),
        joined_rows: Vec::new(),
        joined_cost: Vec::new(),
        agg: None,
        sort: None,
        limit: None,
        top_rows: 1.0,
        top: Cost {
            startup: 0.0,
            total: 0.0,
        },
    };
    for src in &s.sources {
        let mut conds = src.on.clone();
        conds.extend(src.filters.iter().cloned());
        let r = scan_rows(&e, stats, &src.table, src.offset, &src.access, &conds);
        let one = scan_cost(
            &e,
            stats,
            settings,
            &src.table,
            src.offset,
            &src.access,
            &conds,
        );
        let (rows, cost) = match (c.joined_rows.last(), c.joined_cost.last()) {
            (Some(&outer), Some(&oc)) => {
                let rows = match src.kind {
                    JoinKind::Inner => outer * r,
                    // Every outer row comes out at least once.
                    JoinKind::Left => (outer * r).max(outer),
                };
                // Nested loop: the inner side is scanned once per outer row.
                let cost = Cost {
                    startup: oc.startup + one.startup,
                    total: oc.total + outer * one.total,
                };
                (rows, cost)
            }
            _ => (r, one),
        };
        c.per_loop_rows.push(r);
        c.per_loop_cost.push(one);
        c.joined_rows.push(rows);
        c.joined_cost.push(cost);
    }
    let mut rows = c.joined_rows.last().copied().unwrap_or(1.0);
    let mut cost = c.joined_cost.last().copied().unwrap_or(Cost {
        startup: 0.0,
        total: 0.0,
    });
    if let Some(a) = &s.agg {
        let groups = group_rows(&e, &a.group_by, rows);
        let total = cost.total + agg_cost(rows, a.group_by.len() + a.aggs.len());
        cost = Cost {
            startup: total, // every input row is read before the first group
            total,
        };
        rows = groups;
        c.agg = Some((rows, cost));
    }
    if s.sort_needed {
        let total = cost.total + sort_cost(rows, settings);
        cost = Cost {
            startup: total,
            total,
        };
        c.sort = Some((rows, cost));
    }
    if s.limit.is_some() || s.offset.is_some() {
        let out = limited_rows(&s.limit, &s.offset, rows);
        // A LIMIT stops its input early: startup + a fraction of the
        // rest. Above an aggregate or a sort that rest is 0 (their startup
        // is their total), so the LIMIT saves nothing there, as it should.
        let fraction = limit_fraction(&s.limit, &s.offset, rows);
        cost = Cost {
            startup: cost.startup,
            total: cost.partial(fraction),
        };
        rows = out;
        c.limit = Some((rows, cost));
    }
    c.top_rows = rows;
    c.top = cost;
    c
}

// -------------------------------------------------------- per-session state

/// What the planner needs besides the statement: the session's settings
/// and its cache of decoded statistics.
#[derive(Debug, Default)]
pub struct PlanEnv {
    pub settings: Settings,
    pub stats: StatsCache,
}

/// Decoded statistics, per session, keyed by the stats' stamp.
///
/// Decoding a table's MCVs and histograms (hundreds of values, many of
/// them strings) took about 29 µs, and reading the encoded chunks another
/// 12 µs, against 6 µs for a whole short range query. So every plan reads
/// only the stamp (`catalog::get_stats_stamp`, a hash of the encoded
/// statistics, one point read) in its own snapshot, and reads and decodes
/// the statistics only when the stamp differs from the cached one. A new
/// ANALYZE, a DROP or a rolled-back ANALYZE all show up as another stamp
/// or none, so a cached entry is never used for another table state.
#[derive(Debug, Default)]
pub struct StatsCache {
    map: RefCell<HashMap<String, CachedStats>>,
}

#[derive(Debug)]
struct CachedStats {
    types: Vec<DataType>,
    stamp: u64,
    stats: Option<Arc<TableStats>>,
}

impl StatsCache {
    /// The statistics of `def` in `tx`'s snapshot.
    pub fn get(&self, tx: &impl PageRead, def: &TableDef) -> Result<Option<Arc<TableStats>>> {
        let types = def.types();
        let stamp = catalog::get_stats_stamp(tx, &def.name)?;
        if let (Some(stamp), Some(c)) = (stamp, self.map.borrow().get(&def.name)) {
            if c.stamp == stamp && c.types == types {
                return Ok(c.stats.clone());
            }
        }
        let Some(bytes) = catalog::get_stats_bytes(tx, &def.name)? else {
            return Ok(None);
        };
        let stats = TableStats::decode(&bytes, &types)?.map(Arc::new);
        // Statistics written before stamps existed have none: not cached,
        // read and decoded on every plan until the table's next ANALYZE.
        if let Some(stamp) = stamp {
            self.map.borrow_mut().insert(
                def.name.clone(),
                CachedStats {
                    types,
                    stamp,
                    stats: stats.clone(),
                },
            );
        }
        Ok(stats)
    }
}
