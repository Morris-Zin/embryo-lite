//! The shops went back to the program before for a while and come here again. Only that program
//! wrote anything down meanwhile, so what it has now counts, also where it takes something back.
//!
//! Work that goes on is changed in place. Money that was written down here first and is different
//! there is undone here, and what it has become there comes in as an old record, so it never
//! counts twice.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeSet;

use super::{day, filled, known, moment, note, outside_id, shop, times, told};
use crate::activity::{Did, Unusual};
use crate::auth::Session;
use crate::bank;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::ops::{each, kyat};
use crate::parties::required;
use crate::people;
use crate::voids;

/// Told to whoever asks why something was undone or cancelled.
const REASON: &str = "changed in the program before";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    /// As in `carried`, or `old` with a kind for an old record that is gone there.
    kind: String,
    id: String,
    /// Both programs changed it, or its day was counted here, and a person has looked at it.
    decided: bool,
    /// What it is now, as a JSON object. Empty if it is already like that here.
    record: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Person {
    name: String,
    shop: String,
    joined: String,
    monthly_pay: Option<String>,
    active: bool,
    /// The SHA-256 of each photo they had here, if they got another one there. That comes in with
    /// the photos, and stays when this file comes again.
    #[serde(default)]
    old_photos: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attendance {
    /// The program before has this day under another name, because both had written it down.
    now: Option<String>,
    date: String,
    shop: String,
    came: Option<String>,
    left: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arrival {
    date: String,
    supplier: Option<String>,
    note: Option<String>,
    brought_by: Option<String>,
    cancelled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Owed {
    /// Left out if it is still the same one.
    customer: Option<Customer>,
    note: String,
    receipt_back: bool,
    delivered: Option<String>,
    cancelled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Customer {
    name: String,
    phone: Option<String>,
    here: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LateScan {
    accepted: bool,
    answered: String,
}

/// It counts here no longer.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Gone {}

/// A file of them comes in whole or not at all, and can come again.
pub fn import(db: &Connection, owner: &Session, bytes: &[u8]) -> Result<usize, String> {
    lock::bank(db).map_err(told)?;
    lock::old_sales(db).map_err(told)?;
    let mut ids = BTreeSet::new();
    each(db, bytes, |row: Row| {
        let id = outside_id(&row.id)?;
        if !ids.insert((row.kind.clone(), id.to_owned())) {
            return Err(format!("{} {id} is in the file twice", row.kind));
        }
        take(db, owner, &row).map_err(|error| format!("{} {id}: {error}", row.kind))
    })
}

fn take(db: &Connection, owner: &Session, row: &Row) -> Result<(), String> {
    let id = outside_id(&row.id)?;
    if let Some(kind) = row.kind.strip_prefix("old ") {
        let Gone {} = read(row)?;
        return forget(db, kind, id);
    }
    let mut kind = &*row.kind;
    let mut here = known(db, kind, id)?;
    if here.is_none() && kind == "expense" {
        // It still waited for the owner here.
        kind = "late_expense";
        here = known(db, kind, id)?;
    }
    if here.is_none() && kind == "attendance" {
        // The same file was here before, and it goes by its new name.
        let now: Attendance = read(row)?;
        here = match filled(now.now.as_ref()) {
            Some(name) => known(db, kind, name)?,
            None => None,
        };
    }
    let here = here.ok_or("it is not here")?;
    closed(db, kind, here)?;
    agreed(db, kind, here, row.decided)?;
    if filled(row.record.as_ref()).is_some() {
        match kind {
            "person" => person(db, here, &read(row)?),
            "attendance" => attendance(db, owner, here, &read(row)?),
            "arrival" => arrival(db, owner, here, row.decided, &read(row)?),
            "owed" => owed(db, owner, here, &read(row)?),
            "late_scan" => late_scan(db, owner, here, &read(row)?),
            "expense" => read(row).and_then(|Gone {}| expense(db, owner, here, row.decided)),
            "late_expense" => read(row).and_then(|Gone {}| late_expense(db, owner, here)),
            "payment" => read(row).and_then(|Gone {}| payment(db, owner, here)),
            _ => Err("nothing can change this".to_owned()),
        }?;
    }
    // Both have the same now.
    db.execute(
        "UPDATE outbox SET told_seq = seq, refused = NULL
         WHERE kind = $1 AND id = $2 AND refused IS NOT NULL",
        params![kind, here],
    )
    .map(drop)
    .map_err(told)
}

fn read<T: DeserializeOwned>(row: &Row) -> Result<T, String> {
    let record = filled(row.record.as_ref()).ok_or("it does not say what it is now")?;
    serde_json::from_str(record).map_err(|error| error.to_string())
}

/// Nobody may work on it here meanwhile.
fn closed(db: &Connection, kind: &str, here: i64) -> Result<(), String> {
    let (work, table) = match kind {
        "person" => ("attendance", "people"),
        "attendance" => ("attendance", "attendance"),
        "late_scan" => ("attendance", "late_scans"),
        "arrival" => ("arrivals", "arrivals"),
        "owed" => ("owed_goods", "owed_goods"),
        "expense" => ("expenses", "expenses"),
        "late_expense" => ("expenses", "late_entries"),
        "payment" => ("payments", "noted_payments"),
        _ => return Err("nothing can change this".to_owned()),
    };
    lock::row(db, table, here).map_err(told)?;
    let sql = format!("SELECT shop_id FROM {table} WHERE id = $1");
    let shop = db.query_one(&sql, [here], |row| row.get(0)).map_err(told)?;
    closed_in(db, work, shop)
}

/// Also where something moves to. A shop that nobody named writes nothing down here.
fn closed_in(db: &Connection, work: &str, shop: i64) -> Result<(), String> {
    let open = db.query_opt(
        "SELECT side = 'here' FROM sides WHERE shop_id = $1 AND kind = $2 FOR SHARE",
        params![shop, work],
        |row| row.get(0),
    );
    match open.map_err(told)? {
        Some(true) => Err("this server writes it down itself now".to_owned()),
        _ => Ok(()),
    }
}

/// The other program has seen what was last written down here, or somebody decided that it counts
/// all the same.
fn agreed(db: &Connection, kind: &str, here: i64, decided: bool) -> Result<(), String> {
    let waiting = db.query_opt(
        "SELECT refused FROM outbox WHERE kind = $1 AND id = $2 AND told_seq < seq FOR UPDATE",
        params![kind, here],
        |row| row.get::<Option<String>>(0),
    );
    match waiting.map_err(told)? {
        None => Ok(()),
        Some(None) => Err("the other program was not told of it yet".to_owned()),
        Some(Some(_)) if decided => Ok(()),
        Some(Some(why)) => Err(format!("it was changed in both programs: {why}")),
    }
}

// ------------------------------------------------------------------ work that goes on

fn person(db: &Connection, here: i64, now: &Person) -> Result<(), String> {
    let pay = filled(now.monthly_pay.as_ref()).map(kyat).transpose()?;
    let place = shop(db, &now.shop)?;
    closed_in(db, "attendance", place)?;
    db.execute(
        "UPDATE people SET name = $2, shop_id = $3, active = $4,
             monthly_pay_cents = COALESCE($5, monthly_pay_cents),
             -- Whoever was there on a day had joined by then.
             joined = LEAST($6::DATE, (SELECT MIN(business_date) FROM attendance WHERE person_id = $1))
         WHERE id = $1",
        params![
            here,
            required(&now.name, "name_required").map_err(told)?,
            place,
            now.active,
            pay,
            day(&now.joined)?
        ],
    )
    .map_err(told)?;
    db.execute(
        "DELETE FROM photo_links l USING photos p
         WHERE l.kind = 'person' AND l.of_id = $1 AND p.id = l.photo_id AND p.hash = ANY($2)",
        params![here, now.old_photos],
    )
    .map(drop)
    .map_err(told)
}

fn attendance(db: &Connection, owner: &Session, here: i64, now: &Attendance) -> Result<(), String> {
    let place = shop(db, &now.shop)?;
    closed_in(db, "attendance", place)?;
    let (date, came, left) = times(&now.date, now.came.as_ref(), now.left.as_ref())?;
    let (person, was_shop, was_came, was_left, asked): (
        i64,
        i64,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ) = db
        .query_one(
            "SELECT person_id, shop_id, came_at, left_at, asked_at FROM attendance WHERE id = $1",
            [here],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .map_err(told)?;
    db.execute(
        "UPDATE people SET joined = $2 WHERE id = $1 AND joined > $2::DATE",
        params![person, date],
    )
    .map_err(told)?;
    photos_go_to(db, "attendance", here, &date)?;
    db.execute(
        "UPDATE attendance SET business_date = $2, shop_id = $3, came_at = $4, left_at = $5,
                               asked_at = NULL
         WHERE id = $1",
        params![here, date, place, came, left],
    )
    .map_err(told)?;
    if let Some(name) = filled(now.now.as_ref()) {
        db.execute(
            "UPDATE carried SET outside_id = $2 WHERE kind = 'attendance' AND id = $1",
            params![here, outside_id(name)?],
        )
        .map_err(told)?;
    }
    let mut events = Vec::new();
    match (was_came, came) {
        (before, after) if before == after && was_shop == place => {}
        (_, None) => events.push(("absent", None)),
        (None, after) => events.push(("came", after)),
        (_, after) => events.push(("corrected_came", after)),
    }
    match (asked, was_left, left) {
        (Some(_), _, None) => events.push(("refused", asked)),
        (Some(_), _, left) if left == asked => events.push(("allowed", left)),
        (_, before, after) if before == after => {}
        // Whoever was absent has no such time.
        (_, _, None) if came.is_none() => {}
        (_, None, after) => events.push(("left", after)),
        (_, _, after) => events.push(("corrected_left", after)),
    }
    for (kind, at) in events {
        let reason = if kind.starts_with("corrected") {
            REASON
        } else {
            ""
        };
        people::tell(db, owner, here, kind, at, place, reason).map_err(told)?;
    }
    Ok(())
}

/// Photos are looked for by day. One that was taken on a later day stays there.
fn photos_go_to(db: &Connection, table: &str, here: i64, date: &str) -> Result<(), String> {
    let (kind, of) = match table {
        "attendance" => (
            "attendance",
            "IN (SELECT id FROM attendance_events WHERE attendance_id = v.id)",
        ),
        _ => ("arrival", "= v.id"),
    };
    db.execute(
        &format!(
            "UPDATE photo_links l SET business_date = $2 FROM {table} v
             WHERE v.id = $1 AND l.kind = '{kind}' AND l.of_id {of}
                 AND l.business_date = v.business_date"
        ),
        params![here, date],
    )
    .map(drop)
    .map_err(told)
}

fn arrival(
    db: &Connection,
    owner: &Session,
    here: i64,
    decided: bool,
    now: &Arrival,
) -> Result<(), String> {
    let (supplier, from_shop, bought): (Option<String>, bool, bool) = db
        .query_one(
            "SELECT COALESCE(s.name, a.supplier_name),
                    a.transfer_id IS NOT NULL OR a.between_shops, a.purchase_id IS NOT NULL
             FROM arrivals a LEFT JOIN suppliers s ON s.id = a.supplier_id WHERE a.id = $1",
            [here],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(told)?;
    let (named, supplier) = (
        filled(now.supplier.as_ref()).map(str::to_owned),
        supplier.filter(|name| name != NOBODY),
    );
    if named != supplier {
        if from_shop {
            return Err("goods from another shop have no supplier here".to_owned());
        }
        db.execute(
            "UPDATE arrivals SET supplier_id = NULL, supplier_name = $2 WHERE id = $1",
            params![here, named.as_deref().unwrap_or(NOBODY)],
        )
        .map_err(told)?;
    }
    if now.cancelled && bought && !decided {
        return Err("it was entered as a purchase here, and is cancelled there".to_owned());
    }
    let brought_by = match filled(now.brought_by.as_ref()) {
        None => None,
        Some(id) => Some(known(db, "person", id)?.ok_or("nobody here brought it")?),
    };
    let date = day(&now.date)?;
    photos_go_to(db, "arrivals", here, &date)?;
    db.execute(
        "UPDATE arrivals SET business_date = $2, note = $3, brought_by = $4,
             purchase_id = CASE WHEN $5 THEN NULL ELSE purchase_id END,
             cancelled_reason = CASE WHEN $5 THEN COALESCE(cancelled_reason, $6) END,
             cancelled_by = CASE WHEN $5 THEN COALESCE(cancelled_by, $7) END
         WHERE id = $1",
        params![
            here,
            date,
            note(now.note.as_ref())?.unwrap_or_default(),
            brought_by,
            now.cancelled,
            REASON,
            owner.user_id
        ],
    )
    .map(drop)
    .map_err(told)
}

/// Where the program before names no supplier.
const NOBODY: &str = "(no name)";

fn owed(db: &Connection, owner: &Session, here: i64, now: &Owed) -> Result<(), String> {
    let customer = match &now.customer {
        None => None,
        Some(one) => Some(match one.here {
            Some(here) => here,
            None => super::customer(db, &one.name, one.phone.as_ref())?,
        }),
    };
    let delivered = filled(now.delivered.as_ref()).map(moment).transpose()?;
    // What was cancelled was not delivered either.
    let delivered = delivered.map(|(_, at)| at).filter(|_| !now.cancelled);
    db.execute(
        "UPDATE owed_goods SET customer_id = COALESCE($2, customer_id), note = $3,
             receipt_back = $4, delivered_at = $5::BIGINT,
             delivered_by = CASE WHEN $5::BIGINT IS NOT NULL THEN COALESCE(delivered_by, $8) END,
             cancelled_reason = CASE WHEN $6 THEN COALESCE(cancelled_reason, $7) END,
             cancelled_by = CASE WHEN $6 THEN COALESCE(cancelled_by, $8) END
         WHERE id = $1",
        params![
            here,
            customer,
            note(Some(&now.note))?.ok_or("it has no note")?,
            now.receipt_back,
            delivered,
            now.cancelled,
            REASON,
            owner.user_id
        ],
    )
    .map(drop)
    .map_err(told)
}

/// What it became of the day comes with that day.
fn late_scan(db: &Connection, owner: &Session, here: i64, now: &LateScan) -> Result<(), String> {
    let (_, answered) = moment(&now.answered)?;
    db.execute(
        "UPDATE late_scans SET accepted = $2, answered_at = $3,
                               answered_by = COALESCE(answered_by, $4) WHERE id = $1",
        params![here, now.accepted, answered, owner.user_id],
    )
    .map(drop)
    .map_err(told)
}

// ------------------------------------------------------------------ money

fn expense(db: &Connection, owner: &Session, here: i64, decided: bool) -> Result<(), String> {
    let (shop, date, amount, voided, counted): (i64, String, i64, bool, bool) = db
        .query_one(
            "SELECT shop_id, business_date, amount_cents, voided, EXISTS (SELECT 1 FROM cash_counts c
                 WHERE c.shop_id = e.shop_id AND c.business_date = e.business_date)
             FROM expenses e WHERE id = $1",
            [here],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .map_err(told)?;
    if voided {
        return Ok(());
    }
    if counted && !decided {
        return Err(format!(
            "the money of {date} was counted here with this expense in it"
        ));
    }
    voids::expense_gone(db, owner, here, REASON).map_err(told)?;
    Did::new("void")
        .of(here)
        .at(shop)
        .worth(amount)
        .with("of", "expense")
        .with("date", date)
        .with("reason", REASON)
        .unusual(Unusual::Undone, true)
        .save(db, owner)
        .map_err(told)
}

fn late_expense(db: &Connection, owner: &Session, here: i64) -> Result<(), String> {
    db.execute(
        "UPDATE late_entries SET answered_at = $2, answered_by = $3, reason = $4
         WHERE id = $1 AND answered_at IS NULL",
        params![here, clock::now(), owner.user_id, REASON],
    )
    .map(drop)
    .map_err(told)
}

fn payment(db: &Connection, owner: &Session, here: i64) -> Result<(), String> {
    bank::unmatch_noted(db, here, REASON).map_err(told)?;
    let undone = db.execute(
        "UPDATE noted_payments SET voided = true, voided_by = $2, voided_at = $3, void_reason = $4
         WHERE id = $1 AND NOT voided",
        params![here, owner.user_id, clock::now(), REASON],
    );
    if undone.map_err(told)? == 0 {
        return Ok(());
    }
    let shop: i64 = db
        .query_one(
            "SELECT shop_id FROM noted_payments WHERE id = $1",
            [here],
            |row| row.get(0),
        )
        .map_err(told)?;
    Did::new("noted_payment_void")
        .of(here)
        .at(shop)
        .with("reason", REASON)
        .unusual(Unusual::Undone, true)
        .save(db, owner)
        .map_err(told)
}

/// An old record that the program before does not have by itself any more, such as a line of the
/// bank that belongs to a payment now.
pub fn forget(db: &Connection, kind: &str, id: &str) -> Result<(), String> {
    db.execute(
        "WITH gone AS (DELETE FROM old_records WHERE kind = $1 AND outside_id = $2 RETURNING id)
         DELETE FROM photo_links WHERE kind = 'old_record' AND of_id IN (SELECT id FROM gone)",
        [kind, id],
    )
    .map(drop)
    .map_err(told)
}

// ------------------------------------------------------------------ everything is here

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Brought {
    shop: String,
    kind: String,
    turn: i64,
}

/// The last file of a move. This server says so in `GET /outbox`, and the other program opens
/// this side only then. A backup from before does not say it.
pub fn brought(db: &Connection, bytes: &[u8]) -> Result<usize, String> {
    each(db, bytes, |row: Brought| {
        let done = db.execute(
            "UPDATE sides SET brought = turn WHERE shop_id = $1 AND kind = $2 AND turn = $3 AND NOT lacks
                 AND (side = 'closing' OR brought = turn)",
            params![shop(db, &row.shop)?, row.kind, row.turn],
        );
        match done.map_err(told)? {
            0 => Err(format!(
                "this server does not know that {} of {} comes here with turn {}, or was put back from a backup. Is the courier running?",
                row.kind, row.shop, row.turn
            )),
            _ => Ok(()),
        }
    })
}
