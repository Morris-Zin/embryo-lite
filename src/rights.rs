//! What the owner lets each account do and see. The owner has every right.

use std::sync::LazyLock;

use crate::db::{self, Row};
use serde_json::{Map, Value, json};

use crate::error::{ApiError, ApiResult};

macro_rules! rights {
    ($($(#[$note:meta])* $right:ident $name:literal $default:literal,)*) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum Right { $($(#[$note])* $right,)* }

        /// Each right, its name in the API and the database, and what new accounts get.
        const ALL: &[(Right, &str, bool)] = &[$((Right::$right, $name, $default),)*];
    };
}

rights! {
    Sell "can_sell" true,
    /// Enter purchases, and see and add suppliers.
    Purchase "can_purchase" true,
    /// Replace their own purchase on the day they made it.
    CorrectPurchases "can_correct_purchases" true,
    /// Take back goods from a known sale of the shop.
    TakeReturns "can_take_returns" true,
    /// Send, count and see transfers.
    Transfer "can_transfer" true,
    EnterExpenses "can_enter_expenses" true,
    /// See what a customer owes, and take money for it.
    CollectDebts "can_collect_debts" true,
    AddCustomers "can_add_customers" true,
    /// Give a discount or goods free of charge when selling.
    Discount "can_discount" true,
    /// Change the stored price list.
    ChangePrices "can_change_prices" false,
    /// Change many prices at once, keep copies of the price list and go back to one. Only
    /// together with the right before.
    ChangeManyPrices "can_change_many_prices" false,
    /// Sell or take back goods at a price that is not on the list.
    TypePrices "can_type_prices" false,
    /// Take back goods without a voucher, or from a sale outside the shop's history.
    TakeOldReturns "can_take_old_returns" false,
    /// See vouchers that other people in the shop made.
    SeeAllVouchers "can_see_all_vouchers" false,
    SeeCosts "can_see_costs" false,
    SeeOtherShopsStock "can_see_other_shops_stock" true,
    /// See everything that moved the stock of a product in their shop, whoever did it.
    SeeLedger "can_see_ledger" false,
    /// Change the name, address and phone numbers on the vouchers of their shop.
    ChangeSlip "can_change_slip" false,
    /// Today's report.
    SeeTotals "can_see_totals" false,
    /// The profit and debts reports of their own shop.
    SeeProfit "can_see_profit" false,
    /// Receive the broken goods of every shop and decide about them.
    CheckBroken "can_check_broken" false,
    /// See what their shop owes suppliers, and pay it.
    PaySuppliers "can_pay_suppliers" false,
    /// Replace or void anyone's vouchers in their shop from today and the three days before, and
    /// answer who asks for a correction of a sale in any shop where they work.
    FixRecentVouchers "can_fix_recent_vouchers" false,
    /// Count the drawer at the end of the day.
    CloseDay "can_close_day" true,
    /// Write down cash that went to another shop or the owner, or came from the owner.
    MoveCash "can_move_cash" false,
    /// See who works in their shop and when, answer who asks to leave, and correct it.
    ManagePeople "can_manage_people" false,
    /// Scan badges when people come and leave.
    RecordAttendance "can_record_attendance" true,
    /// Write down goods that came in, and goods that still have to go to a customer.
    ReceiveGoods "can_receive_goods" true,
    /// Write down what customers ordered, who prepares it, and who brings it to them.
    HandleOrders "can_handle_orders" true,
    /// Count goods on the shelf and write down what differs.
    CheckStock "can_check_stock" true,
    /// Add bank statements and see which electronic payments of every shop came in.
    CheckBank "can_check_bank" false,
}

/// Apps that do not know these yet leave them out when they change an account.
const NEWER: [Right; 2] = [Right::SeeLedger, Right::ChangeSlip];

/// The rights as database columns, in a fixed order.
pub static COLUMNS: LazyLock<String> = LazyLock::new(|| names().collect::<Vec<_>>().join(", "));

pub fn names() -> impl Iterator<Item = &'static str> {
    ALL.iter().map(|(_, name, _)| *name)
}

/// The rights that a change of an account must name.
pub fn required() -> impl Iterator<Item = &'static str> {
    let old = ALL.iter().filter(|(right, _, _)| !NEWER.contains(right));
    old.map(|(_, name, _)| *name)
}

impl Right {
    pub fn name(self) -> &'static str {
        ALL[self as usize].1
    }
}

#[derive(Clone)]
pub struct Rights(Vec<bool>);

impl Rights {
    pub fn every() -> Self {
        Self(vec![true; ALL.len()])
    }

    pub fn only(rights: &[Right]) -> Self {
        Self(
            ALL.iter()
                .map(|(right, ..)| rights.contains(right))
                .collect(),
        )
    }

    /// Reads `COLUMNS`, starting at column `first`.
    pub fn from_row(row: &Row, first: usize) -> db::Result<Self> {
        (first..first + ALL.len())
            .map(|index| row.get(index))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Takes the rights out of a request. Any that are left out get the default.
    pub fn take_from(fields: &mut Map<String, Value>) -> ApiResult<Self> {
        ALL.iter()
            .map(|(_, name, default)| match fields.remove(*name) {
                None => Ok(*default),
                Some(value) => value.as_bool().ok_or_else(|| {
                    ApiError::invalid("invalid_request")
                        .with(json!(format!("{name}: true or false")))
                }),
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Leaves those as they were `before` that the request does not name.
    pub fn keep_unnamed(&mut self, named: &[Right], before: &Self) {
        for right in NEWER.iter().filter(|right| !named.contains(right)) {
            self.0[*right as usize] = before.has(*right);
        }
    }

    /// Which of the newer rights a request names.
    pub fn named_in(body: &Value) -> Vec<Right> {
        let named = |right: &Right| body.get(right.name()).is_some();
        NEWER.into_iter().filter(named).collect()
    }

    pub fn has(&self, right: Right) -> bool {
        self.0[right as usize]
    }

    pub fn give(&mut self, rights: &[Right]) {
        for right in rights {
            self.0[*right as usize] = true;
        }
    }

    pub fn take_away(&mut self, rights: &[Right]) {
        for right in rights {
            self.0[*right as usize] = false;
        }
    }

    pub fn values(&self) -> &[bool] {
        &self.0
    }

    pub fn show(&self, target: &mut Value) {
        for (name, value) in names().zip(&self.0) {
            target[name] = json!(value);
        }
    }
}
