//! What the shops go on working with when they leave the program they used before: their people
//! and when those came to work, goods that wait at the door and goods owed to customers, and the
//! photos of all that. Each thing remembers what the program before called it, so the same file
//! can come again and adds only what is not here yet. What people did here since stays.

use std::path::Path;

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::Value;

use crate::App;
use crate::arrivals::NOTE;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult};
use crate::old_records::{self, Record};
use crate::ops::{each, kyat, signed_kyat};
use crate::parties::{normal_phone, optional, required};
use crate::people;
use crate::photos::{self, Kind, Picture};
use crate::text;

/// Letters in what the program before called something.
const OUTSIDE_ID: usize = 100;
/// Letters in a text of an old record.
const LONG: usize = 10_000;
/// Photos saved together. Reading them takes the time, not saving them.
const PHOTOS_AT_ONCE: usize = 20;
/// Photos that are named when they cannot be read.
const NAMED: usize = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonRow {
    id: String,
    name: String,
    shop: String,
    joined: String,
    monthly_pay: Option<String>,
    active: bool,
    /// The number of the same person here, if somebody added them already.
    here: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttendanceRow {
    id: String,
    person: String,
    date: String,
    shop: String,
    /// Such as `2026-12-01 08:05:30`. Empty: they did not come.
    came: Option<String>,
    left: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArrivalRow {
    id: String,
    shop: String,
    at: String,
    supplier: String,
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwedRow {
    id: String,
    shop: String,
    at: String,
    customer: String,
    phone: Option<String>,
    note: String,
    receipt_back: bool,
    /// The number of the customer here, where name and phone do not tell.
    here: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordRow {
    kind: String,
    id: String,
    /// Empty for what belongs to no single shop.
    shop: Option<String>,
    date: String,
    at: Option<String>,
    /// Below zero for money that went out.
    amount: Option<String>,
    title: String,
    status: Option<String>,
    note: Option<String>,
    /// A JSON object of texts.
    details: Option<String>,
    deleted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PhotoRow {
    /// `person`, `came`, `left`, `arrival`, `owed`, or `old` with the kind of the record, such as
    /// `old payment`.
    r#for: String,
    id: String,
    /// Beside the list.
    file: String,
}

/// Brings in one file. `None` if this is not a kind of it.
pub fn import(
    db: &Connection,
    owner: &Session,
    kind: &str,
    bytes: &[u8],
) -> Option<Result<usize, String>> {
    let mut new = 0;
    let done = match kind {
        "people" => each(db, bytes, |row| add(&mut new, person(db, &row))),
        "attendance" => each(db, bytes, |row| add(&mut new, attendance(db, owner, &row))),
        "arrivals" => each(db, bytes, |row| add(&mut new, arrival(db, owner, &row))),
        "owed-goods" => each(db, bytes, |row| add(&mut new, owed(db, owner, &row))),
        "old-records" => old(db, bytes),
        _ => return None,
    };
    if kind != "old-records" && done.is_ok() {
        println!("{new} of them are new");
    }
    Some(done)
}

fn add(new: &mut usize, result: Result<bool, String>) -> Result<(), String> {
    result.map(|added| *new += usize::from(added))
}

// ------------------------------------------------------------------ what each row says

fn told(error: impl Into<ApiError>) -> String {
    let error: ApiError = error.into();
    match error.detail {
        Value::Null => error.code.to_owned(),
        detail => format!("{}: {detail}", error.code),
    }
}

fn outside_id(id: &str) -> Result<&str, String> {
    match id.trim() {
        "" => Err("a row has no id".to_owned()),
        id if id.chars().count() > OUTSIDE_ID => Err(format!("{id}: the id is too long")),
        id => Ok(id),
    }
}

fn filled(value: Option<&String>) -> Option<&str> {
    value
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

fn shop(db: &Connection, code: &str) -> Result<i64, String> {
    db.query_opt(
        "SELECT id FROM shops WHERE code = $1",
        [text::code(code).to_uppercase()],
        |row| row.get(0),
    )
    .map_err(told)?
    .ok_or_else(|| format!("there is no shop with code \"{code}\""))
}

/// A day that has come.
fn day(value: &str) -> Result<String, String> {
    let day = clock::parse(value).ok_or_else(|| format!("\"{value}\" is not like 2026-12-01"))?;
    match day > clock::today() {
        true => Err(format!("{value} has not come yet")),
        false => Ok(clock::text(day)),
    }
}

/// The day and the moment of `2026-12-01 08:05:30` in the shops.
fn moment(value: &str) -> Result<(String, i64), String> {
    let wrong = || format!("\"{value}\" is not like 2026-12-01 08:05:30");
    let (date, time) = value.split_once(' ').ok_or_else(wrong)?;
    let day = day(date)?;
    let at = clock::parse(date).and_then(|date| clock::moment(date, time));
    match at.ok_or_else(wrong)? {
        at if at > clock::now() => Err(format!("{value} has not come yet")),
        at => Ok((day, at)),
    }
}

/// What this was given here, if it came in before.
fn known(db: &Connection, kind: &str, id: &str) -> Result<Option<i64>, String> {
    db.query_opt(
        "SELECT id FROM carried WHERE kind = $1 AND outside_id = $2",
        [kind, id],
        |row| row.get(0),
    )
    .map_err(told)
}

fn remember(db: &Connection, kind: &str, id: &str, here: i64) -> Result<bool, String> {
    db.execute(
        "INSERT INTO carried (kind, outside_id, id) VALUES ($1, $2, $3)",
        params![kind, id, here],
    )
    .map(|_| true)
    .map_err(told)
}

// ------------------------------------------------------------------ the kinds

fn person(db: &Connection, row: &PersonRow) -> Result<bool, String> {
    let id = outside_id(&row.id)?;
    if known(db, "person", id)?.is_some() {
        return Ok(false);
    }
    let name = required(&row.name, "name_required").map_err(told)?;
    let joined = day(&row.joined)?;
    let shop = shop(db, &row.shop)?;
    let pay = filled(row.monthly_pay.as_ref()).map(kyat).transpose()?;
    if let Some(here) = row.here {
        let taken = "SELECT 1 FROM carried WHERE kind = 'person' AND id = $1";
        if db.exists(taken, [here]).map_err(told)? {
            return Err(format!("{name}: person {here} is somebody else already"));
        }
        // They worked before they were entered here.
        let found = db.execute(
            "UPDATE people SET joined = LEAST(joined, $2::DATE) WHERE id = $1",
            params![here, joined],
        );
        return match found.map_err(told)? {
            0 => Err(format!("{name}: there is no person {here}")),
            _ => remember(db, "person", id, here),
        };
    }
    // Two people can have one name, but one who was entered here must not be there twice.
    let same: Option<i64> = db
        .query_opt(
            "SELECT id FROM people p WHERE LOWER(REPLACE(name, ' ', '')) = $1
                 AND NOT EXISTS (SELECT 1 FROM carried WHERE kind = 'person' AND id = p.id)
             ORDER BY id LIMIT 1",
            [text::search_text([&*name])],
            |found| found.get(0),
        )
        .map_err(told)?;
    if let Some(same) = same {
        return Err(format!(
            "{name}: person {same} here has the same name. If it is the same one, write {same} \
             in the column \"here\", otherwise give one of them another name"
        ));
    }
    let here = db
        .insert(
            "INSERT INTO people (name, shop_id, joined, monthly_pay_cents, active)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
            params![name, shop, joined, pay, row.active],
        )
        .map_err(told)?;
    remember(db, "person", id, here)
}

fn attendance(db: &Connection, owner: &Session, row: &AttendanceRow) -> Result<bool, String> {
    let id = outside_id(&row.id)?;
    if known(db, "attendance", id)?.is_some() {
        return Ok(false);
    }
    let person = known(db, "person", outside_id(&row.person)?)?
        .ok_or_else(|| format!("{id}: person {} did not come in", row.person))?;
    let (date, shop) = (day(&row.date)?, shop(db, &row.shop)?);
    let came = filled(row.came.as_ref()).map(moment).transpose()?;
    let left = filled(row.left.as_ref()).map(moment).transpose()?;
    if came.as_ref().is_some_and(|(day, _)| *day != date) {
        return Err(format!("{id}: they came on another day than {date}"));
    }
    let came = came.map(|(_, at)| at);
    let left = left.map(|(_, at)| at);
    if left.is_some() && (came.is_none() || left < came) {
        return Err(format!("{id}: they left before they came"));
    }
    let there = db
        .query_opt(
            "INSERT INTO attendance (person_id, business_date, shop_id, came_at, left_at)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING RETURNING id",
            params![person, date, shop, came, left],
            |row| row.get::<i64>(0),
        )
        .map_err(told)?
        .ok_or_else(|| format!("{id}: person {} has a record of {date} already", row.person))?;
    let events = [("came", came), ("left", left)];
    let events = events.into_iter().filter(|(_, at)| at.is_some());
    let absent = came.is_none().then_some(("absent", None));
    for (kind, at) in events.chain(absent) {
        people::tell(db, owner, there, kind, at, shop, "").map_err(told)?;
    }
    remember(db, "attendance", id, there)
}

fn arrival(db: &Connection, owner: &Session, row: &ArrivalRow) -> Result<bool, String> {
    let id = outside_id(&row.id)?;
    if known(db, "arrival", id)?.is_some() {
        return Ok(false);
    }
    let (date, at) = moment(&row.at)?;
    let here = db
        .insert(
            "INSERT INTO arrivals (shop_id, business_date, created_at, user_id, supplier_name, note)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
            params![
                shop(db, &row.shop)?,
                date,
                at,
                owner.user_id,
                required(&row.supplier, "supplier_required").map_err(told)?,
                note(row.note.as_ref())?.unwrap_or_default()
            ],
        )
        .map_err(told)?;
    remember(db, "arrival", id, here)
}

fn note(value: Option<&String>) -> Result<Option<String>, String> {
    optional(value.map(String::as_str), NOTE).map_err(told)
}

fn owed(db: &Connection, owner: &Session, row: &OwedRow) -> Result<bool, String> {
    let id = outside_id(&row.id)?;
    if known(db, "owed", id)?.is_some() {
        return Ok(false);
    }
    let customer = match row.here {
        Some(here) => here,
        None => customer(db, row)?,
    };
    let (date, at) = moment(&row.at)?;
    let here = db
        .insert(
            "INSERT INTO owed_goods (shop_id, business_date, created_at, user_id, customer_id, note,
                                     receipt_back)
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
            params![
                shop(db, &row.shop)?,
                date,
                at,
                owner.user_id,
                customer,
                note(Some(&row.note))?.ok_or_else(|| format!("{id}: it has no note"))?,
                row.receipt_back
            ],
        )
        .map_err(|error| format!("{id}: {}", told(error)))?;
    remember(db, "owed", id, here)
}

/// The one customer with this name, and with this phone if there is one.
fn customer(db: &Connection, row: &OwedRow) -> Result<i64, String> {
    let phone = filled(row.phone.as_ref()).map(normal_phone);
    let found: Vec<i64> = db
        .query(
            "SELECT id FROM customers
             WHERE search_text = $1 AND ($2::TEXT IS NULL OR phone = $2) ORDER BY id LIMIT 2",
            params![text::search_text([&*row.customer]), phone],
            |row| row.get(0),
        )
        .map_err(told)?;
    match found[..] {
        [customer] => Ok(customer),
        _ => Err(format!(
            "{}: {} customers here are called {} with this phone. Write the number of the right \
             one in the column \"here\"",
            row.id,
            if found.is_empty() { "no" } else { "several" },
            row.customer
        )),
    }
}

fn old(db: &Connection, bytes: &[u8]) -> Result<usize, String> {
    let shops: Vec<(String, i64)> = db
        .query("SELECT code, id FROM shops", (), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(told)?;
    let mut records = Vec::new();
    let count = each(db, bytes, |row: RecordRow| {
        let id = outside_id(&row.id)?.to_owned();
        records.push(old_record(&shops, row).map_err(|error| format!("{id}: {error}"))?);
        Ok(())
    })?;
    let (new, changed) = old_records::save(db, &records)?;
    println!("{new} of them are new and {changed} changed");
    Ok(count)
}

fn old_record(shops: &[(String, i64)], row: RecordRow) -> Result<Record, String> {
    if !old_records::is_kind(&row.kind) {
        return Err(format!("\"{}\" is not a kind of record", row.kind));
    }
    let shop = match filled(row.shop.as_ref()) {
        None => None,
        Some(code) => {
            let code = text::code(code).to_uppercase();
            let shop = shops.iter().find(|(known, _)| *known == code);
            Some(
                shop.ok_or_else(|| format!("there is no shop with code \"{code}\""))?
                    .1,
            )
        }
    };
    let long = |value: Option<&str>| optional(value, LONG).map_err(told);
    let details = match filled(row.details.as_ref()) {
        None => Value::Object(serde_json::Map::new()),
        Some(details) => serde_json::from_str(details)
            .ok()
            .filter(|details: &Value| {
                let texts = |fields: &serde_json::Map<_, _>| fields.values().all(Value::is_string);
                details.as_object().is_some_and(texts)
            })
            .ok_or("the details are not a JSON object of texts")?,
    };
    Ok(Record {
        outside_id: outside_id(&row.id)?.to_owned(),
        kind: row.kind,
        shop,
        date: day(&row.date)?,
        at: filled(row.at.as_ref())
            .map(moment)
            .transpose()?
            .map(|(_, at)| at),
        amount: filled(row.amount.as_ref()).map(signed_kyat).transpose()?,
        title: long(Some(&row.title))?.unwrap_or_default(),
        status: long(row.status.as_deref())?.unwrap_or_default(),
        note: long(row.note.as_deref())?.unwrap_or_default(),
        details,
        deleted: row.deleted,
    })
}

// ------------------------------------------------------------------ photos

/// Brings in the photos of a list, a few at a time, because all of them together would hold up
/// the shops. What is there already is skipped, so after an interruption it goes on with the
/// same list. Photos that cannot be read stop nothing, and are named at the end.
pub async fn photos(app: &App, list: &Path) -> Result<usize, String> {
    let bytes = std::fs::read(list).map_err(|error| error.to_string())?;
    let folder = list.parent().unwrap_or(Path::new("")).to_owned();
    let mut rows = Vec::new();
    for row in csv::Reader::from_reader(&*bytes).into_deserialize() {
        rows.push(row.map_err(|error| error.to_string())?);
    }
    let count = rows.len();
    let (mut new, mut wrong) = (0, Vec::new());
    let mut rows = rows.into_iter();
    loop {
        let some: Vec<PhotoRow> = rows.by_ref().take(PHOTOS_AT_ONCE).collect();
        if some.is_empty() {
            break;
        }
        let mut pictures = Vec::new();
        for row in some {
            match picture(&folder.join(&row.file)) {
                Ok(picture) => pictures.push((row, picture)),
                Err(error) => wrong.push(format!("{}: {error}", row.file)),
            }
        }
        let (added, unknown) = app
            .db
            .write(move |db| {
                let owner = Session::owner(db)?;
                let (mut added, mut unknown) = (0, Vec::new());
                for (row, picture) in &pictures {
                    match photo_of(db, row)? {
                        Some((kind, of)) => match photos::carry(db, &owner, kind, of, picture) {
                            Err(error) if error.status.is_client_error() => {
                                unknown.push(format!("{}: {}", row.file, error.code));
                            }
                            done => added += done?,
                        },
                        None => unknown.push(format!(
                            "{}: {} {} is not here",
                            row.file, row.r#for, row.id
                        )),
                    }
                }
                Ok((added, unknown))
            })
            .await
            .map_err(told)?;
        new += added;
        wrong.extend(unknown);
    }
    println!("{new} of them are new");
    if wrong.is_empty() {
        return Ok(count);
    }
    let named = wrong.iter().take(NAMED).cloned().collect::<Vec<_>>();
    Err(format!(
        "{} of {count} photos did not come in, all others did:\n{}",
        wrong.len(),
        named.join("\n")
    ))
}

fn picture(file: &Path) -> Result<Picture, String> {
    let bytes = std::fs::read(file).map_err(|error| error.to_string())?;
    if bytes.len() > photos::MAX_PHOTO {
        return Err("too large".to_owned());
    }
    Picture::read(Bytes::from(bytes)).map_err(|_| "not a photo that can be kept".to_owned())
}

/// What a photo belongs to.
fn photo_of(db: &Connection, row: &PhotoRow) -> ApiResult<Option<(Kind, i64)>> {
    if let Some(kind) = row.r#for.strip_prefix("old ") {
        let sql = "SELECT id FROM old_records WHERE kind = $1 AND outside_id = $2";
        let id = db.query_opt(sql, [kind, row.id.trim()], |row| row.get(0))?;
        return Ok(id.map(|id| (Kind::OldRecord, id)));
    }
    let (kind, carried, id) = match &*row.r#for {
        "person" => (Kind::Person, "person", "c.id"),
        "arrival" => (Kind::Arrival, "arrival", "c.id"),
        "owed" => (Kind::Owed, "owed", "c.id"),
        "came" | "left" => (
            Kind::Attendance,
            "attendance",
            "(SELECT MIN(id) FROM attendance_events WHERE attendance_id = c.id AND kind = $3)",
        ),
        _ => return Ok(None),
    };
    let sql = format!(
        "SELECT {id} FROM carried c WHERE c.kind = $1 AND c.outside_id = $2 AND $3::TEXT <> ''"
    );
    let found = db.query_opt(&sql, [carried, row.id.trim(), &*row.r#for], |row| {
        row.get(0)
    })?;
    Ok(found.flatten().map(|id| (kind, id)))
}
