//! Goods that come in at the door, and goods a customer paid for and still has to get.
//!
//! Neither moves any stock. An arrival says that goods are here, often long before somebody
//! enters the purchase, so that none is forgotten.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::{self, Session};
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::parties::{optional, required};
use crate::photos::{self, Kind};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::vouchers::{Edit, Replaced, parse, post_once, require_all};

/// Characters of an address where a photo is kept.
pub const PHOTO: usize = 500;
pub const NOTE: usize = 1_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewArrival {
    late: Option<crate::late_entries::Late>,
    /// Goods from a supplier have one of these two. The name is for one that is not known yet.
    supplier_id: Option<i64>,
    supplier_name: Option<String>,
    /// Goods from another shop.
    transfer_id: Option<i64>,
    /// The other shop sent goods without a transfer voucher.
    #[serde(default)]
    between_shops: bool,
    /// The badge of whoever brought them.
    badge: Option<String>,
    photo: Option<String>,
    #[serde(default)]
    note: String,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
}

pub async fn arrive(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewArrival = parse(&body)?;
    let body = crate::late_entries::business(body, input.late.as_ref(), &session)?;
    if input.late.is_some() {
        session.require(Right::ReceiveGoods)?;
    }
    let badge = input.badge.as_deref().map(auth::badge_hash);
    post_once(
        &app,
        session,
        &headers,
        "arrival",
        body,
        move |db, session| {
            session.require(Right::ReceiveGoods)?;
            let shop = session.shop()?;
            let sent = crate::late_entries::received(input.late.as_ref(), shop)?;
            let supplier = optional(input.supplier_name.as_deref(), 200)?;
            let sources = [
                input.supplier_id.is_some(),
                supplier.is_some(),
                input.transfer_id.is_some(),
                input.between_shops,
            ];
            if sources.into_iter().filter(|given| *given).count() != 1 {
                return Err(ApiError::invalid("one_source"));
            }
            if let Some(transfer) = input.transfer_id {
                let here = db.exists(
                    "SELECT 1 FROM transfers WHERE id = $1 AND to_shop_id = $2",
                    [transfer, shop],
                )?;
                if !here {
                    return Err(ApiError::invalid("unknown_reference"));
                }
            }
            let brought_by: Option<i64> = match &badge {
                None if input.between_shops => return Err(ApiError::invalid("unknown_badge")),
                None => None,
                Some(badge) => Some(
                    db.query_opt(
                        "SELECT id FROM people WHERE badge_hash = $1 AND active",
                        [badge],
                        |row| row.get(0),
                    )?
                    .ok_or_else(|| ApiError::invalid("unknown_badge"))?,
                ),
            };
            let id = db.insert(
                "INSERT INTO arrivals (shop_id, business_date, created_at, user_id, supplier_id,
                                   supplier_name, transfer_id, brought_by, photo, note, late, between_shops)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::TEXT::JSONB, $12) RETURNING id",
                params![
                    shop,
                    sent.date,
                    sent.now,
                    session.user_id,
                    input.supplier_id,
                    supplier,
                    input.transfer_id,
                    brought_by,
                    optional(input.photo.as_deref(), PHOTO)?,
                    optional(Some(&input.note), NOTE)?.unwrap_or_default(),
                    sent.detail(),
                    input.between_shops
                ],
            )?;
            photos::attach(db, session, Kind::Arrival, id, &input.photos)?;
            let from = match (supplier, input.supplier_id, input.transfer_id) {
                (Some(name), ..) => Some(Name::Text(name)),
                (_, Some(supplier), _) => Some(Name::Supplier(supplier)),
                _ if input.between_shops => Some(Name::Text("Another shop".to_owned())),
                (.., transfer) => transfer.map(|id| Name::Number("transfers", id)),
            };
            Did::new("arrival")
                .with("late", sent.late)
                .of(id)
                .about(from)
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct Filter {
    pub shop_id: Option<i64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub before_id: Option<i64>,
    /// Only what still waits for something, of any day.
    #[serde(default)]
    pub open: bool,
}

impl Filter {
    /// The days to show. What is still open is never too old to see.
    pub fn days(
        &self,
        db: &Connection,
        session: &Session,
        shop: i64,
    ) -> ApiResult<(String, String)> {
        let today = clock::text(clock::today());
        if self.open {
            return Ok(("0001-01-01".to_owned(), today));
        }
        let from = checked_date(self.from.as_deref(), today.clone())?
            .max(session.earliest_visible(db, shop)?);
        Ok((from, checked_date(self.to.as_deref(), today)?))
    }
}

/// Everyone in a shop sees all that came in, because whoever unpacks it is rarely the one who
/// opened the door.
pub async fn arrivals(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ReceiveGoods)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let (from, to) = filter.days(db, &session, shop)?;
            let open = match filter.open {
                true => "purchase_id IS NULL AND cancelled_reason IS NULL AND status = 'open'",
                false => "true",
            };
            let sql = format!(
                "SELECT * FROM (
                     SELECT a.id, a.business_date AS date, a.created_at, a.late::JSON AS late, u.username AS entered_by,
                            a.supplier_id, COALESCE(s.name, a.supplier_name) AS supplier,
                            a.between_shops, a.transfer_id, t.number AS transfer, f.name AS from_shop,
                            p.name AS brought_by, a.photo, a.note, a.cancelled_reason,
                            a.purchase_id, v.number AS purchase,
                            CASE WHEN a.cancelled_reason IS NOT NULL THEN 'cancelled'
                                 WHEN a.between_shops THEN 'done'
                                 WHEN a.transfer_id IS NOT NULL THEN
                                     CASE WHEN EXISTS (SELECT 1 FROM transfer_lines l
                                              WHERE l.transfer_id = t.id AND l.counted_qty IS NULL
                                                AND l.left_qty > 0)
                                          THEN 'open' ELSE 'done' END
                                 WHEN a.purchase_id IS NULL THEN 'open'
                                 ELSE 'done' END AS status
                     FROM arrivals a JOIN users u ON u.id = a.user_id
                     LEFT JOIN suppliers s ON s.id = a.supplier_id
                     LEFT JOIN transfers t ON t.id = a.transfer_id
                     LEFT JOIN shops f ON f.id = t.shop_id
                     LEFT JOIN people p ON p.id = a.brought_by
                     LEFT JOIN purchases v ON v.id = a.purchase_id
                     WHERE a.shop_id = $1 AND a.business_date BETWEEN $2 AND $3 AND a.id < $4
                 ) found
                 WHERE {open} ORDER BY id DESC LIMIT 100"
            );
            let before = filter.before_id.unwrap_or(i64::MAX);
            let rows: Vec<Value> = db.query(&sql, params![shop, from, to, before], object)?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entered {
    /// Empty: it belonged to another arrival after all.
    purchase_id: Option<i64>,
}

/// Says which purchase an arrival was entered as. Goods that came in twice can share one.
pub async fn entered(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Entered>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::Purchase)?;
        if let Some(purchase) = input.purchase_id {
            // It may be corrected right now. A correction takes the supplier first, then the
            // purchase, then the arrival, and then it can change others of that supplier.
            let known = db.query_opt(
                "SELECT supplier_id FROM purchases WHERE id = $1",
                [purchase],
                |row| row.get(0),
            )?;
            let supplier: i64 = known.ok_or_else(|| ApiError::invalid("unknown_reference"))?;
            lock::suppliers(db, &[supplier])?;
            lock::row(db, "purchases", purchase)?;
        }
        let shop = in_shop(db, session, "arrivals", id)?;
        if let Some(purchase) = input.purchase_id {
            let supplier: i64 = db
                .query_opt(
                    "SELECT supplier_id FROM purchases
                     WHERE id = $1 AND NOT voided AND NOT old_debt AND shop_id = $2",
                    [purchase, shop],
                    |row| row.get(0),
                )?
                .ok_or_else(|| ApiError::invalid("unknown_reference"))?;
            to_enter(db, id, supplier, &[purchase])?;
        }
        let before: Option<i64> = db.query_one(
            "SELECT purchase_id FROM arrivals WHERE id = $1",
            [id],
            |row| row.get(0),
        )?;
        enter(db, id, input.purchase_id)?;
        if before == input.purchase_id {
            activity::nothing_new(db);
        } else {
            Did::new("arrival_entered")
                .of(id)
                .at(shop)
                .called(match input.purchase_id {
                    Some(purchase) => Name::Number("purchases", purchase),
                    None => Name::Text(String::new()),
                })
                .save(db, session)?;
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Refuses a second purchase for goods that came in once. The arrival is locked, and can only
/// have been entered as one of `known`.
fn to_enter(db: &Connection, id: i64, supplier: i64, known: &[i64]) -> ApiResult<()> {
    let (from, entered, between_shops): (Option<i64>, Option<i64>, bool) = db.query_one(
        "SELECT supplier_id, purchase_id, between_shops FROM arrivals WHERE id = $1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if between_shops {
        return Err(ApiError::conflict("not_open"));
    }
    if from.is_some_and(|from| from != supplier) {
        return Err(ApiError::invalid("unknown_reference"));
    }
    match entered.filter(|purchase| !known.contains(purchase)) {
        Some(purchase) => {
            Err(ApiError::conflict("already_entered").with(json!({ "purchase_id": purchase })))
        }
        None => Ok(()),
    }
}

fn enter(db: &Connection, id: i64, purchase: Option<i64>) -> ApiResult<()> {
    let changed = db.execute(
        "UPDATE arrivals SET purchase_id = $2
         WHERE id = $1 AND transfer_id IS NULL AND NOT between_shops AND cancelled_reason IS NULL",
        params![id, purchase],
    )?;
    match changed {
        0 => Err(ApiError::conflict("not_open")),
        _ => Ok(()),
    }
}

/// Locks the arrival that a new purchase is for. Comes after the locks on suppliers and
/// purchases, and before those on stock.
pub fn to_buy(
    db: &Connection,
    session: &Session,
    id: i64,
    supplier: i64,
    replaces: Option<i64>,
) -> ApiResult<()> {
    if in_shop(db, session, "arrivals", id)? != session.shop()? {
        return Err(ApiError::not_found());
    }
    to_enter(db, id, supplier, replaces.as_slice())
}

pub fn bought(db: &Connection, id: i64, purchase: i64) -> ApiResult<()> {
    enter(db, id, Some(purchase))
}

/// A corrected purchase stands for the same goods as the one it replaces. If the supplier was
/// what had to be corrected, an arrival from the wrong one is open again.
pub fn purchase_replaced(db: &Connection, old: i64, new: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE arrivals a SET purchase_id =
             CASE WHEN a.supplier_id IS NULL OR a.supplier_id = p.supplier_id THEN p.id END
         FROM purchases p WHERE p.id = $2 AND a.purchase_id = $1",
        [old, new],
    )?;
    Ok(())
}

/// Locks a row and gives its shop, which must be the caller's own.
pub fn in_shop(db: &Connection, session: &Session, table: &str, id: i64) -> ApiResult<i64> {
    lock::row(db, table, id)?;
    let shop: i64 = db
        .query_opt(
            &format!("SELECT shop_id FROM {table} WHERE id = $1"),
            [id],
            |row| row.get(0),
        )?
        .ok_or_else(ApiError::not_found)?;
    match session.readable_shop(Some(shop)) {
        Ok(shop) => Ok(shop),
        Err(_) => Err(ApiError::not_found()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    pub reason: String,
}

pub async fn cancel_arrival(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Cancel>,
) -> ApiResult<Json<Value>> {
    cancel(app, session, "arrivals", "purchase_id IS NULL", id, input).await
}

/// Takes back something that was written down by mistake. It stays in the list with the reason.
async fn cancel(
    app: App,
    session: Session,
    table: &'static str,
    open: &'static str,
    id: i64,
    input: Cancel,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ReceiveGoods)?;
        let reason = required(&input.reason, "reason_required")?;
        let shop = in_shop(db, session, table, id)?;
        let changed = db.execute(
            &format!(
                "UPDATE {table} SET cancelled_reason = $2, cancelled_by = $3
                 WHERE id = $1 AND cancelled_reason IS NULL AND {open}"
            ),
            params![id, reason, session.user_id],
        )?;
        if changed == 0 {
            return Err(ApiError::conflict("not_open"));
        }
        let kind = match table {
            "arrivals" => "arrival_cancel",
            _ => "owed_cancel",
        };
        Did::new(kind)
            .of(id)
            .at(shop)
            .with("reason", reason)
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewOwed {
    late: Option<crate::late_entries::Late>,
    customer_id: Option<i64>,
    customer_name: Option<String>,
    customer_phone: Option<String>,
    #[serde(default)]
    new_customer: bool,
    /// The voucher they were sold on, if it was entered here.
    sale_id: Option<i64>,
    /// What the customer still has to get.
    note: String,
    photo: Option<String>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
}

impl NewOwed {
    fn save(&self, db: &Connection, session: &Session, shop: i64) -> ApiResult<Value> {
        if self.new_customer && (self.customer_id.is_some() || self.sale_id.is_some()) {
            return Err(ApiError::invalid("invalid_request"));
        }
        let sold_to = match self.sale_id {
            Some(sale) => Some(db.query_opt(
                "SELECT customer_id FROM sales WHERE id = $1 AND shop_id = $2 AND customer_id IS NOT NULL",
                [sale, shop], |row| row.get(0),
            )?.ok_or_else(|| ApiError::invalid("unknown_reference"))?),
            None => None,
        };
        let (customer, is_new) = match (self.customer_id, self.customer_name.as_deref()) {
            (Some(id), None) => {
                if sold_to.is_some_and(|buyer| buyer != id) {
                    return Err(ApiError::invalid("unknown_reference"));
                }
                (id, false)
            }
            (None, Some(name)) => crate::parties::owed_customer(
                db,
                session,
                shop,
                name,
                self.customer_phone.as_deref(),
                sold_to,
                self.new_customer,
            )?,
            _ => return Err(ApiError::invalid("invalid_request")),
        };
        let sent = crate::late_entries::received(self.late.as_ref(), shop)?;
        let id = db.insert(
            "INSERT INTO owed_goods (shop_id, business_date, created_at, user_id, customer_id,
                                     sale_id, note, photo, late)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::TEXT::JSONB) RETURNING id",
            params![
                shop,
                sent.date,
                sent.now,
                session.user_id,
                customer,
                self.sale_id,
                optional(Some(&self.note), NOTE)?
                    .ok_or_else(|| ApiError::invalid("note_required"))?,
                optional(self.photo.as_deref(), PHOTO)?,
                sent.detail()
            ],
        )?;
        photos::attach(db, session, Kind::Owed, id, &self.photos)?;
        Did::new("owed")
            .with("late", sent.late)
            .of(id)
            .about(Name::Customer(customer))
            .with("note", self.note.as_str())
            .with(
                "new_customer",
                self.customer_name.as_deref().filter(|_| is_new),
            )
            .save(db, session)?;
        Ok(json!({ "id": id }))
    }
}

/// Goods that a customer bought and that still have to be brought to them.
pub async fn owe(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewOwed = parse(&body)?;
    let body = crate::late_entries::business(body, input.late.as_ref(), &session)?;
    if input.late.is_some() {
        session.require(Right::ReceiveGoods)?;
    }
    post_once(&app, session, &headers, "owed", body, move |db, session| {
        session.require(Right::ReceiveGoods)?;
        input.save(db, session, session.shop()?)
    })
    .await
}

#[derive(Deserialize)]
pub struct DeliveryFilter {
    #[serde(default)]
    delivered: bool,
}

pub async fn owed(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
    Query(delivery): Query<DeliveryFilter>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ReceiveGoods)?;
    if delivery.delivered && filter.open {
        return Err(ApiError::invalid("invalid_request"));
    }
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let (from, to) = filter.days(db, &session, shop)?;
            // A receipt edit leaves both parts of the delivery cursor unchanged.
            let page = if delivery.delivered {
                "o.delivered_at BETWEEN $2 AND $3
                 AND ($4::BIGINT IS NULL OR (o.delivered_at, o.id) < (
                     SELECT p.delivered_at, p.id FROM owed_goods p
                     WHERE p.shop_id = $1 AND p.id = $4 AND p.delivered_at BETWEEN $2 AND $3
                 ))
                 ORDER BY o.delivered_at DESC, o.id DESC"
            } else {
                "o.business_date BETWEEN $2 AND $3 AND o.id < $4 ORDER BY o.id DESC"
            };
            let open = match filter.open {
                true => "o.delivered_at IS NULL AND o.cancelled_reason IS NULL",
                false => "true",
            };
            let sql = format!(
                "SELECT o.id, o.business_date AS date, o.created_at, o.late::JSON AS late, u.username AS entered_by,
                        o.customer_id, c.name AS customer, c.phone, c.address, o.sale_id,
                        s.number AS sale, o.note, o.photo, o.receipt_back, o.version, o.delivered_at,
                        d.username AS delivered_by, o.delivered_photo, o.cancelled_reason,
                        CASE WHEN o.cancelled_reason IS NOT NULL THEN 'cancelled'
                             WHEN o.delivered_at IS NOT NULL THEN 'done' ELSE 'open' END AS status
                 FROM owed_goods o JOIN users u ON u.id = o.user_id
                 JOIN customers c ON c.id = o.customer_id LEFT JOIN sales s ON s.id = o.sale_id
                 LEFT JOIN users d ON d.id = o.delivered_by
                 WHERE o.shop_id = $1 AND {open} AND {page} LIMIT 100"
            );
            let rows: Vec<Value> = if delivery.delivered {
                let end = |day: &str| clock::parse(day).map(clock::day_end)
                    .ok_or_else(|| ApiError::invalid("invalid_date"));
                let start = end(&from)? - 86_399;
                let last = end(&to)?;
                db.query(&sql, params![shop, start, last, filter.before_id], object)?
            } else {
                let before = filter.before_id.unwrap_or(i64::MAX);
                db.query(&sql, params![shop, from, to, before], object)?
            };
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwedChange {
    note: String,
    photo: Option<String>,
    /// Whether the customer gave back the signed receipt. It often comes after the goods.
    receipt_back: bool,
}

pub async fn change_owed(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["photo"])?;
    let input: OwedChange = parse(&body)?;
    app.write_as(session, move |db, session| {
        session.require(Right::ReceiveGoods)?;
        let shop = in_shop(db, session, "owed_goods", id)?;
        let replaced = Replaced::lock(db, "owed_goods", id, seen)?;
        let changed = db.execute(
            "UPDATE owed_goods SET note = $2, photo = $3, receipt_back = $4
             WHERE id = $1 AND cancelled_reason IS NULL
               AND (delivered_at IS NULL OR (note, photo) IS NOT DISTINCT FROM ($2, $3))",
            params![
                id,
                optional(Some(&input.note), NOTE)?
                    .ok_or_else(|| ApiError::invalid("note_required"))?,
                optional(input.photo.as_deref(), PHOTO)?,
                input.receipt_back
            ],
        )?;
        if changed == 0 {
            return Err(ApiError::conflict("not_open"));
        }
        replaced.finish(db, session, Did::new("owed_change").at(shop))?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivered {
    /// Proof that the customer got them.
    photo: Option<String>,
}

pub async fn deliver(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Delivered>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ReceiveGoods)?;
        let shop = in_shop(db, session, "owed_goods", id)?;
        let changed = db.execute(
            "UPDATE owed_goods SET delivered_at = $2, delivered_by = $3, delivered_photo = $4
             WHERE id = $1 AND delivered_at IS NULL AND cancelled_reason IS NULL",
            params![
                id,
                clock::now(),
                session.user_id,
                optional(input.photo.as_deref(), PHOTO)?
            ],
        )?;
        if changed == 0 {
            return Err(ApiError::conflict("not_open"));
        }
        Did::new("owed_delivered")
            .of(id)
            .at(shop)
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn cancel_owed(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Cancel>,
) -> ApiResult<Json<Value>> {
    cancel(
        app,
        session,
        "owed_goods",
        "delivered_at IS NULL",
        id,
        input,
    )
    .await
}

#[cfg(test)]
mod by_name_tests;
