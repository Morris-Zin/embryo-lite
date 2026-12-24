//! Lists of past vouchers, all limited to the caller's shop and history.

use axum::Json;
use axum::extract::{Path, Query, State};
use rusqlite::{Connection, OptionalExtension, Row, params, types::ValueRef};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::purchases::unit_cost;
use crate::rights::Right;
use crate::sales::checked_date;

#[derive(Deserialize)]
pub struct Filter {
    pub shop_id: Option<i64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub before_id: Option<i64>,
}

const RETURNS: &str = "SELECT v.id, v.number, v.business_date AS date, v.sale_id, v.customer_id,
        c.name AS customer, v.total_cents, v.refund_cents, u.username AS entered_by
    FROM sale_returns v JOIN users u ON u.id = v.user_id LEFT JOIN customers c ON c.id = v.customer_id";

const RECEIPTS: &str = "SELECT v.id, v.number, v.business_date AS date, v.sale_id,
        s.number AS sale_number, c.name AS customer, v.amount_cents, v.voided, u.username AS entered_by
    FROM receipts v JOIN users u ON u.id = v.user_id JOIN sales s ON s.id = v.sale_id LEFT JOIN customers c ON c.id = s.customer_id";

const PURCHASES: &str = "SELECT v.id, v.number, v.business_date AS date, v.supplier_id,
        p.name AS supplier, p.phone AS supplier_phone, v.goods_cents + v.discount_cents AS subtotal_cents,
        v.discount_cents, v.goods_cents, v.freight_cents, v.paid_cents,
        CASE v.voided WHEN 0 THEN v.goods_cents - v.paid_cents ELSE 0 END AS due_cents,
        v.voided, v.remark, u.username AS entered_by
    FROM purchases v JOIN suppliers p ON p.id = v.supplier_id JOIN users u ON u.id = v.user_id";

const SUPPLIER_PAYMENTS: &str = "SELECT v.id, v.number, v.business_date AS date, v.purchase_id,
        b.number AS purchase_number, b.supplier_id, p.name AS supplier, v.amount_cents, v.voided,
        u.username AS entered_by
    FROM supplier_payments v JOIN users u ON u.id = v.user_id JOIN purchases b ON b.id = v.purchase_id JOIN suppliers p ON p.id = b.supplier_id";

const EXPENSES: &str = "SELECT v.id, v.number, v.business_date AS date, v.category, v.note,
        v.amount_cents, v.voided, u.username AS entered_by
    FROM expenses v JOIN users u ON u.id = v.user_id";

/// Turns a row into JSON using its column names.
pub fn object(row: &Row) -> rusqlite::Result<Value> {
    let names = row.as_ref().column_names();
    let mut fields = Map::with_capacity(names.len());
    for (index, name) in names.into_iter().enumerate() {
        let value = match row.get_ref(index)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(number)
                if matches!(
                    name,
                    "voided" | "active" | "different" | "recounted" | "foc" | "broken"
                ) =>
            {
                json!(number != 0)
            }
            ValueRef::Integer(number) => json!(number),
            ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
            other => {
                return Err(rusqlite::Error::InvalidColumnType(
                    index,
                    name.into(),
                    other.data_type(),
                ));
            }
        };
        fields.insert(name.to_owned(), value);
    }
    Ok(Value::Object(fields))
}

/// Whose vouchers this person is limited to. Other people's purchases also show costs.
fn only_own(session: &Session, select: &str) -> Option<i64> {
    let everyones = session.may(Right::SeeAllVouchers)
        && (![PURCHASES, SUPPLIER_PAYMENTS].contains(&select) || session.may(Right::SeeCosts));
    session.only_own(everyones)
}

/// What to write before `shop_id` and `business_date` when listing the newest vouchers.
/// Usually nothing, and the index on shop and day finds them. A plus sign keeps SQLite from
/// using that index, so it reads from the newest voucher back. The answer is the same, but
/// sorting a shop's whole past to show its last 100 vouchers gets slower every year.
pub fn newest_first(
    db: &Connection,
    table: &str,
    shop: i64,
    from: &str,
    to: &str,
) -> ApiResult<&'static str> {
    const FEW: i64 = 2000;
    // Going back from today reaches an old day only after everything since.
    let reaches_today = to >= clock::text(clock::today()).as_str();
    let many = reaches_today
        && db
            .prepare_cached(&format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM {table} WHERE shop_id = ?1
                     AND business_date BETWEEN ?2 AND ?3 LIMIT {FEW})"
            ))?
            .query_row(params![shop, from, to], |row| row.get::<_, i64>(0))?
            == FEW;
    Ok(if many { "+" } else { "" })
}

async fn list(
    app: App,
    session: Session,
    filter: Filter,
    table: &'static str,
    select: &'static str,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?
                .max(session.earliest_visible(db, shop)?);
            let to = checked_date(filter.to.as_deref(), today)?;
            let plus = newest_first(db, table, shop, &from, &to)?;
            let sql = format!(
                "{select} WHERE {plus}v.shop_id = ?1 AND {plus}v.business_date BETWEEN ?2 AND ?3 AND v.id < ?4
                   AND (?5 IS NULL OR v.user_id = ?5)
                 ORDER BY v.id DESC LIMIT 100"
            );
            let rows: Vec<Value> = db
                .prepare_cached(&sql)?
                .query_map(
                    params![
                        shop,
                        from,
                        to,
                        filter.before_id.unwrap_or(i64::MAX),
                        only_own(&session, select)
                    ],
                    object,
                )?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn returns(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, "sale_returns", RETURNS).await
}

pub async fn receipts(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, "receipts", RECEIPTS).await
}

pub async fn purchases(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, "purchases", PURCHASES).await
}

pub async fn supplier_payments(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, "supplier_payments", SUPPLIER_PAYMENTS).await
}

pub async fn expenses(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    list(app, session, filter, "expenses", EXPENSES).await
}

/// One voucher the caller may see, or "not found" for anything else.
fn visible(
    db: &Connection,
    session: &Session,
    table: &str,
    select: &str,
    id: i64,
) -> ApiResult<Value> {
    let shop: i64 = db
        .prepare_cached(&format!("SELECT shop_id FROM {table} WHERE id = ?1"))?
        .query_row([id], |row| row.get(0))
        .optional()?
        .ok_or_else(ApiError::not_found)?;
    session
        .readable_shop(Some(shop))
        .map_err(|_| ApiError::not_found())?;
    db.prepare_cached(&format!(
        "{select} WHERE v.id = ?1 AND v.business_date >= ?2
           AND (?3 IS NULL OR v.user_id = ?3)"
    ))?
    .query_row(
        params![
            id,
            session.earliest_visible(db, shop)?,
            only_own(session, select)
        ],
        object,
    )
    .optional()?
    .ok_or_else(ApiError::not_found)
}

fn lines(db: &Connection, sql: &str, id: i64) -> ApiResult<Value> {
    let rows: Vec<Value> = db
        .prepare_cached(sql)?
        .query_map([id], object)?
        .collect::<Result<_, _>>()?;
    Ok(json!(rows))
}

pub async fn show_purchase(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let mut voucher = visible(db, &session, "purchases", PURCHASES, id)?;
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
                 WHERE l.purchase_id = ?1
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
            let mut voucher = visible(db, &session, "sale_returns", RETURNS, id)?;
            voucher["lines"] = lines(
                db,
                "SELECT l.id, l.sale_line_id, l.product_id, p.code, p.name, p.sale_unit AS unit, l.qty, l.amount_cents,
                        l.broken
                 FROM sale_return_lines l JOIN products p ON p.id = l.product_id
                 WHERE l.return_id = ?1 ORDER BY l.id",
                id,
            )?;
            Ok(Json(voucher))
        })
        .await
}
