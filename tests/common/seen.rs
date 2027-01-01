//! What somebody who looks at the shops right now has in front of them.
//!
//! Requests that replace a record or act on a debt, a stock or a voucher have to say what the
//! person saw. Most tests are about something else, so this adds it wherever it is left out.

use serde_json::{Value, json};

use super::Database;

pub fn look(db: &Database, method: &str, path: &str, body: &mut Value) {
    if !body.is_object() {
        return;
    }
    let path = path.split('?').next().unwrap_or(path);
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let number = |sql: String| db.query(&sql, |row| row.get::<_, i64>(0)).first().copied();
    let version = |table: &str, id: &str| version(db, table, id.parse().ok()?);
    let of = |value: &Value, field: &str| value[field].as_i64().unwrap_or(0);
    match (method, &parts[..]) {
        ("PUT", ["staff"]) => {
            let id = of(body, "user_id").to_string();
            add(body, "version", version("users", &id));
        }
        ("PUT", ["parties", kind, id]) if matches!(*kind, "customers" | "suppliers") => {
            add(body, "version", version(kind, id));
        }
        ("PUT", [table, id]) => {
            let table = table.replace('-', "_");
            let edited = "products shops people payment_methods bank_accounts orders owed_goods parked short_names customer_groups new_books product_groups product_subgroups";
            if edited.split(' ').any(|name| name == table) {
                add(body, "version", version(&table, id));
            }
        }
        ("POST", ["stock-adjustments"]) => {
            let shop = of(body, "shop_id");
            let look = |line: &mut Value| {
                let product = of(line, "product_id");
                let held = number(format!(
                    "SELECT s.qty FROM stock s JOIN products p ON s.product_id = COALESCE(p.base_product_id, p.id)
                     WHERE p.id = {product} AND s.shop_id = {shop}"
                ));
                add(line, "seen_qty", held);
            };
            match body.get_mut("lines").and_then(Value::as_array_mut) {
                Some(lines) => lines.iter_mut().for_each(look),
                None => look(body),
            }
        }
        ("POST", ["sales", id, "receipts"] | ["old-debts", id, "correct"]) => {
            let sql = "SELECT total_cents - paid_cents - credited_cents FROM sales WHERE id =";
            add(body, "seen_due_cents", number(format!("{sql} {id}")));
        }
        ("POST", ["customers", id, "receipts"]) => {
            let sql = "SELECT COALESCE(SUM(total_cents - paid_cents - credited_cents), 0)::BIGINT
                       FROM sales
                       WHERE customer_id =";
            add(body, "seen_due_cents", number(format!("{sql} {id}")));
        }
        // Only for somebody who has money with one shop. Otherwise the test says what it saw.
        ("POST", ["customers", id, "paybacks"]) => {
            let sql = "SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM customer_ahead WHERE customer_id =";
            add(body, "seen_ahead_cents", number(format!("{sql} {id}")));
        }
        ("POST", ["old-ahead"]) => {
            let (customer, shop) = (of(body, "customer_id"), of(body, "shop_id"));
            let before = number(format!(
                "SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM old_ahead
                 WHERE customer_id = {customer} AND shop_id = {shop}"
            ));
            add(body, "seen_amount_cents", before);
        }
        ("POST", ["purchases", id, "payments"]) => {
            let sql = "SELECT goods_cents - paid_cents - credited_cents FROM purchases WHERE id =";
            add(body, "seen_due_cents", number(format!("{sql} {id}")));
        }
        ("POST", ["old-supplier-debts", id, "correct"]) => {
            let sql = "SELECT goods_cents FROM purchases WHERE id =";
            add(body, "seen_goods_cents", number(format!("{sql} {id}")));
        }
        ("POST", ["purchase-returns", id, "receive"]) => {
            let sql = "SELECT total_cents - received_cents - credited_cents FROM purchase_returns WHERE id =";
            add(body, "seen_open_cents", number(format!("{sql} {id}")));
        }
        ("POST", ["corrections"]) => {
            let less = body.get_mut("less").and_then(Value::as_array_mut);
            for line in less.into_iter().flatten() {
                let sql = "SELECT returned_qty FROM sale_lines WHERE id =";
                let seen = number(format!("{sql} {}", of(line, "sale_line_id")));
                add(line, "seen_returned_qty", seen);
            }
        }
        ("POST", ["returns" | "purchase-returns"]) => {
            for line in lines(body) {
                for (kind, column, field) in [
                    ("sale", "returned_qty", "seen_returned_qty"),
                    ("purchase", "returned_stock_qty", "seen_returned_stock_qty"),
                ] {
                    let id = of(line, &format!("{kind}_line_id"));
                    if id != 0 {
                        let sql = format!("SELECT {column} FROM {kind}_lines WHERE id = {id}");
                        add(line, field, number(sql));
                    }
                }
            }
        }
        _ => {}
    }
}

/// The `version` that a record is shown with.
pub fn version(db: &Database, table: &str, id: i64) -> Option<i64> {
    let sql = match table {
        "products" => format!(
            "SELECT p.version
                + COALESCE((SELECT MAX(id) FROM price_changes WHERE product_id = p.id), 0)
                + GREATEST(p.version, (SELECT MAX(id) FROM price_changes WHERE product_id = p.base_product_id))
             FROM products p WHERE p.id = {id}"
        ),
        _ => format!("SELECT version FROM {table} WHERE id = {id}"),
    };
    db.query(&sql, |row| row.get::<_, i64>(0)).first().copied()
}

/// The same for a count of the shelf in `shop`.
pub fn look_at_shelf(db: &Database, shop: i64, body: &mut Value) {
    for line in lines(body) {
        let product = line["product_id"].as_i64().unwrap_or(0);
        let newest = db.query(
            &format!(
                "SELECT GREATEST(m.last_move, p.count_from)
                 FROM products p LEFT JOIN stock m ON m.shop_id = {shop}
                     AND m.product_id = COALESCE(p.base_product_id, p.id)
                 WHERE p.id = {product}"
            ),
            |row| row.get::<_, i64>(0),
        );
        add(line, "last_move", newest.first().copied());
    }
}

fn lines(body: &mut Value) -> &mut [Value] {
    match body.get_mut("lines").and_then(Value::as_array_mut) {
        Some(lines) => lines,
        None => &mut [],
    }
}

fn add(to: &mut Value, field: &str, seen: Option<i64>) {
    if let Some(fields) = to.as_object_mut() {
        fields.entry(field).or_insert(json!(seen.unwrap_or(0)));
    }
}
