//! Lists of past vouchers, all limited to the caller's shop and history.

use crate::db::{self, Connection, Row, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value, json};
use tokio_postgres::types::Type;

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::old_records;
use crate::old_sales::{self, Before, Side};
use crate::purchases::unit_cost;
use crate::rights::Right;
use crate::sales::checked_date;
use crate::text;

/// Rows in one answer of a list.
const PAGE: usize = 100;
/// For a report on paper, which needs all of them. Longer answers would take a slow line, and
/// the memory of a small server, for too long at once.
const LONG_PAGE: usize = 1000;

#[derive(Deserialize)]
pub struct Filter {
    pub shop_id: Option<i64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub before_id: Option<i64>,
    /// Also what the shops did with the program they used before, in one list by date.
    #[serde(default)]
    pub with_old: bool,
    /// `before_id` is of such an old one.
    #[serde(default)]
    pub before_old: bool,
    /// How many at once. See `most`.
    pub limit: Option<i64>,
    q: Option<String>,
    #[serde(default)]
    pub unpaid: bool,
    customer_id: Option<i64>,
    supplier_id: Option<i64>,
}

/// The condition that a kind of voucher was made with `$6`, a customer or a supplier.
#[derive(Clone, Copy)]
pub enum With<'a> {
    Customer(&'a str),
    Supplier(&'a str),
    Nobody,
}

impl Filter {
    /// A condition that one of `fields` contains what was typed, which is `$5`, or that `total`
    /// is that amount, and that `owed` holds if only unpaid vouchers were asked for. If one
    /// customer or supplier was asked for, that is `$6`.
    pub fn condition(
        &self,
        fields: &[&str],
        total: Option<&str>,
        owed: Option<&str>,
        with: With,
    ) -> ApiResult<String> {
        let mut found: Vec<String> = fields
            .iter()
            .map(|field| format!("STRPOS(LOWER(REPLACE({field}, ' ', '')), $5) > 0"))
            .collect();
        found.extend(
            total.map(|total| format!("({total} % 100 = 0 AND ({total} / 100)::TEXT = $5)")),
        );
        let owed = match (self.unpaid, owed) {
            (false, _) => "true",
            (true, Some(owed)) => owed,
            (true, None) => return Err(ApiError::invalid("invalid_unpaid")),
        };
        let party = match (self.customer_id, self.supplier_id, with) {
            (None, None, _) => "$6::BIGINT IS NULL".to_owned(),
            (Some(_), None, With::Customer(is)) | (None, Some(_), With::Supplier(is)) => {
                format!("({is})")
            }
            // To leave it out would show everybody's.
            _ => return Err(ApiError::invalid("invalid_party")),
        };
        Ok(format!(
            "($5 = '' OR {}) AND {owed} AND {party}",
            found.join(" OR ")
        ))
    }

    /// The customer or the supplier that was asked for.
    pub fn party(&self) -> Option<i64> {
        self.customer_id.or(self.supplier_id)
    }

    /// The customer that was asked for, where nothing has a supplier.
    pub fn customer(&self) -> ApiResult<Option<i64>> {
        match self.supplier_id {
            Some(_) => Err(ApiError::invalid("invalid_party")),
            None => Ok(self.customer_id),
        }
    }

    /// How many vouchers one answer holds. A report of a whole month asks for long ones, because
    /// each trip counts on a slow line.
    pub fn most(&self) -> usize {
        most(self.limit)
    }

    /// Whether this looks for words or for one customer or supplier in more than a month, which
    /// can read every voucher of that time.
    pub fn takes_long(&self) -> bool {
        let from = self.from.as_deref();
        let picks = !self.typed().is_empty() || self.party().is_some();
        picks && from.is_some_and(|from| *from < *clock::window_start(31))
    }

    /// What was typed, without spaces, as in `text::search_text`.
    pub fn typed(&self) -> String {
        text::words(self.q.as_deref().unwrap_or_default()).concat()
    }

    /// Only shop, dates, cursor and page size are needed. The caller must
    /// still apply the session's history limit and voucher access rules.
    pub fn unfiltered(&self) -> bool {
        !self.with_old && !self.unpaid && self.party().is_none() && self.typed().is_empty()
    }
}

/// `table`, `select` and the voucher alias come only from the list definitions.
/// The cursor applies to each shop before the global limit, including when
/// yesterday's last voucher has a larger id than today's.
pub fn across_shops_sql(table: &str, select: &str, alias: &str, most: usize) -> String {
    format!(
        "SELECT details.*, page.shop, page.shop_id
         FROM (SELECT v.id, v.business_date, h.name AS shop, h.id AS shop_id
               FROM shops h CROSS JOIN LATERAL (
                   SELECT id, business_date FROM {table}
                   WHERE shop_id = h.id AND business_date >= $1
                     AND (business_date, id) < ($2, $3)
                   ORDER BY business_date DESC, id DESC LIMIT {most}) v
               ORDER BY v.business_date DESC, v.id DESC LIMIT {most}) page
         CROSS JOIN LATERAL ({select} WHERE {alias}.id = page.id) details
         ORDER BY page.business_date DESC, page.id DESC"
    )
}

/// Which vouchers of customers are looked for.
#[derive(Clone, Copy, PartialEq)]
pub enum Money {
    Owed,
    In,
}

/// The vouchers that what was typed can be found in, so that a search over years does not read
/// every voucher of those years. `None` if it has to: the words could be part of a number or an
/// amount, or so many vouchers have them that the newest hundred are soon found.
///
/// There can be too many, never too few. Whoever asks still looks for the words in each, and
/// still has to choose the shop, the days and whose vouchers they are.
pub fn among(
    db: &Connection,
    money: Money,
    filter: &Filter,
    from: &str,
) -> ApiResult<Option<Vec<i64>>> {
    const PEOPLE: usize = 500;
    const VOUCHERS: usize = 5000;
    let typed = filter.typed();
    if typed.is_empty() || !filter.takes_long() || numbered(db, money, &typed)? {
        return Ok(None);
    }
    let people: Vec<i64> = db.query(
        &format!(
            "SELECT id FROM customers
             WHERE STRPOS(LOWER(REPLACE(search_text, ' ', '')), $1) > 0
                OR STRPOS(LOWER(REPLACE(phone, ' ', '')), $1) > 0
             LIMIT {PEOPLE} + 1"
        ),
        [&typed],
        |row| row.get(0),
    )?;
    if people.len() > PEOPLE {
        return Ok(None);
    }
    // OFFSET keeps PostgreSQL from reading all sales, because it expects many more people.
    let found = match money {
        Money::Owed => {
            "SELECT s.id FROM UNNEST($1::BIGINT[]) p(id) CROSS JOIN LATERAL (
                 SELECT id FROM sales WHERE customer_id = p.id AND business_date >= $2
                     AND ($3::BIGINT IS NULL OR shop_id = $3) OFFSET 0) s
             UNION
             SELECT id FROM sales WHERE remark IS NOT NULL AND business_date >= $2
                 AND ($3::BIGINT IS NULL OR shop_id = $3)
                 AND STRPOS(LOWER(REPLACE(remark, ' ', '')), $4) > 0
             UNION
             SELECT id FROM sales WHERE old_debt AND STRPOS(LOWER(REPLACE(number, ' ', '')), $4) > 0
             UNION
             SELECT sale_id FROM offline_sales
             WHERE STRPOS(LOWER(REPLACE(number, ' ', '')), $4) > 0"
        }
        // It can be paid long after the sale, so the day of the sale says nothing.
        Money::In => {
            "SELECT r.id FROM UNNEST($1::BIGINT[]) p(id) CROSS JOIN LATERAL (
                 SELECT id FROM receipts WHERE customer_id = p.id AND business_date >= $2
                     AND ($3::BIGINT IS NULL OR shop_id = $3) OFFSET 0) r
             UNION
             SELECT r.id FROM UNNEST($1::BIGINT[]) p(id) CROSS JOIN LATERAL (
                 SELECT v.id FROM sales s JOIN receipts v ON v.sale_id = s.id
                 WHERE s.customer_id = p.id AND v.business_date >= $2
                     AND ($3::BIGINT IS NULL OR v.shop_id = $3) OFFSET 0) r
             UNION
             SELECT p.receipt_id FROM sales s CROSS JOIN LATERAL (
                 SELECT receipt_id FROM receipt_parts WHERE sale_id = s.id OFFSET 0) p
             WHERE s.old_debt AND STRPOS(LOWER(REPLACE(s.number, ' ', '')), $4) > 0"
        }
    };
    let found: Vec<i64> = db.query(
        &format!("SELECT id FROM ({found}) found(id) LIMIT {VOUCHERS} + 1"),
        params![people, from, filter.shop_id, typed],
        |row| row.get(0),
    )?;
    Ok((found.len() <= VOUCHERS).then_some(found))
}

/// Whether what was typed could be part of a number that this system gave a voucher, or of an
/// amount. Debts from before have other numbers, see `old_debts`.
///
/// A number is made of the shop's code, a letter for its kind and a counter with six digits or
/// more. So a word with another letter is in none, and a phone number only once the counter
/// gets that long.
fn numbered(db: &Connection, money: Money, typed: &str) -> ApiResult<bool> {
    const LONG: usize = 9;
    // The numbers of several sales that were paid at once are joined with it.
    if money == Money::In && typed.contains('/') {
        return Ok(true);
    }
    if typed.bytes().all(|byte| byte.is_ascii_digit()) {
        // An amount never starts with a zero.
        let amount = money == Money::Owed && !typed.starts_with('0');
        if amount || typed.len() < LONG {
            return Ok(true);
        }
        let sql = "SELECT EXISTS (SELECT 1 FROM counters WHERE LENGTH(last::TEXT) >= LENGTH($1))
                       OR EXISTS (SELECT 1 FROM shops WHERE STRPOS(code, $1) > 0)";
        return Ok(db.query_one(sql, [typed], |row| row.get(0))?);
    }
    let codes: Option<String> =
        db.query_one("SELECT LOWER(STRING_AGG(code, '')) FROM shops", (), |row| {
            row.get(0)
        })?;
    let used = |letter| {
        "0123456789-rs".contains(letter) || codes.as_ref().is_some_and(|all| all.contains(letter))
    };
    Ok(typed.chars().all(used))
}

/// One kind of voucher and how to list it.
pub struct Kind {
    table: &'static str,
    /// Its vouchers are `v`.
    select: &'static str,
    /// Where a search looks.
    searched: &'static [&'static str],
    /// The amount that a search can also name.
    total: Option<&'static str>,
    /// The condition that something is still owed.
    owed: Option<&'static str>,
    with: With<'static>,
    shows_costs: bool,
    old: Option<Older>,
}

/// Where those from before are.
#[derive(Clone, Copy)]
enum Older {
    /// And whether they are among the returns there.
    Vouchers(Side, bool),
    Expenses,
}

const RETURNS: Kind = Kind {
    table: "sale_returns",
    select: "SELECT v.id, v.number, v.business_date AS date, v.created_at, v.sale_id,
        s.number AS sale_number, v.customer_id,
        c.name AS customer, v.total_cents, v.refund_cents, v.ahead_cents,
        m.name AS refund_method, u.username AS entered_by
    FROM sale_returns v JOIN users u ON u.id = v.user_id
        JOIN payment_methods m ON m.id = v.refund_method_id LEFT JOIN sales s ON s.id = v.sale_id
        LEFT JOIN customers c ON c.id = v.customer_id",
    searched: &["v.number", "s.number", "c.search_text", "c.phone"],
    total: None,
    owed: None,
    with: With::Customer("v.customer_id = $6"),
    shows_costs: false,
    old: Some(Older::Vouchers(Side::Sales, true)),
};

const RECEIPTS: Kind = Kind {
    table: "receipts",
    select: "SELECT v.id, v.number, v.business_date AS date, v.sale_id,
        s.number AS sale_number, c.id AS customer_id, c.name AS customer, v.amount_cents,
        v.ahead_cents,
        m.name AS method, v.method_id, v.revision, v.voided, u.username AS entered_by,
        (SELECT COALESCE(JSON_AGG(JSON_BUILD_OBJECT('sale_id', o.id, 'number', o.number,
                    'amount_cents', p.amount_cents) ORDER BY o.business_date, o.id), '[]')
         FROM receipt_parts p JOIN sales o ON o.id = p.sale_id WHERE p.receipt_id = v.id) AS sales
    FROM receipts v JOIN users u ON u.id = v.user_id JOIN payment_methods m ON m.id = v.method_id
        LEFT JOIN sales s ON s.id = v.sale_id
        LEFT JOIN customers c ON c.id = COALESCE(v.customer_id, s.customer_id)",
    searched: &[
        "v.number",
        "s.number",
        "c.search_text",
        "c.phone",
        "CASE WHEN v.sale_id IS NULL THEN
             (SELECT STRING_AGG(o.number, '/') FROM receipt_shares p JOIN sales o ON o.id = p.sale_id
              WHERE p.receipt_id = v.id) END",
    ],
    total: None,
    owed: None,
    with: With::Customer("c.id = $6"),
    shows_costs: false,
    old: None,
};

pub const PURCHASES: Kind = Kind {
    table: "purchases",
    select: "SELECT v.id, v.number, v.business_date AS date, v.created_at, v.supplier_id,
        p.name AS supplier, p.phone AS supplier_phone, v.goods_cents + v.discount_cents AS subtotal_cents,
        v.discount_cents, v.goods_cents, v.freight_cents,
        m.name AS freight_method, v.paid_cents, v.credited_cents,
        CASE WHEN v.voided THEN 0 ELSE v.goods_cents - v.paid_cents - v.credited_cents END AS due_cents,
        v.voided, v.old_debt, v.remark, u.username AS entered_by
    FROM purchases v JOIN suppliers p ON p.id = v.supplier_id JOIN users u ON u.id = v.user_id
        JOIN payment_methods m ON m.id = v.freight_method_id",
    searched: &["v.number", "p.search_text", "p.phone", "v.remark"],
    total: Some("v.goods_cents"),
    owed: Some("NOT v.voided AND v.paid_cents + v.credited_cents < v.goods_cents"),
    with: With::Supplier("v.supplier_id = $6"),
    shows_costs: true,
    old: Some(Older::Vouchers(Side::Purchases, false)),
};

/// Goods that went back to suppliers.
pub const PURCHASE_RETURNS: Kind = Kind {
    table: "purchase_returns",
    select: "SELECT v.id, v.number, v.business_date AS date, v.created_at, v.supplier_id,
        p.name AS supplier, p.phone AS supplier_phone, v.purchase_id, b.number AS purchase_number,
        v.total_cents, v.received_cents, v.credited_cents,
        CASE WHEN v.voided THEN 0 ELSE v.total_cents - v.received_cents - v.credited_cents END AS open_cents,
        v.voided, v.remark, u.username AS entered_by
    FROM purchase_returns v JOIN suppliers p ON p.id = v.supplier_id JOIN users u ON u.id = v.user_id
        LEFT JOIN purchases b ON b.id = v.purchase_id",
    searched: &["v.number", "b.number", "p.search_text", "p.phone", "v.remark"],
    total: Some("v.total_cents"),
    owed: Some("NOT v.voided AND v.received_cents + v.credited_cents < v.total_cents"),
    with: With::Supplier("v.supplier_id = $6"),
    shows_costs: true,
    old: Some(Older::Vouchers(Side::Purchases, true)),
};

const SUPPLIER_PAYMENTS: Kind = Kind {
    table: "supplier_payments",
    select: "SELECT v.id, v.number, v.business_date AS date, v.purchase_id,
        b.number AS purchase_number, b.supplier_id, p.name AS supplier, v.amount_cents, m.name AS method, v.voided,
        u.username AS entered_by
    FROM supplier_payments v JOIN users u ON u.id = v.user_id JOIN payment_methods m ON m.id = v.method_id
        JOIN purchases b ON b.id = v.purchase_id JOIN suppliers p ON p.id = b.supplier_id",
    searched: &["v.number", "b.number", "p.search_text", "p.phone"],
    total: None,
    owed: None,
    with: With::Supplier("b.supplier_id = $6"),
    shows_costs: true,
    old: None,
};

const EXPENSES: Kind = Kind {
    table: "expenses",
    select: "SELECT v.id, v.number, v.business_date AS date, v.category, v.note,
        v.amount_cents, m.name AS method, v.late::JSON AS late, v.voided, u.username AS entered_by
    FROM expenses v JOIN users u ON u.id = v.user_id JOIN payment_methods m ON m.id = v.method_id",
    searched: &["v.number", "v.category", "v.note"],
    total: None,
    owed: None,
    with: With::Nobody,
    shows_costs: false,
    old: Some(Older::Expenses),
};

/// Turns a row into JSON using its column names.
pub fn object(row: &Row) -> db::Result<Value> {
    let mut fields = Map::new();
    for (index, (name, ty)) in row.columns().enumerate() {
        let value = match *ty {
            Type::BOOL => Value::from(row.get::<Option<bool>>(index)?),
            Type::JSON => row.get::<Option<Value>>(index)?.unwrap_or(Value::Null),
            Type::INT4 | Type::INT8 | Type::NUMERIC => Value::from(row.get::<Option<i64>>(index)?),
            _ => Value::from(row.get::<Option<String>>(index)?),
        };
        fields.insert(name.to_owned(), value);
    }
    Ok(Value::Object(fields))
}

/// Whose vouchers this person is limited to. Other people's purchases also show costs.
pub fn only_own(session: &Session, kind: &Kind) -> Option<i64> {
    let everyones =
        session.may(Right::SeeAllVouchers) && (!kind.shows_costs || session.may(Right::SeeCosts));
    session.only_own(everyones)
}

/// Where a list of vouchers starts: at the newest one of the last day, or after the voucher
/// `before`. A shop's vouchers are read by day and number, newest first, straight from an
/// index, so the first hundred cost the same after ten years as on the first day.
pub fn start(
    db: &Connection,
    table: &str,
    to: String,
    before: Option<i64>,
) -> ApiResult<(String, i64)> {
    let Some(before) = before else {
        return Ok((to, i64::MAX));
    };
    let day: Option<String> = db.query_opt(
        &format!("SELECT business_date FROM {table} WHERE id = $1"),
        [before],
        |row| row.get(0),
    )?;
    Ok(match day {
        Some(day) if day <= to => (day, before),
        _ => (to, before),
    })
}

/// Where a list goes on that holds the vouchers of this system and those from before. On one day
/// the old ones come last.
pub struct Mixed {
    pub day: String,
    /// The first id that is not shown any more, among the new and among the old ones.
    pub new: i64,
    pub old: i64,
}

impl Mixed {
    pub fn start(
        db: &Connection,
        new: &str,
        older: Option<&'static str>,
        to: String,
        before: Option<i64>,
        before_old: bool,
    ) -> ApiResult<Self> {
        let old = older.filter(|_| before_old && before.is_some());
        let Some(old) = old else {
            let (day, new) = start(db, new, to, before)?;
            let old = i64::MAX;
            return Ok(Self { day, new, old });
        };
        still_there(db, old, before)?;
        let (day, old) = start(db, old, to, before)?;
        let new = 0;
        Ok(Self { day, new, old })
    }
}

/// A file that came again gave its old vouchers new ids, and nobody knows any more where the last
/// page ended.
pub fn still_there(db: &Connection, table: &str, before: Option<i64>) -> ApiResult<()> {
    let Some(before) = before else {
        return Ok(());
    };
    let sql = format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = $1)");
    if db.query_one(&sql, [before], |row| row.get(0))? {
        return Ok(());
    }
    Err(ApiError::conflict("changed_since"))
}

/// The shops of a list, with their names. See `Session::shop_or_all`.
pub fn shops(
    db: &Connection,
    session: &Session,
    named: Option<i64>,
) -> ApiResult<Vec<(i64, String)>> {
    Ok(db.query(
        "SELECT id, name FROM shops WHERE $1::BIGINT IS NULL OR id = $1 ORDER BY id",
        [session.shop_or_all(named)?],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Rows in one answer of a list, for whoever sent this limit.
pub fn most(limit: Option<i64>) -> usize {
    limit.map_or(PAGE, |limit| {
        usize::try_from(limit).unwrap_or(1).clamp(1, LONG_PAGE)
    })
}

/// The newest vouchers of these shops, at most this many. `read` gives those of one shop,
/// because the index of every kind starts with the shop. Those from before come last on their day.
pub fn newest(
    shops: Vec<(i64, String)>,
    most: usize,
    mut read: impl FnMut(i64) -> ApiResult<Vec<Value>>,
) -> ApiResult<Json<Value>> {
    let mut rows = Vec::new();
    for (shop, name) in shops {
        for mut row in read(shop)? {
            row["shop_id"] = json!(shop);
            row["shop"] = json!(name);
            rows.push(row);
        }
    }
    Ok(Json(Value::Array(by_day(rows, most))))
}

/// The newest of these, at most this many. Those from before come last on their day.
pub fn by_day(mut rows: Vec<Value>, most: usize) -> Vec<Value> {
    fn place(row: &Value) -> (Option<&str>, bool, Option<i64>) {
        (
            row["date"].as_str(),
            row["old_program"] != true,
            row["id"].as_i64(),
        )
    }
    // Usually one shop, already in order. Compare dates without copying them.
    rows.sort_by(|a, b| place(b).cmp(&place(a)));
    rows.truncate(most);
    rows
}

pub async fn list(
    app: App,
    session: Session,
    filter: Filter,
    kind: &'static Kind,
) -> ApiResult<Json<Value>> {
    let todays = session.phone && kind.table == EXPENSES.table;
    if todays {
        session.require(Right::EnterExpenses)?;
    }
    app.db
        .read_or_list(filter.takes_long(), move |db| {
            let across = session.shop_or_all(filter.shop_id)?.is_none() && filter.unfiltered() && !todays && only_own(&session, kind).is_none();
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?;
            let to = checked_date(filter.to.as_deref(), today)?;
            let (mut older, mut spent) = (None, false);
            match kind.old {
                Some(Older::Vouchers(side, returns)) => older = Before::beside(side, returns, &session, &filter),
                Some(Older::Expenses) => spent = filter.with_old && old_records::sees_expenses(&session),
                None => {}
            }
            let table = older.map(Before::table).or(spent.then_some("old_records"));
            let mixed = Mixed::start(db, kind.table, table, to.clone(), filter.before_id, filter.before_old)?;
            if across {
                let sql = across_shops_sql(kind.table, kind.select, "v", filter.most());
                let rows = db.ask(&sql, params![from, mixed.day, mixed.new], object)?.all()?;
                return Ok(Json(Value::Array(rows)));
            }
            let shops = shops(db, &session, filter.shop_id)?;
            let once = Before::not_shown(older);
            let select = kind.select;
            let asked = filter.condition(kind.searched, kind.total, kind.owed, kind.with)?;
            let most = filter.most();
            let among = match kind.table {
                "receipts" => among(db, Money::In, &filter, &from)?,
                _ => None,
            };
            let only = among.as_ref().map_or("", |_| "AND v.id = ANY($9)");
            let sql = format!(
                "{select} WHERE v.shop_id = $1 AND v.business_date >= $2 AND {once} {only}
                   AND (v.business_date, v.id) < ($3, $4) AND ($7::BIGINT IS NULL OR v.user_id = $7) AND {asked}
                 ORDER BY v.business_date DESC, v.id DESC LIMIT {most}"
            );
            newest(shops, most, |shop| {
                let mut from = from.clone().max(session.earliest_visible(db, shop)?);
                let mut own = only_own(&session, kind);
                if todays {
                    // Several people use the shop's phones, and see what the shop spent today.
                    from = from.max(clock::text(clock::today()));
                    own = None;
                }
                let (typed, party) = (filter.typed(), filter.party());
                let mut rows = match &among {
                    Some(ids) => db.query(&sql, params![shop, from, mixed.day, mixed.new, typed, party, own, to, ids], object)?,
                    None => db.query(&sql, params![shop, from, mixed.day, mixed.new, typed, party, own, to], object)?,
                };
                if let Some(older) = older {
                    rows.extend(older.list(db, shop, &from, &mixed, &filter)?);
                }
                if spent {
                    rows.extend(old_records::expenses(db, shop, &from, &mixed, &filter)?);
                }
                Ok(rows)
            })
        })
        .await
}

pub async fn returns(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, &RETURNS).await
}

pub async fn receipts(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, &RECEIPTS).await
}

pub async fn purchases(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, &PURCHASES).await
}

pub async fn supplier_payments(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, &SUPPLIER_PAYMENTS).await
}

pub async fn expenses(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, &EXPENSES).await
}

/// One voucher the caller may see, or "not found" for anything else.
pub fn visible(db: &Connection, session: &Session, kind: &Kind, id: i64) -> ApiResult<Value> {
    let shop: i64 = db
        .query_opt(
            &format!("SELECT shop_id FROM {} WHERE id = $1", kind.table),
            [id],
            |row| row.get(0),
        )?
        .ok_or_else(ApiError::not_found)?;
    session
        .readable_shop(Some(shop))
        .map_err(|_| ApiError::not_found())?;
    db.query_opt(
        &format!(
            "{} WHERE v.id = $1 AND v.business_date >= $2
           AND ($3::BIGINT IS NULL OR v.user_id = $3)",
            kind.select
        ),
        params![
            id,
            session.earliest_visible(db, shop)?,
            only_own(session, kind)
        ],
        object,
    )?
    .ok_or_else(ApiError::not_found)
}

pub fn lines(db: &Connection, sql: &str, id: i64) -> ApiResult<Value> {
    let rows: Vec<Value> = db.query(sql, [id], object)?;
    Ok(Value::Array(rows))
}

/// Write each item while its database row is still available. Only the encoded
/// response survives the read, and no connection waits for the network client.
pub(crate) struct Items(Vec<u8>);

/// A complete JSON voucher. POST with show=true embeds it in another JSON value.
pub(crate) struct Voucher(Vec<u8>);

impl IntoResponse for Voucher {
    fn into_response(self) -> Response {
        ([(CONTENT_TYPE, "application/json")], self.0).into_response()
    }
}

impl Voucher {
    pub fn nested(self) -> ApiResult<Json<Value>> {
        serde_json::from_slice(&self.0)
            .map(Json)
            .map_err(ApiError::internal)
    }
}

impl Items {
    pub fn read(db: &Connection, sql: &str, id: i64) -> ApiResult<Self> {
        Self::encode(db, sql, id, false)
    }

    fn encode(db: &Connection, sql: &str, id: i64, purchase: bool) -> ApiResult<Self> {
        let mut bytes = Vec::from(&br#"{"lines":["#[..]);
        db.stream(sql, [id], |row| {
            if bytes.last() != Some(&b'[') {
                bytes.push(b',');
            }
            let mut serializer = serde_json::Serializer::new(&mut bytes);
            let mut fields = serializer.serialize_map(None).map_err(ApiError::internal)?;
            // Purchases start with four private inputs to the landed cost.
            let skip = if purchase {
                let units: i64 = row.get(0)?;
                let pack = row.get::<Option<i64>>(1)?.is_some();
                let pieces = row.get(2)?;
                let landed = row.get(3)?;
                let cost = |n| unit_cost(landed, pieces, n);
                fields
                    .serialize_entry("landed_unit_cost_cents", &cost(units))
                    .map_err(ApiError::internal)?;
                fields
                    .serialize_entry("base_unit_cost_cents", &pack.then(|| cost(1)))
                    .map_err(ApiError::internal)?;
                4
            } else {
                0
            };
            for (index, (name, ty)) in row.columns().enumerate().skip(skip) {
                match *ty {
                    Type::BOOL => fields.serialize_entry(name, &row.get::<Option<bool>>(index)?),
                    Type::INT4 | Type::INT8 | Type::NUMERIC => {
                        fields.serialize_entry(name, &row.get::<Option<i64>>(index)?)
                    }
                    _ => fields.serialize_entry(name, &row.optional_text(index)?),
                }
                .map_err(ApiError::internal)?;
            }
            fields.end().map_err(ApiError::internal)
        })?;
        bytes.push(b']');
        Ok(Self(bytes))
    }

    pub fn finish(mut self, header: Value) -> ApiResult<Voucher> {
        let Value::Object(fields) = header else {
            return Err(ApiError::internal("expected a voucher header"));
        };
        for (key, value) in fields {
            self.0.push(b',');
            serde_json::to_writer(&mut self.0, &key).map_err(ApiError::internal)?;
            self.0.push(b':');
            serde_json::to_writer(&mut self.0, &value).map_err(ApiError::internal)?;
        }
        self.0.push(b'}');
        Ok(Voucher(self.0))
    }
}

pub async fn show_purchase(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Voucher> {
    app.db
        .read(move |db| {
            let mut voucher = visible(db, &session, &PURCHASES, id)?;
            // Paid and free goods of one product came in together, at one cost.
            let items = Items::encode(
                db,
                "SELECT l.units, l.stock_product_id,
                        SUM(l.stock_qty * l.units) OVER same AS pieces,
                        SUM(l.amount_cents + l.freight_cents) OVER same AS landed,
                        l.id, l.product_id, p.code, p.name, p.product_group AS \"group\", p.subgroup,
                        p.purchase_unit, p.sale_unit, l.purchase_qty AS qty, l.stock_qty,
                        l.unit_price_cents, l.foc, l.discount_cents, l.voucher_discount_cents,
                        l.amount_cents + l.voucher_discount_cents AS amount_cents, l.freight_cents,
                        l.freight_cents / l.stock_qty AS unit_freight_cents,
                        l.returned_stock_qty, l.amount_cents - l.returned_cents AS returnable_cents
                 FROM purchase_lines l JOIN products p ON p.id = l.product_id
                 WHERE l.purchase_id = $1
                 WINDOW same AS (PARTITION BY COALESCE(l.stock_product_id, l.product_id))
                 ORDER BY l.id",
                id,
                true,
            )?;
            voucher["payments"] = lines(
                db,
                "SELECT v.id, v.number, v.business_date AS date, v.method_id, m.name AS method,
                        v.amount_cents
                 FROM supplier_payments v JOIN payment_methods m ON m.id = v.method_id
                 WHERE v.purchase_id = $1 AND NOT v.voided ORDER BY v.id",
                id,
            )?;
            // Its own goods that went back, and others that made it cheaper.
            voucher["returns"] = lines(
                db,
                "SELECT v.id, v.number, v.business_date AS date,
                        CASE WHEN v.purchase_id = $1 THEN v.total_cents ELSE 0 END AS total_cents,
                        COALESCE(c.amount_cents, 0) AS credited_cents
                 FROM purchase_returns v
                 LEFT JOIN supplier_credits c ON c.return_id = v.id AND c.purchase_id = $1
                 WHERE NOT v.voided AND (v.purchase_id = $1 OR v.id IN
                     (SELECT return_id FROM supplier_credits WHERE purchase_id = $1)) ORDER BY v.id",
                id,
            )?;
            items.finish(voucher)
        })
        .await
}

/// Where to look for the latest vouchers of a product: in the caller's shop, or in all of them.
#[derive(Deserialize)]
pub struct Shops {
    #[serde(default)]
    all_shops: bool,
    /// Those from before stand among the others.
    #[serde(default)]
    pub with_old: bool,
}

/// The caller's shop, or `None` for all, the first day they may see, and the name of the shop
/// as one more column of voucher `v` where that is not clear.
pub struct Scope {
    pub shop: Option<i64>,
    pub earliest: String,
    pub shop_name: &'static str,
}

impl Shops {
    pub fn scope(&self, db: &Connection, session: &Session) -> ApiResult<Scope> {
        if self.all_shops {
            session.require_owner()?;
            return Ok(Scope {
                shop: None,
                earliest: clock::FIRST_DAY.into(),
                shop_name: ", (SELECT name FROM shops WHERE id = v.shop_id) AS shop",
            });
        }
        let shop = session.shop()?;
        Ok(Scope {
            shop: Some(shop),
            earliest: session.earliest_visible(db, shop)?,
            shop_name: "",
        })
    }
}

/// The latest sales or purchases of one product, at most this many.
pub const RECENT: usize = 30;

/// How many of the last entered are looked at for them. What was sold while the line was down
/// comes late, with its own day. Where old ones stand among them, they go by day.
pub const fn entered(with_old: bool) -> usize {
    if with_old { 10 * RECENT } else { RECENT }
}

/// What the shop paid for one product before, the newest first. Shows the purchases that the
/// caller also finds in the list.
pub async fn recent_purchases(
    State(app): State<App>,
    session: Session,
    Path(product): Path<i64>,
    Query(shops): Query<Shops>,
) -> ApiResult<Json<Value>> {
    session.require(Right::Purchase)?;
    app.db
        .read_or_list(shops.with_old, move |db| {
            let scope = shops.scope(db, &session)?;
            let (shop_name, most) = (scope.shop_name, entered(shops.with_old));
            let mut rows: Vec<Value> = db.query(
                &format!("SELECT v.id AS purchase_id, v.number, v.business_date AS date, s.name AS supplier,
                        l.purchase_qty AS qty, p.purchase_unit AS unit, l.stock_qty, p.sale_unit,
                        l.unit_price_cents, l.foc, l.units, same.pieces, same.landed{shop_name}
                 FROM purchase_lines l JOIN purchases v ON v.id = l.purchase_id
                 JOIN suppliers s ON s.id = v.supplier_id JOIN products p ON p.id = l.product_id
                 CROSS JOIN LATERAL (
                     SELECT SUM(o.stock_qty * o.units) AS pieces,
                            SUM(o.amount_cents + o.freight_cents) AS landed
                     FROM purchase_lines o WHERE o.purchase_id = l.purchase_id
                       AND COALESCE(o.stock_product_id, o.product_id)
                           = COALESCE(l.stock_product_id, l.product_id)) same
                 WHERE l.product_id = $1 AND ($2::BIGINT IS NULL OR v.shop_id = $2)
                   AND NOT v.voided
                   AND v.business_date >= $3 AND ($4::BIGINT IS NULL OR v.user_id = $4)
                 ORDER BY l.id DESC LIMIT {most}"),
                params![
                    product,
                    scope.shop,
                    scope.earliest,
                    only_own(&session, &PURCHASES)
                ],
                object,
            )?;
            for row in &mut rows {
                let Some(fields) = row.as_object_mut() else {
                    continue;
                };
                let mut take = |name: &str| fields.remove(name).and_then(|value| value.as_i64());
                let parts = (take("units"), take("pieces"), take("landed"));
                if let (Some(units), Some(pieces), Some(landed)) = parts {
                    row["landed_unit_cost_cents"] = json!(unit_cost(landed, pieces, units));
                }
            }
            if shops.with_old {
                if Side::Purchases.check(&session).is_ok() {
                    rows.extend(old_sales::recent_purchases(db, product, &scope)?);
                }
                rows = by_day(rows, RECENT);
            }
            Ok(Json(Value::Array(rows)))
        })
        .await
}

pub async fn show_return(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Voucher> {
    app.db
        .read(move |db| {
            let mut voucher = visible(db, &session, &RETURNS, id)?;
            let items = Items::read(
                db,
                "SELECT l.id, l.sale_line_id, l.product_id, p.code, p.name, p.sale_unit AS unit, l.qty, l.amount_cents,
                        l.broken
                 FROM sale_return_lines l JOIN products p ON p.id = l.product_id
                 WHERE l.return_id = $1 ORDER BY l.id",
                id,
            )?;
            if session.may(Right::CollectDebts) {
                voucher["credits"] = lines(
                    db,
                    "SELECT s.id AS sale_id, s.number, s.business_date AS date, c.amount_cents
                     FROM sale_credits c JOIN sales s ON s.id = c.sale_id
                     WHERE c.return_id = $1 ORDER BY s.business_date, s.id",
                    id,
                )?;
            }
            items.finish(voucher)
        })
        .await
}
