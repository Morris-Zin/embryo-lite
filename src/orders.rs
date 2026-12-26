//! What customers ordered: gathered, checked, packed and brought to them.
//!
//! An order moves no stock and is no sale. The goods are sold with a sale voucher as always,
//! and the order can say which ones. See sent.rs.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::arrivals::{Cancel, Filter, NOTE, PHOTO, in_shop};
use crate::auth::{self, Session};
use crate::clock;
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::parties::{optional, required};
use crate::people::{When, scanned};
use crate::photos::{self, Kind};
use crate::rights::Right;
use crate::sent;
use crate::steps;
use crate::vouchers::{Edit, Replaced, parse, post_once, require_all};

/// Lines in an order, orders on a delivery, and photos of one.
const MOST: usize = 200;
const MOST_QTY: i64 = 1_000_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    product_id: i64,
    qty: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewOrder {
    customer_id: Option<i64>,
    /// Where it goes. Needed when there is no customer.
    destination: Option<String>,
    #[serde(default)]
    note: String,
    /// A picture of the customer's own list, for example.
    photo: Option<String>,
    #[serde(default)]
    urgent: bool,
    #[serde(default)]
    lines: Vec<Line>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewOrder = parse(&body)?;
    let destination = optional(input.destination.as_deref(), 500)?;
    let note = optional(Some(&input.note), NOTE)?;
    let photo = optional(input.photo.as_deref(), PHOTO)?;
    if input.customer_id.is_none() && destination.is_none() {
        return Err(ApiError::invalid("customer_or_destination"));
    }
    if input.lines.is_empty() && note.is_none() && photo.is_none() && input.photos.is_empty() {
        return Err(ApiError::invalid("empty_order"));
    }
    if input.lines.len() > MOST {
        return Err(ApiError::invalid("invalid_request"));
    }
    if !(input.lines.iter()).all(|line| (1..=MOST_QTY).contains(&line.qty)) {
        return Err(ApiError::invalid("invalid_quantity"));
    }
    let (products, quantities): (Vec<i64>, Vec<i64>) = (input.lines.iter())
        .map(|line| (line.product_id, line.qty))
        .unzip();
    post_once(
        &app,
        session,
        &headers,
        "order",
        body,
        move |db, session| {
            session.require(Right::HandleOrders)?;
            let id = db.insert(
                "INSERT INTO orders (shop_id, business_date, created_at, user_id, customer_id,
                                     destination, note, photo, urgent)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
                params![
                    session.shop()?,
                    clock::text(clock::today()),
                    clock::now(),
                    session.user_id,
                    input.customer_id,
                    destination,
                    note.as_deref().unwrap_or_default(),
                    photo,
                    input.urgent
                ],
            )?;
            let known = db.execute(
                "INSERT INTO order_lines (order_id, product_id, qty, stock_product_id, units)
                 SELECT $1, p.id, l.qty, p.base_product_id, p.base_units
                 FROM UNNEST($2::BIGINT[], $3::BIGINT[]) WITH ORDINALITY AS l(product_id, qty, place)
                 JOIN products p ON p.id = l.product_id AND p.active ORDER BY l.place",
                params![id, products, quantities],
            )?;
            if known != products.len() as u64 {
                // Says which one, because an order can have many lines.
                let off_sale: Option<i64> = db.query_opt(
                    "SELECT id FROM products WHERE id = ANY($1) AND NOT active ORDER BY id LIMIT 1",
                    params![products],
                    |row| row.get(0),
                )?;
                return Err(match off_sale {
                    Some(id) => {
                        ApiError::invalid("product_off_sale").with(json!({ "product_id": id }))
                    }
                    None => ApiError::invalid("unknown_reference"),
                });
            }
            photos::attach(db, session, Kind::Order, id, &input.photos)?;
            Did::new("order")
                .of(id)
                .about(input.customer_id.map(Name::Customer))
                .with("lines", products.len())
                .with("urgent", input.urgent.then_some(true))
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

/// What every view of an order shows. Prices are not among it.
const ORDER: &str = "o.id, o.business_date AS date, o.created_at, u.username AS entered_by,
    o.customer_id, c.name AS customer, c.phone, COALESCE(o.destination, c.address) AS destination,
    o.note, o.photo, o.urgent, o.version, o.settled, o.delivery_id,
    (SELECT COALESCE(JSON_AGG(JSON_BUILD_OBJECT('id', s.id, 'number', s.number,
                'date', s.business_date::TEXT) ORDER BY s.id), '[]')
     FROM order_sales j JOIN sales s ON s.id = j.sale_id WHERE j.order_id = o.id) AS sales, o.cancelled_reason,
    CASE WHEN o.cancelled_reason IS NOT NULL THEN 'cancelled' ELSE o.status END AS status
    FROM orders o JOIN users u ON u.id = o.user_id
    LEFT JOIN customers c ON c.id = o.customer_id";

/// The open ones are not shown in pages, because they are not sorted by their numbers.
const MOST_OPEN: usize = 1000;

fn all_at_once(filter: &Filter) -> ApiResult<()> {
    match filter.open && filter.before_id.is_some() {
        true => Err(ApiError::invalid("invalid_request")),
        false => Ok(()),
    }
}

/// Orders of one shop, by the day they were closed or else entered. With `open`, all that wait for something, urgent and old ones first.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let (from, to) = filter.days(db, &session, shop)?;
            all_at_once(&filter)?;
            let (open, order, most) = match filter.open {
                true => ("o.closed_on IS NULL", "o.urgent DESC, o.id", MOST_OPEN),
                false => ("true", "o.id DESC", 100),
            };
            let sql = format!(
                "SELECT (SELECT STRING_AGG(p.name, ', ' ORDER BY w.id) FROM order_work w
                         JOIN people p ON p.id = w.person_id
                         WHERE w.order_id = o.id AND w.finished_at IS NULL) AS working,
                        (SELECT COUNT(*) FROM order_lines l WHERE l.order_id = o.id) AS lines,
                        {ORDER}
                 WHERE o.shop_id = $1 AND COALESCE(o.closed_on, o.business_date) BETWEEN $2 AND $3
                   AND o.id < $4 AND {open}
                 ORDER BY {order} LIMIT {most}"
            );
            let before = filter.before_id.unwrap_or(i64::MAX);
            let rows: Vec<Value> = db.query(&sql, params![shop, from, to, before], object)?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// A closed order is shown as long as the vouchers of the day it was closed.
pub fn still_shown(
    db: &Connection,
    session: &Session,
    shop: i64,
    closed: Option<&str>,
) -> ApiResult<()> {
    match closed {
        Some(day) if *day < *session.earliest_visible(db, shop)? => Err(ApiError::not_found()),
        _ => Ok(()),
    }
}

/// One order with its lines and everyone who worked on it.
pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    app.db
        .read(move |db| {
            let (shop, closed): (i64, Option<String>) = db
                .query_opt(
                    "SELECT shop_id, closed_on FROM orders WHERE id = $1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?
                .ok_or_else(ApiError::not_found)?;
            if session.readable_shop(Some(shop)).is_err() {
                return Err(ApiError::not_found());
            }
            still_shown(db, &session, shop, closed.as_deref())?;
            let mut order: Value =
                db.query_one(&format!("SELECT {ORDER} WHERE o.id = $1"), [id], object)?;
            let work: Vec<Value> = db.query(
                "SELECT w.stage, w.person_id, p.name AS person, u.username AS entered_by,
                        w.started_at, w.finished_at, w.stopped, w.photo, w.note
                 FROM order_work w JOIN users u ON u.id = w.user_id
                 LEFT JOIN people p ON p.id = w.person_id
                 WHERE w.order_id = $1 ORDER BY w.id",
                [id],
                object,
            )?;
            order["lines"] = json!(sent::lines(db, id)?);
            order["work"] = json!(work);
            Ok(Json(order))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    destination: Option<String>,
    note: String,
    photo: Option<String>,
    urgent: bool,
    /// The vouchers the goods were sold with.
    sale_ids: Vec<i64>,
}

/// Changes what is said about an order. What was ordered stays: another list is another order.
pub async fn change(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["destination", "photo", "sale_ids"])?;
    let mut input: Change = parse(&body)?;
    input.sale_ids.sort_unstable();
    input.sale_ids.dedup();
    if input.sale_ids.len() > MOST {
        return Err(ApiError::invalid("invalid_request"));
    }
    let destination = optional(input.destination.as_deref(), 500)?;
    let note = optional(Some(&input.note), NOTE)?.unwrap_or_default();
    let photo = optional(input.photo.as_deref(), PHOTO)?;
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let order = Order::lock(db, session, id)?;
        let replaced = Replaced::lock(db, "orders", id, seen)?;
        if order.customer.is_none() && destination.is_none() {
            return Err(ApiError::invalid("customer_or_destination"));
        }
        let empty = note.is_empty() && photo.is_none();
        if empty && !db.exists("SELECT 1 FROM order_lines WHERE order_id = $1", [id])? {
            return Err(ApiError::invalid("empty_order"));
        }
        if !input.sale_ids.is_empty() {
            // Only vouchers they can see, so that nobody finds out about others by trying.
            let unknown = db.exists(
                "SELECT 1 FROM UNNEST($1::BIGINT[]) wanted WHERE NOT EXISTS (
                     SELECT 1 FROM order_sales WHERE order_id = $6 AND sale_id = wanted)
                 AND NOT EXISTS (
                     SELECT 1 FROM sales WHERE id = wanted AND shop_id = $2 AND NOT old_debt
                     AND ($3::BIGINT IS NULL OR customer_id = $3)
                     AND ($4::BIGINT IS NULL OR user_id = $4) AND business_date >= $5)",
                params![
                    input.sale_ids,
                    order.shop,
                    order.customer,
                    session.only_own(session.may(Right::SeeAllVouchers)),
                    session.earliest_visible(db, order.shop)?,
                    id
                ],
            )?;
            if unknown {
                return Err(ApiError::invalid("unknown_reference"));
            }
        }
        // The voucher is often written after the goods have left.
        let changed = db.execute(
            "UPDATE orders SET destination = $2, note = $3, photo = $4, urgent = $5
             WHERE id = $1 AND cancelled_reason IS NULL
               AND (status <> 'delivered'
                    OR (destination, note, photo, urgent) IS NOT DISTINCT FROM ($2, $3, $4, $5))",
            params![id, destination, note, photo, input.urgent],
        )?;
        if changed == 0 {
            return Err(ApiError::conflict("not_open"));
        }
        sent::replace(db, id, &input.sale_ids)?;
        let did = Did::new("order_change")
            .at(order.shop)
            .about(order.customer.map(Name::Customer));
        replaced.finish(db, session, did)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// An order that nobody else can change until this is saved.
pub struct Order {
    shop: i64,
    customer: Option<i64>,
    status: String,
    delivery: Option<i64>,
    /// How many sales it became.
    sales: i64,
    closed: Option<String>,
    cancelled: bool,
    date: String,
}

impl Order {
    fn lock(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let order = Self::lock_any(db, session, id)?;
        still_shown(db, session, order.shop, order.closed.as_deref())?;
        Ok(order)
    }

    /// For sending the rest of it, which can be much later than the first part.
    pub fn lock_to_send(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let order = Self::lock_any(db, session, id)?;
        if order.date < clock::window_start(sent::DAYS) {
            still_shown(db, session, order.shop, order.closed.as_deref())?;
        }
        Ok(order)
    }

    fn lock_any(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let shop = in_shop(db, session, "orders", id)?;
        Ok(db.query_one(
            "SELECT customer_id, status, delivery_id, sales, closed_on,
                    cancelled_reason IS NOT NULL, business_date FROM orders WHERE id = $1",
            [id],
            |row| {
                Ok(Self {
                    shop,
                    customer: row.get(0)?,
                    status: row.get(1)?,
                    delivery: row.get(2)?,
                    sales: row.get(3)?,
                    closed: row.get(4)?,
                    cancelled: row.get(5)?,
                    date: row.get(6)?,
                })
            },
        )?)
    }

    /// Refuses a step that was meant for another moment, such as the same scan sent twice.
    fn expect(&self, status: &str) -> ApiResult<()> {
        if self.closed.is_some() {
            return Err(ApiError::conflict("not_open"));
        }
        match self.status == status {
            true => Ok(()),
            false => Err(ApiError::conflict("moved_on").with(json!({ "status": self.status }))),
        }
    }

    /// The stage that comes now, and the status once it is finished.
    fn stage(&self) -> ApiResult<(&'static str, &'static str)> {
        match self.status.as_str() {
            "ordered" => Ok(("gather", "gathered")),
            "gathered" => Ok(("check", "checked")),
            "checked" => Ok(("pack", "packed")),
            _ => Err(ApiError::conflict("already_packed")),
        }
    }
}

/// Locks the order that a sale is for, before anything else of the sale. Nobody else can sell
/// it meanwhile.
pub fn to_sell(
    db: &Connection,
    session: &Session,
    id: i64,
    customer: Option<i64>,
    seen_sales: i64,
) -> ApiResult<()> {
    session.require(Right::HandleOrders)?;
    let order = Order::lock_to_send(db, session, id)?;
    if order.sales != seen_sales {
        let newest: Option<i64> = db.query_one(
            "SELECT MAX(sale_id) FROM order_sales WHERE order_id = $1",
            [id],
            |row| row.get(0),
        )?;
        let now = json!({ "seen_sales": order.sales, "sale_id": newest });
        return Err(ApiError::conflict("already_sold").with(now));
    }
    if session.shop()? != order.shop || order.customer.is_some() && order.customer != customer {
        return Err(ApiError::invalid("unknown_reference"));
    }
    match order.cancelled {
        true => Err(ApiError::conflict("not_open")),
        false => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    /// The status of the order that they see.
    status: String,
    badge: Option<String>,
    /// Instead of the badge, for managers.
    person_id: Option<i64>,
    /// What it looked like when it was finished.
    photo: Option<String>,
}

/// Someone begins with the stage that comes now. Others can join them.
pub async fn start(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Worker = parse(&body)?;
    let badge = input.badge.as_deref().map(auth::badge_hash);
    let route = format!("order-start-{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::HandleOrders)?;
        let order = Order::lock(db, session, id)?;
        order.expect(&input.status)?;
        let (stage, _) = order.stage()?;
        let (person, name) = scanned(db, session, badge.as_deref(), input.person_id)?;
        // Scanned twice is started once.
        let new = db.execute(
            "INSERT INTO order_work (order_id, stage, person_id, user_id, business_date, started_at)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
            params![
                id,
                stage,
                person,
                session.user_id,
                clock::text(clock::today()),
                clock::now()
            ],
        )?;
        match new {
            0 => activity::nothing_new(db),
            _ => Did::new("order_start")
                .at(order.shop)
                .of(id)
                .about(Name::Person(person))
                .with("stage", stage)
                .save(db, session)?,
        }
        Ok(json!({ "id": id, "stage": stage, "person": { "id": person, "name": name } }))
    })
    .await
}

/// Someone is done. The order moves on once everyone who began this stage is.
pub async fn finish(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Worker = parse(&body)?;
    let badge = input.badge.as_deref().map(auth::badge_hash);
    let route = format!("order-finish-{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::HandleOrders)?;
        let order = Order::lock(db, session, id)?;
        order.expect(&input.status)?;
        let (_, next) = order.stage()?;
        let person = match (&badge, input.person_id) {
            // Also for someone who does not work here any more and never said so.
            (None, Some(person)) => {
                session.require(Right::ManagePeople)?;
                person
            }
            (badge, person) => scanned(db, session, badge.as_deref(), person)?.0,
        };
        let changed = db.execute(
            "UPDATE order_work SET finished_at = $3, photo = $4
             WHERE order_id = $1 AND person_id = $2 AND finished_at IS NULL",
            params![
                id,
                person,
                clock::now(),
                optional(input.photo.as_deref(), PHOTO)?
            ],
        )?;
        if changed == 0 {
            return Err(ApiError::conflict("not_started"));
        }
        let busy = db.exists(
            "SELECT 1 FROM order_work WHERE order_id = $1 AND finished_at IS NULL",
            [id],
        )?;
        let status = if busy { &order.status } else { next };
        db.execute(
            "UPDATE orders SET status = $2 WHERE id = $1",
            params![id, status],
        )?;
        Did::new("order_finish")
            .at(order.shop)
            .of(id)
            .about(Name::Person(person))
            .with("status", status)
            .save(db, session)?;
        Ok(json!({ "id": id, "status": status }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Back {
    status: String,
    reason: String,
}

/// Sends an order back one stage, for example because the check found something missing.
/// Whoever was at it is stopped. Before anything is gathered, that is all it does.
pub async fn send_back(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Back = parse(&body)?;
    let reason = required(&input.reason, "reason_required")?;
    let route = format!("order-back-{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::HandleOrders)?;
        let order = Order::lock(db, session, id)?;
        order.expect(&input.status)?;
        if order.delivery.is_some() {
            return Err(ApiError::conflict("on_a_delivery"));
        }
        let now = clock::now();
        let stopped = stop_work(db, id, now)?;
        let before = match order.status.as_str() {
            "packed" => "checked",
            "checked" => "gathered",
            _ if order.status == "ordered" && stopped == 0 => {
                return Err(ApiError::conflict("nothing_done_yet"));
            }
            _ => "ordered",
        };
        db.execute(
            "INSERT INTO order_work (order_id, stage, user_id, business_date, started_at,
                                     finished_at, note)
             VALUES ($1, 'back', $2, $3, $4, $4, $5)",
            params![
                id,
                session.user_id,
                clock::text(clock::today()),
                now,
                reason
            ],
        )?;
        db.execute(
            "UPDATE orders SET status = $2 WHERE id = $1",
            params![id, before],
        )?;
        Did::new("order_back")
            .at(order.shop)
            .of(id)
            .with("status", before)
            .with("reason", reason.as_str())
            .save(db, session)?;
        Ok(json!({ "id": id, "status": before }))
    })
    .await
}

/// Ends what is being done, and gives how many people were at it.
fn stop_work(db: &Connection, order: i64, now: i64) -> ApiResult<u64> {
    Ok(db.execute(
        "UPDATE order_work SET finished_at = $2, stopped = true WHERE order_id = $1 AND finished_at IS NULL",
        [order, now],
    )?)
}

pub async fn cancel(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Cancel>,
) -> ApiResult<Json<Value>> {
    let reason = required(&input.reason, "reason_required")?;
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let order = Order::lock(db, session, id)?;
        if order.closed.is_some() {
            return Err(ApiError::conflict("not_open"));
        }
        if order.delivery.is_some() {
            return Err(ApiError::conflict("on_a_delivery"));
        }
        stop_work(db, id, clock::now())?;
        db.execute(
            "UPDATE orders SET cancelled_reason = $2, cancelled_by = $3, closed_on = $4
             WHERE id = $1",
            params![id, reason, session.user_id, clock::text(clock::today())],
        )?;
        Did::new("order_cancel")
            .at(order.shop)
            .of(id)
            .about(order.customer.map(Name::Customer))
            .with("reason", reason.as_str())
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// The customer came for a packed order themselves.
pub async fn collected(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let order = Order::lock(db, session, id)?;
        order.expect("packed")?;
        if order.delivery.is_some() {
            return Err(ApiError::conflict("on_a_delivery"));
        }
        db.execute(
            "UPDATE orders SET status = 'delivered', closed_on = $2 WHERE id = $1",
            params![id, clock::text(clock::today())],
        )?;
        steps::collected(db, session, id)?;
        Did::new("order_collected")
            .at(order.shop)
            .of(id)
            .about(order.customer.map(Name::Customer))
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// How many orders each person helped to gather, check and pack.
pub async fn work(
    State(app): State<App>,
    session: Session,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    session.require(Right::ManagePeople)?;
    let (from, to) = when.range()?;
    app.db
        .report(move |db| {
            // The owner sees every shop unless one is named.
            let shop = match (session.is_owner(), when.shop_id) {
                (true, None) => None,
                (_, shop) => Some(session.readable_shop(shop)?),
            };
            let rows: Vec<Value> = db.query(
                "SELECT p.id AS person_id, p.name,
                        COUNT(DISTINCT o.id) FILTER (WHERE w.stage = 'gather') AS gathered,
                        COUNT(DISTINCT o.id) FILTER (WHERE w.stage = 'check') AS checked,
                        COUNT(DISTINCT o.id) FILTER (WHERE w.stage = 'pack') AS packed
                 FROM order_work w JOIN people p ON p.id = w.person_id
                 JOIN orders o ON o.id = w.order_id
                 WHERE w.business_date BETWEEN $1 AND $2 AND w.finished_at IS NOT NULL AND NOT w.stopped
                   AND ($3::BIGINT IS NULL OR o.shop_id = $3)
                 GROUP BY p.id ORDER BY p.name, p.id",
                params![from, to, shop],
                object,
            )?;
            Ok(Json(json!({ "from": from, "to": to, "people": rows })))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDelivery {
    order_ids: Vec<i64>,
    /// Who brings them.
    badge: Option<String>,
    person_id: Option<i64>,
    #[serde(default)]
    note: String,
}

/// Someone leaves with packed orders.
pub async fn send_out(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let mut input: NewDelivery = parse(&body)?;
    input.order_ids.sort_unstable();
    input.order_ids.dedup();
    if input.order_ids.is_empty() || input.order_ids.len() > MOST {
        return Err(ApiError::invalid("invalid_request"));
    }
    let badge = input.badge.as_deref().map(auth::badge_hash);
    let note = optional(Some(&input.note), NOTE)?.unwrap_or_default();
    post_once(
        &app,
        session,
        &headers,
        "delivery",
        body,
        move |db, session| {
            session.require(Right::HandleOrders)?;
            let shop = session.shop()?;
            // Always in the order of their numbers, so that two deliveries never wait for
            // each other.
            let free: Vec<i64> = db.query(
                "SELECT id FROM (SELECT id, status, delivery_id, cancelled_reason FROM orders
                                 WHERE id = ANY($1) AND shop_id = $2
                                 ORDER BY id FOR NO KEY UPDATE) o
                 WHERE status = 'packed' AND delivery_id IS NULL AND cancelled_reason IS NULL
                 ORDER BY id",
                params![input.order_ids, shop],
                |row| row.get(0),
            )?;
            if free != input.order_ids {
                let mut wrong = input.order_ids.clone();
                wrong.retain(|id| !free.contains(id));
                return Err(
                    ApiError::conflict("orders_not_ready").with(json!({ "order_ids": wrong }))
                );
            }
            let (person, _) = scanned(db, session, badge.as_deref(), input.person_id)?;
            let id = db.insert(
                "INSERT INTO deliveries (shop_id, business_date, created_at, user_id, person_id, note)
                 VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
                params![
                    shop,
                    clock::text(clock::today()),
                    clock::now(),
                    session.user_id,
                    person,
                    note
                ],
            )?;
            db.execute(
                "UPDATE orders SET delivery_id = $2 WHERE id = ANY($1)",
                params![input.order_ids, id],
            )?;
            db.execute(
                "INSERT INTO delivery_orders (delivery_id, order_id)
                 SELECT $2::BIGINT, id FROM UNNEST($1::BIGINT[]) id",
                params![input.order_ids, id],
            )?;
            Did::new("delivery")
                .of(id)
                .about(Name::Person(person))
                .with("orders", input.order_ids.len())
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

pub async fn deliveries(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let (from, to) = filter.days(db, &session, shop)?;
            all_at_once(&filter)?;
            let (open, most) = match filter.open {
                true => (
                    "d.delivered_at IS NULL AND d.cancelled_reason IS NULL",
                    MOST_OPEN,
                ),
                false => ("true", 100),
            };
            let sql = format!(
                "SELECT d.id, d.business_date AS date, d.created_at, u.username AS entered_by,
                        d.person_id, p.name AS person, d.note, d.delivered_at, d.cancelled_reason,
                        CASE WHEN d.cancelled_reason IS NOT NULL THEN 'cancelled'
                             WHEN d.delivered_at IS NOT NULL THEN 'done' ELSE 'open' END AS status
                 FROM deliveries d JOIN users u ON u.id = d.user_id JOIN people p ON p.id = d.person_id
                 WHERE d.shop_id = $1 AND d.business_date BETWEEN $2 AND $3 AND d.id < $4 AND {open}
                 ORDER BY d.id DESC LIMIT {most}"
            );
            let before = filter.before_id.unwrap_or(i64::MAX);
            let mut rows: Vec<Value> = db.query(&sql, params![shop, from, to, before], object)?;
            let ids: Vec<i64> = rows.iter().filter_map(|row| row["id"].as_i64()).collect();
            let orders: Vec<Value> = db.query(
                &format!(
                    "SELECT b.delivery_id AS on_delivery, b.came_back, {ORDER}
                     JOIN delivery_orders b ON b.order_id = o.id
                     WHERE b.delivery_id = ANY($1) ORDER BY o.id"
                ),
                params![ids],
                object,
            )?;
            let photos: Vec<(i64, String)> = db.query(
                "SELECT delivery_id, photo FROM delivery_photos WHERE delivery_id = ANY($1)
                 ORDER BY id",
                params![ids],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            for row in &mut rows {
                let on_it = orders.iter().filter(|order| order["on_delivery"] == row["id"]);
                row["orders"] = json!(on_it.collect::<Vec<_>>());
                let of_it = photos.iter().filter(|(delivery, _)| row["id"] == *delivery);
                row["photos"] = json!(of_it.map(|(_, photo)| photo).collect::<Vec<_>>());
            }
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    #[serde(default)]
    photos: Vec<String>,
    /// Orders that nobody took. They are packed and wait for another delivery.
    #[serde(default)]
    came_back: Vec<i64>,
}

/// Locks a delivery and then its orders, in the order that `send_out` takes them.
fn lock_delivery(db: &Connection, session: &Session, id: i64) -> ApiResult<()> {
    in_shop(db, session, "deliveries", id)?;
    db.query(
        "SELECT 1 FROM orders WHERE delivery_id = $1 ORDER BY id FOR NO KEY UPDATE",
        [id],
        |_| Ok(()),
    )?;
    Ok(())
}

/// The customers have their goods.
pub async fn deliver(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Proof>,
) -> ApiResult<Json<Value>> {
    let photos = (input.photos.iter())
        .map(|photo| optional(Some(photo), PHOTO))
        .collect::<ApiResult<Option<Vec<String>>>>()?
        .filter(|photos| photos.len() <= MOST)
        .ok_or_else(|| ApiError::invalid("invalid_request"))?;
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        lock_delivery(db, session, id)?;
        let changed = db.execute(
            "UPDATE deliveries SET delivered_at = $2
             WHERE id = $1 AND delivered_at IS NULL AND cancelled_reason IS NULL",
            [id, clock::now()],
        )?;
        if changed == 0 {
            return Err(ApiError::conflict("not_open"));
        }
        db.execute(
            "INSERT INTO delivery_photos (delivery_id, photo)
             SELECT $1, photo FROM UNNEST($2::TEXT[]) WITH ORDINALITY AS p(photo, place)
             ORDER BY place",
            params![id, photos],
        )?;
        let mut came_back = input.came_back.clone();
        came_back.sort_unstable();
        came_back.dedup();
        if release(db, id, Some(&came_back))? != came_back.len() as u64 {
            return Err(ApiError::invalid("unknown_reference"));
        }
        let delivered: Vec<i64> = db.query(
            "UPDATE orders SET status = 'delivered', closed_on = $2 WHERE delivery_id = $1
             RETURNING id",
            params![id, clock::text(clock::today())],
            |row| row.get(0),
        )?;
        if delivered.is_empty() {
            // Then it is a cancelled one, with a reason.
            return Err(ApiError::invalid("nothing_delivered"));
        }
        steps::brought(db, session, &delivered)?;
        Did::new("delivery_done")
            .at_shop_of("deliveries", id)
            .of(id)
            .with("orders", delivered.len())
            .with(
                "came_back",
                (!came_back.is_empty()).then_some(came_back.len()),
            )
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Takes these orders off a delivery, or all of them. They can go on another one.
fn release(db: &Connection, delivery: i64, orders: Option<&Vec<i64>>) -> ApiResult<u64> {
    db.execute(
        "UPDATE delivery_orders SET came_back = true
         WHERE delivery_id = $1 AND ($2::BIGINT[] IS NULL OR order_id = ANY($2))",
        params![delivery, orders],
    )?;
    Ok(db.execute(
        "UPDATE orders SET delivery_id = NULL
         WHERE delivery_id = $1 AND ($2::BIGINT[] IS NULL OR id = ANY($2))",
        params![delivery, orders],
    )?)
}

/// The orders of a cancelled delivery are packed and wait for another one.
pub async fn cancel_delivery(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Cancel>,
) -> ApiResult<Json<Value>> {
    let reason = required(&input.reason, "reason_required")?;
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        lock_delivery(db, session, id)?;
        let changed = db.execute(
            "UPDATE deliveries SET cancelled_reason = $2, cancelled_by = $3
             WHERE id = $1 AND delivered_at IS NULL AND cancelled_reason IS NULL",
            params![id, reason, session.user_id],
        )?;
        if changed == 0 {
            return Err(ApiError::conflict("not_open"));
        }
        release(db, id, None)?;
        Did::new("delivery_cancel")
            .at_shop_of("deliveries", id)
            .of(id)
            .with("reason", reason.as_str())
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}
