//! A database that was brought to the newest version is like one that was made with it.
//!
//! `old.sql` is one of the oldest version that `upgrade` takes, from `pg_dump --inserts`, with
//! most kinds of vouchers in it: whatever `changes()` in `common/lab.rs` lists was sent to the
//! shops there, one after the other, and most of it was accepted.

mod common;

use common::Database;
use common::lab::difference;
use embryo_lite::{App, ops, upgrades};
use serde_json::Value;

/// Everything that a database is made of, except the order of a table's columns: a step can
/// only add one at the end.
const MADE_OF: &str = "
    SELECT CONCAT_WS(' ', 'column', c.oid::REGCLASS, a.attname, FORMAT_TYPE(a.atttypid, a.atttypmod),
               a.attnotnull, a.attidentity, a.attgenerated, a.attstorage, a.attcompression,
               a.attcollation::REGCOLLATION, PG_GET_EXPR(d.adbin, d.adrelid))
    FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid
        LEFT JOIN pg_attrdef d ON (d.adrelid, d.adnum) = (a.attrelid, a.attnum)
    WHERE c.relnamespace = 'public'::REGNAMESPACE AND c.relkind IN ('r', 'v', 'm', 'p')
        AND a.attnum > 0 AND NOT a.attisdropped
    UNION ALL SELECT CONCAT_WS(' ', 'relation', relname, relkind, reloptions, relpersistence,
                         relrowsecurity, relforcerowsecurity)
    FROM pg_class WHERE relnamespace = 'public'::REGNAMESPACE
    UNION ALL SELECT CONCAT_WS(' ', 'policy', policyname, tablename, cmd, qual, with_check)
    FROM pg_policies WHERE schemaname = 'public'
    UNION ALL SELECT CONCAT_WS(' ', 'sequence', seqrelid::REGCLASS, FORMAT_TYPE(seqtypid, NULL),
                         seqstart, seqincrement, seqmax, seqmin, seqcache, seqcycle)
    FROM pg_sequence
    UNION ALL SELECT CONCAT_WS(' ', 'statistics', PG_GET_STATISTICSOBJDEF(oid)) FROM pg_statistic_ext
    UNION ALL SELECT CONCAT_WS(' ', 'schema', nspname) FROM pg_namespace WHERE nspname !~ '^pg_'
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

/// Every row, with the name of its table.
fn rows(db: &Database) -> Vec<(String, Value)> {
    let tables = "SELECT tablename::TEXT FROM pg_tables WHERE schemaname = 'public' ORDER BY 1";
    let tables = db.query(tables, |row| row.get::<_, String>(0));
    let rows = |table: &String| {
        let sql = format!("SELECT TO_JSONB(t)::TEXT FROM {table} t");
        db.query(&sql, |row| {
            let row = serde_json::from_str(row.get(0)).unwrap();
            (table.clone(), row)
        })
    };
    tables.iter().flat_map(rows).collect()
}

/// The last number that each sequence gave out. A lower one would be given out twice.
fn numbers(db: &Database) -> Vec<(String, i64)> {
    let sql = "SELECT sequencename::TEXT, COALESCE(last_value, 0) FROM pg_sequences ORDER BY 1";
    db.query(sql, |row| (row.get(0), row.get(1)))
}

/// Whether the row is still there. Columns may have been added to it.
fn kept((table, row): &(String, Value), after: &[(String, Value)]) -> bool {
    let same = |now: &Value| {
        let mut columns = row.as_object().unwrap().iter();
        columns.all(|(name, value)| now.get(name) == Some(value))
    };
    after.iter().any(|(name, now)| name == table && same(now))
}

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
    let (before, numbers_before) = (rows(&old), numbers(&old));
    assert!(before.iter().any(|(table, _)| table == "sales"));
    old.disconnect();

    upgrades::upgrade(&old.address).unwrap();
    let differences = difference(&made_of(&new), &made_of(&old));
    assert!(
        differences.is_empty(),
        "only in schema.sql and work.sql (-), only after the steps in upgrades.rs (+):\n{differences}"
    );
    let after = rows(&old);
    for (_, arrival) in before.iter().filter(|(table, _)| table == "arrivals") {
        assert!(after.iter().any(|(table, row)| table == "arrivals"
            && row["id"] == arrival["id"]
            && row["between_shops"] == false));
    }
    for row in rows(&new) {
        assert!(
            after.contains(&row),
            "comes with new tables, not with the steps: {row:?}"
        );
    }
    // A step that changes or removes rows on purpose needs an exception here, for just those.
    for row in before.iter().filter(|(table, _)| table != "schema_version") {
        assert!(kept(row, &after), "lost or changed by the steps: {row:?}");
    }
    let numbers_after = numbers(&old);
    for (name, last) in numbers_before {
        let now = numbers_after.iter().find(|(other, _)| *other == name);
        assert!(
            now.is_none_or(|(_, now)| *now >= last),
            "{name} went back from {last}: {now:?}"
        );
    }
    assert_eq!(ops::check(&old.address), Ok(vec![]));
    App::open_existing(&old.address).unwrap();
}

#[test]
fn groups_come_from_the_goods() {
    let shops = Database::new();
    shops.run(include_str!("old.sql"));
    shops.run(
        "UPDATE products SET product_group = '012 - Pens', subgroup = 'Blue' WHERE id IN (1, 3);
         UPDATE products SET product_group = '012 -  pens', subgroup = 'blue' WHERE id = 2;
         UPDATE products SET subgroup = 'Large' WHERE id = 4",
    );
    // The only addition to each old record is the count marker. It must
    // start at zero so a scan from before the upgrade remains valid.
    let before = shops.query(
        "SELECT (TO_JSONB(p) || JSONB_BUILD_OBJECT('count_from', 0))::TEXT
         FROM products p ORDER BY id",
        |row| row.get::<_, String>(0),
    );
    shops.disconnect();

    upgrades::upgrade(&shops.address).unwrap();
    let after = shops.query(
        "SELECT TO_JSONB(p)::TEXT FROM products p ORDER BY id",
        |row| row.get::<_, String>(0),
    );
    let same = [0, 2, 3].map(|index| after[index] == before[index]);
    assert_eq!((after.len(), same), (before.len(), [true; 3]));
    let other = "SELECT CONCAT_WS('/', product_group, subgroup) FROM products WHERE id = 2 AND count_from = 0";
    let other = shops.query(other, |row| row.get::<_, String>(0));
    assert_eq!(other, ["012 - Pens/Blue"], "one spelling for all");
    let groups = "SELECT CONCAT_WS('/', g.code, g.name, g.shown, s.name)
                  FROM product_groups g JOIN product_subgroups s ON s.group_id = g.id";
    let groups = shops.query(groups, |row| row.get::<_, String>(0));
    assert_eq!(groups, ["012/Pens/012 - Pens/Blue"]);
    let all = "SELECT COUNT(*) FROM product_groups";
    assert_eq!(shops.query(all, |row| row.get::<_, i64>(0)), [1]);
}
