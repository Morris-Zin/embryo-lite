//! A database that was brought to the newest version is like one that was made with it.
//!
//! `old.sql` is one of the oldest version that `upgrade` takes, from `pg_dump --inserts`, with
//! most kinds of vouchers in it: whatever `changes()` in `common/lab.rs` lists was sent to the
//! shops there, one after the other, and most of it was accepted.

mod common;

use common::Database;
use common::lab::difference;
use embryo_lite::{App, ops, upgrades};

/// Everything that a database is made of, except the order of a table's columns: a step can
/// only add one at the end.
const MADE_OF: &str = "
    SELECT CONCAT_WS(' ', 'column', c.oid::REGCLASS, a.attname, FORMAT_TYPE(a.atttypid, a.atttypmod),
               a.attnotnull, a.attidentity, a.attgenerated, PG_GET_EXPR(d.adbin, d.adrelid))
    FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid
        LEFT JOIN pg_attrdef d ON (d.adrelid, d.adnum) = (a.attrelid, a.attnum)
    WHERE c.relnamespace = 'public'::REGNAMESPACE AND c.relkind IN ('r', 'v', 'm', 'p')
        AND a.attnum > 0 AND NOT a.attisdropped
    UNION ALL SELECT CONCAT_WS(' ', 'relation', relname, relkind, reloptions, relpersistence)
    FROM pg_class WHERE relnamespace = 'public'::REGNAMESPACE
    UNION ALL SELECT CONCAT_WS(' ', 'view', viewname, definition)
    FROM pg_views WHERE schemaname = 'public'
    UNION ALL SELECT CONCAT_WS(' ', 'constraint', conrelid::REGCLASS, conname, convalidated,
                         PG_GET_CONSTRAINTDEF(oid))
    FROM pg_constraint WHERE connamespace = 'public'::REGNAMESPACE
    UNION ALL SELECT CONCAT_WS(' ', 'index', indexdef) FROM pg_indexes WHERE schemaname = 'public'
    UNION ALL SELECT CONCAT_WS(' ', 'trigger', tgenabled, PG_GET_TRIGGERDEF(oid))
    FROM pg_trigger WHERE NOT tgisinternal
    UNION ALL SELECT CONCAT_WS(' ', 'function', PG_GET_FUNCTIONDEF(p.oid))
    FROM pg_proc p WHERE pronamespace = 'public'::REGNAMESPACE AND prokind IN ('f', 'p')
        AND NOT EXISTS (SELECT 1 FROM pg_depend WHERE objid = p.oid AND deptype = 'e')
    UNION ALL SELECT CONCAT_WS(' ', 'type', typname, typtype, FORMAT_TYPE(typbasetype, typtypmod),
                         ARRAY(SELECT enumlabel FROM pg_enum WHERE enumtypid = t.oid ORDER BY enumsortorder))
    FROM pg_type t WHERE typnamespace = 'public'::REGNAMESPACE AND typtype IN ('e', 'd', 'r')
    UNION ALL SELECT CONCAT_WS(' ', 'extension', extname) FROM pg_extension
    ORDER BY 1";

fn made_of(db: &Database) -> String {
    // A line for each, because `difference` compares lines.
    let parts = db.query(MADE_OF, |row| row.get::<_, String>(0).replace('\n', " "));
    parts.join("\n")
}

#[tokio::test]
async fn an_upgraded_database_is_like_a_new_one() {
    let new = Database::new();
    App::open(&new.address).unwrap();
    let old = Database::new();
    old.run(include_str!("old.sql"));
    let sales = || old.query("SELECT COUNT(*) FROM sales", |row| row.get::<_, i64>(0));
    let before = sales();
    assert!(before[0] > 0);
    old.disconnect();

    upgrades::upgrade(&old.address).unwrap();
    let differences = difference(&made_of(&new), &made_of(&old));
    assert!(
        differences.is_empty(),
        "only in schema.sql and work.sql (-), only after the steps in upgrades.rs (+):\n{differences}"
    );
    assert_eq!(sales(), before);
    assert_eq!(ops::check(&old.address), Ok(vec![]));
    App::open_existing(&old.address).unwrap();
}
