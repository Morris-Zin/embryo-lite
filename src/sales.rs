use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::db::{self, Asked, Connection, Row, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;

use crate::App;
use crate::activity::{self, Did, Name, Unusual, is_big_discount};
use crate::ahead;
use crate::auth::{Caller, Session};
use crate::cash;
use crate::clock;
use crate::debts::{self, Credit, Debt};
use crate::error::{ApiError, ApiResult};
use crate::estimates;
use crate::guesses::Lookups;
use crate::history::{self, Filter, Mixed, RECENT, Shops, With, object};
use crate::layers::{Cost, Layers};
use crate::links::{self, Code, Holder};
use crate::money;
use crate::old_sales::{self, Before, Side};
use crate::orders;
use crate::parked;
use crate::parties::optional;
use crate::photos::{self, Kind};
use crate::products;
use crate::rights::Right;
use crate::sent;
use crate::stock::{Estimate, Source, Stock};
use crate::text;
use crate::vouchers::{NUMBER, Sent, Then, next_number, parse, post_once};

pub const MAX_LINES: usize = 500;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NewSale {
    pub customer_id: Option<i64>,
    /// Price number for the whole voucher. A line can still name its own.
    pub price_level: Option<i64>,
    pub lines: Vec<NewSaleLine>,
    /// Money taken now, all of it in cash.
    pub paid_cents: Option<i64>,
    /// Money taken now, if some of it is not cash.
    #[serde(default)]
    pub payments: Vec<cash::Part>,
    /// What the till says is still owed. If a price changed since the till showed it,
    /// the sale is refused instead of quietly creating a debt.
    #[serde(default)]
    pub due_cents: i64,
    /// Taken off the whole voucher.
    #[serde(default)]
    pub discount_cents: i64,
    pub remark: Option<String>,
    /// Who served the customer. Only a note: it gives nobody a right to see the sale.
    pub salesperson_id: Option<i64>,
    /// The parked voucher that this one finishes.
    pub parked_id: Option<i64>,
    /// The order that this sends, or a part of it.
    pub order_id: Option<i64>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    pub photos: Vec<i64>,
    /// How many sales the order already was when they looked. Left out: none.
    #[serde(default)]
    pub seen_sales: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NewSaleLine {
    pub product_id: i64,
    pub qty: i64,
    pub price_level: Option<i64>,
    /// A price typed by staff. The list price is stored beside it.
    pub unit_price_cents: Option<i64>,
    /// Taken off the whole line.
    #[serde(default)]
    pub discount_cents: i64,
    /// Free of charge.
    #[serde(default)]
    pub foc: bool,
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
/// In whole kyat where the voucher is, so that returned goods give whole kyat back.
pub fn share_discount(discount: i64, amounts: &[i64]) -> ApiResult<Vec<i64>> {
    if money::check_cents(discount)? > money::sum(amounts.iter().copied())? {
        return Err(ApiError::invalid("discount_too_large"));
    }
    Ok(money::allocate_kyat(discount, amounts))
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

impl Priced {
    /// What one costs without any discount.
    fn full(&self, when: &When) -> i64 {
        let agreed = when.agreed(self.product, self.unit_price);
        let list = || self.list_price.unwrap_or(0).max(self.unit_price);
        agreed.map_or_else(list, |agreed| agreed.full)
    }
}

/// What was settled about the price of a line when somebody asked for a sale.
#[derive(Deserialize, Serialize)]
pub struct Settled {
    /// The list has it, or it was agreed before. Any other needs `can_type_prices` from whoever
    /// allows it.
    pub listed: bool,
    pub full: i64,
}

pub fn check_lines<T>(lines: &[T]) -> ApiResult<()> {
    if lines.is_empty() || lines.len() > MAX_LINES {
        return Err(ApiError::invalid("invalid_line_count"));
    }
    Ok(())
}

pub async fn create(
    State(app): State<App>,
    caller: Caller,
    Query(then): Query<Then>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    match create_by(&app, caller.clone(), headers, body).await {
        Err(error) => Err(caller.refusal(&app, error).await),
        Ok(saved) => {
            let look = async |id| {
                let voucher = show_for(&app, caller, id).await?;
                voucher.nested()
            };
            Ok(then.show(saved, look).await)
        }
    }
}

async fn create_by(
    app: &App,
    caller: Caller,
    headers: HeaderMap,
    body: Value,
) -> ApiResult<Json<Value>> {
    let input: NewSale = parse(&body)?;
    if caller.is_agent() || input.order_id.is_some() || input.parked_id.is_some() {
        let session = caller.session(app).await?;
        let work =
            move |db: &Connection, session: &Session| post_sale(db, session, &input, &When::now());
        return post_once(app, session, &headers, "sale", body, work).await;
    }
    check_lines(&input.lines)?;
    let key = Sent::key(&headers)?.to_owned();
    drop(headers);
    let json = serde_json::to_vec(&body).map_err(ApiError::internal)?;
    drop(body);
    app.db
        .write(move |db| {
            activity::told(db, || {
                db.keep_plans();
                let session = caller.ask(db)?;
                // Ask with the session. A committed retry needs neither prices nor stock locks.
                let saved = Sent::ask_saved(db, &key)?;
                let session = session.done()?;
                let sent = Sent::from_json(&key, "sale", Some(session.shop()?), &json);
                if let Some(saved) = saved.all()?.pop() {
                    return saved.reply(db, &sent).map(|(answer, _)| Json(answer));
                }
                let first = sent.ask_first(db)?;
                hold_buyer(db, &input)?;
                let goods = Goods::read(db, &input)?;
                sent.if_first(db, first, || {
                    let when = When::now();
                    let ready = goods.lock(db, &session, &input, &when, true)?;
                    told(db, &session, post(db, &session, &input, &when, ready)?)
                })
                .map(Json)
            })
        })
        .await
}

/// A moment and the business day it belongs to. What is posted together takes it once, or midnight
/// could put the halves on two days.
#[derive(Clone)]
pub struct Moment {
    pub date: String,
    pub at: i64,
}

impl Moment {
    pub fn now() -> Self {
        let (day, at) = clock::dated_now();
        Self {
            date: clock::text(day),
            at,
        }
    }
}

/// When a sale took place.
pub struct When {
    pub date: String,
    pub at: i64,
    /// It is over: the goods and the money have changed hands while the server could not be
    /// reached. Nothing about them can be refused any more.
    pub over: bool,
    /// Products and prices of a voucher that this one mends. They may be asked again, although
    /// the list has others by now.
    pub agreed: Vec<Agreed>,
    /// Products that the customer of that voucher has already. They are sold again with other
    /// terms, also when they went off sale since.
    pub had: Vec<i64>,
    /// What one of each line costs without any discount, when that was settled before.
    pub full: Vec<i64>,
}

/// A price that nobody has to allow any more.
pub struct Agreed {
    pub product: i64,
    pub price: i64,
    /// What the owner compares it with, to see a discount: the list when it was agreed.
    pub full: i64,
}

impl When {
    fn agreed(&self, product: i64, price: i64) -> Option<&Agreed> {
        let mut agreed = self.agreed.iter();
        agreed.find(|it| (it.product, it.price) == (product, price))
    }

    pub fn now() -> Self {
        Self::at(Moment::now())
    }

    pub fn at(Moment { date, at }: Moment) -> Self {
        Self {
            date,
            at,
            over: false,
            agreed: Vec::new(),
            had: Vec::new(),
            full: Vec::new(),
        }
    }
}

pub fn post_sale(
    db: &Connection,
    session: &Session,
    input: &NewSale,
    when: &When,
) -> ApiResult<Value> {
    told(db, session, sell(db, session, input, when)?)
}

/// Writes the line for the owner about a voucher that was just posted.
fn told(db: &Connection, session: &Session, (answer, did): (Value, Did)) -> ApiResult<Value> {
    did.save(db, session)?;
    Ok(answer)
}

/// The same without telling the owner, for a sale that is a part of something else.
pub fn sell(
    db: &Connection,
    session: &Session,
    input: &NewSale,
    when: &When,
) -> ApiResult<(Value, Did)> {
    check_lines(&input.lines)?;
    hold_buyer(db, input)?;
    if let Some(order) = input.order_id {
        orders::to_sell(db, session, order, input.customer_id, input.seen_sales)?;
    }
    let ready = Goods::read(db, input)?.lock(db, session, input, when, false)?;
    post(db, session, input, when, ready)
}

/// Who buys on credit may have paid ahead, and that money must not be used twice.
fn hold_buyer(db: &Connection, input: &NewSale) -> ApiResult<()> {
    match input.customer_id.filter(|_| input.due_cents > 0) {
        Some(customer) => Ok(lock::customer_later(db, customer)?),
        None => Ok(()),
    }
}

/// The codes and prices of what is sold.
struct Goods {
    prices: HashMap<i64, BTreeMap<i64, i64>>,
    codes: HashMap<i64, Code>,
}

/// All that a sale has to know, with the stock locked.
struct Ready<'a> {
    settings: Settings,
    goods: Goods,
    stock: Stock<'a>,
    /// What the customer has paid ahead here, if something is left to pay.
    ahead: i64,
}

impl Goods {
    fn read(db: &Connection, input: &NewSale) -> ApiResult<Self> {
        lock::keep_links(db)?;
        let products: Vec<i64> = input.lines.iter().map(|line| line.product_id).collect();
        let mut codes = HashMap::with_capacity(products.len());
        let mut prices: HashMap<i64, BTreeMap<i64, i64>> = HashMap::with_capacity(products.len());
        // Send each code once even if it has five prices or none. Only
        // packs need a second lookup. As in products::LEVELS, exclude
        // overridden levels before multiplying the piece price.
        db.stream(
            "SELECT p.id, COALESCE(p.base_product_id, p.id), p.base_units, p.active,
                    p.units_per_purchase_unit,
                    ARRAY(SELECT UNNEST(ARRAY[level, price_cents]) FROM prices WHERE product_id = p.id),
                    CASE WHEN p.base_product_id IS NOT NULL THEN
                        ARRAY(SELECT UNNEST(ARRAY[r.level, r.price_cents * p.base_units])
                              FROM prices r WHERE r.product_id = p.base_product_id
                                AND NOT EXISTS (SELECT 1 FROM prices own
                                                WHERE own.product_id = p.id AND own.level = r.level))
                    END
             FROM products p WHERE p.id = ANY($1)",
            params![products],
            |row| {
                let id = row.get::<i64>(0)?;
                codes.insert(
                    id,
                    Code {
                        holder: Holder {
                            id: row.get(1)?,
                            units: row.get(2)?,
                        },
                        active: row.get(3)?,
                        units_per_purchase_unit: row.get(4)?,
                    },
                );
                let own = row.get::<Vec<i64>>(5)?;
                let inherited = row.get::<Option<Vec<i64>>>(6)?.unwrap_or_default();
                if !own.is_empty() || !inherited.is_empty() {
                    let list = prices.entry(id).or_default();
                    for &[level, price] in own.as_chunks::<2>().0.iter()
                        .chain(inherited.as_chunks::<2>().0)
                    {
                        list.insert(level, price);
                    }
                }
                Ok(())
            },
        )?;
        Ok(Self { codes, prices })
    }

    fn lock<'a>(
        self,
        db: &'a Connection,
        session: &Session,
        input: &NewSale,
        when: &'a When,
        standalone: bool,
    ) -> ApiResult<Ready<'a>> {
        let shop = session.shop()?;
        let settings = Settings::ask(db, shop, input.customer_id)?;
        let buyer = input.customer_id.filter(|_| input.due_cents > 0);
        let ahead = buyer.map(|customer| ahead::ask(db, customer, shop));
        let ahead = ahead.transpose()?;
        parked::finish(db, session, parked::Kind::Sale, input.parked_id)?;
        let holders: BTreeSet<i64> = self.codes.values().map(|code| code.holder.id).collect();
        let mut stock = if standalone {
            Stock::checkout(db, session.user_id, &when.date, shop, holders)?
        } else {
            Stock::lock(db, session.user_id, &when.date, &[shop], holders)?
        };
        if when.over {
            stock.moved_at(when.at);
        }
        let mut settings = settings.one()?;
        settings.below_zero |= when.over;
        Ok(Ready {
            settings,
            goods: self,
            stock,
            ahead: ahead.map(|ahead| ahead.one()).transpose()?.unwrap_or(0),
        })
    }
}

fn post(
    db: &Connection,
    session: &Session,
    input: &NewSale,
    when: &When,
    ready: Ready,
) -> ApiResult<(Value, Did)> {
    let Ready {
        settings,
        goods: Goods {
            prices: price_lists,
            codes,
        },
        mut stock,
        ahead,
    } = ready;
    let shop = session.shop()?;
    if !when.over {
        session.require(Right::Sell)?;
    }
    let remark = optional(input.remark.as_deref(), 500)?;
    let date = when.date.as_str();

    let mut priced = Vec::with_capacity(input.lines.len());
    for line in &input.lines {
        let product = line.product_id;
        let code = codes
            .get(&product)
            .ok_or_else(|| ApiError::unknown_product(product))?;
        let prices = price_lists.get(&product);
        priced.push(price(session, input, &settings, line, code, prices, when)?);
        let (holder, pieces) = (code.holder, code.holder.pieces(line.qty)?);
        let on_hand = stock.on_hand(shop, holder.id);
        if on_hand < pieces && !settings.below_zero {
            return Err(ApiError::conflict("not_enough_stock").with(
                json!({ "product_id": product, "on_hand": on_hand.div_euclid(holder.units) }),
            ));
        }
    }
    let discounted = input.discount_cents != 0
        || input
            .lines
            .iter()
            .any(|line| line.foc || line.discount_cents != 0);
    if discounted && !when.over {
        session.require(Right::Discount)?;
    }
    let Sum {
        shares,
        subtotal,
        total,
        parts,
        paid,
        due,
    } = add_up(input, &priced)?;
    let from_ahead = ahead.min(due);
    let due = due - from_ahead;

    // Different products can be taken in parallel, even at the same shop. Save their
    // shelves before taking the counter. The sale and movement IDs stay in number order.
    let mut below_zero = false;
    let mut costs = Vec::with_capacity(priced.len());
    let mut estimated = Vec::with_capacity(priced.len());
    let mut unknown = Vec::with_capacity(priced.len());
    let estimates = estimates(db, shop, &stock, &priced, &shares)?;
    for (line, estimate) in priced.iter().zip(estimates) {
        let holder = line.holder.id;
        let pieces = line.holder.pieces(line.qty)?;
        let (cost, estimate, crossed) =
            stock.sell(shop, holder, pieces, settings.below_zero, estimate)?;
        below_zero |= crossed;
        costs.push(cost);
        estimated.push(estimate.map(|estimate| estimate.cents));
        unknown.push(estimate.is_some_and(|estimate| estimate.unknown));
    }
    // Free goods and prices typed below the list are a discount too.
    let full: i64 = (priced.iter().enumerate())
        .map(|(place, line)| {
            let settled = when.full.get(place).copied();
            let price = settled.unwrap_or_else(|| line.full(when));
            price.saturating_mul(line.qty)
        })
        .fold(0, i64::saturating_add);
    let discount = full.saturating_sub(total);
    let moved_at = stock.finish_sale()?;
    let numbers = |of: fn(&Priced) -> i64| priced.iter().map(of).collect::<Vec<_>>();
    let maybe = |of: fn(&Priced) -> Option<i64>| priced.iter().map(of).collect::<Vec<_>>();
    let foc: Vec<bool> = priced.iter().map(|line| line.foc).collect();
    let saved = db.query(
        &SAVE_SALE,
        params![
            shop,
            input.customer_id,
            session.user_id,
            date,
            when.at,
            total,
            paid,
            input.discount_cents,
            remark,
            input.salesperson_id,
            numbers(|line| line.product),
            numbers(|line| line.qty),
            maybe(|line| line.list_price),
            numbers(|line| line.unit_price),
            numbers(|line| line.amount),
            shares,
            costs,
            maybe(|line| line.level),
            numbers(|line| line.discount),
            foc,
            maybe(|line| line.holder.stored(line.product)),
            numbers(|line| line.holder.units),
            moved_at,
            parts.len() as i64,
            from_ahead,
            estimated,
            unknown
        ],
        |row| {
            Ok((
                row.get::<i64>(0)?,
                row.get::<String>(1)?,
                row.get::<Option<String>>(2)?,
            ))
        },
    )?;
    let (sale, number, _) = saved.first().ok_or(db::Error::NoRow)?;
    let sale = *sale;
    if let Some(customer) = input.customer_id.filter(|_| from_ahead > 0) {
        ahead::used(db, customer, shop, sale, from_ahead)?;
    }
    if let Some(order) = input.order_id {
        sent::join(db, order, sale)?;
    }
    let did = Did::new("sale")
        .of(sale)
        .numbered(number)
        .about(input.customer_id.map(Name::Customer))
        .worth(total)
        .with("lines", priced.len())
        .with("discount_cents", (discount > 0).then_some(discount))
        .with("due_cents", (due > 0).then_some(due))
        .with("from_ahead_cents", (from_ahead > 0).then_some(from_ahead))
        .with("sold_at", when.over.then_some(when.at))
        .unusual(Unusual::BigDiscount, is_big_discount(full, discount))
        .unusual(Unusual::BelowZero, below_zero);
    // Use a fresh statement after waiting for the counters. A payment
    // method may have been switched off while another till was saving.
    let mut receipts = saved.iter().filter_map(|row| row.2.as_deref());
    for (method, amount) in parts {
        let receipt = receipts.next().ok_or(db::Error::NoRow)?;
        record_receipt(db, session, receipt, sale, method, amount, date)?;
    }
    photos::attach(db, session, Kind::Sale, sale, &input.photos)?;
    let answer = json!({
        "id": sale, "number": number, "subtotal_cents": subtotal,
        "discount_cents": input.discount_cents, "total_cents": total,
        "paid_cents": paid, "from_ahead_cents": from_ahead, "due_cents": due,
    });
    Ok((answer, did))
}

/// For each line, what it is taken to cost if its goods are not there and nobody knows better.
fn estimates(
    db: &Connection,
    shop: i64,
    stock: &Stock,
    lines: &[Priced],
    shares: &[i64],
) -> ApiResult<Vec<Option<Estimate>>> {
    let mut pieces: HashMap<i64, i64> = HashMap::new();
    for line in lines {
        let sum = pieces.entry(line.holder.id).or_default();
        *sum = sum.saturating_add(line.holder.pieces(line.qty)?);
    }
    pieces.retain(|&product, pieces| stock.needs_estimate(shop, product, *pieces));
    if pieces.is_empty() {
        return Ok(vec![None; lines.len()]);
    }
    let products: Vec<i64> = pieces.keys().copied().collect();
    let found = estimates::for_a_piece(db, &products)?;
    (lines.iter().zip(shares))
        .map(|(line, share)| {
            if !pieces.contains_key(&line.holder.id) {
                return Ok(None);
            }
            let pieces = line.holder.pieces(line.qty)?;
            let usual = (found.get(&line.holder.id))
                .and_then(|piece| piece.checked_mul(pieces))
                // More than any voucher can be. It must not stop the sale.
                .filter(|cents| *cents <= money::MAX_CENTS);
            let estimate = match usual {
                Some(cents) => Estimate {
                    cents,
                    unknown: false,
                },
                // So the sale earns nothing until somebody enters the goods.
                None => Estimate {
                    cents: line.amount - share,
                    unknown: true,
                },
            };
            Ok(Some(estimate))
        })
        .collect()
}

struct Settings {
    customer_level: Option<i64>,
    shop_level: i64,
    /// Whether this shop sells goods that the computer does not know of.
    below_zero: bool,
}

impl Settings {
    fn ask(db: &Connection, shop: i64, customer: Option<i64>) -> ApiResult<Asked<'_, Self>> {
        Ok(db.ask(
            "SELECT (SELECT c.price_level FROM customers c
                     WHERE c.id = $2 AND s.uses_customer_prices),
                    s.default_price_level, s.sell_without_stock
             FROM shops s WHERE s.id = $1",
            params![shop, customer],
            |row| {
                Ok(Self {
                    customer_level: row.get(0)?,
                    shop_level: row.get(1)?,
                    below_zero: row.get(2)?,
                })
            },
        )?)
    }
}

/// What a sale comes to and how it is paid.
struct Sum {
    shares: Vec<i64>,
    subtotal: i64,
    total: i64,
    parts: Vec<(Option<i64>, i64)>,
    paid: i64,
    due: i64,
}

fn add_up(input: &NewSale, lines: &[Priced]) -> ApiResult<Sum> {
    let amounts: Vec<i64> = lines.iter().map(|line| line.amount).collect();
    let shares = share_discount(input.discount_cents, &amounts)?;
    let subtotal = money::sum(amounts)?;
    let total = subtotal - input.discount_cents;
    let parts = cash::parts(input.paid_cents, &input.payments)?;
    let paid = money::sum(parts.iter().map(|(_, amount)| *amount))?;
    let due = money::check_cents(input.due_cents)?;
    if paid + due != total {
        return Err(ApiError::conflict("total_changed").with(json!({ "total_cents": total })));
    }
    if due > 0 && input.customer_id.is_none() {
        return Err(ApiError::invalid("credit_needs_customer"));
    }
    Ok(Sum {
        shares,
        subtotal,
        total,
        parts,
        paid,
        due,
    })
}

/// Looks whether a sale that somebody asks for could be made, and writes the price of each line
/// into it. The stock is only looked at when it is made.
pub fn settle_prices(
    db: &Connection,
    session: &Session,
    input: &mut NewSale,
    when: &When,
) -> ApiResult<Vec<Settled>> {
    check_lines(&input.lines)?;
    let goods = Goods::read(db, input)?;
    let settings = Settings::ask(db, session.shop()?, input.customer_id)?.one()?;
    let anyone = session.with(&[Right::TypePrices]);
    let mut priced = Vec::with_capacity(input.lines.len());
    let mut settled = Vec::with_capacity(input.lines.len());
    for line in &input.lines {
        let code = (goods.codes)
            .get(&line.product_id)
            .ok_or_else(|| ApiError::unknown_product(line.product_id))?;
        let prices = goods.prices.get(&line.product_id);
        let found = price(&anyone, input, &settings, line, code, prices, when)?;
        code.holder.pieces(line.qty)?;
        settled.push(Settled {
            listed: line.foc || is_listed(prices, line.product_id, found.unit_price, when),
            full: found.full(when),
        });
        priced.push(found);
    }
    add_up(input, &priced)?;
    for (line, found) in input.lines.iter_mut().zip(&priced) {
        line.unit_price_cents = Some(found.unit_price);
        line.price_level = found.level.or(line.price_level);
    }
    Ok(settled)
}

/// Whether a line has a price that is neither agreed nor on the list now, as posting it finds.
pub fn has_typed_price(db: &Connection, input: &NewSale, when: &When) -> ApiResult<bool> {
    let products: Vec<i64> = input.lines.iter().map(|line| line.product_id).collect();
    let lists = products::price_lists(products::ask_prices(db, &products)?)?;
    Ok(input.lines.iter().any(|line| {
        let prices = lists.get(&line.product_id);
        let known = |price| is_listed(prices, line.product_id, price, when);
        !line.foc && !line.unit_price_cents.is_some_and(known)
    }))
}

fn is_listed(prices: Option<&BTreeMap<i64, i64>>, product: i64, price: i64, when: &When) -> bool {
    prices.is_some_and(|prices| prices.values().any(|it| *it == price))
        || when.agreed(product, price).is_some()
}

/// Finds the price of a line and checks that this person may ask it.
fn price(
    session: &Session,
    sale: &NewSale,
    settings: &Settings,
    line: &NewSaleLine,
    code: &Code,
    prices: Option<&BTreeMap<i64, i64>>,
    when: &When,
) -> ApiResult<Priced> {
    let product = line.product_id;
    let qty = money::check_qty(line.qty)?;
    if !code.active && !when.over && !when.had.contains(&product) {
        return Err(ApiError::invalid("product_off_sale").with(json!({ "product_id": product })));
    }
    let at = |level: i64| prices.and_then(|prices| prices.get(&level)).copied();
    let asked = line.price_level.or(sale.price_level);
    let mut level = asked
        .or(settings.customer_level)
        .unwrap_or(settings.shop_level);
    let mut list_price = at(level);
    if list_price.is_none() && asked.is_none() {
        // Not every product has a price at the customer's level.
        level = settings.shop_level;
        list_price = at(level);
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
    let listed = is_listed(prices, product, unit_price, when);
    if !line.foc && !listed && !when.over && !session.may(Right::TypePrices) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "price_not_allowed")
            .with(json!({ "product_id": product })));
    }
    Ok(Priced {
        product,
        holder: code.holder,
        qty,
        list_price,
        unit_price,
        level: (list_price == Some(unit_price)).then_some(level),
        amount: line_amount(product, qty, unit_price, line.discount_cents, line.foc)?,
        discount: line.discount_cents,
        foc: line.foc,
    })
}

// Once the counter is taken every other till at the same shop waits for
// this transaction. Send the whole priced sale before taking it. As in
// ask_numbers, lock counters in kind order and skip receipts on credit.
// RETURNING passes generated ids directly to dependants. Neither the order
// of RETURNING nor consecutive ids can be assumed with concurrent tills.
static SAVE_SALE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH taken AS (
            INSERT INTO counters AS c (shop_id, kind, last)
            SELECT $1, kind, count FROM (VALUES ('R', $24::BIGINT), ('S', 1)) w(kind, count)
            WHERE count > 0 ORDER BY kind
            ON CONFLICT (shop_id, kind) DO UPDATE SET last = c.last + excluded.last
            RETURNING kind, last
         ), numbers AS (
            SELECT w.kind, n, {NUMBER} AS number
            FROM taken w JOIN shops s ON s.id = $1
            CROSS JOIN LATERAL GENERATE_SERIES(
                CASE WHEN w.kind = 'R' THEN w.last - $24 + 1 ELSE w.last END, w.last) n
         ), sold AS (
            INSERT INTO sales (number, shop_id, customer_id, user_id, business_date, created_at,
                               total_cents, paid_cents, discount_cents, remark, salesperson_id,
                               credited_cents)
            SELECT number, $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $25
            FROM numbers WHERE kind = 'S'
            RETURNING id, number
         ), lines AS (
            INSERT INTO sale_lines (sale_id, product_id, qty, list_price_cents, unit_price_cents,
                                    amount_cents, cost_cents, price_level, discount_cents,
                                    voucher_discount_cents, foc, stock_product_id, units)
            SELECT sold.id, l.product, l.qty, l.list_price, l.unit_price, l.amount - l.share, l.cost,
                   l.level, l.discount, l.share, l.foc, l.holder, l.units
            FROM sold CROSS JOIN UNNEST($11::BIGINT[], $12::BIGINT[], $13::BIGINT[], $14::BIGINT[],
                    $15::BIGINT[], $16::BIGINT[], $17::BIGINT[], $18::BIGINT[], $19::BIGINT[],
                    $20::BOOLEAN[], $21::BIGINT[], $22::BIGINT[]) WITH ORDINALITY
                 AS l(product, qty, list_price, unit_price, amount, share, cost, level, discount,
                      foc, holder, units, place)
            ORDER BY l.place
            RETURNING id, sale_id, COALESCE(stock_product_id, product_id) AS holder,
                      qty * units AS pieces, cost_cents
         ), placed AS (
            SELECT l.*, ROW_NUMBER() OVER (ORDER BY id) AS place FROM lines l
         ), moved AS (
            INSERT INTO stock_moves (shop_id, product_id, business_date, kind, ref_id, line_id,
                                     qty, value_cents, user_id, created_at, estimated_cents,
                                     cost_unknown)
            SELECT $1, holder, $4, 'sale', sale_id, id, -pieces, -cost_cents, $3, $23,
                   ($26::BIGINT[])[place], ($27::BOOLEAN[])[place]
            FROM placed ORDER BY id
         )
         SELECT sold.id, sold.number, r.number
         FROM sold LEFT JOIN numbers r ON r.kind = 'R' ORDER BY r.n"
    )
});

static RECEIPT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO receipts (number, shop_id, sale_id, user_id, business_date, amount_cents, method_id)
         VALUES ($1, $2, $3, $4, $5, $6, {})",
        cash::method("$7")
    )
});

fn record_receipt(
    db: &Connection,
    session: &Session,
    number: &str,
    sale: i64,
    method: Option<i64>,
    amount: i64,
    date: &str,
) -> ApiResult<()> {
    db.later(
        &RECEIPT,
        params![
            number,
            session.shop()?,
            sale,
            session.user_id,
            date,
            amount,
            method
        ],
    )?;
    Ok(())
}

/// Keeps what the customer of a sale owes as it is. A sale never changes its customer.
pub fn lock_buyer(db: &Connection, sale: i64) -> ApiResult<()> {
    lock_buyers(db, sale, None)
}

/// The same together with another customer.
pub fn lock_buyers(db: &Connection, sale: i64, other: Option<i64>) -> ApiResult<()> {
    let sql = "SELECT customer_id FROM sales WHERE id = $1";
    let buyer: Option<Option<i64>> = db.query_opt(sql, [sale], |row| row.get(0))?;
    let buyers: Vec<i64> = buyer.flatten().into_iter().chain(other).collect();
    if !buyers.is_empty() {
        lock::customers(db, &buyers)?;
    }
    Ok(())
}

/// Whose sales, returns and receipts this person is limited to.
pub fn only_own(session: &Session) -> Option<i64> {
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
    /// What returns took off it.
    credited: i64,
    discount: i64,
    remark: Option<String>,
    user_id: i64,
    shop_id: i64,
    created_at: i64,
    /// What the slip says, if it was sold while the server could not be reached.
    offline_number: Option<String>,
    /// Owed since before this system was used.
    old_debt: bool,
    /// How far the goods are, as JSON.
    steps: String,
    salesperson_id: Option<i64>,
    salesperson: Option<String>,
    /// The part of `credited` that the customer had paid ahead.
    from_ahead: i64,
}

/// A sale as the caller may see it. A list from just one shop can send these
/// straight to the till, without making a JSON object for every row.
#[derive(Serialize)]
struct ShownSale<'a> {
    id: i64,
    number: &'a str,
    customer_id: Option<i64>,
    customer: Option<&'a str>,
    customer_phone: Option<&'a str>,
    sold_by: Option<&'a str>,
    remark: Option<&'a str>,
    date: &'a str,
    created_at: i64,
    subtotal_cents: i64,
    discount_cents: i64,
    total_cents: i64,
    returned_cents: i64,
    paid_cents: i64,
    credited_cents: i64,
    from_ahead_cents: i64,
    due_cents: i64,
    offline_number: Option<&'a str>,
    old_debt: bool,
    steps: Option<Value>,
    salesperson: Option<&'a str>,
    salesperson_id: Option<i64>,
}

#[derive(Serialize)]
struct Listed<'a> {
    #[serde(flatten)]
    sale: ShownSale<'a>,
    shop_id: i64,
    shop: &'a str,
}

impl Sale {
    const SELECT: &str = "SELECT s.id, s.number, s.customer_id, c.name, s.business_date,
                                 s.total_cents, s.returned_cents, s.paid_cents, c.phone, u.username, s.discount_cents,
                                 s.remark, s.user_id, s.shop_id, s.created_at, o.number, s.credited_cents,
                                 s.old_debt,
                                 (SELECT COALESCE(JSON_AGG(JSON_BUILD_OBJECT('id', t.id, 'step', t.step,
                                      'marked_at', t.marked_at, 'marked_by', m.username) ORDER BY t.id), '[]')
                                  FROM sale_steps t JOIN users m ON m.id = t.marked_by
                                  WHERE t.sale_id = s.id AND t.taken_back_at IS NULL)::TEXT,
                                 s.salesperson_id, w.name,
                                 COALESCE((SELECT a.amount_cents FROM ahead_uses a WHERE a.sale_id = s.id), 0)
                          FROM sales s JOIN users u ON u.id = s.user_id LEFT JOIN customers c ON c.id = s.customer_id
                              LEFT JOIN offline_sales o ON o.sale_id = s.id
                              LEFT JOIN people w ON w.id = s.salesperson_id";

    fn from_row(row: &Row) -> db::Result<Self> {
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
            created_at: row.get(14)?,
            offline_number: row.get(15)?,
            credited: row.get(16)?,
            old_debt: row.get(17)?,
            steps: row.get(18)?,
            salesperson_id: row.get(19)?,
            salesperson: row.get(20)?,
            from_ahead: row.get(21)?,
        })
    }

    fn due(&self) -> i64 {
        self.total - self.paid - self.credited
    }

    fn debt(&self) -> Debt {
        Debt {
            sale: self.id,
            number: self.number.clone(),
            shop: self.shop_id,
            date: self.date.clone(),
            due: self.due(),
        }
    }

    /// How much of `rest` goes back in money when this sale is mended. Money ahead or the goods of
    /// other sales may have paid for it. That was never money for this sale, so it stays for what
    /// the customer buys next.
    fn refund_of(&self, db: &Connection, rest: i64) -> ApiResult<i64> {
        if self.customer_id.is_none() {
            return Ok(rest);
        }
        let handed: i64 = db.query_one(
            "SELECT COALESCE(SUM(refund_cents), 0)::BIGINT FROM sale_returns WHERE sale_id = $1",
            [self.id],
            |row| row.get(0),
        )?;
        Ok(rest.min((self.paid - handed).max(0)))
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

    fn shown(&self, session: &Session) -> ShownSale<'_> {
        let open = !self.is_closed_to(session);
        ShownSale {
            id: self.id,
            number: &self.number,
            customer_id: self.customer_id,
            customer: self.customer.as_deref(),
            customer_phone: self.customer_phone.as_deref(),
            sold_by: open.then_some(&self.sold_by),
            remark: self.remark.as_deref(),
            date: &self.date,
            created_at: self.created_at,
            subtotal_cents: self.total + self.discount,
            discount_cents: self.discount,
            total_cents: self.total,
            returned_cents: self.returned,
            paid_cents: self.paid,
            credited_cents: self.credited,
            from_ahead_cents: self.from_ahead,
            due_cents: self.due(),
            offline_number: self.offline_number.as_deref(),
            old_debt: self.old_debt,
            steps: open
                .then(|| serde_json::from_str(&self.steps).ok())
                .flatten(),
            salesperson: self.salesperson.as_deref().filter(|_| open),
            salesperson_id: self.salesperson_id.filter(|_| open),
        }
    }

    fn json(&self, session: &Session) -> Value {
        json!(self.shown(session))
    }

    /// A sale outside what the caller may see looks the same as one that does not exist.
    fn visible(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        // Only staff have a history limit. For them the shop is known before
        // looking at the voucher, and must match in the same query.
        let shop = if session.is_owner() {
            None
        } else {
            Some(session.shop().map_err(|_| ApiError::not_found())?)
        };
        let from = match shop {
            Some(shop) => session.earliest_visible(db, shop)?,
            None => clock::FIRST_DAY.to_owned(),
        };
        let sql = format!(
            "{} WHERE s.id = $1 AND s.business_date >= $2
                 AND ($3::BIGINT IS NULL OR s.user_id = $3)
                 AND ($4::BIGINT IS NULL OR s.shop_id = $4)",
            Self::SELECT
        );
        db.query_opt(
            &sql,
            params![id, from, only_own(session), shop],
            Self::from_row,
        )?
        .ok_or_else(ApiError::not_found)
    }

    /// A sale of the caller's own shop, however old.
    fn own(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let sql = format!("{} WHERE s.id = $1 AND s.shop_id = $2", Self::SELECT);
        db.query_opt(&sql, [id, session.shop()?], Self::from_row)?
            .ok_or_else(ApiError::not_found)
    }

    /// A sale that can be paid for in the caller's shop.
    fn payable(db: &Connection, session: &Session, id: i64) -> ApiResult<Self> {
        let sql = format!(
            "{} WHERE s.id = $1 AND (s.shop_id = $2
                 OR (SELECT takes_all_payments FROM shops WHERE id = $2))",
            Self::SELECT
        );
        db.query_opt(&sql, [id, session.shop()?], Self::from_row)?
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

/// What somebody who wants to have a sale corrected has to know about it.
pub struct Mended {
    pub number: String,
    pub shop: i64,
    pub date: String,
    pub salesperson: Option<i64>,
    pub customer: Option<i64>,
}

/// A sale that the caller may see and that has goods.
pub fn to_mend(db: &Connection, session: &Session, id: i64) -> ApiResult<Mended> {
    check_sent(db, session, id)?;
    mended(db, id)
}

pub fn mended(db: &Connection, id: i64) -> ApiResult<Mended> {
    Ok(db.query_one(
        "SELECT number, shop_id, business_date, salesperson_id, customer_id FROM sales
         WHERE id = $1",
        [id],
        |row| {
            Ok(Mended {
                number: row.get(0)?,
                shop: row.get(1)?,
                date: row.get(2)?,
                salesperson: row.get(3)?,
                customer: row.get(4)?,
            })
        },
    )?)
}

/// What goods would be worth now that come back to mend their sale.
#[derive(Default)]
pub struct Mending {
    pub total: i64,
    /// How much of it would go back in money, and how much would stay as money ahead.
    pub refund: i64,
    pub kept: i64,
}

/// What `post_linked_return` would work out for these lines. `None` when some of them came back
/// since somebody looked.
pub fn would_refund(
    db: &Connection,
    sale_id: i64,
    lines: &[LinkedLine],
) -> ApiResult<Option<Mending>> {
    let sql = format!("{} WHERE s.id = $1", Sale::SELECT);
    let sale = db.query_one(&sql, [sale_id], Sale::from_row)?;
    let mut total = 0;
    for line in lines {
        let (sold, amount, returned, given): (i64, i64, i64, i64) = db.query_one(
            "SELECT qty, amount_cents, returned_qty,
                    (SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM sale_return_lines
                     WHERE sale_line_id = sale_lines.id)
             FROM sale_lines WHERE id = $1 AND sale_id = $2",
            [line.sale_line_id, sale_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        if returned != line.seen_returned_qty {
            return Ok(None);
        }
        total += worth(amount, returned + line.qty, sold, given);
    }
    let rest = Credit::split(vec![sale.debt()], total).refund;
    let refund = sale.refund_of(db, rest)?;
    Ok(Some(Mending {
        total,
        refund,
        kept: rest - refund,
    }))
}

/// Refuses a sale that the caller may not see, or that has no goods that could be sent.
pub fn check_sent(db: &Connection, session: &Session, id: i64) -> ApiResult<()> {
    match Sale::visible(db, session, id)?.old_debt {
        true => Err(ApiError::invalid("nothing_sold")),
        false => Ok(()),
    }
}

/// Finds one older sale by the number on the customer's receipt, to take goods back.
pub async fn find_for_return(
    State(app): State<App>,
    session: Session,
    Path(number): Path<String>,
) -> ApiResult<impl IntoResponse> {
    session.require(Right::TakeReturns)?;
    let lookups = app.lookups.clone();
    app.db
        .read(move |db| {
            let id = db
                .query_opt(
                    "SELECT id FROM sales WHERE number = $1
                     UNION ALL SELECT sale_id FROM offline_sales WHERE number = $1",
                    [text::code(&number).to_uppercase()],
                    |row| row.get(0),
                )?
                .ok_or_else(ApiError::not_found)?;
            let sale = Sale::returnable(db, &session, id)?;
            if sale.is_closed_to(&session) {
                // Numbers run in order, so without a limit this would show a whole day.
                lookups.count(session.user_id)?;
            }
            with_lines(db, &session, &sale)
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
    caller: Caller,
    Query(filter): Query<Filter>,
) -> ApiResult<Response> {
    app.db
        .read_or_list(filter.takes_long(), move |db| {
            let session = caller.ask(db)?.done()?;
            let shop = session.shop_or_all(filter.shop_id)?;
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?;
            let to = checked_date(filter.to.as_deref(), today)?;
            let older = Before::beside(Side::Sales, false, &session, &filter);
            let mixed = Mixed::start(db, "sales", older.map(Before::table), to.clone(), filter.before_id, filter.before_old)?;
            if filter.unfiltered() && only_own(&session).is_none() {
                let read = |row: &Row| Ok((Sale::from_row(row)?, row.get::<String>(22)?));
                let most = filter.most();
                let sales = if let Some(shop) = shop {
                    let from = from.max(session.earliest_visible(db, shop)?);
                    // A bounded index walk with no optional search predicates.
                    // Reuse its plan and get the shop name in the same trip.
                    db.keep_plans();
                    let sql = format!(
                        "SELECT v.*, h.name FROM shops h CROSS JOIN LATERAL (
                            {} WHERE s.shop_id = h.id AND s.business_date >= $2
                              AND (s.business_date, s.id) < ($3, $4)
                            ORDER BY s.business_date DESC, s.id DESC LIMIT {most}
                         ) v WHERE h.id = $1 ORDER BY v.business_date DESC, v.id DESC",
                        Sale::SELECT
                    );
                    db.ask(&sql, params![shop, from, mixed.day, mixed.new], read)?.all()?
                } else {
                    let sql = history::across_shops_sql("sales", Sale::SELECT, "s", most);
                    db.ask(&sql, params![from, mixed.day, mixed.new], read)?.all()?
                };
                let page: Vec<_> = sales.iter().map(|(sale, shop)| Listed {
                    sale: sale.shown(&session),
                    shop_id: sale.shop_id,
                    shop,
                }).collect();
                return Ok(Json(page).into_response());
            }
            let shops = history::shops(db, &session, filter.shop_id)?;
            let asked = filter.condition(
                &["s.number", "o.number", "c.search_text", "c.phone", "s.remark"],
                Some("s.total_cents"),
                Some("s.paid_cents + s.credited_cents < s.total_cents"),
                With::Customer("s.customer_id = $6"),
            )?;
            let most = filter.most();
            let once = Before::not_shown(older);
            let among = history::among(db, history::Money::Owed, &filter, &from)?;
            let only = among.as_ref().map_or("", |_| "AND s.id = ANY($9)");
            let sql = format!(
                "{} WHERE s.shop_id = $1 AND s.business_date >= $2 AND {once} {only}
                   AND (s.business_date, s.id) < ($3, $4) AND ($7::BIGINT IS NULL OR s.user_id = $7) AND {asked}
                 ORDER BY s.business_date DESC, s.id DESC LIMIT {most}",
                Sale::SELECT
            );
            let read = |shop, from: &str| -> ApiResult<Vec<Sale>> {
                let own = only_own(&session);
                let (typed, party) = (filter.typed(), filter.party());
                Ok(match &among {
                    Some(ids) => db.query(&sql, params![shop, from, mixed.day, mixed.new, typed, party, own, to, ids], Sale::from_row)?,
                    None => db.query(&sql, params![shop, from, mixed.day, mixed.new, typed, party, own, to], Sale::from_row)?,
                })
            };
            // Already ordered and limited by the database. Only a mix of shops or
            // old and new vouchers needs to be sorted together.
            if let [(shop, name)] = shops.as_slice() && older.is_none() {
                let from = from.max(session.earliest_visible(db, *shop)?);
                let sales = read(*shop, &from)?;
                let page: Vec<_> = sales.iter().map(|sale| Listed {
                    sale: sale.shown(&session),
                    shop_id: *shop,
                    shop: name,
                }).collect();
                return Ok(Json(page).into_response());
            }
            history::newest(shops, most, |shop| {
                let from = from.clone().max(session.earliest_visible(db, shop)?);
                let mut rows: Vec<_> = read(shop, &from)?.iter().map(|sale| sale.json(&session)).collect();
                if let Some(older) = older {
                    rows.extend(older.list(db, shop, &from, &mixed, &filter)?);
                }
                Ok(rows)
            }).map(IntoResponse::into_response)
        })
        .await
}

#[derive(Deserialize)]
pub struct Buyer {
    customer_id: Option<i64>,
}

/// Where in the history of the stock this shop's sales from this day on begin: none of them has
/// an earlier movement. `None` if there are no such sales.
///
/// A shop's sales wait for each other from before a sale gets its id until it is saved
/// (`ask_numbers` in `post_sale`), so the one with the lowest id also has the earliest
/// movements. Its date tells less, because a sale made offline can arrive days later. So this
/// takes the lowest id of each day, which is one step in the index, and the lowest of those.
fn first_sold(db: &Connection, shop: i64, from: &str) -> ApiResult<Option<i64>> {
    // Without OFFSET, PostgreSQL may look for the lowest number by reading all movements.
    Ok(db.query_one(
        "WITH RECURSIVE days AS (
             (SELECT business_date, id FROM sales
              WHERE shop_id = $1 AND business_date >= $2 AND NOT old_debt
              ORDER BY business_date, id LIMIT 1)
             UNION ALL
             SELECT next.business_date, next.id FROM days d CROSS JOIN LATERAL (
                 SELECT business_date, id FROM sales
                 WHERE shop_id = $1 AND business_date > d.business_date AND NOT old_debt
                 ORDER BY business_date, id LIMIT 1) next)
         SELECT MIN(id) FROM (SELECT id FROM stock_moves WHERE kind = 'sale'
                              AND ref_id = (SELECT MIN(id) FROM days) OFFSET 0) moved",
        params![shop, from],
        |row| row.get(0),
    )?)
}

/// The latest sales of one product in the caller's shop, or in every shop, to see what it went
/// for before.
pub async fn recent_of_product(
    State(app): State<App>,
    session: Session,
    Path(product): Path<i64>,
    Query(buyer): Query<Buyer>,
    Query(shops): Query<Shops>,
) -> ApiResult<Json<Value>> {
    // The owner sees all days, so a customer who never bought it means reading its whole history.
    let long = shops.with_old || session.is_owner() && buyer.customer_id.is_some();
    app.db
        .read_or_list(long, move |db| {
            let scope = shops.scope(db, &session)?;
            let (shop_name, most) = (scope.shop_name, history::entered(shops.with_old));
            let holder = Holder::of(db, product)?;
            let codes = match holder.id == product {
                true => "m.product_id = $1 AND $5 = $1",
                // Older sales may be from before the codes were linked.
                false => "m.product_id IN ($1, $5)",
            };
            // Often there are no 30 in the days or among the vouchers that this person may see.
            let first = match scope.shop {
                Some(shop) if !session.is_owner() => first_sold(db, shop, &scope.earliest)?,
                _ => Some(0),
            };
            let mut before = match shops.with_old && Side::Sales.check(&session).is_ok() {
                true => old_sales::recent_sales(db, product, &scope, buyer.customer_id)?,
                false => Vec::new(),
            };
            let Some(first) = first else {
                return Ok(Json(Value::Array(before)));
            };
            db.plan_each_time();
            // Read from the newest back, so a busy product's old sales are not touched.
            // PostgreSQL takes l.product_id = $1 for a rare match, although only linked codes can
            // differ, and would read them all. The CASE keeps it from guessing.
            let mut rows: Vec<Value> = db.query(
                &format!(
                    "SELECT v.id AS sale_id, v.number, v.business_date AS date, v.created_at,
                            v.total_cents, c.name AS customer, l.qty, l.unit_price_cents,
                            l.foc{shop_name}
                     FROM stock_moves m JOIN sales v ON v.id = m.ref_id
                     JOIN sale_lines l ON l.id = m.line_id
                     LEFT JOIN customers c ON c.id = v.customer_id
                     WHERE {codes} AND m.kind = 'sale' AND ($2::BIGINT IS NULL OR m.shop_id = $2)
                       AND CASE WHEN l.product_id = $1 THEN TRUE ELSE FALSE END
                       AND m.business_date >= $3 AND ($4::BIGINT IS NULL OR v.customer_id = $4)
                       AND ($6::BIGINT IS NULL OR v.user_id = $6) AND m.id >= $7
                     ORDER BY m.id DESC LIMIT {most}"
                ),
                params![
                    product,
                    scope.shop,
                    scope.earliest,
                    buyer.customer_id,
                    holder.id,
                    only_own(&session),
                    first
                ],
                object,
            )?;
            if shops.with_old {
                rows.append(&mut before);
                rows = history::by_day(rows, RECENT);
            }
            Ok(Json(Value::Array(rows)))
        })
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    show_for(&app, Caller::Known(session), id).await
}

async fn show_for(app: &App, caller: Caller, id: i64) -> ApiResult<history::Voucher> {
    app.db
        .read(move |db| {
            // Check the current session again after posting, in the same
            // snapshot as the voucher. A retry may be from another till.
            db.keep_plans();
            let session = caller.ask(db)?.done()?;
            with_lines(db, &session, &Sale::visible(db, &session, id)?)
        })
        .await
}

fn with_lines(db: &Connection, session: &Session, sale: &Sale) -> ApiResult<history::Voucher> {
    let payments = db.ask(
        "SELECT r.id, r.number, r.business_date AS date, r.method_id, m.name AS method,
                p.amount_cents, r.amount_cents AS receipt_cents
         FROM receipt_parts p JOIN receipts r ON r.id = p.receipt_id
         JOIN payment_methods m ON m.id = r.method_id
         WHERE p.sale_id = $1 AND NOT r.voided ORDER BY r.id",
        [sale.id],
        object,
    )?;
    let credits = if session.may(Right::CollectDebts) {
        Some(db.ask(
            "SELECT v.id AS return_id, v.number, v.business_date AS date, c.amount_cents
         FROM sale_credits c JOIN sale_returns v ON v.id = c.return_id
         WHERE c.sale_id = $1 ORDER BY v.id",
            [sale.id],
            object,
        )?)
    } else {
        None
    };
    let mut result = sale.json(session);
    // Queue the small related reads first so they travel with the item query.
    let items = history::Items::read(
        db,
        "SELECT l.id, l.product_id, p.code, p.name, p.product_group AS \"group\", p.subgroup,
                    p.sale_unit AS unit, l.qty, l.price_level, l.unit_price_cents, l.foc,
                    l.discount_cents, l.voucher_discount_cents, l.returned_qty,
                    l.amount_cents + l.voucher_discount_cents AS amount_cents,
                    l.amount_cents - (SELECT COALESCE(SUM(b.amount_cents), 0)::BIGINT
                        FROM sale_return_lines b WHERE b.sale_line_id = l.id) AS refundable_cents
             FROM sale_lines l JOIN products p ON p.id = l.product_id
             WHERE l.sale_id = $1 ORDER BY l.id",
        sale.id,
    )?;
    let mut payments = payments.all()?;
    if let Some(credits) = credits {
        result["credits"] = Value::Array(credits.all()?);
    } else {
        // The rest of a payment may be for sales that they do not see.
        for payment in payments.iter_mut().filter_map(Value::as_object_mut) {
            payment.remove("receipt_cents");
        }
    }
    result["payments"] = Value::Array(payments);
    items.finish(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewReceipt {
    amount_cents: i64,
    /// What was still owed when they looked.
    seen_due_cents: i64,
    /// How it was paid. Left out: in cash.
    method_id: Option<i64>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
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
    let sent = Sent::new(&headers, &route, session.shop().ok(), &body)?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::CollectDebts)?;
        lock_buyer(db, id)?;
        lock::keep_links(db)?;
        lock::row(db, "sales", id)?;
        let sale = Sale::payable(db, session, id)?;
        if sale.is_closed_to(session) {
            lookups.check(session.user_id)?;
        }
        let amount = money::check_cents(input.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        if input.seen_due_cents != sale.due() {
            let error = ApiError::conflict("due_changed");
            let detail = json!({ "seen_due_cents": sale.due() });
            return Err(sale.refuse(session, &lookups, error, detail));
        }
        if amount > sale.due() {
            let error = ApiError::invalid("paid_more_than_due");
            let detail = json!({ "due_cents": sale.due() });
            return Err(sale.refuse(session, &lookups, error, detail));
        }
        let shop = session.shop()?;
        let date = clock::text(clock::today());
        let number = next_number(db, shop, "R")?;
        lock::days(db, &[(sale.shop_id, &sale.date), (shop, &date)])?;
        db.execute(
            "UPDATE sales SET paid_cents = paid_cents + $2 WHERE id = $1",
            [id, amount],
        )?;
        record_receipt(db, session, &number, id, input.method_id, amount, &date)?;
        photos::attach_to_number(db, session, Kind::Receipt, &number, &input.photos)?;
        Did::new("receipt")
            .numbered(&number)
            .about(sale.customer_id.map(Name::Customer))
            .worth(amount)
            .with("sales", vec![sale.number.as_str()])
            .save(db, session)?;
        Ok(json!({ "number": number, "due_cents": sale.due() - amount }))
    };
    sent.post_with_reply(&app, session, work, move |db, session, _| {
        session.require(Right::CollectDebts)?;
        Sale::payable(db, session, id).map(|_| ())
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
        /// How money is given back. Left out: in cash.
        refund_method_id: Option<i64>,
        /// What the screen said would be left to hand out.
        seen_refund_cents: Option<i64>,
        /// Mends a sale that was typed wrong today, and leaves the customer's other debts alone.
        #[serde(default)]
        only_this_sale: bool,
        /// The customer leaves what would be handed out with the shop, for the next time.
        #[serde(default)]
        keep_rest: bool,
    },
    /// Goods without a voucher. The price must be given, and the customer if there is one.
    Unlinked {
        customer_id: Option<i64>,
        lines: Vec<UnlinkedLine>,
        refund_method_id: Option<i64>,
        seen_refund_cents: Option<i64>,
        /// There is no sale, so it can only be false.
        #[serde(default)]
        only_this_sale: bool,
        #[serde(default)]
        keep_rest: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkedLine {
    pub sale_line_id: i64,
    pub qty: i64,
    /// How many had come back when they looked.
    pub seen_returned_qty: i64,
    /// Goes to the broken goods instead of back into stock.
    #[serde(default)]
    pub broken: bool,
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

/// How money goes back to the customer.
pub struct Refund {
    pub method: Option<i64>,
    /// How much the person at the counter was told it would be.
    pub seen: Option<i64>,
    /// Comes off what is owed for the sale of the goods, and off no other.
    pub only_this_sale: bool,
    /// Stays with the shop for what the customer buys next.
    pub keep_rest: bool,
    /// Somebody trusted looked at it then, so the last one also works after the day of the sale.
    pub allowed: Option<Moment>,
}

struct ReturnLine {
    sale_line: Option<i64>,
    product: i64,
    qty: i64,
    /// Where the goods go, and how many pieces each one is.
    holder: Holder,
    amount: i64,
    /// Known for goods from a sale. Otherwise worked out as the goods go in.
    goods: Option<Layers>,
    /// Those of them that were never there when they were sold, and what they were taken to cost.
    own: Cost,
    /// Sold before anybody entered a cost. True if nothing was like them either.
    estimated: Option<bool>,
    broken: bool,
}

/// What goods that come back are worth, when `after` of the `sold` ones are back with them and
/// `given` was paid for those before.
pub fn worth(amount: i64, after: i64, sold: i64, given: i64) -> i64 {
    (money::share_kyat(amount, after, sold) - given).max(0)
}

pub async fn give_back(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewReturn = parse(&body)?;
    if let NewReturn::Unlinked {
        only_this_sale: true,
        ..
    } = input
    {
        return Err(
            ApiError::invalid("invalid_request").with("only_this_sale needs sale_id".into())
        );
    }
    // The customer's other debts would take it at once, and they are to stay as they are.
    if let NewReturn::Linked {
        only_this_sale: true,
        keep_rest: true,
        ..
    } = input
    {
        return Err(ApiError::invalid("invalid_request")
            .with("keep_rest does not go with only_this_sale".into()));
    }
    let lookups = app.lookups.clone();
    let sees_debts = session.may(Right::CollectDebts);
    let Json(mut answer) = post_once(
        &app,
        session,
        &headers,
        "return",
        body,
        move |db, session| match &input {
            NewReturn::Linked {
                sale_id,
                lines,
                refund_method_id,
                seen_refund_cents,
                only_this_sale,
                keep_rest,
            } => {
                let refund = Refund {
                    method: *refund_method_id,
                    seen: *seen_refund_cents,
                    only_this_sale: *only_this_sale,
                    keep_rest: *keep_rest,
                    allowed: None,
                };
                told(
                    db,
                    session,
                    post_linked_return(db, session, &lookups, *sale_id, lines, refund)?,
                )
            }
            NewReturn::Unlinked {
                customer_id,
                lines,
                refund_method_id,
                seen_refund_cents,
                keep_rest,
                ..
            } => {
                let refund = Refund {
                    method: *refund_method_id,
                    seen: *seen_refund_cents,
                    only_this_sale: false,
                    keep_rest: *keep_rest,
                    allowed: None,
                };
                told(
                    db,
                    session,
                    post_unlinked_return(db, session, &lookups, *customer_id, lines, refund)?,
                )
            }
        },
    )
    .await?;
    // The stored answer has them, and a colleague can ask for it again.
    if let (false, Some(fields)) = (sees_debts, answer.as_object_mut()) {
        fields.remove("credits");
    }
    Ok(Json(answer))
}

/// Locks the stock these lines were sold from and the stock they go back to, with that of
/// `products`. A purchase being voided changes what the goods cost, so this comes before
/// reading it. Returns where each line goes, and how many pieces one of its units is there.
pub fn lock_return_stock(
    db: &Connection,
    sale_id: i64,
    lines: &[LinkedLine],
    mut products: Vec<i64>,
) -> ApiResult<HashMap<i64, Holder>> {
    let ids: Vec<i64> = lines.iter().map(|line| line.sale_line_id).collect();
    let sold: Vec<(i64, i64, Option<i64>)> = db.query(
        "SELECT l.id, COALESCE(l.stock_product_id, l.product_id), m.id
         FROM sale_lines l LEFT JOIN stock_moves m
           ON m.kind = 'sale' AND m.ref_id = l.sale_id AND m.line_id = l.id
         WHERE l.sale_id = $1 AND l.id = ANY($2)",
        params![sale_id, ids],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let mut places = HashMap::new();
    for (line, product, movement) in sold {
        let place = match movement {
            Some(movement) => links::back_to(db, product, movement, 0)?,
            None => Holder::of(db, product)?,
        };
        products.extend([product, place.id]);
        places.insert(line, place);
    }
    lock::stock(db, products)?;
    Ok(places)
}

pub fn post_linked_return(
    db: &Connection,
    session: &Session,
    lookups: &Lookups,
    sale_id: i64,
    lines: &[LinkedLine],
    refund: Refund,
) -> ApiResult<(Value, Did)> {
    session.require(Right::TakeReturns)?;
    check_lines(lines)?;
    lock_buyer(db, sale_id)?;
    lock::keep_links(db)?;
    lock::row(db, "sales", sale_id)?;
    let sale = Sale::returnable(db, session, sale_id)?;
    if sale.is_closed_to(session) {
        lookups.check(session.user_id)?;
    }
    if refund.only_this_sale && refund.allowed.is_none() && sale.date != clock::text(clock::today())
    {
        return Err(ApiError::conflict("too_late"));
    }
    let places = lock_return_stock(db, sale_id, lines, Vec::new())?;
    let ids: Vec<i64> = lines.iter().map(|line| line.sale_line_id).collect();
    let mut early = crate::costs::early_costs(db, sale_id, sale.shop_id, &ids)?;
    let mut returned: Vec<ReturnLine> = Vec::with_capacity(lines.len());
    for line in lines {
        let qty = money::check_qty(line.qty)?;
        let (product, sold, amount, cost, before, given, from, estimated): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            Holder,
            Option<bool>,
        ) = db
            .query_opt(
                "SELECT product_id, qty, amount_cents,
                        COALESCE((SELECT cost_cents FROM right_costs WHERE sale_line_id = id),
                                 cost_cents),
                        returned_qty,
                        (SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM sale_return_lines
                         WHERE sale_line_id = sale_lines.id),
                        COALESCE(stock_product_id, product_id), units,
                        (SELECT cost_unknown FROM stock_moves m
                         WHERE m.kind = 'sale' AND m.ref_id = sale_lines.sale_id
                           AND m.line_id = sale_lines.id AND m.estimated_cents IS NOT NULL)
                 FROM sale_lines WHERE id = $1 AND sale_id = $2",
                [line.sale_line_id, sale_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        Holder {
                            id: row.get(6)?,
                            units: row.get(7)?,
                        },
                        row.get(8)?,
                    ))
                },
            )?
            .ok_or_else(ApiError::not_found)?;
        // Whole and broken goods of one line come on two lines of the return.
        let here = returned
            .iter()
            .filter(|it| it.sale_line == Some(line.sale_line_id));
        let earlier = before - here.map(|it| it.qty).sum::<i64>();
        if line.seen_returned_qty != earlier {
            let error = ApiError::conflict("returned_changed");
            let detail = json!({ "sale_line_id": line.sale_line_id, "seen_returned_qty": earlier });
            return Err(sale.refuse(session, lookups, error, detail));
        }
        // Goods go back to the stock they came from. If that code became a packing code
        // since then, they go to the pieces that its goods became.
        let now = places
            .get(&line.sale_line_id)
            .ok_or_else(ApiError::not_found)?;
        if qty > sold - before {
            let error = ApiError::conflict("returned_more_than_sold");
            let detail = json!({ "sale_line_id": line.sale_line_id, "returnable": sold - before });
            return Err(sale.refuse(session, lookups, error, detail));
        }
        db.execute(
            "UPDATE sale_lines SET returned_qty = returned_qty + $2 WHERE id = $1",
            [line.sale_line_id, qty],
        )?;
        let here = returned
            .iter()
            .filter(|it| it.sale_line == Some(line.sale_line_id));
        let given = given + here.map(|it| it.amount).sum::<i64>();
        let after = before + qty;
        let holder = Holder {
            id: now.id,
            units: now.pieces(from.units)?,
        };
        let (mut own, mut goods) = match early.get_mut(&from.id) {
            Some(sales) if !line.broken => sales.returned(
                line.sale_line_id,
                (sold * from.units, cost),
                before * from.units,
                qty * from.units,
            ),
            _ => (
                (0, 0),
                Layers::one(
                    qty * from.units,
                    money::share(cost, after, sold) - money::share(cost, before, sold),
                ),
            ),
        };
        if now.id != from.id {
            // A pack returned as pieces can cover another line on this same return.
            own = (0, 0);
            goods = Layers::one(holder.pieces(qty)?, goods.value());
            if !line.broken
                && let Some(sales) = early.get_mut(&now.id)
            {
                sales.cover(&goods);
            }
        }
        returned.push(ReturnLine {
            sale_line: Some(line.sale_line_id),
            product,
            qty,
            holder,
            // What all pieces so far are worth, less what was given for them, so that part
            // returns add up to the full line.
            amount: worth(amount, after, sold, given),
            goods: Some(goods),
            own,
            estimated,
            broken: line.broken,
        });
    }
    let total = money::sum(returned.iter().map(|line| line.amount))?;
    db.execute(
        "UPDATE sales SET returned_cents = returned_cents + $2 WHERE id = $1",
        [sale_id, total],
    )?;
    let from = (Some(&sale), sale.customer_id);
    save_return(db, session, from, lookups, &returned, total, refund)
}

/// Whoever may take back goods without a voucher. The owner can let everybody in a shop do it who
/// takes returns, and stop it again.
fn require_loose_return(db: &Connection, session: &Session) -> ApiResult<()> {
    if session.may(Right::TakeOldReturns) {
        return Ok(());
    }
    let open: bool = db.query_one(
        "SELECT returns_without_voucher FROM shops WHERE id = $1",
        [session.shop()?],
        |row| row.get(0),
    )?;
    session.require(if open {
        Right::TakeReturns
    } else {
        Right::TakeOldReturns
    })
}

fn post_unlinked_return(
    db: &Connection,
    session: &Session,
    lookups: &Lookups,
    customer: Option<i64>,
    lines: &[UnlinkedLine],
    refund: Refund,
) -> ApiResult<(Value, Did)> {
    require_loose_return(db, session)?;
    check_lines(lines)?;
    if let Some(customer) = customer {
        lock::customer(db, customer)?;
    }
    lock::keep_links(db)?;
    // Again, because the owner may have switched it off while this waited.
    require_loose_return(db, session)?;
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
            goods: None,
            own: (0, 0),
            estimated: None,
            broken: line.broken,
        });
    }
    let total = money::sum(returned.iter().map(|line| line.amount))?;
    save_return(
        db,
        session,
        (None, customer),
        lookups,
        &returned,
        total,
        refund,
    )
}

static RETURN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO sale_returns (number, shop_id, sale_id, customer_id, user_id, business_date,
                                   total_cents, cost_cents, refund_cents, refund_method_id, created_at,
                                   ahead_cents)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 0, $8, {}, $10, $11) RETURNING id",
        cash::method("$9")
    )
});

fn save_return(
    db: &Connection,
    session: &Session,
    (sale, customer): (Option<&Sale>, Option<i64>),
    lookups: &Lookups,
    lines: &[ReturnLine],
    total: i64,
    refund: Refund,
) -> ApiResult<(Value, Did)> {
    let shop = session.shop()?;
    let approved = refund.allowed.is_some();
    let Moment { date, at } = refund.allowed.unwrap_or_else(Moment::now);
    let holders: BTreeSet<i64> = lines.iter().map(|line| line.holder.id).collect();
    // Validate every pack before looking up any confidential valuation.
    let pieces = lines
        .iter()
        .map(|line| line.holder.pieces(line.qty))
        .collect::<ApiResult<Vec<_>>>()?;
    let mut stock = Stock::lock(db, session.user_id, &date, &[shop], holders)?;
    let ids = db.new_ids("sale_return_lines", lines.len())?;
    let number = next_number(db, shop, "RT")?;
    // The value first clears what the customer still owes. Only the rest is money back.
    let only = sale.filter(|_| refund.only_this_sale);
    let debts = match (only, customer) {
        (Some(sale), _) => vec![sale.debt()],
        (None, Some(customer)) => debts::of_customer(db, customer, shop)?,
        (None, None) => Vec::new(),
    };
    let credit = Credit::split(debts, total);
    let rest = credit.refund;
    let money = match (only, customer) {
        (Some(sale), _) => sale.refund_of(db, rest)?,
        (None, None) if refund.keep_rest => {
            return Err(ApiError::invalid("credit_needs_customer"));
        }
        (None, _) if refund.keep_rest => 0,
        (None, _) => rest,
    };
    let kept = rest - money;
    // Whoever approves a correction was told the money. At the counter they only know what is left.
    let now = if approved { money } else { rest };
    credit.expect(session, lookups, (refund.seen, now), || {
        match (only, customer) {
            (Some(sale), _) => Ok(sale.is_closed_to(session)),
            (None, Some(customer)) => debts::has_others(db, session, customer, shop),
            (None, None) => Ok(false),
        }
    })?;
    // Mending leaves the customer's other debts, but nobody has money ahead and owes something.
    let others = match (only, customer) {
        (Some(sale), Some(customer)) if kept > 0 => {
            let mut others = debts::in_shop(db, customer, shop)?;
            others.retain(|debt| debt.sale != sale.id);
            debts::clear(others, kept)
        }
        _ => Vec::new(),
    };
    credit.lock_days(db, &others, (shop, &date))?;
    let id = db.insert(
        &RETURN,
        params![
            number,
            shop,
            sale.map(|sale| sale.id),
            customer,
            session.user_id,
            date,
            total,
            money,
            refund.method,
            at,
            kept
        ],
    )?;
    credit.save(db, id)?;
    if let Some(customer) = customer.filter(|_| kept > 0) {
        ahead::add(db, customer, shop, kept)?;
        // The new sale of a correction comes first, and then the correction does this.
        if only.is_some() && !approved {
            ahead::settle(db, customer)?;
        }
    }
    // Broken goods have no stock movement that tells which links their pieces went through.
    let last_conversion: i64 = db.query_one(
        "SELECT COALESCE(MAX(id), 0) FROM product_conversions",
        (),
        |row| row.get(0),
    )?;
    let mut returned_cost = 0_i64;
    for ((line, line_id), pieces) in lines.iter().zip(ids).zip(pieces) {
        // Broken goods stay part of what the sale cost, so the shop has lost their value.
        let loose;
        let goods = match &line.goods {
            _ if line.broken => &Layers::default(),
            Some(goods) => goods,
            None => {
                // They are here, whether somebody ever entered what they cost or not.
                let value = match stock.has_known_cost(line.holder.id) {
                    true => stock.return_value(line.holder.id, pieces)?,
                    false => 0,
                };
                loose = Layers::one(pieces, value);
                &loose
            }
        };
        let cost = goods.value();
        returned_cost = returned_cost
            .checked_add(cost)
            .filter(|value| (0..=money::MAX_STOCK_CENTS).contains(value))
            .ok_or_else(|| ApiError::invalid("invalid_amount"))?;
        if !line.broken {
            let source = Source {
                shop,
                kind: "return",
                ref_id: Some(id),
                line: Some(line_id),
                adjustment: None,
            };
            match line.estimated {
                Some(unknown) => {
                    stock.put_estimated(source, line.holder.id, line.own, goods, unknown)?
                }
                None => stock.put_layers(source, line.holder.id, goods, false)?,
            }
        }
        db.execute(
            "INSERT INTO sale_return_lines (id, return_id, sale_line_id, product_id, qty, amount_cents,
                                            cost_cents, stock_product_id, units, broken, broken_left,
                                            last_conversion_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, CASE WHEN $10 THEN $5::BIGINT ELSE 0 END,
                     $11)",
            params![
                line_id,
                id,
                line.sale_line,
                line.product,
                line.qty,
                line.amount,
                cost,
                line.holder.stored(line.product),
                line.holder.units,
                line.broken,
                last_conversion
            ],
        )?;
    }
    stock.save()?;
    db.execute(
        "UPDATE sale_returns SET cost_cents = $2 WHERE id = $1",
        [id, returned_cost],
    )?;
    let mut did = Did::new("return")
        .of(id)
        .numbered(&number)
        .about(customer.map(Name::Customer))
        .worth(total)
        .with("lines", lines.len())
        .with("refund_cents", money)
        .with("ahead_cents", (kept > 0).then_some(kept))
        .with("without_voucher", sale.is_none().then_some(true))
        .unusual(Unusual::WithoutVoucher, sale.is_none());
    let broken = lines.iter().filter(|line| line.broken).count();
    did = did.with("broken", (broken > 0).then_some(broken));
    let answer = json!({ "id": id, "number": number, "total_cents": total,
                         "refund_cents": money, "ahead_cents": kept, "credits": credit.shown() });
    Ok((answer, did))
}
