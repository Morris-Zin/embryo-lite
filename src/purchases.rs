use crate::db::{Connection, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::LazyLock;

use crate::App;
use crate::activity::{Did, Name, Unusual};
use crate::arrivals;
use crate::auth::Session;
use crate::cash;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history;
use crate::layers::Layers;
use crate::links::{self, Holder};
use crate::money;
use crate::parked;
use crate::parties::{optional, required};
use crate::photos::{self, Kind};
use crate::products::{self, Prices};
use crate::rights::Right;
use crate::sales::{check_lines, line_amount, share_discount};
use crate::sellers;
use crate::stock::{Source, Stock};
use crate::suppliers;
use crate::voids::{self, PurchaseUndo};
use crate::vouchers::{Then, next_number, parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPurchase {
    supplier_id: i64,
    lines: Vec<NewPurchaseLine>,
    /// Transport for the whole voucher.
    #[serde(default)]
    freight_cents: i64,
    /// Taken off the goods of the whole voucher.
    #[serde(default)]
    discount_cents: i64,
    /// Paid to the supplier now. Without it, everything is.
    paid_cents: Option<i64>,
    /// How the supplier is paid. Left out: in cash.
    method_id: Option<i64>,
    /// How the transport is paid. Left out: in cash, or as on the purchase this one replaces.
    freight_method_id: Option<i64>,
    remark: Option<String>,
    /// The parked voucher that this one finishes.
    parked_id: Option<i64>,
    /// The arrival of these goods, if it was written down. Entered once.
    arrival_id: Option<i64>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
    /// A wrong purchase that this one takes the place of, and why.
    replaces_id: Option<i64>,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPurchaseLine {
    product_id: i64,
    /// In purchase units, such as boxes.
    qty: i64,
    /// Can be left out for free goods.
    unit_price_cents: Option<i64>,
    /// Taken off the whole line.
    #[serde(default)]
    discount_cents: i64,
    /// Free of charge.
    #[serde(default)]
    foc: bool,
    /// Transport for this line. Give it on every line or on none.
    freight_cents: Option<i64>,
    /// Only the price levels that should change.
    #[serde(default)]
    new_prices: Prices,
    /// The same for the piece, when this is a packing code.
    #[serde(default)]
    base_new_prices: Prices,
}

struct Costed {
    product: i64,
    holder: Holder,
    qty: i64,
    /// In the product's own sale unit.
    stock_qty: i64,
    unit_price: i64,
    /// After the line's own discount.
    amount: i64,
    discount: i64,
    voucher_discount: i64,
    foc: bool,
    freight: i64,
}

impl Costed {
    fn pieces(&self) -> i64 {
        self.stock_qty * self.holder.units
    }

    /// What the goods cost after both discounts.
    fn net(&self) -> i64 {
        self.amount - self.voucher_discount
    }
}

/// What a voucher adds to stock, once per product. Paid and free goods of one product
/// come in together, so each piece costs the same.
struct Arrival {
    holder: i64,
    pieces: i64,
    landed: i64,
    /// Nothing was paid for any of it.
    free: bool,
}

fn coming_in(lines: &[Costed]) -> ApiResult<Vec<Arrival>> {
    let mut merged: Vec<Arrival> = Vec::with_capacity(lines.len());
    for line in lines {
        let (pieces, landed) = (line.pieces(), line.net() + line.freight);
        match merged.iter_mut().find(|seen| seen.holder == line.holder.id) {
            Some(seen) => {
                seen.pieces = money::check_qty(seen.pieces + pieces)?;
                seen.landed += landed;
                seen.free &= line.net() == 0;
            }
            None => merged.push(Arrival {
                holder: line.holder.id,
                pieces,
                landed,
                free: line.net() == 0,
            }),
        }
    }
    Ok(merged)
}

/// Unit costs are rounded down for display. Stock keeps the exact totals.
pub fn unit_cost(landed: i64, pieces: i64, units: i64) -> i64 {
    (i128::from(landed) * i128::from(units) / i128::from(pieces)) as i64
}

fn shown(line: &Costed, arrivals: &[Arrival]) -> Value {
    let arrival = arrivals
        .iter()
        .find(|arrival| arrival.holder == line.holder.id);
    let cost = |units| arrival.map(|sum| unit_cost(sum.landed, sum.pieces, units));
    let is_pack = line.holder.id != line.product;
    json!({
        "product_id": line.product,
        "qty": line.qty,
        "stock_qty": line.stock_qty,
        "foc": line.foc,
        "discount_cents": line.discount,
        "voucher_discount_cents": line.voucher_discount,
        "amount_cents": line.amount,
        "freight_cents": line.freight,
        "unit_freight_cents": line.freight / line.stock_qty,
        "landed_unit_cost_cents": cost(line.holder.units),
        "base_unit_cost_cents": if is_pack { cost(1) } else { None },
    })
}

fn cost_lines(db: &Connection, input: &NewPurchase) -> ApiResult<Vec<Costed>> {
    check_lines(&input.lines)?;
    money::check_cents(input.freight_cents)?;
    let products: Vec<i64> = input.lines.iter().map(|line| line.product_id).collect();
    let codes = links::codes(db, &products)?;
    let mut lines = Vec::with_capacity(input.lines.len());
    for line in &input.lines {
        let code = codes
            .get(&line.product_id)
            .ok_or_else(|| ApiError::unknown_product(line.product_id))?;
        let holder = code.holder;
        let qty = money::check_qty(line.qty)?;
        let stock_qty = money::check_qty(qty.saturating_mul(code.units_per_purchase_unit))?;
        holder.pieces(stock_qty)?;
        let unit_price = line
            .unit_price_cents
            .or(line.foc.then_some(0))
            .ok_or_else(|| ApiError::invalid("unit_price_required"))?;
        lines.push(Costed {
            product: line.product_id,
            holder,
            qty,
            stock_qty,
            unit_price,
            amount: line_amount(
                line.product_id,
                qty,
                unit_price,
                line.discount_cents,
                line.foc,
            )?,
            discount: line.discount_cents,
            voucher_discount: 0,
            foc: line.foc,
            freight: 0,
        });
    }
    let amounts: Vec<i64> = lines.iter().map(|line| line.amount).collect();
    let discounts = share_discount(input.discount_cents, &amounts)?;
    let freights = match manual_freight(&input.lines)? {
        Some(shares) if money::sum(shares.iter().copied())? == input.freight_cents => shares,
        Some(_) => return Err(ApiError::invalid("freight_does_not_add_up")),
        None => {
            let weights: Vec<i64> = lines.iter().map(Costed::pieces).collect();
            money::allocate(input.freight_cents, &weights)
        }
    };
    for (line, (discount, freight)) in lines.iter_mut().zip(discounts.into_iter().zip(freights)) {
        line.voucher_discount = discount;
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
    session: Session,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require(Right::Purchase)?;
    let input: NewPurchase = parse(&body)?;
    app.db
        .read(move |db| {
            let lines = cost_lines(db, &input)?;
            let goods_in = coming_in(&lines)?;
            let subtotal = money::sum(lines.iter().map(|line| line.amount))?;
            let named = lines.iter().map(|line| line.product);
            let named: Vec<i64> = named.chain(goods_in.iter().map(|it| it.holder)).collect();
            let prices = products::price_lists(products::ask_prices(db, &named)?)?;
            let prices_of = |product| prices.get(&product).cloned().unwrap_or_default();
            let mut rows = Vec::with_capacity(lines.len());
            for line in &lines {
                let mut row = shown(line, &goods_in);
                row["current_prices"] = json!(prices_of(line.product));
                row["base_prices"] = match line.holder.stored(line.product) {
                    Some(base) => json!(prices_of(base)),
                    None => Value::Null,
                };
                rows.push(row);
            }
            Ok(Json(json!({
                "subtotal_cents": subtotal,
                "discount_cents": input.discount_cents,
                "goods_cents": subtotal - input.discount_cents,
                "freight_cents": input.freight_cents,
                "lines": rows,
            })))
        })
        .await
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    Query(then): Query<Then>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewPurchase = parse(&body)?;
    let saved = post_once(
        &app,
        session.clone(),
        &headers,
        "purchase",
        body,
        move |db, session| post_purchase(db, session, &input),
    )
    .await?;
    let look = async |id| {
        history::show_purchase(State(app), session, Path(id))
            .await?
            .nested()
    };
    Ok(then.show(saved, look).await)
}

/// Staff may correct what they entered themselves, on the same day. The owner always may,
/// and trusted staff may correct anyone's for a few days.
fn check_correctable(db: &Connection, session: &Session, shop: i64, id: i64) -> ApiResult<()> {
    let trusted = session.may(Right::FixRecentVouchers);
    if !trusted {
        session.require(Right::CorrectPurchases)?;
    }
    let (made_in, user, date): (i64, i64, String) = db
        .query_opt(
            "SELECT shop_id, user_id, business_date FROM purchases WHERE id = $1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?
        .ok_or_else(ApiError::not_found)?;
    if made_in != shop || !trusted && user != session.user_id {
        return Err(ApiError::not_found());
    }
    match trusted {
        true => voids::check_recent_purchase(db, session, id, &date),
        false if date == clock::text(clock::today()) => Ok(()),
        false => Err(ApiError::conflict("too_late")),
    }
}

static PURCHASE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO purchases (number, shop_id, supplier_id, user_id, business_date, goods_cents, freight_cents,
                                discount_cents, remark, freight_method_id, freight_date, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
                 CASE WHEN $10::BIGINT IS NULL AND $11::BIGINT IS NOT NULL
                      THEN (SELECT freight_method_id FROM purchases WHERE id = $11)
                      ELSE {} END,
                 COALESCE((SELECT freight_date FROM purchases WHERE id = $11), $5), $12) RETURNING id",
        cash::method("$10")
    )
});

fn number_of(db: &Connection, purchase: i64) -> ApiResult<String> {
    let sql = "SELECT number FROM purchases WHERE id = $1";
    Ok(db.query_one(sql, [purchase], |row| row.get(0))?)
}

fn save_lines(db: &Connection, purchase: i64, lines: &[Costed]) -> ApiResult<()> {
    let numbers = |of: fn(&Costed) -> i64| lines.iter().map(of).collect::<Vec<i64>>();
    let stored = lines.iter().map(|line| line.holder.stored(line.product));
    db.later(
        "INSERT INTO purchase_lines (purchase_id, product_id, purchase_qty, stock_qty,
                                     unit_price_cents, amount_cents, freight_cents, discount_cents,
                                     voucher_discount_cents, foc, stock_product_id, units)
         SELECT $1, l.product, l.qty, l.stock_qty, l.price, l.amount, l.freight, l.discount,
                l.voucher_discount, l.foc, l.holder, l.units
         FROM UNNEST($2::BIGINT[], $3::BIGINT[], $4::BIGINT[], $5::BIGINT[], $6::BIGINT[],
                     $7::BIGINT[], $8::BIGINT[], $9::BIGINT[], $10::BOOLEAN[], $11::BIGINT[],
                     $12::BIGINT[]) WITH ORDINALITY
             AS l(product, qty, stock_qty, price, amount, freight, discount, voucher_discount,
                  foc, holder, units, position)
         ORDER BY l.position",
        params![
            purchase,
            numbers(|line| line.product),
            numbers(|line| line.qty),
            numbers(|line| line.stock_qty),
            numbers(|line| line.unit_price),
            numbers(Costed::net),
            numbers(|line| line.freight),
            numbers(|line| line.discount),
            numbers(|line| line.voucher_discount),
            lines.iter().map(|line| line.foc).collect::<Vec<bool>>(),
            stored.collect::<Vec<Option<i64>>>(),
            numbers(|line| line.holder.units)
        ],
    )?;
    Ok(())
}

fn post_purchase(db: &Connection, session: &Session, input: &NewPurchase) -> ApiResult<Value> {
    session.require(Right::Purchase)?;
    let shop = session.shop()?;
    let replaced_supplier = input
        .replaces_id
        .map(|id| suppliers::supplier_of(db, "purchases", id))
        .transpose()?;
    let concerned: Vec<i64> = replaced_supplier
        .into_iter()
        .chain([input.supplier_id])
        .collect();
    lock::suppliers(db, &concerned)?;
    let undo = match input.replaces_id {
        Some(replaced) => {
            lock::row(db, "purchases", replaced)?;
            check_correctable(db, session, shop, replaced)?;
            Some(PurchaseUndo::prepare(db, replaced)?)
        }
        None => None,
    };
    if let Some(arrival) = input.arrival_id {
        arrivals::to_buy(db, session, arrival, input.supplier_id, input.replaces_id)?;
    }
    lock::keep_links(db)?;
    parked::finish(db, session, parked::Kind::Purchase, input.parked_id)?;
    let remark = optional(input.remark.as_deref(), 500)?;
    let lines = cost_lines(db, input)?;
    let goods_in = coming_in(&lines)?;
    let subtotal = money::sum(lines.iter().map(|line| line.amount))?;
    let goods = subtotal - input.discount_cents;
    let date = clock::text(clock::today());
    let coming: Vec<i64> = goods_in.iter().map(|arrival| arrival.holder).collect();
    let going = undo.iter().flat_map(PurchaseUndo::products);
    lock::stock(db, coming.iter().copied().chain(going))?;
    let mut stock = Stock::lock(db, session.user_id, &date, &[shop], coming)?;
    let number = next_number(db, shop, "P")?;
    let id = db.insert(
        &PURCHASE,
        params![
            number,
            shop,
            input.supplier_id,
            session.user_id,
            date,
            goods,
            input.freight_cents,
            input.discount_cents,
            remark,
            input.freight_method_id,
            input.replaces_id,
            clock::now()
        ],
    )?;
    save_lines(db, id, &lines)?;
    if let Some(undo) = &undo {
        undo.lock_days(db, &date)?;
    }
    let source = Source {
        shop,
        kind: "purchase",
        ref_id: Some(id),
        line: None,
        adjustment: None,
    };
    for arrival in &goods_in {
        let goods = Layers::one(arrival.pieces, arrival.landed);
        stock.put_layers(source, arrival.holder, &goods, !arrival.free)?;
    }
    stock.save()?;
    let mut steps = Vec::new();
    for (line, asked) in lines.iter().zip(&input.lines) {
        steps.push((line.holder.id, &asked.base_new_prices));
        if line.holder.id == line.product {
            steps.push((line.product, &asked.new_prices));
        }
    }
    // Packing codes come last, because the prices they lack follow the pieces.
    for (line, asked) in lines.iter().zip(&input.lines) {
        if line.holder.id != line.product {
            steps.push((line.product, &asked.new_prices));
        }
    }
    let prices = products::set_prices(db, session, &steps)?;
    let paid = suppliers::pay_new(
        db,
        session,
        id,
        goods,
        (input.paid_cents, input.method_id),
        input.replaces_id,
    )?;
    if let Some(replaced) = input.replaces_id {
        arrivals::purchase_replaced(db, replaced, id)?;
        sellers::purchase_replaced(db, replaced, id)?;
        photos::replaced(db, Kind::Purchase, replaced, id)?;
    }
    photos::attach(db, session, Kind::Purchase, id, &input.photos)?;
    if let Some(arrival) = input.arrival_id {
        arrivals::bought(db, arrival, id)?;
    }
    let mut did = match input.replaces_id {
        None => Did::new("purchase"),
        Some(replaced) => Did::new("purchase_correction")
            .with("replaces", number_of(db, replaced)?)
            .unusual(Unusual::Undone, true),
    };
    if let Some(undo) = undo {
        // The right goods are in first, so the wrong ones can go even if some were sold.
        let reason = required(
            input.reason.as_deref().unwrap_or_default(),
            "reason_required",
        )?;
        undo.finish(db, session, &reason)?;
        did = did.with("reason", reason);
    }
    did.of(id)
        .numbered(&number)
        .about(Name::Supplier(input.supplier_id))
        .worth(goods)
        .with("lines", lines.len())
        .with(
            "discount_cents",
            (input.discount_cents != 0).then_some(input.discount_cents),
        )
        .with("due_cents", (paid < goods).then_some(goods - paid))
        .unusual(Unusual::PriceChanged, !prices.is_empty())
        .with("prices", prices)
        .save(db, session)?;
    for supplier in concerned {
        suppliers::settle(db, supplier, shop, Some(id))?;
    }
    let credited: i64 = db.query_one(
        "SELECT credited_cents FROM purchases WHERE id = $1",
        [id],
        |row| row.get(0),
    )?;
    Ok(json!({
        "id": id, "number": number, "subtotal_cents": subtotal,
        "discount_cents": input.discount_cents, "goods_cents": goods, "freight_cents": input.freight_cents,
        "paid_cents": paid, "credited_cents": credited, "due_cents": goods - paid - credited,
        "lines": lines.iter().map(|line| shown(line, &goods_in)).collect::<Vec<_>>(),
    }))
}
