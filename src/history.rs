//! Lists of past vouchers, all limited to the caller's shop and history.

use crate::db::{self, Connection, Row, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use postgres::types::Type;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::purchases::unit_cost;
use crate::rights::Right;
use crate::sales::checked_date;
use crate::text;

#[derive(Deserialize)]
pub struct Filter {
    pub shop_id: Option<i64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub before_id: Option<i64>,
    q: Option<String>,
    #[serde(default)]
    unpaid: bool,
}

impl Filter {
    /// A condition that one of `fields` contains what was typed, which is `$6`, and that
    /// `owed` holds if only unpaid vouchers were asked for.
    pub fn condition(&self, fields: &[&str], owed: Option<&str>) -> ApiResult<String> {
        let found: Vec<String> = fields
            .iter()
            .map(|field| format!("STRPOS(LOWER(REPLACE({field}, ' ', '')), $6) > 0"))
            .collect();
        let owed = match (self.unpaid, owed) {
            (false, _) => "true",
            (true, Some(owed)) => owed,
            (true, None) => return Err(ApiError::invalid("invalid_unpaid")),
        };
        Ok(format!("($6 = '' OR {}) AND {owed}", found.join(" OR ")))
    }

    /// What was typed, without spaces, as in `text::search_text`.
    pub fn typed(&self) -> String {
        text::words(self.q.as_deref().unwrap_or_default()).concat()
    }
}

/// One kind of voucher and how to list it.
struct Kind {
    table: &'static str,
    /// Its vouchers are `v`.
    select: &'static str,
    /// Where a search looks.
    searched: &'static [&'static str],
    /// The condition that something is still owed.
    owed: Option<&'static str>,
    shows_costs: bool,
}

const RETURNS: Kind = Kind {
    table: "sale_returns",
    select: "SELECT v.id, v.number, v.business_date AS date, v.sale_id, v.customer_id,
        c.name AS customer, v.total_cents, v.refund_cents,
        m.name AS refund_method, u.username AS entered_by
    FROM sale_returns v JOIN users u ON u.id = v.user_id
        JOIN payment_methods m ON m.id = v.refund_method_id LEFT JOIN customers c ON c.id = v.customer_id",
    searched: &["v.number", "c.search_text", "c.phone"],
    owed: None,
    shows_costs: false,
};

const RECEIPTS: Kind = Kind {
    table: "receipts",
    select: "SELECT v.id, v.number, v.business_date AS date, v.sale_id,
        s.number AS sale_number, c.name AS customer, v.amount_cents,
        m.name AS method, v.voided, u.username AS entered_by
    FROM receipts v JOIN users u ON u.id = v.user_id JOIN payment_methods m ON m.id = v.method_id
        JOIN sales s ON s.id = v.sale_id LEFT JOIN customers c ON c.id = s.customer_id",
    searched: &["v.number", "s.number", "c.search_text", "c.phone"],
    owed: None,
    shows_costs: false,
};

const PURCHASES: Kind = Kind {
    table: "purchases",
    select: "SELECT v.id, v.number, v.business_date AS date, v.supplier_id,
        p.name AS supplier, p.phone AS supplier_phone, v.goods_cents + v.discount_cents AS subtotal_cents,
        v.discount_cents, v.goods_cents, v.freight_cents, v.paid_cents,
        CASE WHEN v.voided THEN 0 ELSE v.goods_cents - v.paid_cents END AS due_cents,
        v.voided, v.remark, u.username AS entered_by
    FROM purchases v JOIN suppliers p ON p.id = v.supplier_id JOIN users u ON u.id = v.user_id",
    searched: &["v.number", "p.search_text", "p.phone", "v.remark"],
    owed: Some("NOT v.voided AND v.paid_cents < v.goods_cents"),
    shows_costs: true,
};

const SUPPLIER_PAYMENTS: Kind = Kind {
    table: "supplier_payments",
    select: "SELECT v.id, v.number, v.business_date AS date, v.purchase_id,
        b.number AS purchase_number, b.supplier_id, p.name AS supplier, v.amount_cents, m.name AS method, v.voided,
        u.username AS entered_by
    FROM supplier_payments v JOIN users u ON u.id = v.user_id JOIN payment_methods m ON m.id = v.method_id
        JOIN purchases b ON b.id = v.purchase_id JOIN suppliers p ON p.id = b.supplier_id",
    searched: &["v.number", "b.number", "p.search_text", "p.phone"],
    owed: None,
    shows_costs: true,
};

const EXPENSES: Kind = Kind {
    table: "expenses",
    select: "SELECT v.id, v.number, v.business_date AS date, v.category, v.note,
        v.amount_cents, m.name AS method, v.voided, u.username AS entered_by
    FROM expenses v JOIN users u ON u.id = v.user_id JOIN payment_methods m ON m.id = v.method_id",
    searched: &["v.number", "v.category", "v.note"],
    owed: None,
    shows_costs: false,
};

/// Turns a row into JSON using its column names.
pub fn object(row: &Row) -> db::Result<Value> {
    let mut fields = Map::new();
    for (index, (name, ty)) in row.columns().enumerate() {
        let value = match *ty {
            Type::BOOL => json!(row.get::<Option<bool>>(index)?),
            Type::INT4 | Type::INT8 | Type::NUMERIC => json!(row.get::<Option<i64>>(index)?),
            _ => json!(row.get::<Option<String>>(index)?),
        };
        fields.insert(name.to_owned(), value);
    }
    Ok(Value::Object(fields))
}

/// Whose vouchers this person is limited to. Other people's purchases also show costs.
fn only_own(session: &Session, kind: &Kind) -> Option<i64> {
    let everyones =
        session.may(Right::SeeAllVouchers) && (!kind.shows_costs || session.may(Right::SeeCosts));
    session.only_own(everyones)
}

/// How the newest vouchers of a list are best found. The answer is the same either way.
pub struct Route {
    /// Comes after `shop_id` and `business_date` in a condition.
    pub filter: &'static str,
    /// Comes after `id` in the order.
    pub order: &'static str,
}

/// Few vouchers are found by shop and day, and then sorted. Sorting a shop's whole past to
/// show its last 100 gets slower every year, so many are read from the newest one back.
/// The database cannot know that newer vouchers have later dates, and would guess wrong.
/// Adding 0 to a column keeps it from using that index.
pub fn newest_first(
    db: &Connection,
    table: &str,
    shop: i64,
    from: &str,
    to: &str,
) -> ApiResult<Route> {
    const FEW: i64 = 2000;
    // Going back from today reaches an old day only after everything since.
    let reaches_today = to >= clock::text(clock::today()).as_str();
    let many = reaches_today
        && db.query_one(
            &format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM {table} WHERE shop_id = $1
                     AND business_date BETWEEN $2 AND $3 LIMIT {FEW})"
            ),
            params![shop, from, to],
            |row| row.get::<i64>(0),
        )? == FEW;
    Ok(match many {
        true => Route {
            filter: " + 0",
            order: "",
        },
        false => Route {
            filter: "",
            order: " + 0",
        },
    })
}

async fn list(
    app: App,
    session: Session,
    filter: Filter,
    kind: &'static Kind,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?
                .max(session.earliest_visible(db, shop)?);
            let to = checked_date(filter.to.as_deref(), today)?;
            let route = newest_first(db, kind.table, shop, &from, &to)?;
            let (plus, sorted) = (route.filter, route.order);
            let select = kind.select;
            let asked = filter.condition(kind.searched, kind.owed)?;
            let sql = format!(
                "{select} WHERE v.shop_id{plus} = $1 AND v.business_date{plus} BETWEEN $2 AND $3 AND v.id < $4
                   AND ($5::BIGINT IS NULL OR v.user_id = $5) AND {asked}
                 ORDER BY v.id{sorted} DESC LIMIT 100"
            );
            let rows: Vec<Value> = db
                .query(&sql,
                    params![
                        shop,
                        from,
                        to,
                        filter.before_id.unwrap_or(i64::MAX),
                        only_own(&session, kind),
                        filter.typed()
                    ],
                    object)?;
            Ok(Json(json!(rows)))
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
fn visible(db: &Connection, session: &Session, kind: &Kind, id: i64) -> ApiResult<Value> {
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

fn lines(db: &Connection, sql: &str, id: i64) -> ApiResult<Value> {
    let rows: Vec<Value> = db.query(sql, [id], object)?;
    Ok(json!(rows))
}

pub async fn show_purchase(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let mut voucher = visible(db, &session, &PURCHASES, id)?;
            // Paid and free goods of one product came in together, at one cost.
            let mut rows = lines(
                db,
                "SELECT l.id, l.product_id, p.code, p.name, p.product_group AS \"group\", p.subgroup,
                        p.purchase_unit, p.sale_unit, l.purchase_qty AS qty, l.stock_qty,
                        l.unit_price_cents, l.foc, l.discount_cents, l.voucher_discount_cents,
                        l.amount_cents + l.voucher_discount_cents AS amount_cents, l.freight_cents,
                        l.freight_cents / l.stock_qty AS unit_freight_cents,
                        l.units, l.stock_product_id,
                        SUM(l.stock_qty * l.units) OVER same AS pieces,
                        SUM(l.amount_cents + l.freight_cents) OVER same AS landed
                 FROM purchase_lines l JOIN products p ON p.id = l.product_id
                 WHERE l.purchase_id = $1
                 WINDOW same AS (PARTITION BY COALESCE(l.stock_product_id, l.product_id))
                 ORDER BY l.id",
                id,
            )?;
            for row in rows.as_array_mut().into_iter().flatten() {
                let Some(fields) = row.as_object_mut() else {
                    continue;
                };
                let mut take = |name: &str| fields.remove(name).and_then(|value| value.as_i64());
                let is_pack = take("stock_product_id").is_some();
                let (units, pieces, landed) = (take("units"), take("pieces"), take("landed"));
                let cost = |units| Some(unit_cost(landed?, pieces?, units));
                row["landed_unit_cost_cents"] = json!(units.and_then(cost));
                row["base_unit_cost_cents"] = json!(if is_pack { cost(1) } else { None });
            }
            voucher["lines"] = rows;
            Ok(Json(voucher))
        })
        .await
}

pub async fn show_return(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let mut voucher = visible(db, &session, &RETURNS, id)?;
            voucher["lines"] = lines(
                db,
                "SELECT l.id, l.sale_line_id, l.product_id, p.code, p.name, p.sale_unit AS unit, l.qty, l.amount_cents,
                        l.broken
                 FROM sale_return_lines l JOIN products p ON p.id = l.product_id
                 WHERE l.return_id = $1 ORDER BY l.id",
                id,
            )?;
            Ok(Json(voucher))
        })
        .await
}
