//! What the shops sold and bought with the program they used before. These vouchers are only for
//! looking up. No stock, cost, debt or day of this system counts them, because the opening stock and
//! the debts from before already contain what they did. A list or a report may show them beside
//! the vouchers of this system, but only if it is asked `with_old`.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::{self, Filter, Mixed, RECENT, Scope, With, object};
use crate::parties::normal_phone;
use crate::reports::report_shop;
use crate::rights::Right;
use crate::sales::checked_date;
use crate::text;

/// Letters in the number of an old voucher.
const NUMBER: usize = 40;
/// A longer list of days would take a slow line for too long.
const MOST_DAYS: i64 = 366;
/// Days of one file. It replaces everything between its first and its last day, so one wrong
/// date must not reach far.
const FILE_DAYS: i64 = 31;
/// Vouchers saved with one question.
const AT_ONCE: usize = 1_000;

/// Which vouchers.
#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    Sales,
    Purchases,
}

/// What differs between the two.
struct Names {
    /// What a file of them is called.
    file: &'static str,
    vouchers: &'static str,
    lines: &'static str,
    voucher_id: &'static str,
    at: &'static str,
    parties: &'static str,
    /// The column with the customer or supplier, and what it is called in an answer.
    party_id: &'static str,
    party: &'static str,
    /// The column with a remark, if there is one, and what it holds.
    note: (&'static str, &'static str),
    /// What the amounts are called when they are added up.
    amount: &'static str,
    /// Where the debts from before are, and what was owed when they came in.
    debts: &'static str,
    owed: &'static str,
}

const SALES: Names = Names {
    file: "old-sales",
    vouchers: "old_sales",
    lines: "old_sale_lines",
    voucher_id: "old_sale_id",
    at: "sold_at",
    parties: "customers",
    party_id: "customer_id",
    party: "customer",
    note: ("", ""),
    amount: "sales_cents",
    debts: "sales",
    owed: "total_cents",
};

const PURCHASES: Names = Names {
    file: "old-purchases",
    vouchers: "old_purchases",
    lines: "old_purchase_lines",
    voucher_id: "old_purchase_id",
    at: "bought_at",
    parties: "suppliers",
    party_id: "supplier_id",
    party: "supplier",
    note: (", note", ", v.note"),
    amount: "bought_cents",
    debts: "purchases",
    owed: "goods_cents",
};

impl Side {
    const fn names(self) -> &'static Names {
        match self {
            Self::Sales => &SALES,
            Self::Purchases => &PURCHASES,
        }
    }

    pub const fn file(self) -> &'static str {
        self.names().file
    }

    /// Who made an old voucher is not known, so nobody has old vouchers of their own. What
    /// something was bought for is a cost.
    pub fn check(self, session: &Session) -> ApiResult<()> {
        session.require(Right::SeeAllVouchers)?;
        match self {
            Self::Sales => Ok(()),
            Self::Purchases => session.require(Right::SeeCosts),
        }
    }
}

// ------------------------------------------------------------------ bringing them in

pub struct Voucher {
    pub number: String,
    pub is_return: bool,
    pub date: String,
    pub at: Option<i64>,
    /// The customer or the supplier.
    pub party: String,
    pub phone: String,
    pub discount: i64,
    /// Transport and whatever else was added to the goods, or taken off.
    pub other: i64,
    pub total: i64,
    pub paid: i64,
    /// Only purchases have one.
    pub note: String,
    pub lines: Vec<Line>,
}

pub struct Line {
    pub code: String,
    pub name: String,
    pub qty: i64,
    pub price: i64,
    pub amount: i64,
    /// Of all of it, as the old program had it. Empty if it had none. For what was bought it is
    /// the amount with transport.
    pub cost: Option<i64>,
}

impl Voucher {
    /// Whether both rows of a file belong to one voucher.
    pub fn is_same(&self, other: &Self) -> bool {
        let voucher = |v: &Self| {
            let texts = [&v.number, &v.date, &v.party, &v.phone, &v.note].map(String::clone);
            let amounts = [v.discount, v.other, v.total, v.paid];
            (texts, amounts, v.is_return, v.at)
        };
        voucher(self) == voucher(other)
    }

    fn check(&self) -> Result<(), String> {
        let number = &self.number;
        if number.is_empty() || number.chars().count() > NUMBER {
            return Err(format!("\"{number}\" is not a voucher number"));
        }
        if self.date > clock::text(clock::today()) {
            return Err(format!("{number}: {} has not come yet", self.date));
        }
        if self.discount < 0 {
            return Err(format!("{number}: the discount is below zero"));
        }
        let goods: i64 = self.lines.iter().map(|line| line.amount).sum();
        if goods - self.discount + self.other != self.total {
            return Err(format!("{number}: the lines do not add up to the total"));
        }
        Ok(())
    }

    /// Only known if every line has one.
    fn cost(&self) -> Option<i64> {
        self.lines.iter().map(|line| line.cost).sum()
    }
}

/// Saves all of them or none. They replace everything of the shop from their first to their last
/// day, also on days that have no voucher any more, so a file can come again after something was
/// corrected in the old program. Returns how many were replaced.
pub fn save(db: &Connection, side: Side, shop: i64, vouchers: &[Voucher]) -> Result<u64, String> {
    let Names {
        vouchers: table,
        lines,
        ..
    } = side.names();
    let mut numbers = BTreeSet::new();
    for voucher in vouchers {
        voucher.check()?;
        if !numbers.insert(&voucher.number) {
            return Err(format!("{} is in the file twice", voucher.number));
        }
    }
    let failed = |error: crate::db::Error| error.to_string();
    let days = || vouchers.iter().map(|voucher| &*voucher.date);
    let (Some(from), Some(to)) = (days().min(), days().max()) else {
        return Ok(0);
    };
    let long = clock::parse(from).zip(clock::parse(to));
    if long.is_none_or(|(from, to)| (to - from).whole_days() >= FILE_DAYS) {
        return Err(format!(
            "the file goes from {from} to {to}, and {FILE_DAYS} days are the most"
        ));
    }
    let replaced = remove(db, side, shop, from, to).map_err(failed)?;
    let numbers: Vec<String> = numbers.into_iter().cloned().collect();
    let known: Option<String> = db
        .query_opt(
            &format!(
                "SELECT number || ' of ' || business_date FROM {table}
                 WHERE shop_id = $1 AND number = ANY($2) ORDER BY number LIMIT 1"
            ),
            params![shop, numbers],
            |row| row.get(0),
        )
        .map_err(failed)?;
    if let Some(known) = known {
        return Err(format!("{known} is already there, on another day"));
    }
    for some in vouchers.chunks(AT_ONCE) {
        insert(db, side, shop, some).map_err(failed)?;
    }
    db.execute(&format!("ANALYZE {table}, {lines}"), ())
        .map_err(failed)?;
    Ok(replaced)
}

/// Takes out what files brought in for these days of a shop. Returns how many vouchers.
pub fn remove(
    db: &Connection,
    side: Side,
    shop: i64,
    from: &str,
    to: &str,
) -> crate::db::Result<u64> {
    lock::old_sales(db)?;
    db.execute(
        &format!(
            "DELETE FROM {} WHERE shop_id = $1 AND business_date BETWEEN $2 AND $3",
            side.names().vouchers
        ),
        params![shop, from, to],
    )
}

fn insert(db: &Connection, side: Side, shop: i64, vouchers: &[Voucher]) -> crate::db::Result<()> {
    let Names {
        vouchers: table,
        lines: line_table,
        voucher_id,
        at,
        parties,
        party_id,
        party,
        note: (note, its_note),
        ..
    } = side.names();
    let ids = db.new_ids(table, vouchers.len())?;
    let texts = |field: fn(&Voucher) -> String| vouchers.iter().map(field).collect::<Vec<_>>();
    let amounts = |field: fn(&Voucher) -> i64| vouchers.iter().map(field).collect::<Vec<_>>();
    // A customer or product that this system does not know, or not for sure, stays a text.
    db.execute(
        &format!(
            "INSERT INTO {table} (id, shop_id, number, is_return, business_date, {at},
                                {party_id}, {party}, phone, search_text, discount_cents,
                                other_cents, total_cents, paid_cents, cost_cents{note})
         SELECT v.id, $1, v.number, v.is_return, v.day::DATE, v.at,
                (SELECT MIN(c.id) FROM {parties} c
                 WHERE c.phone = v.normal_phone AND c.search_text = v.search_text
                   AND v.normal_phone <> '' HAVING COUNT(*) = 1),
                v.party, v.phone, v.search_text, v.discount, v.other, v.total, v.paid,
                v.cost{its_note}
         FROM UNNEST($2::BIGINT[], $3::TEXT[], $4::BOOLEAN[], $5::TEXT[], $6::BIGINT[],
                     $7::TEXT[], $8::TEXT[], $9::TEXT[], $10::TEXT[], $11::BIGINT[],
                     $12::BIGINT[], $13::BIGINT[], $14::BIGINT[], $15::BIGINT[],
                     $16::TEXT[])
             AS v(id, number, is_return, day, at, party, phone, normal_phone,
                  search_text, discount, other, total, paid, cost, note)"
        ),
        params![
            shop,
            ids,
            texts(|v| v.number.clone()),
            vouchers.iter().map(|v| v.is_return).collect::<Vec<_>>(),
            texts(|v| v.date.clone()),
            vouchers.iter().map(|v| v.at).collect::<Vec<_>>(),
            texts(|v| v.party.clone()),
            texts(|v| v.phone.clone()),
            texts(|v| normal_phone(&v.phone)),
            texts(|v| text::search_text([&*v.party])),
            amounts(|v| v.discount),
            amounts(|v| v.other),
            amounts(|v| v.total),
            amounts(|v| v.paid),
            vouchers.iter().map(Voucher::cost).collect::<Vec<_>>(),
            texts(|v| v.note.clone()),
        ],
    )?;
    let lines: Vec<(i64, i64, &Line)> = ids
        .iter()
        .zip(vouchers)
        .flat_map(|(id, v)| (1..).zip(&v.lines).map(|(place, line)| (*id, place, line)))
        .collect();
    let numbers = |field: fn(&(i64, i64, &Line)) -> i64| lines.iter().map(field).collect();
    let (whose, places): (Vec<i64>, Vec<i64>) = (numbers(|l| l.0), numbers(|l| l.1));
    let (qty, price): (Vec<i64>, Vec<i64>) = (numbers(|l| l.2.qty), numbers(|l| l.2.price));
    let amount: Vec<i64> = numbers(|l| l.2.amount);
    db.execute(
        &format!(
            "INSERT INTO {line_table} ({voucher_id}, place, product_id, code, name, qty,
                                     unit_price_cents, amount_cents, cost_cents)
         SELECT l.voucher, l.place, p.id, l.code, l.name, l.qty, l.price, l.amount, l.cost
         FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::TEXT[], $4::TEXT[], $5::BIGINT[],
                     $6::BIGINT[], $7::BIGINT[], $8::BIGINT[])
             AS l(voucher, place, code, name, qty, price, amount, cost)
         LEFT JOIN products p ON LOWER(p.code) = LOWER(l.code)"
        ),
        params![
            whose,
            places,
            lines.iter().map(|l| l.2.code.clone()).collect::<Vec<_>>(),
            lines.iter().map(|l| l.2.name.clone()).collect::<Vec<_>>(),
            qty,
            price,
            amount,
            lines.iter().map(|l| l.2.cost).collect::<Vec<_>>(),
        ],
    )?;
    Ok(())
}

// ------------------------------------------------------------------ looking them up

/// What was paid and owed is what the old program said when the file was made. What is still
/// owed now is with the debts from before, so the names say `was`.
fn select(side: Side) -> String {
    let Names {
        vouchers,
        at,
        party_id,
        party,
        note: (_, note),
        ..
    } = side.names();
    format!(
        "SELECT v.id, v.number, v.is_return, v.business_date AS date, v.{at}, v.{party_id},
            v.{party}, v.phone, v.total_cents + v.discount_cents - v.other_cents AS goods_cents,
            v.discount_cents, v.other_cents, v.total_cents, v.paid_cents AS was_paid_cents,
            v.total_cents - v.paid_cents AS was_due_cents, v.cost_cents{note},
            true AS old_program
        FROM {vouchers} v"
    )
}

/// The latest sales of a product from before, in this scope and to this customer. For whoever may
/// see old sales.
pub fn recent_sales(
    db: &Connection,
    product: i64,
    scope: &Scope,
    customer: Option<i64>,
) -> ApiResult<Vec<Value>> {
    let shop_name = scope.shop_name;
    let sales = Before {
        side: Side::Sales,
        returns: false,
    };
    let bought = sales.with_party("COALESCE($2, d.shop_id)", "$4");
    Ok(db.query(
        &format!(
            "SELECT v.id AS sale_id, v.number, v.business_date AS date,
                    v.sold_at AS created_at, v.total_cents, NULLIF(v.customer, '') AS customer,
                    l.qty, l.unit_price_cents, l.unit_price_cents = 0 AS foc,
                    true AS old_program{shop_name}
             FROM old_sale_lines l JOIN old_sales v ON v.id = l.old_sale_id
             WHERE l.product_id = $1 AND NOT v.is_return AND ($2::BIGINT IS NULL OR v.shop_id = $2)
               AND v.business_date >= $3 AND ($4::BIGINT IS NULL OR {bought})
             ORDER BY v.business_date DESC, v.id DESC, l.place LIMIT {RECENT}"
        ),
        params![product, scope.shop, scope.earliest, customer],
        object,
    )?)
}

/// The same for what was bought. The program before had a code for each unit, so everything is in
/// the unit that the product is sold in.
pub fn recent_purchases(db: &Connection, product: i64, scope: &Scope) -> ApiResult<Vec<Value>> {
    let shop_name = scope.shop_name;
    Ok(db.query(
        &format!(
            "SELECT v.id AS purchase_id, v.number, v.business_date AS date, v.supplier, l.qty,
                    p.sale_unit AS unit, l.qty AS stock_qty, p.sale_unit, l.unit_price_cents,
                    l.unit_price_cents = 0 AS foc, l.cost_cents / NULLIF(l.qty, 0) AS landed_unit_cost_cents,
                    true AS old_program{shop_name}
             FROM old_purchase_lines l JOIN old_purchases v ON v.id = l.old_purchase_id
             JOIN products p ON p.id = l.product_id
             WHERE l.product_id = $1 AND NOT v.is_return AND ($2::BIGINT IS NULL OR v.shop_id = $2)
               AND v.business_date >= $3
             ORDER BY v.business_date DESC, v.id DESC, l.place LIMIT {RECENT}"
        ),
        params![product, scope.shop, scope.earliest],
        object,
    )?)
}

/// Vouchers from before for a list or a report that also has those of this system. Each has the
/// fields of the others there.
///
/// One that was not paid can be here twice, as the old voucher and as a debt from before. It is
/// shown once, with its goods and total, and with what is owed for it now. Without such a debt
/// nothing is owed: the old program often did not mark on the voucher that it was paid.
#[derive(Clone, Copy)]
pub struct Before {
    side: Side,
    returns: bool,
}

impl Before {
    /// Nothing if they were not asked for, or if this person may not see them.
    pub fn beside(side: Side, returns: bool, session: &Session, filter: &Filter) -> Option<Self> {
        (filter.with_old && side.check(session).is_ok()).then_some(Self { side, returns })
    }

    pub const fn table(self) -> &'static str {
        self.side.names().vouchers
    }

    /// The condition that a voucher of this system is not the debt of one that is in this list,
    /// which goes from `$2` to `$8`. The day of a debt is typed, so it can be another one.
    pub const fn not_shown(older: Option<Self>) -> &'static str {
        let Some(older) = older else {
            return "$8::DATE IS NOT NULL";
        };
        match (older.side, older.returns) {
            (_, true) => "$8::DATE IS NOT NULL",
            (Side::Sales, false) => {
                "NOT (s.old_debt AND EXISTS (SELECT 1 FROM old_sales b WHERE b.shop_id = s.shop_id
                     AND b.business_date BETWEEN $2 AND $8 AND b.number = SUBSTR(s.number, 5) AND NOT b.is_return))"
            }
            (Side::Purchases, false) => {
                "NOT (v.old_debt AND EXISTS (SELECT 1 FROM old_purchases b WHERE b.shop_id = v.shop_id
                     AND b.business_date BETWEEN $2 AND $8 AND b.number = SUBSTR(v.number, 5) AND NOT b.is_return))"
            }
        }
    }

    /// The debt of voucher `v` as `d`.
    pub fn debt(self) -> String {
        let debts = self.side.names().debts;
        format!(
            "{debts} d ON d.old_debt AND NOT v.is_return AND d.shop_id = v.shop_id
                 AND d.number = 'OLD ' || v.number"
        )
    }

    /// What is owed for it now.
    pub fn due(self) -> String {
        let owed = self.side.names().owed;
        format!("COALESCE(d.{owed} - d.paid_cents - d.credited_cents, 0)")
    }

    /// What was paid. The owner can say that more is owed than the voucher was for.
    pub fn paid(self) -> String {
        format!("GREATEST(v.total_cents - {}, 0)", self.due())
    }

    /// The ids of a shop's vouchers with such a debt.
    fn owed(self, shop: &str, which: &str) -> String {
        let Names {
            vouchers, debts, ..
        } = self.side.names();
        format!(
            "SELECT b.id FROM {debts} d JOIN {vouchers} b
                 ON b.shop_id = d.shop_id AND b.number = SUBSTR(d.number, 5) AND NOT b.is_return
             WHERE d.old_debt AND d.shop_id = {shop} AND {which}"
        )
    }

    /// The condition that voucher `v` was made with this customer or supplier. The debt can know whom an old voucher
    /// does not name clearly.
    pub fn with_party(self, shop: &str, party: &str) -> String {
        let party_id = self.side.names().party_id;
        let owed = self.owed(shop, &format!("d.{party_id} = {party}"));
        format!("v.{party_id} = {party} OR v.id = ANY(ARRAY({owed}))")
    }

    fn select(self) -> String {
        let (due, paid) = (self.due(), self.paid());
        // What was not paid for a return was taken off a debt.
        let credited = "GREATEST(v.total_cents - v.paid_cents, 0)";
        let party = match self.side {
            Side::Sales => {
                "v.sold_at AS created_at, COALESCE(v.customer_id, d.customer_id) AS customer_id,
                 NULLIF(v.customer, '') AS customer"
            }
            Side::Purchases => {
                "v.bought_at AS created_at, COALESCE(v.supplier_id, d.supplier_id) AS supplier_id,
                 NULLIF(v.supplier, '') AS supplier, NULLIF(v.phone, '') AS supplier_phone,
                 NULLIF(v.note, '') AS remark, false AS voided, NULL AS entered_by"
            }
        };
        let goods = "v.total_cents + v.discount_cents - v.other_cents";
        let amounts = match (self.side, self.returns) {
            (Side::Sales, false) => format!(
                "NULLIF(v.phone, '') AS customer_phone, NULL AS remark, NULL AS sold_by,
                 {goods} AS subtotal_cents, v.discount_cents, v.other_cents, v.total_cents,
                 0 AS returned_cents, {paid} AS paid_cents, 0 AS credited_cents,
                 0 AS from_ahead_cents,
                 {due} AS due_cents, d.id AS debt_id, false AS old_debt, NULL AS offline_number,
                 NULL AS steps, NULL AS salesperson, NULL AS salesperson_id"
            ),
            (Side::Sales, true) => "NULL AS sale_id, NULL AS sale_number, v.total_cents,
                 v.paid_cents AS refund_cents, NULL AS ahead_cents, NULL AS refund_method, NULL AS entered_by"
                .to_owned(),
            (Side::Purchases, false) => format!(
                "{goods} AS subtotal_cents, v.discount_cents,
                 v.total_cents - v.other_cents AS goods_cents, v.other_cents AS freight_cents,
                 NULL AS freight_method, {paid} AS paid_cents, 0 AS credited_cents,
                 {due} AS due_cents, d.id AS debt_id, false AS old_debt"
            ),
            (Side::Purchases, true) => format!(
                "NULL AS purchase_id, NULL AS purchase_number, v.total_cents,
                 v.paid_cents AS received_cents, {credited} AS credited_cents, 0 AS open_cents"
            ),
        };
        format!(
            "SELECT v.id, v.number, v.business_date AS date, {party}, {amounts}, true AS old_program"
        )
    }

    /// One shop's, the newest first, after those that were shown.
    pub fn list(
        self,
        db: &Connection,
        shop: i64,
        from: &str,
        mixed: &Mixed,
        filter: &Filter,
    ) -> ApiResult<Vec<Value>> {
        let Names {
            vouchers,
            parties,
            party_id,
            owed,
            ..
        } = self.side.names();
        let with = self.with_party("$1", "$6");
        let with = match self.side {
            Side::Sales => With::Customer(&with),
            Side::Purchases => With::Supplier(&with),
        };
        let unpaid = match self.returns {
            true => "false".to_owned(),
            false => {
                let open = format!("d.paid_cents + d.credited_cents < d.{owed}");
                format!("v.id IN ({})", self.owed("$1", &open))
            }
        };
        // Somebody can have another name or phone since then, and is still found by it. A receipt
        // has the number of the debt, and the list of debts what was owed at first.
        let known = format!(
            "IN (SELECT c.id FROM {parties} c
                 WHERE STRPOS(LOWER(REPLACE(c.search_text, ' ', '')), $5) > 0
                    OR STRPOS(LOWER(REPLACE(c.phone, ' ', '')), $5) > 0)"
        );
        let debt = format!(
            "(STRPOS(LOWER(REPLACE(d.number, ' ', '')), $5) > 0
                 OR (d.{owed} % 100 = 0 AND (d.{owed} / 100)::TEXT = $5) OR d.{party_id} {known})"
        );
        let by_party = format!("CASE WHEN v.{party_id} {known} THEN $5 END");
        let by_debt = format!("CASE WHEN v.id IN ({}) THEN $5 END", self.owed("$1", &debt));
        let note = match self.side {
            Side::Sales => "NULL",
            Side::Purchases => "v.note",
        };
        let asked = filter.condition(
            &[
                "v.number",
                "v.search_text",
                "v.phone",
                note,
                &by_party,
                &by_debt,
            ],
            Some("v.total_cents"),
            Some(&unpaid),
            with,
        )?;
        let sql = format!(
            "{} FROM (SELECT v.* FROM {vouchers} v
                      WHERE v.shop_id = $1 AND v.business_date >= $2
                        AND (v.business_date, v.id) < ($3, $4) AND v.is_return = $7 AND {asked}
                      ORDER BY v.business_date DESC, v.id DESC LIMIT {}) v
             LEFT JOIN {}",
            self.select(),
            filter.most(),
            self.debt()
        );
        Ok(db.query(
            &sql,
            params![
                shop,
                from,
                mixed.day,
                mixed.old,
                filter.typed(),
                filter.party(),
                self.returns
            ],
            object,
        )?)
    }
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    listed(&app, session, Side::Sales, filter).await
}

pub async fn list_bought(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    listed(&app, session, Side::Purchases, filter).await
}

async fn listed(app: &App, session: Session, side: Side, filter: Filter) -> ApiResult<Json<Value>> {
    side.check(&session)?;
    let vouchers = side.names().vouchers;
    let with = match side {
        Side::Sales => With::Customer("v.customer_id = $6"),
        Side::Purchases => With::Supplier("v.supplier_id = $6"),
    };
    let far_back = !filter.typed().is_empty() || filter.party().is_some();
    app.db
        .read_or_list(far_back, move |db| {
            let shops = history::shops(db, &session, filter.shop_id)?;
            // They all lie in the past, so without dates it starts with the last ones.
            let from = checked_date(filter.from.as_deref(), clock::FIRST_DAY.into())?;
            let to = checked_date(filter.to.as_deref(), clock::text(clock::today()))?;
            history::still_there(db, vouchers, filter.before_id)?;
            let (day, before) = history::start(db, vouchers, to, filter.before_id)?;
            let asked = filter.condition(
                &["v.number", "v.search_text", "v.phone"],
                Some("v.total_cents"),
                Some("NOT v.is_return AND v.paid_cents < v.total_cents"),
                with,
            )?;
            let select = select(side);
            let most = filter.most();
            let sql = format!(
                "{select} WHERE v.shop_id = $1 AND v.business_date >= $2
                   AND (v.business_date, v.id) < ($3, $4)
                   AND {asked}
                 ORDER BY v.business_date DESC, v.id DESC LIMIT {most}"
            );
            history::newest(shops, most, |shop| {
                let from = from.clone().max(session.earliest_visible(db, shop)?);
                let mut rows: Vec<Value> = db.query(
                    &sql,
                    params![shop, from, day, before, filter.typed(), filter.party()],
                    object,
                )?;
                rows.iter_mut().for_each(|row| hide_costs(&session, row));
                Ok(rows)
            })
        })
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    shown(&app, session, Side::Sales, id).await
}

pub async fn show_bought(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    shown(&app, session, Side::Purchases, id).await
}

async fn shown(app: &App, session: Session, side: Side, id: i64) -> ApiResult<Json<Value>> {
    side.check(&session)?;
    let Names {
        vouchers,
        lines: line_table,
        voucher_id,
        ..
    } = side.names();
    app.db
        .read(move |db| {
            let (shop, name): (i64, String) = db
                .query_opt(
                    &format!(
                        "SELECT h.id, h.name FROM {vouchers} v JOIN shops h ON h.id = v.shop_id
                         WHERE v.id = $1"
                    ),
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?
                .ok_or_else(ApiError::not_found)?;
            session
                .readable_shop(Some(shop))
                .map_err(|_| ApiError::not_found())?;
            let mut voucher = db
                .query_opt(
                    &format!("{} WHERE v.id = $1 AND v.business_date >= $2", select(side)),
                    params![id, session.earliest_visible(db, shop)?],
                    object,
                )?
                .ok_or_else(ApiError::not_found)?;
            hide_costs(&session, &mut voucher);
            voucher["shop_id"] = json!(shop);
            voucher["shop"] = json!(name);
            let mut lines: Vec<Value> = db.query(
                &format!(
                    "SELECT product_id, code, name, qty, unit_price_cents, amount_cents, cost_cents
                     FROM {line_table} WHERE {voucher_id} = $1 ORDER BY place"
                ),
                [id],
                object,
            )?;
            lines.iter_mut().for_each(|line| hide_costs(&session, line));
            voucher["lines"] = Value::Array(lines);
            Ok(Json(voucher))
        })
        .await
}

fn hide_costs(session: &Session, row: &mut Value) {
    if let (false, Some(fields)) = (session.may(Right::SeeCosts), row.as_object_mut()) {
        for name in ["cost_cents", "gross_profit_cents", "without_cost"] {
            fields.remove(name);
        }
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum By {
    Day,
    Month,
    Shop,
    #[serde(rename = "customer", alias = "supplier")]
    Party,
}

impl By {
    /// What each row says beside the amounts, what it adds up, and which rows come first.
    fn rows(self, side: Side) -> (String, String, String) {
        let Names {
            party_id,
            party,
            amount,
            ..
        } = side.names();
        let (names, group, order) = match self {
            Self::Day => (
                "v.business_date AS date, v.shop_id, h.name AS shop",
                "v.business_date, v.shop_id, h.name",
                "v.business_date DESC, v.shop_id",
            ),
            Self::Month => (
                "TO_CHAR(v.business_date, 'YYYY-MM') AS month, v.shop_id, h.name AS shop",
                "month, v.shop_id, h.name",
                "month DESC, v.shop_id",
            ),
            Self::Shop => (
                "v.shop_id, h.name AS shop, MIN(v.business_date) AS first_date,
                 MAX(v.business_date) AS last_date",
                "v.shop_id, h.name",
                "v.shop_id",
            ),
            // One whom this system does not know is told apart by what the old program wrote.
            Self::Party => {
                return (
                    format!(
                        "v.{party_id}, MAX(v.{party}) AS {party}, MAX(v.phone) AS phone,
                         MIN(v.business_date) AS first_date, MAX(v.business_date) AS last_date"
                    ),
                    format!(
                        "v.{party_id}, CASE WHEN v.{party_id} IS NULL THEN v.search_text END,
                         CASE WHEN v.{party_id} IS NULL THEN v.phone END"
                    ),
                    format!("net_{amount} DESC, {party}, phone, v.{party_id}"),
                );
            }
        };
        (names.to_owned(), group.to_owned(), order.to_owned())
    }
}

fn sums(side: Side) -> String {
    let amount = side.names().amount;
    let profit = match side {
        Side::Sales => {
            "COALESCE(SUM((v.total_cents - v.other_cents - v.cost_cents) * d.sign), 0)
                AS gross_profit_cents,"
        }
        Side::Purchases => "",
    };
    format!(
        "COUNT(*) FILTER (WHERE NOT v.is_return) AS vouchers,
         COALESCE(SUM(v.total_cents) FILTER (WHERE NOT v.is_return), 0) AS {amount},
         COUNT(*) FILTER (WHERE v.is_return) AS returns,
         COALESCE(SUM(v.total_cents) FILTER (WHERE v.is_return), 0) AS returns_cents,
         COALESCE(SUM(v.total_cents * d.sign), 0) AS net_{amount},
         COALESCE(SUM(v.other_cents * d.sign), 0) AS other_cents,
         COALESCE(SUM(v.cost_cents * d.sign), 0) AS cost_cents, {profit}
         COUNT(*) FILTER (WHERE v.cost_cents IS NULL) AS without_cost"
    )
}

#[derive(Deserialize)]
pub struct Totals {
    by: By,
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
}

/// What came in with the old program, added up.
pub async fn totals(
    State(app): State<App>,
    session: Session,
    Query(asked): Query<Totals>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeProfit)?;
    added_up(&app, session, Side::Sales, asked).await
}

pub async fn totals_bought(
    State(app): State<App>,
    session: Session,
    Query(asked): Query<Totals>,
) -> ApiResult<Json<Value>> {
    Side::Purchases.check(&session)?;
    added_up(&app, session, Side::Purchases, asked).await
}

async fn added_up(
    app: &App,
    session: Session,
    side: Side,
    asked: Totals,
) -> ApiResult<Json<Value>> {
    // For single days this is nearly the list of vouchers, so the same people see it.
    let names_people = asked.by == By::Party;
    // Nobody needs the right to see profit for purchases, so no way of adding them up may say
    // more than their list.
    let as_listed = names_people || side == Side::Purchases;
    if names_people {
        session.require(Right::SeeAllVouchers)?;
    }
    let shop = report_shop(&session, asked.shop_id)?;
    let from = checked_date(asked.from.as_deref(), clock::FIRST_DAY.into())?;
    let to = checked_date(asked.to.as_deref(), clock::text(clock::today()))?;
    if asked.by == By::Day {
        let days = clock::parse(&from).zip(clock::parse(&to));
        let days = days.map(|(from, to)| (to - from).whole_days());
        if days.is_none_or(|days| days >= MOST_DAYS) {
            return Err(ApiError::invalid("period_too_long"));
        }
    }
    app.db
        .report(move |db| {
            let from = match shop {
                Some(shop) if as_listed => from.clone().max(session.earliest_visible(db, shop)?),
                _ => from.clone(),
            };
            let source = format!(
                "FROM {} v JOIN shops h ON h.id = v.shop_id
                 CROSS JOIN LATERAL (SELECT CASE WHEN v.is_return THEN -1 ELSE 1 END) d(sign)
                 WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3",
                side.names().vouchers
            );
            let (names, group, order) = asked.by.rows(side);
            let sums = sums(side);
            let mut rows: Vec<Value> = db.query(
                &format!(
                    "SELECT {names}, {sums} {source} GROUP BY {group} ORDER BY {order} LIMIT {}",
                    match asked.by {
                        By::Party => "500",
                        _ => "ALL",
                    }
                ),
                params![shop, from, to],
                object,
            )?;
            let mut all: Value =
                db.query_one(&format!("SELECT {sums} {source}"), params![shop, from, to], object)?;
            rows.iter_mut().for_each(|row| hide_costs(&session, row));
            hide_costs(&session, &mut all);
            Ok(Json(json!({ "from": from, "to": to, "totals": all, "rows": rows })))
        })
        .await
}
