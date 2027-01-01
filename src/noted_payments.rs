//! Evidence from a shop that did not sell here. It changes no voucher or total.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::offset;

use crate::App;
use crate::activity::{Did, Unusual};
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money::MAX_CENTS;
use crate::parties::{optional, required};
use crate::photos::{self, Kind};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::vouchers::{Sent, parse, require_all, still};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    method_id: i64,
    amount_cents: i64,
    paid_at: i64,
    reference: Option<String>,
    sender: Option<String>,
    customer_name: Option<String>,
    note: Option<String>,
    photo_id: Option<i64>,
    #[serde(default)]
    reviewed: bool,
}

fn may_note(session: &Session) -> ApiResult<()> {
    if session.agent.is_some() {
        return Err(ApiError::forbidden());
    }
    session.require(Right::CollectDebts)
}

pub async fn record(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Proof = parse(&body)?;
    let sent = Sent::new(&headers, "noted_payment", session.shop().ok(), &body)?;
    app.write_as(session, move |db, session| {
        may_note(session)?;
        let shop = session.shop()?;
        sent.once_beside(db, "noted_payment", || {
            input.save(db, session, shop, &sent.key)
        })
        .map(Json)
    })
    .await
}

/// Some phones note only the last digits of a payment's number. Many payments share those, so they
/// say something only together with the same amount on the same day.
fn only_the_end(reference: &str) -> bool {
    reference.len() <= 6 && reference.bytes().all(|byte| byte.is_ascii_digit())
}

impl Proof {
    fn save(&self, db: &Connection, session: &Session, shop: i64, key: &str) -> ApiResult<Value> {
        let now = clock::now();
        if !(1..=MAX_CENTS).contains(&self.amount_cents) {
            return Err(ApiError::invalid("invalid_amount"));
        }
        if !(1..=now + 300).contains(&self.paid_at) {
            return Err(ApiError::invalid("invalid_time"));
        }
        let paid = OffsetDateTime::from_unix_timestamp(self.paid_at)
            .map_err(|_| ApiError::invalid("invalid_time"))?;
        let date = clock::text(paid.to_offset(offset!(+6:30)).date());
        let reference = optional(self.reference.as_deref(), 200)?;
        let sender = optional(self.sender.as_deref(), 200)?;
        let customer = optional(self.customer_name.as_deref(), 200)?;
        let note = optional(self.note.as_deref(), 1000)?.unwrap_or_default();

        // Across shops, two people can be looking at the same bank reference.
        lock::bank(db)?;
        if !db.exists(
            "SELECT 1 FROM payment_methods WHERE id = $1 AND active AND NOT cash
                       AND NOT box FOR SHARE",
            [self.method_id],
        )? {
            return Err(ApiError::invalid("electronic_method_required"));
        }
        // Sales reference shops(id). FOR UPDATE waits for inserts that already hold
        // the foreign key, and delays new ones until this decision is committed.
        // Check in a separate statement so it sees any sale we waited for.
        if !db.exists("SELECT 1 FROM shops WHERE id = $1 FOR UPDATE", [shop])? {
            return Err(ApiError::not_found());
        }
        let earliest = session.earliest_visible(db, shop)?;
        // Only a phone can have kept one while the line was down. Staff at a desk note what
        // comes in today.
        let staff = !session.is_owner() && !session.phone;
        if date < earliest || (staff && date != clock::text(clock::today())) {
            return Err(ApiError::forbidden());
        }
        if db.exists(
            "SELECT 1 FROM sales s
             WHERE s.shop_id = $1 AND s.business_date <= $2 AND NOT s.old_debt
               AND EXISTS (SELECT 1 FROM sale_lines l
                           WHERE l.sale_id = s.id AND l.returned_qty < l.qty)
             LIMIT 1",
            params![shop, date],
        )? {
            return Err(ApiError::conflict("shop_already_selling"));
        }
        if let Some(photo) = self.photo_id {
            // A correction keeps the same proof. It must be visible in this shop and
            // every earlier payment that used it must have been taken back.
            let waiting: bool = db
                .query_opt(
                    "SELECT p.waiting FROM photos p JOIN photo_files f ON f.photo_id = p.id
                 WHERE p.id = $1 AND p.shop_id = $2 FOR UPDATE OF p",
                    [photo, shop],
                    |row| row.get(0),
                )?
                .ok_or_else(|| ApiError::invalid("unknown_photo"))?;
            if !waiting {
                let voided: bool = db
                    .query_opt(
                        "SELECT voided FROM (
                             SELECT voided, business_date FROM noted_payments
                             WHERE photo_id = $1 AND shop_id = $2
                             ORDER BY voided, business_date DESC LIMIT 1
                         ) last_use WHERE business_date >= $3",
                        params![photo, shop, earliest],
                        |row| row.get(0),
                    )?
                    .ok_or_else(|| ApiError::invalid("unknown_photo"))?;
                if !voided {
                    return Err(ApiError::conflict("photo_already_noted"));
                }
            }
        }
        if !self.reviewed {
            // A customer may show one proof in two shops. Only these four details
            // of up to five payments in the other shops may be compared.
            // If the smallest and largest shop ids for this amount are ours,
            // avoid walking every matching entry to discover nobody else took it.
            // Keep the test and the warning on the same statement snapshot.
            let earlier = db.query(
                "SELECT s.name AS shop, n.amount_cents, n.note, n.paid_at
                 FROM noted_payments n JOIN shops s ON s.id = n.shop_id
                 WHERE (SELECT MIN(shop_id) <> $1 OR MAX(shop_id) <> $1
                        FROM noted_payments WHERE method_id = $3 AND business_date = $2
                            AND amount_cents = $4 AND NOT voided)
                     AND n.shop_id <> $1 AND n.business_date = $2 AND n.method_id = $3
                     AND n.amount_cents = $4 AND NOT n.voided
                 ORDER BY n.paid_at DESC, n.id DESC LIMIT 5",
                params![shop, date, self.method_id, self.amount_cents],
                object,
            )?;
            if let Some(reference) = &reference
                && db.exists(
                    "SELECT 1 FROM noted_payments
                     WHERE method_id = $1 AND reference = $2 AND NOT voided AND NOT $3
                     UNION ALL SELECT 1 FROM noted_payments
                     WHERE method_id = $1 AND business_date = $4 AND amount_cents = $5
                         AND NOT voided AND ($3 AND right(reference, length($2)) = $2
                             OR reference ~ '^[0-9]{1,6}$'
                                AND right($2, length(reference)) = reference)
                     LIMIT 1",
                    params![
                        self.method_id,
                        reference,
                        only_the_end(reference),
                        date,
                        self.amount_cents
                    ],
                )?
            {
                return Err(ApiError::conflict("reference_already_noted")
                    .with(json!({ "earlier": earlier })));
            }
            if !earlier.is_empty() {
                return Err(
                    ApiError::conflict("amount_already_noted").with(json!({ "earlier": earlier }))
                );
            }
        }
        let id = db.insert(
            "INSERT INTO noted_payments (shop_id, business_date, paid_at, method_id, amount_cents,
                 reference, sender, customer_name, note, photo_id, user_id, created_at, request_key,
                 reviewed)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) RETURNING id",
            params![
                shop,
                date,
                self.paid_at,
                self.method_id,
                self.amount_cents,
                reference,
                sender,
                customer,
                note,
                self.photo_id,
                session.user_id,
                now,
                key,
                self.reviewed
            ],
        )?;
        photos::attach(
            db,
            session,
            Kind::NotedPayment,
            id,
            self.photo_id.as_slice(),
        )?;
        Did::new("noted_payment")
            .of(id)
            .worth(self.amount_cents)
            .with("reviewed", self.reviewed)
            .save(db, session)?;
        Ok(json!({ "id": id }))
    }
}

#[derive(Deserialize)]
pub struct Filter {
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
    before_id: Option<i64>,
}

const SELECT: &str =
    "SELECT n.id, n.version, n.shop_id, s.name AS shop, n.business_date AS date, n.paid_at,
            n.method_id, m.name AS method, n.amount_cents, n.reference, n.sender, n.customer_name,
            n.note, n.photo_id, n.user_id, u.username AS entered_by, n.created_at, n.reviewed,
            n.voided, n.voided_by, n.voided_at, n.void_reason
     FROM noted_payments n JOIN users u ON u.id = n.user_id JOIN shops s ON s.id = n.shop_id
     JOIN payment_methods m ON m.id = n.method_id";

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    may_note(&session)?;
    let shop = session.shop_or_all(filter.shop_id)?;
    app.db
        .read(move |db| {
            let today = clock::text(clock::today());
            let mut from = checked_date(filter.from.as_deref(), today.clone())?;
            if session.phone {
                from = from.max(today.clone());
            }
            if let Some(shop) = shop {
                from = from.max(session.earliest_visible(db, shop)?);
            }
            let to = checked_date(filter.to.as_deref(), today)?;
            let before = filter.before_id.unwrap_or(i64::MAX);
            let sql = format!(
                "{SELECT} WHERE ($1::BIGINT IS NULL OR n.shop_id = $1)
                            AND n.business_date BETWEEN $2 AND $3 AND n.id < $4
                          ORDER BY n.id DESC LIMIT 100"
            );
            let rows: Vec<Value> = db.query(&sql, params![shop, from, to, before], object)?;
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    may_note(&session)?;
    app.db
        .read(move |db| {
            let row = db
                .query_opt(&format!("{SELECT} WHERE n.id = $1"), [id], object)?
                .ok_or_else(ApiError::not_found)?;
            if !session.is_owner() {
                let shop = session.shop()?;
                // Several people use the shop's phones, and see what came in today.
                let from = match session.phone {
                    true => clock::text(clock::today()),
                    false => session.earliest_visible(db, shop)?,
                };
                if row["shop_id"] != shop || row["date"].as_str() < Some(&*from) {
                    return Err(ApiError::not_found());
                }
            }
            Ok(Json(row))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Void {
    version: i64,
    reason: String,
}

pub async fn void(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["version"])?;
    let input: Void = parse(&body)?;
    // An owner signed in at one shop can undo a payment in another one. The saved
    // answer to such a request is for that person alone.
    let sent = Sent::new(
        &headers,
        &format!("noted_payment_void/{id}/{}", session.user_id),
        session.shop().ok(),
        &body,
    )?;
    app.write_as(session, move |db, session| {
        may_note(session)?;
        sent.once(db, || {
            let reason = required(&input.reason, "reason_required")?;
            lock::bank(db)?;
            let (shop, version, date, voided, user): (i64, i64, String, bool, i64) = db
                .query_opt(
                    "SELECT shop_id, version, business_date, voided, user_id
                     FROM noted_payments WHERE id = $1 FOR NO KEY UPDATE",
                    [id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )?
                .ok_or_else(ApiError::not_found)?;
            if !session.is_owner() {
                if shop != session.shop()? || date < session.earliest_visible(db, shop)? {
                    return Err(ApiError::not_found());
                }
                if date != clock::text(clock::today()) || (session.phone && user != session.user_id)
                {
                    return Err(ApiError::forbidden());
                }
            }
            if voided {
                return Err(ApiError::conflict("already_voided"));
            }
            still("changed_since", "version", input.version, version)?;
            crate::bank::unmatch_noted(db, id, &reason)?;
            db.execute(
                "UPDATE noted_payments SET voided = true, voided_by = $2,
                              voided_at = $3, void_reason = $4 WHERE id = $1",
                params![id, session.user_id, clock::now(), reason],
            )?;
            Did::new("noted_payment_void")
                .of(id)
                .at(shop)
                .with("reason", reason)
                .unusual(Unusual::Undone, true)
                .save(db, session)?;
            Ok(json!({ "id": id }))
        })
        .map(Json)
    })
    .await
}
