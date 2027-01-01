//! TPC-H data and queries, adapted to loopdb's types (docs/loopdb/23-tpch.md).
//!
//! The generator follows the distributions of the TPC-H specification
//! (v3, §4.2: key formulas, value ranges, date rules, the fixed nations
//! and regions, the word lists of `p_type`, `p_container`, `l_shipmode`,
//! ...), with a seeded generator of its own instead of `dbgen`'s, so the
//! rows are not `dbgen`'s rows and the answers are not the official ones.
//! loopdb has only BIGINT, TEXT and BOOLEAN, so:
//! - money is in cents (`l_extendedprice` 901.00 → 90100);
//! - `l_discount` and `l_tax` are in hundredths (0.05 → 5), so
//!   `price * (1 - discount)` is written `price * (100 - discount)`;
//! - dates are ISO text (`'1994-01-01'`), which compares like a date, and
//!   each `date '...' + interval` of a query is worked out in its text;
//! - `avg(x)` is `sum(x) * 100 / count(*)` (two decimals, truncated), the
//!   same integer arithmetic in loopdb and SQLite.
//!
//! Shared by `tests/tpch.rs` and `examples/tpch.rs` (`#[path]`).

#![allow(dead_code)]

use loopdb::sql::Value;

pub const SCHEMA: &[&str] = &[
    "CREATE TABLE region (r_regionkey BIGINT PRIMARY KEY, r_name TEXT NOT NULL, r_comment TEXT NOT NULL)",
    "CREATE TABLE nation (n_nationkey BIGINT PRIMARY KEY, n_name TEXT NOT NULL, n_regionkey BIGINT NOT NULL, n_comment TEXT NOT NULL)",
    "CREATE TABLE supplier (s_suppkey BIGINT PRIMARY KEY, s_name TEXT NOT NULL, s_address TEXT NOT NULL, s_nationkey BIGINT NOT NULL, s_phone TEXT NOT NULL, s_acctbal BIGINT NOT NULL, s_comment TEXT NOT NULL)",
    "CREATE TABLE customer (c_custkey BIGINT PRIMARY KEY, c_name TEXT NOT NULL, c_address TEXT NOT NULL, c_nationkey BIGINT NOT NULL, c_phone TEXT NOT NULL, c_acctbal BIGINT NOT NULL, c_mktsegment TEXT NOT NULL, c_comment TEXT NOT NULL)",
    "CREATE TABLE part (p_partkey BIGINT PRIMARY KEY, p_name TEXT NOT NULL, p_mfgr TEXT NOT NULL, p_brand TEXT NOT NULL, p_type TEXT NOT NULL, p_size BIGINT NOT NULL, p_container TEXT NOT NULL, p_retailprice BIGINT NOT NULL, p_comment TEXT NOT NULL)",
    "CREATE TABLE partsupp (ps_partkey BIGINT NOT NULL, ps_suppkey BIGINT NOT NULL, ps_availqty BIGINT NOT NULL, ps_supplycost BIGINT NOT NULL, ps_comment TEXT NOT NULL, PRIMARY KEY (ps_partkey, ps_suppkey))",
    "CREATE TABLE orders (o_orderkey BIGINT PRIMARY KEY, o_custkey BIGINT NOT NULL, o_orderstatus TEXT NOT NULL, o_totalprice BIGINT NOT NULL, o_orderdate TEXT NOT NULL, o_orderpriority TEXT NOT NULL, o_clerk TEXT NOT NULL, o_shippriority BIGINT NOT NULL, o_comment TEXT NOT NULL)",
    "CREATE TABLE lineitem (l_orderkey BIGINT NOT NULL, l_partkey BIGINT NOT NULL, l_suppkey BIGINT NOT NULL, l_linenumber BIGINT NOT NULL, l_quantity BIGINT NOT NULL, l_extendedprice BIGINT NOT NULL, l_discount BIGINT NOT NULL, l_tax BIGINT NOT NULL, l_returnflag TEXT NOT NULL, l_linestatus TEXT NOT NULL, l_shipdate TEXT NOT NULL, l_commitdate TEXT NOT NULL, l_receiptdate TEXT NOT NULL, l_shipinstruct TEXT NOT NULL, l_shipmode TEXT NOT NULL, l_comment TEXT NOT NULL, PRIMARY KEY (l_orderkey, l_linenumber))",
];

/// Secondary indexes on the foreign keys, as most TPC-H setups add
/// (the specification allows indexes on keys, §1.5.7).
pub const INDEXES: &[&str] = &[
    "CREATE INDEX orders_cust ON orders (o_custkey)",
    "CREATE INDEX lineitem_part ON lineitem (l_partkey)",
    "CREATE INDEX lineitem_supp ON lineitem (l_suppkey)",
    "CREATE INDEX customer_nation ON customer (c_nationkey)",
    "CREATE INDEX supplier_nation ON supplier (s_nationkey)",
];

// Column positions used by the oracles in tests/tpch.rs.
pub mod l {
    pub const ORDERKEY: usize = 0;
    pub const PARTKEY: usize = 1;
    pub const QUANTITY: usize = 4;
    pub const EXTENDEDPRICE: usize = 5;
    pub const DISCOUNT: usize = 6;
    pub const TAX: usize = 7;
    pub const RETURNFLAG: usize = 8;
    pub const LINESTATUS: usize = 9;
    pub const SHIPDATE: usize = 10;
    pub const COMMITDATE: usize = 11;
    pub const RECEIPTDATE: usize = 12;
    pub const SHIPINSTRUCT: usize = 13;
    pub const SHIPMODE: usize = 14;
}

/// The queries loopdb runs (10 of 22), as `(name, sql)`. Each keeps the
/// official query's tables, joins, filters, grouping and order; the
/// changes are the ones in the module comment, plus a last ORDER BY key
/// where ties would make the order (and so a LIMIT) undefined.
pub const QUERIES: &[(&str, &str)] = &[
    (
        "Q1",
        "SELECT l_returnflag, l_linestatus, sum(l_quantity) AS sum_qty, \
         sum(l_extendedprice) AS sum_base_price, \
         sum(l_extendedprice * (100 - l_discount)) AS sum_disc_price, \
         sum(l_extendedprice * (100 - l_discount) * (100 + l_tax)) AS sum_charge, \
         sum(l_quantity) * 100 / count(*) AS avg_qty, \
         sum(l_extendedprice) / count(*) AS avg_price, \
         sum(l_discount) * 100 / count(*) AS avg_disc, \
         count(*) AS count_order \
         FROM lineitem \
         WHERE l_shipdate <= '1998-09-02' \
         GROUP BY l_returnflag, l_linestatus \
         ORDER BY l_returnflag, l_linestatus",
    ),
    (
        "Q3",
        "SELECT l_orderkey, sum(l_extendedprice * (100 - l_discount)) AS revenue, \
         o_orderdate, o_shippriority \
         FROM customer, orders, lineitem \
         WHERE c_mktsegment = 'BUILDING' AND c_custkey = o_custkey \
         AND l_orderkey = o_orderkey AND o_orderdate < '1995-03-15' \
         AND l_shipdate > '1995-03-15' \
         GROUP BY l_orderkey, o_orderdate, o_shippriority \
         ORDER BY revenue DESC, o_orderdate, l_orderkey \
         LIMIT 10",
    ),
    (
        "Q4",
        "SELECT o_orderpriority, count(*) AS order_count \
         FROM orders \
         WHERE o_orderdate >= '1993-07-01' AND o_orderdate < '1993-10-01' \
         AND EXISTS (SELECT * FROM lineitem \
                     WHERE l_orderkey = o_orderkey AND l_commitdate < l_receiptdate) \
         GROUP BY o_orderpriority \
         ORDER BY o_orderpriority",
    ),
    (
        "Q5",
        "SELECT n_name, sum(l_extendedprice * (100 - l_discount)) AS revenue \
         FROM customer, orders, lineitem, supplier, nation, region \
         WHERE c_custkey = o_custkey AND l_orderkey = o_orderkey \
         AND l_suppkey = s_suppkey AND c_nationkey = s_nationkey \
         AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey \
         AND r_name = 'ASIA' \
         AND o_orderdate >= '1994-01-01' AND o_orderdate < '1995-01-01' \
         GROUP BY n_name \
         ORDER BY revenue DESC, n_name",
    ),
    (
        "Q6",
        "SELECT sum(l_extendedprice * l_discount) AS revenue \
         FROM lineitem \
         WHERE l_shipdate >= '1994-01-01' AND l_shipdate < '1995-01-01' \
         AND l_discount BETWEEN 6 - 1 AND 6 + 1 AND l_quantity < 24",
    ),
    (
        "Q10",
        "SELECT c_custkey, c_name, sum(l_extendedprice * (100 - l_discount)) AS revenue, \
         c_acctbal, n_name, c_address, c_phone, c_comment \
         FROM customer, orders, lineitem, nation \
         WHERE c_custkey = o_custkey AND l_orderkey = o_orderkey \
         AND o_orderdate >= '1993-10-01' AND o_orderdate < '1994-01-01' \
         AND l_returnflag = 'R' AND c_nationkey = n_nationkey \
         GROUP BY c_custkey, c_name, c_acctbal, c_phone, n_name, c_address, c_comment \
         ORDER BY revenue DESC, c_custkey \
         LIMIT 20",
    ),
    (
        "Q12",
        "SELECT l_shipmode, \
         sum(CASE WHEN o_orderpriority = '1-URGENT' OR o_orderpriority = '2-HIGH' \
             THEN 1 ELSE 0 END) AS high_line_count, \
         sum(CASE WHEN o_orderpriority <> '1-URGENT' AND o_orderpriority <> '2-HIGH' \
             THEN 1 ELSE 0 END) AS low_line_count \
         FROM orders, lineitem \
         WHERE o_orderkey = l_orderkey AND l_shipmode IN ('MAIL', 'SHIP') \
         AND l_commitdate < l_receiptdate AND l_shipdate < l_commitdate \
         AND l_receiptdate >= '1994-01-01' AND l_receiptdate < '1995-01-01' \
         GROUP BY l_shipmode \
         ORDER BY l_shipmode",
    ),
    (
        "Q14",
        "SELECT 10000 * sum(CASE WHEN p_type LIKE 'PROMO%' \
                                 THEN l_extendedprice * (100 - l_discount) ELSE 0 END) \
                / sum(l_extendedprice * (100 - l_discount)) AS promo_revenue \
         FROM lineitem, part \
         WHERE l_partkey = p_partkey \
         AND l_shipdate >= '1995-09-01' AND l_shipdate < '1995-10-01'",
    ),
    (
        "Q19",
        "SELECT sum(l_extendedprice * (100 - l_discount)) AS revenue \
         FROM lineitem, part \
         WHERE (p_partkey = l_partkey AND p_brand = 'Brand#12' \
                AND p_container IN ('SM CASE', 'SM BOX', 'SM PACK', 'SM PKG') \
                AND l_quantity >= 1 AND l_quantity <= 1 + 10 \
                AND p_size BETWEEN 1 AND 5 \
                AND l_shipmode IN ('AIR', 'AIR REG') \
                AND l_shipinstruct = 'DELIVER IN PERSON') \
         OR (p_partkey = l_partkey AND p_brand = 'Brand#23' \
                AND p_container IN ('MED BAG', 'MED BOX', 'MED PKG', 'MED PACK') \
                AND l_quantity >= 10 AND l_quantity <= 10 + 10 \
                AND p_size BETWEEN 1 AND 10 \
                AND l_shipmode IN ('AIR', 'AIR REG') \
                AND l_shipinstruct = 'DELIVER IN PERSON') \
         OR (p_partkey = l_partkey AND p_brand = 'Brand#34' \
                AND p_container IN ('LG CASE', 'LG BOX', 'LG PACK', 'LG PKG') \
                AND l_quantity >= 20 AND l_quantity <= 20 + 10 \
                AND p_size BETWEEN 1 AND 15 \
                AND l_shipmode IN ('AIR', 'AIR REG') \
                AND l_shipinstruct = 'DELIVER IN PERSON')",
    ),
    (
        "Q21",
        "SELECT s_name, count(*) AS numwait \
         FROM supplier, lineitem l1, orders, nation \
         WHERE s_suppkey = l1.l_suppkey AND o_orderkey = l1.l_orderkey \
         AND o_orderstatus = 'F' AND l1.l_receiptdate > l1.l_commitdate \
         AND EXISTS (SELECT * FROM lineitem l2 \
                     WHERE l2.l_orderkey = l1.l_orderkey AND l2.l_suppkey <> l1.l_suppkey) \
         AND NOT EXISTS (SELECT * FROM lineitem l3 \
                         WHERE l3.l_orderkey = l1.l_orderkey \
                         AND l3.l_suppkey <> l1.l_suppkey \
                         AND l3.l_receiptdate > l3.l_commitdate) \
         AND s_nationkey = n_nationkey AND n_name = 'SAUDI ARABIA' \
         GROUP BY s_name \
         ORDER BY numwait DESC, s_name \
         LIMIT 100",
    ),
];

/// The 12 queries loopdb does not run yet, and what each needs.
pub const NOT_SUPPORTED: &[(&str, &str)] = &[
    ("Q2", "correlated scalar subquery (min over partsupp)"),
    ("Q7", "subquery in FROM, extract(year)"),
    ("Q8", "subquery in FROM, extract(year)"),
    ("Q9", "subquery in FROM, extract(year)"),
    ("Q11", "scalar subquery in HAVING"),
    (
        "Q13",
        "subquery in FROM, LEFT JOIN with a filter in ON, count over it",
    ),
    ("Q15", "view (or WITH) and scalar subquery"),
    ("Q16", "count(DISTINCT), NOT IN over a LIKE subquery"),
    ("Q17", "correlated scalar subquery (avg)"),
    ("Q18", "IN (SELECT ... GROUP BY ... HAVING)"),
    ("Q20", "nested IN subqueries, scalar subquery"),
    ("Q22", "substring, scalar subquery, NOT EXISTS over it"),
];

// ------------------------------------------------------------- generator

/// splitmix64: small, seeded, the same on every platform.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `lo..=hi`.
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo + 1) as u64) as i64
    }
    fn pick<'a>(&mut self, list: &[&'a str]) -> &'a str {
        list[self.range(0, list.len() as i64 - 1) as usize]
    }
}

const REGIONS: &[&str] = &["AFRICA", "AMERICA", "ASIA", "EUROPE", "MIDDLE EAST"];
const NATIONS: &[(&str, i64)] = &[
    ("ALGERIA", 0),
    ("ARGENTINA", 1),
    ("BRAZIL", 1),
    ("CANADA", 1),
    ("EGYPT", 4),
    ("ETHIOPIA", 0),
    ("FRANCE", 3),
    ("GERMANY", 3),
    ("INDIA", 2),
    ("INDONESIA", 2),
    ("IRAN", 4),
    ("IRAQ", 4),
    ("JAPAN", 2),
    ("JORDAN", 4),
    ("KENYA", 0),
    ("MOROCCO", 0),
    ("MOZAMBIQUE", 0),
    ("PERU", 1),
    ("CHINA", 2),
    ("ROMANIA", 3),
    ("SAUDI ARABIA", 4),
    ("VIETNAM", 2),
    ("RUSSIA", 3),
    ("UNITED KINGDOM", 3),
    ("UNITED STATES", 1),
];
const COLORS: &[&str] = &[
    "almond",
    "antique",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
    "black",
    "blanched",
    "blue",
    "blush",
    "brown",
    "burlywood",
    "burnished",
    "chartreuse",
    "chiffon",
    "chocolate",
    "coral",
    "cornflower",
    "cornsilk",
    "cream",
    "cyan",
    "dark",
    "deep",
    "dim",
    "dodger",
    "drab",
    "firebrick",
    "floral",
    "forest",
    "frosted",
    "gainsboro",
    "ghost",
    "goldenrod",
    "green",
    "grey",
    "honeydew",
    "hot",
    "indian",
    "ivory",
    "khaki",
    "lace",
    "lavender",
    "lawn",
    "lemon",
    "light",
    "lime",
    "linen",
    "magenta",
    "maroon",
    "medium",
    "metallic",
    "midnight",
    "mint",
    "misty",
    "moccasin",
    "navajo",
    "navy",
    "olive",
    "orange",
    "orchid",
    "pale",
    "papaya",
    "peach",
    "peru",
    "pink",
    "plum",
    "powder",
    "puff",
    "purple",
    "red",
    "rose",
    "rosy",
    "royal",
    "saddle",
    "salmon",
    "sandy",
    "seashell",
    "sienna",
    "sky",
    "slate",
    "smoke",
    "snow",
    "spring",
    "steel",
    "tan",
    "thistle",
    "tomato",
    "turquoise",
    "violet",
    "wheat",
    "white",
    "yellow",
];
const TYPE1: &[&str] = &["STANDARD", "SMALL", "MEDIUM", "LARGE", "ECONOMY", "PROMO"];
const TYPE2: &[&str] = &["ANODIZED", "BURNISHED", "PLATED", "POLISHED", "BRUSHED"];
const TYPE3: &[&str] = &["TIN", "NICKEL", "BRASS", "STEEL", "COPPER"];
const CONTAINER1: &[&str] = &["SM", "LG", "MED", "JUMBO", "WRAP"];
const CONTAINER2: &[&str] = &["CASE", "BOX", "BAG", "JAR", "PKG", "PACK", "CAN", "DRUM"];
const SEGMENTS: &[&str] = &[
    "AUTOMOBILE",
    "BUILDING",
    "FURNITURE",
    "MACHINERY",
    "HOUSEHOLD",
];
const PRIORITIES: &[&str] = &["1-URGENT", "2-HIGH", "3-MEDIUM", "4-NOT SPECIFIED", "5-LOW"];
const INSTRUCTIONS: &[&str] = &[
    "DELIVER IN PERSON",
    "COLLECT COD",
    "NONE",
    "TAKE BACK RETURN",
];
const MODES: &[&str] = &["REG AIR", "AIR", "RAIL", "SHIP", "TRUCK", "MAIL", "FOB"];
const WORDS: &[&str] = &[
    "furiously",
    "quickly",
    "carefully",
    "blithely",
    "slyly",
    "ironic",
    "final",
    "pending",
    "regular",
    "express",
    "special",
    "bold",
    "even",
    "silent",
    "unusual",
    "deposits",
    "requests",
    "accounts",
    "packages",
    "instructions",
    "theodolites",
    "foxes",
    "pinto",
    "beans",
    "dependencies",
    "excuses",
    "platelets",
    "asymptotes",
    "courts",
    "dolphins",
    "sleep",
    "wake",
    "are",
    "haggle",
    "nag",
    "use",
    "boost",
    "affix",
    "detect",
    "integrate",
];

/// Days since 1970-01-01 of a civil date (H. Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` of a day number.
pub fn civil(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn text(rng: &mut Rng, lo: i64, hi: i64) -> String {
    let target = rng.range(lo, hi) as usize;
    let mut s = String::new();
    while s.len() < target {
        if !s.is_empty() {
            s.push(' ');
        }
        s += rng.pick(WORDS);
    }
    s.truncate(target);
    s
}

fn address(rng: &mut Rng) -> String {
    const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789,. ";
    let n = rng.range(10, 40);
    (0..n)
        .map(|_| ALNUM[rng.range(0, ALNUM.len() as i64 - 1) as usize] as char)
        .collect()
}

fn phone(rng: &mut Rng, nation: i64) -> String {
    format!(
        "{}-{}-{}-{}",
        nation + 10,
        rng.range(100, 999),
        rng.range(100, 999),
        rng.range(1000, 9999)
    )
}

fn t(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

fn i(v: i64) -> Value {
    Value::Int(v)
}

/// `p_retailprice` in cents (§4.2.3).
pub fn retail_price(partkey: i64) -> i64 {
    90_000 + (partkey / 10) % 20_001 + 100 * (partkey % 1_000)
}

/// The four suppliers of a part (§4.2.3). The formula assumes many
/// suppliers; with few (50 at scale 0.005) two of the four can be the
/// same, and the next free supplier is taken instead.
fn part_suppliers(partkey: i64, suppliers: i64) -> [i64; 4] {
    let mut out = [0; 4];
    for n in 0..4 {
        let step = suppliers / 4 + (partkey - 1) / suppliers;
        let mut s = (partkey + n as i64 * step) % suppliers;
        while out[..n].contains(&(s + 1)) {
            s = (s + 1) % suppliers;
        }
        out[n] = s + 1;
    }
    out
}

/// Every table at scale factor `sf` (1 = the official 1 GB size; the
/// tests use 0.005, about 30,000 line items), in `SCHEMA` order.
pub fn generate(sf: f64, seed: u64) -> Vec<(&'static str, Vec<Vec<Value>>)> {
    let mut rng = Rng(seed);
    let n = |base: f64| ((base * sf) as i64).max(1);
    let (suppliers, parts, customers, orders) = (
        n(10_000.0).max(4),
        n(200_000.0),
        n(150_000.0),
        n(1_500_000.0),
    );

    let region = (0..5)
        .map(|k| vec![i(k), t(REGIONS[k as usize]), t(text(&mut rng, 31, 115))])
        .collect();
    let nation = NATIONS
        .iter()
        .enumerate()
        .map(|(k, (name, r))| vec![i(k as i64), t(*name), i(*r), t(text(&mut rng, 31, 114))])
        .collect();
    let supplier = (1..=suppliers)
        .map(|k| {
            let nat = rng.range(0, 24);
            vec![
                i(k),
                t(format!("Supplier#{k:09}")),
                t(address(&mut rng)),
                i(nat),
                t(phone(&mut rng, nat)),
                i(rng.range(-99_999, 999_999)),
                t(text(&mut rng, 25, 100)),
            ]
        })
        .collect();
    let customer = (1..=customers)
        .map(|k| {
            let nat = rng.range(0, 24);
            vec![
                i(k),
                t(format!("Customer#{k:09}")),
                t(address(&mut rng)),
                i(nat),
                t(phone(&mut rng, nat)),
                i(rng.range(-99_999, 999_999)),
                t(rng.pick(SEGMENTS)),
                t(text(&mut rng, 29, 116)),
            ]
        })
        .collect();
    let mut part = Vec::new();
    let mut partsupp = Vec::new();
    for k in 1..=parts {
        let mut name: Vec<&str> = Vec::new();
        while name.len() < 5 {
            let c = rng.pick(COLORS);
            if !name.contains(&c) {
                name.push(c);
            }
        }
        let m = rng.range(1, 5);
        part.push(vec![
            i(k),
            t(name.join(" ")),
            t(format!("Manufacturer#{m}")),
            t(format!("Brand#{m}{}", rng.range(1, 5))),
            t(format!(
                "{} {} {}",
                rng.pick(TYPE1),
                rng.pick(TYPE2),
                rng.pick(TYPE3)
            )),
            i(rng.range(1, 50)),
            t(format!("{} {}", rng.pick(CONTAINER1), rng.pick(CONTAINER2))),
            i(retail_price(k)),
            t(text(&mut rng, 5, 22)),
        ]);
        for s in part_suppliers(k, suppliers) {
            partsupp.push(vec![
                i(k),
                i(s),
                i(rng.range(1, 9_999)),
                i(rng.range(100, 100_000)),
                t(text(&mut rng, 49, 198)),
            ]);
        }
    }
    let start = days_from_civil(1992, 1, 1);
    let end = days_from_civil(1998, 12, 31);
    let current = days_from_civil(1995, 6, 17);
    let mut order = Vec::new();
    let mut lineitem = Vec::new();
    for o in 0..orders {
        // Only 8 of every 32 keys are used (§4.2.3), so keys are sparse.
        let key = (o / 8) * 32 + o % 8 + 1;
        // A third of the customers place no order (custkey % 3 == 0).
        let cust = loop {
            let c = rng.range(1, customers);
            if c % 3 != 0 || customers < 3 {
                break c;
            }
        };
        let date = rng.range(start, end - 151);
        let (mut total, mut shipped, mut lines) = (0, 0, 0);
        for ln in 1..=rng.range(1, 7) {
            let pk = rng.range(1, parts);
            let sk = part_suppliers(pk, suppliers)[rng.range(0, 3) as usize];
            let qty = rng.range(1, 50);
            let price = qty * retail_price(pk);
            let (disc, tax) = (rng.range(0, 10), rng.range(0, 8));
            let ship = date + rng.range(1, 121);
            let commit = date + rng.range(30, 90);
            let receipt = ship + rng.range(1, 30);
            let flag = if receipt <= current {
                if rng.range(0, 1) == 0 {
                    "R"
                } else {
                    "A"
                }
            } else {
                "N"
            };
            let status = if ship > current { "O" } else { "F" };
            shipped += i64::from(status == "F");
            lines += 1;
            total += price * (100 + tax) * (100 - disc) / 10_000;
            lineitem.push(vec![
                i(key),
                i(pk),
                i(sk),
                i(ln),
                i(qty),
                i(price),
                i(disc),
                i(tax),
                t(flag),
                t(status),
                t(civil(ship)),
                t(civil(commit)),
                t(civil(receipt)),
                t(rng.pick(INSTRUCTIONS)),
                t(rng.pick(MODES)),
                t(text(&mut rng, 10, 43)),
            ]);
        }
        let status = match shipped {
            0 => "O",
            s if s == lines => "F",
            _ => "P",
        };
        order.push(vec![
            i(key),
            i(cust),
            t(status),
            i(total),
            t(civil(date)),
            t(rng.pick(PRIORITIES)),
            t(format!("Clerk#{:09}", rng.range(1, n(1_000.0)))),
            i(0),
            t(text(&mut rng, 19, 78)),
        ]);
    }
    vec![
        ("region", region),
        ("nation", nation),
        ("supplier", supplier),
        ("customer", customer),
        ("part", part),
        ("partsupp", partsupp),
        ("orders", order),
        ("lineitem", lineitem),
    ]
}

fn literal(v: &Value) -> String {
    match v {
        Value::Int(n) => n.to_string(),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Null => "NULL".into(),
        Value::Bool(b) => b.to_string(),
    }
}

/// The data as `INSERT` statements of `batch` rows each, for loopdb and
/// SQLite alike.
pub fn inserts(tables: &[(&str, Vec<Vec<Value>>)], batch: usize) -> Vec<String> {
    let mut out = Vec::new();
    for (name, rows) in tables {
        for chunk in rows.chunks(batch) {
            let vals: Vec<String> = chunk
                .iter()
                .map(|r| format!("({})", r.iter().map(literal).collect::<Vec<_>>().join(", ")))
                .collect();
            out.push(format!("INSERT INTO {name} VALUES {}", vals.join(", ")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil(days_from_civil(1992, 2, 29)), "1992-02-29");
        assert_eq!(civil(days_from_civil(1998, 12, 31) + 1), "1999-01-01");
        for d in days_from_civil(1991, 1, 1)..days_from_civil(2000, 1, 1) {
            let s = civil(d);
            let (y, m, dd) = (&s[0..4], &s[5..7], &s[8..10]);
            assert_eq!(
                days_from_civil(y.parse().unwrap(), m.parse().unwrap(), dd.parse().unwrap()),
                d
            );
        }
    }
}
