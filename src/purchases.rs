use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::products::{self, Prices, Source};
use crate::sales::check_lines;
use crate::vouchers::{next_number, parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPurchase {
    supplier_id: i64,
    lines: Vec<NewPurchaseLine>,
    /// Transport for the whole voucher.
    #[serde(default)]
    freight_cents: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPurchaseLine {
    product_id: i64,
    /// In purchase units, such as boxes.
    qty: i64,
    unit_price_cents: i64,
    /// Transport for this line. Give it on every line or on none.
    freight_cents: Option<i64>,
    /// Only the price levels that should change.
    #[serde(default)]
    new_prices: Prices,
}

struct Costed {
    product: i64,
    qty: i64,
    stock_qty: i64,
    unit_price: i64,
    amount: i64,
    freight: i64,
}

impl Costed {
    fn landed(&self) -> i64 {
        self.amount + self.freight
    }

    fn json(&self) -> Value {
        json!({
            "product_id": self.product,
            "qty": self.qty,
            "stock_qty": self.stock_qty,
            "amount_cents": self.amount,
            "freight_cents": self.freight,
            // Rounded down for display. Stock keeps the exact line totals.
            "unit_freight_cents": self.freight / self.stock_qty,
            "landed_unit_cost_cents": self.landed() / self.stock_qty,
        })
    }
}

fn cost_lines(db: &Connection, input: &NewPurchase) -> ApiResult<Vec<Costed>> {
    check_lines(&input.lines)?;
    money::check_cents(input.freight_cents)?;
    let mut lines = Vec::with_capacity(input.lines.len());
    for line in &input.lines {
        let factor: i64 = db
            .prepare_cached("SELECT units_per_purchase_unit FROM products WHERE id = ?1")?
            .query_row([line.product_id], |row| row.get(0))
            .optional()?
            .ok_or_else(|| ApiError::unknown_product(line.product_id))?;
        let qty = money::check_qty(line.qty)?;
        let stock_qty = qty
            .checked_mul(factor)
            .ok_or_else(|| ApiError::invalid("invalid_quantity"))
            .and_then(money::check_qty)?;
        lines.push(Costed {
            product: line.product_id,
            qty,
            stock_qty,
            unit_price: line.unit_price_cents,
            amount: money::times(money::check_cents(line.unit_price_cents)?, qty)?,
            freight: 0,
        });
    }
    let shares = match manual_freight(&input.lines)? {
        Some(shares) if money::sum(shares.iter().copied())? == input.freight_cents => shares,
        Some(_) => return Err(ApiError::invalid("freight_does_not_add_up")),
        None => {
            let weights: Vec<i64> = lines.iter().map(|line| line.stock_qty).collect();
            money::allocate(input.freight_cents, &weights)
        }
    };
    for (line, freight) in lines.iter_mut().zip(shares) {
        line.freight = freight;
    }
    Ok(lines)
}

fn manual_freight(lines: &[NewPurchaseLine]) -> ApiResult<Option<Vec<i64>>> {
    let given: Vec<i64> = lines.iter().filter_map(|line| line.freight_cents).collect();
    if given.is_empty() {
        return Ok(None);
    }
    if given.len() != lines.len() {
        return Err(ApiError::invalid("freight_missing_on_some_lines"));
    }
    for value in &given {
        money::check_cents(*value)?;
    }
    Ok(Some(given))
}

/// Shows the freight split and landed costs beside current prices. Saves nothing.
pub async fn preview(
    State(app): State<App>,
    _: Session,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewPurchase = parse(&body)?;
    app.db
        .read(move |db| {
            let mut lines = Vec::new();
            for line in cost_lines(db, &input)? {
                let mut shown = line.json();
                shown["current_prices"] = json!(products::prices(db, line.product)?);
                lines.push(shown);
            }
            Ok(Json(json!({ "lines": lines })))
        })
        .await
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewPurchase = parse(&body)?;
    post_once(
        &app,
        session,
        &headers,
        "purchase",
        body,
        move |db, session| post_purchase(db, session, &input),
    )
    .await
}

fn post_purchase(db: &Connection, session: &Session, input: &NewPurchase) -> ApiResult<Value> {
    let shop = session.shop()?;
    let lines = cost_lines(db, input)?;
    let goods = money::sum(lines.iter().map(|line| line.amount))?;
    let date = clock::text(clock::today());
    let number = next_number(db, shop, "P")?;
    db.execute(
        "INSERT INTO purchases (number, shop_id, supplier_id, user_id, business_date, goods_cents, freight_cents)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![number, shop, input.supplier_id, session.user_id, date, goods, input.freight_cents],
    )?;
    let id = db.last_insert_rowid();
    let source = Source {
        shop,
        user: session.user_id,
        date: &date,
        kind: "purchase",
        ref_id: Some(id),
    };
    for (line, asked) in lines.iter().zip(&input.lines) {
        db.prepare_cached(
            "INSERT INTO purchase_lines (purchase_id, product_id, purchase_qty, stock_qty,
                                         unit_price_cents, amount_cents, freight_cents)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute([
            id,
            line.product,
            line.qty,
            line.stock_qty,
            line.unit_price,
            line.amount,
            line.freight,
        ])?;
        products::stock_in(db, source, line.product, line.stock_qty, line.landed())?;
        products::set_prices(db, session, line.product, &asked.new_prices)?;
    }
    Ok(json!({
        "id": id, "number": number, "goods_cents": goods, "freight_cents": input.freight_cents,
        "lines": lines.iter().map(Costed::json).collect::<Vec<_>>(),
    }))
}
