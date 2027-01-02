//! Goods that go back to the supplier.
//!
//! With a purchase, the goods leave stock at what they cost when they came in it. If some of
//! them are gone, or nobody knows the purchase, the oldest goods leave, as in a sale. What the
//! supplier gives for them is agreed on the voucher. The difference between the two is a gain or
//! a loss of that day. The amount can come back as money. The rest is taken off what the shop
//! owes this supplier, now or as soon as it owes something.

use std::collections::HashMap;
use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name};
use crate::auth::Session;
use crate::cash;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::{self, Filter, PURCHASE_RETURNS};
use crate::layers::{Cost, Layers, scale};
use crate::links::{self, Code, Holder};
use crate::money;
use crate::parties::optional;
use crate::rights::Right;
use crate::sales::check_lines;
use crate::stock::{Source, Stock};
use crate::suppliers::{self, Side};
use crate::vouchers::{Sent, next_number, parse, still};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewReturn {
    /// Can be left out when the purchase is named.
    supplier_id: Option<i64>,
    /// The purchase that brought the goods, if it is known.
    purchase_id: Option<i64>,
    lines: Vec<NewLine>,
    /// Money the supplier gives back now.
    #[serde(default)]
    received_cents: i64,
    /// How that money came. Left out: in cash.
    method_id: Option<i64>,
    remark: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewLine {
    /// With a purchase, its line. Otherwise the product.
    purchase_line_id: Option<i64>,
    product_id: Option<i64>,
    qty: i64,
    /// How many had gone back when they looked, in sale units. Only for the line of a purchase.
    seen_returned_stock_qty: Option<i64>,
    #[serde(default)]
    unit: Unit,
    /// What the supplier gives for one unit. Left out: what was paid for it.
    unit_price_cents: Option<i64>,
}

/// What `qty` counts and the price is for.
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Unit {
    #[default]
    Purchase,
    Sale,
}

/// A line of the purchase, less what already went back.
struct Bought {
    product: i64,
    stored: Option<i64>,
    units: i64,
    per_purchase_unit: i64,
    qty: i64,
    amount: i64,
    returned_qty: i64,
    returned: i64,
    /// What went back is taken to have given this much: what it did give, or for an agreed price
    /// what it would have given without it. Nobody gets the difference back with other pieces.
    counted: i64,
    /// What all goods of this kind in the purchase cost together, with transport, and how many
    /// pieces they were then.
    came: Option<Cost>,
    /// The original receipt movement if its stock was converted to pieces later.
    before_link: Option<i64>,
}

struct Line {
    purchase_line: Option<i64>,
    product: i64,
    holder: Holder,
    stock_qty: i64,
    amount: i64,
    /// What they cost when they were bought.
    cost: Option<i64>,
}

impl Bought {
    /// Where the goods are now. They still have as many pieces as when they came, and went along
    /// if the code that held them was linked to another one.
    fn holder(&self, db: &Connection, codes: &HashMap<i64, Code>) -> ApiResult<Holder> {
        let then = self.stored.unwrap_or(self.product);
        let now = codes
            .get(&then)
            .ok_or_else(|| ApiError::unknown_product(then))?
            .holder;
        let holder = match self.before_link {
            Some(_) if now.id == then => return Err(linked_since(then)),
            Some(movement) => {
                links::converted(db, then, movement)?.ok_or_else(|| linked_since(then))?
            }
            None => now,
        };
        Ok(Holder {
            id: holder.id,
            units: holder.pieces(self.units)?,
        })
    }

    /// Takes `qty` off what can still go back, and returns what the supplier gives for it.
    fn give_back(&mut self, id: i64, qty: i64, asked: Option<i64>) -> ApiResult<i64> {
        let left = self.qty - self.returned_qty;
        if qty > left {
            return Err(ApiError::conflict("more_than_bought")
                .with(json!({ "purchase_line_id": id, "left_stock_qty": left })));
        }
        let worth = self.amount - self.returned;
        // What all pieces so far are worth, less what counts as given for them. A part that was
        // undone in between can leave more or less than the usual share.
        let share = money::share_kyat(self.amount, self.returned_qty + qty, self.qty);
        let amount = asked.unwrap_or_else(|| (share - self.counted).clamp(0, worth));
        if amount > worth {
            return Err(ApiError::invalid("more_than_paid")
                .with(json!({ "purchase_line_id": id, "left_cents": worth })));
        }
        self.went_back(qty, amount, asked.is_some());
        Ok(amount)
    }

    fn cost(&self, qty: i64) -> ApiResult<Option<i64>> {
        self.came
            .map(|came| scale(came, qty * self.units))
            .transpose()
    }

    fn went_back(&mut self, qty: i64, amount: i64, agreed: bool) {
        let share = |pieces| money::share_kyat(self.amount, pieces, self.qty);
        self.counted += match agreed {
            true => share(self.returned_qty + qty) - share(self.returned_qty),
            false => amount,
        };
        self.returned_qty += qty;
        self.returned += amount;
    }
}

/// The lines of a purchase of this shop that the caller may see.
fn bought(
    db: &Connection,
    session: &Session,
    shop: i64,
    purchase: i64,
) -> ApiResult<HashMap<i64, Bought>> {
    let voucher = history::visible(db, session, &history::PURCHASES, purchase)?;
    let here = db.exists(
        "SELECT 1 FROM purchases WHERE id = $1 AND shop_id = $2",
        [purchase, shop],
    )?;
    if !here {
        return Err(ApiError::not_found());
    }
    if voucher["voided"] == true {
        return Err(ApiError::conflict("already_voided"));
    }
    let lines = db.query(
        "SELECT l.id, l.product_id, stock_product_id, units, stock_qty / purchase_qty, stock_qty,
                amount_cents,
                (SELECT MIN(m.id) FROM stock_moves m JOIN products p ON p.id = m.product_id
                 WHERE m.kind = 'purchase' AND m.ref_id = $1
                   AND m.product_id = COALESCE(l.stock_product_id, l.product_id)
                   AND m.id <= p.linked_after_move),
                c.qty, c.value_cents
         FROM purchase_lines l LEFT JOIN stock_moves c ON c.kind = 'purchase' AND c.ref_id = $1
              AND c.product_id = COALESCE(l.stock_product_id, l.product_id)
         WHERE purchase_id = $1",
        [purchase],
        |row| {
            let line = Bought {
                product: row.get(1)?,
                stored: row.get(2)?,
                units: row.get(3)?,
                per_purchase_unit: row.get(4)?,
                qty: row.get(5)?,
                amount: row.get(6)?,
                returned_qty: 0,
                returned: 0,
                counted: 0,
                before_link: row.get(7)?,
                came: (row.get::<Option<i64>>(8)?).zip(row.get(9)?),
            };
            Ok((row.get(0)?, line))
        },
    )?;
    let mut lines: HashMap<i64, Bought> = lines.into_iter().collect();
    let returned: Vec<(i64, i64, i64, bool)> = db.query(
        "SELECT b.purchase_line_id, b.stock_qty, b.amount_cents, b.unit_price_cents IS NOT NULL
         FROM purchase_lines l JOIN purchase_return_lines b ON b.purchase_line_id = l.id
              JOIN purchase_returns r ON r.id = b.return_id
         WHERE l.purchase_id = $1 AND NOT r.voided ORDER BY b.id",
        [purchase],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    for (line, qty, amount, agreed) in returned {
        if let Some(line) = lines.get_mut(&line) {
            line.went_back(qty, amount, agreed);
        }
    }
    Ok(lines)
}

/// Refuses when someone else sent some of the same goods back meanwhile.
fn not_returned_since(bought: &HashMap<i64, Bought>, lines: &[NewLine]) -> ApiResult<()> {
    for line in lines {
        let Some((id, from)) = line
            .purchase_line_id
            .and_then(|id| bought.get_key_value(&id))
        else {
            continue;
        };
        if line.seen_returned_stock_qty != Some(from.returned_qty) {
            return Err(ApiError::conflict("returned_changed").with(json!({
                "purchase_line_id": id, "seen_returned_stock_qty": from.returned_qty,
            })));
        }
    }
    Ok(())
}

/// Works out what goes back, and for how much.
fn lines(
    db: &Connection,
    input: &NewReturn,
    mut bought: Option<HashMap<i64, Bought>>,
) -> ApiResult<Vec<Line>> {
    check_lines(&input.lines)?;
    let mut products: Vec<i64> = input.lines.iter().filter_map(|l| l.product_id).collect();
    for line in bought.iter().flat_map(HashMap::values) {
        products.push(line.product);
        products.extend(line.stored);
    }
    let codes = links::codes(db, &products)?;
    if let Some(bought) = &bought {
        not_returned_since(bought, &input.lines)?;
    }
    let mut lines = Vec::with_capacity(input.lines.len());
    for line in &input.lines {
        let qty = money::check_qty(line.qty)?;
        let stock_qty = |per: i64| match line.unit {
            Unit::Purchase => money::check_qty(qty.saturating_mul(per)),
            Unit::Sale => Ok(qty),
        };
        let asked = line
            .unit_price_cents
            .map(|price| money::check_cents(price).and_then(|price| money::times(price, qty)))
            .transpose()?;
        lines.push(
            match (&mut bought, line.purchase_line_id, line.product_id) {
                (Some(bought), Some(id), None) => {
                    let from = bought.get_mut(&id).ok_or_else(|| {
                        ApiError::invalid("unknown_line").with(json!({ "purchase_line_id": id }))
                    })?;
                    let stock_qty = stock_qty(from.per_purchase_unit)?;
                    Line {
                        purchase_line: Some(id),
                        product: from.product,
                        holder: from.holder(db, &codes)?,
                        stock_qty,
                        amount: from.give_back(id, stock_qty, asked)?,
                        cost: from.cost(stock_qty)?,
                    }
                }
                (None, None, Some(product)) => {
                    let code = codes
                        .get(&product)
                        .ok_or_else(|| ApiError::unknown_product(product))?;
                    Line {
                        purchase_line: None,
                        product,
                        holder: code.holder,
                        stock_qty: stock_qty(code.units_per_purchase_unit)?,
                        amount: asked.ok_or_else(|| ApiError::invalid("unit_price_required"))?,
                        cost: None,
                    }
                }
                // Lines of a purchase with a purchase, and products without one.
                _ => return Err(ApiError::invalid("purchase_or_product")),
            },
        );
    }
    Ok(lines)
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewReturn = parse(&body)?;
    let sent = Sent::new(&headers, "purchase-return", session.shop().ok(), &body)?;
    sent.post_with_reply(
        &app,
        session,
        move |db, session| post(db, session, &input),
        |_, session, answer| {
            session.require(Right::Purchase)?;
            hide_debts(session, answer);
            Ok(())
        },
    )
    .await
}

fn post(db: &Connection, session: &Session, input: &NewReturn) -> ApiResult<Value> {
    session.require(Right::Purchase)?;
    let shop = session.shop()?;
    let from = input
        .purchase_id
        .map(|id| suppliers::supplier_of(db, "purchases", id))
        .transpose()?;
    let supplier = input
        .supplier_id
        .or(from)
        .ok_or_else(|| ApiError::invalid("supplier_required"))?;
    lock::suppliers(db, &[supplier])?;
    if let Some(id) = input.purchase_id {
        lock::row(db, "purchases", id)?;
    }
    lock::keep_links(db)?;
    let bought = input
        .purchase_id
        .map(|id| bought(db, session, shop, id))
        .transpose()?;
    if from.is_some_and(|from| from != supplier) {
        return Err(ApiError::invalid("another_supplier"));
    }
    let remark = optional(input.remark.as_deref(), 500)?;
    let lines = lines(db, input, bought)?;
    let total = money::sum(lines.iter().map(|line| line.amount))?;
    let received = money::check_cents(input.received_cents)?;
    if received > total {
        return Err(more_than_due(total));
    }

    let date = clock::text(clock::today());
    let holders = lines.iter().map(|line| line.holder.id);
    let mut stock = Stock::lock(db, session.user_id, &date, &[shop], holders)?;
    let number = next_number(db, shop, "PR")?;
    let id = db.insert(
        "INSERT INTO purchase_returns (number, shop_id, supplier_id, purchase_id, user_id,
                                       business_date, created_at, total_cents, remark)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
        params![
            number,
            shop,
            supplier,
            input.purchase_id,
            session.user_id,
            date,
            clock::now(),
            total,
            remark
        ],
    )?;
    for (line, asked) in lines.iter().zip(&input.lines) {
        let line_id = add_line(db, id, line, asked)?;
        let source = Source {
            shop,
            kind: "purchase_return",
            ref_id: Some(id),
            line: Some(line_id),
            adjustment: None,
        };
        let pieces = line.holder.pieces(line.stock_qty)?;
        let taken = match line.cost {
            Some(cost) => stock.take_bought(source, line.holder.id, pieces, cost)?,
            None => stock.take(source, line.holder.id, pieces)?,
        };
        db.execute(
            "UPDATE purchase_return_lines SET cost_cents = $2, right_cost_cents = $2,
                    bought_cents = $3 WHERE id = $1",
            params![line_id, taken.value(), line.cost],
        )?;
    }
    stock.save()?;
    if received > 0 {
        receive_money(db, session, id, input.method_id, received)?;
    }
    suppliers::settle(db, supplier, shop, input.purchase_id)?;
    let credited: i64 = db.query_one(
        "SELECT credited_cents FROM purchase_returns WHERE id = $1",
        [id],
        |row| row.get(0),
    )?;
    Did::new("purchase_return")
        .of(id)
        .numbered(&number)
        .about(Name::Supplier(supplier))
        .worth(total)
        .with("lines", lines.len())
        .with("received_cents", (received > 0).then_some(received))
        .save(db, session)?;
    Ok(json!({
        "id": id,
        "number": number,
        "total_cents": total,
        "received_cents": received,
        "credited_cents": credited,
        "open_cents": total - received - credited,
    }))
}

fn add_line(db: &Connection, id: i64, line: &Line, asked: &NewLine) -> ApiResult<i64> {
    if let Some(bought) = line.purchase_line {
        db.execute(
            "UPDATE purchase_lines SET returned_stock_qty = returned_stock_qty + $2,
                    returned_cents = returned_cents + $3 WHERE id = $1",
            [bought, line.stock_qty, line.amount],
        )?;
    }
    Ok(db.insert(
        "INSERT INTO purchase_return_lines (return_id, purchase_line_id, product_id, qty,
                                            in_sale_units, stock_qty, unit_price_cents,
                                            amount_cents, stock_product_id, units)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
        params![
            id,
            line.purchase_line,
            line.product,
            asked.qty,
            matches!(asked.unit, Unit::Sale),
            line.stock_qty,
            asked.unit_price_cents,
            line.amount,
            line.holder.stored(line.product),
            line.holder.units
        ],
    )?)
}

fn linked_since(product: i64) -> ApiError {
    ApiError::conflict("code_linked_since").with(json!({ "product_id": product }))
}

/// What was taken off the shop's debts tells how much it owes, which needs a right of its own.
fn hide_debts(session: &Session, voucher: &mut Value) {
    if let (false, Some(fields)) = (session.may(Right::PaySuppliers), voucher.as_object_mut()) {
        for name in ["credited_cents", "open_cents", "credits"] {
            fields.remove(name);
        }
    }
}

fn more_than_due(due: i64) -> ApiError {
    ApiError::invalid("received_more_than_due").with(json!({ "due_cents": due }))
}

static REFUND: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO supplier_refunds (number, shop_id, return_id, user_id, business_date,
                                       amount_cents, method_id)
         VALUES ($1, $2, $3, $4, $5, $6, {})",
        cash::method("$7")
    )
});

fn receive_money(
    db: &Connection,
    session: &Session,
    id: i64,
    method: Option<i64>,
    amount: i64,
) -> ApiResult<String> {
    let shop = session.shop()?;
    let number = next_number(db, shop, "SR")?;
    db.execute(
        &REFUND,
        params![
            number,
            shop,
            id,
            session.user_id,
            clock::text(clock::today()),
            amount,
            method
        ],
    )?;
    db.execute(
        "UPDATE purchase_returns SET received_cents = received_cents + $2 WHERE id = $1",
        [id, amount],
    )?;
    Ok(number)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Received {
    amount_cents: i64,
    /// What the supplier still had to give when they looked.
    seen_open_cents: i64,
    /// How it came. Left out: in cash.
    method_id: Option<i64>,
}

/// Money that the supplier gives later for goods it already has back.
pub async fn receive(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Received = parse(&body)?;
    let route = format!("purchase-return-money/{id}");
    let sent = Sent::new(&headers, &route, session.shop().ok(), &body)?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::PaySuppliers)?;
        let supplier = suppliers::supplier_of(db, "purchase_returns", id)?;
        lock::suppliers(db, &[supplier])?;
        lock::keep_links(db)?;
        lock::row(db, "purchase_returns", id)?;
        let open: i64 = db
            .query_opt(
                "SELECT total_cents - received_cents - credited_cents FROM purchase_returns
                 WHERE id = $1 AND shop_id = $2 AND NOT voided",
                [id, session.shop()?],
                |row| row.get(0),
            )?
            .ok_or_else(ApiError::not_found)?;
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        still(
            "due_changed",
            "seen_open_cents",
            input.seen_open_cents,
            open,
        )?;
        if amount > open {
            return Err(more_than_due(open));
        }
        let number = receive_money(db, session, id, input.method_id, amount)?;
        let from: String = db.query_one(
            "SELECT number FROM purchase_returns WHERE id = $1",
            [id],
            |row| row.get(0),
        )?;
        Did::new("supplier_refund")
            .numbered(&number)
            .about(Name::Supplier(supplier))
            .worth(amount)
            .with("purchase_return", from)
            .save(db, session)?;
        Ok(json!({ "number": number, "open_cents": open - amount }))
    };
    sent.post_with_reply(&app, session, work, |_, session, _| {
        session.require(Right::PaySuppliers)
    })
    .await
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    if filter.unpaid {
        session.require(Right::PaySuppliers)?;
    }
    let Json(mut rows) = history::list(app, session.clone(), filter, &PURCHASE_RETURNS).await?;
    for row in rows.as_array_mut().into_iter().flatten() {
        hide_debts(&session, row);
    }
    Ok(Json(rows))
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<history::Voucher> {
    app.db
        .read(move |db| {
            let mut voucher = history::visible(db, &session, &PURCHASE_RETURNS, id)?;
            // Omit costs in the query itself. They must never enter a restricted response.
            let cost = if session.may(Right::SeeCosts) { ", l.cost_cents" } else { "" };
            let items = history::Items::read(
                db,
                &format!("SELECT l.id, l.purchase_line_id, l.product_id, p.code, p.name, p.purchase_unit,
                        p.sale_unit, l.qty, CASE WHEN l.in_sale_units THEN 'sale' ELSE 'purchase' END AS unit,
                        l.stock_qty, l.unit_price_cents, l.amount_cents{cost}
                 FROM purchase_return_lines l JOIN products p ON p.id = l.product_id
                 WHERE l.return_id = $1 ORDER BY l.id"),
                id,
            )?;
            voucher["refunds"] = history::lines(
                db,
                "SELECT v.id, v.number, v.business_date AS date, v.method_id, m.name AS method,
                        v.amount_cents
                 FROM supplier_refunds v JOIN payment_methods m ON m.id = v.method_id
                 WHERE v.return_id = $1 AND NOT v.voided ORDER BY v.id",
                id,
            )?;
            if session.may(Right::PaySuppliers) {
                voucher["credits"] = history::lines(
                    db,
                    "SELECT c.purchase_id, v.number AS purchase_number, c.amount_cents
                     FROM supplier_credits c JOIN purchases v ON v.id = c.purchase_id
                     WHERE c.return_id = $1 ORDER BY c.purchase_id",
                    id,
                )?;
            }
            hide_debts(&session, &mut voucher);
            items.finish(voucher)
        })
        .await
}

/// The first day on which a return, or money that came for it, was entered.
pub fn oldest_day(db: &Connection, id: i64, date: String) -> ApiResult<String> {
    let money: Option<String> = db.query_one(
        "SELECT MIN(business_date) FROM supplier_refunds WHERE return_id = $1 AND NOT voided",
        [id],
        |row| row.get(0),
    )?;
    Ok(money.map_or(date.clone(), |day| day.min(date)))
}

/// The money and the credit of a return that is being voided.
pub fn forget_money(db: &Connection, id: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE supplier_refunds SET voided = true WHERE return_id = $1",
        [id],
    )?;
    db.execute(
        "UPDATE purchase_returns SET received_cents = 0 WHERE id = $1",
        [id],
    )?;
    suppliers::unsettle(db, Side::Return, id)
}

/// The supplier owes again what a voided refund had brought.
pub fn owed_again(db: &Connection, refund: i64) -> ApiResult<()> {
    db.execute(
        "UPDATE purchase_returns SET received_cents = received_cents - r.amount_cents
         FROM supplier_refunds r WHERE r.id = $1 AND purchase_returns.id = r.return_id",
        [refund],
    )?;
    Ok(())
}

/// The goods of a return that is being voided. They come back into stock at what they cost
/// when they left.
pub struct Undo {
    id: i64,
    shop: i64,
    /// Line and product.
    lines: Vec<(i64, i64)>,
}

impl Undo {
    /// Locks the stock.
    pub fn prepare(db: &Connection, id: i64) -> ApiResult<Self> {
        let (shop, voided): (i64, bool) = db
            .query_opt(
                "SELECT shop_id, voided FROM purchase_returns WHERE id = $1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .ok_or_else(ApiError::not_found)?;
        if voided {
            return Err(ApiError::conflict("already_voided"));
        }
        let lines: Vec<(i64, i64)> = db.query(
            "SELECT id, COALESCE(stock_product_id, product_id) FROM purchase_return_lines
             WHERE return_id = $1 ORDER BY id",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let products: Vec<i64> = lines.iter().map(|(_, product)| *product).collect();
        // A code that was linked since has no stock of its own any more.
        let became_pieces: Option<i64> = db.query_opt(
            "SELECT p.id FROM products p JOIN stock_moves m ON m.product_id = p.id
             WHERE p.id = ANY($1) AND m.kind = 'purchase_return' AND m.ref_id = $2
               AND m.id <= p.linked_after_move ORDER BY p.id LIMIT 1",
            params![products, id],
            |row| row.get(0),
        )?;
        if let Some(product) = became_pieces {
            return Err(linked_since(product));
        }
        lock::stock(db, products)?;
        Ok(Self { id, shop, lines })
    }

    pub fn finish(self, db: &Connection, session: &Session) -> ApiResult<()> {
        let date = clock::text(clock::today());
        let products = self.lines.iter().map(|(_, product)| *product);
        let mut stock = Stock::lock(db, session.user_id, &date, &[self.shop], products)?;
        let goods: HashMap<i64, (i64, i64)> = db
            .query(
                "SELECT id, stock_qty * units, right_cost_cents FROM purchase_return_lines
                 WHERE return_id = $1",
                [self.id],
                |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))),
            )?
            .into_iter()
            .collect();
        for (line, product) in self.lines {
            let (pieces, cost) = goods[&line];
            let source = Source {
                shop: self.shop,
                kind: "purchase_return",
                ref_id: Some(self.id),
                line: Some(line),
                adjustment: None,
            };
            stock.put_moved(source, product, product, &Layers::one(pieces, cost), false)?;
        }
        stock.save()?;
        db.execute(
            "UPDATE purchase_lines p SET returned_stock_qty = p.returned_stock_qty - l.qty,
                    returned_cents = p.returned_cents - l.amount
             FROM (SELECT purchase_line_id, SUM(stock_qty)::BIGINT AS qty,
                          SUM(amount_cents)::BIGINT AS amount
                   FROM purchase_return_lines WHERE return_id = $1 GROUP BY purchase_line_id) l
             WHERE p.id = l.purchase_line_id",
            [self.id],
        )?;
        Ok(())
    }
}
