//! Compares what customers paid electronically with what the bank says came in.
//!
//! Only receipts and statement lines are compared. Nothing here changes a voucher or any
//! total. A payment is found once it is in a match with the lines that brought it.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::macros::offset;
use time::{Date, Duration, OffsetDateTime};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::text;
use crate::vouchers::{parse, post_once, require_all};

const MOST_DAYS: i64 = 62;
/// Payments and lines in one match.
const MOST_ITEMS: usize = 200;
const DAY: i64 = 24 * 60 * 60;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    /// Left out when changing one: it stays with its method.
    method_id: Option<i64>,
    name: String,
    /// The first and the last day on which customers paid into it.
    since: String,
    until: Option<String>,
}

pub async fn accounts(State(app): State<App>, session: Session) -> ApiResult<Json<Value>> {
    session.require(Right::CheckBank)?;
    app.db
        .read(|db| {
            let rows: Vec<Value> = db.query(
                "SELECT a.id, a.method_id, m.name AS method, a.name, a.since, a.until,
                        (SELECT MAX(to_at) FROM bank_imports WHERE account_id = a.id) AS known_to
                 FROM bank_accounts a JOIN payment_methods m ON m.id = a.method_id
                 ORDER BY a.method_id, a.id",
                (),
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

fn days_of(account: &Account) -> ApiResult<(String, Option<String>)> {
    let since = checked_date(Some(&account.since), String::new())?;
    let until = account.until.as_deref();
    let until = until
        .map(|until| checked_date(Some(until), String::new()))
        .transpose()?;
    match until.as_ref().is_some_and(|until| *until < since) {
        true => Err(ApiError::invalid("invalid_date")),
        false => Ok((since, until)),
    }
}

pub async fn add_account(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Account = parse(&body)?;
    let name = required(&input.name, "name_required")?;
    let (since, until) = days_of(&input)?;
    post_once(
        &app,
        session,
        &headers,
        "bank-account",
        body,
        move |db, session| {
            session.require_owner()?;
            let id = db.insert(
                "INSERT INTO bank_accounts (method_id, name, since, until)
             VALUES ((SELECT id FROM payment_methods WHERE id = $1 AND NOT cash AND NOT box),
                     $2, $3, $4) RETURNING id",
                params![input.method_id, name, since, until],
            )?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

pub async fn change_account(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    require_all(&body, &["until"])?;
    let input: Account = parse(&body)?;
    if input.method_id.is_some() {
        return Err(ApiError::invalid("invalid_request"));
    }
    let name = required(&input.name, "name_required")?;
    let (since, until) = days_of(&input)?;
    app.write_as(session, move |db, _| {
        let changed = db.execute(
            "UPDATE bank_accounts SET name = $2, since = $3, until = $4 WHERE id = $1",
            params![id, name, since, until],
        )?;
        if changed == 0 {
            return Err(ApiError::not_found());
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    at: i64,
    amount_cents: i64,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    reference: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Statement {
    account_id: i64,
    /// The first and the last second that the statement covers.
    from_at: i64,
    to_at: i64,
    /// Money that came in. The rest of a statement is left out.
    lines: Vec<Line>,
}

/// The shops' day of a moment.
fn day_of(at: i64) -> ApiResult<Date> {
    OffsetDateTime::from_unix_timestamp(at)
        .map(|at| at.to_offset(offset!(+6:30)).date())
        .map_err(|_| ApiError::invalid("invalid_time"))
}

/// The first second of a day in the shops.
fn start_of(day: Date) -> i64 {
    day.midnight()
        .assume_offset(offset!(+6:30))
        .unix_timestamp()
}

/// The lines as columns, ready to be stored.
#[derive(Default)]
struct Columns {
    at: Vec<i64>,
    days: Vec<String>,
    amounts: Vec<i64>,
    senders: Vec<String>,
    references: Vec<String>,
    /// Two statements that overlap name the same payment twice. Lines are the same when all
    /// they say is the same, and the second such line of a statement is the second payment.
    marks: Vec<String>,
    nth: Vec<i64>,
}

fn columns(statement: &Statement) -> ApiResult<Columns> {
    let mut columns = Columns::default();
    let mut seen: HashMap<String, i64> = HashMap::new();
    for line in &statement.lines {
        if !(statement.from_at..=statement.to_at).contains(&line.at) {
            return Err(ApiError::invalid("outside_the_statement"));
        }
        let amount = money::check_cents(line.amount_cents)?;
        if amount == 0 {
            return Err(ApiError::invalid("invalid_amount"));
        }
        let sender = optional(Some(&line.sender), 300)?.unwrap_or_default();
        let reference = optional(Some(&line.reference), 500)?.unwrap_or_default();
        let said = [&sender, &reference].map(|part| text::words(part).concat());
        let mark = json!([line.at, amount, said]).to_string();
        let mark = hex::encode(Sha256::digest(mark));
        let nth = seen.entry(mark.clone()).or_default();
        *nth += 1;
        columns.at.push(line.at);
        columns.days.push(clock::text(day_of(line.at)?));
        columns.amounts.push(amount);
        columns.senders.push(sender);
        columns.references.push(reference);
        columns.nth.push(*nth);
        columns.marks.push(mark);
    }
    Ok(columns)
}

/// Adds a statement. Lines that are known already are counted and left alone, so a statement
/// can be added again or overlap another one.
pub async fn add_statement(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckBank)?;
    let input: Statement = parse(&body)?;
    if input.from_at < 0 || input.to_at < input.from_at || input.to_at > clock::now() {
        // One that says it covers tomorrow would make tomorrow's payments look lost.
        return Err(ApiError::invalid("invalid_time"));
    }
    let columns = columns(&input)?;
    post_once(
        &app,
        session,
        &headers,
        "statement",
        body,
        move |db, session| {
            session.require(Right::CheckBank)?;
            lock::bank(db)?;
            let new = db.execute(
                "INSERT INTO bank_lines (account_id, at, business_date, amount_cents, sender,
                                     reference, mark, nth)
             SELECT $1, at, day::DATE, amount, sender, reference, mark, nth
             FROM UNNEST($2::BIGINT[], $3::TEXT[], $4::BIGINT[], $5::TEXT[], $6::TEXT[],
                         $7::TEXT[], $8::BIGINT[])
                  AS t(at, day, amount, sender, reference, mark, nth)
             ON CONFLICT DO NOTHING",
                params![
                    input.account_id,
                    columns.at,
                    columns.days,
                    columns.amounts,
                    columns.senders,
                    columns.references,
                    columns.marks,
                    columns.nth
                ],
            )?;
            let id = db.insert(
                "INSERT INTO bank_imports (account_id, from_at, to_at, user_id, created_at)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
                [
                    input.account_id,
                    input.from_at,
                    input.to_at,
                    session.user_id,
                    clock::now(),
                ],
            )?;
            let (from, to) = (day_of(input.from_at)?, day_of(input.to_at)?);
            let found = find(db, &clock::text(from), &clock::text(to))?;
            Ok(json!({
                "id": id,
                "new": new,
                "known": columns.at.len() as u64 - new,
                "found": found,
            }))
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct When {
    method_id: Option<i64>,
    shop_id: Option<i64>,
    date: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

impl When {
    /// The days from `from` to `to`, by default the last seven.
    fn range(&self) -> ApiResult<(Date, Date)> {
        let today = clock::today();
        let day = |text: &Option<String>, fallback: Date| match text {
            None => Ok(fallback),
            Some(text) => clock::parse(text).ok_or_else(|| ApiError::invalid("invalid_date")),
        };
        let to = day(&self.to, today)?;
        let from = day(&self.from, to - Duration::days(6))?;
        if !(0..MOST_DAYS).contains(&(to - from).whole_days()) {
            return Err(ApiError::invalid("invalid_date"));
        }
        Ok((from, to))
    }
}

/// Looks again for payments and lines that belong together, for example because a payment was
/// entered after the statement was added.
pub async fn find_again(
    State(app): State<App>,
    session: Session,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    let (from, to) = when.range()?;
    app.write_as(session, move |db, session| {
        session.require(Right::CheckBank)?;
        lock::bank(db)?;
        let found = find(db, &clock::text(from), &clock::text(to))?;
        Ok(Json(json!({ "found": found })))
    })
    .await
}

/// Matches what can only be right: on one day and for one way of paying, as many payments of
/// an amount as lines of that amount. Which line is whose does not matter then, because every
/// one of these payments came in. Gives how many payments were found.
///
/// A match that somebody undid is never made again.
fn find(db: &Connection, from: &str, to: &str) -> ApiResult<usize> {
    let pairs: Vec<(Vec<i64>, Vec<i64>)> = db.query(
        "WITH paid AS (
             SELECT r.method_id, r.business_date, r.amount_cents, ARRAY_AGG(r.id ORDER BY r.id) AS ids
             FROM receipts r JOIN payment_methods m ON m.id = r.method_id AND NOT m.cash
             WHERE r.shop_id = ANY(ARRAY(SELECT id FROM shops))
               AND r.business_date BETWEEN $1 AND $2 AND NOT r.voided
               AND NOT EXISTS (SELECT 1 FROM bank_match_items i WHERE i.receipt_id = r.id AND i.active)
             GROUP BY 1, 2, 3
         ), came AS (
             SELECT a.method_id, l.business_date, l.amount_cents, ARRAY_AGG(l.id ORDER BY l.id) AS ids
             FROM bank_lines l JOIN bank_accounts a ON a.id = l.account_id
             WHERE l.business_date BETWEEN $1 AND $2
               AND NOT EXISTS (SELECT 1 FROM bank_match_items i WHERE i.line_id = l.id AND i.active)
             GROUP BY 1, 2, 3
         )
         SELECT p.ids, c.ids FROM paid p JOIN came c USING (method_id, business_date, amount_cents)
         WHERE CARDINALITY(p.ids) = CARDINALITY(c.ids) AND CARDINALITY(p.ids) <= $3
           AND NOT EXISTS (
               SELECT 1 FROM bank_matches m
               JOIN bank_match_items r ON r.match_id = m.id AND r.receipt_id = ANY(p.ids)
               JOIN bank_match_items l ON l.match_id = m.id AND l.line_id = ANY(c.ids)
               WHERE m.undone_by IS NOT NULL)
         ORDER BY p.ids",
        params![from, to, MOST_ITEMS as i64 / 2],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut found = 0;
    for (receipts, lines) in pairs {
        if hold(db, &receipts)?.len() == receipts.len() {
            found += receipts.len();
            save_match(db, "exact", None, None, &receipts, &lines)?;
        }
    }
    Ok(found)
}

/// A payment that is being compared.
struct Payment {
    amount: i64,
    method: i64,
}

/// Keeps payments from being undone until this is saved. Leaves out what is undone already
/// and what is not electronic.
fn hold(db: &Connection, receipts: &[i64]) -> ApiResult<Vec<Payment>> {
    Ok(db.query(
        "SELECT r.amount_cents, r.method_id FROM receipts r
         JOIN payment_methods m ON m.id = r.method_id AND NOT m.cash
         WHERE r.id = ANY($1) AND NOT r.voided ORDER BY r.id FOR SHARE OF r",
        params![receipts],
        |row| {
            Ok(Payment {
                amount: row.get(0)?,
                method: row.get(1)?,
            })
        },
    )?)
}

fn save_match(
    db: &Connection,
    kind: &str,
    user: Option<i64>,
    reason: Option<&str>,
    receipts: &[i64],
    lines: &[i64],
) -> ApiResult<i64> {
    let id = db.insert(
        "INSERT INTO bank_matches (kind, user_id, reason, created_at) VALUES ($1, $2, $3, $4)
         RETURNING id",
        params![kind, user, reason, clock::now()],
    )?;
    db.execute(
        "INSERT INTO bank_match_items (match_id, receipt_id, line_id)
         SELECT $1::BIGINT, receipt, NULL::BIGINT FROM UNNEST($2::BIGINT[]) receipt
         UNION ALL SELECT $1::BIGINT, NULL, line FROM UNNEST($3::BIGINT[]) line",
        params![id, receipts, lines],
    )?;
    Ok(id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewMatch {
    receipt_ids: Vec<i64>,
    line_ids: Vec<i64>,
    reason: Option<String>,
}

/// The owner says what belongs together. If the amounts differ, or one side is missing, they
/// say why.
pub async fn match_by_hand(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let mut input: NewMatch = parse(&body)?;
    for ids in [&mut input.receipt_ids, &mut input.line_ids] {
        ids.sort_unstable();
        ids.dedup();
    }
    let items = input.receipt_ids.len() + input.line_ids.len();
    if items == 0 || items > MOST_ITEMS {
        return Err(ApiError::invalid("invalid_request"));
    }
    let reason = optional(input.reason.as_deref(), 500)?;
    post_once(
        &app,
        session,
        &headers,
        "bank-match",
        body,
        move |db, session| {
            session.require_owner()?;
            lock::bank(db)?;
            let payments = hold(db, &input.receipt_ids)?;
            let lines: Vec<Payment> = db.query(
                "SELECT l.amount_cents, a.method_id FROM bank_lines l
             JOIN bank_accounts a ON a.id = l.account_id WHERE l.id = ANY($1)",
                params![input.line_ids],
                |row| {
                    Ok(Payment {
                        amount: row.get(0)?,
                        method: row.get(1)?,
                    })
                },
            )?;
            if payments.len() + lines.len() != items {
                return Err(ApiError::invalid("unknown_reference"));
            }
            let mut all = payments.iter().chain(&lines);
            let method = all.next().map(|payment| payment.method);
            if all.any(|payment| Some(payment.method) != method) {
                return Err(ApiError::invalid("different_methods"));
            }
            let taken = db.exists(
                "SELECT 1 FROM bank_match_items
             WHERE active AND (receipt_id = ANY($1) OR line_id = ANY($2))",
                params![input.receipt_ids, input.line_ids],
            )?;
            if taken {
                return Err(ApiError::conflict("already_matched"));
            }
            let sum = |side: &[Payment]| side.iter().map(|payment| payment.amount).sum::<i64>();
            let difference = sum(&lines) - sum(&payments);
            let kind = if difference == 0 {
                "by_hand"
            } else {
                "explained"
            };
            if difference != 0 && reason.is_none() {
                return Err(ApiError::invalid("reason_required")
                    .with(json!({ "difference_cents": difference })));
            }
            let id = save_match(
                db,
                kind,
                Some(session.user_id),
                reason.as_deref(),
                &input.receipt_ids,
                &input.line_ids,
            )?;
            Ok(json!({ "id": id, "difference_cents": difference }))
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Undo {
    reason: String,
}

pub async fn undo_match(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Undo>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let reason = required(&input.reason, "reason_required")?;
    app.write_as(session, move |db, session| {
        lock::bank(db)?;
        let changed = db.execute(
            "UPDATE bank_matches SET undone_at = $2, undone_by = $3, undone_reason = $4
             WHERE id = $1 AND undone_at IS NULL",
            params![id, clock::now(), session.user_id, reason],
        )?;
        if changed == 0 {
            return match db.exists("SELECT 1 FROM bank_matches WHERE id = $1", [id])? {
                true => Err(ApiError::conflict("already_undone")),
                false => Err(ApiError::not_found()),
            };
        }
        db.execute(
            "UPDATE bank_match_items SET active = false WHERE match_id = $1",
            [id],
        )?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Whether the statements of every account that customers could pay into cover a whole day.
/// Until they do, a payment that is not found may still be in a statement nobody has added.
struct Coverage {
    accounts: Vec<Covered>,
}

struct Covered {
    since: Date,
    until: Date,
    /// The first and last second of each statement, oldest first.
    periods: Vec<(i64, i64)>,
}

impl Coverage {
    fn load(db: &Connection, method: i64, from: Date, to: Date) -> ApiResult<Self> {
        let accounts: Vec<(i64, String, Option<String>)> = db.query(
            "SELECT id, since, until FROM bank_accounts WHERE method_id = $1",
            [method],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let mut coverage = Self { accounts: vec![] };
        for (id, since, until) in accounts {
            let periods = db.query(
                "SELECT from_at, to_at FROM bank_imports
                 WHERE account_id = $1 AND to_at >= $2 AND from_at < $3 ORDER BY from_at",
                [id, start_of(from), start_of(to) + DAY],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let day = |text: &str| clock::parse(text).ok_or_else(|| ApiError::internal("no date"));
            let until = until.map_or(Ok(Date::MAX), |until| day(&until))?;
            coverage.accounts.push(Covered {
                since: day(&since)?,
                until,
                periods,
            });
        }
        Ok(coverage)
    }

    fn whole(&self, day: Date) -> bool {
        let mut used = self
            .accounts
            .iter()
            .filter(|account| (account.since..=account.until).contains(&day))
            .peekable();
        used.peek().is_some() && used.all(|account| covers(&account.periods, start_of(day)))
    }
}

/// Whether periods, sorted by their first second, cover the day that starts at `start`.
fn covers(periods: &[(i64, i64)], start: i64) -> bool {
    let mut next = start;
    for &(from, to) in periods {
        if from > next {
            break;
        }
        next = next.max(to + 1);
    }
    next >= start + DAY
}

/// What matches of some days look like, for one way of paying.
pub async fn days(
    State(app): State<App>,
    session: Session,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckBank)?;
    let (from, to) = when.range()?;
    let method = when
        .method_id
        .ok_or_else(|| ApiError::invalid("invalid_request"))?;
    app.db
        .read(move |db| {
            let coverage = Coverage::load(db, method, from, to)?;
            let mut rows: Vec<Value> = db.query(
                "SELECT day AS date,
                        COUNT(*) FILTER (WHERE paid AND found) AS found,
                        COALESCE(SUM(amount_cents) FILTER (WHERE paid AND found), 0) AS found_cents,
                        COUNT(*) FILTER (WHERE paid AND NOT found) AS not_in_bank,
                        COALESCE(SUM(amount_cents) FILTER (WHERE paid AND NOT found), 0)
                            AS not_in_bank_cents,
                        COUNT(*) FILTER (WHERE NOT paid AND NOT found) AS only_in_bank,
                        COALESCE(SUM(amount_cents) FILTER (WHERE NOT paid AND NOT found), 0)
                            AS only_in_bank_cents
                 FROM (
                     SELECT r.business_date AS day, true AS paid, r.amount_cents,
                            EXISTS (SELECT 1 FROM bank_match_items i
                                    WHERE i.receipt_id = r.id AND i.active) AS found
                     FROM receipts r
                     WHERE r.shop_id = ANY(ARRAY(SELECT id FROM shops)) AND r.method_id = $1
                       AND r.business_date BETWEEN $2 AND $3 AND NOT r.voided
                     UNION ALL
                     SELECT l.business_date, false, l.amount_cents,
                            EXISTS (SELECT 1 FROM bank_match_items i
                                    WHERE i.line_id = l.id AND i.active)
                     FROM bank_lines l JOIN bank_accounts a ON a.id = l.account_id
                     WHERE a.method_id = $1 AND l.business_date BETWEEN $2 AND $3
                 ) both_sides
                 GROUP BY day ORDER BY day DESC",
                params![method, clock::text(from), clock::text(to)],
                object,
            )?;
            for row in &mut rows {
                let day = row["date"].as_str().and_then(clock::parse);
                row["covered"] = json!(day.is_some_and(|day| coverage.whole(day)));
            }
            Ok(Json(json!(rows)))
        })
        .await
}

/// One day: every payment with whether it was found, and the lines no payment belongs to.
pub async fn day(
    State(app): State<App>,
    session: Session,
    Query(when): Query<When>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckBank)?;
    let method = when
        .method_id
        .ok_or_else(|| ApiError::invalid("invalid_request"))?;
    app.db
        .read(move |db| {
            let date = checked_date(when.date.as_deref(), clock::text(clock::today()))?;
            let day = clock::parse(&date).ok_or_else(|| ApiError::invalid("invalid_date"))?;
            let payments: Vec<Value> = db.query(
                "SELECT r.id, r.number, r.shop_id, s.name AS shop, v.number AS sale,
                        c.name AS customer, r.amount_cents, u.username AS entered_by,
                        i.match_id, m.kind AS match, m.reason
                 FROM receipts r JOIN shops s ON s.id = r.shop_id
                 JOIN sales v ON v.id = r.sale_id LEFT JOIN customers c ON c.id = v.customer_id
                 JOIN users u ON u.id = r.user_id
                 LEFT JOIN bank_match_items i ON i.receipt_id = r.id AND i.active
                 LEFT JOIN bank_matches m ON m.id = i.match_id
                 WHERE r.shop_id = ANY(ARRAY(SELECT id FROM shops
                                             WHERE $3::BIGINT IS NULL OR id = $3))
                   AND r.method_id = $1 AND r.business_date = $2 AND NOT r.voided
                 ORDER BY i.match_id IS NOT NULL, r.amount_cents DESC, r.id",
                params![method, date, when.shop_id],
                object,
            )?;
            let lines: Vec<Value> = db.query(
                "SELECT l.id, a.name AS account, l.at, l.amount_cents, l.sender, l.reference
                 FROM bank_lines l JOIN bank_accounts a ON a.id = l.account_id
                 WHERE a.method_id = $1 AND l.business_date = $2
                   AND NOT EXISTS (SELECT 1 FROM bank_match_items i
                                   WHERE i.line_id = l.id AND i.active)
                 ORDER BY l.amount_cents DESC, l.id",
                params![method, date],
                object,
            )?;
            Ok(Json(json!({
                "date": date,
                "covered": Coverage::load(db, method, day, day)?.whole(day),
                "payments": payments,
                "only_in_bank": lines,
            })))
        })
        .await
}

/// Lines that could be a payment that was not found: free, of about the same amount and at
/// most three days away. The likeliest come first. Banks keep a small part of some payments.
pub async fn likely(
    State(app): State<App>,
    session: Session,
    Path(receipt): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckBank)?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT l.id, a.name AS account, l.business_date AS date, l.at, l.amount_cents,
                        l.amount_cents - r.amount_cents AS difference_cents, l.sender, l.reference
                 FROM receipts r JOIN bank_accounts a ON a.method_id = r.method_id
                 JOIN bank_lines l ON l.account_id = a.id
                      AND l.business_date BETWEEN r.business_date - 3 AND r.business_date + 3
                 WHERE r.id = $1 AND NOT r.voided
                   AND ABS(l.amount_cents - r.amount_cents) <= GREATEST(50000, r.amount_cents / 100)
                   AND NOT EXISTS (SELECT 1 FROM bank_match_items i
                                   WHERE i.line_id = l.id AND i.active)
                 ORDER BY ABS(l.amount_cents - r.amount_cents),
                          ABS(l.business_date - r.business_date), l.id
                 LIMIT 20",
                [receipt],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[derive(Deserialize)]
pub struct Page {
    before_id: Option<i64>,
}

/// Every match that was ever made, newest first, also those that were undone.
pub async fn matches(
    State(app): State<App>,
    session: Session,
    Query(page): Query<Page>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckBank)?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT m.id, m.kind, m.reason, u.username AS matched_by, m.created_at,
                        m.undone_at, d.username AS undone_by, m.undone_reason, t.payments,
                        t.paid_cents, t.lines, t.came_cents
                 FROM (SELECT * FROM bank_matches WHERE id < $1 ORDER BY id DESC LIMIT 100) m
                 LEFT JOIN users u ON u.id = m.user_id LEFT JOIN users d ON d.id = m.undone_by
                 CROSS JOIN LATERAL (
                     SELECT STRING_AGG(r.number, ', ' ORDER BY r.id) AS payments,
                            COALESCE(SUM(r.amount_cents), 0) AS paid_cents,
                            COUNT(l.id) AS lines, COALESCE(SUM(l.amount_cents), 0) AS came_cents
                     FROM bank_match_items i LEFT JOIN receipts r ON r.id = i.receipt_id
                     LEFT JOIN bank_lines l ON l.id = i.line_id WHERE i.match_id = m.id
                 ) t
                 ORDER BY m.id DESC",
                [page.before_id.unwrap_or(i64::MAX)],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_covered_only_without_a_gap() {
        let start = 1_000_000;
        let end = start + DAY - 1;
        assert!(covers(&[(start, end)], start));
        assert!(covers(&[(start - 5, start + 10), (start + 11, end)], start));
        assert!(covers(
            &[(start, end - 9), (start + 3, start + 4), (end - 20, end)],
            start
        ));
        assert!(!covers(&[], start));
        assert!(!covers(&[(start + 1, end)], start));
        assert!(!covers(&[(start, end - 1)], start));
        assert!(!covers(&[(start, start + 10), (start + 12, end)], start));
    }

    #[test]
    fn a_day_starts_at_midnight_in_the_shops() {
        let day = clock::parse("2026-01-06").unwrap();
        assert_eq!(day_of(start_of(day)).unwrap(), day);
        assert_eq!(day_of(start_of(day) + DAY - 1).unwrap(), day);
        assert_eq!(day_of(start_of(day) - 1).unwrap(), day - Duration::days(1));
    }
}
