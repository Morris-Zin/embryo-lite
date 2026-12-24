use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::costs;
use crate::error::{ApiError, ApiResult};
use crate::guesses::Lookups;
use crate::history::{Filter, newest_first, object};
use crate::links::Holder;
use crate::money;
use crate::parked;
use crate::parties::optional;
use crate::products::{self, Source};
use crate::rights::Right;
use crate::text;
use crate::vouchers::{next_number, parse, post_once};

pub const MAX_LINES: usize = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSale {
    customer_id: Option<i64>,
    /// Price number for the whole voucher. A line can still name its own.
    price_level: Option<i64>,
    lines: Vec<NewSaleLine>,
    /// Money taken now.
    paid_cents: i64,
    /// What the till says is still owed. If a price changed since the till showed it,
    /// the sale is refused instead of quietly creating a debt.
    #[serde(default)]
    due_cents: i64,
    /// Taken off the whole voucher.
    #[serde(default)]
    discount_cents: i64,
    remark: Option<String>,
    /// The parked voucher that this one finishes.
    parked_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSaleLine {
    product_id: i64,
    qty: i64,
    price_level: Option<i64>,
    /// A price typed by staff. The list price is stored beside it.
    unit_price_cents: Option<i64>,
    /// Taken off the whole line.
    #[serde(default)]
    discount_cents: i64,
    /// Free of charge.
    #[serde(default)]
    foc: bool,
}

/// What a line comes to after its own discount.
pub fn line_amount(
    product: i64,
    qty: i64,
    unit_price: i64,
    discount: i64,
    foc: bool,
) -> ApiResult<i64> {
    let amount = money::times(money::check_cents(unit_price)?, qty)?;
    let discount = money::check_cents(discount)?;
    if discount > if foc { 0 } else { amount } {
        return Err(ApiError::invalid("discount_too_large").with(json!({ "product_id": product })));
    }
    Ok(if foc { 0 } else { amount - discount })
}

/// Each line's share of the voucher's discount, by line amount.
pub fn share_discount(discount: i64, amounts: &[i64]) -> ApiResult<Vec<i64>> {
    if money::check_cents(discount)? > money::sum(amounts.iter().copied())? {
        return Err(ApiError::invalid("discount_too_large"));
    }
    Ok(money::allocate(discount, amounts))
}

struct Priced {
    product: i64,
    holder: Holder,
    qty: i64,
    list_price: Option<i64>,
    unit_price: i64,
    level: Option<i64>,
    /// After the line's own discount.
    amount: i64,
    discount: i64,
    foc: bool,
}

pub fn check_lines<T>(lines: &[T]) -> ApiResult<()> {
    if lines.is_empty() || lines.len() > MAX_LINES {
        return Err(ApiError::invalid("invalid_line_count"));
    }
    Ok(())
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewSale = parse(&body)?;
    post_once(&app, session, &headers, "sale", body, move |db, session| {
        post_sale(db, session, input)
    })
    .await
}

fn post_sale(db: &Connection, session: &Session, input: NewSale) -> ApiResult<Value> {
    let shop = session.shop()?;
    check_lines(&input.lines)?;
    session.require(Right::Sell)?;
    let (customer_level, shop_level, below_zero): (Option<i64>, i64, bool) = db
        .prepare_cached(
            "SELECT (SELECT c.price_level FROM customers c
                     WHERE c.id = ?2 AND s.uses_customer_prices),
                    s.default_price_level, s.sell_without_stock
             FROM shops s WHERE s.id = ?1",
        )?
        .query_row(params![shop, input.customer_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    parked::finish(db, session, parked::Kind::Sale, input.parked_id)?;
    let remark = optional(input.remark.as_deref(), 500)?;

    let mut priced = Vec::with_capacity(input.lines.len());
    let mut discounted = input.discount_cents != 0;
    for line in &input.lines {
        let product = line.product_id;
        let qty = money::check_qty(line.qty)?;
        let holder = Holder::of(db, product)?;
        let active: bool = db
            .prepare_cached("SELECT active FROM products WHERE id = ?1")?
            .query_row([product], |row| row.get(0))?;
        if !active {
            return Err(
                ApiError::invalid("product_off_sale").with(json!({ "product_id": product }))
            );
        }
        let (held, _) = products::on_hand(db, shop, holder.id)?;
        if held < holder.pieces(qty)? && !below_zero {
            return Err(ApiError::conflict("not_enough_stock")
                .with(json!({ "product_id": product, "on_hand": held.div_euclid(holder.units) })));
        }
        let mut level = line
            .price_level
            .or(input.price_level)
            .or(customer_level)
            .unwrap_or(shop_level);
        let mut list_price = products::price_at(db, product, level)?;
        if list_price.is_none() && line.price_level.or(input.price_level).is_none() {
            // Not every product has a price at the customer's level.
            level = shop_level;
            list_price = products::price_at(db, product, level)?;
        }
        // Free goods need no price. One that is known is still shown on the voucher.
        let free = line.foc.then_some(0);
        let unit_price = line
            .unit_price_cents
            .or(list_price)
            .or(free)
            .ok_or_else(|| {
                ApiError::invalid("price_missing")
                    .with(json!({ "product_id": product, "price_level": level }))
            })?;
        if !line.foc
            && !session.may(Right::TypePrices)
            && !products::is_listed(db, product, unit_price)?
        {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "price_not_allowed")
                .with(json!({ "product_id": product })));
        }
        discounted |= line.foc || line.discount_cents != 0;
        priced.push(Priced {
            product,
            holder,
            qty,
            list_price,
            unit_price,
            level: (list_price == Some(unit_price)).then_some(level),
            amount: line_amount(product, qty, unit_price, line.discount_cents, line.foc)?,
            discount: line.discount_cents,
            foc: line.foc,
        });
    }
    if discounted {
        session.require(Right::Discount)?;
    }
    let amounts: Vec<i64> = priced.iter().map(|line| line.amount).collect();
    let shares = share_discount(input.discount_cents, &amounts)?;
    let subtotal = money::sum(amounts)?;
    let total = subtotal - input.discount_cents;
    let paid = money::check_cents(input.paid_cents)?;
    let due = money::check_cents(input.due_cents)?;
    if paid + due != total {
        return Err(ApiError::conflict("total_changed").with(json!({ "total_cents": total })));
    }
    if due > 0 && input.customer_id.is_none() {
        return Err(ApiError::invalid("credit_needs_customer"));
    }

    let date = clock::text(clock::today());
    let number = next_number(db, shop, "S")?;
    db.execute(
        "INSERT INTO sales (number, shop_id, customer_id, user_id, business_date, created_at,
                            total_cents, paid_cents, discount_cents, remark)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            number,
            shop,
            input.customer_id,
            session.user_id,
            date,
            clock::now(),
            total,
            paid,
            input.discount_cents,
            remark
        ],
    )?;
    let sale = db.last_insert_rowid();
    let source = Source {
        shop,
        user: session.user_id,
        date: &date,
        kind: "sale",
        ref_id: Some(sale),
    };
    for (line, share) in priced.iter().zip(shares) {
        let pieces = line.holder.pieces(line.qty)?;
        let cost = match below_zero {
            true => products::stock_out_below_zero(db, source, line.holder.id, pieces)?,
            false => products::stock_out(db, source, line.holder.id, pieces)?,
        };
        db.prepare_cached(
            "INSERT INTO sale_lines (sale_id, product_id, qty, list_price_cents, unit_price_cents,
                                     amount_cents, cost_cents, price_level, discount_cents,
                                     voucher_discount_cents, foc, stock_product_id, units)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?
        .execute(params![
            sale,
            line.product,
            line.qty,
            line.list_price,
            line.unit_price,
            line.amount - share,
            cost,
            line.level,
            line.discount,
            share,
            line.foc,
            line.holder.stored(line.product),
            line.holder.units
        ])?;
    }
    if paid > 0 {
        record_receipt(db, session, shop, sale, paid, &date)?;
    }
    Ok(json!({
        "id": sale, "number": number, "subtotal_cents": subtotal,
        "discount_cents": input.discount_cents, "total_cents": total,
        "paid_cents": paid, "due_cents": due,
    }))
}

fn record_receipt(
    db: &Connection,
    session: &Session,
    shop: i64,
    sale: i64,
    amount: i64,
    date: &str,
) -> ApiResult<String> {
    let number = next_number(db, shop, "R")?;
    db.execute(
        "INSERT INTO receipts (number, shop_id, sale_id, user_id, business_date, amount_cents)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![number, shop, sale, session.user_id, date, amount],
    )?;
    Ok(number)
}

/// Whose sales, returns and receipts this person is limited to.
fn only_own(session: &Session) -> Option<i64> {
    session.only_own(session.may(Right::SeeAllVouchers))
}

struct Sale {
    id: i64,
    number: String,
    customer_id: Option<i64>,
    customer: Option<String>,
    customer_phone: Option<String>,
    sold_by: String,
    date: String,
    total: i64,
    returned: i64,
    paid: i64,
    discount: i64,
    remark: Option<String>,
    user_id: i64,
    shop_id: i64,
}

impl Sale {
    const SELECT: &str = "SELECT s.id, s.number, s.customer_id, c.name, s.business_date,
                                 s.total_cents, s.returned_cents, s.paid_cents, c.phone, u.username, s.discount_cents,
                                 s.remark, s.user_id, s.shop_id
                          FROM sales s JOIN users u ON u.id = s.user_id LEFT JOIN customers c ON c.id = s.customer_id";

    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            number: row.get(1)?,
            customer_id: row.get(2)?,
            customer: row.get(3)?,
            date: row.get(4)?,
            total: row.get(5)?,
            returned: row.get(6)?,
            paid: row.get(7)?,
            customer_phone: row.get(8)?,
            sold_by: row.get(9)?,
            discount: row.get(10)?,
            remark: row.get(11)?,
            user_id: row.get(12)?,
            shop_id: row.get(13)?,
        })
    }

    fn due(&self) -> i64 {
        self.total - self.returned - self.paid
    }

    /// Whether someone else made it, and the caller may not see such vouchers.
    fn is_closed_to(&self, session: &Session) -> bool {
        only_own(session).is_some_and(|user| user != self.user_id)
            || session.readable_shop(Some(self.shop_id)).is_err()
    }

    /// Refuses, and says why unless someone else's sale could be read from the reason.
    /// Those refusals count as lookups, or trying amounts would find the answer.
    fn refuse(
        &self,
        session: &Session,
        lookups: &Lookups,
        error: ApiError,
        detail: Value,
    ) -> ApiError {
        if !self.is_closed_to(session) {
            return error.with(detail);
        }
        lookups.count(session.user_id).err().unwrap_or(error)
    }

    fn json(&self, session: &Session) -> Value {
        let sold_by = (!self.is_closed_to(session)).then_some(&self.sold_by);
        json!({
            "id": self.id, "number": self.number, "customer_id": self.customer_id,
            "customer": self.customer, "customer_phone": self.customer_phone,
            "sold_by": sold_by, "remark": self.remark, "date": self.date, "subtotal_cents": self.total + self.discount,
            "discount_cents": self.discount, "total_cents": self.total,
            "returned_cents": self.returned, "paid_cents": self.paid, "due_cents": self.due(),
        })
    }

    /// A sale outside what the caller may see looks the same as one that does not exist.
    fn visible(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let shop: i64 = db
            .prepare_cached("SELECT shop_id FROM sales WHERE id = ?1")?
            .query_row([id], |row| row.get(0))
            .optional()?
            .ok_or_else(ApiError::not_found)?;
        session
            .readable_shop(Some(shop))
            .map_err(|_| ApiError::not_found())?;
        let sql = format!(
            "{} WHERE s.id = ?1 AND s.business_date >= ?2
                 AND (?3 IS NULL OR s.user_id = ?3)",
            Self::SELECT
        );
        db.prepare_cached(&sql)?
            .query_row(
                params![id, session.earliest_visible(db, shop)?, only_own(session)],
                Self::from_row,
            )
            .optional()?
            .ok_or_else(ApiError::not_found)
    }

    /// A sale of the caller's own shop, however old.
    fn own(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let sql = format!("{} WHERE s.id = ?1 AND s.shop_id = ?2", Self::SELECT);
        db.prepare_cached(&sql)?
            .query_row([id, session.shop()?], Self::from_row)
            .optional()?
            .ok_or_else(ApiError::not_found)
    }

    /// A sale that can be paid for in the caller's shop.
    fn payable(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let sql = format!(
            "{} WHERE s.id = ?1 AND (s.shop_id = ?2
                 OR (SELECT takes_all_payments FROM shops WHERE id = ?2))",
            Self::SELECT
        );
        db.prepare_cached(&sql)?
            .query_row([id, session.shop()?], Self::from_row)
            .optional()?
            .ok_or_else(ApiError::not_found)
    }

    /// Goods come back to the shop that sold them. Older sales need the extra right.
    fn returnable(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let sale = Self::own(db, session, id)?;
        if !session.may(Right::TakeOldReturns)
            && sale.date < session.earliest_visible(db, session.shop()?)?
        {
            return Err(ApiError::not_found());
        }
        Ok(sale)
    }
}

/// Finds one older sale by the number on the customer's receipt, to take goods back.
pub async fn find_for_return(
    State(app): State<App>,
    session: Session,
    Path(number): Path<String>,
) -> ApiResult<Json<Value>> {
    session.require(Right::TakeReturns)?;
    let lookups = app.lookups.clone();
    app.db
        .read(move |db| {
            let id = db
                .prepare_cached("SELECT id FROM sales WHERE number = ?1")?
                .query_row([text::code(&number).to_uppercase()], |row| row.get(0))
                .optional()?
                .ok_or_else(ApiError::not_found)?;
            let sale = Sale::returnable(db, &session, id)?;
            if sale.is_closed_to(&session) {
                // Numbers run in order, so without a limit this would show a whole day.
                lookups.count(session.user_id)?;
            }
            with_lines(db, &session, &sale).map(Json)
        })
        .await
}

pub fn checked_date(value: Option<&str>, fallback: String) -> ApiResult<String> {
    match value {
        None => Ok(fallback),
        Some(text) => clock::parse(text)
            .map(clock::text)
            .ok_or_else(|| ApiError::invalid("invalid_date")),
    }
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?
                .max(session.earliest_visible(db, shop)?);
            let to = checked_date(filter.to.as_deref(), today)?;
            let plus = newest_first(db, "sales", shop, &from, &to)?;
            let sql = format!(
                "{} WHERE {plus}s.shop_id = ?1 AND {plus}s.business_date BETWEEN ?2 AND ?3 AND s.id < ?4
                   AND (?5 IS NULL OR s.user_id = ?5)
                 ORDER BY s.id DESC LIMIT 100",
                Sale::SELECT
            );
            let rows: Vec<Value> = db
                .prepare_cached(&sql)?
                .query_map(
                    params![
                        shop,
                        from,
                        to,
                        filter.before_id.unwrap_or(i64::MAX),
                        only_own(&session)
                    ],
                    |row| Sale::from_row(row).map(|sale| sale.json(&session)),
                )?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
pub struct Buyer {
    customer_id: Option<i64>,
}

/// The latest sales of one product in the caller's shop, to see what it went for before.
pub async fn recent_of_product(
    State(app): State<App>,
    session: Session,
    Path(product): Path<i64>,
    Query(buyer): Query<Buyer>,
) -> ApiResult<Json<Value>> {
    const ROWS: usize = 30;
    app.db
        .read(move |db| {
            let shop = session.shop()?;
            let earliest = session.earliest_visible(db, shop)?;
            // Read one by one from the newest, so a busy product's old sales are not touched.
            let holder = Holder::of(db, product)?;
            let codes = match holder.id == product {
                true => "m.product_id = ?1 AND ?5 = ?1",
                // Older sales may be from before the codes were linked.
                false => "m.product_id IN (?1, ?5)",
            };
            let mut moves = db.prepare_cached(&format!(
                "SELECT m.ref_id FROM stock_moves m JOIN sales s ON s.id = m.ref_id
                 WHERE {codes} AND m.kind = 'sale' AND m.shop_id = ?2
                   AND m.business_date >= ?3 AND (?4 IS NULL OR s.customer_id = ?4)
                   AND (?6 IS NULL OR s.user_id = ?6)
                 ORDER BY m.id DESC",
            ))?;
            let mut lines = db.prepare_cached(
                "SELECT s.id AS sale_id, s.number, s.business_date AS date, c.name AS customer,
                        l.qty, l.unit_price_cents, l.foc
                 FROM sale_lines l JOIN sales s ON s.id = l.sale_id
                 LEFT JOIN customers c ON c.id = s.customer_id
                 WHERE l.sale_id = ?1 AND l.product_id = ?2 ORDER BY l.id DESC",
            )?;
            let mut rows: Vec<Value> = Vec::with_capacity(ROWS);
            let mut last = None;
            let mut sales = moves.query(params![
                product,
                shop,
                earliest,
                buyer.customer_id,
                holder.id,
                only_own(&session)
            ])?;
            while rows.len() < ROWS
                && let Some(row) = sales.next()?
            {
                let sale: i64 = row.get(0)?;
                // A product on two lines of one sale has two movements in a row.
                if last.replace(sale) == Some(sale) {
                    continue;
                }
                for line in lines.query_map([sale, product], object)? {
                    rows.push(line?);
                }
            }
            rows.truncate(ROWS);
            Ok(Json(json!(rows)))
        })
        .await
}

/// What a customer still owes this shop: voucher, date and amount only, at any age.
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
            let others: bool = db
                .prepare_cached(
                    "SELECT 1 FROM sales WHERE customer_id = ?1 AND (user_id <> ?3 OR shop_id <> ?2 AND NOT ?4)
                       AND paid_cents < total_cents - returned_cents
                       AND (shop_id = ?2 OR (SELECT takes_all_payments FROM shops WHERE id = ?2))",
                )?
                .exists(params![
                    customer,
                    shop,
                    only_own(&session),
                    session.is_owner()
                ])?;
            if others {
                // Going through all customers would show everyone's credit sales.
                lookups.count(session.user_id)?;
            }
            let rows: Vec<Value> = db
                .prepare_cached(
                    "SELECT s.id, s.number, s.business_date AS date, s.shop_id, h.name AS shop,
                            s.total_cents - s.returned_cents - s.paid_cents AS due_cents
                     FROM sales s JOIN shops h ON h.id = s.shop_id
                     WHERE s.customer_id = ?1 AND s.paid_cents < s.total_cents - s.returned_cents
                       AND (s.shop_id = ?2 OR (SELECT takes_all_payments FROM shops WHERE id = ?2))
                     ORDER BY s.id",
                )?
                .query_map([customer, shop], object)?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| with_lines(db, &session, &Sale::visible(db, &session, id)?).map(Json))
        .await
}

fn with_lines(db: &Connection, session: &Session, sale: &Sale) -> ApiResult<Value> {
    let mut lines: Vec<Value> = db
        .prepare_cached(
            "SELECT l.id, l.product_id, p.code, p.name, p.product_group AS \"group\", p.subgroup,
                    p.sale_unit AS unit, l.qty, l.price_level, l.unit_price_cents, l.foc,
                    l.discount_cents, l.voucher_discount_cents, l.returned_qty,
                    l.amount_cents + l.voucher_discount_cents AS amount_cents
             FROM sale_lines l JOIN products p ON p.id = l.product_id
             WHERE l.sale_id = ?1 ORDER BY l.id",
        )?
        .query_map([sale.id], object)?
        .collect::<Result<_, _>>()?;
    for line in &mut lines {
        let number = |field: &str| line[field].as_i64().unwrap_or_default();
        let paid = number("amount_cents") - number("voucher_discount_cents");
        // What is left of the line after every return so far.
        let refundable = paid - money::share(paid, number("returned_qty"), number("qty"));
        line["refundable_cents"] = json!(refundable);
    }
    let mut result = sale.json(session);
    result["lines"] = json!(lines);
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewReceipt {
    amount_cents: i64,
}

pub async fn pay(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewReceipt = parse(&body)?;
    let route = format!("receipt/{id}");
    let lookups = app.lookups.clone();
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::CollectDebts)?;
        let sale = Sale::payable(db, session, id)?;
        if sale.is_closed_to(session) {
            lookups.check(session.user_id)?;
        }
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        if amount > sale.due() {
            let error = ApiError::invalid("paid_more_than_due");
            let detail = json!({ "due_cents": sale.due() });
            return Err(sale.refuse(session, &lookups, error, detail));
        }
        db.execute(
            "UPDATE sales SET paid_cents = paid_cents + ?2 WHERE id = ?1",
            [id, amount],
        )?;
        let date = clock::text(clock::today());
        let number = record_receipt(db, session, session.shop()?, id, amount, &date)?;
        Ok(json!({ "number": number, "due_cents": sale.due() - amount }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum NewReturn {
    /// Goods from a known sale. Prices and costs come from that sale.
    Linked {
        sale_id: i64,
        lines: Vec<LinkedLine>,
    },
    /// Goods without a voucher. The customer and price must be given.
    Unlinked {
        customer_id: i64,
        lines: Vec<UnlinkedLine>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkedLine {
    sale_line_id: i64,
    qty: i64,
    /// Goes to the broken goods instead of back into stock.
    #[serde(default)]
    broken: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnlinkedLine {
    product_id: i64,
    qty: i64,
    unit_price_cents: i64,
    #[serde(default)]
    broken: bool,
}

struct ReturnLine {
    sale_line: Option<i64>,
    product: i64,
    qty: i64,
    /// Where the goods go, and how many pieces each one is.
    holder: Holder,
    amount: i64,
    /// Known for goods from a sale. Otherwise worked out as the goods go in.
    cost: Option<i64>,
    broken: bool,
}

pub async fn give_back(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewReturn = parse(&body)?;
    let lookups = app.lookups.clone();
    post_once(
        &app,
        session,
        &headers,
        "return",
        body,
        move |db, session| match input {
            NewReturn::Linked { sale_id, lines } => {
                post_linked_return(db, session, &lookups, sale_id, &lines)
            }
            NewReturn::Unlinked { customer_id, lines } => {
                post_unlinked_return(db, session, customer_id, &lines)
            }
        },
    )
    .await
}

fn post_linked_return(
    db: &Connection,
    session: &Session,
    lookups: &Lookups,
    sale_id: i64,
    lines: &[LinkedLine],
) -> ApiResult<Value> {
    session.require(Right::TakeReturns)?;
    check_lines(lines)?;
    let sale = Sale::returnable(db, session, sale_id)?;
    if sale.is_closed_to(session) {
        lookups.check(session.user_id)?;
    }
    let mut returned = Vec::with_capacity(lines.len());
    for line in lines {
        let qty = money::check_qty(line.qty)?;
        let (product, sold, amount, cost, before, from): (i64, i64, i64, i64, i64, Holder) = db
            .prepare_cached(
                "SELECT product_id, qty, amount_cents, COALESCE(right_cost_cents, cost_cents), returned_qty,
                        COALESCE(stock_product_id, product_id), units
                 FROM sale_lines WHERE id = ?1 AND sale_id = ?2",
            )?
            .query_row([line.sale_line_id, sale_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    Holder {
                        id: row.get(5)?,
                        units: row.get(6)?,
                    },
                ))
            })
            .optional()?
            .ok_or_else(ApiError::not_found)?;
        // Goods go back to the stock they came from. If that code became a packing code
        // since then, they go to its pieces.
        let now = Holder::of(db, from.id)?;
        if qty > sold - before {
            let error = ApiError::conflict("returned_more_than_sold");
            let detail = json!({ "sale_line_id": line.sale_line_id, "returnable": sold - before });
            return Err(sale.refuse(session, lookups, error, detail));
        }
        db.prepare_cached("UPDATE sale_lines SET returned_qty = returned_qty + ?2 WHERE id = ?1")?
            .execute([line.sale_line_id, qty])?;
        // Differences of running totals, so several part returns add up to the full line.
        let part =
            |total| money::share(total, before + qty, sold) - money::share(total, before, sold);
        returned.push(ReturnLine {
            sale_line: Some(line.sale_line_id),
            product,
            qty,
            holder: Holder {
                id: now.id,
                units: from.units * now.units,
            },
            amount: part(amount),
            cost: Some(part(cost)),
            broken: line.broken,
        });
    }
    let total = money::sum(returned.iter().map(|line| line.amount))?;
    // The return first clears what the customer still owes. Only the rest is cash back.
    let refund = (total - sale.due()).max(0);
    db.execute(
        "UPDATE sales SET returned_cents = returned_cents + ?2, paid_cents = paid_cents - ?3 WHERE id = ?1",
        [sale_id, total, refund],
    )?;
    save_return(
        db,
        session,
        Some(sale_id),
        sale.customer_id,
        &returned,
        total,
        refund,
    )
}

fn post_unlinked_return(
    db: &Connection,
    session: &Session,
    customer: i64,
    lines: &[UnlinkedLine],
) -> ApiResult<Value> {
    session.require(Right::TakeOldReturns)?;
    check_lines(lines)?;
    let shop = session.shop()?;
    let owes: bool = db
        .prepare_cached(
            "SELECT 1 FROM sales WHERE customer_id = ?1 AND shop_id = ?2
               AND paid_cents < total_cents - returned_cents",
        )?
        .exists([customer, shop])?;
    if owes {
        // Cash back here would leave the debt standing. The sale's own return clears it first.
        return Err(ApiError::conflict("customer_has_unpaid_sales"));
    }
    let mut returned = Vec::with_capacity(lines.len());
    for line in lines {
        let qty = money::check_qty(line.qty)?;
        if line.unit_price_cents <= 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        let holder = Holder::of(db, line.product_id)?;
        // There is no voucher to check against, so the highest list price is the limit.
        let highest = products::prices(db, line.product_id)?.into_values().max();
        if !session.may(Right::TypePrices)
            && highest.is_none_or(|price| line.unit_price_cents > price)
        {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "price_not_allowed")
                .with(json!({ "product_id": line.product_id })));
        }
        returned.push(ReturnLine {
            sale_line: None,
            product: line.product_id,
            qty,
            holder,
            amount: money::times(money::check_cents(line.unit_price_cents)?, qty)?,
            cost: None,
            broken: line.broken,
        });
    }
    let total = money::sum(returned.iter().map(|line| line.amount))?;
    save_return(db, session, None, Some(customer), &returned, total, total)
}

/// Cost of `qty` units at this shop's average, or at the latest cost anywhere if none are held.
pub fn current_cost(db: &Connection, shop: i64, product: i64, qty: i64) -> ApiResult<i64> {
    let known = match products::on_hand(db, shop, product)? {
        held if held.0 > 0 => held,
        _ => costs::latest(db, product)?.ok_or_else(|| {
            ApiError::invalid("cost_unknown").with(json!({ "product_id": product }))
        })?,
    };
    money::check_cents(costs::scale(known, qty)?)
}

fn save_return(
    db: &Connection,
    session: &Session,
    sale: Option<i64>,
    customer: Option<i64>,
    lines: &[ReturnLine],
    total: i64,
    refund: i64,
) -> ApiResult<Value> {
    let shop = session.shop()?;
    let date = clock::text(clock::today());
    let number = next_number(db, shop, "RT")?;
    db.execute(
        "INSERT INTO sale_returns (number, shop_id, sale_id, customer_id, user_id, business_date,
                                   total_cents, cost_cents, refund_cents)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
        params![
            number,
            shop,
            sale,
            customer,
            session.user_id,
            date,
            total,
            refund
        ],
    )?;
    let id = db.last_insert_rowid();
    let source = Source {
        shop,
        user: session.user_id,
        date: &date,
        kind: "return",
        ref_id: Some(id),
    };
    let mut costs = Vec::with_capacity(lines.len());
    for line in lines {
        let pieces = line.holder.pieces(line.qty)?;
        // Broken goods stay part of what the sale cost, so the shop has lost their value.
        let cost = match line.cost {
            _ if line.broken => 0,
            Some(cost) => cost,
            None => current_cost(db, shop, line.holder.id, pieces)?,
        };
        costs.push(cost);
        if !line.broken {
            products::stock_in(db, source, line.holder.id, pieces, cost)?;
        }
        db.prepare_cached(
            "INSERT INTO sale_return_lines (return_id, sale_line_id, product_id, qty, amount_cents,
                                            cost_cents, stock_product_id, units, broken, broken_left)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9 * ?4)",
        )?
        .execute(params![
            id,
            line.sale_line,
            line.product,
            line.qty,
            line.amount,
            cost,
            line.holder.stored(line.product),
            line.holder.units,
            line.broken
        ])?;
    }
    db.execute(
        "UPDATE sale_returns SET cost_cents = ?2 WHERE id = ?1",
        [id, money::sum(costs)?],
    )?;
    Ok(json!({ "id": id, "number": number, "total_cents": total, "refund_cents": refund }))
}
