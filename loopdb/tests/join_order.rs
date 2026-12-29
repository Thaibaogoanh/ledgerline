//! Join order (src/sql/join_order.rs, docs/loopdb/19-join-order.md): the
//! planner may join the leading inner joins in any order, picks the
//! cheapest by cost, and every order returns the same rows.

mod common;

use std::time::Instant;

use common::{Rng, TempDir};
use loopdb::sql::Session;
use loopdb::{Database, Options};

fn session(dir: &TempDir) -> Session {
    Session::new(Database::open(dir.path().join("o.db"), Options::default()).unwrap())
}

#[track_caller]
fn ok(s: &mut Session, sql: &str) {
    if let Err(e) = s.query(sql) {
        panic!("{sql}: {e}");
    }
}

#[track_caller]
fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let r = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.last()
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                .collect()
        })
        .collect()
}

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|r| r[0].clone())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The estimated total cost of the whole plan (its first line).
fn total_cost(plan: &str) -> f64 {
    let first = plan.lines().next().unwrap();
    let at = first.find("(cost=").expect("a cost") + 6;
    let rest = &first[at..];
    let dots = rest.find("..").unwrap();
    let end = rest.find(" rows=").unwrap();
    rest[dots + 2..end].parse().unwrap()
}

/// The tables in the order the plan joins them: EXPLAIN prints a join's
/// outer side before its inner side, so the scans' order in the text.
fn join_order(plan: &str) -> Vec<String> {
    plan.lines()
        .filter_map(|l| {
            let l = l.trim_start_matches(['-', '>', ' ']);
            if !(l.starts_with("Seq Scan on ") || l.starts_with("Index Scan using ")) {
                return None;
            }
            // `on c` or `on c t1` (table, then alias), then two spaces.
            let at = l.find(" on ")? + 4;
            let label = l[at..].split("  ").next()?;
            Some(label.split(' ').next_back()?.to_string())
        })
        .collect()
}

/// `c` (1,000 rows, `tag` 0..99), `a` (8,000 rows, `c_id` → c, `k`
/// 0..199) and `b` (8,000 rows, `a_id` → a, `k` 0..199), an index on
/// every foreign key.
fn tables(s: &mut Session) {
    ok(
        s,
        "CREATE TABLE c (id BIGINT PRIMARY KEY, tag BIGINT NOT NULL)",
    );
    ok(
        s,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, c_id BIGINT, k BIGINT NOT NULL)",
    );
    ok(
        s,
        "CREATE TABLE b (id BIGINT PRIMARY KEY, a_id BIGINT, k BIGINT NOT NULL)",
    );
    let mut rng = Rng::new(19);
    let vals: Vec<String> = (0..1000)
        .map(|id| format!("({id}, {})", id % 100))
        .collect();
    ok(s, &format!("INSERT INTO c VALUES {}", vals.join(",")));
    for (t, parent) in [("a", 1000), ("b", 8000)] {
        for chunk in 0..4 {
            let vals: Vec<String> = (chunk * 2000..(chunk + 1) * 2000)
                .map(|id| {
                    let fk = if rng.below(20) == 0 {
                        "NULL".to_string()
                    } else {
                        rng.below(parent).to_string()
                    };
                    format!("({id}, {fk}, {})", rng.below(200))
                })
                .collect();
            ok(s, &format!("INSERT INTO {t} VALUES {}", vals.join(",")));
        }
    }
    ok(s, "CREATE INDEX a_c ON a (c_id)");
    ok(s, "CREATE INDEX b_a ON b (a_id)");
    ok(s, "ANALYZE");
}

fn sorted(mut v: Vec<Vec<String>>) -> Vec<Vec<String>> {
    v.sort();
    v
}

/// Written badly: `a` and `b` first (8,000 × ~1 rows), the selective
/// `c` last. The planner starts from the ten `c` rows with `tag = 7` and
/// follows the indexes, and the plan it picks costs less than the
/// written order's.
#[test]
fn the_selective_table_goes_first() {
    let dir = TempDir::new("order-selective");
    let mut s = session(&dir);
    tables(&mut s);
    let q = "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id \
             JOIN c ON c.id = a.c_id WHERE c.tag = 7";
    let chosen = explain(&mut s, q);
    assert_eq!(join_order(&chosen), ["c", "a", "b"], "{chosen}");
    // Conditions name their columns right in any order (the row keeps
    // the FROM layout; EXPLAIN must not assume the join order's).
    for cond in ["c.tag = 7", "(cond: c_id = c.id)", "(cond: a_id = a.id)"] {
        assert!(chosen.contains(cond), "{cond}:\n{chosen}");
    }
    let got = sorted(rows(&mut s, q));
    ok(&mut s, "SET join_collapse_limit = 1");
    let written = explain(&mut s, q);
    assert_eq!(join_order(&written), ["a", "b", "c"], "{written}");
    assert!(
        total_cost(&chosen) * 5.0 < total_cost(&written),
        "chosen:\n{chosen}\nwritten:\n{written}"
    );
    assert_eq!(got, sorted(rows(&mut s, q)));
    assert!(!got.is_empty());
}

/// A cross join is never forced early: `c` joins `a` and `b` only through
/// `a`, so with `c` written second the planner puts `a` between them.
#[test]
fn no_cross_join_when_a_condition_connects() {
    let dir = TempDir::new("order-cross");
    let mut s = session(&dir);
    tables(&mut s);
    let q = "SELECT count(*) FROM b JOIN c ON c.tag = 3 JOIN a ON a.id = b.a_id AND c.id = a.c_id";
    let p = explain(&mut s, q);
    let order = join_order(&p);
    let (pa, pb, pc) = (
        order.iter().position(|t| t == "a").unwrap(),
        order.iter().position(|t| t == "b").unwrap(),
        order.iter().position(|t| t == "c").unwrap(),
    );
    assert!(pa < pb.max(pc), "a must not come last: {p}");
    let n = rows(&mut s, q);
    ok(&mut s, "SET join_collapse_limit = 1");
    assert_eq!(n, rows(&mut s, q));
}

/// A LEFT JOIN and everything after it keep the written order (they do
/// not commute with inner joins); the inner joins before it still move.
#[test]
fn left_join_is_not_reordered() {
    let dir = TempDir::new("order-left");
    let mut s = session(&dir);
    tables(&mut s);
    let q = "SELECT a.id, c.id, b.id FROM a JOIN c ON c.id = a.c_id \
             LEFT JOIN b ON b.a_id = a.id AND b.k < 3 WHERE c.tag = 7";
    let p = explain(&mut s, q);
    assert_eq!(join_order(&p), ["c", "a", "b"], "{p}");
    assert!(p.contains("Left Join"), "{p}");
    let got = sorted(rows(&mut s, q));
    // Rows with no `b` match come out NULL-extended, in any order.
    assert!(got.iter().any(|r| r[2] == "NULL"), "{got:?}");
    ok(&mut s, "SET join_collapse_limit = 1");
    assert_eq!(got, sorted(rows(&mut s, q)));

    // A LEFT JOIN written first: nothing after it moves.
    ok(&mut s, "SET join_collapse_limit = 8");
    let q = "SELECT count(*) FROM a LEFT JOIN b ON b.a_id = a.id JOIN c ON c.id = a.c_id WHERE c.tag = 7";
    let p = explain(&mut s, q);
    assert_eq!(join_order(&p), ["a", "b", "c"], "{p}");
}

/// Random inner and left joins over three to five tables, each with
/// `join_collapse_limit` 8 and 1 and with each join method preferred:
/// the same rows every time. Small tables (20, 40 and 60 rows, about
/// four rows per key value, some NULL keys), so results stay small.
#[test]
fn every_order_returns_the_same_rows() {
    let dir = TempDir::new("order-same");
    let mut s = session(&dir);
    let mut rng = Rng::new(7);
    let names = ["p", "q", "r"];
    for (t, n) in names.iter().zip([20, 40, 60]) {
        ok(
            &mut s,
            &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, k BIGINT, g BIGINT NOT NULL)"),
        );
        let vals: Vec<String> = (0..n)
            .map(|id| {
                let k = if rng.below(8) == 0 {
                    "NULL".to_string()
                } else {
                    rng.below(n / 4).to_string()
                };
                format!("({id}, {k}, {})", rng.below(10))
            })
            .collect();
        ok(
            &mut s,
            &format!("INSERT INTO {t} VALUES {}", vals.join(",")),
        );
        ok(&mut s, &format!("CREATE INDEX {t}_k ON {t} (k)"));
    }
    ok(&mut s, "ANALYZE");
    let mut moved = 0;
    for _ in 0..40 {
        let n = 3 + rng.below(3) as usize;
        let mut from = String::new();
        let mut items = Vec::new();
        for i in 0..n {
            let t = names[rng.below(3) as usize];
            let alias = format!("t{i}");
            items.push(format!("{alias}.id"));
            if i == 0 {
                from = format!("{t} {alias}");
                continue;
            }
            // Join to some earlier table on keys, ids or foreign keys.
            let j = rng.below(i as u64) as usize;
            let cond = match rng.below(4) {
                0 => format!("{alias}.id = t{j}.id"),
                1 => format!("{alias}.k = t{j}.k"),
                2 => format!("{alias}.g = t{j}.g AND {alias}.k < t{j}.id"),
                _ => format!("{alias}.id = t{j}.k"),
            };
            let kind = if rng.below(5) == 0 {
                "LEFT JOIN"
            } else {
                "JOIN"
            };
            from += &format!(" {kind} {t} {alias} ON {cond}");
        }
        let filter = format!("t{}.id < {}", rng.below(n as u64), 5 + rng.below(40));
        let q = format!("SELECT {} FROM {from} WHERE {filter}", items.join(", "));
        let mut want: Option<Vec<Vec<String>>> = None;
        for limit in [8, 1] {
            ok(&mut s, &format!("SET join_collapse_limit = {limit}"));
            for m in ["nestloop", "hashjoin", "mergejoin"] {
                for other in ["nestloop", "hashjoin", "mergejoin"] {
                    let on = if other == m { "on" } else { "off" };
                    ok(&mut s, &format!("SET enable_{other} = {on}"));
                }
                if limit == 8 && m == "nestloop" {
                    let order = join_order(&explain(&mut s, &q));
                    let written: Vec<String> = (0..n).map(|i| format!("t{i}")).collect();
                    let mut aliases = order.clone();
                    aliases.sort();
                    assert_eq!(aliases, written, "{q}");
                    moved += (order != written) as usize;
                }
                let got = sorted(rows(&mut s, &q));
                match &want {
                    None => want = Some(got),
                    Some(w) => assert_eq!(&got, w, "{q} (limit {limit}, {m})"),
                }
            }
        }
    }
    for m in ["nestloop", "hashjoin", "mergejoin"] {
        ok(&mut s, &format!("SET enable_{m} = on"));
    }
    // Or this would prove nothing about reordering.
    assert!(moved >= 10, "only {moved} of 40 queries were reordered");
}

/// A chain of ten tables: the first eight are ordered by the search, the
/// last two follow as written; planning stays fast.
#[test]
fn more_tables_than_the_search_takes() {
    let dir = TempDir::new("order-many");
    let mut s = session(&dir);
    tables(&mut s);
    let mut from = "c t0".to_string();
    for i in 1..10 {
        from += &format!(" JOIN c t{i} ON t{i}.id = t{}.id", i - 1);
    }
    let q = format!("SELECT count(*) FROM {from} WHERE t9.tag = 4");
    let started = Instant::now();
    let p = explain(&mut s, &q);
    let took = started.elapsed();
    let order = join_order(&p);
    assert_eq!(order.len(), 10, "{p}");
    assert_eq!(&order[8..], ["t8", "t9"], "{p}");
    assert_eq!(rows(&mut s, &q), [["10"]]);
    // 2^8 subsets × 8 tables × a few candidates each. Generous for a
    // debug build on a slow CI runner.
    assert!(took.as_secs_f64() < 2.0, "planning took {took:?}");
}

#[test]
fn join_collapse_limit_is_a_setting() {
    let dir = TempDir::new("order-setting");
    let mut s = session(&dir);
    assert_eq!(rows(&mut s, "SHOW join_collapse_limit"), [["8"]]);
    ok(&mut s, "SET join_collapse_limit = 3");
    assert_eq!(rows(&mut s, "SHOW join_collapse_limit"), [["3"]]);
    for bad in ["0", "9", "x", "-1"] {
        let e = s
            .query(&format!("SET join_collapse_limit = {bad}"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("join_collapse_limit"), "{bad}: {e}");
    }
}

/// Every permutation of `items`.
fn permutations(items: &[String]) -> Vec<Vec<String>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = Vec::new();
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let x = rest.remove(i);
        for mut p in permutations(&rest) {
            p.insert(0, x.clone());
            out.push(p);
        }
    }
    out
}

/// The search is exact: the plan it picks costs what the cheapest
/// written order costs. Each order is planned with `join_collapse_limit
/// = 1`, which for a fixed order is M3's exact search (docs/loopdb/18
/// §6). Random three- and four-table inner joins (the FROM list
/// permuted, conditions in WHERE), some with a LIMIT.
#[test]
fn the_chosen_order_is_the_cheapest() {
    let dir = TempDir::new("order-cheapest");
    let mut s = session(&dir);
    tables(&mut s);
    let mut rng = Rng::new(23);
    let tables = [("a", "a"), ("b", "b"), ("c", "c"), ("a", "x"), ("b", "y")];
    let mut checked = 0;
    for _ in 0..30 {
        let n = 3 + rng.below(2) as usize;
        // Distinct tables, joined into a connected chain or star.
        let mut picked: Vec<(&str, &str)> = Vec::new();
        while picked.len() < n {
            let t = tables[rng.below(tables.len() as u64) as usize];
            if !picked.iter().any(|p| p.1 == t.1) {
                picked.push(t);
            }
        }
        let mut conds = Vec::new();
        for i in 1..n {
            let (t, al) = picked[i];
            let (u, bl) = picked[rng.below(i as u64) as usize];
            conds.push(match (t, u) {
                ("a", "c") => format!("{al}.c_id = {bl}.id"),
                ("c", "a") => format!("{bl}.c_id = {al}.id"),
                ("b", "a") => format!("{al}.a_id = {bl}.id"),
                ("a", "b") => format!("{bl}.a_id = {al}.id"),
                ("c", _) => format!("{al}.tag = {bl}.k % 100"),
                (_, "c") => format!("{al}.k % 100 = {bl}.tag"),
                _ => format!("{al}.k = {bl}.k"),
            });
        }
        for _ in 0..rng.below(3) {
            let (t, al) = picked[rng.below(n as u64) as usize];
            let col = if t == "c" { "tag" } else { "k" };
            conds.push(format!("{al}.{col} < {}", 1 + rng.below(60)));
        }
        let limit = if rng.below(3) == 0 { " LIMIT 5" } else { "" };
        let from: Vec<String> = picked.iter().map(|(t, al)| format!("{t} {al}")).collect();
        let query = |from: &[String]| {
            format!(
                "SELECT {}.id FROM {} WHERE {}{limit}",
                picked[0].1,
                from.join(", "),
                conds.join(" AND ")
            )
        };
        ok(&mut s, "SET join_collapse_limit = 8");
        let chosen_plan = explain(&mut s, &query(&from));
        let chosen = total_cost(&chosen_plan);
        ok(&mut s, "SET join_collapse_limit = 1");
        let (best, best_order) = permutations(&from)
            .into_iter()
            .map(|p| (total_cost(&explain(&mut s, &query(&p))), p))
            .min_by(|x, y| x.0.partial_cmp(&y.0).unwrap())
            .unwrap();
        assert!(
            (chosen - best).abs() <= 1e-9 * best.abs() + 1e-6,
            "{}: chosen {chosen}, cheapest order {best_order:?} costs {best}\n{chosen_plan}",
            query(&from)
        );
        checked += 1;
    }
    assert_eq!(checked, 30);
}

/// Orders of equal cost: the written one wins (the writer may know what
/// the planner cannot tell apart).
#[test]
fn ties_keep_the_written_order() {
    let dir = TempDir::new("order-ties");
    let mut s = session(&dir);
    tables(&mut s);
    let q =
        "SELECT count(*) FROM c x JOIN c y ON y.id = x.id JOIN c z ON z.id = x.id AND z.id = y.id";
    let p = explain(&mut s, q);
    assert_eq!(join_order(&p), ["x", "y", "z"], "{p}");
    let q =
        "SELECT count(*) FROM c z JOIN c y ON y.id = z.id JOIN c x ON x.id = z.id AND x.id = y.id";
    let p = explain(&mut s, q);
    assert_eq!(join_order(&p), ["z", "y", "x"], "{p}");
}

/// Under a LIMIT a plan that returns its first rows early wins, though it
/// costs more in total: a nested loop rather than building a hash table.
#[test]
fn a_limit_prefers_a_plan_that_starts_fast() {
    let dir = TempDir::new("order-limit");
    let mut s = session(&dir);
    tables(&mut s);
    let q = "SELECT a.id, b.id FROM a JOIN b ON b.k = a.k";
    let all = explain(&mut s, q);
    assert!(!all.starts_with("Nested Loop"), "{all}");
    let first = explain(&mut s, &format!("{q} LIMIT 3"));
    assert!(
        first.starts_with("Limit") && first.contains("Nested Loop"),
        "{first}"
    );
    assert_eq!(rows(&mut s, &format!("{q} LIMIT 3")).len(), 3);
}

/// A condition on no table at all (`WHERE 1 = 0`) is checked once, at the
/// first table, whatever the order.
#[test]
fn constant_conditions_are_kept() {
    let dir = TempDir::new("order-const");
    let mut s = session(&dir);
    tables(&mut s);
    let q = "SELECT count(*) FROM a JOIN b ON b.a_id = a.id JOIN c ON c.id = a.c_id";
    let n = rows(&mut s, q);
    assert_ne!(n, [["0"]]);
    assert_eq!(rows(&mut s, &format!("{q} WHERE 1 = 0")), [["0"]]);
    assert_eq!(
        rows(&mut s, &format!("{q} WHERE c.tag = 7 AND 1 = 0")),
        [["0"]]
    );
    assert_eq!(rows(&mut s, &format!("{q} WHERE 1 = 1")), n);
}
