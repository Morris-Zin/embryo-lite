//! What customers ordered and did not get, for hundreds of made-up histories.
//!
//! The server reads what a customer had since only once and compares it with every line. Here
//! the rule is followed line by line, as `docs/api.md` tells it. Both must give the same.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use common::Database;
use common::lab::{Ask, Setup, send};
use embryo_lite::{App, admin, router};
use serde_json::Value;

const PRODUCTS: i64 = 12;
/// The last one is not sold any more.
const OFF_SALE: i64 = PRODUCTS;
/// Days, with today, in which an order counts.
const DAYS: i64 = 180;

/// Small and repeatable (xorshift).
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: u64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit).cast_signed()
    }

    fn one_in(&mut self, many: u64) -> bool {
        self.below(many) == 0
    }
}

/// Of an order or a sale. `holder` has the stock, and `units` pieces are in one.
#[derive(Clone, Debug)]
struct Line {
    product: i64,
    qty: i64,
    holder: Option<i64>,
    units: i64,
}

impl Line {
    fn holder(&self) -> i64 {
        self.holder.unwrap_or(self.product)
    }

    /// The same code always counts as the same, also if it was linked in between.
    fn is_like(&self, other: &Self) -> bool {
        self.product == other.product || self.holder() == other.holder()
    }
}

#[derive(Debug)]
struct Order {
    id: i64,
    shop: i64,
    days_ago: i64,
    settled: bool,
    cancelled: bool,
    lines: Vec<Line>,
}

#[derive(Debug)]
struct Sale {
    id: i64,
    shop: i64,
    /// Whether it is this customer's.
    theirs: bool,
    order: Option<i64>,
    lines: Vec<Line>,
}

#[derive(Debug, Default)]
struct History {
    orders: Vec<Order>,
    sales: Vec<Sale>,
}

/// The numbers of the rows go on from one customer to the next.
struct Ids {
    order: i64,
    sale: i64,
}

fn some_lines(dice: &mut Dice) -> Vec<Line> {
    (0..=dice.below(4))
        .map(|_| {
            let packed = dice.one_in(3);
            Line {
                product: 1 + dice.below(PRODUCTS.unsigned_abs()),
                qty: 1 + dice.below(6),
                holder: packed.then(|| 1 + dice.below(PRODUCTS.unsigned_abs())),
                units: if packed { 2 + dice.below(3) } else { 1 },
            }
        })
        .collect()
}

impl History {
    fn new(dice: &mut Dice, ids: &mut Ids) -> Self {
        let mut history = Self::default();
        for _ in 0..3 + dice.below(12) {
            let shop = 1 + i64::from(dice.one_in(6));
            if history.orders.is_empty() || dice.one_in(3) {
                ids.order += 1;
                history.orders.push(Order {
                    id: ids.order,
                    shop,
                    days_ago: [0, 3, 90, DAYS - 1, DAYS, 400][dice.below(6) as usize],
                    settled: dice.one_in(9),
                    cancelled: dice.one_in(9),
                    lines: some_lines(dice),
                });
                continue;
            }
            ids.sale += 1;
            let order = &history.orders[dice.below(history.orders.len() as u64) as usize];
            let (shop, order) = match dice.one_in(3) {
                true => (shop, None),
                false => (order.shop, Some(order.id)),
            };
            history.sales.push(Sale {
                id: ids.sale,
                shop,
                theirs: !dice.one_in(9),
                order,
                lines: some_lines(dice),
            });
        }
        history
    }

    fn sales_of(&self, order: i64) -> impl Iterator<Item = &Sale> {
        (self.sales.iter()).filter(move |sale| sale.order == Some(order))
    }

    /// The rule: order, product, ordered, sent and missing.
    fn missed(&self, shop: i64, seen: &mut BTreeSet<&'static str>) -> Vec<[i64; 5]> {
        let mut missed = Vec::new();
        for order in self.orders.iter().rev().filter(|order| order.shop == shop) {
            let Some(first) = self.sales_of(order.id).map(|sale| sale.id).min() else {
                continue;
            };
            if order.settled || order.cancelled || order.days_ago >= DAYS {
                seen.insert("does not count");
                continue;
            }
            let sold = self.sales_of(order.id).flat_map(|sale| &sale.lines);
            let mut left: BTreeMap<i64, i64> = BTreeMap::new();
            for line in sold {
                let same = || (order.lines.iter()).filter(|own| own.product == line.product);
                let holder = same().map(Line::holder).min();
                let units = same().map(|own| own.units).min();
                *left.entry(holder.unwrap_or(line.holder())).or_default() +=
                    line.qty * units.unwrap_or(line.units);
            }
            for line in &order.lines {
                let pieces = line.qty * line.units;
                let left = left.entry(line.holder()).or_default();
                let sent = pieces.min(*left);
                *left -= sent;
                if sent == pieces {
                    seen.insert("sent");
                    continue;
                }
                let (product, units) = match sent % line.units {
                    0 => (line.product, line.units),
                    _ => (line.holder(), 1),
                };
                let ordered_again = (self.orders.iter())
                    .filter(|later| later.id > order.id && later.shop == shop && !later.cancelled)
                    .any(|later| later.lines.iter().any(|again| again.is_like(line)));
                let since = || {
                    (self.sales.iter())
                        .filter(|sale| sale.theirs && sale.shop == shop && sale.id > first)
                        .filter(|sale| sale.lines.iter().any(|again| again.is_like(line)))
                };
                let bought_again = since().any(|sale| sale.order != Some(order.id));
                let why = match (ordered_again, bought_again) {
                    _ if product == OFF_SALE => "off sale",
                    (true, _) => "ordered again",
                    (_, true) => "bought again",
                    _ if since().next().is_some() => "only bought with this order",
                    _ if units != line.units => "in pieces",
                    _ => "in packs",
                };
                seen.insert(why);
                if product == OFF_SALE || ordered_again || bought_again {
                    continue;
                }
                let sizes = [pieces, sent, pieces - sent].map(|size| size / units);
                missed.push([order.id, product, sizes[0], sizes[1], sizes[2]]);
            }
        }
        missed
    }

    /// The rows of it. `other` is another customer.
    fn save(&self, customer: i64, other: i64, dice: &mut Dice) -> String {
        const TODAY: &str = "(now() AT TIME ZONE 'Asia/Yangon')::DATE";
        let mut sql = String::new();
        let holder = |line: &Line| line.holder.map_or("NULL".into(), |id| id.to_string());
        for order in &self.orders {
            let Order { id, shop, .. } = order;
            let sales = self.sales_of(*id).count();
            let (reason, by, closed) = match order.cancelled {
                true => ("'typed wrong'", "1", TODAY),
                false => ("NULL", "NULL", "NULL"),
            };
            writeln!(
                sql,
                "INSERT INTO orders (id, shop_id, business_date, created_at, user_id, customer_id,
                     note, sales, settled, cancelled_reason, cancelled_by, closed_on)
                 VALUES ({id}, {shop}, {TODAY} - {}, 0, 1, {customer}, '', {sales}, {},
                         {reason}, {by}, {closed});",
                order.days_ago, order.settled
            )
            .unwrap();
            for line in &order.lines {
                writeln!(
                    sql,
                    "INSERT INTO order_lines (order_id, product_id, qty, stock_product_id, units)
                     VALUES ({id}, {}, {}, {}, {});",
                    line.product,
                    line.qty,
                    holder(line),
                    line.units
                )
                .unwrap();
            }
        }
        for sale in &self.sales {
            let Sale { id, shop, .. } = sale;
            let buyer = if sale.theirs { customer } else { other };
            writeln!(
                sql,
                "INSERT INTO sales (id, number, shop_id, customer_id, user_id, business_date,
                     created_at, total_cents)
                 VALUES ({id}, 'S{id}', {shop}, {buyer}, 1, {TODAY}, 0, 0);"
            )
            .unwrap();
            if let Some(order) = sale.order {
                writeln!(sql, "INSERT INTO order_sales VALUES ({order}, {id});").unwrap();
            }
            for line in &sale.lines {
                // Free goods were sent too, and what came back had been.
                let (free, back) = (dice.one_in(5), dice.below(line.qty.unsigned_abs() + 1));
                writeln!(
                    sql,
                    "INSERT INTO sale_lines (sale_id, product_id, qty, unit_price_cents,
                         amount_cents, cost_cents, returned_qty, foc, stock_product_id, units)
                     VALUES ({id}, {}, {}, 0, 0, 0, {back}, {free}, {}, {});",
                    line.product,
                    line.qty,
                    holder(line),
                    line.units
                )
                .unwrap();
            }
        }
        sql
    }
}

/// `MISSED_SEEDS=5000` tries more.
#[tokio::test]
async fn a_customer_misses_the_same_goods_when_each_line_is_looked_up_alone() {
    let customers: i64 = std::env::var("MISSED_SEEDS").map_or(250, |seeds| seeds.parse().unwrap());
    let db = Database::new();
    let state = App::open(&db.address).unwrap();
    admin::create_owner(&state, "owner", "long-password")
        .await
        .unwrap();
    let app = router(state);
    db.run(&format!(
        "INSERT INTO shops (code, name) VALUES ('A', 'Shop A'), ('B', 'Shop B');
         INSERT INTO products (code, name, search_text, sale_unit, purchase_unit, active)
             SELECT 'P' || n, 'P' || n, 'p' || n, 'pcs', 'pcs', n <> {OFF_SALE}
             FROM generate_series(1, {PRODUCTS}) n;
         INSERT INTO customers (name, phone, search_text)
             SELECT 'Someone', '09' || n, 'someone' FROM generate_series(1, {customers} + 1) n;"
    ));
    let mut ids = Ids { order: 0, sale: 0 };
    let histories: Vec<History> = (1..=customers)
        .map(|customer| {
            let mut dice = Dice(customer.unsigned_abs().wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let history = History::new(&mut dice, &mut ids);
            let rows = history.save(customer, customers + 1, &mut dice);
            // Rows are made as they would be, but nothing has to add up.
            db.run(&format!("SET session_replication_role = replica; {rows}"));
            history
        })
        .collect();

    let setup = Setup::new(&app, &db);
    let mut seen = BTreeSet::new();
    let mut lines = 0;
    for shop in [1, 2] {
        let token = setup.login("owner", Some(shop)).await;
        // PostgreSQL finds other ways once it knows what is in the tables.
        for statistics in ["", "ANALYZE"] {
            db.run(statistics);
            for (customer, history) in (1..).zip(&histories) {
                let ask = Ask {
                    name: "missed",
                    who: 0,
                    method: "GET",
                    path: format!("/customers/{customer}/missed"),
                    body: Value::Null,
                };
                let answer = send(&app, &token, "", &ask).await;
                assert!(answer.worked(), "{answer:?}");
                let fields = |row: &Value| {
                    [
                        "order_id",
                        "product_id",
                        "ordered_qty",
                        "sent_qty",
                        "missing_qty",
                    ]
                    .map(|field| row[field].as_i64().unwrap())
                };
                let rows = answer.body.as_array().unwrap().iter();
                let told: Vec<[i64; 5]> = rows.map(fields).collect();
                let wanted = history.missed(shop, &mut seen);
                assert_eq!(
                    told, wanted,
                    "customer {customer}, shop {shop}: {history:#?}"
                );
                lines += told.len();
            }
        }
    }
    println!("{lines} lines");
    assert!(lines as i64 > customers, "only {lines}");
    assert_eq!(seen.len(), 8, "only {seen:?}");
}
