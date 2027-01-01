//! Sales for cash that took place while the server could not be reached.
//!
//! The goods are gone and the money is in the drawer, so nothing about such a sale is refused
//! because of what happened meanwhile. What does not match goes on a list for the owner.
//!
//! Whoever signs in at a shop that allows it gets a pass. It records this person's sales of this
//! day in this shop and opens nothing else, so the computer can send them later, whoever is
//! signed in then.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::{self, Pass, Session};
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::rights::Right;
use crate::sales::{NewSale, NewSaleLine, When, post_sale};
use crate::vouchers::{Sent, parse};

/// How far a computer's clock may be off before the owner hears of it.
const CLOCK_OFF: u64 = 10 * 60;
/// Nobody makes so many sales in one day without any of them arriving.
const MOST_MISSING: i64 = 1_000;

pub async fn pass(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::Sell)?;
    let token = auth::new_token()?;
    app.write_as(session, move |db, session| {
        session.require(Right::Sell)?;
        let (today, now) = (clock::text(clock::today()), clock::now());
        // The code of a shop can still change, but its passes stay different from each other.
        let number: String = db
            .query_opt(
                "INSERT INTO offline_passes (id, token_hash, number, user_id, shop_id,
                                             business_date, created_at)
                 SELECT p.id, $1, s.code || '-T' || p.id, $2, s.id, $4, $5
                 FROM shops s, (SELECT NEXTVAL(PG_GET_SERIAL_SEQUENCE('offline_passes', 'id')) AS id) p
                 WHERE s.id = $3 AND s.sells_offline RETURNING number",
                params![
                    auth::token_hash(&token),
                    session.user_id,
                    session.shop()?,
                    today,
                    now
                ],
                |row| row.get(0),
            )?
            .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "offline_sales_off"))?;
        Did::new("offline_pass").numbered(&number).save(db, session)?;
        Ok(Json(
            json!({ "token": token, "number": number, "date": today, "now": now }),
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineSale {
    /// The first sale with a pass is 1.
    place: i64,
    /// By the clock of the computer, in seconds since 1970.
    sold_at: i64,
    customer_id: Option<i64>,
    lines: Vec<OfflineLine>,
    #[serde(default)]
    discount_cents: i64,
    paid_cents: i64,
    remark: Option<String>,
    salesperson_id: Option<i64>,
    parked_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineLine {
    product_id: i64,
    qty: i64,
    /// The price number, and what the customer paid by it.
    price_level: i64,
    unit_price_cents: i64,
    #[serde(default)]
    discount_cents: i64,
    #[serde(default)]
    foc: bool,
    /// The pieces in one, as the computer knew it.
    units: Option<i64>,
}

pub async fn record(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let token = auth::token_of(&headers)?.to_owned();
    let input: OfflineSale = parse(&body)?;
    if input.place < 1 {
        return Err(ApiError::invalid("invalid_request"));
    }
    let route = format!("offline-sale/{}", auth::token_hash(&token));
    let sent = Sent::new(&headers, &route, None, &body)?;
    app.db
        .write(move |db| {
            activity::told(db, || {
                let (session, pass) = Session::of_pass(db, &token)?;
                let slip = Slip {
                    number: format!("{}-{}", pass.number, input.place),
                    sold_at: believed(&pass, input.sold_at, clock::now())?,
                    pass: &pass,
                    sale: &input,
                };
                match sent.once(db, || slip.save(db, &session, None)) {
                    Err(error) if error.code == "idempotency_key_reused" => {
                        let Some(other) = sent_before(db, &session, &sent.key)? else {
                            return Err(error);
                        };
                        if slip.is_in(db, &other)? {
                            return slip.link(db, &session, &other);
                        }
                        let again = Sent {
                            key: format!("{}/slip", sent.key),
                            fingerprint: sent.fingerprint.clone(),
                        };
                        again.once(db, || slip.save(db, &session, Some(other.id)))
                    }
                    saved => saved,
                }
                .map(Json)
            })
        })
        .await
}

/// A sale the computer had tried to send in the usual way, without getting an answer.
struct Other {
    id: i64,
    number: String,
    date: String,
    /// All of it was paid at once, and nothing with money that the customer had paid ahead.
    paid: bool,
}

fn sent_before(db: &Connection, session: &Session, key: &str) -> ApiResult<Option<Other>> {
    let found = db.query_opt(
        "SELECT s.id, s.number, s.business_date, (r.answer ->> 'due_cents')::BIGINT = 0
                AND COALESCE((r.answer ->> 'from_ahead_cents')::BIGINT, 0) = 0
         FROM (SELECT response::JSONB AS answer FROM requests WHERE key = $1) r
         JOIN sales s ON s.id = (r.answer ->> 'id')::BIGINT AND s.number = r.answer ->> 'number'
         WHERE s.user_id = $2 AND s.shop_id = $3 AND r.answer ->> 'offline_number' IS NULL",
        params![key, session.user_id, session.shop()?],
        |row| {
            Ok(Other {
                id: row.get(0)?,
                number: row.get(1)?,
                date: row.get(2)?,
                paid: row.get(3)?,
            })
        },
    )?;
    Ok(found)
}

/// One sale as the slip in the customer's hand has it.
struct Slip<'a> {
    number: String,
    sold_at: i64,
    pass: &'a Pass,
    sale: &'a OfflineSale,
}

impl Slip<'_> {
    fn save(&self, db: &Connection, session: &Session, other: Option<i64>) -> ApiResult<Value> {
        lock::keep_links(db)?;
        if let Some(parked) = self.sale.parked_id {
            // It may be gone. The sale took place all the same.
            db.later(
                "DELETE FROM parked
                 WHERE id = $1 AND user_id = $2 AND shop_id = $3 AND kind = 'sale'",
                params![parked, session.user_id, session.shop()?],
            )?;
        }
        let last: i64 = db.query_one(
            "SELECT COALESCE(MAX(place), 0) FROM offline_sales WHERE pass_id = $1",
            [self.pass.id],
            |row| row.get(0),
        )?;
        if self.sale.place - last > MOST_MISSING {
            return Err(ApiError::invalid("invalid_request"));
        }
        let when = When {
            at: self.sold_at,
            date: self.pass.date.clone(),
            over: true,
            agreed: Vec::new(),
            had: Vec::new(),
            full: Vec::new(),
        };
        let mut sale = self.sale.usual();
        if let Some(person) = sale.salesperson_id
            && !db.exists("SELECT 1 FROM people WHERE id = $1", [person])?
        {
            // The sale took place, whatever name came with it.
            sale.salesperson_id = None;
        }
        let saved = post_sale(db, session, &sale, &when)?;
        let id = saved["id"]
            .as_i64()
            .ok_or_else(|| ApiError::internal("no id"))?;
        let number = &saved["number"];
        self.number_leads_to(db, id)?;
        let discounted = sale.discount_cents != 0
            || sale
                .lines
                .iter()
                .any(|line| line.foc || line.discount_cents != 0);
        let allowed = self.pass.active_here
            && session.may(Right::Sell)
            && (session.may(Right::Discount) || !discounted);
        self.compare(db, id, !allowed, other)?;
        Ok(json!({
            "id": id, "number": number, "offline_number": self.number,
            "total_cents": saved["total_cents"],
        }))
    }

    /// Whether it is new that it does.
    fn number_leads_to(&self, db: &Connection, sale: i64) -> ApiResult<bool> {
        let new = db.execute(
            "INSERT INTO offline_sales (sale_id, pass_id, place, number, told_at, recorded_at)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
            params![
                sale,
                self.pass.id,
                self.sale.place,
                self.number,
                self.sale.sold_at,
                clock::now()
            ],
        )?;
        let known = "SELECT 1 FROM offline_sales WHERE sale_id = $1 AND number = $2";
        match db.exists(known, params![sale, self.number])? {
            true => Ok(new > 0),
            // Two different sales with the same number on their slips.
            false => Err(ApiError::conflict("offline_number_used")),
        }
    }

    /// The usual sale arrived after all, so the number on the slip leads to it.
    fn link(&self, db: &Connection, session: &Session, other: &Other) -> ApiResult<Json<Value>> {
        match self.number_leads_to(db, other.id)? {
            false => activity::nothing_new(db),
            true => Did::new("offline_linked")
                .of(other.id)
                .numbered(&other.number)
                .with("offline_number", self.number.as_str())
                .save(db, session)?,
        }
        Ok(Json(json!({
            "id": other.id, "number": other.number, "offline_number": self.number,
            "total_cents": self.sale.paid_cents,
        })))
    }

    /// Whether the usual sale is this one: the same day, goods, prices and customer, and all of
    /// it paid in cash. If anything was changed in between, both are written down.
    fn is_in(&self, db: &Connection, other: &Other) -> ApiResult<bool> {
        if other.date != self.pass.date || !other.paid {
            return Ok(false);
        }
        let same = db.exists(
            "SELECT 1 FROM sales s WHERE id = $1 AND customer_id IS NOT DISTINCT FROM $2
                 AND discount_cents = $3 AND total_cents = $4
                 AND NOT EXISTS (SELECT 1 FROM receipts r
                                 JOIN payment_methods m ON m.id = r.method_id
                                 WHERE r.sale_id = s.id AND NOT m.cash)",
            params![
                other.id,
                self.sale.customer_id,
                self.sale.discount_cents,
                self.sale.paid_cents
            ],
        )?;
        let lines: Vec<(i64, i64, i64, i64, bool)> = db.query(
            "SELECT product_id, qty, unit_price_cents, discount_cents, foc FROM sale_lines
             WHERE sale_id = $1 ORDER BY id",
            [other.id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        let own = self.sale.lines.iter().map(|line| {
            (
                line.product_id,
                line.qty,
                line.unit_price_cents,
                line.discount_cents,
                line.foc,
            )
        });
        Ok(same && own.eq(lines))
    }

    /// Writes down what the owner should know. The stock of these goods and the totals of the
    /// day are locked by now, so a count either sees this sale or is seen here.
    fn compare(
        &self,
        db: &Connection,
        sale: i64,
        not_allowed: bool,
        other: Option<i64>,
    ) -> ApiResult<()> {
        let clock_off = self.sale.sold_at.abs_diff(self.sold_at) > CLOCK_OFF;
        let late = clock::text(clock::today()) > self.pass.date;
        let told = self
            .sale
            .lines
            .iter()
            .filter_map(|line| Some((line.product_id, line.units?)));
        let (packs, units): (Vec<i64>, Vec<i64>) = told.unzip();
        db.later(
            COMPARE,
            params![sale, not_allowed, clock_off, late, packs, units, other],
        )?;
        Ok(())
    }
}

/// The time of a sale. A computer's clock can be wrong, but the sale was after the pass was
/// given out, on the same day, and before now.
fn believed(pass: &Pass, told: i64, now: i64) -> ApiResult<i64> {
    let day = clock::parse(&pass.date).ok_or_else(|| ApiError::internal("a pass without a day"))?;
    let latest = clock::day_end(day).min(now).max(pass.created_at);
    Ok(told.clamp(pass.created_at, latest))
}

impl OfflineSale {
    fn usual(&self) -> NewSale {
        let line = |line: &OfflineLine| NewSaleLine {
            product_id: line.product_id,
            qty: line.qty,
            price_level: Some(line.price_level),
            unit_price_cents: Some(line.unit_price_cents),
            discount_cents: line.discount_cents,
            foc: line.foc,
        };
        NewSale {
            customer_id: self.customer_id,
            price_level: None,
            lines: self.lines.iter().map(line).collect(),
            paid_cents: Some(self.paid_cents),
            payments: Vec::new(),
            due_cents: 0,
            discount_cents: self.discount_cents,
            remark: self.remark.clone(),
            salesperson_id: self.salesperson_id,
            parked_id: None,
            order_id: None,
            photos: Vec::new(),
            seen_sales: 0,
        }
    }
}

const COMPARE: &str = "WITH sale AS (
         SELECT s.id, s.shop_id, s.business_date, s.created_at, h.sell_without_stock
         FROM sales s JOIN shops h ON h.id = s.shop_id WHERE s.id = $1
     ), lines AS (
         SELECT DISTINCT product_id, COALESCE(stock_product_id, product_id) AS holder,
                unit_price_cents, list_price_cents, foc, units
         FROM sale_lines WHERE sale_id = $1
     ), holders AS (SELECT DISTINCT holder FROM lines
     ), added AS (
         INSERT INTO offline_differences (sale_id, kind, product_id, paid_cents, price_cents,
                                          on_hand)
         SELECT $1, 'price', product_id, unit_price_cents, list_price_cents, NULL
         FROM lines WHERE NOT foc AND unit_price_cents IS DISTINCT FROM list_price_cents
         UNION ALL
         SELECT DISTINCT $1, 'off_sale', p.id, NULL::BIGINT, NULL::BIGINT, NULL::BIGINT
         FROM lines l JOIN products p ON p.id = l.product_id WHERE NOT p.active
         UNION ALL
         SELECT $1, 'below_zero', k.product_id, NULL, NULL, k.qty
         FROM sale s JOIN stock k ON k.shop_id = s.shop_id JOIN holders ON holder = k.product_id
         WHERE k.qty < 0 AND NOT s.sell_without_stock
         UNION ALL
         SELECT $1, 'shelf_counted', holder, NULL, NULL, NULL FROM sale s, holders
         WHERE EXISTS (
                 SELECT 1 FROM stock_checks c JOIN stock_check_lines l ON l.check_id = c.id
                 WHERE c.shop_id = s.shop_id AND c.business_date >= s.business_date
                   AND c.created_at >= s.created_at AND l.product_id = holder)
            OR EXISTS (
                 SELECT 1 FROM stock_adjustments a JOIN products p ON p.id = a.product_id
                 WHERE a.shop_id = s.shop_id AND a.business_date >= s.business_date
                   AND a.created_at >= s.created_at
                   AND COALESCE(p.base_product_id, p.id) = holder)
         UNION ALL
         SELECT $1, 'drawer_counted', NULL, NULL, NULL, NULL FROM sale s
         WHERE EXISTS (SELECT 1 FROM cash_counts c WHERE c.shop_id = s.shop_id
                       AND c.business_date = s.business_date)
         UNION ALL SELECT $1, 'not_allowed', NULL, NULL, NULL, NULL WHERE $2
     UNION ALL SELECT $1, 'clock', NULL, NULL, NULL, NULL WHERE $3
         UNION ALL SELECT $1, 'late', NULL, NULL, NULL, NULL WHERE $4
         RETURNING 1
     ), packs AS (
         INSERT INTO offline_differences (sale_id, kind, product_id, told_units, units)
         SELECT DISTINCT $1, 'units', t.product_id, t.units, l.units
         FROM UNNEST($5::BIGINT[], $6::BIGINT[]) t(product_id, units)
         JOIN lines l ON l.product_id = t.product_id WHERE t.units <> l.units
         RETURNING 1
     ), twice AS (
         INSERT INTO offline_differences (sale_id, kind, other_sale_id)
         SELECT $1, 'sent_twice', $7::BIGINT WHERE $7::BIGINT IS NOT NULL
         RETURNING 1)
     UPDATE offline_sales SET open = true
     WHERE sale_id = $1 AND EXISTS (SELECT 1 FROM added UNION ALL SELECT 1 FROM packs
                                    UNION ALL SELECT 1 FROM twice)";

#[derive(Deserialize)]
pub struct Which {
    shop_id: Option<i64>,
    /// Only those with something the owner has not seen.
    #[serde(default)]
    open: bool,
    before_id: Option<i64>,
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(which): Query<Which>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let open = if which.open { "o.open" } else { "true" };
            let sql = format!(
                "SELECT o.sale_id, s.number, o.number AS offline_number, s.shop_id, h.name AS shop,
                        s.business_date AS date, s.created_at AS sold_at, o.told_at,
                        o.recorded_at,
                        u.username AS sold_by, s.total_cents, o.open, w.username AS seen_by,
                        o.seen_at
                 FROM offline_sales o JOIN sales s ON s.id = o.sale_id
                 JOIN shops h ON h.id = s.shop_id JOIN users u ON u.id = s.user_id
                 LEFT JOIN users w ON w.id = o.seen_by
                 WHERE {open} AND ($1::BIGINT IS NULL OR s.shop_id = $1) AND o.sale_id < $2
                 ORDER BY o.sale_id DESC LIMIT 100"
            );
            let before = which.before_id.unwrap_or(i64::MAX);
            let mut rows: Vec<Value> = db.query(&sql, params![which.shop_id, before], object)?;
            let ids: Vec<i64> = rows
                .iter()
                .filter_map(|row| row["sale_id"].as_i64())
                .collect();
            let differences: Vec<Value> = db.query(
                "SELECT d.sale_id, d.kind, d.product_id, p.code, p.name, d.paid_cents,
                        d.price_cents, d.on_hand, d.told_units, d.units, d.other_sale_id,
                        s.number AS other_number
                 FROM offline_differences d LEFT JOIN products p ON p.id = d.product_id
                 LEFT JOIN sales s ON s.id = d.other_sale_id
                 WHERE d.sale_id = ANY($1) ORDER BY d.id",
                params![ids],
                object,
            )?;
            for row in &mut rows {
                let own = differences
                    .iter()
                    .filter(|one| one["sale_id"] == row["sale_id"]);
                row["differences"] = own.cloned().collect();
            }
            Ok(Json(json!(rows)))
        })
        .await
}

/// The owner has looked at what did not match.
pub async fn seen(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.write_as(session, move |db, session| {
        session.require_owner()?;
        let changed = db.execute(
            "UPDATE offline_sales SET open = false, seen_by = $2, seen_at = $3
             WHERE sale_id = $1 AND open",
            params![id, session.user_id, clock::now()],
        )?;
        match changed {
            0 => activity::nothing_new(db),
            _ => Did::new("offline_seen")
                .of(id)
                .at_shop_of("sales", id)
                .called(Name::Number("sales", id))
                .save(db, session)?,
        }
        match db.exists("SELECT 1 FROM offline_sales WHERE sale_id = $1", [id])? {
            true => Ok(Json(json!({ "sale_id": id }))),
            false => Err(ApiError::not_found()),
        }
    })
    .await
}

/// Slips that were given out and never came, each run of them once. A computer that broke, or
/// somebody who removed a sale from it, leaves such a gap when later sales arrive.
pub async fn missing(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(|db| {
            let rows: Vec<Value> = db.query(
                "SELECT p.id AS pass_id, p.number, g.first, g.last, p.shop_id, h.name AS shop,
                        u.username AS sold_by, p.business_date AS date
                 FROM (SELECT pass_id, place - 1 AS last,
                              COALESCE(LAG(place) OVER (PARTITION BY pass_id ORDER BY place), 0) + 1
                                  AS first
                       FROM offline_sales) g
                 JOIN offline_passes p ON p.id = g.pass_id AND g.last > p.missing_seen
                 JOIN shops h ON h.id = p.shop_id JOIN users u ON u.id = p.user_id
                 WHERE g.first <= g.last ORDER BY p.id DESC, g.first LIMIT 100",
                (),
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shown {
    /// The end of the last gap on the owner's screen.
    last: i64,
}

/// The owner knows of the slips of this pass that never came, up to the last one shown.
pub async fn missing_seen(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let shown: Shown = parse(&body)?;
    app.write_as(session, move |db, session| {
        session.require_owner()?;
        let changed: Option<bool> = db.query_opt(
            "UPDATE offline_passes SET missing_seen = GREATEST(missing_seen, LEAST($2,
                 (SELECT COALESCE(MAX(place), 0) FROM offline_sales WHERE pass_id = $1)))
             WHERE id = $1 RETURNING new.missing_seen > old.missing_seen",
            params![id, shown.last],
            |row| row.get(0),
        )?;
        match changed.ok_or_else(ApiError::not_found)? {
            false => activity::nothing_new(db),
            true => Did::new("missing_seen")
                .of(id)
                .at_shop_of("offline_passes", id)
                .called(Name::Number("offline_passes", id))
                .with("last", shown.last)
                .save(db, session)?,
        }
        Ok(Json(json!({ "pass_id": id })))
    })
    .await
}
