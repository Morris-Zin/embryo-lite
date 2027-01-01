//! Undo for purchases, expenses, receipts and payments to suppliers, by the owner or, for a
//! few days, by trusted staff. Sales are undone with a return.

use crate::db::{Connection, lock, params};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name, Unusual};
use crate::ahead::Less;
use crate::auth::Session;
use crate::clock;
use crate::costs;
use crate::debts;
use crate::error::{ApiError, ApiResult};
use crate::history::{Filter, object};
use crate::parties::required;
use crate::purchase_returns;
use crate::rights::Right;
use crate::stock::{Source, Stock};
use crate::suppliers::{self, Side};
use crate::vouchers::{parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Void {
    reason: String,
    activity_id: Option<i64>,
    seen_settlement: Option<Settlement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settlement {
    ids: Vec<i64>,
    paid_cents: i64,
    credited_cents: i64,
    freight_cents: i64,
}

impl Settlement {
    /// Recheck under the supplier lock. A replacement payment for the same
    /// amount is a different voucher and needs fresh confirmation too.
    fn check(&self, db: &Connection, kind: Kind, id: i64) -> ApiResult<()> {
        let sql = match kind {
            Kind::Purchase => "SELECT paid_cents, credited_cents, freight_cents,
                ARRAY(SELECT id FROM supplier_payments WHERE purchase_id=$1 AND NOT voided ORDER BY id)
                FROM purchases WHERE id=$1",
            Kind::PurchaseReturn => "SELECT received_cents, credited_cents, 0::bigint,
                ARRAY(SELECT id FROM supplier_refunds WHERE return_id=$1 AND NOT voided ORDER BY id)
                FROM purchase_returns WHERE id=$1",
            _ => return Err(ApiError::invalid("invalid_request")),
        };
        let same = db.query_opt(sql, [id], |row| {
            let (paid, credited, freight, ids): (i64, i64, i64, Vec<i64>) =
                (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
            Ok(paid == self.paid_cents
                && credited == self.credited_cents
                && freight == self.freight_cents
                && ids == self.ids)
        })?;
        if !same.ok_or_else(ApiError::not_found)? {
            return Err(ApiError::conflict("changed_since"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Purchase,
    Expense,
    Receipt,
    SupplierPayment,
    CashMove,
    PurchaseReturn,
    SupplierRefund,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SupplierSettlement {
    supplier: i64,
    shop: i64,
    first_purchase: Option<i64>,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Purchase => "purchase",
            Self::Expense => "expense",
            Self::Receipt => "receipt",
            Self::SupplierPayment => "supplier_payment",
            Self::CashMove => "cash_move",
            Self::PurchaseReturn => "purchase_return",
            Self::SupplierRefund => "supplier_refund",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Purchase => "purchases",
            Self::Expense => "expenses",
            Self::Receipt => "receipts",
            Self::SupplierPayment => "supplier_payments",
            Self::CashMove => "cash_moves",
            Self::PurchaseReturn => "purchase_returns",
            Self::SupplierRefund => "supplier_refunds",
        }
    }

    fn amount(self) -> &'static str {
        match self {
            Self::Purchase => "goods_cents",
            Self::PurchaseReturn => "total_cents",
            _ => "amount_cents",
        }
    }

    /// The supplier and shop that a voucher is about, if it changes what one owes the other.
    fn between(self, db: &Connection, id: i64) -> ApiResult<Option<SupplierSettlement>> {
        let from = match self {
            Self::Purchase => "purchases v WHERE v.id = $1",
            Self::PurchaseReturn => "purchase_returns v WHERE v.id = $1",
            Self::SupplierPayment => {
                "purchases v JOIN supplier_payments p ON p.purchase_id = v.id WHERE p.id = $1"
            }
            Self::SupplierRefund => {
                "purchase_returns v JOIN supplier_refunds r ON r.return_id = v.id WHERE r.id = $1"
            }
            Self::Expense | Self::Receipt | Self::CashMove => return Ok(None),
        };
        let first = match self {
            Self::SupplierRefund => "v.purchase_id",
            _ => "NULL::BIGINT",
        };
        let sql = format!("SELECT v.supplier_id, v.shop_id, {first} FROM {from}");
        Ok(db.query_opt(&sql, [id], |row| {
            Ok(SupplierSettlement {
                supplier: row.get(0)?,
                shop: row.get(1)?,
                first_purchase: row.get(2)?,
            })
        })?)
    }
}

pub async fn purchase(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::Purchase, id.0, &headers, body.0).await
}

pub async fn expense(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::Expense, id.0, &headers, body.0).await
}

pub async fn receipt(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::Receipt, id.0, &headers, body.0).await
}

pub async fn supplier_payment(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(
        app.0,
        session,
        Kind::SupplierPayment,
        id.0,
        &headers,
        body.0,
    )
    .await
}

pub async fn cash_move(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::CashMove, id.0, &headers, body.0).await
}

pub async fn purchase_return(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::PurchaseReturn, id.0, &headers, body.0).await
}

pub async fn supplier_refund(
    app: State<App>,
    session: Session,
    id: Path<i64>,
    headers: HeaderMap,
    body: Json<Value>,
) -> ApiResult<Json<Value>> {
    void(app.0, session, Kind::SupplierRefund, id.0, &headers, body.0).await
}

/// Trusted staff can fix vouchers from today and the three days before.
pub fn check_recent(session: &Session, date: &str) -> ApiResult<()> {
    match session.is_owner() || date >= clock::window_start(4).as_str() {
        true => Ok(()),
        false => Err(ApiError::conflict("too_late")),
    }
}

/// A purchase is as old as the oldest payment for it or its transport, because all are undone
/// together.
pub fn check_recent_purchase(
    db: &Connection,
    session: &Session,
    id: i64,
    date: &str,
) -> ApiResult<()> {
    let oldest: Option<String> = db.query_one(
        "SELECT MIN(paid_on) FROM (
             SELECT business_date AS paid_on FROM supplier_payments
             WHERE purchase_id = $1 AND NOT voided
             UNION ALL SELECT freight_date FROM purchases WHERE id = $1 AND freight_cents > 0) d",
        [id],
        |row| row.get(0),
    )?;
    check_recent(session, oldest.as_deref().unwrap_or(date))?;
    check_recent(session, date)
}

/// A shop's phone can take back an expense that it entered itself on that day.
fn may_void(session: &Session, kind: Kind) -> ApiResult<()> {
    match session.phone && matches!(kind, Kind::Expense) {
        true => session.require(Right::EnterExpenses),
        false => session.require(Right::FixRecentVouchers),
    }
}

/// The owner can undo a voucher of any shop and day.
fn check_voidable(db: &Connection, session: &Session, kind: Kind, id: i64) -> ApiResult<()> {
    may_void(session, kind)?;
    if session.is_owner() {
        return Ok(());
    }
    let (shop, date, user): (i64, String, i64) = db
        .query_opt(
            &format!(
                "SELECT shop_id, business_date, user_id FROM {} WHERE id = $1",
                kind.table()
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?
        .ok_or_else(ApiError::not_found)?;
    if shop != session.shop()? {
        return Err(ApiError::not_found());
    }
    if session.phone && (user != session.user_id || date != clock::text(clock::today())) {
        return Err(ApiError::missing_right(Right::FixRecentVouchers.name()));
    }
    match kind {
        Kind::Purchase => check_recent_purchase(db, session, id, &date),
        // The money that came for it is undone too.
        Kind::PurchaseReturn => check_recent(session, &purchase_returns::oldest_day(db, id, date)?),
        _ => check_recent(session, &date),
    }
}

/// Everything that was undone, newest first, for the owner.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    app.db
        .read(move |db| {
            let rows: Vec<Value> = db.query(
                "SELECT v.id, v.kind, v.ref_id, d.number, d.business_date AS date, d.shop_id,
                            d.amount_cents, e.username AS entered_by, u.username AS voided_by,
                            v.reason, v.created_at AS voided_at
                     FROM voids v JOIN users u ON u.id = v.user_id
                     JOIN (SELECT 'purchase' AS kind, id, number, business_date, shop_id, user_id,
                                  goods_cents AS amount_cents FROM purchases
                           UNION ALL SELECT 'expense', id, number, business_date, shop_id, user_id,
                                  amount_cents FROM expenses
                           UNION ALL SELECT 'receipt', id, number, business_date, shop_id, user_id,
                                  amount_cents FROM receipts
                           UNION ALL SELECT 'supplier_payment', id, number, business_date, shop_id,
                                  user_id, amount_cents FROM supplier_payments
                           UNION ALL SELECT 'cash_move', id, number, business_date, shop_id,
                                  user_id, amount_cents FROM cash_moves
                           UNION ALL SELECT 'purchase_return', id, number, business_date, shop_id,
                                  user_id, total_cents FROM purchase_returns
                           UNION ALL SELECT 'supplier_refund', id, number, business_date, shop_id,
                                  user_id, amount_cents FROM supplier_refunds) d
                         ON d.kind = v.kind AND d.id = v.ref_id
                     JOIN users e ON e.id = d.user_id
                     WHERE v.id < $1 AND ($2::BIGINT IS NULL OR d.shop_id = $2)
                     ORDER BY v.id DESC LIMIT $3",
                params![
                    filter.before_id.unwrap_or(i64::MAX),
                    filter.shop_id,
                    filter.most() as i64
                ],
                object,
            )?;
            Ok(Json(json!(rows)))
        })
        .await
}

async fn void(
    app: App,
    session: Session,
    kind: Kind,
    id: i64,
    headers: &HeaderMap,
    body: Value,
) -> ApiResult<Json<Value>> {
    may_void(&session, kind)?;
    let input: Void = parse(&body)?;
    let reason = required(&input.reason, "reason_required")?;
    let route = format!("void/{}/{id}", kind.name());
    post_once(&app, session, headers, &route, body, move |db, session| {
        let between = kind.between(db, id)?;
        if let Some(account) = between {
            lock::suppliers(db, &[account.supplier])?;
            // A correction can move a payment to a purchase from another supplier.
            if kind.between(db, id)? != between {
                return Err(ApiError::changed_meanwhile());
            }
        }
        if let Kind::Receipt = kind {
            lock::bank(db)?;
            db.execute("SELECT set_config('payment_group.actor',$1,true), set_config('payment_group.reason',$2,true)",params![session.user_id.to_string(),reason])?;
            debts::lock_payer(db, id)?;
        }
        lock::row(db, kind.table(), id)?;
        check_voidable(db, session, kind, id)?;
        if let Some(seen) = &input.seen_settlement {
            session.require_owner()?;
            seen.check(db,kind,id)?;
        }
        if let Some(event) = input.activity_id {
            session.require_owner()?;
            if !matches!(kind, Kind::SupplierPayment) {
                return Err(ApiError::invalid("invalid_request"));
            }
            // A corrected purchase can keep the payment ID and number but move
            // the money to another supplier. Check after both locks, never before.
            let same = db.exists(
                "SELECT 1 FROM supplier_payments p JOIN purchases b ON b.id=p.purchase_id
                 JOIN activity a ON a.id=$2 AND a.kind='supplier_payment'
                 WHERE p.id=$1 AND a.label=p.number AND a.shop_id=p.shop_id
                   AND a.amount_cents=p.amount_cents AND a.detail->>'purchase'=b.number",
                [id,event],
            )?;
            if !same {
                return Err(ApiError::conflict("changed_since"));
            }
        }
        match kind {
            Kind::Purchase => {
                let undo = PurchaseUndo::prepare(db, id)?;
                lock::keep_links(db)?;
                lock::stock(db, undo.products())?;
                undo.finish(db, session, &reason)?;
            }
            Kind::PurchaseReturn => {
                lock::keep_links(db)?;
                let goods = purchase_returns::Undo::prepare(db, id)?;
                mark_voided(db, session, kind, id, &reason)?;
                goods.finish(db, session)?;
            }
            _ => mark_voided(db, session, kind, id, &reason)?,
        }
        if let Some(account) = between {
            suppliers::settle(db, account.supplier, account.shop, account.first_purchase)?;
        }
        let sql = format!(
            "SELECT v.shop_id, v.{}, v.business_date, u.username
             FROM {} v JOIN users u ON u.id = v.user_id WHERE v.id = $1",
            kind.amount(),
            kind.table()
        );
        let (shop, amount, date, entered_by): (i64, i64, String, String) =
            db.query_one(&sql, [id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        Did::new("void")
            .of(id)
            .at(shop)
            .called(Name::Number(kind.table(), id))
            .about(between.map(|account| Name::Supplier(account.supplier)))
            .worth(amount)
            .with("of", kind.name())
            .with("date", date)
            .with("entered_by", entered_by)
            .with("reason", reason.as_str())
            .unusual(Unusual::Undone, true)
            .save(db, session)?;
        Ok(json!({ "id": id, "voided": true }))
    })
    .await
}

/// The program before does not have this expense any more as it was written down here.
pub fn expense_gone(db: &Connection, owner: &Session, id: i64, reason: &str) -> ApiResult<()> {
    mark_voided(db, owner, Kind::Expense, id, reason)
}

fn mark_voided(
    db: &Connection,
    session: &Session,
    kind: Kind,
    id: i64,
    reason: &str,
) -> ApiResult<()> {
    let mut rest = None;
    if let Kind::Receipt = kind {
        rest = debts::rest_of(db, id)?;
        lock_days_of(db, id, rest.as_ref())?;
    }
    let voided = db.exists(
        &format!("SELECT 1 FROM {} WHERE id = $1 AND voided", kind.table()),
        [id],
    )?;
    if let (Kind::PurchaseReturn, false) = (kind, voided) {
        purchase_returns::forget_money(db, id)?;
    }
    let day = clock::text(clock::today());
    let changed = match kind {
        Kind::PurchaseReturn => db.execute(
            "UPDATE purchase_returns SET voided = true, voided_on = $2 WHERE id = $1 AND NOT voided",
            params![id, day],
        )?,
        _ => db.execute(
            &format!(
                "UPDATE {} SET voided = true WHERE id = $1 AND NOT voided",
                kind.table()
            ),
            [id],
        )?,
    };
    if changed == 0 {
        let known = db.exists(
            &format!("SELECT 1 FROM {} WHERE id = $1", kind.table()),
            [id],
        )?;
        return Err(match known {
            true => ApiError::conflict("already_voided"),
            false => ApiError::not_found(),
        });
    }
    match kind {
        Kind::Purchase => {
            suppliers::forget_payments(db, id)?;
            suppliers::unsettle(db, Side::Purchase, id)?;
        }
        Kind::SupplierRefund => purchase_returns::owed_again(db, id)?,
        Kind::Receipt => debts::owe_again(db, id, rest)?,
        Kind::SupplierPayment => suppliers::owe_again(db, id)?,
        Kind::Expense | Kind::CashMove | Kind::PurchaseReturn => {}
    }
    db.execute(
        "INSERT INTO voids (kind, ref_id, user_id, reason, created_at) VALUES ($1, $2, $3, $4, $5)",
        params![kind.name(), id, session.user_id, reason, clock::now()],
    )?;
    Ok(())
}

/// The days that a payment counts in: its own, and those of the sales it was for, also of those
/// that what was left of it paid later.
fn lock_days_of(db: &Connection, receipt: i64, rest: Option<&Less>) -> ApiResult<()> {
    let mut places: Vec<(i64, String)> = db.query(
        "SELECT shop_id, business_date FROM receipts WHERE id = $1
         UNION SELECT s.shop_id, s.business_date FROM receipt_parts p JOIN sales s ON s.id = p.sale_id
         WHERE p.receipt_id = $1",
        [receipt],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    places.extend(rest.iter().flat_map(|rest| rest.days()));
    let places: Vec<(i64, &str)> = places
        .iter()
        .map(|(shop, day)| (*shop, day.as_str()))
        .collect();
    Ok(lock::days(db, &places)?)
}

/// A purchase that is about to be voided. Every shop's stock value and profit end up as if it
/// had never been entered.
pub struct PurchaseUndo {
    id: i64,
    shop: i64,
    /// Product, pieces and cost, as the purchase brought them in.
    goods: Vec<(i64, i64, i64)>,
    histories: Vec<costs::Undo>,
}

impl PurchaseUndo {
    /// Does the slow part. The shops go on selling these products meanwhile.
    pub fn prepare(db: &Connection, id: i64) -> ApiResult<Self> {
        let (shop, voided, old_debt): (i64, bool, bool) = db
            .query_opt(
                "SELECT shop_id, voided, old_debt FROM purchases WHERE id = $1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?
            .ok_or_else(ApiError::not_found)?;
        if old_debt {
            // It has an own way to correct it, which keeps what was owed before.
            return Err(ApiError::conflict("old_debt"));
        }
        if voided {
            return Err(ApiError::conflict("already_voided"));
        }
        let returns: Vec<String> = db.query(
            "SELECT number FROM purchase_returns WHERE purchase_id = $1 AND NOT voided ORDER BY id",
            [id],
            |row| row.get(0),
        )?;
        if !returns.is_empty() {
            return Err(
                ApiError::conflict("purchase_has_returns").with(json!({ "returns": returns }))
            );
        }
        let goods: Vec<(i64, i64, i64)> = db.query(
            "SELECT COALESCE(stock_product_id, product_id) AS holder, SUM(stock_qty * units),
                    SUM(amount_cents + freight_cents)
             FROM purchase_lines WHERE purchase_id = $1 GROUP BY holder ORDER BY holder",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        lock::undoing(db, goods.iter().map(|(product, _, _)| *product))?;
        let histories = goods
            .iter()
            .map(|(product, _, _)| costs::Undo::prepare(db, *product, id))
            .collect::<ApiResult<_>>()?;
        Ok(Self {
            id,
            shop,
            goods,
            histories,
        })
    }

    pub fn products(&self) -> impl Iterator<Item = i64> {
        self.goods.iter().map(|(product, _, _)| *product)
    }

    /// Every shop that a correction can reach.
    pub fn lock_days(&self, db: &Connection, date: &str) -> ApiResult<()> {
        let shops = self.histories.iter().flat_map(costs::Undo::shops);
        let places: Vec<(i64, &str)> = shops.chain([self.shop]).map(|shop| (shop, date)).collect();
        Ok(lock::days(db, &places)?)
    }

    /// Voids it. The stock of its products must be locked, with whatever else was locked.
    pub fn finish(self, db: &Connection, session: &Session, reason: &str) -> ApiResult<()> {
        mark_voided(db, session, Kind::Purchase, self.id, reason)?;
        let date = clock::text(clock::today());
        self.lock_days(db, &date)?;
        let user = session.user_id;
        let mut stock = Stock::lock(db, user, &date, &[self.shop], self.products())?;
        // Where sales may go below zero, the goods may never have been there at all.
        let may_go_below: bool = db.query_one(
            "SELECT sell_without_stock FROM shops WHERE id = $1",
            [self.shop],
            |row| row.get(0),
        )?;
        let source = Source {
            shop: self.shop,
            kind: "void",
            ref_id: Some(self.id),
            line: None,
            adjustment: None,
        };
        for &(product, qty, value) in &self.goods {
            let became_pieces = db.exists(
                "SELECT 1 FROM stock_moves m JOIN products p ON p.id = m.product_id
                 WHERE m.kind = 'purchase' AND m.ref_id = $1 AND m.product_id = $2
                   AND m.id <= p.linked_after_move",
                [self.id, product],
            )?;
            let on_hand = match became_pieces {
                true => 0,
                false => stock.on_hand(self.shop, product),
            };
            if became_pieces || on_hand < qty && !may_go_below {
                return Err(ApiError::conflict("goods_already_used")
                    .with(json!({ "product_id": product, "on_hand": on_hand, "needed": qty })));
            }
            stock.record(source, product, -qty, -value);
        }
        stock.save()?;
        for history in self.histories {
            history.finish(db, user, &date)?;
        }
        Ok(())
    }
}
