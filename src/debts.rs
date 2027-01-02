//! What customers owe. Money for several vouchers at once, and the value of goods that come
//! back, clear the oldest of them first.

use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name};
use crate::ahead::{self, Less};
use crate::auth::Session;
use crate::cash;
use crate::clock;
use crate::db::{self, Connection, Row, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::guesses::Lookups;
use crate::history::object;
use crate::links::Holder;
use crate::money;
use crate::rights::Right;
use crate::sales::only_own;
use crate::vouchers::{Sent, next_number, parse};

/// The shops whose vouchers `$2` takes money for.
const IN_REACH: &str = "(s.shop_id = $2 OR (SELECT takes_all_payments FROM shops WHERE id = $2))";

/// A sale that something is still owed for.
pub struct Debt {
    pub sale: i64,
    pub number: String,
    pub shop: i64,
    pub date: String,
    pub due: i64,
}

impl Debt {
    pub fn from_row(row: &Row) -> db::Result<Self> {
        Ok(Self {
            sale: row.get(0)?,
            number: row.get(1)?,
            shop: row.get(2)?,
            date: row.get(3)?,
            due: row.get(4)?,
        })
    }
}

/// What a customer owes that `shop` takes money for, in the order in which it is cleared.
pub fn of_customer(db: &Connection, customer: i64, shop: i64) -> ApiResult<Vec<Debt>> {
    unpaid_where(db, customer, shop, IN_REACH)
}

/// The same for the shop's own vouchers alone.
pub fn in_shop(db: &Connection, customer: i64, shop: i64) -> ApiResult<Vec<Debt>> {
    unpaid_where(db, customer, shop, "s.shop_id = $2")
}

fn unpaid_where(db: &Connection, customer: i64, shop: i64, which: &str) -> ApiResult<Vec<Debt>> {
    Ok(db.query(
        &format!(
            "SELECT s.id, s.number, s.shop_id, s.business_date,
                    s.total_cents - s.paid_cents - s.credited_cents
             FROM sales s WHERE s.customer_id = $1 AND {which}
               AND s.paid_cents + s.credited_cents < s.total_cents
             ORDER BY s.business_date, s.id"
        ),
        [customer, shop],
        Debt::from_row,
    )?)
}

/// Uses up `amount` on these debts in order. Gives how much each one gets, without those that
/// get nothing.
pub fn clear(debts: Vec<Debt>, mut amount: i64) -> Vec<(Debt, i64)> {
    let mut cleared = Vec::new();
    for debt in debts {
        let part = debt.due.min(amount);
        if part == 0 {
            break;
        }
        amount -= part;
        cleared.push((debt, part));
    }
    cleared
}

/// Sale ids and amounts, as two lists for the database.
pub fn columns(cleared: &[(Debt, i64)]) -> (Vec<i64>, Vec<i64>) {
    cleared
        .iter()
        .map(|(debt, part)| (debt.sale, *part))
        .unzip()
}

fn lock_days<'a>(
    db: &Connection,
    cleared: impl IntoIterator<Item = &'a (Debt, i64)>,
    here: (i64, &'a str),
) -> ApiResult<()> {
    let sold = cleared
        .into_iter()
        .map(|(debt, _)| (debt.shop, debt.date.as_str()));
    let places: Vec<(i64, &str)> = sold.chain([here]).collect();
    Ok(lock::days(db, &places)?)
}

/// The value of goods that came back, as it comes off what the customer owes. What is left of
/// it goes back in money.
pub struct Credit {
    cleared: Vec<(Debt, i64)>,
    pub refund: i64,
}

impl Credit {
    /// Whoever owes these debts must be locked.
    pub fn split(debts: Vec<Debt>, total: i64) -> Self {
        let cleared = clear(debts, total);
        let refund = total - cleared.iter().map(|(_, part)| part).sum::<i64>();
        Self { cleared, refund }
    }

    /// Refuses when it is another amount `now` than the person at the counter was told.
    /// `others` tells whether the debts are of vouchers that this person may not see.
    pub fn expect(
        &self,
        session: &Session,
        lookups: &Lookups,
        (seen, now): (Option<i64>, i64),
        others: impl FnOnce() -> ApiResult<bool>,
    ) -> ApiResult<()> {
        let Some(seen) = seen else {
            return Ok(());
        };
        // Trying amounts would find out what a customer owes, also when the guess is right.
        let others = others()?;
        if others {
            lookups.check(session.user_id)?;
        }
        if seen == now {
            return Ok(());
        }
        if others {
            lookups.count(session.user_id)?;
        }
        let now = json!({ "seen_refund_cents": now });
        Err(ApiError::conflict("refund_changed").with(now))
    }

    /// Which debts it cleared, for people who may see them.
    pub fn shown(&self) -> Vec<Value> {
        let part = |(debt, part): &(Debt, i64)| {
            json!({ "sale_id": debt.sale, "number": debt.number, "date": debt.date,
                    "amount_cents": part })
        };
        self.cleared.iter().map(part).collect()
    }

    /// Comes after the return got its number. `others` are debts that what stays here pays next.
    pub fn lock_days(
        &self,
        db: &Connection,
        others: &[(Debt, i64)],
        here: (i64, &str),
    ) -> ApiResult<()> {
        lock_days(db, self.cleared.iter().chain(others), here)
    }

    pub fn save(&self, db: &Connection, return_id: i64) -> ApiResult<()> {
        if self.cleared.is_empty() {
            return Ok(());
        }
        let (sales, parts) = columns(&self.cleared);
        db.execute(
            "INSERT INTO sale_credits (return_id, sale_id, amount_cents)
             SELECT $1, sale, part FROM UNNEST($2::BIGINT[], $3::BIGINT[]) t(sale, part)",
            params![return_id, sales, parts],
        )?;
        db.execute(
            "UPDATE sales SET credited_cents = credited_cents + part
             FROM UNNEST($1::BIGINT[], $2::BIGINT[]) t(sale, part) WHERE id = sale",
            params![sales, parts],
        )?;
        Ok(())
    }
}

/// Going through all customers would show everyone's credit sales, so whoever may not see the
/// vouchers of others can look up only so many of them.
pub fn has_others(db: &Connection, session: &Session, customer: i64, shop: i64) -> ApiResult<bool> {
    Ok(db.exists(
        &format!(
            "SELECT 1 FROM sales s WHERE s.customer_id = $1 AND {IN_REACH}
               AND (s.user_id <> $3 OR s.shop_id <> $2 AND NOT $4)
               AND s.paid_cents + s.credited_cents < s.total_cents"
        ),
        params![customer, shop, only_own(session), session.is_owner()],
    )?)
}

/// What a customer still owes this shop: voucher, date and amount only, at any age. The first
/// is the next one that a payment clears.
pub async fn unpaid(
    State(app): State<App>,
    session: Session,
    Path(customer): Path<i64>,
) -> ApiResult<Json<Value>> {
    let lookups = app.lookups.clone();
    app.db
        .read(move |db| {
            session.require(Right::CollectDebts)?;
            let shop = session.shop()?;
            if has_others(db, &session, customer, shop)? {
                lookups.count(session.user_id)?;
            }
            let rows: Vec<Value> = db.query(
                &format!(
                    "SELECT s.id, s.number, s.business_date AS date, s.shop_id, h.name AS shop,
                            s.total_cents - s.paid_cents - s.credited_cents AS due_cents
                     FROM sales s JOIN shops h ON h.id = s.shop_id
                     WHERE s.customer_id = $1 AND {IN_REACH}
                       AND s.paid_cents + s.credited_cents < s.total_cents
                     ORDER BY s.business_date, s.id"
                ),
                [customer, shop],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// The sum of it alone, for whoever takes goods back and has to say what is left to hand out.
pub async fn due(
    State(app): State<App>,
    session: Session,
    Path(customer): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::TakeReturns)?;
    let lookups = app.lookups.clone();
    app.db
        .read(move |db| {
            let shop = session.shop()?;
            let ahead = ahead::ask(db, customer, shop)?.one()?;
            if has_others(db, &session, customer, shop)?
                || (ahead > 0 && only_own(&session).is_some())
            {
                lookups.count(session.user_id)?;
            }
            let debts = of_customer(db, customer, shop)?;
            let due: i64 = debts.iter().map(|debt| debt.due).sum();
            Ok(Json(json!({ "due_cents": due, "ahead_cents": ahead })))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewReceipt {
    amount_cents: i64,
    /// What all vouchers together still needed when they looked.
    seen_due_cents: i64,
    /// How it was paid. Left out: in cash.
    method_id: Option<i64>,
    /// The customer paid more than they owe and leaves the rest with the shop.
    #[serde(default)]
    keep_rest: bool,
}

static RECEIPT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO receipts (number, shop_id, customer_id, user_id, business_date, amount_cents,
                               ahead_cents, method_id)
         VALUES ($1, $2, $3, $4, $5, $6, $8, {}) RETURNING id",
        cash::method("$7")
    )
});

/// One payment for all that a customer owes, or for the oldest part of it.
pub async fn pay(
    State(app): State<App>,
    session: Session,
    Path(customer): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewReceipt = parse(&body)?;
    let route = format!("customer-receipt/{customer}");
    let lookups = app.lookups.clone();
    let sent = Sent::new(&headers, &route, session.shop().ok(), &body)?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::CollectDebts)?;
        lock::customer(db, customer)?;
        lock::keep_links(db)?;
        if !db.exists("SELECT 1 FROM customers WHERE id = $1", [customer])? {
            return Err(ApiError::not_found());
        }
        let shop = session.shop()?;
        let others = has_others(db, session, customer, shop)?;
        if others {
            lookups.check(session.user_id)?;
        }
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        let debts = of_customer(db, customer, shop)?;
        let due: i64 = debts.iter().map(|debt| debt.due).sum();
        let refused = if input.seen_due_cents != due {
            Some(ApiError::conflict("due_changed").with(json!({ "seen_due_cents": due })))
        } else if amount > due && !input.keep_rest {
            Some(ApiError::invalid("paid_more_than_due").with(json!({ "due_cents": due })))
        } else {
            None
        };
        if let Some(error) = refused {
            return Err(match others {
                true => lookups.count(session.user_id).err().unwrap_or(error),
                false => error,
            });
        }
        // Even a payment allocated entirely here can include other shops in the balance.
        let across_shops = debts.iter().any(|debt| debt.shop != shop);
        let cleared = clear(debts, amount);
        let rest = (amount - due).max(0);
        let date = clock::text(clock::today());
        let number = next_number(db, shop, "R")?;
        lock_days(db, &cleared, (shop, &date))?;
        let id = db.insert(
            &RECEIPT,
            params![
                number,
                shop,
                customer,
                session.user_id,
                date,
                amount,
                input.method_id,
                rest
            ],
        )?;
        let (sales, parts) = columns(&cleared);
        db.execute(
            "INSERT INTO receipt_shares (receipt_id, sale_id, amount_cents)
             SELECT $1, sale, part FROM UNNEST($2::BIGINT[], $3::BIGINT[]) t(sale, part)",
            params![id, sales, parts],
        )?;
        db.execute(
            "UPDATE sales SET paid_cents = paid_cents + part
             FROM UNNEST($1::BIGINT[], $2::BIGINT[]) t(sale, part) WHERE id = sale",
            params![sales, parts],
        )?;
        if rest > 0 {
            ahead::add(db, customer, shop, rest)?;
        }
        let paid: Vec<Value> = cleared
            .iter()
            .map(|(debt, part)| {
                json!({ "sale_id": debt.sale, "number": debt.number, "date": debt.date,
                        "amount_cents": part, "due_cents": debt.due - part })
            })
            .collect();
        let numbers: Vec<&str> = (cleared.iter())
            .map(|(debt, _)| debt.number.as_str())
            .collect();
        Did::new("receipt")
            .of(id)
            .numbered(&number)
            .about(Name::Customer(customer))
            .worth(amount)
            .with("sales", numbers)
            .with("ahead_cents", (rest > 0).then_some(rest))
            .save(db, session)?;
        Ok(
            json!({ "id": id, "number": number, "due_cents": due - amount + rest,
                    "ahead_cents": rest, "sales": paid,
                    "_across_shops": across_shops }),
        )
    };
    sent.post_with_reply(&app, session, work, move |db, session, answer| {
        session.require(Right::CollectDebts)?;
        let shop = session.shop()?;
        let across = answer
            .as_object_mut()
            .and_then(|a| a.remove("_across_shops"));
        // For older answers we cannot reconstruct the original outstanding debts.
        if across != Some(Value::Bool(false))
            && !db.exists(
                "SELECT 1 FROM shops WHERE id = $1 AND takes_all_payments",
                [shop],
            )?
            && (across.is_some()
                || db.exists(
                    "SELECT 1 FROM sales WHERE customer_id = $1 AND shop_id <> $2",
                    [customer, shop],
                )?)
        {
            return Err(ApiError::not_found());
        }
        Ok(())
    })
    .await
}

/// Keeps what a customer owes as it is, before a payment is undone. The payment never changes
/// its customer.
pub fn lock_payer(db: &Connection, receipt: i64) -> ApiResult<()> {
    let payer: Option<Option<i64>> = db.query_opt(
        "SELECT COALESCE(r.customer_id, s.customer_id)
         FROM receipts r LEFT JOIN sales s ON s.id = r.sale_id WHERE r.id = $1",
        [receipt],
        |row| row.get(0),
    )?;
    if let Some(Some(customer)) = payer {
        lock::customer(db, customer)?;
    }
    Ok(())
}

/// What a payment that is undone had left with the shop, if anything. Its customer must be locked.
pub fn rest_of(db: &Connection, receipt: i64) -> ApiResult<Option<Less>> {
    let rest: Option<(i64, i64, i64)> = db.query_opt(
        "SELECT customer_id, shop_id, ahead_cents FROM receipts
         WHERE id = $1 AND ahead_cents > 0 AND NOT voided",
        [receipt],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    rest.map(|(customer, shop, amount)| Less::find(db, customer, shop, amount))
        .transpose()
}

/// Puts the money of a payment that is undone back on what the customer owes.
pub fn owe_again(db: &Connection, receipt: i64, rest: Option<Less>) -> ApiResult<()> {
    let nobody = db.exists(
        "SELECT 1 FROM receipts r JOIN sales s ON s.id = r.sale_id
         WHERE r.id = $1 AND s.customer_id IS NULL",
        [receipt],
    )?;
    if nobody {
        return Err(ApiError::invalid("credit_needs_customer"));
    }
    db.execute(
        "UPDATE sales s SET paid_cents = s.paid_cents - p.amount_cents
         FROM receipt_parts p WHERE p.receipt_id = $1 AND s.id = p.sale_id",
        [receipt],
    )?;
    if let Some(rest) = rest {
        rest.save(db)?;
    }
    let payer: Option<i64> = db.query_one(
        "SELECT COALESCE(r.customer_id, s.customer_id)
         FROM receipts r LEFT JOIN sales s ON s.id = r.sale_id WHERE r.id = $1",
        [receipt],
        |row| row.get(0),
    )?;
    match payer {
        Some(customer) => ahead::settle(db, customer),
        None => Ok(()),
    }
}

/// When a customer bought a product in this shop, how many and on which voucher, to decide
/// whether to take it back. Packs and single pieces are found by either code.
pub async fn bought(
    State(app): State<App>,
    session: Session,
    Path((customer, product)): Path<(i64, i64)>,
) -> ApiResult<Json<Value>> {
    session.require(Right::TakeReturns)?;
    let lookups = app.lookups.clone();
    app.db
        .read(move |db| {
            let shop = session.shop()?;
            let earliest = match session.may(Right::TakeOldReturns) {
                true => "0001-01-01".to_owned(),
                false => session.earliest_visible(db, shop)?,
            };
            let mut rows: Vec<Value> = db.query(
                "SELECT s.id AS sale_id, s.number, s.business_date AS date, l.id AS sale_line_id,
                        l.product_id, p.code, p.sale_unit AS unit, l.qty, l.returned_qty,
                        l.unit_price_cents, l.foc, s.user_id,
                        l.amount_cents - (SELECT COALESCE(SUM(b.amount_cents), 0)::BIGINT
                            FROM sale_return_lines b WHERE b.sale_line_id = l.id)
                            AS refundable_cents
                 FROM sales s JOIN sale_lines l ON l.sale_id = s.id
                 JOIN products p ON p.id = l.product_id
                 WHERE s.customer_id = $1 AND s.shop_id = $2 AND s.business_date >= $3
                   AND (l.product_id = $4 OR p.base_product_id = $4
                        OR COALESCE(l.stock_product_id, l.product_id) = $4)
                 ORDER BY s.business_date DESC, s.id DESC, l.id LIMIT 100",
                params![customer, shop, earliest, Holder::of(db, product)?.id],
                object,
            )?;
            let mut others = false;
            for row in &mut rows {
                let user = row.as_object_mut().and_then(|row| row.remove("user_id"));
                others |= only_own(&session).is_some_and(|own| user != Some(json!(own)));
            }
            if others {
                // Going through all products would show everything a customer bought.
                lookups.count(session.user_id)?;
            }
            Ok(Json(json!(rows)))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_amount_clears_the_first_debts_and_never_more_than_is_owed() {
        let debts = |dues: &[i64]| -> Vec<Debt> {
            let debt = |(sale, due): (usize, &i64)| Debt {
                sale: sale as i64,
                number: String::new(),
                shop: 1,
                date: String::new(),
                due: *due,
            };
            dues.iter().enumerate().map(debt).collect()
        };
        for (amount, parts) in [
            (0, &[][..]),
            (1, &[1]),
            (5, &[5]),
            (6, &[5, 1]),
            (15, &[5, 3, 7]),
            (99, &[5, 3, 7]),
        ] {
            let cleared = clear(debts(&[5, 3, 7]), amount);
            assert_eq!(cleared.iter().map(|it| it.1).collect::<Vec<_>>(), parts);
        }
    }
}
