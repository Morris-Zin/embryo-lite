//! Command-line jobs run on the server: import, backup and self-check.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::App;
use crate::ahead;
use crate::auth::Session;
use crate::carried;
use crate::clock;
use crate::costs;
use crate::db::{self, Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::estimates;
use crate::layers::{Cost, Layers, scale};
use crate::links::{self, Holder};
use crate::money;
use crate::old_debts::{self, Debt, Side};
use crate::old_records;
use crate::old_sales::{self, Line, Voucher};
use crate::parties::{Kind, Party, normal_phone};
use crate::products::{self, NewProduct};
use crate::sellers;
use crate::stock::{Estimate, Source, Stock};
use crate::text;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProductRow {
    code: String,
    barcode: Option<String>,
    name: String,
    brand: Option<String>,
    group: Option<String>,
    subgroup: Option<String>,
    sale_unit: String,
    purchase_unit: Option<String>,
    photo_url: Option<String>,
    units_per_purchase_unit: Option<i64>,
    price1: Option<String>,
    price2: Option<String>,
    price3: Option<String>,
    price4: Option<String>,
    price5: Option<String>,
    /// The piece code this packing code is made of, and how many pieces are in it.
    pack_of: Option<String>,
    pack_units: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PartyRow {
    name: String,
    phone: String,
    address: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StockRow {
    code: String,
    qty: i64,
    unit_cost: String,
}

/// What a customer owed for one voucher of the program that was used before, or what the shop
/// owed a supplier.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DebtRow {
    phone: String,
    /// Must fit too, because two of them can share a phone.
    name: String,
    number: String,
    date: String,
    due: String,
}

/// What a customer had paid ahead in the program that was used before.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AheadRow {
    phone: String,
    name: String,
    amount: String,
}

/// One line of a voucher of the program that was used before. What belongs to the whole voucher
/// is the same on all its lines, which follow each other.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldSaleRow {
    number: String,
    kind: String,
    date: String,
    /// Such as 16:05.
    time: Option<String>,
    /// Or the supplier, in a file of purchases.
    #[serde(alias = "supplier")]
    customer: Option<String>,
    phone: Option<String>,
    discount: Option<String>,
    other: Option<String>,
    total: String,
    paid: String,
    code: String,
    name: Option<String>,
    qty: i64,
    price: String,
    amount: String,
    cost: Option<String>,
    /// Only purchases have one.
    note: Option<String>,
}

/// Who sells a product that nobody bought here yet.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SellerRow {
    code: String,
    supplier: String,
    /// Needed only where two suppliers have one name.
    phone: Option<String>,
}

/// Refuses what a spreadsheet spoiled when it saved the file: a long number as `8.85E+12`, and
/// Burmese as question marks. Neither can be put right afterwards.
fn unspoiled<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
    for value in values {
        let power = value.split_once(['E', 'e']).is_some_and(|(start, power)| {
            start.parse::<f64>().is_ok()
                && start.starts_with(|c: char| c.is_ascii_digit())
                && power.starts_with('+')
                && power[1..].parse::<u8>().is_ok()
        });
        if power || value.contains("??") {
            return Err(format!("\"{value}\" was spoiled by a spreadsheet"));
        }
    }
    Ok(())
}

/// Reads kyat such as `1500` or `1500.50` into cents. Anything else is refused.
pub fn kyat(value: &str) -> Result<i64, String> {
    let bad = || format!("\"{value}\" is not an amount in kyat");
    let (whole, part) = value.trim().split_once('.').unwrap_or((value.trim(), "0"));
    // Commas may only separate thousands. "1,5" is a typing mistake, not 15.
    let mut groups = whole.split(',');
    let first = groups.next().unwrap_or_default().len();
    if whole.contains(',') && (!(1..=3).contains(&first) || groups.any(|group| group.len() != 3)) {
        return Err(bad());
    }
    let whole = whole.replace(',', "");
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(&whole) || !digits(part) || part.trim_end_matches('0').len() > 2 {
        return Err(bad());
    }
    let cents: i64 = format!("{part:0<2}")[..2].parse().map_err(|_| bad())?;
    whole
        .parse::<i64>()
        .ok()
        .and_then(|kyat| kyat.checked_mul(100)?.checked_add(cents))
        .filter(|total| *total <= money::MAX_CENTS)
        .ok_or_else(bad)
}

/// An amount that may be below zero.
pub fn signed_kyat(value: &str) -> Result<i64, String> {
    match value.trim().strip_prefix('-') {
        Some(value) => kyat(value).map(|cents| -cents),
        None => kyat(value),
    }
}

/// Imports a CSV file whole or not at all. Returns how many rows were added.
/// `kind` is `products`, `customers`, `suppliers`, `sellers` or one of `carried::import`, or with a shop code `stock`, `debts`,
/// `supplier-debts`, `old-sales` or `old-purchases`. `old-records` name the shop in each row.
pub async fn import(
    app: &App,
    kind: &str,
    shop: Option<&str>,
    file: &Path,
) -> Result<usize, String> {
    if kind == "photos" {
        return carried::photos(app, file).await;
    }
    let bytes = std::fs::read(file).map_err(|error| error.to_string())?;
    let (kind, shop) = (kind.to_owned(), shop.map(str::to_owned));
    app.db
        .write(move |db| {
            // Nobody sells meanwhile, because a file touches many products in any order. What is only
            // looked up touches none, and neither does what somebody owes or paid ahead. Those
            // take customers or suppliers, who come before this lock.
            let no_goods = [
                "old-sales",
                "old-purchases",
                "old-records",
                "debts",
                "supplier-debts",
                "ahead",
            ];
            if !no_goods.contains(&&*kind) {
                lock::change_links(db)?;
            }
            // The message travels as the detail, so that a bad file undoes everything.
            import_rows(db, &kind, shop.as_deref(), &bytes)
                .map_err(|message| ApiError::invalid("import_failed").with(message.into()))
        })
        .await
        .map_err(|error| match error.detail {
            Value::String(message) => message,
            _ => error.code.to_owned(),
        })
}

/// Takes out the old sales or purchases of a shop from one day to another, such as those of a
/// wrong file.
pub async fn remove_old(
    app: &App,
    side: old_sales::Side,
    shop: &str,
    from: &str,
    to: &str,
) -> Result<u64, String> {
    take_out(
        app,
        side.file(),
        shop,
        from,
        to,
        move |db, shop, from, to| old_sales::remove(db, side, shop, from, to),
    )
    .await
}

/// The same for old records of one kind.
pub async fn remove_old_records(
    app: &App,
    kind: &str,
    shop: &str,
    from: &str,
    to: &str,
) -> Result<u64, String> {
    if !old_records::is_kind(kind) {
        return Err(format!("\"{kind}\" is not a kind of record"));
    }
    let kind = kind.to_owned();
    take_out(
        app,
        "old-records",
        shop,
        from,
        to,
        move |db, shop, from, to| old_records::remove(db, &kind, shop, from, to),
    )
    .await
}

async fn take_out(
    app: &App,
    file: &'static str,
    shop: &str,
    from: &str,
    to: &str,
    remove: impl Fn(&Connection, i64, &str, &str) -> db::Result<u64> + Send + 'static,
) -> Result<u64, String> {
    for day in [from, to] {
        clock::parse(day).ok_or_else(|| format!("{day} is not a day like 2026-12-01"))?;
    }
    let [shop, from, to] = [shop, from, to].map(str::to_owned);
    app.db
        .write(move |db| {
            let shop = shop_id(db, file, Some(&shop))
                .map_err(|message| ApiError::invalid("remove_failed").with(message.into()))?;
            Ok(remove(db, shop, &from, &to)?)
        })
        .await
        .map_err(|error| match error.detail {
            Value::String(message) => message,
            _ => error.code.to_owned(),
        })
}

fn import_rows(
    db: &Connection,
    kind: &str,
    shop: Option<&str>,
    bytes: &[u8],
) -> Result<usize, String> {
    let owner = Session::owner(db).map_err(|_| "create the owner account first".to_owned())?;
    match kind {
        "products" => {
            let mut links = Vec::new();
            let count = each(db, bytes, |row: ProductRow| {
                add_product(db, &owner, row, &mut links)
            })?;
            // The piece may come after its packing code in the file.
            for link in links {
                add_link(db, &owner, &link)?;
            }
            Ok(count)
        }
        "customers" => each(db, bytes, |row: PartyRow| {
            add_party(db, Kind::Customers, &row)
        }),
        "suppliers" => each(db, bytes, |row: PartyRow| {
            add_party(db, Kind::Suppliers, &row)
        }),
        "stock" => {
            let shop = shop_id(db, kind, shop)?;
            let estimates = estimate_stock(db, bytes)?;
            let mut before = None;
            each(db, bytes, |row: StockRow| {
                add_stock(db, &owner, shop, &row, &estimates, &mut before)
            })
        }
        "ahead" => {
            let shop = shop_id(db, kind, shop)?;
            let mut all = Vec::new();
            let count = each(db, bytes, |row: AheadRow| {
                all.push(paid_ahead(db, &row)?);
                Ok(())
            })?;
            let customers: Vec<i64> = all.iter().map(|(customer, ..)| *customer).collect();
            ahead::hold(db, shop, &customers).map_err(|error| error.code.to_owned())?;
            for (customer, amount, who) in all {
                ahead::enter(db, &owner, customer, shop, amount)
                    .map_err(|error| format!("{who}: {}", error.code))?;
            }
            Ok(count)
        }
        "debts" | "supplier-debts" => {
            let side = match kind {
                "debts" => Side::Customers,
                _ => Side::Suppliers,
            };
            let shop = shop_id(db, kind, shop)?;
            let mut debts = Vec::new();
            let count = each(db, bytes, |row: DebtRow| {
                debts.push(old_debt(db, side, &row)?);
                Ok(())
            })?;
            old_debts::check_numbers(&debts)
                .and_then(|()| old_debts::save(db, &owner, side, shop, &debts))
                .map_err(|error| match error.detail {
                    Value::Null => error.code.to_owned(),
                    detail => format!("{}: {detail}", error.code),
                })?;
            Ok(count)
        }
        "old-records" => {
            let mut records = Vec::new();
            let shops = old_records::shops(db)?;
            let count = each(db, bytes, |row| {
                records.push(old_records::read(&shops, row)?);
                Ok(())
            })?;
            let (new, changed) = old_records::save(db, &records)?;
            println!("{new} of them are new and {changed} changed");
            Ok(count)
        }
        "old-sales" | "old-purchases" => {
            let side = match kind {
                "old-sales" => old_sales::Side::Sales,
                _ => old_sales::Side::Purchases,
            };
            let shop = shop_id(db, kind, shop)?;
            let mut vouchers: Vec<Voucher> = Vec::new();
            let count = each(db, bytes, |row: OldSaleRow| {
                let mut next = old_voucher(side, row)?;
                match vouchers.last_mut() {
                    Some(last) if last.number == next.number => {
                        if !last.is_same(&next) {
                            return Err(format!("{}: its lines differ", next.number));
                        }
                        last.lines.append(&mut next.lines);
                    }
                    _ => vouchers.push(next),
                }
                Ok(())
            })?;
            let replaced = old_sales::save(db, side, shop, &vouchers)?;
            println!("{} vouchers, instead of {replaced} before", vouchers.len());
            Ok(count)
        }
        "sellers" => {
            let mut theirs: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
            let count = each(db, bytes, |row: SellerRow| {
                let (supplier, product) = seller(db, &row)?;
                theirs.entry(supplier).or_default().push(product);
                Ok(())
            })?;
            lock::product_list(db).map_err(|error| error.to_string())?;
            for (supplier, products) in theirs {
                sellers::set(db, supplier, &products, true)
                    .map_err(|error| error.code.to_owned())?;
            }
            Ok(count)
        }
        _ => carried::import(db, &owner, kind, bytes)
            .unwrap_or_else(|| Err(format!("cannot import \"{kind}\""))),
    }
}

/// PostgreSQL plans a question by how much there is, and keeps the plan. In a new database it
/// would go on reading whole tables for each row, so it looks again when they have grown.
const LOOK_AGAIN_AT: [usize; 3] = [500, 5_000, 50_000];
const GROWING: &str = "products, prices, price_changes, customers, suppliers, stock, stock_moves,
    known_costs";

fn shop_id(db: &Connection, kind: &str, shop: Option<&str>) -> Result<i64, String> {
    let code = shop.ok_or_else(|| format!("name the shop: import {kind} <shop code> <file>"))?;
    db.query_one(
        "SELECT id FROM shops WHERE code = $1",
        [text::code(code).to_uppercase()],
        |row| row.get(0),
    )
    .map_err(|_| format!("there is no shop with code {code}"))
}

/// The supplier and the product. Two suppliers with one name are told apart by the phone.
fn seller(db: &Connection, row: &SellerRow) -> Result<(i64, i64), String> {
    let phone = row
        .phone
        .as_deref()
        .filter(|phone| !phone.trim().is_empty());
    unspoiled([&*row.code, &row.supplier, phone.unwrap_or_default()])?;
    let read = |found: db::Result<Vec<i64>>| found.map_err(|error| error.to_string());
    let suppliers = read(db.query(
        "SELECT id FROM suppliers
         WHERE search_text = $1 AND ($2::TEXT IS NULL OR phone = $2) LIMIT 2",
        params![text::search_text([&*row.supplier]), phone.map(normal_phone)],
        |row| row.get(0),
    ))?;
    let products = read(db.query(
        "SELECT id FROM products WHERE LOWER(code) = LOWER($1)",
        [text::code(&row.code)],
        |row| row.get(0),
    ))?;
    match (&suppliers[..], &products[..]) {
        ([supplier], [product]) => Ok((*supplier, *product)),
        ([_], _) => Err(format!("there is no product with code {}", row.code)),
        ([], _) => Err(format!("there is no supplier called {}", row.supplier)),
        _ => Err(format!(
            "two suppliers are called {}, so add the phone",
            row.supplier
        )),
    }
}

/// The customer, the amount, and the row's words for it.
fn paid_ahead(db: &Connection, row: &AheadRow) -> Result<(i64, i64, String), String> {
    unspoiled([&*row.phone, &*row.name])?;
    let amount = kyat(&row.amount)?;
    let who = format!("{} {}", row.name, row.phone);
    match old_party(db, Side::Customers, &row.phone, &row.name) {
        Ok(customer) => Ok((customer, amount, who)),
        Err(error) => Err(format!("{who}: {}", error.code)),
    }
}

/// Phone and name must both fit, because two of them can share a phone.
fn old_party(db: &Connection, side: Side, phone: &str, name: &str) -> ApiResult<i64> {
    let (table, unknown, several) = match side {
        Side::Customers => ("customers", "unknown_customer", "more_than_one_customer"),
        Side::Suppliers => ("suppliers", "unknown_supplier", "more_than_one_supplier"),
    };
    let found: Vec<i64> = db.query(
        &format!(
            "SELECT id FROM {table} WHERE phone = $1 AND search_text = $2 ORDER BY id LIMIT 2"
        ),
        [normal_phone(phone), text::search_text([name])],
        |row| row.get(0),
    )?;
    match found[..] {
        [party] => Ok(party),
        [] => Err(ApiError::invalid(unknown)),
        _ => Err(ApiError::invalid(several)),
    }
}

fn old_debt(db: &Connection, side: Side, row: &DebtRow) -> Result<Debt, String> {
    let name = &*row.name;
    unspoiled([&*row.phone, name, &row.number])?;
    let due = kyat(&row.due)?;
    let result = || -> ApiResult<Debt> {
        let party = old_party(db, side, &row.phone, name)?;
        Debt::new(party, &row.number, &row.date, due)
    };
    result().map_err(|error| format!("{} {name} {}: {}", row.number, row.phone, error.code))
}

/// A voucher with one line.
fn old_voucher(side: old_sales::Side, row: OldSaleRow) -> Result<Voucher, String> {
    let filled = |value: Option<String>| value.filter(|value| !value.is_empty());
    let texts = [row.customer, row.phone, row.name, row.note].map(Option::unwrap_or_default);
    let [party, phone, name, note] = texts.map(|value| text::clean(&value));
    unspoiled([&*row.number, &party, &phone, &row.code, &name])?;
    let wrong = |what: &str| format!("{}: {what}", row.number);
    if side == old_sales::Side::Sales && !note.is_empty() {
        return Err(wrong("the note of a sale is not kept"));
    }
    let is_return = match (&*row.kind, side) {
        ("sale", old_sales::Side::Sales) | ("purchase", old_sales::Side::Purchases) => false,
        ("return", _) => true,
        _ => {
            return Err(wrong(
                "the kind is neither sale nor return, or purchase nor return",
            ));
        }
    };
    let day = clock::parse(&row.date).ok_or_else(|| wrong("the date is not like 2026-12-01"))?;
    let at = match filled(row.time) {
        None => None,
        Some(time) => {
            Some(clock::moment(day, &time).ok_or_else(|| wrong("the time is not like 16:05"))?)
        }
    };
    let optional = |value: Option<String>| filled(value).map(|value| signed_kyat(&value));
    let line = Line {
        code: text::code(&row.code),
        name,
        qty: match row.qty {
            0 => 0,
            qty => money::check_qty(qty).map_err(|error| wrong(error.code))?,
        },
        price: kyat(&row.price)?,
        amount: kyat(&row.amount)?,
        cost: optional(row.cost).transpose()?,
    };
    Ok(Voucher {
        number: text::code(&row.number).to_uppercase(),
        is_return,
        date: clock::text(day),
        at,
        party,
        phone,
        discount: optional(row.discount).transpose()?.unwrap_or_default(),
        other: optional(row.other).transpose()?.unwrap_or_default(),
        total: signed_kyat(&row.total)?,
        paid: signed_kyat(&row.paid)?,
        note,
        lines: vec![line],
    })
}

pub fn each<T: serde::de::DeserializeOwned>(
    db: &Connection,
    bytes: &[u8],
    mut add: impl FnMut(T) -> Result<(), String>,
) -> Result<usize, String> {
    // Spreadsheets often put an invisible mark at the start of the file.
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(bytes);
    let mut count = 0;
    for (index, row) in reader.deserialize().enumerate() {
        row.map_err(|error| error.to_string())
            .and_then(&mut add)
            .map_err(|message| format!("record {}: {message}", index + 1))?;
        count += 1;
        if LOOK_AGAIN_AT.contains(&count) {
            db.execute(&format!("ANALYZE {GROWING}"), ())
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(count)
}

struct PackRow {
    code: String,
    id: i64,
    pack_of: String,
    units: i64,
}

fn add_link(db: &Connection, owner: &Session, link: &PackRow) -> Result<(), String> {
    let base = product_id(db, &link.pack_of).map_err(|error| error.to_string())?;
    let base = base.ok_or_else(|| {
        format!(
            "{}: there is no product with code {}",
            link.code, link.pack_of
        )
    })?;
    links::set(db, owner, link.id, base, link.units)
        .map_err(|error| format!("{}: {}", link.code, error.code))
}

fn product_id(db: &Connection, code: &str) -> db::Result<Option<i64>> {
    db.query_opt(
        "SELECT id FROM products WHERE LOWER(code) = LOWER($1)",
        [text::code(code)],
        |row| row.get(0),
    )
}

fn add_product(
    db: &Connection,
    owner: &Session,
    row: ProductRow,
    links: &mut Vec<PackRow>,
) -> Result<(), String> {
    let texts = [
        &row.barcode,
        &row.brand,
        &row.group,
        &row.subgroup,
        &row.purchase_unit,
    ];
    let texts = texts.into_iter().flatten();
    let texts = texts.chain([&row.name, &row.code, &row.sale_unit]);
    unspoiled(texts.map(String::as_str))?;
    let mut prices = BTreeMap::new();
    let columns = [row.price1, row.price2, row.price3, row.price4, row.price5];
    for (level, price) in (1..).zip(columns) {
        if let Some(price) = price {
            prices.insert(level, Some(kyat(&price)?));
        }
    }
    let pack_of = row.pack_of.filter(|code| !code.is_empty());
    let code = row.code.clone();
    let product = NewProduct {
        code: row.code,
        barcode: row.barcode,
        name: row.name,
        brand: row.brand,
        group: row.group,
        subgroup: row.subgroup,
        sale_unit: row.sale_unit,
        purchase_unit: row.purchase_unit,
        photo_url: row.photo_url,
        units_per_purchase_unit: row.units_per_purchase_unit,
        prices,
        active: None,
    };
    let id =
        products::insert(db, owner, product).map_err(|error| format!("{code}: {}", error.code))?;
    match (pack_of, row.pack_units) {
        (None, None) => {}
        (Some(pack_of), Some(units)) => links.push(PackRow {
            code,
            id,
            pack_of,
            units,
        }),
        _ => return Err(format!("{code}: pack_of and pack_units belong together")),
    }
    Ok(())
}

fn add_party(db: &Connection, kind: Kind, row: &PartyRow) -> Result<(), String> {
    let address = row.address.as_deref().unwrap_or_default();
    unspoiled([&*row.name, &row.phone, address])?;
    // Two people can share a phone, such as a family. The same name and phone is one person twice.
    Party::check(&row.name, &row.phone, address)
        .and_then(|party| party.insert_named(db, kind))
        .map(drop)
        .map_err(|error| format!("{} {}: {}", row.name, row.phone, error.code))
}

/// Rows of one product that follow each other are goods that cost different amounts, the oldest
/// first. `before` is the product of the row before, how many, and what one cost.
fn add_stock(
    db: &Connection,
    owner: &Session,
    shop: i64,
    row: &StockRow,
    estimates: &HashMap<i64, Likely>,
    before: &mut Option<(i64, i64, Option<i64>)>,
) -> Result<(), String> {
    let unit = match row.unit_cost.trim() {
        "" => None,
        cost => Some(kyat(cost)?),
    };
    let mut result = || -> ApiResult<()> {
        let product =
            product_id(db, &row.code)?.ok_or_else(|| ApiError::invalid("unknown_product"))?;
        let holder = Holder::of(db, product)?;
        if holder.id != product {
            // Otherwise a box and its pieces could be entered twice.
            return Err(ApiError::invalid("enter_stock_in_pieces"));
        }
        let date = clock::text(clock::today());
        let mut stock =
            Stock::while_nobody_sells(db, owner.user_id, &date, &[shop], vec![product])?;
        let last = before.replace((product, row.qty, unit));
        let more = match last.filter(|(other, ..)| *other == product) {
            // What is missing is one number and has no order.
            Some((_, qty, _)) if qty < 0 || row.qty < 0 => {
                return Err(ApiError::invalid("below_zero_in_parts"));
            }
            // At the same cost they would be one row, so this one is there twice.
            Some((_, _, cost)) => cost != unit,
            None => false,
        };
        // It may be sold out since. The same file again would bring in the goods twice.
        let had_some = !more
            && db.exists(
                "SELECT 1 FROM stock_moves
             WHERE product_id = $1 AND shop_id = $2 AND kind = 'opening'",
                [product, shop],
            )?;
        if had_some || !more && stock.on_hand(shop, product) > 0 {
            return Err(ApiError::conflict("already_has_stock"));
        }
        let qty = money::check_qty(row.qty.saturating_abs())?;
        let source = Source {
            shop,
            kind: "opening",
            ref_id: None,
            line: None,
            adjustment: None,
        };
        let value = money::times(unit.unwrap_or(0), qty)?;
        let estimate = match unit {
            None => estimates.get(&product).and_then(|cost| cost.of(qty)),
            Some(_) => None,
        };
        match estimate {
            _ if row.qty < 0 => stock.open_below_zero(source, product, (qty, value), estimate)?,
            Some(Estimate { cents, unknown }) => {
                stock.put_opening(source, product, &Layers::one(qty, cents), unknown)?;
            }
            None => stock.put(source, product, qty, value)?,
        }
        stock.save()
    };
    result().map_err(|error| format!("{}: {}", row.code, error.code))
}

/// What goods cost that were here before this system, if nobody wrote it down. Counted as free,
/// all they are sold for would be profit.
struct Likely {
    /// The newest goods of the same kind that somebody entered a cost for.
    entered: Option<Cost>,
    /// What one usually costs in its group.
    usual: Option<i64>,
    /// At what one is sold, so that it earns nothing.
    price: Option<i64>,
}

impl Likely {
    /// Nothing if there is nothing to go by, or if it is more than a shop can hold.
    fn of(&self, qty: i64) -> Option<Estimate> {
        let of = |cost, unknown| {
            let cents = scale(cost, qty).ok()?;
            Some(Estimate { cents, unknown })
        };
        (self.entered.and_then(|cost| of(cost, false)))
            .or_else(|| of((1, self.usual?), false))
            .or_else(|| of((1, self.price?), true))
    }
}

/// For the products of a `stock` file that have a row without a cost, compared with all costs in
/// the file. Mistakes in the file are left to whoever reads it next.
fn estimate_stock(db: &Connection, bytes: &[u8]) -> Result<HashMap<i64, Likely>, String> {
    let (mut without, mut costs) = (Vec::new(), BTreeMap::new());
    each(db, bytes, |row: StockRow| {
        let code = text::code(&row.code).to_lowercase();
        let unit = match row.unit_cost.trim() {
            "" => {
                without.push(code);
                return Ok(());
            }
            cost => kyat(cost)?,
        };
        if unit > 0 {
            costs.insert(code, unit);
        }
        Ok(())
    })?;
    if without.is_empty() {
        return Ok(HashMap::new());
    }
    let (codes, units): (Vec<String>, Vec<i64>) = costs.into_iter().unzip();
    let found = || -> ApiResult<HashMap<i64, Likely>> {
        // Their rows say the same again when they are read.
        db.execute(
            "INSERT INTO known_costs (product_id, qty, value_cents, certain)
             SELECT p.id, 1, c.unit, true
             FROM UNNEST($1::TEXT[], $2::BIGINT[]) c(code, unit)
             JOIN products p ON LOWER(p.code) = LOWER(c.code)
             ON CONFLICT (product_id) DO UPDATE SET qty = excluded.qty,
                 value_cents = excluded.value_cents, certain = excluded.certain",
            params![codes, units],
        )?;
        let goods: Vec<(i64, Option<Cost>, Option<i64>)> = db.query(
            "SELECT p.id, k.qty, k.value_cents, r.price_cents
             FROM products p LEFT JOIN known_costs k ON k.product_id = p.id AND k.certain
             LEFT JOIN prices r ON r.product_id = p.id AND r.level = 1
             WHERE LOWER(p.code) IN (SELECT LOWER(code) FROM UNNEST($1::TEXT[]) c(code))",
            [without],
            |row| {
                let cost = row.get::<Option<i64>>(1)?.zip(row.get(2)?);
                Ok((row.get(0)?, cost, row.get(3)?))
            },
        )?;
        let products: Vec<i64> = goods.iter().map(|(id, ..)| *id).collect();
        let usual = estimates::for_a_piece(db, &products)?;
        let likely = |(id, entered, price)| {
            let usual = usual.get(&id).copied();
            let likely = Likely {
                entered,
                usual,
                price,
            };
            (id, likely)
        };
        Ok(goods.into_iter().map(likely).collect())
    };
    found().map_err(|error| error.code.to_owned())
}

/// Recomputes every total from the vouchers and reports anything that disagrees.
pub fn check(address: &str) -> Result<Vec<String>, String> {
    db::apart(|| {
        let connection = db::prepare(address, false)?;
        // One moment in time, because people may be selling while this runs.
        db::snapshot(&connection, problems).map_err(|error| error.code.to_owned())
    })
}

const CHECKS: &[(&str, &str)] = &[
    (
        // What a shop has and is owed, less what it owes, is what it began with, what other shops
        // and the owner put in, and what it earned. Each line is an account, with what the shop
        // has above zero and where it came from below. Cash that the owner moved is on both
        // sides, so it is left out. Every new table of money or goods belongs here.
        "the books of a shop do not balance",
        "SELECT COUNT(*) FROM (SELECT shop_id FROM (
             SELECT shop_id, value_cents AS v FROM stock
             UNION ALL SELECT shop_id, amount_cents FROM money_moves WHERE kind <> 'moved'
             UNION ALL SELECT shop_id, total_cents - paid_cents - credited_cents FROM sales
             UNION ALL SELECT shop_id, paid_cents + credited_cents - goods_cents FROM purchases
                       WHERE NOT voided
             UNION ALL SELECT shop_id, total_cents - received_cents - credited_cents
                       FROM purchase_returns WHERE NOT voided
             UNION ALL SELECT shop_id, -value_cents FROM stock_moves
                       WHERE kind IN ('opening', 'transfer', 'transfer_correction')
             UNION ALL SELECT shop_id, -total_cents FROM sales WHERE old_debt
             UNION ALL SELECT shop_id, goods_cents FROM purchases WHERE old_debt
             UNION ALL SELECT shop_id, -amount_cents FROM customer_ahead
             UNION ALL SELECT shop_id, amount_cents FROM old_ahead
             UNION ALL SELECT UNNEST(ARRAY[p.shop_id, s.shop_id]),
                              UNNEST(ARRAY[-p.amount_cents, p.amount_cents])
                       FROM (SELECT r.shop_id, p.sale_id, p.amount_cents
                             FROM receipts r JOIN receipt_parts p ON p.receipt_id = r.id
                             WHERE NOT r.voided
                             UNION ALL SELECT v.shop_id, c.sale_id, c.amount_cents
                             FROM sale_returns v JOIN sale_credits c ON c.return_id = v.id) p
                       JOIN sales s ON s.id = p.sale_id WHERE s.shop_id <> p.shop_id
             UNION ALL SELECT shop_id, returns_cents - sales_cents + sold_cost_cents
                              - returned_cost_cents + expenses_cents - counts_cents
                              - corrections_cents - supplier_returns_cents FROM day_totals)
         GROUP BY shop_id HAVING SUM(v) <> 0)",
    ),
    (
        "the cost of transferred goods is not all accounted for",
        "SELECT COUNT(*) FROM (SELECT product_id FROM (
                 SELECT product_id, value_cents AS v FROM stock_moves
                 WHERE kind IN ('transfer', 'transfer_correction')
                 UNION ALL SELECT product_id, left_cents FROM transfer_lines)
             GROUP BY product_id HAVING SUM(v) <> 0)",
    ),
    (
        "stock does not match its movements",
        "SELECT COUNT(*) FROM (
             SELECT shop_id, product_id FROM (
                 SELECT shop_id, product_id, qty AS q, value_cents AS v FROM stock
                 UNION ALL SELECT shop_id, product_id, -qty, -value_cents FROM stock_moves)
             GROUP BY shop_id, product_id HAVING SUM(q) <> 0 OR SUM(v) <> 0)",
    ),
    (
        "added up stock movements do not match the single ones",
        "WITH again AS (
             SELECT b.product_id, b.last_move, MIN(m.id) OVER block AS first_move,
                    MIN(m.business_date) OVER block AS from_date,
                    MAX(m.business_date) OVER block AS to_date, m.shop_id, m.kind, m.qty,
                    l.amount_cents
             FROM (SELECT DISTINCT product_id, first_move, last_move FROM move_blocks) b
             JOIN stock_moves m ON m.product_id = b.product_id
                 AND m.id BETWEEN b.first_move AND b.last_move
             LEFT JOIN sale_lines l ON m.kind = 'sale' AND l.id = m.line_id
             WINDOW block AS (PARTITION BY b.product_id, b.last_move)),
         summed AS (
             SELECT product_id, last_move, first_move, from_date, to_date, shop_id, kind,
                    COUNT(*) FILTER (WHERE qty <> 0) AS moves,
                    COALESCE(SUM(qty) FILTER (WHERE qty > 0), 0) AS in_qty,
                    COALESCE(-SUM(qty) FILTER (WHERE qty < 0), 0) AS out_qty,
                    COALESCE(SUM(amount_cents), 0) AS sold_cents
             FROM again GROUP BY product_id, last_move, first_move, from_date, to_date, shop_id, kind)
         SELECT COUNT(*) FROM (
             (SELECT * FROM summed EXCEPT SELECT * FROM move_blocks)
             UNION ALL (SELECT * FROM move_blocks EXCEPT SELECT * FROM summed))",
    ),
    (
        // The ledger would leave them out.
        "stock movements that should be added up are in no block",
        "SELECT COUNT(*) FROM (
             SELECT product_id, MAX(last_move) AS last, COUNT(DISTINCT last_move) * 500 AS moves
             FROM move_blocks GROUP BY product_id) b
         WHERE moves <> (SELECT COUNT(*) FROM stock_moves m
                         WHERE m.product_id = b.product_id AND m.id <= b.last)",
    ),
    (
        "sales made offline do not match who sold them, where and when",
        "SELECT COUNT(*) FROM offline_sales o JOIN sales s ON s.id = o.sale_id
             JOIN offline_passes p ON p.id = o.pass_id
         WHERE (s.shop_id, s.user_id, s.business_date) <> (p.shop_id, p.user_id, p.business_date)
             OR (s.created_at + 23400) / 86400 <> s.business_date - DATE '1970-01-01'
             OR (o.open OR o.seen_at IS NOT NULL)
                 <> EXISTS (SELECT 1 FROM offline_differences WHERE sale_id = o.sale_id)",
    ),
    (
        "sale totals or discounts do not match their lines",
        "SELECT COUNT(*) FROM sales s
             LEFT JOIN (SELECT sale_id, SUM(amount_cents) AS amount, SUM(voucher_discount_cents) AS discount
                        FROM sale_lines GROUP BY sale_id) l ON l.sale_id = s.id
         WHERE NOT s.old_debt AND (s.total_cents, s.discount_cents) IS DISTINCT FROM
             (COALESCE(l.amount, 0), COALESCE(l.discount, 0))",
    ),
    (
        "an old debt has goods, or its total is not what the owner entered and corrected",
        "SELECT COUNT(*) FROM sales s WHERE old_debt AND (
             EXISTS (SELECT 1 FROM sale_lines WHERE sale_id = s.id)
             OR EXISTS (SELECT 1 FROM sale_returns WHERE sale_id = s.id)
             OR total_cents IS DISTINCT FROM (SELECT SUM(due_cents - due_before_cents)
                                              FROM old_debt_changes WHERE sale_id = s.id))",
    ),
    (
        "an old voucher does not match its lines",
        "SELECT COUNT(*) FROM old_sales v
             LEFT JOIN (SELECT old_sale_id, SUM(amount_cents) AS amount,
                               CASE WHEN COUNT(*) = COUNT(cost_cents) THEN SUM(cost_cents) END AS cost
                        FROM old_sale_lines GROUP BY old_sale_id) l ON l.old_sale_id = v.id
         WHERE l.amount - v.discount_cents + v.other_cents IS DISTINCT FROM v.total_cents
            OR l.cost IS DISTINCT FROM v.cost_cents",
    ),
    (
        "an old purchase does not match its lines",
        "SELECT COUNT(*) FROM old_purchases v
             LEFT JOIN (SELECT old_purchase_id, SUM(amount_cents) AS amount,
                               CASE WHEN COUNT(*) = COUNT(cost_cents) THEN SUM(cost_cents) END AS cost
                        FROM old_purchase_lines GROUP BY old_purchase_id) l ON l.old_purchase_id = v.id
         WHERE l.amount - v.discount_cents + v.other_cents IS DISTINCT FROM v.total_cents
            OR l.cost IS DISTINCT FROM v.cost_cents",
    ),
    (
        "an old debt to a supplier has goods or transport, is undone, or its total is not what the \
         owner entered and corrected",
        "SELECT COUNT(*) FROM purchases p WHERE old_debt AND (
             voided OR freight_cents <> 0
             OR EXISTS (SELECT 1 FROM purchase_lines WHERE purchase_id = p.id)
             OR goods_cents IS DISTINCT FROM (SELECT SUM(due_cents - due_before_cents)
                                              FROM old_supplier_debt_changes WHERE purchase_id = p.id))",
    ),
    (
        "sale lines are not quantity times price minus discount",
        "SELECT COUNT(*) FROM sale_lines WHERE amount_cents <> CASE WHEN foc THEN 0
             ELSE qty * unit_price_cents - discount_cents - voucher_discount_cents END",
    ),
    (
        "purchase lines are not quantity times price minus discount",
        "SELECT COUNT(*) FROM purchase_lines WHERE amount_cents <> CASE WHEN foc THEN 0
             ELSE purchase_qty * unit_price_cents - discount_cents - voucher_discount_cents END",
    ),
    (
        "purchase discounts do not match their lines",
        "SELECT COUNT(*) FROM purchases v WHERE discount_cents <>
             (SELECT SUM(voucher_discount_cents) FROM purchase_lines WHERE purchase_id = v.id)",
    ),
    (
        "a packing code holds stock of its own",
        "SELECT COUNT(*) FROM products p WHERE base_product_id IS NOT NULL
             AND (EXISTS (SELECT 1 FROM stock WHERE product_id = p.id AND qty <> 0)
                  OR EXISTS (SELECT 1 FROM products b WHERE b.id = p.base_product_id
                             AND b.base_product_id IS NOT NULL))",
    ),
    (
        "money received on sales does not match the receipts",
        "SELECT COUNT(*) FROM sales s WHERE paid_cents <>
             (SELECT COALESCE(SUM(p.amount_cents), 0) FROM receipt_parts p
              JOIN receipts r ON r.id = p.receipt_id WHERE p.sale_id = s.id AND NOT r.voided)",
    ),
    (
        "the sales of an order are miscounted or of another customer or shop",
        "SELECT COUNT(*) FROM orders o WHERE sales <>
             (SELECT COUNT(*) FROM order_sales j JOIN sales s ON s.id = j.sale_id
              WHERE j.order_id = o.id AND s.shop_id = o.shop_id
                AND (o.customer_id IS NULL OR s.customer_id = o.customer_id))",
    ),
    (
        "a payment for several sales is not divided among sales of that customer",
        "SELECT COUNT(*) FROM receipts r WHERE customer_id IS NOT NULL AND amount_cents - ahead_cents <>
             (SELECT COALESCE(SUM(p.amount_cents), 0) FROM receipt_shares p WHERE p.receipt_id = r.id)
             OR EXISTS (SELECT 1 FROM receipt_shares p JOIN sales s ON s.id = p.sale_id
                        WHERE p.receipt_id = r.id AND s.customer_id IS DISTINCT FROM r.customer_id)",
    ),
    (
        "what customers have ahead does not match what they paid, used and got back",
        "SELECT COUNT(*) FROM (SELECT 1 FROM (
             SELECT customer_id, shop_id, -amount_cents AS amount FROM customer_ahead
             UNION ALL SELECT customer_id, shop_id, amount_cents FROM old_ahead
             UNION ALL SELECT customer_id, shop_id, ahead_cents FROM receipts
                       WHERE ahead_cents > 0 AND NOT voided
             UNION ALL SELECT customer_id, shop_id, ahead_cents FROM sale_returns
                       WHERE ahead_cents > 0
             UNION ALL SELECT s.customer_id, s.shop_id, -u.amount_cents
                       FROM ahead_uses u JOIN sales s ON s.id = u.sale_id
             UNION ALL SELECT customer_id, shop_id, -amount_cents FROM ahead_paybacks) a
         GROUP BY customer_id, shop_id HAVING SUM(amount) <> 0) wrong",
    ),
    (
        "customers have money ahead in a shop that they owe something",
        "SELECT COUNT(*) FROM customer_ahead a WHERE amount_cents > 0 AND EXISTS
             (SELECT 1 FROM sales s WHERE s.customer_id = a.customer_id AND s.shop_id = a.shop_id
                AND s.paid_cents + s.credited_cents < s.total_cents)",
    ),
    (
        "what returns and money paid ahead took off sales does not match them",
        "SELECT COUNT(*) FROM sales s WHERE credited_cents <>
             (SELECT COALESCE(SUM(amount_cents), 0) FROM sale_credits WHERE sale_id = s.id)
             + COALESCE((SELECT amount_cents FROM ahead_uses WHERE sale_id = s.id), 0)",
    ),
    (
        "a return is not divided into money back, money left here and debts of that customer",
        "SELECT COUNT(*) FROM sale_returns v WHERE refund_cents < 0
             OR total_cents - refund_cents - ahead_cents <>
             (SELECT COALESCE(SUM(c.amount_cents), 0) FROM sale_credits c JOIN sales s ON s.id = c.sale_id
              WHERE c.return_id = v.id AND s.customer_id = v.customer_id)",
    ),
    (
        "money paid for purchases does not match the payments",
        "SELECT COUNT(*) FROM purchases p WHERE paid_cents <>
             (SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_payments WHERE purchase_id = p.id AND NOT voided)",
    ),
    (
        "what went back to suppliers does not match its lines, money or credits",
        "SELECT COUNT(*) FROM purchase_returns v WHERE
             total_cents <> (SELECT COALESCE(SUM(amount_cents), 0) FROM purchase_return_lines WHERE return_id = v.id)
             OR received_cents <> (SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_refunds
                                   WHERE return_id = v.id AND NOT voided)
             OR credited_cents <> (SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_credits WHERE return_id = v.id)",
    ),
    (
        "purchases do not match what returned goods took off them",
        "SELECT COUNT(*) FROM purchases v WHERE credited_cents <>
             (SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_credits WHERE purchase_id = v.id)
             OR (voided AND credited_cents <> 0)",
    ),
    (
        "a credit is between different suppliers or shops",
        "SELECT COUNT(*) FROM supplier_credits c JOIN purchases p ON p.id = c.purchase_id
             JOIN purchase_returns r ON r.id = c.return_id
         WHERE (p.supplier_id, p.shop_id) <> (r.supplier_id, r.shop_id)",
    ),
    (
        "a shop and a supplier both owe each other",
        "SELECT COUNT(*) FROM (
             SELECT supplier_id, shop_id FROM purchases
             WHERE NOT voided AND paid_cents + credited_cents < goods_cents
             INTERSECT SELECT supplier_id, shop_id FROM purchase_returns
             WHERE NOT voided AND received_cents + credited_cents < total_cents)",
    ),
    (
        "purchase lines do not match what went back",
        "SELECT COUNT(*) FROM (SELECT id, purchase_id, returned_stock_qty, returned_cents FROM purchase_lines
                               WHERE returned_stock_qty <> 0 OR returned_cents <> 0) l
             FULL JOIN (SELECT r.purchase_line_id, v.purchase_id, SUM(r.stock_qty) AS qty,
                               SUM(r.amount_cents) AS amount
                        FROM purchase_return_lines r JOIN purchase_returns v ON v.id = r.return_id
                        WHERE NOT v.voided AND (r.purchase_line_id IS NOT NULL OR v.purchase_id IS NOT NULL)
                        GROUP BY 1, 2) r ON r.purchase_line_id = l.id
         WHERE (l.purchase_id, l.returned_stock_qty, l.returned_cents)
             IS DISTINCT FROM (r.purchase_id, r.qty, r.amount)",
    ),
    (
        "goods that went back to suppliers do not match stock movements",
        "SELECT COUNT(*) FROM (
                 SELECT l.id, l.return_id, COALESCE(l.stock_product_id, l.product_id) AS product_id,
                        v.shop_id, v.business_date, v.voided_on, l.stock_qty * l.units AS qty, l.cost_cents
                 FROM purchase_return_lines l JOIN purchase_returns v ON v.id = l.return_id) l
             FULL JOIN (SELECT line_id, MIN(ref_id) AS ref_id, MIN(product_id) AS product_id,
                               MIN(shop_id) AS shop_id,
                               MIN(business_date) FILTER (WHERE qty < 0) AS went_on,
                               MIN(business_date) FILTER (WHERE qty > 0) AS came_on,
                               -SUM(qty) FILTER (WHERE qty < 0) AS went,
                               SUM(qty) FILTER (WHERE qty > 0) AS came,
                               -SUM(value_cents) FILTER (WHERE qty < 0) AS cost
                        FROM stock_moves WHERE kind = 'purchase_return' GROUP BY line_id) m
             ON m.line_id = l.id
         WHERE (m.ref_id, m.product_id, m.shop_id, m.went_on, m.came_on, m.went, m.came, m.cost)
             IS DISTINCT FROM (l.return_id, l.product_id, l.shop_id, l.business_date, l.voided_on,
                               l.qty, CASE WHEN l.voided_on IS NOT NULL THEN l.qty END, l.cost_cents)",
    ),
    (
        "payment group membership or history disagrees with its receipts",
        "SELECT COUNT(*) FROM payment_groups g
         JOIN receipts a ON a.id=g.source_receipt_id
         LEFT JOIN receipts b ON b.id=g.target_receipt_id
         LEFT JOIN payment_group_holds ha ON ha.receipt_id=a.id AND ha.group_id=g.id
         LEFT JOIN payment_group_holds hb ON hb.receipt_id=b.id AND hb.group_id=g.id
         WHERE (ha.receipt_id IS NOT NULL) <>
                  (g.state IN ('asked','refused','linked','explained','broken') AND NOT a.voided)
            OR (hb.receipt_id IS NOT NULL) <>
                  (g.state IN ('linked','broken') AND b.id IS NOT NULL AND NOT b.voided)
            OR (g.state IN ('asked','refused','linked','explained')
                AND (a.voided OR a.shop_id<>g.source_shop_id OR (NOT g.needs_refresh AND
                     (a.revision,a.method_id,a.amount_cents,a.business_date) IS DISTINCT FROM
                     (g.source_revision,g.method_id,g.source_cents,g.business_date))))
            OR (g.state='linked' AND (b.voided OR g.needs_refresh OR
                (b.shop_id,b.revision,b.method_id,b.amount_cents) IS DISTINCT FROM
                (g.target_shop_id,g.target_revision,g.method_id,g.total_cents-g.source_cents)))
            OR (SELECT COUNT(*) FROM payment_group_events WHERE group_id=g.id)<>g.version
            OR NOT EXISTS (SELECT 1 FROM payment_group_events e WHERE e.group_id=g.id
               AND e.version=g.version AND e.match_id IS NOT DISTINCT FROM g.match_id
               AND e.snapshot::JSONB=(to_jsonb(g) - 'id' - 'match_id'))",
    ),
    (
        "a payment group has a partial, missing or duplicate bank match",
        "SELECT COUNT(*) FROM (
           SELECT h.group_id FROM payment_group_holds h JOIN payment_groups g ON g.id=h.group_id
           LEFT JOIN bank_match_items i ON i.receipt_id=h.receipt_id AND i.active
           WHERE i.match_id IS DISTINCT FROM g.match_id OR
                 h.receipt_id IS DISTINCT FROM g.source_receipt_id AND
                 h.receipt_id IS DISTINCT FROM g.target_receipt_id
           UNION ALL
           SELECT g.id FROM payment_groups g
           LEFT JOIN bank_matches m ON m.group_id=g.id AND m.undone_at IS NULL
           WHERE m.id IS DISTINCT FROM g.match_id
              OR (g.state='explained') <> COALESCE(m.kind='explained',false)
              OR (m.id IS NOT NULL AND (g.state NOT IN ('linked','explained')
                OR m.group_paid_cents IS DISTINCT FROM
                    CASE WHEN g.state='explained' THEN g.source_cents ELSE g.total_cents END
                OR (SELECT COUNT(*) FROM bank_match_items WHERE active AND match_id=m.id)
                    <> CASE WHEN g.state='linked' THEN 3 ELSE 2 END
                OR NOT EXISTS (SELECT 1 FROM bank_match_items i JOIN bank_money l ON l.id=i.line_id
                    WHERE i.active AND i.match_id=m.id AND l.method_id=g.method_id
                      AND l.amount_cents=g.total_cents))))",
    ),
    (
        "payments and bank lines are matched although their amounts differ",
        "SELECT COUNT(*) FROM (
             SELECT i.match_id FROM bank_match_items i JOIN bank_matches m ON m.id = i.match_id
             LEFT JOIN receipts r ON r.id = i.receipt_id LEFT JOIN bank_lines l ON l.id = i.line_id
             LEFT JOIN noted_payments n ON n.id=i.noted_payment_id
             LEFT JOIN bank_money b ON b.id=i.line_id
             WHERE i.active
             GROUP BY i.match_id, m.kind, m.undone_at
             HAVING m.undone_at IS NOT NULL OR BOOL_OR(r.voided) OR BOOL_OR(n.voided)
                 OR (COUNT(n.id)>0 AND (COUNT(*)<>2 OR COUNT(n.id)<>1 OR COUNT(b.id)<>1
                   OR COUNT(m.group_id)>0 OR m.kind='explained'
                   OR MAX(n.method_id)<>MAX(b.method_id)
                   OR (m.kind='exact' AND MAX(n.business_date)<>MAX(b.business_date))))
                 OR (m.kind <> 'explained' AND COALESCE(SUM(COALESCE(r.amount_cents,n.amount_cents)), 0)
                                               <> COALESCE(SUM(l.amount_cents), 0)))",
    ),
    (
        "a noted payment has lost its electronic method or proof",
        "SELECT COUNT(*) FROM noted_payments n JOIN payment_methods m ON m.id = n.method_id
             LEFT JOIN photos p ON p.id = n.photo_id
             LEFT JOIN photo_links l ON l.kind = 'noted_payment' AND l.of_id = n.id
                 AND l.photo_id = n.photo_id AND l.removed_at IS NULL
             WHERE m.cash OR m.box OR (n.photo_id IS NOT NULL AND
                 (p.waiting OR p.shop_id IS DISTINCT FROM n.shop_id
                    OR l.shop_id IS DISTINCT FROM n.shop_id))",
    ),
    (
        "broken goods do not match what was decided about them",
        "SELECT COUNT(*) FROM sale_return_lines l WHERE broken AND cost_cents <> 0
             OR broken_left <> CASE WHEN broken THEN qty ELSE 0 END -
                 (SELECT COALESCE(SUM(qty), 0) FROM broken_checks WHERE return_line_id = l.id)",
    ),
    (
        "goods found good do not match stock movements",
        "SELECT COUNT(*) FROM broken_checks c JOIN sale_return_lines l ON l.id = c.return_line_id
         LEFT JOIN stock_moves m ON m.kind = 'count' AND m.line_id = c.id
         WHERE c.outcome = 'good' AND (m.shop_id = c.to_shop_id
             AND m.qty >= c.qty * l.units AND m.qty % (c.qty * l.units) = 0) IS NOT TRUE",
    ),
    (
        "returned amounts do not match returns",
        "SELECT COUNT(*) FROM sales s WHERE returned_cents <>
             (SELECT COALESCE(SUM(total_cents), 0) FROM sale_returns WHERE sale_id = s.id)",
    ),
    (
        "returned quantities do not match returns",
        "SELECT COUNT(*) FROM (SELECT id, returned_qty FROM sale_lines WHERE returned_qty <> 0) l
             FULL JOIN (SELECT sale_line_id, SUM(qty) AS qty FROM sale_return_lines
                        WHERE sale_line_id IS NOT NULL GROUP BY sale_line_id) r ON r.sale_line_id = l.id
         WHERE l.returned_qty IS DISTINCT FROM r.qty",
    ),
    (
        "return totals do not match their lines",
        "SELECT COUNT(*) FROM sale_returns r WHERE (total_cents, cost_cents) <>
             (SELECT COALESCE(SUM(amount_cents), 0), COALESCE(SUM(cost_cents), 0) FROM sale_return_lines WHERE return_id = r.id)",
    ),
    (
        "purchase totals do not match their lines",
        "SELECT COUNT(*) FROM purchases p WHERE NOT old_debt AND (goods_cents, freight_cents) <>
             (SELECT COALESCE(SUM(amount_cents), 0), COALESCE(SUM(freight_cents), 0) FROM purchase_lines WHERE purchase_id = p.id)",
    ),
    (
        "sale lines do not match stock movements",
        "SELECT COUNT(*) FROM sale_lines l
             FULL JOIN (SELECT line_id, ref_id, product_id, qty, value_cents FROM stock_moves
                        WHERE kind = 'sale') m ON m.line_id = l.id
         WHERE (m.ref_id, m.product_id, m.qty, m.value_cents) IS DISTINCT FROM
             (l.sale_id, COALESCE(l.stock_product_id, l.product_id), -l.qty * l.units, -l.cost_cents)",
    ),
    (
        "returns do not match stock movements",
        "SELECT COUNT(*) FROM sale_returns v WHERE
             (SELECT ROW(COALESCE(SUM(qty * units), 0), COALESCE(SUM(cost_cents), 0)) FROM sale_return_lines
              WHERE return_id = v.id AND NOT broken) <>
             (SELECT ROW(COALESCE(SUM(qty), 0), COALESCE(SUM(value_cents), 0)) FROM stock_moves
              WHERE kind = 'return' AND ref_id = v.id)",
    ),
    (
        "purchases do not match stock movements",
        "SELECT COUNT(*) FROM purchases v WHERE
             (SELECT ROW(COALESCE(SUM(stock_qty * units), 0), COALESCE(SUM(amount_cents + freight_cents), 0)) FROM purchase_lines WHERE purchase_id = v.id) <>
             (SELECT ROW(COALESCE(SUM(qty), 0), COALESCE(SUM(value_cents), 0)) FROM stock_moves
              WHERE kind = 'purchase' AND ref_id = v.id)",
    ),
    (
        "voided purchases do not match stock movements",
        "SELECT COUNT(*) FROM purchases v WHERE
             (SELECT ROW(COALESCE(SUM(-stock_qty * units), 0), COALESCE(SUM(-amount_cents - freight_cents), 0))
              FROM purchase_lines WHERE purchase_id = v.id AND v.voided) <>
             (SELECT ROW(COALESCE(SUM(qty), 0), COALESCE(SUM(value_cents), 0)) FROM stock_moves
              WHERE kind = 'void' AND ref_id = v.id)",
    ),
    (
        "transfers do not match stock movements",
        "SELECT COUNT(*) FROM transfer_lines l JOIN transfers t ON t.id = l.transfer_id
         LEFT JOIN (SELECT m.ref_id, m.product_id, SUM(m.qty) AS moved,
                           SUM(m.qty) FILTER (WHERE m.shop_id = t.shop_id) AS sent
                    FROM stock_moves m JOIN transfers t ON t.id = m.ref_id
                    WHERE m.kind = 'transfer' GROUP BY m.ref_id, m.product_id) m
             ON m.ref_id = l.transfer_id AND m.product_id = l.product_id
         WHERE COALESCE(m.moved, 0) <> -l.left_qty
            OR COALESCE(m.sent, 0) <> -l.qty +
                (SELECT COALESCE(SUM(qty), 0) FROM transfer_events
                 WHERE transfer_id = l.transfer_id AND product_id = l.product_id
                   AND kind IN ('back_to_sender', 'lost_by_sender'))",
    ),
    (
        "received quantities do not match stock movements",
        "SELECT COUNT(*) FROM transfer_lines l JOIN transfers t ON t.id = l.transfer_id
         WHERE l.received_qty <>
             (SELECT COALESCE(SUM(qty), 0) FROM stock_moves WHERE kind = 'transfer' AND ref_id = t.id
                  AND shop_id = t.to_shop_id AND product_id = l.product_id)
             + (SELECT COALESCE(SUM(CASE kind WHEN 'found' THEN qty ELSE -qty END), 0)
                FROM transfer_events WHERE transfer_id = t.id AND product_id = l.product_id
                  AND kind IN ('found', 'lost_by_receiver'))",
    ),
    (
        "transfer counts do not match what was recorded",
        "SELECT COUNT(*) FROM transfer_lines l WHERE counted_qty IS DISTINCT FROM
             (SELECT qty FROM transfer_events WHERE transfer_id = l.transfer_id
                  AND product_id = l.product_id AND kind = 'counted' ORDER BY id DESC LIMIT 1)
             OR ignored_qty > LEAST(GREATEST(0, COALESCE(counted_qty, 0) - received_qty),
                 (SELECT COALESCE(SUM(qty), 0) FROM transfer_events WHERE transfer_id = l.transfer_id
                  AND product_id = l.product_id AND kind = 'miscounted'))",
    ),
    (
        "counted goods never went into stock",
        "SELECT COUNT(*) FROM transfer_lines
         WHERE counted_qty > received_qty + ignored_qty
           AND counted_qty - received_qty - ignored_qty <= left_qty",
    ),
    (
        "transferred goods without a voucher line",
        "SELECT COUNT(*) FROM (SELECT DISTINCT ref_id, product_id FROM stock_moves WHERE kind = 'transfer') m
         WHERE NOT EXISTS (SELECT 1 FROM transfer_lines
             WHERE transfer_id = m.ref_id AND product_id = m.product_id)",
    ),
    (
        "stock movements without a voucher",
        "SELECT COUNT(*) FROM stock_moves m WHERE CASE kind
             WHEN 'return' THEN NOT EXISTS (SELECT 1 FROM sale_returns WHERE id = m.ref_id)
             WHEN 'purchase' THEN NOT EXISTS (SELECT 1 FROM purchases WHERE id = m.ref_id)
             WHEN 'void' THEN NOT EXISTS (SELECT 1 FROM purchases WHERE id = m.ref_id AND voided)
             WHEN 'transfer' THEN NOT EXISTS (SELECT 1 FROM transfers WHERE id = m.ref_id)
             WHEN 'purchase_return' THEN NOT EXISTS (SELECT 1 FROM purchase_returns WHERE id = m.ref_id)
             ELSE false END",
    ),
    (
        "daily totals do not match the vouchers",
        "SELECT COUNT(*) FROM day_totals t
             FULL JOIN (SELECT shop_id, business_date, COUNT(*) AS vouchers, SUM(total_cents) AS sales,
                               SUM(total_cents - paid_cents - credited_cents) AS due,
                               SUM(paid_cents) AS paid, SUM(discount_cents) AS discounts
                        FROM sales WHERE NOT old_debt GROUP BY 1, 2) s USING (shop_id, business_date)
             FULL JOIN (SELECT shop_id, business_date, SUM(total) AS returns, SUM(money) AS refunds
                        FROM (SELECT shop_id, business_date, total_cents AS total,
                                     refund_cents AS money FROM sale_returns
                              UNION ALL SELECT shop_id, business_date, 0, amount_cents
                              FROM ahead_paybacks) g GROUP BY 1, 2) r USING (shop_id, business_date)
             FULL JOIN (SELECT shop_id, business_date,
                               SUM(amount_cents) FILTER (WHERE NOT voided) AS receipts
                        FROM receipts GROUP BY 1, 2) p USING (shop_id, business_date)
             FULL JOIN (SELECT shop_id, business_date,
                               SUM(amount_cents) FILTER (WHERE NOT voided) AS expenses
                        FROM expenses GROUP BY 1, 2) e USING (shop_id, business_date)
             FULL JOIN (SELECT shop_id, business_date,
                               -SUM(qty) FILTER (WHERE kind = 'sale') AS sold,
                               -SUM(value_cents) FILTER (WHERE kind = 'sale') AS sold_cost,
                               SUM(value_cents) FILTER (WHERE kind = 'return') AS returned_cost,
                               SUM(value_cents) FILTER (WHERE kind = 'count') AS counts,
                               SUM(value_cents) FILTER (WHERE kind = 'correction') AS corrections,
                               SUM(value_cents) FILTER (WHERE kind = 'purchase_return') AS sent_back
                        FROM stock_moves
                        WHERE kind IN ('sale', 'return', 'count', 'correction', 'purchase_return')
                        GROUP BY 1, 2) m USING (shop_id, business_date)
             FULL JOIN (SELECT shop_id, business_date, SUM(given) AS given FROM (
                            SELECT shop_id, business_date, total_cents AS given FROM purchase_returns
                            UNION ALL SELECT shop_id, voided_on, -total_cents FROM purchase_returns
                            WHERE voided) g
                        GROUP BY 1, 2) b USING (shop_id, business_date)
         WHERE ROW(t.vouchers, t.sales_cents, t.due_cents, t.paid_cents, t.discounts_cents)
                 IS DISTINCT FROM ROW(COALESCE(s.vouchers, 0), COALESCE(s.sales, 0),
                     COALESCE(s.due, 0), COALESCE(s.paid, 0), COALESCE(s.discounts, 0))
            OR ROW(t.returns_cents, t.refunds_cents, t.receipts_cents, t.expenses_cents)
                 IS DISTINCT FROM ROW(COALESCE(r.returns, 0), COALESCE(r.refunds, 0),
                     COALESCE(p.receipts, 0), COALESCE(e.expenses, 0))
            OR ROW(t.sold_qty, t.sold_cost_cents, t.returned_cost_cents, t.counts_cents,
                   t.corrections_cents, t.supplier_returns_cents)
                 IS DISTINCT FROM ROW(COALESCE(m.sold, 0), COALESCE(m.sold_cost, 0),
                     COALESCE(m.returned_cost, 0), COALESCE(m.counts, 0),
                     COALESCE(m.corrections, 0), COALESCE(m.sent_back, 0) + COALESCE(b.given, 0))",
    ),
];

pub fn problems(db: &Connection) -> ApiResult<Vec<String>> {
    let mut found = Vec::new();
    for (message, sql) in CHECKS {
        let count: i64 = db.query_one(sql, (), |row| row.get(0))?;
        if count > 0 {
            found.push(format!("{message} ({count})"));
        }
    }
    let wrong = costs::disagreements(db)?;
    if wrong > 0 {
        found.push(format!(
            "stock values do not follow from their history ({wrong})"
        ));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::kyat;

    #[test]
    fn kyat_amounts_are_read_exactly_or_refused() {
        assert_eq!(kyat("1500"), Ok(150_000));
        assert_eq!(kyat("1,500.5"), Ok(150_050));
        assert_eq!(kyat("0.07"), Ok(7));
        assert_eq!(kyat("12.3400"), Ok(1_234));
        for bad in [
            "",
            "-5",
            "1.234",
            "1e3",
            "abc",
            "1.2.3",
            "1,5",
            "1500,50",
            "1500,000",
            ",500",
            "99999999999999999999",
        ] {
            assert!(kyat(bad).is_err(), "{bad}");
        }
    }
}
