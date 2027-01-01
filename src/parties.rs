use crate::db::{Connection, Param, Params, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name};
use crate::auth::Session;
use crate::beside;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::money;
use crate::people::minute;
use crate::rights::Right;
use crate::text;
use crate::vouchers::{Edit, Replaced, parse, require_all};

const MAX_LIMIT: i64 = money::MAX_CENTS;
const MAX_DAYS: i64 = 3_650;

#[derive(Clone, Copy)]
pub enum Kind {
    Customers,
    Suppliers,
}

impl Kind {
    pub fn parse(value: &str) -> ApiResult<Self> {
        match value {
            "customers" => Ok(Self::Customers),
            "suppliers" => Ok(Self::Suppliers),
            _ => Err(ApiError::not_found()),
        }
    }

    /// What it takes to add or change one.
    fn right(self) -> Right {
        match self {
            Self::Customers => Right::AddCustomers,
            Self::Suppliers => Right::Purchase,
        }
    }

    /// What it takes to see everyone's debts at once.
    fn debts_right(self) -> Right {
        match self {
            Self::Customers => Right::SeeProfit,
            Self::Suppliers => Right::PaySuppliers,
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Customers => "customers",
            Self::Suppliers => "suppliers",
        }
    }

    /// What everyone who finds one sees.
    fn fields(self) -> &'static str {
        match self {
            Self::Customers => {
                "id, name, phone, address, version, viber, price_level, gate, gate_address, gate_opens,
                 gate_closes, credit_limit_cents"
            }
            Self::Suppliers => {
                "id, name, phone, address, version, bank_account, credit_limit_cents, credit_days"
            }
        }
    }

    /// What it takes to change how much may be owed, and for how long.
    fn credit_right(self) -> Right {
        match self {
            Self::Customers => Right::ChangePrices,
            Self::Suppliers => Right::PaySuppliers,
        }
    }
}

#[derive(Deserialize)]
pub struct NewParty {
    name: String,
    phone: String,
    #[serde(default)]
    address: String,
    /// Set after staff have looked at the matches and still want a new record.
    #[serde(default)]
    allow_duplicate: bool,
    /// The price level a customer usually pays. Left out, it stays as it is.
    #[serde(default, deserialize_with = "given")]
    price_level: Option<Option<i64>>,
    #[serde(flatten)]
    details: Details,
}

/// More about a customer or supplier. What is left out stays as it is, and `null` empties it.
#[derive(Deserialize)]
struct Details {
    #[serde(default, deserialize_with = "given")]
    viber: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    gate: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    gate_address: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    gate_opens: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    gate_closes: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    bank_account: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    credit_limit_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "given")]
    credit_days: Option<Option<i64>>,
}

impl Details {
    fn save(&self, db: &Connection, session: &Session, kind: Kind, id: i64) -> ApiResult<()> {
        let (anyone, credit) = (kind.right(), kind.credit_right());
        for (column, asked, max, right) in [
            ("gate", &self.gate, 200, anyone),
            ("gate_address", &self.gate_address, 500, anyone),
            ("bank_account", &self.bank_account, 500, anyone),
        ] {
            let Some(asked) = asked else { continue };
            let value = optional(asked.as_deref(), max)?;
            set(
                db,
                session,
                kind,
                id,
                (column, &value, value.is_none(), right),
            )?;
        }
        if let Some(asked) = &self.viber {
            let value = match optional(asked.as_deref(), 200)? {
                Some(typed) => Some(checked_phone(&typed)?),
                None => None,
            };
            set(
                db,
                session,
                kind,
                id,
                ("viber", &value, value.is_none(), anyone),
            )?;
        }
        for (column, asked) in [
            ("gate_opens", &self.gate_opens),
            ("gate_closes", &self.gate_closes),
        ] {
            let Some(asked) = asked else { continue };
            let value = asked
                .as_deref()
                .map(text::clean)
                .filter(|it| !it.is_empty());
            value.as_deref().map(minute).transpose()?;
            set(
                db,
                session,
                kind,
                id,
                (column, &value, value.is_none(), anyone),
            )?;
        }
        for (column, asked, max) in [
            ("credit_limit_cents", self.credit_limit_cents, MAX_LIMIT),
            ("credit_days", self.credit_days, MAX_DAYS),
        ] {
            let Some(value) = asked else { continue };
            if value.is_some_and(|value| !(0..=max).contains(&value)) {
                return Err(ApiError::invalid("invalid_amount").with(json!({ "field": column })));
            }
            set(
                db,
                session,
                kind,
                id,
                (column, &value, value.is_none(), credit),
            )?;
        }
        Ok(())
    }
}

/// Changes one field, which takes `right` only if it is another value than before.
fn set(
    db: &Connection,
    session: &Session,
    kind: Kind,
    id: i64,
    (column, value, empty, right): (&str, &dyn Param, bool, Right),
) -> ApiResult<()> {
    if !kind.fields().contains(column) {
        // A form for both kinds can send it empty.
        return match empty {
            true => Ok(()),
            false => Err(ApiError::invalid("invalid_request").with(json!({ "field": column }))),
        };
    }
    let table = kind.table();
    let changed = db.execute(
        &format!("UPDATE {table} SET {column} = $2 WHERE id = $1 AND {column} IS DISTINCT FROM $2"),
        &[&id as &dyn Param, value][..],
    )?;
    if changed > 0 {
        session.require(right)?;
    }
    Ok(())
}

/// Tells `null` apart from a field that was left out.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(value).map(Some)
}

/// Decides what a customer pays, so it takes the same right as changing prices.
fn set_price_level(
    db: &Connection,
    session: &Session,
    kind: Kind,
    id: i64,
    asked: Option<Option<i64>>,
) -> ApiResult<()> {
    let Some(level) = asked else {
        return Ok(());
    };
    if matches!(kind, Kind::Suppliers) && level.is_none() {
        return Ok(());
    }
    if matches!(kind, Kind::Suppliers) || level.is_some_and(|level| !(1..=5).contains(&level)) {
        return Err(ApiError::invalid("invalid_price_level"));
    }
    let changed = db.execute(
        "UPDATE customers SET price_level = $2 WHERE id = $1 AND price_level IS DISTINCT FROM $2",
        params![id, level],
    )?;
    if changed > 0 {
        session.require(Right::ChangePrices)?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    pub q: String,
    /// Only customers who owe something, or suppliers who are owed something. The most first.
    #[serde(default)]
    owing: bool,
    /// How many to send at most. Without it a page: 30, or 100 of those who owe something.
    limit: Option<i64>,
}

const PAGE: i64 = 30;
const OWING_PAGE: i64 = 100;
/// For a page that lists everybody.
const LONG_PAGE: i64 = 5_000;

/// Digits only, in Latin numerals, with the +95 country code written as a leading 0.
pub fn normal_phone(value: &str) -> String {
    let digits: String = value
        .chars()
        .filter_map(|c| match c {
            '0'..='9' => Some(c),
            '\u{1040}'..='\u{1049}' => char::from_digit(c as u32 - 0x1040, 10),
            _ => None,
        })
        .collect();
    let long = digits.strip_prefix("00").unwrap_or(&digits);
    let international = value.trim_start().starts_with('+')
        || long.len() < digits.len()
        || long.starts_with("959") && long.len() >= 10;
    match long.strip_prefix("95") {
        Some(rest) if international => format!("0{}", rest.trim_start_matches('0')),
        // Spreadsheets drop the leading 0 of a mobile number.
        _ if !international && digits.starts_with('9') && (9..=10).contains(&digits.len()) => {
            format!("0{digits}")
        }
        _ => digits,
    }
}

fn checked_phone(typed: &str) -> ApiResult<String> {
    let phone = normal_phone(typed);
    match (1..=20).contains(&phone.len()) {
        true => Ok(phone),
        false => Err(ApiError::invalid("phone_required")),
    }
}

pub fn required(value: &str, code: &'static str) -> ApiResult<String> {
    optional(Some(value), 200)?.ok_or_else(|| ApiError::invalid(code))
}

/// Cleans text and refuses anything longer than `max` characters. Empty becomes `None`.
pub fn optional(value: Option<&str>, max: usize) -> ApiResult<Option<String>> {
    let text = text::clean(value.unwrap_or_default());
    if text.chars().count() > max {
        return Err(ApiError::invalid("text_too_long").with(json!({ "max": max })));
    }
    Ok((!text.is_empty()).then_some(text))
}

/// Whose goods they are, and whether the name made a new customer. Only an owed-goods entry may
/// introduce one without a phone.
pub fn owed_customer(
    db: &Connection,
    session: &Session,
    shop: i64,
    name: &str,
    phone: Option<&str>,
    sold_to: Option<i64>,
    new_customer: bool,
) -> ApiResult<(i64, bool)> {
    let name = text::clean(name)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name = required(&name, "name_required")?;
    let phone = match phone.map(str::trim) {
        None | Some("") => String::new(),
        Some(number) => checked_phone(number)?,
    };
    // Search ignores all spaces. Check word boundaries before assigning goods.
    let exact = text::words(&name);
    let key = exact.concat();
    // Take the lock before looking. A concurrent first entry may have just
    // made this customer known here, even after someone chose "new".
    lock::parties(db)?;
    // Old debts are sales too. A linked sale already identifies the buyer. A phone on file under
    // another name is most likely the same person, so that is asked too.
    let mut matches: Vec<(i64, String, String, bool)> = db.query(
        "SELECT c.id, c.name, c.phone,
                EXISTS (SELECT 1 FROM sales WHERE shop_id = $2 AND customer_id = c.id)
             OR EXISTS (SELECT 1 FROM orders WHERE shop_id = $2 AND customer_id = c.id)
             OR EXISTS (SELECT 1 FROM owed_goods WHERE shop_id = $2 AND customer_id = c.id)
         FROM customers c
         WHERE (c.search_text = $1 OR ($4 <> '' AND c.phone = $4))
           AND ($3::BIGINT IS NULL OR c.id = $3) ORDER BY c.id",
        params![key, shop, sold_to, phone],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let named = |other: &str| text::words(other) == exact;
    let same_phone = |number: &str| !phone.is_empty() && number == phone;
    matches.retain(|(_, other, number, _)| named(other) || same_phone(number));
    let mut candidates = (matches.iter()).filter(|(_, other, number, here)| {
        named(other)
            && if phone.is_empty() {
                *here
            } else {
                same_phone(number)
            }
    });
    let first = candidates.next();
    if !new_customer
        && let Some((id, ..)) = first
        && candidates.next().is_none()
    {
        return Ok((*id, false));
    }
    if sold_to.is_some() {
        return Err(ApiError::invalid("unknown_reference"));
    }
    if matches.is_empty() || (new_customer && first.is_none()) {
        session.require(Right::AddCustomers)?;
        let party = Party {
            name,
            phone,
            address: String::new(),
        };
        return Ok((party.save(db, Kind::Customers)?, true));
    }
    let choices: Vec<_> = matches
        .into_iter()
        .map(
            |(id, name, phone, here)| json!({"id": id, "name": name, "phone": phone, "here": here}),
        )
        .collect();
    Err(ApiError::conflict("which_customer").with(Value::Array(choices)))
}

/// A name, phone and address ready to store.
pub struct Party {
    name: String,
    phone: String,
    address: String,
}

impl Party {
    pub fn check(name: &str, phone: &str, address: &str) -> ApiResult<Self> {
        let phone = checked_phone(phone)?;
        Ok(Self {
            name: required(name, "name_required")?,
            phone,
            address: optional(Some(address), 500)?.unwrap_or_default(),
        })
    }

    fn without_phone(name: &str, address: &str) -> ApiResult<Self> {
        Ok(Self {
            name: required(name, "name_required")?,
            phone: String::new(),
            address: optional(Some(address), 500)?.unwrap_or_default(),
        })
    }

    /// Refuses a phone number that another record already uses.
    fn check_new(&self, db: &Connection, kind: Kind, own_id: i64) -> ApiResult<()> {
        let matches = find(
            db,
            kind,
            "phone = $1 AND id <> $2",
            "name, id",
            PAGE,
            params![self.phone, own_id],
        )?;
        if matches.is_empty() {
            Ok(())
        } else {
            Err(ApiError::conflict("possible_duplicate").with(json!(matches)))
        }
    }

    pub fn insert(&self, db: &Connection, kind: Kind, allow_duplicate: bool) -> ApiResult<i64> {
        if !allow_duplicate {
            lock::parties(db)?;
            self.check_new(db, kind, 0)?;
        }
        self.save(db, kind)
    }

    /// Lets others have this phone number too, if they have another name.
    pub fn insert_named(&self, db: &Connection, kind: Kind) -> ApiResult<i64> {
        lock::parties(db)?;
        let known = db.exists(
            &format!(
                "SELECT 1 FROM {} WHERE phone = $1 AND search_text = $2",
                kind.table()
            ),
            [&self.phone, &text::search_text([&*self.name])],
        )?;
        if known {
            return Err(ApiError::conflict("already_exists"));
        }
        self.save(db, kind)
    }

    fn save(&self, db: &Connection, kind: Kind) -> ApiResult<i64> {
        Ok(db.insert(
            &format!(
                "INSERT INTO {} (name, phone, address, search_text)
                 VALUES ($1, $2, $3, $4) RETURNING id",
                kind.table()
            ),
            [
                &self.name,
                &self.phone,
                &self.address,
                &text::search_text([&*self.name]),
            ],
        )?)
    }
}

fn find(
    db: &Connection,
    kind: Kind,
    clause: &str,
    order: &str,
    most: i64,
    args: impl Params,
) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "SELECT {} FROM {} WHERE {clause} ORDER BY {order} LIMIT {most}",
        kind.fields(),
        kind.table()
    );
    let rows = db.query(&sql, args, object)?;
    Ok(rows)
}

/// Like `find`, with what is still owed in `shop`, as in the debts report. Without an `order`,
/// only those who owe something come, the most first. An owner who is in none sees what is owed
/// to any of them. A shop that takes payments for all shops looks up one customer at a time in
/// `debts::unpaid`, which counts the looks.
fn find_with_debts(
    db: &Connection,
    shop: Option<i64>,
    kind: Kind,
    clause: &str,
    order: Option<&str>,
    most: i64,
    mut args: Vec<String>,
) -> ApiResult<Vec<Value>> {
    let mut shops = "true".to_owned();
    if let Some(shop) = shop {
        args.push(shop.to_string());
        shops = format!("shop_id = ${}::TEXT::BIGINT", args.len());
    }
    let (vouchers, party, due, open) = match kind {
        Kind::Customers => (
            "sales",
            "customer_id",
            "total_cents - paid_cents - credited_cents",
            "paid_cents + credited_cents < total_cents",
        ),
        Kind::Suppliers => (
            "purchases",
            "supplier_id",
            "goods_cents - paid_cents - credited_cents",
            "NOT voided AND paid_cents + credited_cents < goods_cents",
        ),
    };
    let (table, fields) = (kind.table(), kind.fields());
    let sql = match order {
        None => format!(
            "SELECT {fields}, due_cents FROM {table}
             JOIN (SELECT {party} AS party, SUM({due}) AS due_cents FROM {vouchers}
                   WHERE {open} AND {shops} GROUP BY {party}) owed ON owed.party = id
             WHERE {clause} ORDER BY due_cents DESC, id LIMIT {most}"
        ),
        Some(order) => format!(
            "SELECT {fields}, (SELECT COALESCE(SUM({due}), 0) FROM {vouchers}
                               WHERE {party} = found.id AND {open} AND {shops}) AS due_cents
             FROM (SELECT * FROM {table} WHERE {clause} ORDER BY {order} LIMIT {most}) found
             ORDER BY {order}"
        ),
    };
    Ok(db.query(&sql, args, object)?)
}

/// A name must contain every word. Prefer one with a distinguishing
/// number. A phone can match either spelling. Each alternative needs a triple
/// of its own, or we must use the original search alone.
fn indexed(clause: String, words: usize, args: &[String]) -> String {
    let long = |s: &String| s.chars().nth(2).is_some();
    let word = args[..words]
        .iter()
        .position(|s| long(s) && s.bytes().any(|b| b.is_ascii_digit()))
        .or_else(|| args[..words].iter().rposition(long));
    let Some(word) = word else {
        return clause;
    };
    if !args[words..].iter().all(long) {
        return clause;
    }
    let triples = std::iter::once(word + 1)
        .chain(words + 1..=args.len())
        .map(|n| format!("RIGHT(${n}, 3)"))
        .collect::<Vec<_>>()
        .join(", ");
    // Ask for the keys once, independently of the row. This keeps even a common
    // key from making PostgreSQL rebuild the triples for every name in a scan.
    format!("party_triples(search_text || phone) && (SELECT ARRAY[{triples}]) AND ({clause})")
}

pub async fn search(
    State(app): State<App>,
    session: Session,
    Path(kind): Path<String>,
    Query(query): Query<Search>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::parse(&kind)?;
    // Whoever pays suppliers has to find them too.
    if matches!(kind, Kind::Suppliers) && !session.may(kind.debts_right()) {
        session.require(kind.right())?;
    }
    // Goods are owed to a customer, so it needs them for that too.
    if session.phone && !session.may(Right::ReceiveGoods) {
        session.require(Right::AddCustomers)?;
    }
    app.db
        .read(move |db| {
            let page = if query.owing { OWING_PAGE } else { PAGE };
            // Whoever finds a phone of the shop must not get everybody at once.
            let longest = if session.phone { PAGE } else { LONG_PAGE };
            let most = query.limit.unwrap_or(page).clamp(1, longest);
            let phone = normal_phone(&query.q);
            // "Shop 5" is a name. Searching phones for "5" would bury the right customer.
            let (mut clause, mut args) = text::contains_all(&query.q);
            let words = args.len();
            if !phone.is_empty() && !query.q.chars().any(char::is_alphabetic) {
                // Part of a number may look like a whole one, so the typed digits count too.
                let typed = text::latin_digits(&query.q).replace(|c: char| !c.is_ascii_digit(), "");
                let other = (typed != phone).then_some(typed);
                for part in std::iter::once(phone).chain(other) {
                    args.push(part);
                    clause += &format!(" OR STRPOS(phone, ${}) > 0", args.len());
                }
            }
            if query.owing {
                session.require(kind.debts_right())?;
                let shop = session.shop().ok();
                let rows = find_with_debts(db, shop, kind, &clause, None, most, args)?;
                return Ok(Json(Value::Array(rows)));
            }
            let clause = indexed(clause, words, &args);
            // Enter takes the first one, and often only 30 come. So the very name that was typed is
            // on top, and names that begin with it are next.
            args.push(text::search_text([&*query.q]));
            let typed = args.len();
            let order = format!(
                "search_text <> ${typed}, NOT STARTS_WITH(search_text, ${typed}), name, id"
            );
            let rows = match session.may(kind.debts_right()) {
                true => {
                    let shop = session.shop().ok();
                    find_with_debts(db, shop, kind, &clause, Some(&order), most, args)?
                }
                false => find(db, kind, &clause, &order, most, args)?,
            };
            Ok(Json(Value::Array(rows)))
        })
        .await
}

/// A history entry identifies a party even after a rename. No search or debt totals.
pub async fn for_history(
    State(app): State<App>,
    session: Session,
    Path((kind, id)): Path<(String, i64)>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let kind = Kind::parse(&kind)?;
    app.db
        .read(move |db| {
            find(db, kind, "id = $1", "id", 1, [id])?
                .pop()
                .map(Json)
                .ok_or_else(ApiError::not_found)
        })
        .await
}

pub async fn update(
    State(app): State<App>,
    session: Session,
    Path((kind, id)): Path<(String, i64)>,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["name", "phone", "address"])?;
    let input: NewParty = parse(&body)?;
    let kind = Kind::parse(&kind)?;
    let without_phone = input.phone.trim().is_empty();
    let party = match without_phone {
        true => Party::without_phone(&input.name, &input.address)?,
        false => Party::check(&input.name, &input.phone, &input.address)?,
    };
    app.write_as(session, move |db, session| {
        session.require(kind.right())?;
        if !input.allow_duplicate && !without_phone {
            lock::parties(db)?;
            // People who share a phone stay as they are when something else about one changes.
            let kept = db.exists(
                &format!(
                    "SELECT 1 FROM {} WHERE id = $1 AND phone = $2 AND search_text = $3",
                    kind.table()
                ),
                params![id, party.phone, text::search_text([&*party.name])],
            )?;
            if !kept {
                party.check_new(db, kind, id)?;
            }
        }
        let replaced = Replaced::lock(db, kind.table(), id, seen)?;
        // Goods can be owed to somebody whose phone nobody knows. That stays so until somebody
        // enters one, and then it cannot be taken away again.
        let never_had_one = format!(
            "SELECT 1 FROM {} WHERE id = $1 AND phone = ''",
            kind.table()
        );
        if without_phone && !db.exists(&never_had_one, [id])? {
            return Err(ApiError::invalid("phone_required"));
        }
        let other_name = db.exists(
            &format!(
                "SELECT 1 FROM {} WHERE id = $1 AND (name, phone) IS DISTINCT FROM ($2, $3)",
                kind.table()
            ),
            params![id, party.name, party.phone],
        )?;
        db.execute(
            &format!(
                "UPDATE {} SET name = $2, phone = $3, address = $4, search_text = $5 WHERE id = $1",
                kind.table()
            ),
            params![
                id,
                party.name,
                party.phone,
                party.address,
                text::search_text([&*party.name])
            ],
        )?;
        if other_name {
            match kind {
                Kind::Customers => beside::customer_changed(db, id)?,
                Kind::Suppliers => beside::supplier_changed(db, id)?,
            }
        }
        let saved = set_price_level(db, session, kind, id, input.price_level)
            .and_then(|()| input.details.save(db, session, kind, id));
        // A form that sends back an old limit is out of date. It asks for no right.
        match saved {
            Err(error) if error.status == StatusCode::FORBIDDEN => {
                replaced.changes(db)?;
                return Err(error);
            }
            saved => saved?,
        }
        let did = match kind {
            Kind::Customers => Did::new("customer_change").called(Name::Customer(id)),
            Kind::Suppliers => Did::new("supplier_change").called(Name::Supplier(id)),
        };
        replaced.finish(db, session, did)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    Path(kind): Path<String>,
    Json(input): Json<NewParty>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::parse(&kind)?;
    let party = Party::check(&input.name, &input.phone, &input.address)?;
    app.write_as(session, move |db, session| {
        session.require(kind.right())?;
        let id = party.insert(db, kind, input.allow_duplicate)?;
        set_price_level(db, session, kind, id, input.price_level)?;
        input.details.save(db, session, kind, id)?;
        let did = match kind {
            Kind::Customers => Did::new("customer"),
            // Where their money goes, so that the owner sees who wrote it first.
            Kind::Suppliers => {
                let account = input.details.bank_account.clone().flatten();
                Did::new("supplier").with("bank_account", optional(account.as_deref(), 500)?)
            }
        };
        did.of(id).numbered(&party.name).save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_phone_written_differently_matches() {
        for written in [
            "09 123-456-789",
            "+95 9 123 456 789",
            "959123456789",
            "+95 09 123 456 789",
            "9123456789",
            "0095 9 123456789",
            "၀၉၁၂၃၄၅၆၇၈၉",
        ] {
            assert_eq!(normal_phone(written), "09123456789", "{written}");
        }
        assert_eq!(normal_phone("+91 22 2345 678"), "91222345678");
        assert_eq!(normal_phone("+95 1 234567"), normal_phone("01 234567"));
    }
}
