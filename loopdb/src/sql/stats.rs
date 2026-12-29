//! Planner statistics: what `ANALYZE` collects, and how a condition becomes
//! a row estimate. Modeled on PostgreSQL's `pg_statistic` and `selfuncs.c`.
//!
//! Per table: the row count. Per column:
//! - `null_frac`: fraction of rows that are NULL (exact: counted on every row);
//! - `ndv`: number of distinct non-NULL values (estimated from a sample);
//! - `mcv`: the most common values and the fraction of all rows each holds;
//! - `histogram`: equi-depth bucket bounds over the values that are *not*
//!   MCVs: each bucket holds about the same number of rows.
//!
//! Why both MCV and histogram: a histogram with equal-height buckets cannot
//! describe one value that holds 40% of the rows (it would spill over many
//! buckets and blur everything around it). Pulling the frequent values out
//! first leaves the histogram the "flat" rest, where it works well.
//!
//! `ANALYZE` reads every row but keeps a uniform random sample of at most
//! `SAMPLE_ROWS` (reservoir sampling); MCVs, histogram and `ndv` come from the
//! sample. See docs/loopdb/16-statistics.md.

use std::cmp::Ordering;

use super::ast::BinOp;
use super::plan::BExpr;
use super::value::{decode_row, encode_row, DataType, Reader, Value};
use crate::error::{Error, Result};

/// MCV entries and histogram buckets per column (PostgreSQL's
/// `default_statistics_target`).
pub const STATS_TARGET: usize = 100;
/// Rows kept in the sample: 300 × target, PostgreSQL's choice. With this
/// size the histogram bounds are within a few percent of the truth with
/// high probability, whatever the table size (Chaudhuri, Motwani,
/// Narasayya, "Random sampling for histogram construction", 1998).
pub const SAMPLE_ROWS: usize = 300 * STATS_TARGET;

// The guesses PostgreSQL makes when it knows nothing (utils/selfuncs.h).
pub const DEFAULT_EQ_SEL: f64 = 0.005;
pub const DEFAULT_INEQ_SEL: f64 = 1.0 / 3.0;
pub const DEFAULT_RANGE_INEQ_SEL: f64 = 0.005;
pub const DEFAULT_MATCH_SEL: f64 = 0.005;
pub const DEFAULT_NUM_DISTINCT: f64 = 200.0;
/// Rows assumed for a table never analyzed. PostgreSQL derives it from the
/// table's size on disk; loopdb does not track that yet.
pub const DEFAULT_ROWS: f64 = 1000.0;

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnStats {
    pub null_frac: f64,
    pub ndv: f64,
    /// Most common values, most frequent first, with the fraction of *all*
    /// rows (NULLs included) that hold each.
    pub mcv: Vec<(Value, f64)>,
    /// Ascending bucket bounds; `n + 1` bounds make `n` buckets. Empty when
    /// fewer than two distinct values are left after the MCVs.
    pub histogram: Vec<Value>,
}

impl ColumnStats {
    fn mcv_total(&self) -> f64 {
        self.mcv.iter().map(|(_, f)| f).sum()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableStats {
    pub rows: u64,
    /// Leaf pages of the table's B+tree (the pages a full scan reads), for
    /// the cost model. 0 = unknown (statistics written before version 2).
    pub pages: u64,
    pub columns: Vec<ColumnStats>,
}

// ------------------------------------------------------------------ storage

fn put_values(out: &mut Vec<u8>, values: &[Value]) {
    let bytes = encode_row(values);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&bytes);
}

fn get_values(r: &mut Reader, ty: DataType) -> Result<Vec<Value>> {
    let len = r.u32()? as usize;
    let bytes = r.take(len)?;
    let n = if bytes.len() >= 2 {
        u16::from_le_bytes([bytes[0], bytes[1]]) as usize
    } else {
        0
    };
    decode_row(bytes, &vec![ty; n])
}

impl TableStats {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![2u8]; // format version
        out.extend_from_slice(&self.rows.to_le_bytes());
        out.extend_from_slice(&self.pages.to_le_bytes());
        out.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for c in &self.columns {
            out.extend_from_slice(&c.null_frac.to_le_bytes());
            out.extend_from_slice(&c.ndv.to_le_bytes());
            let (vals, freqs): (Vec<Value>, Vec<f64>) = c.mcv.iter().cloned().unzip();
            put_values(&mut out, &vals);
            for f in freqs {
                out.extend_from_slice(&f.to_le_bytes());
            }
            put_values(&mut out, &c.histogram);
        }
        out
    }

    /// `types`: the table's column types (values are stored without them,
    /// like rows). `None` if the statistics are of another shape than the
    /// table: they are then ignored, not an error.
    pub fn decode(bytes: &[u8], types: &[DataType]) -> Result<Option<TableStats>> {
        let mut r = Reader::new(bytes);
        // Version 1 (before the cost model) had no page count.
        let version = r.u8()?;
        if version != 1 && version != 2 {
            return Err(Error::Corrupt("unknown statistics version".into()));
        }
        let rows = r.u64()?;
        let pages = if version >= 2 { r.u64()? } else { 0 };
        let n = r.u16()? as usize;
        if n != types.len() {
            return Ok(None);
        }
        let f64_of = |r: &mut Reader| -> Result<f64> { Ok(f64::from_bits(r.u64()?)) };
        let mut columns = Vec::with_capacity(n);
        for &ty in types {
            let null_frac = f64_of(&mut r)?;
            let ndv = f64_of(&mut r)?;
            let vals = get_values(&mut r, ty)?;
            let mut mcv = Vec::with_capacity(vals.len());
            for v in vals {
                mcv.push((v, f64_of(&mut r)?));
            }
            let histogram = get_values(&mut r, ty)?;
            columns.push(ColumnStats {
                null_frac,
                ndv,
                mcv,
                histogram,
            });
        }
        // Bytes left over mean the chunks of two ANALYZE runs got mixed:
        // say so rather than plan with half of each.
        if !r.at_end() {
            return Err(Error::Corrupt("trailing bytes in statistics".into()));
        }
        Ok(Some(TableStats {
            rows,
            pages,
            columns,
        }))
    }
}

// --------------------------------------------------------------- collection

/// Reads every row once; keeps exact row and NULL counts and a uniform
/// sample (Algorithm R: row `k` replaces a random sample slot with
/// probability `SAMPLE_ROWS / k`, so every row ends up in the sample with
/// the same probability).
pub struct Collector {
    rows: u64,
    nulls: Vec<u64>,
    sample: Vec<Vec<Value>>,
    rng: u64,
    capacity: usize,
}

impl Collector {
    /// `seed` makes `ANALYZE` repeatable: the same table gives the same
    /// statistics, so a plan does not change between two runs by chance.
    pub fn new(columns: usize, seed: u64) -> Collector {
        Collector::with_capacity(columns, seed, SAMPLE_ROWS)
    }

    pub fn with_capacity(columns: usize, seed: u64, capacity: usize) -> Collector {
        Collector {
            rows: 0,
            nulls: vec![0; columns],
            sample: Vec::new(),
            rng: seed ^ 0x9E37_79B9_7F4A_7C15,
            capacity: capacity.max(1),
        }
    }

    fn next(&mut self) -> u64 {
        // splitmix64
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn add(&mut self, row: Vec<Value>) {
        self.rows += 1;
        for (n, v) in self.nulls.iter_mut().zip(&row) {
            if v.is_null() {
                *n += 1;
            }
        }
        if self.sample.len() < self.capacity {
            self.sample.push(row);
        } else {
            let j = self.next() % self.rows;
            if (j as usize) < self.capacity {
                self.sample[j as usize] = row;
            }
        }
    }

    pub fn finish(self) -> TableStats {
        let whole = self.rows as usize == self.sample.len();
        let columns = (0..self.nulls.len())
            .map(|c| {
                let values: Vec<Value> = self
                    .sample
                    .iter()
                    .map(|r| r[c].clone())
                    .filter(|v| !v.is_null())
                    .collect();
                column_stats(values, self.rows, self.nulls[c], whole)
            })
            .collect();
        TableStats {
            rows: self.rows,
            pages: 0, // set by the caller, who walks the tree
            columns,
        }
    }
}

/// `values`: the non-NULL values of the sample; `rows`/`nulls`: exact
/// counts over the whole table; `whole`: the sample is the whole table.
fn column_stats(mut values: Vec<Value>, rows: u64, nulls: u64, whole: bool) -> ColumnStats {
    let null_frac = if rows == 0 {
        0.0
    } else {
        nulls as f64 / rows as f64
    };
    let non_null = (rows - nulls) as f64;
    if values.is_empty() {
        return ColumnStats {
            null_frac,
            ndv: 0.0,
            mcv: Vec::new(),
            histogram: Vec::new(),
        };
    }
    values.sort_by(|a, b| a.sort_cmp(b));
    // Runs of equal values: (value, count), ascending.
    let mut runs: Vec<(Value, usize)> = Vec::new();
    for v in values {
        match runs.last_mut() {
            Some((last, n)) if last.sort_cmp(&v) == Ordering::Equal => *n += 1,
            _ => runs.push((v, 1)),
        }
    }
    let n = runs.iter().map(|(_, c)| c).sum::<usize>() as f64;
    let d = runs.len() as f64;
    let f1 = runs.iter().filter(|(_, c)| *c == 1).count() as f64;
    let ndv = if whole {
        d
    } else {
        // Haas & Stokes, "Estimating the number of classes in a finite
        // population" (1998), the "Duj1" estimator PostgreSQL uses:
        // n*d / (n - f1 + f1*n/N). When every sampled value appeared once
        // (f1 = d = n: most likely a unique column) it gives exactly N, so
        // no special case is needed (PostgreSQL stores -1, "as many as
        // rows", for that case so the count grows with the table).
        let est = n * d / (n - f1 + f1 * n / non_null);
        est.clamp(d, non_null)
    };

    // MCVs: all values if the sample saw every one and they fit; otherwise
    // those clearly more common than average (PostgreSQL: at least 1.25×
    // the average count, and at least twice).
    let mut by_count: Vec<&(Value, usize)> = runs.iter().collect();
    by_count.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.sort_cmp(&b.0)));
    let keep_all = runs.len() <= STATS_TARGET && (whole || ndv <= d);
    let min_count = (1.25 * n / ndv).max(2.0);
    let mcv_entries: Vec<&(Value, usize)> = by_count
        .into_iter()
        .filter(|(_, c)| keep_all || *c as f64 >= min_count)
        .take(STATS_TARGET)
        .collect();
    let scale = (1.0 - null_frac) / n; // sample count → fraction of all rows
    let mcv: Vec<(Value, f64)> = mcv_entries
        .iter()
        .map(|(v, c)| (v.clone(), *c as f64 * scale))
        .collect();

    // Histogram over the rest, equi-depth: bound k is the value at position
    // k/buckets of the sorted remaining values.
    let rest: Vec<&Value> = runs
        .iter()
        .filter(|(v, _)| !mcv.iter().any(|(m, _)| m.sort_cmp(v) == Ordering::Equal))
        .flat_map(|(v, c)| std::iter::repeat_n(v, *c))
        .collect();
    let rest_distinct = runs.len() - mcv.len();
    let mut histogram = Vec::new();
    if rest_distinct >= 2 {
        let buckets = STATS_TARGET.min(rest_distinct - 1);
        let last = rest.len() - 1;
        for k in 0..=buckets {
            histogram.push(rest[k * last / buckets].clone());
        }
    }
    ColumnStats {
        null_frac,
        ndv,
        mcv,
        histogram,
    }
}

// --------------------------------------------------------------- estimation

/// Where the planner's statistics come from: for each position of the
/// combined row, the statistics of that column, if its table was analyzed.
pub struct Estimator<'a> {
    pub columns: Vec<Option<&'a ColumnStats>>,
}

/// A position on the number line for interpolating inside a bucket.
/// Text maps its first 8 bytes, big-endian: the order of the numbers is the
/// order of the strings (byte-wise, as `String` compares), which is all
/// interpolation needs. (PostgreSQL's `convert_string_to_scalar` does the
/// same idea with more care for common prefixes.)
fn scalar(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::Bool(b) => Some(*b as u8 as f64),
        Value::Text(s) => {
            let mut b = [0u8; 8];
            for (d, s) in b.iter_mut().zip(s.as_bytes()) {
                *d = *s;
            }
            Some(u64::from_be_bytes(b) as f64)
        }
        Value::Null => None,
    }
}

/// Fraction of the histogram's population below `v`.
fn histogram_fraction(hist: &[Value], v: &Value) -> f64 {
    let buckets = (hist.len() - 1) as f64;
    if v.sort_cmp(&hist[0]) != Ordering::Greater {
        return 0.0;
    }
    if v.sort_cmp(&hist[hist.len() - 1]) != Ordering::Less {
        return 1.0;
    }
    // Last bound <= v: v is in bucket i = [hist[i], hist[i+1]).
    let i = hist.partition_point(|b| b.sort_cmp(v) != Ordering::Greater) - 1;
    let (lo, hi) = (&hist[i], &hist[i + 1]);
    let within = match (scalar(lo), scalar(hi), scalar(v)) {
        (Some(l), Some(h), Some(x)) if h > l => ((x - l) / (h - l)).clamp(0.0, 1.0),
        _ => 0.5,
    };
    (i as f64 + within) / buckets
}

fn eq_selectivity(c: &ColumnStats, v: &Value) -> f64 {
    if v.is_null() {
        return 0.0; // `x = NULL` is never true
    }
    if let Some((_, f)) = c.mcv.iter().find(|(m, _)| m.sort_cmp(v) == Ordering::Equal) {
        return *f;
    }
    // Not common: the rest of the rows, shared evenly by the other values.
    let others = (c.ndv - c.mcv.len() as f64).max(1.0);
    ((1.0 - c.null_frac - c.mcv_total()) / others).clamp(0.0, 1.0)
}

/// `x = ?` with a value unknown at planning time (a parameter, a column of
/// an outer table): the average value's share.
fn eq_unknown(c: &ColumnStats) -> f64 {
    ((1.0 - c.null_frac) / c.ndv.max(1.0)).clamp(0.0, 1.0)
}

/// `x op v`, op one of < <= > >=.
fn ineq_selectivity(c: &ColumnStats, op: BinOp, v: &Value) -> f64 {
    if v.is_null() {
        return 0.0;
    }
    let holds = |m: &Value| {
        let o = m.sort_cmp(v);
        match op {
            BinOp::Lt => o == Ordering::Less,
            BinOp::LtEq => o != Ordering::Greater,
            BinOp::Gt => o == Ordering::Greater,
            _ => o != Ordering::Less, // GtEq
        }
    };
    let mcv_part: f64 = c.mcv.iter().filter(|(m, _)| holds(m)).map(|(_, f)| f).sum();
    let rest = (1.0 - c.null_frac - c.mcv_total()).max(0.0);
    let hist_part = if c.histogram.len() >= 2 {
        let below = histogram_fraction(&c.histogram, v);
        match op {
            BinOp::Lt | BinOp::LtEq => below,
            _ => 1.0 - below,
        }
    } else if rest > 0.0 {
        DEFAULT_INEQ_SEL
    } else {
        0.0
    };
    (mcv_part + hist_part * rest).clamp(0.0, 1.0)
}

/// `Col(i) op other`, normalized so the column is on the left.
fn column_side(e: &BExpr) -> Option<(usize, BinOp, &BExpr)> {
    if let BExpr::Bin(op, l, r) = e {
        if op.is_comparison() {
            if let BExpr::Col(i) = **l {
                return Some((i, *op, r));
            }
            if let BExpr::Col(i) = **r {
                return Some((i, op.flip(), l));
            }
        }
    }
    None
}

impl Estimator<'_> {
    fn col(&self, i: usize) -> Option<&ColumnStats> {
        self.columns.get(i).copied().flatten()
    }

    /// Selectivity of a list of conjuncts (AND).
    ///
    /// Conjuncts are assumed independent (selectivities multiply), the
    /// classic simplification, with one exception PostgreSQL also makes:
    /// `x > a AND x < b` on the same column is a range, `P(x < b) - P(x <= a)`.
    /// Multiplying would treat it as two independent filters and badly
    /// underestimate it.
    pub fn conjuncts(&self, conds: &[&BExpr]) -> f64 {
        let mut sel = 1.0;
        // (column, lower-bound selectivity, upper-bound selectivity)
        let mut ranges: Vec<(usize, Option<f64>, Option<f64>)> = Vec::new();
        for c in conds {
            if let Some((i, op, BExpr::Const(v))) = column_side(c) {
                if matches!(op, BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq) {
                    let s = match self.col(i) {
                        Some(cs) => ineq_selectivity(cs, op, v),
                        None => DEFAULT_INEQ_SEL,
                    };
                    let lower = matches!(op, BinOp::Gt | BinOp::GtEq);
                    match ranges.iter_mut().find(|r| r.0 == i) {
                        Some(r) if lower && r.1.is_none() => r.1 = Some(s),
                        Some(r) if !lower && r.2.is_none() => r.2 = Some(s),
                        Some(_) => sel *= s,
                        None if lower => ranges.push((i, Some(s), None)),
                        None => ranges.push((i, None, Some(s))),
                    }
                    continue;
                }
            }
            sel *= self.selectivity(c);
        }
        for (i, lo, hi) in ranges {
            sel *= match (lo, hi) {
                (Some(lo), Some(hi)) => {
                    let c = self.col(i);
                    let null_frac = c.map_or(0.0, |c| c.null_frac);
                    // P(a < x < b) = P(x > a) + P(x < b) - P(x not NULL)
                    let s = lo + hi - (1.0 - null_frac);
                    // Bounds read off a histogram (or from MCVs that cover
                    // every row) are real; otherwise each was the 1/3 guess.
                    let informed = c.is_some_and(|c| {
                        c.histogram.len() >= 2 || 1.0 - c.null_frac - c.mcv_total() <= 1e-9
                    });
                    if s > 0.0 && informed {
                        s
                    } else if informed {
                        1e-10 // the range is empty (b <= a), or rounding
                    } else {
                        DEFAULT_RANGE_INEQ_SEL // two guesses: PostgreSQL's small default
                    }
                }
                (Some(s), None) | (None, Some(s)) => s,
                (None, None) => 1.0,
            };
        }
        sel.clamp(0.0, 1.0)
    }

    /// Selectivity of one boolean expression.
    pub fn selectivity(&self, e: &BExpr) -> f64 {
        match e {
            BExpr::Bin(BinOp::And, l, r) => self.conjuncts(&[l, r]),
            BExpr::Bin(BinOp::Or, l, r) => {
                let (a, b) = (self.selectivity(l), self.selectivity(r));
                a + b - a * b
            }
            BExpr::Not(x) => 1.0 - self.selectivity(x),
            BExpr::Const(Value::Bool(true)) => 1.0,
            BExpr::Const(Value::Bool(false)) | BExpr::Const(Value::Null) => 0.0,
            BExpr::Col(i) => match self.col(*i) {
                Some(c) => eq_selectivity(c, &Value::Bool(true)),
                None => 0.5,
            },
            BExpr::IsNull(x, negated) => {
                let s = match &**x {
                    BExpr::Col(i) => self.col(*i).map_or(DEFAULT_EQ_SEL, |c| c.null_frac),
                    _ => DEFAULT_EQ_SEL,
                };
                if *negated {
                    1.0 - s
                } else {
                    s
                }
            }
            BExpr::InList(x, list, negated) => {
                let one = |v: &BExpr| {
                    self.selectivity(&BExpr::Bin(BinOp::Eq, x.clone(), Box::new(v.clone())))
                };
                let s = list.iter().map(one).sum::<f64>().min(1.0);
                if *negated {
                    let null_frac = match &**x {
                        BExpr::Col(i) => self.col(*i).map_or(0.0, |c| c.null_frac),
                        _ => 0.0,
                    };
                    (1.0 - s - null_frac).max(0.0)
                } else {
                    s
                }
            }
            BExpr::Like(_, _, negated) => {
                if *negated {
                    1.0 - DEFAULT_MATCH_SEL
                } else {
                    DEFAULT_MATCH_SEL
                }
            }
            _ => match column_side(e) {
                Some((i, op, other)) => self.comparison(i, op, other),
                None => 0.5, // PostgreSQL's guess for an opaque boolean
            },
        }
        .clamp(0.0, 1.0)
    }

    fn comparison(&self, i: usize, op: BinOp, other: &BExpr) -> f64 {
        let stats = self.col(i);
        match (op, other, stats) {
            // Join clause: `a.x = b.y`. Each value of the side with fewer
            // distinct values matches 1/ndv of the other side (the
            // "containment" assumption of System R).
            (BinOp::Eq, BExpr::Col(j), _) => {
                let a = stats;
                let b = self.col(*j);
                match (a, b) {
                    (Some(a), Some(b)) => {
                        (1.0 - a.null_frac) * (1.0 - b.null_frac) / a.ndv.max(b.ndv).max(1.0)
                    }
                    (Some(c), None) | (None, Some(c)) => {
                        (1.0 - c.null_frac) / c.ndv.max(DEFAULT_NUM_DISTINCT)
                    }
                    (None, None) => 1.0 / DEFAULT_NUM_DISTINCT,
                }
            }
            (BinOp::Eq, BExpr::Const(v), Some(c)) => eq_selectivity(c, v),
            (BinOp::Eq, _, Some(c)) => eq_unknown(c),
            (BinOp::Eq, _, None) => DEFAULT_EQ_SEL,
            (BinOp::NotEq, _, _) => {
                let null_frac = stats.map_or(0.0, |c| c.null_frac);
                (1.0 - self.comparison(i, BinOp::Eq, other) - null_frac).max(0.0)
            }
            (_, BExpr::Const(v), Some(c)) => ineq_selectivity(c, op, v),
            _ => DEFAULT_INEQ_SEL,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(values: impl IntoIterator<Item = Value>, capacity: usize) -> TableStats {
        let mut c = Collector::with_capacity(1, 7, capacity);
        for v in values {
            c.add(vec![v]);
        }
        c.finish()
    }

    fn est(c: &ColumnStats) -> Estimator<'_> {
        Estimator {
            columns: vec![Some(c)],
        }
    }

    fn cmp(op: BinOp, v: i64) -> BExpr {
        BExpr::Bin(
            op,
            Box::new(BExpr::Col(0)),
            Box::new(BExpr::Const(Value::Int(v))),
        )
    }

    #[test]
    fn roundtrip() {
        let mut c = Collector::new(2, 1);
        for i in 0..500i64 {
            let t = if i % 7 == 0 {
                Value::Null
            } else {
                Value::Text(format!("v{}", i % 13))
            };
            c.add(vec![Value::Int(i), t]);
        }
        let mut s = c.finish();
        s.pages = 17;
        let types = [DataType::Int, DataType::Text];
        assert_eq!(
            TableStats::decode(&s.encode(), &types).unwrap(),
            Some(s.clone())
        );
        // Version 1 (written before the cost model): no page count, read
        // as unknown (0) rather than refused, so an upgrade keeps the
        // statistics of every table.
        let v2 = s.encode();
        let mut v1 = vec![1u8];
        v1.extend_from_slice(&v2[1..9]); // rows
        v1.extend_from_slice(&v2[17..]); // skip pages
        let old = TableStats::decode(&v1, &types).unwrap().unwrap();
        assert_eq!(old.pages, 0);
        assert_eq!(old.columns, s.columns);
        assert_eq!(old.rows, s.rows);
        let mut v3 = v2.clone();
        v3[0] = 3;
        assert!(TableStats::decode(&v3, &types).is_err());
        // Another shape: ignored.
        assert_eq!(
            TableStats::decode(&s.encode(), &[DataType::Int]).unwrap(),
            None
        );
        // Leftovers of an older, longer encoding: refused.
        let mut long = s.encode();
        long.push(0);
        assert!(TableStats::decode(&long, &types).is_err());
    }

    #[test]
    fn small_tables_are_described_exactly() {
        // 1000 rows, 10 values: all MCVs, frequencies exact; NULLs exact.
        let s = collect(
            (0..1100).map(|i| {
                if i < 100 {
                    Value::Null
                } else {
                    Value::Int(i % 10)
                }
            }),
            30_000,
        );
        let c = &s.columns[0];
        assert_eq!(s.rows, 1100);
        assert!((c.null_frac - 100.0 / 1100.0).abs() < 1e-12);
        assert_eq!(c.ndv, 10.0);
        assert_eq!(c.mcv.len(), 10);
        assert!(c.histogram.is_empty());
        assert!((est(c).selectivity(&cmp(BinOp::Eq, 3)) - 100.0 / 1100.0).abs() < 1e-12);
        assert_eq!(est(c).selectivity(&cmp(BinOp::Eq, 42)), 0.0);
        // `x <> 3` holds for neither the 3s nor the NULLs.
        let ne = est(c).selectivity(&cmp(BinOp::NotEq, 3));
        assert!((ne - 900.0 / 1100.0).abs() < 1e-12, "{ne}");
        // IN adds up its values.
        let list = (1..=3).map(|v| BExpr::Const(Value::Int(v))).collect();
        let in3 = BExpr::InList(Box::new(BExpr::Col(0)), list, false);
        assert!((est(c).selectivity(&in3) - 300.0 / 1100.0).abs() < 1e-12);
        // `x = NULL` is never true, NULL rows or not.
        let eq_null = BExpr::Bin(
            BinOp::Eq,
            Box::new(BExpr::Col(0)),
            Box::new(BExpr::Const(Value::Null)),
        );
        assert_eq!(est(c).selectivity(&eq_null), 0.0);
    }

    /// The estimator from a sample: a column with 5000 values, each 20 times
    /// (100k rows), sampled at 10k; and a unique column.
    #[test]
    fn distinct_counts_from_a_sample() {
        let s = collect((0..100_000i64).map(|i| Value::Int(i % 5000)), 10_000);
        let ndv = s.columns[0].ndv;
        // The sample sees about 4390 of the 5000 values (1 - 0.9^20 each);
        // Duj1 corrects that to about 5000.
        assert!((4700.0..5300.0).contains(&ndv), "ndv {ndv}");
        let s = collect((0..100_000i64).map(Value::Int), 10_000);
        assert_eq!(s.columns[0].ndv, 100_000.0);
    }

    #[test]
    fn skew_goes_to_mcvs_and_the_rest_to_the_histogram() {
        // 40% of rows are 0; the rest uniform over 1..=10000.
        let s = collect(
            (0..50_000i64).map(|i| Value::Int(if i % 5 < 2 { 0 } else { 1 + i % 10_000 })),
            30_000,
        );
        let c = &s.columns[0];
        assert_eq!(c.mcv[0].0, Value::Int(0));
        assert!((c.mcv[0].1 - 0.4).abs() < 0.02, "{:?}", c.mcv[0]);
        assert!(c.histogram.len() > 50);
        assert!(c
            .histogram
            .windows(2)
            .all(|w| w[0].sort_cmp(&w[1]) != Ordering::Greater));
        let e = est(c);
        let close = |got: f64, want: f64| (got - want).abs() < 0.03;
        assert!(close(e.selectivity(&cmp(BinOp::Eq, 0)), 0.4));
        // x < 5000: all the zeros plus about half of the rest.
        assert!(
            close(e.selectivity(&cmp(BinOp::Lt, 5000)), 0.4 + 0.3),
            "{}",
            e.selectivity(&cmp(BinOp::Lt, 5000))
        );
        assert!(close(e.selectivity(&cmp(BinOp::GtEq, 5000)), 0.3));
    }

    /// A value 20 times as common as average is an MCV even though it holds
    /// only 0.2% of the rows: what matters is "more common than the rest".
    #[test]
    fn a_moderately_common_value_is_an_mcv() {
        let values = (0..20_000i64)
            .map(|i| Value::Int(1 + i % 10_000))
            .chain((0..40).map(|_| Value::Int(5)));
        let s = collect(values, 30_000);
        let c = &s.columns[0];
        assert_eq!(c.mcv[0].0, Value::Int(5));
        let want = 42.0 / 20_040.0;
        assert!((est(c).selectivity(&cmp(BinOp::Eq, 5)) - want).abs() < 1e-9);
        // Every other value: 2 rows each.
        let other = est(c).selectivity(&cmp(BinOp::Eq, 6)) * 20_040.0;
        assert!((other - 2.0).abs() < 0.01, "{other}");
    }

    /// A value that is not an MCV shares what the MCVs leave with the other
    /// non-MCV values only: 10 values, 5 MCVs of 10% each, so each of the
    /// other 5 holds 10% too (not 5%).
    #[test]
    fn the_rest_is_shared_by_the_values_that_are_not_mcvs() {
        let c = ColumnStats {
            null_frac: 0.0,
            ndv: 10.0,
            mcv: (0..5).map(|i| (Value::Int(i), 0.1)).collect(),
            histogram: vec![Value::Int(5), Value::Int(9)],
        };
        let sel = est(&c).selectivity(&cmp(BinOp::Eq, 7));
        assert!((sel - 0.1).abs() < 1e-9, "{sel}");
    }

    /// Inside a bucket the position is interpolated, not taken as the middle.
    #[test]
    fn a_bucket_is_interpolated() {
        let c = ColumnStats {
            null_frac: 0.0,
            ndv: 1000.0,
            mcv: Vec::new(),
            histogram: vec![Value::Int(0), Value::Int(1000)],
        };
        let sel = est(&c).selectivity(&cmp(BinOp::Lt, 250));
        assert!((sel - 0.25).abs() < 1e-9, "{sel}");
    }

    #[test]
    fn a_range_is_not_two_independent_filters() {
        let s = collect((0..10_000i64).map(Value::Int), 30_000);
        let c = &s.columns[0];
        let e = est(c);
        let (lo, hi) = (cmp(BinOp::GtEq, 4000), cmp(BinOp::Lt, 5000));
        let range = e.conjuncts(&[&lo, &hi]);
        assert!((range - 0.1).abs() < 0.01, "{range}");
        // Multiplying would give 0.6 * 0.5 = 0.3, three times too many.
        assert!((e.selectivity(&lo) * e.selectivity(&hi) - 0.3).abs() < 0.01);
        // An empty range is about zero, not a default.
        let (a, b) = (cmp(BinOp::Gt, 6000), cmp(BinOp::Lt, 5000));
        assert!(e.conjuncts(&[&a, &b]) < 0.001);
    }

    #[test]
    fn without_statistics_the_defaults_apply() {
        let e = Estimator {
            columns: vec![None],
        };
        assert_eq!(e.selectivity(&cmp(BinOp::Eq, 1)), DEFAULT_EQ_SEL);
        assert_eq!(e.selectivity(&cmp(BinOp::Lt, 1)), DEFAULT_INEQ_SEL);
        let or = BExpr::Bin(
            BinOp::Or,
            Box::new(cmp(BinOp::Eq, 1)),
            Box::new(cmp(BinOp::Eq, 2)),
        );
        let want = DEFAULT_EQ_SEL * 2.0 - DEFAULT_EQ_SEL * DEFAULT_EQ_SEL;
        assert!((e.selectivity(&or) - want).abs() < 1e-12);
        // A range of two guesses is PostgreSQL's small default, not 1/9.
        let (lo, hi) = (cmp(BinOp::GtEq, 1), cmp(BinOp::Lt, 5));
        assert_eq!(e.conjuncts(&[&lo, &hi]), DEFAULT_RANGE_INEQ_SEL);
    }

    #[test]
    fn text_is_interpolated_by_its_bytes() {
        let s = collect(
            (0..26 * 26).map(|i| {
                Value::Text(format!(
                    "{}{}",
                    (b'a' + (i / 26) as u8) as char,
                    (b'a' + (i % 26) as u8) as char
                ))
            }),
            30_000,
        );
        let c = &s.columns[0];
        let lt_m = BExpr::Bin(
            BinOp::Lt,
            Box::new(BExpr::Col(0)),
            Box::new(BExpr::Const(Value::Text("m".into()))),
        );
        let sel = est(c).selectivity(&lt_m);
        assert!((sel - 12.0 / 26.0).abs() < 0.02, "{sel}");
    }

    #[test]
    fn equi_join_uses_the_larger_distinct_count() {
        let a = collect((0..1000i64).map(Value::Int), 30_000);
        // b refers to only half of a's rows.
        let b = collect((0..20_000i64).map(|i| Value::Int(i % 500)), 30_000);
        let e = Estimator {
            columns: vec![Some(&a.columns[0]), Some(&b.columns[0])],
        };
        let join = BExpr::Bin(BinOp::Eq, Box::new(BExpr::Col(1)), Box::new(BExpr::Col(0)));
        // 1000 × 20000 × 1/max(1000, 500) = 20000 rows: every b row finds
        // its a. With 1/min it would be 40000: twice the real join.
        assert!((e.selectivity(&join) * 1000.0 * 20_000.0 - 20_000.0).abs() < 1.0);
    }
}
