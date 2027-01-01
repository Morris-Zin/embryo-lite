//! Who did what and when, for the owner. Every request that changes something leaves one line
//! here, saved together with the change, so neither is there without the other.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use time::Duration;

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, Param, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;

/// The words for what somebody can do. An app shows its own text for each of them.
pub const KINDS: &[&str] = &[
    // Selling.
    "sale",
    "return",
    "correction_asked",
    "correction_done",
    "correction_refused",
    "correction_withdrawn",
    "receipt",
    "payback",
    "old_ahead",
    "old_debt",
    "old_debt_change",
    "sale_step",
    "sale_step_back",
    "parked",
    "parked_change",
    "parked_delete",
    "offline_linked",
    "offline_seen",
    "missing_seen",
    // Buying.
    "purchase",
    "purchase_correction",
    "supplier_payment",
    "old_supplier_debt",
    "old_supplier_debt_change",
    "purchase_return",
    "supplier_refund",
    "arrival",
    "arrival_entered",
    "arrival_cancel",
    // Goods.
    "stock_correction",
    "stock_check",
    "stock_check_answer",
    "broken",
    "transfer",
    "transfer_count",
    "transfer_correction",
    "transfer_settlement",
    "owed",
    "owed_change",
    "owed_delivered",
    "owed_cancel",
    // Orders.
    "order",
    "order_change",
    "order_start",
    "order_finish",
    "order_back",
    "order_cancel",
    "order_collected",
    "order_settled",
    "customer_group",
    "customer_group_change",
    "customer_group_members",
    "new_book",
    "new_book_change",
    "new_book_close",
    "new_book_customers",
    "new_book_told",
    "new_book_answer",
    "new_book_orders",
    "delivery",
    "delivery_done",
    "delivery_cancel",
    // Money.
    "void",
    "expense",
    "cash_move",
    "cash_count",
    "cash_accept",
    "payment_method",
    "payment_method_change",
    "payment_group",
    "noted_payment",
    "noted_payment_void",
    "bank_account",
    "bank_account_change",
    "bank_statement",
    "bank_statement_undo",
    "bank_find",
    "bank_match",
    "bank_match_undo",
    // Products and prices.
    "product",
    "product_change",
    "product_link",
    "product_group",
    "product_group_change",
    "product_group_delete",
    "product_subgroup",
    "product_subgroup_change",
    "product_subgroup_delete",
    "price_change",
    "price_copy",
    "seller",
    "short_name",
    "short_name_change",
    // The people the shops deal with, and those who work there.
    "customer",
    "customer_change",
    "supplier",
    "supplier_change",
    "person",
    "person_change",
    "badge",
    "working_hours",
    "attendance",
    "attendance_answer",
    "attendance_correction",
    "absences",
    "late_entry",
    "late_entry_answer",
    "late_scan",
    "late_scan_answer",
    // Photos.
    "photo",
    "photo_remove",
    "photo_first",
    // Accounts and shops.
    "sign_in",
    "sign_out",
    "switch_shop",
    "password",
    "account",
    "account_change",
    "shop",
    "shop_change",
    "offline_pass",
    "assistant",
    "phone",
    "phone_code",
    "phone_start",
    "phone_end",
    "side_stop",
    "assistant_end",
];

/// What the owner wants to hear of without looking for it.
#[derive(Clone, Copy, PartialEq)]
pub enum Unusual {
    /// A voucher was undone or replaced.
    Undone,
    /// The customer paid at least a tenth less than the price list asks.
    BigDiscount,
    /// Stock was made smaller by hand.
    StockReduced,
    PriceChanged,
    /// More was sold than the computer knew of. Later sales of the same goods are not told of
    /// again until there is stock.
    BelowZero,
    /// Goods came back and nobody showed the sale they are from.
    WithoutVoucher,
    LateExpense,
}

impl Unusual {
    const ALL: [Self; 7] = [
        Self::Undone,
        Self::BigDiscount,
        Self::StockReduced,
        Self::PriceChanged,
        Self::BelowZero,
        Self::WithoutVoucher,
        Self::LateExpense,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Undone => "undone",
            Self::BigDiscount => "big_discount",
            Self::StockReduced => "stock_reduced",
            Self::PriceChanged => "price_changed",
            Self::BelowZero => "below_zero",
            Self::WithoutVoucher => "without_voucher",
            Self::LateExpense => "late_expense",
        }
    }
}

/// From what part of the full price on a discount is a big one, in percent.
const BIG_DISCOUNT: i128 = 10;

pub fn is_big_discount(full: i64, discount: i64) -> bool {
    discount > 0 && i128::from(discount) * 100 >= i128::from(full) * BIG_DISCOUNT
}

/// What something is called. It is written down, because names change and codes get new owners.
pub enum Name {
    Text(String),
    Product(i64),
    Customer(i64),
    Supplier(i64),
    Shop(i64),
    Person(i64),
    User(i64),
    /// Of a voucher in this table.
    Number(&'static str, i64),
}

impl Name {
    /// The place of the value in the statement below, and the value.
    fn sql(&self, place: usize) -> (String, &dyn Param) {
        let (what, table, id): (_, _, &i64) = match self {
            Self::Text(text) => return (format!("${place}::TEXT"), text),
            Self::Product(id) => ("CONCAT_WS(' ', code, name)", "products", id),
            Self::Customer(id) => ("name", "customers", id),
            Self::Supplier(id) => ("name", "suppliers", id),
            Self::Shop(id) => ("name", "shops", id),
            Self::Person(id) => ("name", "people", id),
            Self::User(id) => ("username", "users", id),
            Self::Number(table, id) => ("number", *table, id),
        };
        (
            format!("(SELECT {what} FROM {table} WHERE id = ${place}::BIGINT)"),
            id,
        )
    }

    fn or_nothing(name: &Option<Self>, place: usize) -> (String, &dyn Param) {
        match name {
            Some(name) => name.sql(place),
            None => (format!("${place}::TEXT"), &None::<String>),
        }
    }
}

/// One line that is about to be written.
#[must_use]
pub struct Did {
    kind: &'static str,
    shop: Option<i64>,
    /// A record whose shop it is instead.
    home: Option<(&'static str, i64)>,
    of: Option<i64>,
    label: Option<Name>,
    about: Option<Name>,
    amount: Option<i64>,
    detail: Map<String, Value>,
    unusual: Vec<Unusual>,
}

impl Did {
    pub fn new(kind: &'static str) -> Self {
        Self {
            kind,
            shop: None,
            home: None,
            of: None,
            label: None,
            about: None,
            amount: None,
            detail: Map::new(),
            unusual: vec![],
        }
    }

    /// The `id` of what was made or changed.
    pub fn of(mut self, id: i64) -> Self {
        self.of = Some(id);
        self
    }

    /// Where it counts. Without this it is the shop the person works in.
    pub fn at(mut self, shop: impl Into<Option<i64>>) -> Self {
        self.shop = shop.into();
        self
    }

    /// Where it counts, when that is the shop of this record. An owner works on those of every
    /// shop, wherever they signed in.
    pub fn at_shop_of(mut self, table: &'static str, id: i64) -> Self {
        self.home = Some((table, id));
        self
    }

    /// Its number or name.
    pub fn called(mut self, label: Name) -> Self {
        self.label = Some(label);
        self
    }

    pub fn numbered(self, number: &str) -> Self {
        self.called(Name::Text(number.to_owned()))
    }

    /// Who or what else it concerns, such as the customer of a sale.
    pub fn about(mut self, about: impl Into<Option<Name>>) -> Self {
        self.about = about.into();
        self
    }

    pub fn worth(mut self, cents: i64) -> Self {
        self.amount = Some(cents);
        self
    }

    /// Something else worth knowing. What is not there is left out.
    pub fn with(mut self, name: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        if !(value.is_null() || value == "" || value == json!([]) || value == json!({})) {
            self.detail.insert(name.to_owned(), value);
        }
        self
    }

    pub fn unusual(mut self, what: Unusual, is: bool) -> Self {
        if is && !self.unusual.contains(&what) {
            self.unusual.push(what);
        }
        self
    }

    /// The same line also tells of `other`, which was a part of it.
    pub fn also(self, other: &Self) -> Self {
        let whys = other.unusual.iter();
        whys.fold(self, |did, why| did.unusual(*why, true))
    }

    pub fn save(mut self, db: &Connection, session: &Session) -> ApiResult<()> {
        self = self.with("assistant", session.agent.map(|_| true));
        self.save_for(db, session.user_id, session.shop().ok())
    }

    /// For what somebody does without being signed in yet, or any more.
    pub fn save_for(self, db: &Connection, user: i64, shop: Option<i64>) -> ApiResult<()> {
        debug_assert!(KINDS.contains(&self.kind), "{} is not known", self.kind);
        let (label_sql, label) = Name::or_nothing(&self.label, 6);
        let (about_sql, about) = Name::or_nothing(&self.about, 7);
        let (shop_sql, shop) = match self.home {
            Some((table, id)) => (
                format!("(SELECT shop_id FROM {table} WHERE id = $3::BIGINT)"),
                Some(id),
            ),
            None => ("$3".to_owned(), self.shop.or(shop)),
        };
        let sql = format!(
            "INSERT INTO activity (at, user_id, shop_id, kind, ref_id, label, about, amount_cents,
                                   detail, unusual)
             VALUES ($1, $2, {shop_sql}, $4, $5, {label_sql}, {about_sql}, $8, $9::TEXT::JSON, $10)"
        );
        let detail = (!self.detail.is_empty()).then(|| Value::Object(self.detail).to_string());
        let unusual: Vec<&str> = self.unusual.iter().map(|what| what.name()).collect();
        let unusual = (!unusual.is_empty()).then_some(unusual);
        let values: [&dyn Param; 10] = [
            &clock::now(),
            &user,
            &shop,
            &self.kind,
            &self.of,
            label,
            about,
            &self.amount,
            &detail,
            &unusual,
        ];
        db.later(&sql, &values[..])?;
        db.history_lines.set(db.history_lines.get() + 1);
        Ok(())
    }
}

/// The line that this connection has just written, whatever others write meanwhile.
pub fn last_line(db: &Connection) -> ApiResult<i64> {
    let sql = "SELECT CURRVAL(PG_GET_SERIAL_SEQUENCE('activity', 'id'))";
    Ok(db.query_one(sql, (), |row| row.get(0))?)
}

/// Says that a request changed nothing, because everything was that way already.
pub fn nothing_new(db: &Connection) {
    db.history_lines.set(db.history_lines.get() + 1);
}

/// Does the work of one request. The tests refuse a change that nobody could find out about,
/// or that counts twice.
pub fn told<T>(db: &Connection, work: impl FnOnce() -> ApiResult<T>) -> ApiResult<T> {
    db.history_lines.set(0);
    let done = work()?;
    match db.history_lines.get() {
        lines if cfg!(debug_assertions) && lines != 1 => Err(ApiError::internal(format!(
            "a request left {lines} lines in the activity"
        ))),
        _ => Ok(done),
    }
}

/// What an edit changed: each field with what it was and what it is. Fields that say nothing
/// to a person only have their names.
pub fn differences(before: &Value, after: &Value) -> Value {
    let hidden = |name: &str| name.ends_with("_id") || name.ends_with("_ids");
    let left_out = |name: &str| {
        name.ends_with("_hash")
            || ["id", "search_text", "linked_after_move", "count_from"].contains(&name)
    };
    let (Some(old), Some(new)) = (before.as_object(), after.as_object()) else {
        return Value::Null;
    };
    let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    let changed = names.into_iter().filter_map(|name| {
        let (was, is) = (old.get(name), new.get(name));
        match was == is || left_out(name) {
            true => None,
            false if hidden(name) => Some((name.clone(), Value::Null)),
            false => Some((name.clone(), json!([was, is]))),
        }
    });
    Value::Object(changed.collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    user_id: Option<i64>,
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
    /// One or more of `KINDS`, with commas between them.
    kind: Option<String>,
    /// `true` for all unusual ones, or the name of one sort.
    unusual: Option<String>,
    before_id: Option<i64>,
    id: Option<i64>,
    #[serde(default)]
    compact: bool,
    known: Option<String>,
    #[serde(default)]
    live: bool,
    watch: Option<String>,
}

/// The longest time that one question can cover.
const MOST_DAYS: i64 = 366;

impl Filter {
    /// The first and the last second of the days that were asked for, by default today.
    fn seconds(&self) -> ApiResult<(i64, i64)> {
        let day = |text: &Option<String>, fallback| match text {
            None => Ok(fallback),
            Some(text) => clock::parse(text).ok_or_else(|| ApiError::invalid("invalid_date")),
        };
        let to = day(&self.to, clock::today())?;
        let from = day(&self.from, to)?;
        if from.year() < 1 || !(0..MOST_DAYS).contains(&(to - from).whole_days()) {
            return Err(ApiError::invalid("invalid_date"));
        }
        Ok((
            clock::day_end(from.saturating_sub(Duration::DAY)) + 1,
            clock::day_end(to),
        ))
    }

    fn kinds(&self) -> ApiResult<Option<Vec<String>>> {
        let Some(kinds) = &self.kind else {
            return Ok(None);
        };
        let kinds: Vec<String> = kinds.split(',').map(str::to_owned).collect();
        match kinds.iter().all(|kind| KINDS.contains(&kind.as_str())) {
            true => Ok(Some(kinds)),
            false => Err(ApiError::invalid("invalid_request")),
        }
    }

    /// A condition that uses the index of the unusual ones.
    fn unusual(&self) -> ApiResult<String> {
        let Some(asked) = &self.unusual else {
            return Ok("true".to_owned());
        };
        if asked == "true" {
            return Ok("a.unusual IS NOT NULL".to_owned());
        }
        let known = Unusual::ALL.into_iter().find(|what| what.name() == asked);
        let known = known.ok_or_else(|| ApiError::invalid("invalid_request"))?;
        Ok(format!(
            "a.unusual IS NOT NULL AND '{}' = ANY(a.unusual)",
            known.name()
        ))
    }
}

fn known_ids(text: &str) -> ApiResult<Vec<i64>> {
    let mut ids = Vec::with_capacity(100.min(text.len().div_ceil(2)));
    if !text.is_empty() {
        for word in text.split(',') {
            let id = word
                .parse::<i64>()
                .map_err(|_| ApiError::invalid("invalid_request"))?;
            if ids.len() == 100 || id <= 0 {
                return Err(ApiError::invalid("invalid_request"));
            }
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Watch just one header by primary key even when its payments would be
/// excluded by the activity filters. No per-screen state on the server.
fn watch(value: Option<&str>) -> ApiResult<(&'static str, i64, &str)> {
    let Some(value) = value else {
        return Ok(("SELECT $9::bigint::text", 0, "0"));
    };
    let invalid = || ApiError::invalid("invalid_request");
    let (kind, rest) = value.split_once(',').ok_or_else(invalid)?;
    let (id, amounts) = rest.split_once(',').ok_or_else(invalid)?;
    let id = id.parse::<i64>().map_err(|_| invalid())?;
    let sql = match kind {
        "sale" => {
            "SELECT concat_ws(',',paid_cents,credited_cents,returned_cents,0) FROM sales WHERE id=$9"
        }
        "purchase" => {
            "SELECT concat_ws(',',paid_cents,credited_cents,0,voided::int) FROM purchases WHERE id=$9"
        }
        "purchase_return" => {
            "SELECT concat_ws(',',received_cents,credited_cents,0,voided::int) FROM purchase_returns WHERE id=$9"
        }
        _ => return Err(invalid()),
    };
    Ok((sql, id, amounts))
}

/// Borrow the text and already-encoded JSON until this row has been written.
/// A page holds only one response buffer, not 100 maps and all their field names.
#[derive(Serialize)]
struct Event<'a> {
    id: i64,
    at: i64,
    user_id: i64,
    username: &'a str,
    owner: bool,
    shop_id: Option<i64>,
    shop: Option<&'a str>,
    kind: &'a str,
    ref_id: Option<i64>,
    detail: Option<&'a RawValue>,
    label: Option<&'a str>,
    about: Option<&'a str>,
    amount_cents: Option<i64>,
    unusual: Option<&'a RawValue>,
}

/// What was done, the newest first. A live list asks for this page again and again: a line that
/// is saved late can have an earlier time than one that is already shown.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Response> {
    session.require_owner()?;
    let (from, to) = filter.seconds()?;
    let (kinds, unusual) = (filter.kinds()?, filter.unusual()?);
    // A high-water mark would miss late commits. Compare the entire ordered window,
    // without reading names, large JSON details or keeping per-client state.
    let known = filter.known.as_deref().map(known_ids).transpose()?;
    if filter.live && to != clock::day_end(clock::today()) {
        return Ok(Json(json!({"today": clock::text(clock::today())})).into_response());
    }
    let window = format!(
        "WHERE a.at BETWEEN $1 AND $2 AND ($3::BIGINT IS NULL OR a.user_id = $3)
           AND ($4::BIGINT IS NULL OR a.shop_id = $4) AND ($5::TEXT[] IS NULL OR a.kind = ANY($5))
           AND (a.at < $2 OR a.id < $6) AND ($7::BIGINT IS NULL OR a.id = $7)
           AND {unusual}
         ORDER BY a.at DESC, a.id DESC LIMIT 100"
    );
    app.db
        .read(move |db| {
            // The next page starts in the second of the last line, so that it is as quick to
            // find as the first one.
            let last: Option<(i64, i64)> = match filter.before_id {
                None => None,
                Some(id) => {
                    let sql = "SELECT at FROM activity WHERE id = $1";
                    let at: Option<i64> = db.query_opt(sql, [id], |row| row.get(0))?;
                    Some((at.ok_or_else(ApiError::not_found)?, id))
                }
            };
            let (to, before) = match last {
                Some((at, id)) if at <= to => (at, id),
                _ => (to, i64::MAX),
            };
            let refresh = if let Some(ids) = &known {
                let (header, id, amounts) = watch(filter.watch.as_deref())?;
                let check = format!(
                    "SELECT ARRAY(SELECT a.id FROM activity a {window}) = $8::bigint[],
                    ({header}) IS DISTINCT FROM $10::text"
                );
                let (same, refresh): (bool, bool) = db.query_one(
                    &check,
                    params![
                        from,
                        to,
                        filter.user_id,
                        filter.shop_id,
                        kinds,
                        before,
                        filter.id,
                        ids,
                        id,
                        amounts
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                if same {
                    let body = if refresh { r#"{"refresh":true}"# } else { "null" };
                    return Ok(([(CONTENT_TYPE, "application/json")], body).into_response());
                }
                refresh
            } else {
                false
            };
            // Limit before the joins. An idle check never builds the detail query.
            let fields = if filter.compact {
                // Some older payments recorded only the unique voucher number.
                "COALESCE(a.ref_id, CASE a.kind
                    WHEN 'receipt' THEN (SELECT id FROM receipts WHERE number=a.label AND shop_id=a.shop_id)
                    WHEN 'supplier_payment' THEN (SELECT id FROM supplier_payments WHERE number=a.label AND shop_id=a.shop_id)
                    WHEN 'supplier_refund' THEN (SELECT id FROM supplier_refunds WHERE number=a.label AND shop_id=a.shop_id)
                 END) AS ref_id,
                 CASE WHEN octet_length(a.detail::text) > 1024 THEN '{\"deferred\":true}'::text
                      ELSE a.detail::text END AS detail"
            } else {
                "a.ref_id, a.detail::text"
            };
            let sql = format!(
                "SELECT a.id, a.at, a.user_id, u.username, u.role = 'owner' AS owner, a.shop_id,
                        s.name AS shop, a.kind, {fields}, a.label, a.about, a.amount_cents,
                        ARRAY_TO_JSON(a.unusual)::text AS unusual
                 FROM (SELECT a.* FROM activity a {window}) a
                 JOIN users u ON u.id = a.user_id LEFT JOIN shops s ON s.id = a.shop_id
                 ORDER BY a.at DESC, a.id DESC"
            );
            let mut body = Vec::new();
            if refresh {
                body.extend_from_slice(br#"{"refresh":true,"rows":"#);
            }
            body.push(b'[');
            db.stream(
                &sql,
                params![
                    from,
                    to,
                    filter.user_id,
                    filter.shop_id,
                    kinds,
                    before,
                    filter.id
                ],
                |row| {
                    let raw = |text| serde_json::from_str(text).map_err(ApiError::internal);
                    let event = Event {
                        id: row.get(0)?,
                        at: row.get(1)?,
                        user_id: row.get(2)?,
                        username: row.text(3)?,
                        owner: row.get(4)?,
                        shop_id: row.get(5)?,
                        shop: row.optional_text(6)?,
                        kind: row.text(7)?,
                        ref_id: row.get(8)?,
                        detail: row.optional_text(9)?.map(raw).transpose()?,
                        label: row.optional_text(10)?,
                        about: row.optional_text(11)?,
                        amount_cents: row.get(12)?,
                        unusual: row.optional_text(13)?.map(raw).transpose()?,
                    };
                    if body.last() != Some(&b'[') {
                        body.push(b',');
                    }
                    serde_json::to_writer(&mut body, &event).map_err(ApiError::internal)
                },
            )?;
            body.push(b']');
            if refresh {
                body.push(b'}');
            }
            Ok(([(CONTENT_TYPE, "application/json")], body).into_response())
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Days {
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
}

/// Every account, with how much it did in some days.
pub async fn accounts(
    State(app): State<App>,
    session: Session,
    Query(Days { shop_id, from, to }): Query<Days>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let days = Filter {
        user_id: None,
        shop_id,
        from,
        to,
        kind: None,
        unusual: None,
        before_id: None,
        known: None,
        live: false,
        watch: None,
        compact: false,
        id: None,
    };
    let (from, to) = days.seconds()?;
    app.db
        .report(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT u.id, u.username, u.role = 'owner' AS owner, u.active,
                        COALESCE(a.lines, 0) AS lines, COALESCE(a.unusual, 0) AS unusual,
                        a.first_at, a.last_at
                 FROM users u LEFT JOIN (
                     SELECT user_id, COUNT(*) AS lines, COUNT(unusual) AS unusual,
                            MIN(at) AS first_at, MAX(at) AS last_at
                     FROM activity
                     WHERE at BETWEEN $1 AND $2 AND ($3::BIGINT IS NULL OR shop_id = $3)
                     GROUP BY user_id) a ON a.user_id = u.id
                 ORDER BY u.role = 'staff', u.username",
                params![from, to, days.shop_id],
                object,
            )?;
            Ok(Json(Value::Array(rows)))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenth_is_a_big_discount() {
        assert!(is_big_discount(1000, 100));
        assert!(!is_big_discount(1000, 99));
        assert!(!is_big_discount(0, 0));
        assert!(is_big_discount(i64::MAX, i64::MAX));
    }

    #[test]
    fn differences_name_what_changed_and_no_secrets() {
        let before =
            json!({ "id": 1, "name": "A", "password_hash": "x", "shop_id": 1, "note": "" });
        let after = json!({ "id": 1, "name": "B", "password_hash": "y", "shop_id": 2, "note": "" });
        assert_eq!(
            differences(&before, &after),
            json!({ "name": ["A", "B"], "shop_id": null })
        );
    }
}
