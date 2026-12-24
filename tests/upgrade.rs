//! Opens a database made by an older version and checks that nothing is lost.

use std::path::Path;

use embryo_lite::{App, ops};
use rusqlite::Connection;

const VERSION_2: &str = include_str!("old/version2.sql");
const VERSION_9: &str = include_str!("old/version9.sql");

/// A shop that has bought, sold, sent and received goods.
const HISTORY: &str = "
    PRAGMA user_version = 2;
    INSERT INTO shops (id, code, name) VALUES (1, 'A', 'Shop A'), (2, 'B', 'Shop B');
    INSERT INTO users (id, username, password_hash, role) VALUES (1, 'owner', 'x', 'owner');
    INSERT INTO products (id, code, name, sale_unit, purchase_unit, search_text)
        VALUES (1, 'PEN', 'Pen', 'pcs', 'pcs', 'pen'), (2, 'INK', 'Ink', 'pcs', 'pcs', 'ink');
    INSERT INTO transfers (id, number, shop_id, to_shop_id, user_id, business_date)
        VALUES (1, 'A-T-000001', 1, 2, 1, '2026-01-02');
    INSERT INTO transfer_lines (transfer_id, product_id, qty, cost_cents)
        VALUES (1, 1, 2, 200), (1, 2, 1, 50), (1, 1, 3, 300);
    INSERT INTO sales (id, number, shop_id, user_id, business_date, created_at, total_cents, paid_cents)
        VALUES (1, 'B-S-000001', 2, 1, '2026-01-03', 0, 900, 900);
    INSERT INTO sale_lines (sale_id, product_id, qty, unit_price_cents, amount_cents, cost_cents)
        VALUES (1, 1, 3, 300, 900, 300);
    INSERT INTO receipts (number, shop_id, sale_id, user_id, business_date, amount_cents)
        VALUES ('B-R-000001', 2, 1, 1, '2026-01-03', 900);
    INSERT INTO stock_moves (shop_id, product_id, business_date, kind, ref_id, qty, value_cents, user_id)
        VALUES (1, 1, '2026-01-01', 'opening', NULL, 10, 1000, 1),
               (1, 2, '2026-01-01', 'opening', NULL, 4, 200, 1),
               (1, 1, '2026-01-02', 'transfer', 1, -2, -200, 1),
               (2, 1, '2026-01-02', 'transfer', 1, 2, 200, 1),
               (1, 2, '2026-01-02', 'transfer', 1, -1, -50, 1),
               (2, 2, '2026-01-02', 'transfer', 1, 1, 50, 1),
               (1, 1, '2026-01-02', 'transfer', 1, -3, -300, 1),
               (2, 1, '2026-01-02', 'transfer', 1, 3, 300, 1),
               (2, 1, '2026-01-03', 'sale', 1, -3, -300, 1);
    INSERT INTO stock (shop_id, product_id, qty, value_cents)
        VALUES (1, 1, 5, 500), (1, 2, 3, 150), (2, 1, 2, 200), (2, 2, 1, 50);";

fn text(path: &Path, query: &str) -> String {
    Connection::open(path)
        .unwrap()
        .query_row(query, [], |row| row.get(0))
        .unwrap()
}

/// Every table and index as SQLite describes it, without comments and spacing.
fn shape(path: &Path) -> Vec<String> {
    Connection::open(path)
        .unwrap()
        .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY type, name")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|sql| {
            sql.unwrap()
                .lines()
                .map(|line| line.split("--").next().unwrap())
                .collect::<String>()
                .replace([' ', '"'], "")
        })
        .collect()
}

#[test]
fn an_older_database_is_upgraded_and_the_old_one_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.db");
    let database = Connection::open(&old).unwrap();
    database.execute_batch(VERSION_2).unwrap();
    database.execute_batch(HISTORY).unwrap();
    drop(database);
    assert!(ops::check(&old).unwrap_err().contains("version 2"));

    // What a killed attempt left behind must not get in the way.
    std::fs::write(dir.path().join("old.db.upgrade.part"), "half").unwrap();
    drop(App::open(&old).unwrap());
    assert!(!dir.path().join("old.db.upgrade.part").exists());
    assert_eq!(ops::check(&old).unwrap(), Vec::<String>::new());
    let lines =
        "SELECT group_concat(product_id || ':' || qty || ':' || received_qty) FROM transfer_lines";
    assert_eq!(text(&old, lines), "1:5:5,2:1:1");
    let kept = dir.path().join("old.db.version2");
    let lines = "SELECT group_concat(qty) FROM transfer_lines";
    assert_eq!(text(&kept, lines), "2,1,3");

    let new = dir.path().join("new.db");
    drop(App::open(&new).unwrap());
    assert_eq!(shape(&old), shape(&new));
    // Opening it again changes nothing.
    drop(App::open(&old).unwrap());
}

#[test]
fn goods_that_passed_others_on_the_way_keep_their_cost() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.db");
    let database = Connection::open(&old).unwrap();
    database.execute_batch(VERSION_9).unwrap();
    drop(database);
    drop(App::open(&old).unwrap());
    assert_eq!(ops::check(&old).unwrap(), Vec::<String>::new());
    let sent = "SELECT qty || ':' || left_qty || ':' || left_cents FROM transfer_lines";
    assert_eq!(text(&old, sent), "11:10:100000");
}

#[test]
fn a_database_from_a_newer_or_forgotten_version_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    for version in [1, 99] {
        let path = dir.path().join(format!("{version}.db"));
        let database = Connection::open(&path).unwrap();
        database
            .pragma_update(None, "user_version", version)
            .unwrap();
        drop(database);
        let error = App::open(&path).err().unwrap();
        assert!(error.contains(&format!("version {version}")), "{error}");
    }
    let foreign = dir.path().join("foreign.db");
    Connection::open(&foreign)
        .unwrap()
        .execute_batch("CREATE TABLE other (id INTEGER)")
        .unwrap();
    assert!(App::open(&foreign).is_err());
    let missing = dir.path().join("missing.db");
    assert!(App::open_existing(&missing).is_err());
    assert!(!missing.exists());
    std::fs::write(&missing, "").unwrap();
    assert!(App::open_existing(&missing).is_err());
}
