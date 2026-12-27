//! Books that come out soon. One shop tells its customers of them, writes down who wants how
//! many, and makes orders of that once the book is there.
//!
//! Until then a wish is only a number beside a customer: there is nothing to gather yet. After
//! that it is an order like any other, and says itself what was sent with which voucher.
//! The server sends nothing to anybody. Staff do, and say so here.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::arrivals::{Filter, NOTE, in_shop};
use crate::auth::Session;
use crate::clock;
use crate::customer_groups;
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::orders::still_shown;
use crate::parties::{optional, required};
use crate::photos::{self, Kind};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::sent;
use crate::vouchers::{Edit, Replaced, parse, post_once, require_all, still};

/// Any one of these shows the books. Who wants them takes the first.
pub const SEEN_WITH: [Right; 2] = [Right::HandleOrders, Right::ChangePrices];

/// Characters of what a book is about, and of the message.
const TEXT: usize = 4_000;
/// Customers of one book.
const MOST: i64 = 5_000;
/// Orders that are made at once.
const MOST_ORDERS: usize = 500;
const MOST_QTY: i64 = 1_000_000;
const MOST_OPEN: usize = 1_000;

/// To see a book, to enter one and to change it.
pub fn require_any(session: &Session) -> ApiResult<()> {
    match session.may(SEEN_WITH[1]) {
        true => Ok(()),
        false => session.require(SEEN_WITH[0]),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    name: String,
    #[serde(default)]
    about: String,
    /// `{name}` in it stands for the customer's name. The app puts it in.
    #[serde(default)]
    message: String,
    price_cents: Option<i64>,
    expected_on: Option<String>,
    product_id: Option<i64>,
    /// Only for a new one: the shop that takes the orders. The owner may name any.
    shop_id: Option<i64>,
    /// Only for a new one.
    #[serde(default)]
    photos: Vec<i64>,
}

impl Book {
    fn check(&mut self) -> ApiResult<()> {
        self.name = required(&self.name, "name_required")?;
        for text in [&mut self.about, &mut self.message] {
            *text = optional(Some(text), TEXT)?.unwrap_or_default();
        }
        if (self.price_cents).is_some_and(|price| !(0..=money::MAX_CENTS).contains(&price)) {
            return Err(ApiError::invalid("invalid_amount"));
        }
        if let Some(day) = &self.expected_on {
            self.expected_on = Some(checked_date(Some(day), String::new())?);
        }
        Ok(())
    }
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let mut book: Book = parse(&body)?;
    book.check()?;
    post_once(
        &app,
        session,
        &headers,
        "new-book",
        body,
        move |db, session| {
            require_any(session)?;
            let shop = session.readable_shop(book.shop_id)?;
            let id = db.insert(
                "INSERT INTO new_books (shop_id, business_date, created_at, user_id, name, about,
                                        message, price_cents, expected_on, product_id)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
                params![
                    shop,
                    clock::text(clock::today()),
                    clock::now(),
                    session.user_id,
                    book.name,
                    book.about,
                    book.message,
                    book.price_cents,
                    book.expected_on,
                    book.product_id
                ],
            )?;
            photos::attach(db, session, Kind::NewBook, id, &book.photos)?;
            Did::new("new_book")
                .of(id)
                .at(shop)
                .numbered(&book.name)
                .save(db, session)?;
            Ok(json!({ "id": id, "version": version(db, id)? }))
        },
    )
    .await
}

/// After a save, so that no app has to guess it: a save can also change nothing.
fn version(db: &Connection, book: i64) -> ApiResult<i64> {
    let sql = "SELECT version FROM new_books WHERE id = $1";
    Ok(db.query_one(sql, [book], |row| row.get(0))?)
}

/// What the person saw, beside the body. In the address, because older servers refuse a body with
/// a field they do not know, and leave this alone.
#[derive(Deserialize)]
pub struct Seen {
    seen_waiting_qty: Option<i64>,
    /// 0 for a book without a code.
    seen_product_id: Option<i64>,
}

/// The code of a book, or 0.
fn code(db: &Connection, book: i64) -> ApiResult<i64> {
    let sql = "SELECT COALESCE(product_id, 0) FROM new_books WHERE id = $1";
    Ok(db.query_one(sql, [book], |row| row.get(0))?)
}

/// A wish `n` whose order `o` was cancelled does not count any more.
const WANTED: &str = "n.answer = 'order' AND o.cancelled_reason IS NULL";

/// What every view of a book shows, with how far it is.
fn shown() -> String {
    format!(
        "b.id, b.version, b.shop_id, b.business_date AS date, b.created_at,
         u.username AS entered_by, b.name, b.about, b.message, b.price_cents, b.expected_on,
         b.product_id, p.code, p.name AS product, p.sale_unit AS unit, b.closed_on,
         -- What is in the shop now, in the unit of its code.
         (SELECT GREATEST(s.qty, 0) / p.base_units FROM stock s
          WHERE s.shop_id = b.shop_id AND s.product_id = COALESCE(p.base_product_id, p.id))
             AS here_qty,
         c.*
         FROM new_books b JOIN users u ON u.id = b.user_id
         LEFT JOIN products p ON p.id = b.product_id
         CROSS JOIN LATERAL (
             SELECT COUNT(*) AS customers,
                    COUNT(*) FILTER (WHERE n.told_at IS NULL AND n.answer IS NULL) AS to_tell,
                    COUNT(*) FILTER (WHERE n.answer = 'later') AS later,
                    COUNT(*) FILTER (WHERE n.answer = 'no') AS refused,
                    COUNT(*) FILTER (WHERE {WANTED}) AS wanted,
                    COALESCE(SUM(n.qty) FILTER (WHERE {WANTED}), 0)::BIGINT AS wanted_qty,
                    COUNT(*) FILTER (WHERE {WANTED} AND n.order_id IS NULL) AS waiting,
                    COALESCE(SUM(n.qty) FILTER (WHERE {WANTED} AND n.order_id IS NULL), 0)::BIGINT
                        AS waiting_qty
             FROM new_book_customers n LEFT JOIN orders o ON o.id = n.order_id
             WHERE n.book_id = b.id) c"
    )
}

/// Books by the day they were closed or else entered. With `open`, all that are not closed.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    require_any(&session)?;
    if filter.open && filter.before_id.is_some() {
        return Err(ApiError::invalid("invalid_request"));
    }
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let (from, to) = filter.days(db, &session, shop)?;
            // What was entered last is news, so it is on top.
            let (open, most) = match filter.open {
                true => ("b.closed_on IS NULL", MOST_OPEN),
                false => ("true", 100),
            };
            let sql = format!(
                "SELECT {} WHERE b.shop_id = $1
                   AND COALESCE(b.closed_on, b.business_date) BETWEEN $2 AND $3
                   AND b.id < $4 AND {open} ORDER BY b.id DESC LIMIT {most}",
                shown()
            );
            let before = filter.before_id.unwrap_or(i64::MAX);
            let rows: Vec<Value> = db.query(&sql, params![shop, from, to, before], object)?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// One book, and for those who handle orders every customer who was asked.
pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    require_any(&session)?;
    app.db
        .read(move |db| {
            let sql = format!("SELECT {} WHERE b.id = $1", shown());
            let mut book: Value = db
                .query_opt(&sql, [id], object)?
                .ok_or_else(ApiError::not_found)?;
            let shop = book["shop_id"].as_i64();
            let shop = session
                .readable_shop(shop)
                .map_err(|_| ApiError::not_found())?;
            still_shown(db, &session, shop, book["closed_on"].as_str())?;
            if session.may(Right::HandleOrders) {
                let asked = asked(db, id)?;
                book["free_qty"] = json!(free(db, id, shop, &asked)?);
                book["asked"] = json!(asked);
            }
            Ok(Json(book))
        })
        .await
}

/// How many of the shop's books no order of this list needs any more, in the unit of the book's
/// code. The orders can be from when the book had another code.
fn free(db: &Connection, book: i64, shop: i64, asked: &[Value]) -> ApiResult<Option<i64>> {
    let code: Option<(i64, i64, i64)> = db.query_opt(
        "SELECT COALESCE(p.base_product_id, p.id), p.base_units, COALESCE(s.qty, 0)
         FROM new_books b JOIN products p ON p.id = b.product_id
         LEFT JOIN stock s ON s.shop_id = $2
             AND s.product_id = COALESCE(p.base_product_id, p.id)
         WHERE b.id = $1",
        [book, shop],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let Some((holder, units, here)) = code else {
        return Ok(None);
    };
    let orders: Vec<i64> = (asked.iter())
        .filter_map(|row| row["order_id"].as_i64())
        .collect();
    let left = here - sent::still_to_take(db, &orders, holder)?;
    Ok(Some(left.max(0) / units))
}

fn asked(db: &Connection, book: i64) -> ApiResult<Vec<Value>> {
    let mut rows: Vec<Value> = db.query(
        "SELECT n.customer_id, c.name AS customer, c.phone, c.viber, n.told_at,
                t.username AS told_by, n.answer, n.qty, n.note, n.answers, n.answered_at,
                a.username AS answered_by, n.order_id,
                CASE WHEN o.cancelled_reason IS NOT NULL THEN 'cancelled' ELSE o.status END
                    AS order_status,
                (SELECT COALESCE(JSON_AGG(JSON_BUILD_OBJECT('id', s.id, 'number', s.number,
                            'date', s.business_date::TEXT) ORDER BY s.id), '[]')
                 FROM order_sales j JOIN sales s ON s.id = j.sale_id
                 WHERE j.order_id = n.order_id) AS sales
         FROM new_book_customers n JOIN customers c ON c.id = n.customer_id
         LEFT JOIN users t ON t.id = n.told_by LEFT JOIN users a ON a.id = n.answered_by
         LEFT JOIN orders o ON o.id = n.order_id
         WHERE n.book_id = $1 ORDER BY c.name, c.id",
        [book],
        object,
    )?;
    let orders: Vec<i64> = (rows.iter())
        .filter_map(|row| row["order_id"].as_i64())
        .collect();
    let totals = sent::totals(db, &orders)?;
    for row in &mut rows {
        let of_order = row["order_id"].as_i64().and_then(|id| totals.get(&id));
        for field in ["sent_qty", "missing_qty", "sent_pieces", "missing_pieces"] {
            row[field] = of_order.map_or(Value::Null, |total| total[field].clone());
        }
    }
    Ok(rows)
}

/// Locks a book of the caller's shop, so that one change to it and its customers is saved at a
/// time, and gives its shop.
fn lock_open(db: &Connection, session: &Session, id: i64) -> ApiResult<i64> {
    let (shop, closed) = lock(db, session, id)?;
    match closed {
        Some(_) => Err(ApiError::conflict("not_open")),
        None => Ok(shop),
    }
}

fn lock(db: &Connection, session: &Session, id: i64) -> ApiResult<(i64, Option<String>)> {
    let shop = in_shop(db, session, "new_books", id)?;
    let closed: Option<String> = db.query_one(
        "SELECT closed_on FROM new_books WHERE id = $1",
        [id],
        |row| row.get(0),
    )?;
    still_shown(db, session, shop, closed.as_deref())?;
    Ok((shop, closed))
}

fn did(kind: &'static str, db: &Connection, shop: i64, id: i64) -> ApiResult<Did> {
    let name: String = db.query_one("SELECT name FROM new_books WHERE id = $1", [id], |row| {
        row.get(0)
    })?;
    Ok(Did::new(kind).of(id).at(shop).numbered(&name))
}

pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Query(on_screen): Query<Seen>,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    let fields = [
        "name",
        "about",
        "message",
        "price_cents",
        "expected_on",
        "product_id",
    ];
    require_all(&body, &fields)?;
    let mut book: Book = parse(&body)?;
    book.check()?;
    if book.shop_id.is_some() || !book.photos.is_empty() {
        return Err(ApiError::invalid("invalid_request"));
    }
    app.write_as(session, move |db, session| {
        require_any(session)?;
        let shop = lock_open(db, session, id)?;
        let replaced = Replaced::lock(db, "new_books", id, seen)?;
        let was = code(db, id)?;
        db.execute(
            "UPDATE new_books SET name = $2, about = $3, message = $4, price_cents = $5,
                                  expected_on = $6, product_id = $7 WHERE id = $1",
            params![
                id,
                book.name,
                book.about,
                book.message,
                book.price_cents,
                book.expected_on,
                book.product_id
            ],
        )?;
        let did = Did::new("new_book_change").at(shop).numbered(&book.name);
        replaced.finish(db, session, did)?;
        // Another code counts what the customers want in another unit, so the person has to know
        // of all of them. Wishes do not change the version.
        let other_code = was != book.product_id.unwrap_or(0);
        if let Some(seen) = on_screen.seen_waiting_qty.filter(|_| other_code) {
            let now: i64 = db.query_one(
                "SELECT COALESCE(SUM(qty), 0)::BIGINT FROM new_book_customers
                 WHERE book_id = $1 AND answer = 'order' AND order_id IS NULL",
                [id],
                |row| row.get(0),
            )?;
            still("waiting_changed", "seen_waiting_qty", seen, now)?;
        }
        Ok(Json(json!({ "id": id, "version": version(db, id)? })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Close {
    closed: bool,
    /// How many customers still waited for it on the screen, so that none is forgotten.
    seen_waiting: Option<i64>,
}

/// The book is over: everyone has it, or it does not come. Or it is not over after all.
pub async fn close(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Close>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let (shop, closed) = lock(db, session, id)?;
        if closed.is_some() == input.closed {
            activity::nothing_new(db);
            return Ok(Json(json!({ "id": id })));
        }
        if input.closed {
            let seen = (input.seen_waiting).ok_or_else(|| ApiError::invalid("invalid_request"))?;
            let now: i64 = db.query_one(
                "SELECT COUNT(*) FROM new_book_customers
                 WHERE book_id = $1 AND answer = 'order' AND order_id IS NULL",
                [id],
                |row| row.get(0),
            )?;
            still("waiting_changed", "seen_waiting", seen, now)?;
        }
        let day = input.closed.then(|| clock::text(clock::today()));
        db.execute(
            "UPDATE new_books SET closed_on = $2 WHERE id = $1",
            params![id, day],
        )?;
        did("new_book_close", db, shop, id)?
            .with("closed", input.closed)
            .with("waiting", input.seen_waiting.filter(|_| input.closed))
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chosen {
    #[serde(default)]
    group_ids: Vec<i64>,
    #[serde(default)]
    customer_ids: Vec<i64>,
}

/// Puts everyone of these groups on the list of whom to tell, and these customers. Who is on it
/// already stays as they are.
pub async fn choose_customers(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(mut input): Json<Chosen>,
) -> ApiResult<Json<Value>> {
    input.group_ids.sort_unstable();
    input.group_ids.dedup();
    if input.group_ids.len() + input.customer_ids.len() > customer_groups::MOST {
        return Err(ApiError::invalid("invalid_request"));
    }
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let shop = lock_open(db, session, id)?;
        let groups: Vec<String> = db.query(
            "SELECT name FROM customer_groups WHERE id = ANY($1) AND shop_id = $2 AND active
             ORDER BY name",
            params![input.group_ids, shop],
            |row| row.get(0),
        )?;
        if groups.len() != input.group_ids.len() {
            return Err(ApiError::invalid("unknown_reference"));
        }
        let added = db.execute(
            "INSERT INTO new_book_customers (book_id, customer_id, added_at)
             SELECT $1::BIGINT, c, $4::BIGINT FROM (
                 SELECT UNNEST($2::BIGINT[]) AS c
                 UNION SELECT customer_id FROM customer_group_members WHERE group_id = ANY($3)) x
             ORDER BY c ON CONFLICT DO NOTHING",
            params![id, input.customer_ids, input.group_ids, clock::now()],
        )?;
        let all: i64 = db.query_one(
            "SELECT COUNT(*) FROM new_book_customers WHERE book_id = $1",
            [id],
            |row| row.get(0),
        )?;
        if all > MOST {
            return Err(ApiError::invalid("too_many_customers"));
        }
        match added {
            0 => activity::nothing_new(db),
            _ => did("new_book_customers", db, shop, id)?
                .with("groups", groups)
                .with("added", added)
                .save(db, session)?,
        }
        Ok(Json(json!({ "id": id, "added": added, "customers": all })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Removed {
    customer_ids: Vec<i64>,
}

/// Takes customers off the list, such as those of a wrong group. Who was told or has answered
/// stays, and is counted as `kept`.
pub async fn remove_customers(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Removed>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let shop = lock_open(db, session, id)?;
        let removed = db.execute(
            "DELETE FROM new_book_customers WHERE book_id = $1 AND customer_id = ANY($2)
               AND told_at IS NULL AND answers = 0",
            params![id, input.customer_ids],
        )?;
        let kept: i64 = db.query_one(
            "SELECT COUNT(*) FROM new_book_customers
             WHERE book_id = $1 AND customer_id = ANY($2)",
            params![id, input.customer_ids],
            |row| row.get(0),
        )?;
        match removed {
            0 => activity::nothing_new(db),
            _ => did("new_book_customers", db, shop, id)?
                .with("removed", removed)
                .save(db, session)?,
        }
        Ok(Json(json!({ "id": id, "removed": removed, "kept": kept })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Told {
    customer_ids: Vec<i64>,
    told: bool,
}

/// Staff told these customers of the book, or did not after all. The first time counts.
pub async fn told(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(mut input): Json<Told>,
) -> ApiResult<Json<Value>> {
    input.customer_ids.sort_unstable();
    input.customer_ids.dedup();
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let shop = lock_open(db, session, id)?;
        let known: i64 = db.query_one(
            "SELECT COUNT(*) FROM new_book_customers
             WHERE book_id = $1 AND customer_id = ANY($2)",
            params![id, input.customer_ids],
            |row| row.get(0),
        )?;
        if known != input.customer_ids.len() as i64 {
            return Err(ApiError::invalid("unknown_reference"));
        }
        let changed = db.execute(
            "UPDATE new_book_customers SET told_at = $3, told_by = $4
             WHERE book_id = $1 AND customer_id = ANY($2) AND (told_at IS NULL) = $5",
            params![
                id,
                input.customer_ids,
                input.told.then(clock::now),
                input.told.then_some(session.user_id),
                input.told
            ],
        )?;
        match changed {
            0 => activity::nothing_new(db),
            _ => {
                let one = match input.customer_ids[..] {
                    [customer] => Some(Name::Customer(customer)),
                    _ => None,
                };
                did("new_book_told", db, shop, id)?
                    .about(one)
                    .with("told", input.told)
                    .with("customers", changed)
                    .save(db, session)?;
            }
        }
        Ok(Json(json!({ "id": id, "changed": changed })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    /// `order`, `later`, `no`, or `null` when they have not answered after all.
    answer: Option<String>,
    qty: Option<i64>,
    note: String,
    /// The customer's `answers` that the person saw. 0 for one who is not on the list yet.
    seen_answers: i64,
}

/// What a customer said, however it came. Someone who was never told can call and order, too.
pub async fn answer(
    State(app): State<App>,
    session: Session,
    Path((id, customer)): Path<(i64, i64)>,
    Query(on_screen): Query<Seen>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["answer", "qty", "note", "seen_answers"])?;
    let input: Answer = parse(&body)?;
    let note = optional(Some(&input.note), NOTE)?.unwrap_or_default();
    match (input.answer.as_deref(), input.qty) {
        (Some("order"), Some(qty)) if (1..=MOST_QTY).contains(&qty) => {}
        (Some("order"), _) => return Err(ApiError::invalid("invalid_quantity")),
        (Some("later" | "no") | None, None) => {}
        _ => return Err(ApiError::invalid("invalid_request")),
    }
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let shop = lock_open(db, session, id)?;
        type Before = (Option<String>, Option<i64>, String, i64, Option<i64>, bool);
        let before: Option<Before> = db.query_opt(
            "SELECT n.answer, n.qty, n.note, n.answers, n.order_id,
                    o.cancelled_reason IS NOT NULL
             FROM new_book_customers n LEFT JOIN orders o ON o.id = n.order_id
             WHERE n.book_id = $1 AND n.customer_id = $2",
            [id, customer],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;
        let (was, qty, noted, answers, order, cancelled) = before.unwrap_or_default();
        // Also when it is sent again after a lost answer.
        if order.is_none() && (&was, qty, &noted) == (&input.answer, input.qty, &note) {
            activity::nothing_new(db);
            return Ok(Json(json!({ "id": id, "answers": answers })));
        }
        still(
            "answer_changed",
            "seen_answers",
            input.seen_answers,
            answers,
        )?;
        // The number was written down in the unit of the code on the screen.
        if let Some(seen) = on_screen.seen_product_id.filter(|_| input.qty.is_some()) {
            still("code_changed", "seen_product_id", seen, code(db, id)?)?;
        }
        if let Some(order) = order.filter(|_| !cancelled) {
            return Err(ApiError::conflict("already_an_order").with(json!({ "order_id": order })));
        }
        // A note, or fewer books, does not cost the customer the place in the line. More books do:
        // they are asked for only now.
        let keeps = order.is_none()
            && matches!((qty, input.qty), (Some(before), Some(wanted)) if wanted <= before);
        let now = clock::now();
        let answers: i64 = db.query_one(
            "INSERT INTO new_book_customers AS n (book_id, customer_id, added_at, answer, qty,
                                                  note, answers, answered_at, answered_by)
             VALUES ($1, $2, $3, $4, $5, $6, 1, $3, $7)
             ON CONFLICT (book_id, customer_id) DO UPDATE
                 SET answer = $4, qty = $5, note = $6, answers = n.answers + 1,
                     answered_at = CASE WHEN $8 THEN n.answered_at ELSE $3 END,
                     answered_by = CASE WHEN $8 THEN n.answered_by ELSE $7 END,
                     order_id = NULL
             RETURNING n.answers",
            params![
                id,
                customer,
                now,
                input.answer,
                input.qty,
                note,
                session.user_id,
                keeps
            ],
            |row| row.get(0),
        )?;
        did("new_book_answer", db, shop, id)?
            .about(Name::Customer(customer))
            .with("answer", input.answer.as_deref())
            .with("qty", input.qty)
            .with("was", was)
            .with("was_qty", qty)
            .save(db, session)?;
        Ok(Json(json!({ "id": id, "answers": answers })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wish {
    customer_id: i64,
    /// As the person saw it.
    qty: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wishes {
    /// As the person saw it. Four books of another code can be four packs.
    product_id: Option<i64>,
    customers: Vec<Wish>,
}

/// The book is there: makes an order for each of these customers. Too few came for everybody?
/// Then the others go on waiting.
pub async fn make_orders(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["product_id"])?;
    let mut input: Wishes = parse(&body)?;
    input
        .customers
        .sort_unstable_by_key(|wish| wish.customer_id);
    let twice = (input.customers.windows(2)).any(|two| two[0].customer_id == two[1].customer_id);
    if input.customers.is_empty() || input.customers.len() > MOST_ORDERS || twice {
        return Err(ApiError::invalid("invalid_request"));
    }
    let route = format!("new-book-orders-{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::HandleOrders)?;
        let shop = lock_open(db, session, id)?;
        let product: Option<(i64, bool)> = db.query_opt(
            "SELECT p.id, p.active FROM new_books b JOIN products p ON p.id = b.product_id
             WHERE b.id = $1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let product = match product {
            None => return Err(ApiError::conflict("book_without_code")),
            Some((product, _)) if input.product_id != Some(product) => {
                return Err(
                    ApiError::conflict("code_changed").with(json!({ "product_id": product }))
                );
            }
            Some((product, false)) => {
                return Err(
                    ApiError::invalid("product_off_sale").with(json!({ "product_id": product }))
                );
            }
            Some((product, true)) => product,
        };
        let (customers, seen): (Vec<i64>, Vec<i64>) = (input.customers.iter())
            .map(|wish| (wish.customer_id, wish.qty))
            .unzip();
        let changed: Vec<Value> = db.query(
            "SELECT w.customer_id, n.answer, n.qty, n.order_id
             FROM UNNEST($2::BIGINT[], $3::BIGINT[]) w(customer_id, qty)
             LEFT JOIN new_book_customers n ON n.book_id = $1 AND n.customer_id = w.customer_id
             WHERE n.qty IS DISTINCT FROM w.qty OR n.order_id IS NOT NULL
             ORDER BY w.customer_id",
            params![id, customers, seen],
            object,
        )?;
        if !changed.is_empty() {
            return Err(ApiError::conflict("wishes_changed").with(json!({ "customers": changed })));
        }
        // Whoever answered first gets the first number.
        let made: Vec<Value> = db.query(
            "WITH made AS (
                 INSERT INTO orders (shop_id, business_date, created_at, user_id, customer_id, note)
                 SELECT $3, $4, $5, $6, customer_id, note FROM new_book_customers
                 WHERE book_id = $1 AND customer_id = ANY($2)
                 ORDER BY answered_at, customer_id
                 RETURNING id, customer_id
             ), lines AS (
                 INSERT INTO order_lines (order_id, product_id, qty, stock_product_id, units)
                 SELECT m.id, p.id, n.qty, p.base_product_id, p.base_units
                 FROM made m JOIN new_book_customers n
                     ON n.book_id = $1 AND n.customer_id = m.customer_id
                 JOIN products p ON p.id = $7 ORDER BY m.id
             ), marked AS (
                 UPDATE new_book_customers n SET order_id = m.id FROM made m
                 WHERE n.book_id = $1 AND n.customer_id = m.customer_id
             )
             SELECT customer_id, id AS order_id FROM made ORDER BY id",
            params![
                id,
                customers,
                shop,
                clock::text(clock::today()),
                clock::now(),
                session.user_id,
                product
            ],
            object,
        )?;
        did("new_book_orders", db, shop, id)?
            .with("orders", made.len())
            .with("qty", seen.iter().sum::<i64>())
            .save(db, session)?;
        Ok(json!({ "id": id, "orders": made }))
    })
    .await
}
