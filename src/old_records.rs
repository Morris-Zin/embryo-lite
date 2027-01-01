//! What the shops wrote down in the programs they used before this one and that has no goods here:
//! expenses, moved money and transfers. These records are only for looking up. No day, drawer,
//! debt or stock of this system counts them. Lists and the report of profit have them only for
//! whoever asks `with_old=true`.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::carried;
use crate::clock;
use crate::db::{self, Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::{self, Filter, Mixed, With, object};
use crate::ops::signed_kyat;
use crate::parties::optional;
use crate::rights::Right;
use crate::sales::checked_date;
use crate::text;

/// Records saved with one question.
const AT_ONCE: usize = 1_000;
const PAGE: usize = 100;

/// Letters in what the program before called something.
const OUTSIDE_ID: usize = 100;
/// Letters in a text of a record.
const LONG: usize = 10_000;

/// Who sees a kind, beside the right to see all vouchers. Nobody has old records of their own.
enum Seen {
    ByAll,
    With(Right),
    ByOwner,
}

/// Records of another program need kinds of their own, or two books are added up as one.
const KINDS: &[(&str, Seen)] = &[
    // As with those of today.
    ("ledger_expense", Seen::With(Right::EnterExpenses)),
    // Money that the owner took out, and money moved between accounts, which belong to no
    // single shop.
    ("ledger_withdrawal", Seen::ByOwner),
    ("money_move", Seen::ByOwner),
    // What customers paid, on what they owed or ahead, and what they owed on vouchers without
    // goods.
    ("ledger_payment", Seen::ByAll),
    ("ledger_debt", Seen::ByAll),
    // Such as the transport of a purchase. It is in the cost of its goods already, so it is no
    // `ledger_expense`, which reports take off the profit.
    ("ledger_purchase_cost", Seen::With(Right::SeeCosts)),
    ("transfer", Seen::ByAll),
    // Of the program whose people and open work come in with `carried`.
    ("payment", Seen::ByAll),
    ("expense", Seen::With(Right::EnterExpenses)),
    ("cash", Seen::With(Right::MoveCash)),
    ("arrival", Seen::With(Right::ReceiveGoods)),
    ("owed", Seen::With(Right::ReceiveGoods)),
    ("delivery", Seen::ByAll),
    ("stock_check", Seen::ByAll),
    // What a whole day brought in.
    ("day", Seen::With(Right::SeeProfit)),
    ("purchase", Seen::With(Right::SeeCosts)),
    ("debt", Seen::With(Right::SeeCosts)),
    // A bank account belongs to no single shop.
    ("bank", Seen::ByOwner),
];

pub fn is_kind(name: &str) -> bool {
    KINDS.iter().any(|(kind, _)| *kind == name)
}

/// The kinds that this person may see.
fn kinds(session: &Session) -> Vec<String> {
    let may = |seen: &Seen| match seen {
        Seen::ByAll => true,
        Seen::With(right) => session.may(*right),
        Seen::ByOwner => session.is_owner(),
    };
    let seen = KINDS.iter().filter(|(_, seen)| may(seen));
    seen.map(|(kind, _)| (*kind).to_owned()).collect()
}

// ------------------------------------------------------------------ bringing them in

/// A row of a file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    kind: String,
    id: String,
    /// Empty for what belongs to no single shop.
    shop: Option<String>,
    date: String,
    /// Such as 16:05.
    time: Option<String>,
    /// Instead of `time`, such as 2026-12-01 16:05:30. It can be on another day than `date`.
    at: Option<String>,
    /// What it means below zero depends on the kind, see docs/api.md.
    amount: Option<String>,
    title: Option<String>,
    status: Option<String>,
    note: Option<String>,
    /// A JSON object of texts.
    details: Option<String>,
    deleted: Option<bool>,
}

pub fn shops(db: &Connection) -> Result<BTreeMap<String, i64>, String> {
    let shops = db.query("SELECT code, id FROM shops", (), |row| {
        Ok((row.get(0)?, row.get(1)?))
    });
    let shops: Vec<(String, i64)> = shops.map_err(|error| error.to_string())?;
    Ok(shops.into_iter().collect())
}

pub fn read(shops: &BTreeMap<String, i64>, row: Row) -> Result<Record, String> {
    let filled = |value: Option<String>| value.filter(|value| !value.is_empty());
    let id = row.id;
    if id.is_empty() || id.chars().count() > OUTSIDE_ID {
        return Err(format!("\"{id}\" is not an id"));
    }
    let wrong = |what: &str| format!("{id}: {what}");
    if !is_kind(&row.kind) {
        return Err(wrong(&format!("\"{}\" is not a kind of record", row.kind)));
    }
    let shop = match filled(row.shop) {
        None => None,
        Some(code) => {
            let shop = shops.get(&text::code(&code).to_uppercase());
            Some(*shop.ok_or_else(|| wrong(&format!("there is no shop with code {code}")))?)
        }
    };
    let day = clock::parse(&row.date).ok_or_else(|| wrong("the date is not like 2026-12-01"))?;
    if day > clock::today() {
        return Err(wrong(&format!("{} has not come yet", row.date)));
    }
    let at = filled(row.time)
        .map(|time| clock::moment(day, &time).ok_or_else(|| wrong("the time is not like 16:05")));
    let at = match (at, filled(row.at)) {
        (at, None) => at,
        (None, Some(at)) => Some(
            carried::moment(&at)
                .map(|(_, at)| at)
                .map_err(|error| wrong(&error)),
        ),
        (Some(_), Some(_)) => return Err(wrong("time and at are both there")),
    };
    let long = |value: Option<String>| {
        optional(value.as_deref(), LONG)
            .map(Option::unwrap_or_default)
            .map_err(|error| wrong(error.code))
    };
    let details = match filled(row.details) {
        None => json!({}),
        Some(details) => serde_json::from_str(&details)
            .ok()
            .filter(|details: &Value| {
                let fields = details.as_object();
                fields.is_some_and(|fields| fields.values().all(Value::is_string))
            })
            .ok_or_else(|| wrong("the details are not a JSON object of texts"))?,
    };
    Ok(Record {
        kind: row.kind,
        shop,
        date: clock::text(day),
        at: at.transpose()?,
        amount: filled(row.amount)
            .map(|amount| signed_kyat(&amount))
            .transpose()?,
        title: long(row.title)?,
        status: long(row.status)?,
        note: long(row.note)?,
        details,
        deleted: row.deleted.unwrap_or_default(),
        outside_id: id,
    })
}

pub struct Record {
    pub kind: String,
    /// What the program before called it. Together with the kind it is there once.
    pub outside_id: String,
    pub shop: Option<i64>,
    pub date: String,
    pub at: Option<i64>,
    pub amount: Option<i64>,
    pub title: String,
    pub status: String,
    pub note: String,
    /// Whatever else it said, as names with texts.
    pub details: Value,
    pub deleted: bool,
}

impl Record {
    fn searched(&self) -> String {
        let details = self.details.as_object().into_iter().flatten();
        // Somebody who looks for a number or a few letters must not find them in an id.
        let details = details.filter(|(name, _)| !name.ends_with("_id"));
        let details = details.filter_map(|(_, value)| value.as_str());
        text::search_text(
            [&*self.title, &self.status, &self.note]
                .into_iter()
                .chain(details),
        )
    }
}

/// Saves new records and changes those that a file has differently now. Nobody else changes them,
/// so the same file can come again. One that a newer file leaves out stays, see `remove`. Returns how many are new and how many changed.
pub fn save(db: &Connection, records: &[Record]) -> Result<(usize, usize), String> {
    let mut known = BTreeSet::new();
    for record in records {
        if !known.insert((&record.kind, &record.outside_id)) {
            return Err(format!(
                "{} {} is in the file twice",
                record.kind, record.outside_id
            ));
        }
    }
    lock::old_sales(db).map_err(|error| error.to_string())?;
    still_here(db, records)?;
    let (mut new, mut changed) = (0, 0);
    for some in records.chunks(AT_ONCE) {
        let done = insert(db, some).map_err(|error| error.to_string())?;
        let added = done.iter().filter(|new| **new).count();
        new += added;
        changed += done.len() - added;
    }
    if changed > 0 {
        // The photos of a record are looked for by its shop and day.
        db.execute(
            "UPDATE photo_links l SET shop_id = o.shop_id, business_date = o.business_date
             FROM old_records o WHERE l.kind = 'old_record' AND l.of_id = o.id
                 AND (l.shop_id, l.business_date) IS DISTINCT FROM (o.shop_id, o.business_date)",
            (),
        )
        .map_err(|error| error.to_string())?;
    }
    db.execute("ANALYZE old_records", ())
        .map_err(|error| error.to_string())?;
    Ok((new, changed))
}

/// Work that this server still has itself must not be there a second time as an old record. Money
/// is undone first, see `carried::changes`.
fn still_here(db: &Connection, records: &[Record]) -> Result<(), String> {
    let texts = |field: fn(&Record) -> &str| records.iter().map(field).collect::<Vec<_>>();
    let found = db.query_opt(
        "SELECT c.kind, c.outside_id FROM UNNEST($1::TEXT[], $2::TEXT[]) r(kind, id)
         JOIN carried c ON c.outside_id = r.id
             AND (c.kind = r.kind OR (c.kind = 'late_expense' AND r.kind = 'expense'))
         LEFT JOIN expenses e ON c.kind = 'expense' AND e.id = c.id
         LEFT JOIN late_entries l ON c.kind = 'late_expense' AND l.id = c.id
         LEFT JOIN noted_payments p ON c.kind = 'payment' AND p.id = c.id
         WHERE c.kind IN ('arrival', 'owed') OR NOT e.voided OR NOT p.voided
             OR (c.kind = 'late_expense' AND l.answered_at IS NULL)
         LIMIT 1",
        params![texts(|r| &r.kind), texts(|r| &r.outside_id)],
        |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
    );
    match found.map_err(|error| error.to_string())? {
        None => Ok(()),
        Some((kind, id)) => Err(format!(
            "{kind} {id} is still open or counted here, so bring in its change first"
        )),
    }
}

/// Takes out what files brought in of this kind for these days of a shop.
pub fn remove(db: &Connection, kind: &str, shop: i64, from: &str, to: &str) -> db::Result<u64> {
    lock::old_sales(db)?;
    // Nothing would ever show their photos again.
    db.query_one(
        "WITH gone AS (DELETE FROM old_records
             WHERE kind = $1 AND shop_id = $2 AND business_date BETWEEN $3 AND $4 RETURNING id),
         links AS (DELETE FROM photo_links
             WHERE kind = 'old_record' AND of_id IN (SELECT id FROM gone))
         SELECT COUNT(*) FROM gone",
        params![kind, shop, from, to],
        |row| row.get::<i64>(0).map(|count| count as u64),
    )
}

/// Whether each one is new. Those that are there already and say the same are left out.
fn insert(db: &Connection, records: &[Record]) -> db::Result<Vec<bool>> {
    let texts = |field: fn(&Record) -> String| records.iter().map(field).collect::<Vec<_>>();
    let numbers = |field: fn(&Record) -> Option<i64>| records.iter().map(field).collect::<Vec<_>>();
    db.query(
        "INSERT INTO old_records AS o (kind, outside_id, shop_id, business_date, happened_at,
                                       amount_cents, title, status, note, details, deleted, search_text)
         SELECT kind, outside_id, shop, day::DATE, at, amount, title, status, note, details::JSONB,
                deleted, searched
         FROM UNNEST($1::TEXT[], $2::TEXT[], $3::BIGINT[], $4::TEXT[], $5::BIGINT[], $6::BIGINT[],
                     $7::TEXT[], $8::TEXT[], $9::TEXT[], $10::TEXT[], $11::BOOLEAN[], $12::TEXT[])
             WITH ORDINALITY AS r(kind, outside_id, shop, day, at, amount, title, status, note,
                                  details, deleted, searched, place)
         ORDER BY place
         ON CONFLICT (kind, outside_id) DO UPDATE
             SET shop_id = EXCLUDED.shop_id, business_date = EXCLUDED.business_date,
                 happened_at = EXCLUDED.happened_at, amount_cents = EXCLUDED.amount_cents,
                 title = EXCLUDED.title, status = EXCLUDED.status, note = EXCLUDED.note,
                 details = EXCLUDED.details, deleted = EXCLUDED.deleted,
                 search_text = EXCLUDED.search_text
             WHERE (o.shop_id, o.business_date, o.happened_at, o.amount_cents, o.title, o.status,
                    o.note, o.details, o.deleted)
                 IS DISTINCT FROM (EXCLUDED.shop_id, EXCLUDED.business_date, EXCLUDED.happened_at,
                    EXCLUDED.amount_cents, EXCLUDED.title, EXCLUDED.status, EXCLUDED.note,
                    EXCLUDED.details, EXCLUDED.deleted)
         RETURNING old.id IS NULL",
        params![
            texts(|r| r.kind.clone()),
            texts(|r| r.outside_id.clone()),
            numbers(|r| r.shop),
            texts(|r| r.date.clone()),
            numbers(|r| r.at),
            numbers(|r| r.amount),
            texts(|r| r.title.clone()),
            texts(|r| r.status.clone()),
            texts(|r| r.note.clone()),
            texts(|r| r.details.to_string()),
            records.iter().map(|r| r.deleted).collect::<Vec<_>>(),
            texts(Record::searched),
        ],
        |row| row.get(0),
    )
}

// ------------------------------------------------------------------ looking them up

const SELECT: &str = "SELECT v.id, v.kind, v.shop_id, h.name AS shop, v.business_date AS date,
        v.happened_at, v.amount_cents, v.title, v.status, v.note, v.deleted,
        v.details::JSON AS details, true AS old_program";
/// `$1` is the shop, or all of them, `$2` to `$3` the days
/// and `$4` the kinds.
const WHERE: &str = "FROM old_records v LEFT JOIN shops h ON h.id = v.shop_id
    WHERE ($1::BIGINT IS NULL OR v.shop_id = $1) AND v.business_date BETWEEN $2 AND $3
        AND v.kind = ANY($4)";

#[derive(Deserialize)]
pub struct Asked {
    kind: Option<String>,
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
    before_id: Option<i64>,
    q: Option<String>,
    by: Option<By>,
}

/// What a question may cover.
struct Scope {
    shop: Option<i64>,
    from: String,
    to: String,
    kinds: Vec<String>,
}

impl Asked {
    fn scope(&self, db: &Connection, session: &Session) -> ApiResult<Scope> {
        session.require(Right::SeeAllVouchers)?;
        let shop = session.shop_or_all(self.shop_id)?;
        let mut from = checked_date(self.from.as_deref(), clock::FIRST_DAY.into())?;
        if let Some(shop) = shop {
            from = from.max(session.earliest_visible(db, shop)?);
        }
        let mut kinds = kinds(session);
        if let Some(asked) = &self.kind {
            if !is_kind(asked) {
                return Err(ApiError::invalid("unknown_kind"));
            }
            kinds.retain(|kind| kind == asked);
        }
        Ok(Scope {
            shop,
            from,
            to: checked_date(self.to.as_deref(), "9999-12-31".into())?,
            kinds,
        })
    }
}

/// The newest hundred, or those after `before_id`. Only the owner sees what was deleted.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(asked): Query<Asked>,
) -> ApiResult<Json<Value>> {
    let typed = text::words(asked.q.as_deref().unwrap_or_default()).concat();
    app.db
        .read_or_list(!typed.is_empty(), move |db| {
            let scope = asked.scope(db, &session)?;
            // Taken out meanwhile, so nobody knows where the last page ended.
            if let Some(before) = asked.before_id
                && !db.query_one(
                    "SELECT EXISTS (SELECT 1 FROM old_records WHERE id = $1)",
                    [before],
                    |row| row.get(0),
                )?
            {
                return Err(ApiError::conflict("changed_since"));
            }
            let (day, before) = history::start(db, "old_records", scope.to, asked.before_id)?;
            let sql = format!(
                "{SELECT} {WHERE} AND (v.business_date, v.id) < ($3, $5) AND ($6 OR NOT v.deleted)
                   AND ($7 = '' OR STRPOS(v.search_text, $7) > 0
                        OR v.amount_cents % 100 = 0 AND ABS(v.amount_cents / 100)::TEXT = $7)
                 ORDER BY v.business_date DESC, v.id DESC LIMIT {PAGE}"
            );
            let owner = session.is_owner();
            let rows: Vec<Value> = db.query(
                &sql,
                params![
                    scope.shop,
                    scope.from,
                    day,
                    scope.kinds,
                    before,
                    owner,
                    typed
                ],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// Whether this person may have what was spent before in the list of expenses.
pub fn sees_expenses(session: &Session) -> bool {
    session.may(Right::SeeAllVouchers) && session.may(Right::EnterExpenses)
}

/// What a shop spent with the program from before, for the list that also has the expenses of
/// this system. Each has the fields of the others there. Nothing deleted is in it.
pub fn expenses(
    db: &Connection,
    shop: i64,
    from: &str,
    mixed: &Mixed,
    filter: &Filter,
) -> ApiResult<Vec<Value>> {
    let asked = filter.condition(&["v.search_text"], None, None, With::Nobody)?;
    let sql = format!(
        "SELECT v.id, v.details->>'number' AS number, v.business_date AS date,
                NULLIF(v.title, '') AS category, v.note, v.amount_cents,
                v.details->>'account' AS method, NULL AS late, false AS voided,
                v.details->>'person' AS entered_by, true AS old_program
         FROM old_records v
         WHERE v.shop_id = $1 AND v.kind = 'ledger_expense' AND NOT v.deleted
           AND v.business_date >= $2 AND (v.business_date, v.id) < ($3, $4) AND {asked}
         ORDER BY v.business_date DESC, v.id DESC LIMIT {}",
        filter.most()
    );
    let (typed, party) = (filter.typed(), filter.party());
    Ok(db.query(
        &sql,
        params![shop, from, mixed.day, mixed.old, typed, party],
        object,
    )?)
}

/// Whether this person may have the transfers from before in the list of transfers.
pub fn sees_transfers(session: &Session) -> bool {
    session.may(Right::SeeAllVouchers)
}

/// The shop that a transfer `v` from before went to, `d`. A file has only its code.
const TO_SHOP: &str =
    "LEFT JOIN shops d ON v.kind = 'transfer' AND d.code = UPPER(v.details->>'to_shop')";

/// The transfers from before that a shop sent or received, or those of all shops, for the list
/// that also has the transfers of this system. Each has the fields of the others there. Whether
/// the goods arrived is not known.
pub fn transfers(
    db: &Connection,
    shop: Option<i64>,
    other: Option<i64>,
    from: &str,
    mixed: &Mixed,
    most: usize,
) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "SELECT v.id, v.details->>'number' AS number, v.business_date AS date,
                v.shop_id AS from_shop_id, h.name AS from_shop, d.id AS to_shop_id,
                COALESCE(d.name, v.details->>'to_shop') AS to_shop, NULL AS status,
                false AS recounted, true AS old_program
         FROM old_records v LEFT JOIN shops h ON h.id = v.shop_id {TO_SHOP}
         WHERE v.kind = 'transfer' AND NOT v.deleted
           AND ($1::BIGINT IS NULL OR v.shop_id = $1 OR d.id = $1)
           AND ($2::BIGINT IS NULL
                OR d.id = $2 AND ($1::BIGINT IS NULL OR v.shop_id = $1)
                OR v.shop_id = $2 AND ($1::BIGINT IS NULL OR d.id = $1))
           AND v.business_date >= $3 AND (v.business_date, v.id) < ($4, $5)
         ORDER BY v.business_date DESC, v.id DESC LIMIT {most}"
    );
    Ok(db.query(
        &sql,
        params![shop, other, from, mixed.day, mixed.old],
        object,
    )?)
}

/// Whether this person may have the money that was moved before in the list of cash moves.
pub fn sees_moved_money(session: &Session) -> bool {
    session.is_owner()
}

/// Money that the owner took out or moved between accounts before, for the list that also has
/// the cash moves of this system. Each has the fields of the others there, and `kind`, `title`
/// and `account`, because no drawer of a shop is at either end.
pub fn moved_money(
    db: &Connection,
    shop: Option<i64>,
    from: &str,
    mixed: &Mixed,
    most: usize,
) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "SELECT v.id, v.details->>'number' AS number, v.business_date AS date,
                NULL::BIGINT AS from_shop_id, NULL AS from_shop, NULL::BIGINT AS to_shop_id,
                NULL AS to_shop, false AS box, v.amount_cents, v.note, false AS voided,
                v.details->>'person' AS entered_by, v.kind, NULLIF(v.title, '') AS title,
                v.details->>'account' AS account, true AS old_program
         FROM old_records v
         WHERE v.kind IN ('ledger_withdrawal', 'money_move') AND NOT v.deleted
           AND ($1::BIGINT IS NULL OR v.shop_id = $1)
           AND v.business_date >= $2 AND (v.business_date, v.id) < ($3, $4)
         ORDER BY v.business_date DESC, v.id DESC LIMIT {most}"
    );
    Ok(db.query(&sql, params![shop, from, mixed.day, mixed.old], object)?)
}

/// One record with everything it said.
pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeAllVouchers)?;
    app.db
        .read(move |db| {
            check_seen(db, &session, id)?;
            let sql = format!(
                "{SELECT}
                 FROM old_records v LEFT JOIN shops h ON h.id = v.shop_id WHERE v.id = $1"
            );
            let row = db.query_opt(&sql, [id], object)?;
            Ok(Json(row.ok_or_else(ApiError::not_found)?))
        })
        .await
}

/// Refuses a record as "not found" if no list would show it to this person. A transfer is in the
/// lists of both shops.
pub fn check_seen(db: &Connection, session: &Session, id: i64) -> ApiResult<()> {
    session.require(Right::SeeAllVouchers)?;
    let row: Option<([Option<i64>; 2], String, String, bool)> = db.query_opt(
        &format!(
            "SELECT v.shop_id, d.id, v.business_date, v.kind, v.deleted
             FROM old_records v {TO_SHOP} WHERE v.id = $1"
        ),
        [id],
        |row| {
            let ends = [row.get(0)?, row.get(1)?];
            Ok((ends, row.get(2)?, row.get(3)?, row.get(4)?))
        },
    )?;
    let seen = match row {
        None => false,
        Some(_) if session.is_owner() => true,
        Some((.., true)) => false,
        Some((ends, day, kind, _)) => {
            let mut ends = ends.into_iter().flatten();
            match ends.find(|shop| session.readable_shop(Some(*shop)).is_ok()) {
                None => false,
                Some(shop) => {
                    kinds(session).contains(&kind) && day >= session.earliest_visible(db, shop)?
                }
            }
        }
    };
    seen.then_some(()).ok_or_else(ApiError::not_found)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum By {
    Kind,
    Month,
    Title,
}

/// How many there are and what they add up to. Nothing deleted is in a sum.
pub async fn totals(
    State(app): State<App>,
    session: Session,
    Query(asked): Query<Asked>,
) -> ApiResult<Json<Value>> {
    session.require(Right::SeeProfit)?;
    // What each row is about, by which columns, and which come first.
    let (names, groups, order) = match asked.by.unwrap_or(By::Kind) {
        By::Kind => (
            "v.kind, v.shop_id, h.name AS shop",
            "v.kind, v.shop_id, h.name",
            "v.kind, v.shop_id",
        ),
        By::Month => (
            "v.kind, v.shop_id, h.name AS shop, TO_CHAR(v.business_date, 'YYYY-MM') AS month",
            "v.kind, v.shop_id, h.name, month",
            "v.kind, month DESC, v.shop_id",
        ),
        By::Title => (
            "v.kind, v.title",
            "v.kind, v.title",
            "v.kind, amount_cents DESC, v.title",
        ),
    };
    app.db
        .report(move |db| {
            let scope = asked.scope(db, &session)?;
            let sql = format!(
                "SELECT {names}, COUNT(*) AS records,
                        COALESCE(SUM(v.amount_cents), 0) AS amount_cents,
                        MIN(v.business_date) AS first_date, MAX(v.business_date) AS last_date
                 {WHERE} AND NOT v.deleted GROUP BY {groups} ORDER BY {order}"
            );
            let values = params![scope.shop, scope.from, scope.to, scope.kinds];
            let rows: Vec<Value> = db.query(&sql, values, object)?;
            Ok(Json(json!(rows)))
        })
        .await
}
