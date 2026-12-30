//! Brings the database of shops that already sell to the version of this program, with
//! everything in it.
//!
//! An empty database gets the newest tables at once, from `schema.sql` and `work.sql`. So every
//! change of the tables is written twice: there, and here as a step for databases that have
//! data. `tests/upgrades.rs` compares the two.

use std::sync::Arc;

use serde_json::Value;

use crate::db::{self, Connection, SCHEMA_VERSION, lock};
use crate::error::{ApiError, ApiResult};
use crate::ops;

/// The oldest version whose data can be kept.
const FIRST: i64 = 26;

/// The first one leads from `FIRST` to the version after it, and so on.
const STEPS: &[&str] = &[
    include_str!("upgrade_27.sql"),
    include_str!("upgrade_28.sql"),
    include_str!("upgrade_29.sql"),
    include_str!("upgrades/carried.sql"),
    include_str!("upgrades/phones.sql"),
    include_str!("upgrades/late_entries.sql"),
    include_str!("upgrades/payment_groups.sql"),
    include_str!("upgrades/noted_payments.sql"),
    include_str!("upgrades/between_shops.sql"),
    include_str!("upgrades/beside.sql"),
    include_str!("upgrades/product_groups.sql"),
    "ALTER TABLE sales ADD COLUMN salesperson_id BIGINT REFERENCES people(id)",
    "CREATE INDEX old_sale_lines_product ON old_sale_lines(product_id)
         WHERE product_id IS NOT NULL;
     CREATE INDEX old_purchase_lines_product ON old_purchase_lines(product_id)
         WHERE product_id IS NOT NULL",
    "ALTER TABLE sides ADD COLUMN brought BIGINT",
    // Existing shops may have a zero mark outstanding, even on an unlinked
    // product. Its first link after the upgrade must take a fresh number.
    "ALTER TABLE products ADD COLUMN count_from BIGINT NOT NULL DEFAULT 0;
     ALTER TABLE products ALTER COLUMN count_from SET DEFAULT -1",
    concat!(
        include_str!("upgrades/copy_updates.sql"),
        include_str!("upgrades/party_search.sql")
    ),
    include_str!("upgrades/badge.sql"),
    // Returns that are in the books keep their cost.
    "ALTER TABLE sale_return_lines ADD COLUMN old_rule BOOLEAN NOT NULL DEFAULT true;
     ALTER TABLE sale_return_lines ALTER COLUMN old_rule SET DEFAULT false",
];

const _: () = assert!(
    FIRST + STEPS.len() as i64 == SCHEMA_VERSION,
    "a new SCHEMA_VERSION needs a step here, see docs/safe-changes.md"
);

/// Does all steps that are missing, then recalculates every total, and saves only if everything
/// adds up. Returns the version from before.
pub fn upgrade(address: &str) -> Result<i64, String> {
    db::apart(|| {
        let db = Connection::open(address)
            .map_err(|error| format!("cannot open the database: {error}"))?;
        run(&db, FIRST, STEPS)
    })
}

fn run(db: &Connection, first: i64, steps: &[&str]) -> Result<i64, String> {
    let newest = first + steps.len() as i64;
    let done = db.transaction(&Arc::default(), |db| {
        lock::tables(db)?;
        let found = db::version(db)?
            .ok_or_else(|| stopped("there are no shops in this database".to_owned()))?;
        let missing = usize::try_from(found - first).ok();
        let missing = missing.and_then(|done| steps.get(done..)).ok_or_else(|| {
            stopped(format!(
                "this program cannot upgrade database version {found}, only {first} to {newest}"
            ))
        })?;
        if missing.is_empty() {
            return Ok(found);
        }
        nobody_else(db)?;
        let transaction = || -> db::Result<String> {
            db.query_one("SELECT pg_current_xact_id()::TEXT", (), |row| row.get(0))
        };
        let whole = transaction()?;
        for (step, version) in missing.iter().zip(found + 1..) {
            // What is only checked at the end of a transaction is checked here, where it can be told.
            db.batch(step)
                .and_then(|()| db.batch("SET CONSTRAINTS ALL IMMEDIATE"))
                .map_err(|error| {
                    stopped(format!("the step to version {version} failed: {error}"))
                })?;
            if transaction()? != whole {
                return Err(stopped(format!(
                    "the step to version {version} has a COMMIT or ROLLBACK in it, so it may be half done"
                )));
            }
        }
        db.execute("UPDATE schema_version SET version = $1", [newest])?;
        let problems = ops::problems(db)?;
        if !problems.is_empty() {
            return Err(stopped(problems.join("\n")));
        }
        // A server may have come back meanwhile, and now waits to write as it did before.
        nobody_else(db).map(|()| found)
    });
    done.map_err(|error| match error.detail {
        Value::String(why) => why,
        _ => error.code.to_owned(),
    })
}

/// A server that is working would go on writing as it did before. One without connections finds
/// out when it opens the next (`Pool::open`).
fn nobody_else(db: &Connection) -> ApiResult<()> {
    // Otherwise PostgreSQL gives the same answer again. Its own helpers have no user.
    db.batch("SELECT pg_stat_clear_snapshot()")?;
    let others: i64 = db.query_one(
        "SELECT COUNT(*) FROM pg_stat_activity
         WHERE datname = current_database() AND usesysid IS NOT NULL
             AND pid <> pg_backend_pid()",
        (),
        |row| row.get(0),
    )?;
    match others {
        0 => Ok(()),
        _ => Err(stopped(format!(
            "stop the server first: this database has {others} other connections"
        ))),
    }
}

fn stopped(why: String) -> ApiError {
    ApiError::invalid("not_upgraded").with(Value::String(why))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADD: &str = "ALTER TABLE shops ADD colour TEXT NOT NULL DEFAULT 'blue'";

    /// Shops in a new database, which goes away with it.
    struct Shops {
        server: Connection,
        name: &'static str,
        address: String,
    }

    impl Shops {
        fn open(name: &'static str) -> Self {
            let server = std::env::var("EMBRYO_TEST_DB")
                .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
            let end = server.rfind('/').unwrap();
            let address = format!("{}/{name}", &server[..end]);
            let server = Connection::open(&server).unwrap();
            server
                .batch(&format!("DROP DATABASE IF EXISTS {name}"))
                .unwrap();
            server.batch(&format!("CREATE DATABASE {name}")).unwrap();
            let db = db::prepare(&address, true).unwrap();
            db.batch("INSERT INTO shops (code, name) VALUES ('A', 'Shop A')")
                .unwrap();
            Self {
                server,
                name,
                address,
            }
        }

        fn upgrade(&self, steps: &[&str]) -> Result<i64, String> {
            run(
                &Connection::open(&self.address).unwrap(),
                SCHEMA_VERSION,
                steps,
            )
        }

        fn now(&self) -> (i64, i64) {
            let db = Connection::open(&self.address).unwrap();
            let columns = "SELECT COUNT(*) FROM information_schema.columns
                           WHERE table_name = 'shops' AND column_name IN ('colour', 'size')";
            let added = db.query_one(columns, (), |row| row.get(0)).unwrap();
            (db::version(&db).unwrap().unwrap(), added)
        }
    }

    impl Drop for Shops {
        fn drop(&mut self) {
            let gone = format!("DROP DATABASE {} WITH (FORCE)", self.name);
            self.server.batch(&gone).unwrap();
        }
    }

    #[test]
    fn missing_steps_are_done_once() {
        let shops = Shops::open("embryo_steps_once");
        let (first, second) = (SCHEMA_VERSION, SCHEMA_VERSION + 1);
        assert_eq!(shops.upgrade(&[ADD]), Ok(first));
        assert_eq!(shops.now(), (second, 1));
        let steps = [ADD, "ALTER TABLE shops ADD size BIGINT"];
        assert_eq!(shops.upgrade(&steps), Ok(second));
        assert_eq!(shops.upgrade(&steps), Ok(second + 1));
        assert_eq!(shops.now(), (second + 1, 2));
        // The program before cannot go back.
        assert!(
            shops
                .upgrade(&[ADD])
                .unwrap_err()
                .contains("cannot upgrade")
        );
    }

    #[test]
    fn nothing_is_saved_when_a_step_fails_or_the_totals_are_wrong() {
        let shops = Shops::open("embryo_steps_fail");
        let unchanged = (SCHEMA_VERSION, 0);
        let error = shops.upgrade(&[ADD, "ALTER TABLE nowhere ADD size BIGINT"]);
        let version = SCHEMA_VERSION + 2;
        let expected = format!("the step to version {version} failed");
        assert!(error.unwrap_err().starts_with(&expected));
        assert_eq!(shops.now(), unchanged);

        let goods = "INSERT INTO products (code, name, sale_unit, purchase_unit, search_text)
                VALUES ('P', 'Pen', 'pcs', 'pcs', 'pen');
            INSERT INTO stock (shop_id, product_id, qty, value_cents, layers)
            SELECT s.id, p.id, 5, 100, '{5, 100}' FROM shops s, products p";
        let error = shops.upgrade(&[ADD, goods]).unwrap_err();
        assert!(
            error.contains("stock does not match its movements"),
            "{error}"
        );
        assert_eq!(shops.now(), unchanged);
    }

    #[test]
    fn a_server_that_still_runs_is_in_the_way() {
        let shops = Shops::open("embryo_steps_busy");
        let server = Connection::open(&shops.address).unwrap();
        let error = shops.upgrade(&[ADD]).unwrap_err();
        assert!(error.starts_with("stop the server first"), "{error}");
        drop(server);
        assert_eq!(shops.now(), (SCHEMA_VERSION, 0));
    }

    #[test]
    fn a_server_without_connections_notices() {
        let shops = Shops::open("embryo_steps_idle");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server = db::Db::open(&shops.address);
        let count = |db: &Connection| {
            Ok(db.query_one("SELECT COUNT(*) FROM shops", (), |row| row.get::<i64>(0))?)
        };
        assert_eq!(shops.upgrade(&[ADD]), Ok(SCHEMA_VERSION));
        assert!(runtime.block_on(server.read(count)).is_err());
        assert!(runtime.block_on(server.write(count)).is_err());
    }

    #[test]
    fn a_step_cannot_end_the_transaction() {
        let shops = Shops::open("embryo_steps_commit");
        let error = shops.upgrade(&["ALTER TABLE shops ADD size BIGINT; COMMIT;", ADD]);
        assert!(error.unwrap_err().contains("has a COMMIT"));
    }

    #[test]
    fn what_is_checked_last_is_told_too() {
        let shops = Shops::open("embryo_steps_last");
        let step = "CREATE TABLE colours (shop_id BIGINT
                        REFERENCES shops(id) DEFERRABLE INITIALLY DEFERRED);
                    INSERT INTO colours VALUES (77)";
        let error = shops.upgrade(&[step]).unwrap_err();
        assert!(error.contains("colours_shop_id_fkey"), "{error}");
        assert_eq!(shops.now(), (SCHEMA_VERSION, 0));
    }

    #[test]
    fn a_server_that_comes_back_meanwhile_is_in_the_way() {
        let shops = Shops::open("embryo_steps_back");
        let address = shops.address.clone();
        let server = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            // As a program from before `Pool::open` looked at the version.
            let db = Connection::open(&address).unwrap();
            let sql = "INSERT INTO shops (code, name) VALUES ('B', 'Shop B')";
            db.batch(sql).unwrap();
        });
        let slow = format!("{ADD}; SELECT pg_sleep(2)");
        let error = shops.upgrade(&[&slow]).unwrap_err();
        assert!(error.starts_with("stop the server first"), "{error}");
        server.join().unwrap();
        assert_eq!(shops.now(), (SCHEMA_VERSION, 0));
    }
}
