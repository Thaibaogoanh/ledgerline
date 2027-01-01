//! Running the subqueries the planner did not turn into joins
//! (docs/loopdb/24-subqueries.md).
//!
//! A `SelectPlan` keeps its subqueries in `subplans`; expressions refer to
//! them with `BExpr::Sub`, and a subquery in FROM is a source with
//! `Source::derived`. The executor reaches them through the `Env` every
//! expression is evaluated in:
//!
//! * `Env::params`: the statement's parameters, the same at every depth;
//! * `Env::outer`: in a correlated subquery, the values of the enclosing
//!   query it reads (`BExpr::Outer(k)` is `outer[k]`);
//! * `Env::run`: the `Runtime` of the plan being run, which runs its
//!   subplans.
//!
//! The `Runner` remembers each subplan's result per argument values: an
//! uncorrelated subquery (no arguments) runs once per statement, a
//! correlated one once per distinct outer value, like PostgreSQL's
//! SubPlan with a Memoize node in front of it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::rc::Rc;

use super::exec::execute_select_env;
use super::plan::{SelectPlan, SubKind, SubPlan};
use super::value::{encode_key, encode_row, DataType, Value};
use crate::error::{Error, Result};
use crate::store::PageRead;

/// What an expression reads besides its row.
pub struct Env<'a> {
    pub params: &'a [Value],
    pub outer: &'a [Value],
    pub run: &'a dyn Runtime,
}

impl<'a> Env<'a> {
    /// Parameters only: for plans without subqueries (writes, constant
    /// folding).
    pub fn plain(params: &'a [Value]) -> Env<'a> {
        Env {
            params,
            outer: &[],
            run: &NoSubqueries,
        }
    }
}

/// `params[i]` as before `Env` existed.
impl Deref for Env<'_> {
    type Target = [Value];
    fn deref(&self) -> &[Value] {
        self.params
    }
}

pub trait Runtime {
    /// The value of `BExpr::Sub { id, .. }`, with its arguments evaluated.
    fn subquery(
        &self,
        id: usize,
        args: Vec<Value>,
        test: Option<Value>,
        env: &Env,
    ) -> Result<Value>;
    /// The rows of the subquery in FROM `id`, encoded as table rows.
    fn rows(&self, id: usize, args: Vec<Value>, env: &Env) -> Result<Rc<Vec<Vec<u8>>>>;
}

pub struct NoSubqueries;

impl Runtime for NoSubqueries {
    fn subquery(&self, _: usize, _: Vec<Value>, _: Option<Value>, _: &Env) -> Result<Value> {
        Err(Error::sql("XX000", "subquery outside a SELECT plan"))
    }
    fn rows(&self, _: usize, _: Vec<Value>, _: &Env) -> Result<Rc<Vec<Vec<u8>>>> {
        Err(Error::sql("XX000", "subquery outside a SELECT plan"))
    }
}

/// The rows of `x IN (SELECT y ...)`, for three-valued membership.
struct ValueSet {
    keys: HashSet<Vec<u8>>,
    has_null: bool,
    empty: bool,
}

impl ValueSet {
    /// SQL's `x IN (rows)`: FALSE for no rows; NULL for a NULL `x`; TRUE
    /// on a match; else NULL if a row is NULL (it might have matched),
    /// FALSE otherwise. `x = y` of equal types is equality of their key
    /// encodings.
    fn contains(&self, x: &Value) -> Value {
        if self.empty {
            Value::Bool(false)
        } else if x.is_null() {
            Value::Null
        } else if self.keys.contains(&encode_key([x])) {
            Value::Bool(true)
        } else if self.has_null {
            Value::Null
        } else {
            Value::Bool(false)
        }
    }
}

#[derive(Clone)]
enum Memo {
    Value(Value),
    Set(Rc<ValueSet>),
    Rows(Rc<Vec<Vec<u8>>>),
}

/// Remembered results per subplan; past this many argument values the
/// memory is dropped and refilled (a correlated subquery over a large
/// outer table must not keep every result).
const MEMO_LIMIT: usize = 4096;

pub struct Runner<'a, T: PageRead> {
    tx: &'a T,
    subs: &'a [SubPlan],
    /// One per subplan: the runtime of its own subqueries.
    children: Vec<Runner<'a, T>>,
    memo: RefCell<HashMap<(usize, Vec<u8>), Memo>>,
}

impl<'a, T: PageRead> Runner<'a, T> {
    pub fn new(tx: &'a T, p: &'a SelectPlan) -> Runner<'a, T> {
        Runner {
            tx,
            subs: &p.subplans,
            children: p
                .subplans
                .iter()
                .map(|s| Runner::new(tx, &s.plan))
                .collect(),
            memo: RefCell::new(HashMap::new()),
        }
    }

    /// Subplan `id` run with `args` as its outer values: every output row.
    fn run(&self, id: usize, args: &[Value], env: &Env) -> Result<Vec<Vec<Value>>> {
        let inner = Env {
            params: env.params,
            outer: args,
            run: &self.children[id],
        };
        let mut rows = Vec::new();
        execute_select_env(self.tx, &self.subs[id].plan, &inner, &mut |r| {
            rows.push(r);
            Ok(())
        })?;
        Ok(rows)
    }

    fn compute(&self, id: usize, args: &[Value], env: &Env) -> Result<Memo> {
        let sub = &self.subs[id];
        let rows = self.run(id, args, env)?;
        Ok(match sub.kind {
            SubKind::Scalar => {
                if rows.len() > 1 {
                    return Err(Error::sql(
                        "21000",
                        "more than one row returned by a subquery used as an expression",
                    ));
                }
                Memo::Value(
                    rows.into_iter()
                        .next()
                        .map_or(Value::Null, |mut r| r.swap_remove(0)),
                )
            }
            SubKind::Exists => Memo::Value(Value::Bool(!rows.is_empty())),
            SubKind::In => {
                let mut set = ValueSet {
                    keys: HashSet::with_capacity(rows.len()),
                    has_null: false,
                    empty: rows.is_empty(),
                };
                for r in &rows {
                    if r[0].is_null() {
                        set.has_null = true;
                    } else {
                        set.keys.insert(encode_key([&r[0]]));
                    }
                }
                Memo::Set(Rc::new(set))
            }
            SubKind::Rows => {
                // Stored like table rows, so scans, batches and joins read
                // them as they read a table. Each value gets its column's
                // declared type: the row encoding does not record types.
                let types: Vec<DataType> = sub
                    .plan
                    .columns
                    .iter()
                    .map(|c| c.ty.unwrap_or(DataType::Text))
                    .collect();
                let mut enc = Vec::with_capacity(rows.len());
                for r in rows {
                    let r: Vec<Value> = r
                        .into_iter()
                        .zip(&types)
                        .map(|(v, &ty)| v.coerce(ty))
                        .collect::<Result<_>>()?;
                    enc.push(encode_row(&r));
                }
                Memo::Rows(Rc::new(enc))
            }
        })
    }

    fn memo(&self, id: usize, args: &[Value], env: &Env) -> Result<Memo> {
        let key = (id, encode_key(args));
        if let Some(m) = self.memo.borrow().get(&key) {
            return Ok(m.clone());
        }
        let m = self.compute(id, args, env)?;
        let mut memo = self.memo.borrow_mut();
        if memo.len() >= MEMO_LIMIT {
            memo.clear();
        }
        memo.insert(key, m.clone());
        Ok(m)
    }
}

impl<T: PageRead> Runtime for Runner<'_, T> {
    fn subquery(
        &self,
        id: usize,
        args: Vec<Value>,
        test: Option<Value>,
        env: &Env,
    ) -> Result<Value> {
        Ok(match self.memo(id, &args, env)? {
            Memo::Value(v) => v,
            Memo::Set(set) => set.contains(test.as_ref().unwrap_or(&Value::Null)),
            Memo::Rows(_) => return Err(Error::sql("XX000", "a FROM subquery used as a value")),
        })
    }

    fn rows(&self, id: usize, args: Vec<Value>, env: &Env) -> Result<Rc<Vec<Vec<u8>>>> {
        match self.memo(id, &args, env)? {
            Memo::Rows(r) => Ok(r),
            _ => Err(Error::sql("XX000", "a subquery value used as a table")),
        }
    }
}
