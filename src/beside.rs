//! Another program that stands by while the shops move to this one.
//!
//! The shops used it before and can go back to it at any moment, so it has to know everything
//! that was written down here. `sides` says for each shop and kind of work which of the two
//! programs writes it down. The tables themselves refuse what belongs to the other side, inside
//! the transaction, and note in `outbox` what changed: see `goes_along` in work.sql.
//!
//! A courier, a small program beside this server, reads `GET /outbox`, tells the other program,
//! and says so. It also brings the sides from there. It has a key of its own, which opens nothing
//! else. Without a key in the settings there is no courier, and without sides nothing waits.

use axum::Json;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did};
use crate::auth::{self, Session};
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::photos;

/// Records in one answer to the courier.
const AT_ONCE: i64 = 50;
/// Keys in one question of a phone.
const MOST_KEYS: usize = 100;

/// How the program before calls what a request with this name in `post_once` makes, and where
/// the answer says which one it is.
fn made_by(route: &str, answer: &Value) -> Option<(&'static str, &'static str)> {
    match route {
        "expense" if answer["waiting"] == true => Some(("late_expense", "late_entry_id")),
        "arrival" => Some(("arrival", "id")),
        "owed" => Some(("owed", "id")),
        "expense" => Some(("expense", "id")),
        "late_scan" => Some(("late_scan", "id")),
        "attendance" => Some(("scan", "event_id")),
        "noted_payment" => Some(("payment", "id")),
        _ => None,
    }
}

/// What a key stands for that the other program knows already: an entry was sent there, and its
/// answer got lost. It came here with everything else, and must not be written down again.
pub fn known(db: &Connection, route: &str, key: &str) -> ApiResult<Option<Value>> {
    let Some((kind, name)) = made_by(route, &Value::Null) else {
        return Ok(None);
    };
    // Finished things came as old records, which have numbers of their own.
    let sql = "SELECT id, false FROM carried WHERE kind = $1 AND outside_id = $2
               UNION ALL SELECT id, true FROM old_records WHERE kind = $1 AND outside_id = $2";
    db.query_opt(sql, [kind, key], |row| {
        let name = if row.get(1)? { "old_record_id" } else { name };
        Ok(json!({ name: row.get::<i64>(0)?, "known": true }))
    })
    .map_err(Into::into)
}

/// The other program calls it by the key it was sent with.
pub fn made(db: &Connection, route: &str, key: &str, answer: &Value) -> ApiResult<()> {
    if let Some((kind, name)) = made_by(route, answer)
        && let Some(id) = answer[name].as_i64()
    {
        db.later(
            "INSERT INTO carried (kind, outside_id, id, made_here) SELECT $1, $2, $3, true
             WHERE EXISTS (SELECT 1 FROM sides) ON CONFLICT DO NOTHING",
            params![kind, key, id],
        )?;
    }
    Ok(())
}

/// The owner accepted an expense that waited. The other program has it already, so the one that
/// is posted now goes by the same name there.
pub fn accepted(db: &Connection, late_entry: i64, expense: i64) -> ApiResult<()> {
    if !db.exists("SELECT 1 FROM sides", ())? {
        return Ok(());
    }
    db.execute(
        "INSERT INTO carried (kind, outside_id, id, made_here)
         VALUES ('late_expense', gen_random_uuid()::TEXT, $1, true) ON CONFLICT DO NOTHING",
        [late_entry],
    )?;
    db.execute(
        "INSERT INTO carried (kind, outside_id, id, made_here)
         SELECT 'expense', outside_id, $2, true FROM carried WHERE kind = 'late_expense' AND id = $1",
        [late_entry, expense],
    )?;
    Ok(())
}

/// The other program gets the customer's name and phone with the goods that they still have to get,
/// so those are told again. Customers belong to neither side, so this refuses nothing, and work
/// that is not written down here stays as the other program has it.
pub fn customer_changed(db: &Connection, customer: i64) -> ApiResult<()> {
    told_again(
        db,
        "customers",
        ("owed_goods", "owed"),
        "owed_goods v WHERE v.customer_id = $1 AND v.delivered_at IS NULL",
        customer,
    )
}

/// The same for the supplier of goods that arrived and are not entered as a purchase yet.
pub fn supplier_changed(db: &Connection, supplier: i64) -> ApiResult<()> {
    told_again(
        db,
        "suppliers",
        ("arrivals", "arrival"),
        "arrivals v WHERE v.supplier_id = $1 AND v.purchase_id IS NULL",
        supplier,
    )
}

fn told_again(
    db: &Connection,
    party_table: &str,
    (work, kind): (&str, &str),
    records: &str,
    party: i64,
) -> ApiResult<()> {
    if !db.exists("SELECT 1 FROM sides", ())? {
        return Ok(());
    }
    // An entry for this party that is being saved now is waited for, and found below. One that
    // comes later waits for this, and names the party as it is then.
    db.exists(
        &format!("SELECT 1 FROM {party_table} WHERE id = $1 FOR UPDATE"),
        [party],
    )?;
    // Whoever changes the side waits for this, as for anything else that is being saved. While a
    // side closes, what waits still goes over. If this server lacks some of the work, it could
    // bring an old state of it.
    let shops: Vec<i64> = db.query(
        "SELECT shop_id FROM sides WHERE kind = $1 AND side <> 'there' AND NOT lacks
         ORDER BY shop_id FOR SHARE",
        [work],
        |row| row.get(0),
    )?;
    if shops.is_empty() {
        return Ok(());
    }
    db.execute(
        &format!(
            "INSERT INTO outbox AS o (kind, id, shop_id, seq, changed_at)
             SELECT $2, id, shop_id, nextval('outbox_seq'), EXTRACT(EPOCH FROM now())::BIGINT
             FROM (SELECT v.id, v.shop_id FROM {records} AND v.cancelled_reason IS NULL
                       AND v.shop_id = ANY($3) ORDER BY v.id) again
             ON CONFLICT (kind, id) DO UPDATE SET seq = nextval('outbox_seq'),
                 changed_at = excluded.changed_at, refused = NULL"
        ),
        params![party, kind, shops],
    )?;
    Ok(())
}

/// What comes from the other program is not told to it again, and comes in whichever side the
/// work is on. Until the end of this transaction.
pub fn carrying(db: &Connection) -> ApiResult<()> {
    db.batch("SET LOCAL embryo.carrying = 'on'")?;
    Ok(())
}

/// The server was away, and nobody told it what happened meanwhile. So it writes nothing of this
/// down until it has read the sides again.
pub async fn unsure(app: &App) -> Result<(), String> {
    // Also without a courier: then this side stays closed.
    let courier = app.courier.is_some();
    (app.db)
        .write(move |db| {
            db.execute("UPDATE sides SET sure = false", ())?;
            db.execute(
                &format!("UPDATE sides_asked SET number = {ANOTHER}, heard = NOT $1"),
                [courier],
            )?;
            Ok(())
        })
        .await
        .map_err(|error| error.code.to_owned())
}

/// The program that carries everything over.
pub struct Courier;

impl FromRequestParts<App> for Courier {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let key = auth::secret(&parts.headers, "Courier ");
        match (key, &app.courier) {
            (Some(key), Some(known)) if auth::token_hash(key) == **known => Ok(Self),
            _ => Err(ApiError::unauthorized()),
        }
    }
}

// ------------------------------------------------------------------ the sides

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Side {
    shop_id: i64,
    kind: String,
    side: String,
    turn: i64,
    /// This server was put back from a backup, and the other program has more of this work.
    #[serde(default)]
    lacks: bool,
}

/// For `sides_asked`. JSON keeps every whole number up to there.
const ANOTHER: &str = "FLOOR(random() * 9007199254740991)::BIGINT";

/// How far the other program is with counting.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Look {
    /// From the `GET /outbox` that the request is an answer to.
    was: i64,
    now: i64,
}

impl Look {
    /// Whether this is still the server that was asked. If it was put back from a backup
    /// meanwhile, nothing of the answer counts, and the courier has to see the lower number.
    fn save(&self, db: &Connection) -> ApiResult<bool> {
        let sql = "SELECT look FROM sides_asked FOR UPDATE";
        let look: i64 = db.query_one(sql, (), |row| row.get(0))?;
        if look < self.was {
            return Ok(false);
        }
        if look < self.now {
            db.execute("UPDATE sides_asked SET look = $1", [self.now])?;
        }
        Ok(true)
    }
}

/// Nobody else reports anything newer, or answers, until the end of this transaction.
fn asked(db: &Connection) -> ApiResult<i64> {
    let sql = "SELECT number FROM sides_asked FOR UPDATE";
    db.query_one(sql, (), |row| row.get(0)).map_err(Into::into)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sides {
    /// From `GET /outbox`, before the other program was asked. A phone may have reported something
    /// newer since.
    asked: i64,
    sides: Vec<Side>,
    /// The newest change that the other program was told. After a backup was put back it can be
    /// ahead, and what changes here from then on needs higher numbers.
    newest: Option<i64>,
    look: Option<Look>,
}

/// What the other program says now. What is older than what this server knows changes nothing.
/// Answers with what counts here, so that the other side opens only once this one has closed.
/// What was read too early changes nothing either, and the courier asks again.
pub async fn set_sides(
    State(app): State<App>,
    _: Courier,
    Json(input): Json<Sides>,
) -> ApiResult<Json<Value>> {
    app.db
        .write(move |db| {
            let same = match &input.look {
                Some(look) => look.save(db)?,
                None => true,
            };
            let counts = asked(db)? == input.asked && same;
            let mut sides: Vec<&Side> = match counts {
                true => input.sides.iter().collect(),
                false => Vec::new(),
            };
            if counts {
                db.execute("UPDATE sides_asked SET heard = true WHERE NOT heard", ())?;
            }
            if let Some(newest) = input.newest {
                db.execute(
                    "SELECT setval('outbox_seq', $1) FROM outbox_seq WHERE last_value <= $1",
                    [newest],
                )?;
            }
            sides.sort_by_key(|one| (one.shop_id, &one.kind));
            for one in sides {
                let known = ["here", "there", "closing"].contains(&&*one.side);
                if !known {
                    return Err(ApiError::invalid("invalid_request"));
                }
                // Each change closes a side first and then opens one, both with the same turn. What
                // comes late never closes or opens it once more.
                db.execute(
                    "INSERT INTO sides AS s (shop_id, kind, side, turn, sure, lacks)
                     VALUES ($1, $2, CASE WHEN $5 THEN 'closing' ELSE $3 END, $4, true, $5)
                     ON CONFLICT (shop_id, kind) DO UPDATE
                         SET side = excluded.side, turn = excluded.turn, sure = true,
                             lacks = excluded.lacks
                         WHERE (s.side, s.turn, s.sure, s.lacks) IS DISTINCT FROM
                                   (excluded.side, excluded.turn, true, excluded.lacks)
                           AND (s.turn < excluded.turn
                                OR (s.turn = excluded.turn
                                    AND (excluded.lacks OR (NOT s.lacks
                                         AND (s.side = excluded.side OR s.side = 'closing')))))",
                    params![one.shop_id, one.kind, one.side, one.turn, one.lacks],
                )?;
            }
            let rows: Vec<Value> = db.query(
                "SELECT shop_id, kind, side, turn, sure, brought FROM sides ORDER BY shop_id, kind",
                (),
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

/// The sides of the caller's shop. An owner sees every shop, how much waits to be told to the
/// other program, and what it did not take.
pub async fn sides(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let shop = session.shop_or_all(None)?;
            let shop = if session.is_owner() { None } else { shop };
            let sides: Vec<Value> = db.query(
                "SELECT s.shop_id, h.name AS shop, s.kind, s.side, s.turn, s.sure
                 FROM sides s JOIN shops h ON h.id = s.shop_id
                 WHERE $1::BIGINT IS NULL OR s.shop_id = $1 ORDER BY s.shop_id, s.kind",
                params![shop],
                object,
            )?;
            if !session.is_owner() {
                return Ok(Json(json!({ "sides": sides })));
            }
            let (waiting, since): (i64, Option<i64>) = db.query_one(
                "SELECT COUNT(*), MIN(changed_at) FROM outbox
                 WHERE told_seq < seq AND refused IS NULL",
                (),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let refused: Vec<Value> = db.query(
                "SELECT kind, id, shop_id, changed_at, refused AS why FROM outbox
                 WHERE told_seq < seq AND refused IS NOT NULL ORDER BY seq LIMIT 100",
                (),
                object,
            )?;
            Ok(Json(json!({
                "sides": sides, "waiting": waiting, "waiting_since": since, "refused": refused,
            })))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stop {
    shop_id: i64,
    kind: String,
    /// The one that the other program has given to this change.
    turn: i64,
}

/// Closes this side at once. Whoever goes back asks this first, so that the other side can open
/// without waiting for the courier. What is being saved now is saved before this answers.
pub async fn stop(
    State(app): State<App>,
    session: Session,
    Json(input): Json<Stop>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.write_as(session, move |db, session| {
        session.require_owner()?;
        // The line in the history needs the shop too, and a payment that is being noted has it
        // before it asks for the side. So everybody takes the shop first.
        db.exists(
            "SELECT 1 FROM shops WHERE id = $1 FOR KEY SHARE",
            [input.shop_id],
        )?;
        let changed = db.execute(
            "UPDATE sides SET side = 'closing', turn = $3 WHERE shop_id = $1 AND kind = $2
                 AND turn < $3",
            params![input.shop_id, input.kind, input.turn],
        )?;
        let now = db.query_opt(
            "SELECT side, turn FROM sides WHERE shop_id = $1 AND kind = $2",
            params![input.shop_id, input.kind],
            |row| Ok((row.get::<String>(0)?, row.get::<i64>(1)?)),
        )?;
        let (side, turn) = now.ok_or_else(ApiError::not_found)?;
        if side == "here" {
            // Someone opened it here with this turn or a later one.
            return Err(ApiError::conflict("already_changed").with(json!({ "turn": turn })));
        }
        match changed {
            0 => activity::nothing_new(db),
            _ => Did::new("side_stop")
                .at(input.shop_id)
                .with("kind", input.kind.as_str())
                .save(db, session)?,
        }
        Ok(Json(json!({ "side": side, "turn": turn })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Heard {
    kind: String,
    turn: i64,
}

/// A phone has seen a newer turn at the other program than this server knows. Then nothing of
/// that kind is written down here before the courier has asked there.
pub async fn heard(
    State(app): State<App>,
    session: Session,
    Json(input): Json<Heard>,
) -> ApiResult<StatusCode> {
    app.write_as(session, move |db, session| {
        asked(db)?;
        let changed = db.execute(
            "UPDATE sides SET sure = false
             WHERE shop_id = $1 AND kind = $2 AND turn < $3 AND side = 'here' AND sure",
            params![session.shop()?, input.kind, input.turn],
        )?;
        if changed > 0 {
            db.execute(&format!("UPDATE sides_asked SET number = {ANOTHER}"), ())?;
        }
        activity::nothing_new(db);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ------------------------------------------------------------------ what goes over

/// A list of the photos of one thing, the first first.
macro_rules! photos_of {
    ($kind:literal, $of:literal) => {
        concat!(
            "(SELECT COALESCE(JSON_AGG(l.photo_id::TEXT ORDER BY l.id), '[]') FROM photo_links l
              WHERE l.kind = '",
            $kind,
            "' AND l.removed_at IS NULL AND l.of_id ",
            $of,
            ")"
        )
    };
}

/// What the other program calls the record of this kind that `$id` names.
macro_rules! called {
    ($kind:literal, $id:literal) => {
        concat!(
            "(SELECT c.outside_id FROM carried c WHERE c.kind = '",
            $kind,
            "' AND c.id = ",
            $id,
            ")"
        )
    };
}

/// When the phone wrote it down, if it could not send it at once and its clock agrees with the
/// day that counts. Else when it came.
macro_rules! written_at {
    ($came:literal) => {
        concat!(
            // A clock can show any number, also one that is no time at all.
            "CASE WHEN (v.late->>'at')::BIGINT - EXTRACT(EPOCH FROM
                      v.business_date::TIMESTAMP AT TIME ZONE 'Asia/Yangon') BETWEEN 0 AND 86399
                  THEN (v.late->>'at')::BIGINT ELSE ",
            $came,
            " END AS created_at"
        )
    };
}

/// Each kind with the columns of its record, whose row is `v`. The other program knows names, not
/// our numbers.
const RECORDS: [(&str, &str); 8] = [
    (
        "person",
        concat!(
            "v.name, v.joined, v.monthly_pay_cents, v.active, ",
            photos_of!("person", "= v.id"),
            " AS photos FROM people v"
        ),
    ),
    (
        "arrival",
        concat!(
            "v.business_date AS date, ",
            written_at!("v.created_at"),
            ", u.username AS entered_by,
             COALESCE(s.name, v.supplier_name) AS supplier, f.name AS from_shop,
             f.id AS from_shop_id, t.number AS transfer, v.note, v.cancelled_reason, ",
            called!("person", "v.brought_by"),
            " AS brought_by, ",
            photos_of!("arrival", "= v.id"),
            " AS photos FROM arrivals v JOIN users u ON u.id = v.user_id
             LEFT JOIN suppliers s ON s.id = v.supplier_id
             LEFT JOIN transfers t ON t.id = v.transfer_id LEFT JOIN shops f ON f.id = t.shop_id"
        ),
    ),
    (
        "owed",
        concat!(
            "v.business_date AS date, ",
            written_at!("v.created_at"),
            ", u.username AS entered_by, v.customer_id,
             c.name AS customer, c.phone, v.note, v.receipt_back, v.delivered_at,
             v.cancelled_reason, ",
            photos_of!("owed", "= v.id"),
            " AS photos FROM owed_goods v JOIN users u ON u.id = v.user_id
             JOIN customers c ON c.id = v.customer_id"
        ),
    ),
    (
        "expense",
        concat!(
            "v.number, v.business_date AS date, u.username AS entered_by, v.category, v.note,
             v.amount_cents, m.name AS method, m.cash OR m.box AS cash, v.voided, ",
            written_at!(
                "COALESCE((v.late->>'received_at')::BIGINT, (SELECT MIN(a.at) FROM activity a
                      WHERE a.kind = 'expense' AND a.ref_id = v.id))"
            ),
            ", ",
            photos_of!("expense", "= v.id"),
            " AS photos FROM expenses v JOIN users u ON u.id = v.user_id
             JOIN payment_methods m ON m.id = v.method_id"
        ),
    ),
    // It waits for the owner here. The other program knows no waiting, and counts it until the
    // owner refuses it.
    (
        "late_expense",
        concat!(
            "NULL AS number, v.business_date AS date, u.username AS entered_by, v.category, v.note,
             v.amount_cents, m.name AS method, m.cash OR m.box AS cash,
             v.reason IS NOT NULL AS voided, v.created_at, ",
            photos_of!("late_entry", "= v.id"),
            " AS photos FROM late_entries v JOIN users u ON u.id = v.user_id
             JOIN payment_methods m ON m.id = v.method_id"
        ),
    ),
    (
        "payment",
        concat!(
            "v.business_date AS date, v.paid_at, v.created_at, u.username AS entered_by,
             v.amount_cents, m.name AS method, v.reference, v.sender, v.customer_name, v.note,
             v.voided, ",
            photos_of!("noted_payment", "= v.id"),
            " AS photos FROM noted_payments v JOIN users u ON u.id = v.user_id
             JOIN payment_methods m ON m.id = v.method_id"
        ),
    ),
    (
        "attendance",
        concat!(
            "v.business_date AS date, p.name, v.came_at, v.left_at, v.asked_at, ",
            called!("person", "v.person_id"),
            " AS person, ",
            // Another key for each scan, and a phone may send it to the other side again.
            "(SELECT COALESCE(JSON_AGG(k.outside_id ORDER BY k.id), '[]') FROM carried k
              JOIN attendance_events e ON e.id = k.id
              WHERE k.kind = 'scan' AND e.attendance_id = v.id) AS scans, ",
            photos_of!(
                "attendance",
                "IN (SELECT id FROM attendance_events e WHERE e.attendance_id = v.id
                         AND e.kind IN ('came', 'late_came'))"
            ),
            " AS came_photos, ",
            photos_of!(
                "attendance",
                "IN (SELECT id FROM attendance_events e WHERE e.attendance_id = v.id
                         AND e.kind IN ('left', 'asked', 'late_left'))"
            ),
            " AS left_photos FROM attendance v JOIN people p ON p.id = v.person_id"
        ),
    ),
    (
        "late_scan",
        concat!(
            "v.leaving, v.at, v.clock_sure, v.created_at, v.accepted, v.answered_at, ",
            called!("person", "v.person_id"),
            " AS person, ",
            photos_of!("late_scan", "= v.id"),
            " AS photos FROM late_scans v"
        ),
    ),
];

/// The records that the other program does not have as they are now, those that wait longest
/// first. The courier asks again until there are none.
pub async fn outbox(State(app): State<App>, _: Courier) -> ApiResult<Json<Value>> {
    app.db
        .write(|db| {
            let waiting: Vec<Value> = db.query(
                "SELECT o.kind, o.id AS here, o.seq, o.shop_id, h.code AS shop, o.changed_at
                 FROM outbox o JOIN shops h ON h.id = o.shop_id
                 WHERE o.told_seq < o.seq AND o.refused IS NULL ORDER BY o.seq LIMIT $1",
                [AT_ONCE],
                object,
            )?;
            // What was not sent with a key gets a name now, and keeps it.
            let (kinds, ids): (Vec<&str>, Vec<i64>) = (waiting.iter())
                .filter_map(|one| Some((one["kind"].as_str()?, one["here"].as_i64()?)))
                .unzip();
            db.execute(
                "INSERT INTO carried (kind, outside_id, id, made_here)
                 SELECT o.kind, gen_random_uuid()::TEXT, o.id, true
                 FROM UNNEST($1::TEXT[], $2::BIGINT[]) o(kind, id) ORDER BY o.kind, o.id
                 ON CONFLICT DO NOTHING",
                params![kinds, ids],
            )?;
            let mut records = Vec::with_capacity(waiting.len());
            for mut one in waiting {
                let kind = one["kind"].as_str().unwrap_or_default();
                let columns = RECORDS.iter().find(|(name, _)| *name == kind);
                let (_, columns) = columns.ok_or_else(|| ApiError::internal(kind))?;
                let sql = format!(
                    "SELECT k.outside_id AS id, {columns}
                     JOIN carried k ON k.kind = $2 AND k.id = v.id WHERE v.id = $1"
                );
                let record = db.query_one(&sql, params![one["here"].as_i64(), kind], object)?;
                one["record"] = record;
                records.push(one);
            }
            // The other program compares `look`, and the number with the newest change it was told: a
            // lower one means that this server was put back from a backup. The number has to be of a row, because
            // the sequence itself can be ahead of them after a crash and in a backup.
            let (seq, waiting, ask, asked, look): (i64, i64, bool, i64, i64) = db.query_one(
                "SELECT (SELECT COALESCE(MAX(seq), 0) FROM outbox),
                        (SELECT COUNT(*) FROM outbox WHERE told_seq < seq AND refused IS NULL),
                        EXISTS (SELECT 1 FROM sides WHERE NOT sure)
                            OR EXISTS (SELECT 1 FROM sides_asked WHERE NOT heard),
                        (SELECT number FROM sides_asked), (SELECT look FROM sides_asked)",
                (),
                |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                },
            )?;
            let sides: Vec<Value> =
                db.query("SELECT shop_id, kind, side, turn, brought FROM sides", (), object)?;
            Ok(Json(json!({
                "seq": seq, "waiting": waiting, "ask": ask, "asked": asked, "look": look, "sides": sides,
                "records": records,
            })))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Told {
    kind: String,
    here: i64,
    /// As it was in the outbox. A newer change still has to be told.
    seq: i64,
    /// Why the other program did not take it.
    refused: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllTold {
    told: Vec<Told>,
    look: Option<Look>,
}

/// What the other program said to the records it was given.
pub async fn told(
    State(app): State<App>,
    _: Courier,
    Json(input): Json<AllTold>,
) -> ApiResult<StatusCode> {
    app.db
        .write(move |db| {
            if let Some(look) = &input.look
                && !look.save(db)?
            {
                return Err(ApiError::conflict("already_changed"));
            }
            let mut told: Vec<&Told> = input.told.iter().collect();
            told.sort_by_key(|one| (&one.kind, one.here));
            for one in told {
                match &one.refused {
                    None => db.execute(
                        "UPDATE outbox SET told_seq = $3 WHERE kind = $1 AND id = $2
                             AND told_seq < $3 AND seq >= $3",
                        params![one.kind, one.here, one.seq],
                    )?,
                    Some(why) => db.execute(
                        "UPDATE outbox SET refused = LEFT($4, 500)
                         WHERE kind = $1 AND id = $2 AND seq = $3 AND told_seq < seq",
                        params![one.kind, one.here, one.seq, why],
                    )?,
                };
            }
            Ok(StatusCode::NO_CONTENT)
        })
        .await
}

/// Lets the courier try again with what the other program did not take.
pub async fn again(State(app): State<App>, session: Session) -> ApiResult<StatusCode> {
    session.require_owner()?;
    app.write_as(session, |db, session| {
        session.require_owner()?;
        db.execute(
            "UPDATE outbox SET refused = NULL WHERE refused IS NOT NULL",
            (),
        )?;
        activity::nothing_new(db);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn photo(State(app): State<App>, _: Courier, Path(id): Path<i64>) -> ApiResult<Response> {
    photos::for_courier(app, id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keys {
    keys: Vec<String>,
}

/// Which of these entries the other program has too. One without a row in the outbox came from
/// there. Until then the phone that sent them keeps them: should this server be lost, it sends them
/// to the other side.
///
/// And what became of those that this server wrote down, for a phone that lost the answer or waits
/// for the owner.
pub async fn copied(
    State(app): State<App>,
    session: Session,
    Json(input): Json<Keys>,
) -> ApiResult<Json<Value>> {
    if input.keys.len() > MOST_KEYS {
        return Err(ApiError::invalid("too_many"));
    }
    app.db
        .read(move |db| {
            let shop = session.shop()?;
            let keys: Vec<String> = db.query(
                "SELECT DISTINCT c.outside_id FROM carried c
                 LEFT JOIN attendance_events e ON c.kind = 'scan' AND e.id = c.id
                 LEFT JOIN outbox o ON o.kind = CASE c.kind WHEN 'scan' THEN 'attendance' ELSE c.kind END
                              AND o.id = COALESCE(e.attendance_id, c.id)
                 WHERE c.outside_id = ANY($1) AND ((o.id IS NULL AND NOT c.made_here)
                        OR (o.told_seq = o.seq
                             AND COALESCE(e.shop_id, o.shop_id) = $2))
                 ORDER BY c.outside_id",
                params![input.keys, shop],
                |row| row.get(0),
            )?;
            // An accepted expense has a second record under the same name. The first one tells more.
            // Only what the caller wrote down: the key alone must not open a colleague's.
            let saved: Vec<Value> = db.query(
                "SELECT DISTINCT ON (c.outside_id) c.outside_id AS key, c.kind, c.id, w.status
                 FROM carried c CROSS JOIN LATERAL (
                     SELECT user_id, shop_id, NULL AS status FROM arrivals
                         WHERE c.kind = 'arrival' AND id = c.id
                     UNION ALL SELECT user_id, shop_id, NULL FROM owed_goods
                         WHERE c.kind = 'owed' AND id = c.id
                     UNION ALL SELECT user_id, shop_id, NULL FROM expenses
                         WHERE c.kind = 'expense' AND id = c.id
                     UNION ALL SELECT user_id, shop_id, NULL FROM noted_payments
                         WHERE c.kind = 'payment' AND id = c.id
                     UNION ALL SELECT user_id, shop_id, kind FROM attendance_events
                         WHERE c.kind = 'scan' AND id = c.id
                     UNION ALL SELECT user_id, shop_id,
                             CASE WHEN accepted THEN 'accepted' WHEN NOT accepted THEN 'refused'
                                  ELSE 'waiting' END FROM late_scans
                         WHERE c.kind = 'late_scan' AND id = c.id
                     UNION ALL SELECT user_id, shop_id,
                             CASE WHEN answered_at IS NULL THEN 'waiting' WHEN reason IS NULL
                                  THEN 'accepted' ELSE 'refused' END FROM late_entries
                         WHERE c.kind = 'late_expense' AND id = c.id
                 ) w
                 WHERE c.outside_id = ANY($1) AND c.made_here AND w.shop_id = $2 AND w.user_id = $3
                 ORDER BY c.outside_id, c.kind = 'late_expense' DESC",
                params![input.keys, shop, session.user_id],
                object,
            )?;
            Ok(Json(json!({ "copied": keys, "saved": saved })))
        })
        .await
}
