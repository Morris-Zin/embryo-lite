//! Command-line jobs run on the server: import, backup and self-check.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Deserialize;

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::costs;
use crate::db;
use crate::error::ApiResult;
use crate::links::{self, Holder};
use crate::money;
use crate::parties::{Kind, Party};
use crate::products::{self, NewProduct, Source};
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

/// Reads kyat such as `1500` or `1500.50` into cents. Anything else is refused.
fn kyat(value: &str) -> Result<i64, String> {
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

/// Imports a CSV file whole or not at all. Returns how many rows were added.
/// `kind` is `products`, `customers`, `suppliers`, or `stock` with a shop code.
pub async fn import(
    app: &App,
    kind: &str,
    shop: Option<&str>,
    file: &Path,
) -> Result<usize, String> {
    let bytes = std::fs::read(file).map_err(|error| error.to_string())?;
    let (kind, shop) = (kind.to_owned(), shop.map(str::to_owned));
    let outcome = app
        .db
        .write(move |db| {
            // The inner result carries a readable message; the savepoint undoes a bad file.
            db.execute_batch("SAVEPOINT import")?;
            let result = import_rows(db, &kind, shop.as_deref(), &bytes);
            if result.is_err() {
                db.execute_batch("ROLLBACK TO import")?;
            }
            db.execute_batch("RELEASE import")?;
            Ok(result)
        })
        .await;
    outcome.map_err(|error| error.code.to_owned())?
}

fn import_rows(
    db: &Transaction,
    kind: &str,
    shop: Option<&str>,
    bytes: &[u8],
) -> Result<usize, String> {
    let owner = Session::owner(db).map_err(|_| "create the owner account first".to_owned())?;
    match kind {
        "products" => {
            let mut links = Vec::new();
            let count = each(bytes, |row: ProductRow| {
                add_product(db, &owner, row, &mut links)
            })?;
            // The piece may come after its packing code in the file.
            for link in links {
                add_link(db, &owner, &link)?;
            }
            Ok(count)
        }
        "customers" => each(bytes, |row: PartyRow| add_party(db, Kind::Customers, &row)),
        "suppliers" => each(bytes, |row: PartyRow| add_party(db, Kind::Suppliers, &row)),
        "stock" => {
            let code = shop.ok_or("name the shop: import stock <shop code> <file>")?;
            let shop: i64 = db
                .query_row(
                    "SELECT id FROM shops WHERE code = ?1",
                    [text::code(code).to_uppercase()],
                    |row| row.get(0),
                )
                .map_err(|_| format!("there is no shop with code {code}"))?;
            each(bytes, |row: StockRow| add_stock(db, &owner, shop, &row))
        }
        _ => Err(format!("cannot import \"{kind}\"")),
    }
}

fn each<T: serde::de::DeserializeOwned>(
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
    let base: Option<i64> = db
        .prepare_cached("SELECT id FROM products WHERE code = ?1")
        .and_then(|mut found| {
            found
                .query_row([text::code(&link.pack_of)], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    let base = base.ok_or_else(|| {
        format!(
            "{}: there is no product with code {}",
            link.code, link.pack_of
        )
    })?;
    links::set(db, owner, link.id, base, link.units)
        .map(drop)
        .map_err(|error| format!("{}: {}", link.code, error.code))
}

fn add_product(
    db: &Connection,
    owner: &Session,
    row: ProductRow,
    links: &mut Vec<PackRow>,
) -> Result<(), String> {
    let mut prices = BTreeMap::new();
    let columns = [row.price1, row.price2, row.price3, row.price4, row.price5];
    for (level, price) in (1..).zip(columns) {
        if let Some(price) = price {
            prices.insert(level, Some(kyat(&price)?));
        }
    }
    let has_prices = !prices.is_empty();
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
        (Some(pack_of), Some(units)) if !has_prices => links.push(PackRow {
            code,
            id,
            pack_of,
            units,
        }),
        (Some(_), Some(_)) => {
            return Err(format!(
                "{code}: a packing code takes its prices from the piece"
            ));
        }
        _ => return Err(format!("{code}: pack_of and pack_units belong together")),
    }
    Ok(())
}

fn add_party(db: &Connection, kind: Kind, row: &PartyRow) -> Result<(), String> {
    Party::check(&row.name, &row.phone, row.address.as_deref().unwrap_or(""))
        .and_then(|party| party.insert(db, kind, false))
        .map(drop)
        .map_err(|error| format!("{} {}: {}", row.name, row.phone, error.code))
}

fn add_stock(db: &Connection, owner: &Session, shop: i64, row: &StockRow) -> Result<(), String> {
    let unit = kyat(&row.unit_cost)?;
    let result = || -> ApiResult<()> {
        let product: Option<i64> = db
            .prepare_cached("SELECT id FROM products WHERE code = ?1")?
            .query_row([text::code(&row.code)], |row| row.get(0))
            .optional()?;
        let product = product.ok_or_else(|| crate::ApiError::invalid("unknown_product"))?;
        let holder = Holder::of(db, product)?;
        if holder.id != product {
            // Otherwise a box and its pieces could be entered twice.
            return Err(crate::ApiError::invalid("enter_stock_in_pieces"));
        }
        let (held, _) = products::on_hand(db, shop, product)?;
        if held > 0 {
            return Err(crate::ApiError::conflict("already_has_stock"));
        }
        let qty = money::check_qty(row.qty)?;
        let date = clock::text(clock::today());
        let source = Source {
            shop,
            user: owner.user_id,
            date: &date,
            kind: "opening",
            ref_id: None,
        };
        products::stock_in(db, source, product, qty, money::times(unit, qty)?)
    };
    result().map_err(|error| format!("{}: {}", row.code, error.code))
}

/// Writes a complete copy of the live database to a new file.
pub fn backup(database: &Path, target: &Path) -> Result<(), String> {
    if target.exists() {
        return Err(format!("{} already exists", target.display()));
    }
    let target = target.to_str().ok_or("the backup path is not valid text")?;
    let connection = open_existing(database)?;
    connection
        .execute("VACUUM INTO ?1", [target])
        .map_err(|error| error.to_string())?;
    let copy = open_existing(Path::new(target))?;
    std::fs::File::open(target)
        .and_then(|file| file.sync_all())
        .map_err(|error| error.to_string())?;
    let problems = problems(&copy).map_err(|error| error.to_string())?;
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("the copy has problems: {}", problems.join("; ")))
    }
}

/// Recomputes every total from the vouchers and reports anything that disagrees.
pub fn check(database: &Path) -> Result<Vec<String>, String> {
    open_existing(database)
        .and_then(|connection| problems(&connection).map_err(|error| error.to_string()))
}

fn open_existing(path: &Path) -> Result<Connection, String> {
    let connection = open_any_version(path)?;
    match db::version(&connection)? {
        db::SCHEMA_VERSION => Ok(connection),
        other => Err(format!(
            "{} has version {other}, not {}. Starting the server upgrades it.",
            path.display(),
            db::SCHEMA_VERSION
        )),
    }
}

pub fn open_any_version(path: &Path) -> Result<Connection, String> {
    if !path.exists() {
        return Err(format!(
            "there is no database at {}. create-owner makes a new one.",
            path.display()
        ));
    }
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if db::version(&connection)? == 0 {
        return Err(format!("{} is not a shop database", path.display()));
    }
    Ok(connection)
}

const CHECKS: &[(&str, &str)] = &[
    (
        "the cost of transferred goods is not all accounted for",
        "SELECT COUNT(*) FROM (SELECT product_id, SUM(v) AS total FROM (
                 SELECT product_id, value_cents AS v FROM stock_moves
                 WHERE kind IN ('transfer', 'transfer_correction')
                 UNION ALL SELECT product_id, left_cents FROM transfer_lines)
             GROUP BY product_id HAVING total <> 0)",
    ),
    (
        "stock does not match its movements",
        "SELECT COUNT(*) FROM (
             SELECT shop_id, product_id, SUM(qty) AS q, SUM(value_cents) AS v FROM (
                 SELECT shop_id, product_id, qty, value_cents FROM stock
                 UNION ALL SELECT shop_id, product_id, -qty, -value_cents FROM stock_moves)
             GROUP BY shop_id, product_id HAVING q <> 0 OR v <> 0)",
    ),
    (
        "sale totals do not match their lines",
        "SELECT COUNT(*) FROM sales s WHERE total_cents <>
             (SELECT COALESCE(SUM(amount_cents), 0) FROM sale_lines WHERE sale_id = s.id)",
    ),
    (
        "sale lines are not quantity times price minus discount",
        "SELECT COUNT(*) FROM sale_lines WHERE amount_cents <> CASE foc WHEN 1 THEN 0
             ELSE qty * unit_price_cents - discount_cents - voucher_discount_cents END",
    ),
    (
        "purchase lines are not quantity times price minus discount",
        "SELECT COUNT(*) FROM purchase_lines WHERE amount_cents <> CASE foc WHEN 1 THEN 0
             ELSE purchase_qty * unit_price_cents - discount_cents - voucher_discount_cents END",
    ),
    (
        "voucher discounts do not match their lines",
        "SELECT (SELECT COUNT(*) FROM sales v WHERE discount_cents <>
                    (SELECT SUM(voucher_discount_cents) FROM sale_lines WHERE sale_id = v.id))
              + (SELECT COUNT(*) FROM purchases v WHERE discount_cents <>
                    (SELECT SUM(voucher_discount_cents) FROM purchase_lines WHERE purchase_id = v.id))",
    ),
    (
        "a packing code holds stock of its own",
        "SELECT COUNT(*) FROM products p WHERE base_product_id IS NOT NULL
             AND (EXISTS (SELECT 1 FROM stock WHERE product_id = p.id AND qty <> 0)
                  OR EXISTS (SELECT 1 FROM prices WHERE product_id = p.id)
                  OR EXISTS (SELECT 1 FROM products b WHERE b.id = p.base_product_id
                             AND b.base_product_id IS NOT NULL))",
    ),
    (
        "money received on sales does not match receipts and refunds",
        "SELECT COUNT(*) FROM sales s WHERE paid_cents <>
             (SELECT COALESCE(SUM(amount_cents), 0) FROM receipts WHERE sale_id = s.id AND voided = 0)
             - (SELECT COALESCE(SUM(refund_cents), 0) FROM sale_returns WHERE sale_id = s.id)",
    ),
    (
        "money paid for purchases does not match the payments",
        "SELECT COUNT(*) FROM purchases p WHERE paid_cents <>
             (SELECT COALESCE(SUM(amount_cents), 0) FROM supplier_payments WHERE purchase_id = p.id AND voided = 0)",
    ),
    (
        "broken goods do not match what was decided about them",
        "SELECT COUNT(*) FROM sale_return_lines l WHERE (broken = 0 OR cost_cents = 0) IS NOT 1
             OR broken_left <> broken * qty -
                 (SELECT COALESCE(SUM(qty), 0) FROM broken_checks WHERE return_line_id = l.id)",
    ),
    (
        "goods found good do not match stock movements",
        "SELECT COUNT(*) FROM broken_checks c JOIN sale_return_lines l ON l.id = c.return_line_id
         LEFT JOIN stock_moves m ON m.id = c.move_id
         WHERE c.outcome = 'good' AND (m.kind = 'count' AND m.shop_id = c.to_shop_id
             AND m.qty >= c.qty * l.units AND m.qty % (c.qty * l.units) = 0) IS NOT 1",
    ),
    (
        "returned amounts do not match returns",
        "SELECT COUNT(*) FROM sales s WHERE returned_cents <>
             (SELECT COALESCE(SUM(total_cents), 0) FROM sale_returns WHERE sale_id = s.id)",
    ),
    (
        "returned quantities do not match returns",
        "SELECT COUNT(*) FROM sale_lines l WHERE returned_qty <>
             (SELECT COALESCE(SUM(qty), 0) FROM sale_return_lines WHERE sale_line_id = l.id)",
    ),
    (
        "return totals do not match their lines",
        "SELECT COUNT(*) FROM sale_returns r WHERE (total_cents, cost_cents) <>
             (SELECT COALESCE(SUM(amount_cents), 0), COALESCE(SUM(cost_cents), 0) FROM sale_return_lines WHERE return_id = r.id)",
    ),
    (
        "purchase totals do not match their lines",
        "SELECT COUNT(*) FROM purchases p WHERE (goods_cents, freight_cents) <>
             (SELECT COALESCE(SUM(amount_cents), 0), COALESCE(SUM(freight_cents), 0) FROM purchase_lines WHERE purchase_id = p.id)",
    ),
    (
        "sales do not match stock movements",
        "SELECT COUNT(*) FROM sales v WHERE
             (SELECT COALESCE(SUM(-qty * units), 0), COALESCE(SUM(-cost_cents), 0) FROM sale_lines WHERE sale_id = v.id) <>
             (SELECT COALESCE(SUM(qty), 0), COALESCE(SUM(value_cents), 0) FROM stock_moves
              WHERE kind = 'sale' AND ref_id = v.id)",
    ),
    (
        "returns do not match stock movements",
        "SELECT COUNT(*) FROM sale_returns v WHERE
             (SELECT COALESCE(SUM(qty * units), 0), COALESCE(SUM(cost_cents), 0) FROM sale_return_lines
              WHERE return_id = v.id AND broken = 0) <>
             (SELECT COALESCE(SUM(qty), 0), COALESCE(SUM(value_cents), 0) FROM stock_moves
              WHERE kind = 'return' AND ref_id = v.id)",
    ),
    (
        "purchases do not match stock movements",
        "SELECT COUNT(*) FROM purchases v WHERE
             (SELECT COALESCE(SUM(stock_qty * units), 0), COALESCE(SUM(amount_cents + freight_cents), 0) FROM purchase_lines WHERE purchase_id = v.id) <>
             (SELECT COALESCE(SUM(qty), 0), COALESCE(SUM(value_cents), 0) FROM stock_moves
              WHERE kind = 'purchase' AND ref_id = v.id)",
    ),
    (
        "voided purchases do not match stock movements",
        "SELECT COUNT(*) FROM purchases v WHERE
             (SELECT COALESCE(SUM(-stock_qty * units), 0) * v.voided, COALESCE(SUM(-amount_cents - freight_cents), 0) * v.voided
              FROM purchase_lines WHERE purchase_id = v.id) <>
             (SELECT COALESCE(SUM(qty), 0), COALESCE(SUM(value_cents), 0) FROM stock_moves
              WHERE kind = 'void' AND ref_id = v.id)",
    ),
    (
        "transfers do not match stock movements",
        "SELECT COUNT(*) FROM transfer_lines l JOIN transfers t ON t.id = l.transfer_id
         LEFT JOIN (SELECT ref_id, product_id, SUM(qty) AS moved,
                           SUM(qty) FILTER (WHERE qty < 0) AS sent
                    FROM stock_moves WHERE kind = 'transfer' GROUP BY ref_id, product_id) m
             ON m.ref_id = l.transfer_id AND m.product_id = l.product_id
         WHERE COALESCE(m.moved, 0) <> -l.left_qty
            OR COALESCE(m.sent, 0) <> -l.qty - (SELECT COALESCE(SUM(qty), 0) FROM transfer_events
                WHERE transfer_id = l.transfer_id AND product_id = l.product_id AND kind = 'also_sent')",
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
        "SELECT COUNT(*) FROM transfer_lines l WHERE counted_qty IS NOT
             (SELECT qty FROM transfer_events WHERE transfer_id = l.transfer_id
                  AND product_id = l.product_id AND kind = 'counted' ORDER BY id DESC LIMIT 1)
             OR ignored_qty > MIN(MAX(0, COALESCE(counted_qty, 0) - received_qty),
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
             WHEN 'sale' THEN NOT EXISTS (SELECT 1 FROM sales WHERE id = m.ref_id)
             WHEN 'return' THEN NOT EXISTS (SELECT 1 FROM sale_returns WHERE id = m.ref_id)
             WHEN 'purchase' THEN NOT EXISTS (SELECT 1 FROM purchases WHERE id = m.ref_id)
             WHEN 'void' THEN NOT EXISTS (SELECT 1 FROM purchases WHERE id = m.ref_id AND voided = 1)
             WHEN 'transfer' THEN NOT EXISTS (SELECT 1 FROM transfers WHERE id = m.ref_id)
             ELSE 0 END",
    ),
    (
        "daily totals do not match the vouchers",
        "SELECT COUNT(*) FROM (SELECT 1 FROM (
                 SELECT shop_id, business_date, 1 AS vouchers, total_cents AS sales_cents,
                            total_cents - returned_cents - paid_cents AS due_cents, 0 AS returns_cents,
                            0 AS refunds_cents, 0 AS receipts_cents, 0 AS expenses_cents, 0 AS goods_cost_cents,
                            0 AS counts_cents, 0 AS corrections_cents
                     FROM sales
                     UNION ALL
                 SELECT shop_id, business_date, 0, 0, 0, total_cents, refund_cents, 0, 0, 0, 0, 0
                     FROM sale_returns
                     UNION ALL
                 SELECT shop_id, business_date, 0, 0, 0, 0, 0, amount_cents * (1 - voided), 0, 0, 0, 0
                     FROM receipts
                     UNION ALL
                 SELECT shop_id, business_date, 0, 0, 0, 0, 0, 0, amount_cents * (1 - voided), 0, 0, 0
                     FROM expenses
                     UNION ALL
                 SELECT shop_id, business_date, 0, 0, 0, 0, 0, 0, 0,
                            CASE WHEN kind IN ('sale', 'return') THEN -value_cents ELSE 0 END,
                            CASE kind WHEN 'count' THEN value_cents ELSE 0 END,
                            CASE kind WHEN 'correction' THEN value_cents ELSE 0 END
                     FROM stock_moves
                     WHERE kind IN ('sale', 'return', 'count', 'correction')
                 UNION ALL
                 SELECT shop_id, business_date, -vouchers, -sales_cents, -due_cents, -returns_cents,
                        -refunds_cents, -receipts_cents, -expenses_cents, -goods_cost_cents,
                        -counts_cents, -corrections_cents
                 FROM day_totals
             ) GROUP BY shop_id, business_date
             HAVING SUM(vouchers) <> 0 OR SUM(sales_cents) <> 0 OR SUM(due_cents) <> 0
                 OR SUM(returns_cents) <> 0 OR SUM(refunds_cents) <> 0 OR SUM(receipts_cents) <> 0
                 OR SUM(expenses_cents) <> 0 OR SUM(goods_cost_cents) <> 0
                 OR SUM(counts_cents) <> 0 OR SUM(corrections_cents) <> 0)",
    ),
];

fn problems(db: &Connection) -> rusqlite::Result<Vec<String>> {
    // One moment in time, because people may be selling while this runs.
    let db = &db.unchecked_transaction()?;
    let mut found = Vec::new();
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        found.push(format!("the file is damaged: {integrity}"));
    }
    let broken = db
        .prepare("PRAGMA foreign_key_check")?
        .query_map([], |_| Ok(()))?
        .count();
    if broken > 0 {
        found.push(format!("{broken} rows point to missing records"));
    }
    for (message, sql) in CHECKS {
        let count: i64 = db.query_row(sql, [], |row| row.get(0))?;
        if count > 0 {
            found.push(format!("{message} ({count})"));
        }
    }
    let wrong = costs::disagreements(db)
        .map_err(|error| rusqlite::Error::InvalidParameterName(error.code.to_owned()))?;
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
