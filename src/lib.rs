mod activity;
pub mod admin;
mod agents;
mod ahead;
mod arrivals;
mod assorted;
mod auth;
mod badge;
mod bank;
mod beside;
mod broken;
mod carried;
mod cash;
mod catalog;
mod clock;
mod connect;
mod copies;
mod corrections;
mod costs;
mod customer_groups;
mod db;
mod debts;
mod error;
mod estimates;
mod guesses;
mod history;
mod late_entries;
mod late_scans;
mod layers;
#[cfg(test)]
mod layers_every_case;
mod likely;
mod links;
mod money;
mod moves;
mod new_books;
mod noted_payments;
mod offline;
mod old_debts;
mod old_records;
mod old_sales;
pub mod ops;
mod orders;
mod parked;
mod parties;
mod payment_groups;
mod people;
mod phones;
pub mod photo_copies;
mod photos;
mod price_list;
mod product_groups;
mod products;
#[cfg(kani)]
mod proofs;
mod purchase_returns;
mod purchases;
mod reports;
mod rights;
mod running_out;
mod sales;
mod sellers;
mod sent;
pub mod serve;
mod short_names;
pub mod standby;
mod steps;
mod stock;
mod stock_checks;
mod suppliers;
mod text;
mod together;
mod transfers;
mod unflushed;
pub mod upgrades;
mod voids;
mod vouchers;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{DefaultBodyLimit, State};
use axum::middleware::{from_fn, from_fn_with_state, map_response};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::error::ApiResult;

pub use error::ApiError;

/// A server that needs longer than this to say that it is there cannot serve anyone.
const HEALTH: Duration = Duration::from_secs(2);

/// Each connection to the database needs one while it works, so that nobody waits for a thread
/// instead. The others check passwords, shrink photos and look after the copy of the database.
pub const THREADS: usize = db::CONNECTIONS + 4;

pub use db::SCHEMA_VERSION;
pub use old_sales::Side;

#[derive(Clone)]
pub struct App {
    db: db::Db,
    catalog: Arc<catalog::Catalog>,
    copies: Arc<copies::Copies>,
    /// Where they wait for the next start. Without it, every computer then fetches all again.
    copies_file: Option<Arc<Path>>,
    password_turn: Arc<Semaphore>,
    guesses: Arc<guesses::Guesses>,
    badges: Arc<badge::Challenges>,
    lookups: Arc<guesses::Lookups>,
    /// Checked when a username does not exist, so both cases take equally long.
    decoy_hash: Arc<str>,
    /// Few assistants look things up at once, so that a till never waits for them.
    assistants: Arc<Semaphore>,
    /// Where the internet finds this server. Without it, no assistant can sign in.
    address: Option<Arc<str>>,
    /// The hash of the key that the courier has. See `beside`.
    courier: Option<Arc<str>>,
    /// One long order is matched at a time, so that a scan never waits for them.
    order_turn: Arc<Semaphore>,
    /// Old stock movements are added up for one product at a time. See `moves`.
    adding_up: Arc<Semaphore>,
    photos_arriving: Arc<Semaphore>,
    photos_from: photos::Senders,
    photo_turn: Arc<Semaphore>,
}

impl App {
    /// Opens a database that must have its tables already. An empty one means a wrong address
    /// or a failed restore, and starting with no shops would hide that.
    pub fn open_existing(address: &str) -> Result<Self, String> {
        db::apart(|| db::prepare(address, false).map(drop))?;
        Self::over(address)
    }

    /// Opens a database, creating its tables if it is empty.
    pub fn open(address: &str) -> Result<Self, String> {
        db::apart(|| db::prepare(address, true).map(drop))?;
        Self::over(address)
    }

    /// For a command that runs beside the server. See `Db::for_job`.
    pub fn for_job(mut self, address: &str) -> Self {
        self.db = db::Db::for_job(address);
        self
    }

    /// Says that the internet finds this server here, such as `https://shop.example.com`.
    pub fn found_at(mut self, address: &str) -> Self {
        self.address = Some(address.trim_end_matches('/').into());
        self
    }

    /// Lets a courier in whose key has this SHA-256. See `beside`.
    pub fn with_courier(mut self, key_hash: &str) -> Self {
        self.courier = Some(key_hash.trim().to_lowercase().into());
        self
    }

    /// Call it when the server starts, before anybody can ask.
    pub async fn begin(&self) -> Result<(), String> {
        beside::unsure(self).await
    }

    /// Names a folder that only this server's user can read, for what the next start goes on with.
    pub fn kept_in(mut self, folder: &Path) -> Self {
        self.copies_file = Some(folder.join("copies").into());
        self
    }

    /// Call it when the server stops. If it does not work, the next start only has more to send.
    pub async fn put_down(&self) {
        if let Some(file) = &self.copies_file
            && let Err(error) = self.copies.put_down(file).await
        {
            eprintln!(
                "cannot keep the shops' copies in {}: {error}",
                file.display()
            );
        }
    }

    fn over(address: &str) -> Result<Self, String> {
        let decoy =
            auth::hash_password("no account has this").map_err(|error| error.code.to_owned())?;
        Ok(Self {
            db: db::Db::open(address),
            catalog: Arc::default(),
            copies: Arc::new(copies::Copies::new().map_err(|error| error.to_string())?),
            copies_file: None,
            password_turn: Arc::new(Semaphore::new(1)),
            guesses: Arc::default(),
            badges: Arc::default(),
            lookups: Arc::default(),
            decoy_hash: decoy.into(),
            assistants: Arc::new(Semaphore::new(agents::AT_ONCE)),
            address: None,
            courier: None,
            order_turn: Arc::new(Semaphore::new(1)),
            adding_up: Arc::new(Semaphore::new(1)),
            photos_arriving: Arc::new(Semaphore::new(photos::ARRIVING)),
            photos_from: photos::Senders::default(),
            photo_turn: Arc::new(Semaphore::new(1)),
        })
    }
}

/// What an app can rely on. Goes up by one with every change of a request or an answer that a newer
/// app needs. An app only updates itself once the server in use offers what it needs.
pub const API: u32 = 53;
/// Apps that were written for less than this are refused. While shops use the app, they must go on
/// working, so raise this only when none of them runs such an app any more.
pub const OLDEST: u32 = 3;

pub fn router(app: App) -> Router {
    let shops = everything(app.clone());
    // Tools ask the same routes as the apps do, so they meet the same rules.
    let assistants = Router::new()
        .route("/mcp", post(agents::answer))
        .layer(axum::Extension(shops.clone()))
        .layer(DefaultBodyLimit::max(64 * 1024));
    // Not one of the routes above, so it cannot be asked by a tool, nor by itself.
    let together = Router::new()
        .route("/together", post(together::answer))
        .layer(axum::Extension(together::Routes::new(questions(&app))))
        .layer(DefaultBodyLimit::max(64 * 1024));
    // Strangers may write here, so there is little to read, and nothing without an address.
    let sign_in = Router::new()
        .route("/authorize", get(connect::page).post(connect::allow))
        .route("/token", post(connect::token))
        .route(
            "/.well-known/oauth-protected-resource",
            get(connect::resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(connect::resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(connect::server),
        )
        .layer(DefaultBodyLimit::max(8 * 1024))
        .layer(from_fn_with_state(app.clone(), connect::only_with_address));
    let others = assistants
        .merge(sign_in)
        .merge(together)
        .merge(courier())
        .layer(from_fn(serve::body_in_time))
        .with_state(app);
    shops.merge(others).layer(map_response(error::always_json))
}

fn everything(app: App) -> Router {
    Router::new()
        .route("/health", get(health))
        .merge(assistants())
        .merge(work())
        .layer(from_fn(serve::body_in_time))
        .layer(DefaultBodyLimit::max(serve::MAX_BODY))
        .merge(pictures())
        .layer(map_response(error::always_json))
        .with_state(app)
}

/// What can be asked together with others: all that answers in JSON, but not what the owner lets
/// assistants do.
fn questions(app: &App) -> Router {
    work()
        .layer(map_response(error::always_json))
        .with_state(app.clone())
}

/// What the shops' apps work with, except photos.
fn work() -> Router<App> {
    Router::new()
        .merge(accounts())
        .merge(masters())
        .merge(selling())
        .merge(buying())
        .merge(set_aside())
        .merge(mending())
        .merge(money_out_and_reports())
        .merge(drawer())
        .merge(everyday_work())
        .merge(checking_the_bank())
        .merge(orders_and_deliveries())
        .merge(checking_the_shelves())
}

/// Photos are larger than anything else, so they get more room and more time.
fn pictures() -> Router<App> {
    Router::new()
        .route("/photos", get(photos::list).post(photos::add))
        .route("/photos/recent", get(photos::recent))
        .route("/photos/counts", get(photos::counts))
        .route("/photos/{id}", get(photos::whole).delete(photos::remove))
        .route("/photos/{id}/small", get(photos::small))
        .route(
            "/products/{id}/photos/{photo}/first",
            put(photos::make_first),
        )
        .layer(from_fn(serve::photo_in_time))
        .layer(DefaultBodyLimit::max(photos::MAX_PHOTO))
}

/// Says whether this server can serve the shops, and in which reign. If two servers say so,
/// the one with the higher number is right, and the other has not noticed yet.
async fn health(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    match timeout(HEALTH, app.db.look_up(|db| Ok(db::reign(db)?))).await {
        Ok(reign) => {
            let headers = [
                ("reign", reign?.to_string()),
                ("api", API.to_string()),
                ("oldest", OLDEST.to_string()),
            ];
            Ok((headers, "ok"))
        }
        Err(_) => Err(ApiError::busy()),
    }
}

fn accounts() -> Router<App> {
    Router::new()
        // Open to strangers, so it takes no more than a name and a password.
        .route(
            "/login",
            post(auth::login).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/badge-login/begin",
            post(badge::begin).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/badge-login/verify", post(badge::verify))
        .route("/sides", get(beside::sides).put(beside::set_sides))
        .route("/sides/stop", post(beside::stop))
        .route("/sides/heard", post(beside::heard))
        .route("/outbox/again", post(beside::again))
        .route("/copied", post(beside::copied))
        .route("/phones", get(phones::list).post(phones::add))
        .route("/phones/{id}/code", post(phones::new_code))
        .route("/phones/{id}/end", post(phones::end))
        // Open to strangers too.
        .route(
            "/phones/enroll",
            post(phones::begin).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/logout", post(auth::logout))
        .route("/switch-shop", post(auth::switch_shop))
        .route("/me", get(auth::me))
        .route("/password", put(admin::set_password))
        .route("/shops", get(admin::list_shops).post(admin::create_shop))
        .route("/shops/{id}", put(admin::update_shop))
        .route("/shops/{id}/slip", put(admin::update_slip))
        .route(
            "/staff",
            get(admin::list_staff)
                .post(admin::create_staff)
                .put(admin::update_staff),
        )
}

/// Only for the courier, so nobody asks these together with others.
fn courier() -> Router<App> {
    Router::new()
        .route("/outbox", get(beside::outbox))
        .route("/outbox/told", post(beside::told))
        .route("/outbox/photos/{id}", get(beside::photo))
        .layer(DefaultBodyLimit::max(64 * 1024))
}

/// What the owner lets AI assistants do.
fn assistants() -> Router<App> {
    Router::new()
        .route("/agents", get(agents::list).post(agents::create))
        .route("/agents/{id}/end", post(agents::end))
        .route("/agents/{id}/calls", get(agents::calls))
}

fn masters() -> Router<App> {
    Router::new()
        .route(
            "/parties/{kind}",
            get(parties::search).post(parties::create),
        )
        .route(
            "/parties/{kind}/{id}",
            get(parties::for_history).put(parties::update),
        )
        .route("/products", get(products::search).post(products::create))
        .route("/copy", get(copies::changes))
        .route("/products/choices", get(products::choices))
        .route("/products/likely", post(products::likely))
        .route(
            "/product-groups",
            get(product_groups::list).post(product_groups::create),
        )
        .route(
            "/product-groups/{id}",
            put(product_groups::update).delete(product_groups::delete),
        )
        .route("/product-subgroups", post(product_groups::create_subgroup))
        .route(
            "/product-subgroups/{id}",
            put(product_groups::update_subgroup).delete(product_groups::delete_subgroup),
        )
        .route(
            "/short-names",
            get(short_names::list).post(short_names::add),
        )
        .route("/short-names/{id}", put(short_names::update))
        .route("/products/{id}", get(products::show).put(products::update))
        .route(
            "/products/{id}/prices",
            get(products::price_history).put(products::change_prices),
        )
        .route("/price-list", get(price_list::list))
        .route("/price-list/typed", post(price_list::typed))
        .route("/price-list/preview", post(price_list::preview))
        .route("/price-list/changes", post(price_list::change))
        .route(
            "/price-list/copies",
            get(price_list::copies).post(price_list::keep_copy),
        )
        .route("/price-list/suppliers", get(sellers::list))
        .route("/price-list/sellers", post(sellers::say))
        .route("/products/{id}/cost", get(price_list::cost))
        .route("/products/{id}/link", put(links::update))
        .route("/products/{id}/moves", get(moves::list))
        .route("/products/{id}/ledger", get(moves::ledger))
        .route("/stock-ledger", get(moves::ledgers))
        .route("/products/{id}/recent-sales", get(sales::recent_of_product))
        .route("/products/{id}/stock", get(products::stock_everywhere))
        .route("/stock-below-zero", get(products::below_zero))
        .route(
            "/stock-adjustments",
            get(admin::stock_adjustments).post(admin::adjust_stock),
        )
        .route(
            "/products/{id}/recent-purchases",
            get(history::recent_purchases),
        )
        .route("/next-numbers", get(vouchers::next_numbers))
        .route("/transfers", get(transfers::list).post(transfers::create))
        .route("/transfers/{id}", get(transfers::show))
        .route("/transfers/{id}/count", post(transfers::count))
        .route("/transfers/{id}/correct", post(transfers::correct))
        .route("/transfers/{id}/settle", post(transfers::settle))
}

fn selling() -> Router<App> {
    Router::new()
        .route("/sales", get(sales::list).post(sales::create))
        .route("/sales/{id}", get(sales::show))
        .route("/sales/by-number/{number}", get(sales::find_for_return))
        .route("/sales/{id}/receipts", post(sales::pay))
        .route("/customers/{id}/unpaid", get(debts::unpaid))
        .route("/customers/{id}/due", get(debts::due))
        .route("/customers/{id}/receipts", post(debts::pay))
        .route("/customers/{id}/ahead", get(ahead::show))
        .route("/customers/{id}/paybacks", post(ahead::pay_back))
        .route("/old-ahead", post(ahead::set_from_before))
        .route("/customers/{id}/products/{product}", get(debts::bought))
        .route("/old-debts", get(old_debts::list).post(old_debts::create))
        .route("/old-debts/{id}/correct", post(old_debts::correct))
        .route(
            "/old-supplier-debts",
            get(old_debts::list_supplier).post(old_debts::create_supplier),
        )
        .route(
            "/old-supplier-debts/{id}/correct",
            post(old_debts::correct_supplier),
        )
        .route("/offline-pass", post(offline::pass))
        .route("/offline-sales", get(offline::list).post(offline::record))
        .route("/offline-sales/{id}/seen", post(offline::seen))
        .route("/offline-missing", get(offline::missing))
        .route(
            "/offline-missing/{pass_id}/seen",
            post(offline::missing_seen),
        )
        .route("/receipts", get(history::receipts))
        .route(
            "/payment-groups",
            get(payment_groups::list).post(payment_groups::ask),
        )
        .route("/payment-groups/{id}", get(payment_groups::show))
        .route("/payment-groups/{id}/ask", post(payment_groups::again))
        .route("/payment-groups/{id}/answer", post(payment_groups::answer))
        .route(
            "/payment-groups/{id}/withdraw",
            post(payment_groups::withdraw),
        )
        .route(
            "/payment-groups/{id}/release",
            post(payment_groups::release),
        )
        .route(
            "/payment-groups/{id}/match",
            post(payment_groups::bank_match),
        )
        .route("/receipts/{id}/void", post(voids::receipt))
        .route("/returns", get(history::returns).post(sales::give_back))
        .route("/returns/{id}", get(history::show_return))
        .route("/broken", get(broken::waiting))
        .route("/broken/checked", get(broken::checked))
        .route("/broken/{id}/check", post(broken::check))
}

/// Staff ask for a change of a sale, and somebody trusted answers.
fn mending() -> Router<App> {
    Router::new()
        .route(
            "/corrections",
            get(corrections::list).post(corrections::ask),
        )
        .route("/corrections/{id}", get(corrections::show))
        .route("/corrections/{id}/approve", post(corrections::approve))
        .route("/corrections/{id}/refuse", post(corrections::refuse))
        .route("/corrections/{id}/withdraw", post(corrections::withdraw))
        .route("/not-found-goods", get(corrections::not_found))
}

fn set_aside() -> Router<App> {
    Router::new()
        .route("/parked", get(parked::list).post(parked::create))
        .route("/parked/{id}", put(parked::update).delete(parked::delete))
}

fn buying() -> Router<App> {
    Router::new()
        .route(
            "/purchases",
            get(history::purchases).post(purchases::create),
        )
        .route("/purchases/preview", post(purchases::preview))
        .route("/purchases/{id}", get(history::show_purchase))
        .route("/purchases/{id}/void", post(voids::purchase))
        .route("/purchases/{id}/payments", post(suppliers::pay))
        .route("/suppliers/{id}/unpaid", get(suppliers::unpaid))
        .route("/suppliers/{id}/open-returns", get(suppliers::open_returns))
        .route("/supplier-payments", get(history::supplier_payments))
        .route(
            "/supplier-payments/{id}/void",
            post(voids::supplier_payment),
        )
        .route(
            "/purchase-returns",
            get(purchase_returns::list).post(purchase_returns::create),
        )
        .route("/purchase-returns/{id}", get(purchase_returns::show))
        .route(
            "/purchase-returns/{id}/receive",
            post(purchase_returns::receive),
        )
        .route("/purchase-returns/{id}/void", post(voids::purchase_return))
        .route("/supplier-refunds/{id}/void", post(voids::supplier_refund))
}

fn drawer() -> Router<App> {
    Router::new()
        .route(
            "/payment-methods",
            get(cash::methods).post(cash::add_method),
        )
        .route("/payment-methods/{id}", put(cash::update_method))
        .route("/cash-moves", get(cash::cash_moves).post(cash::move_cash))
        .route("/cash-moves/{id}/void", post(voids::cash_move))
        .route("/box", get(cash::small_box))
        .route("/cash-counts", post(cash::count))
        .route("/cash-counts/accept", post(cash::accept))
        .route("/cash-day", get(cash::day))
        .route("/cash-days", get(cash::days))
}

fn money_out_and_reports() -> Router<App> {
    Router::new()
        .route(
            "/expenses",
            get(history::expenses).post(reports::add_expense),
        )
        .route("/late-entries", get(late_entries::list))
        .route("/late-entries/{id}/answer", post(late_entries::answer))
        .route("/expenses/categories", get(reports::categories))
        .route("/expenses/{id}/void", post(voids::expense))
        .route("/voids", get(voids::list))
        .route("/activity", get(activity::list))
        .route("/activity/accounts", get(activity::accounts))
        .route("/reports/today", get(reports::today))
        .route("/reports/profit", get(reports::profit))
        .route("/reports/sales-profit", get(reports::sales_profit))
        .route("/reports/debts", get(reports::debts))
        .route("/reports/running-out", get(running_out::list))
        .route("/reports/ahead", get(ahead::list))
        .route("/old-records", get(old_records::list))
        .route("/old-records/totals", get(old_records::totals))
        .route("/old-records/{id}", get(old_records::show))
        .route("/old-purchases", get(old_sales::list_bought))
        .route("/old-purchases/totals", get(old_sales::totals_bought))
        .route("/old-purchases/{id}", get(old_sales::show_bought))
        .route("/old-sales", get(old_sales::list))
        .route("/old-sales/totals", get(old_sales::totals))
        .route("/old-sales/{id}", get(old_sales::show))
        .route("/reports/supplier-debts", get(suppliers::debts))
}

/// What people do in the shops beside vouchers.
fn everyday_work() -> Router<App> {
    Router::new()
        .route("/salespeople", get(people::salespeople))
        .route("/people", get(people::list).post(people::create))
        .route("/people/{id}", put(people::update))
        .route(
            "/people/{id}/badge",
            post(people::new_badge).put(people::use_card),
        )
        .route("/people/{id}/attendance", get(people::of_person))
        .route(
            "/shops/{id}/hours",
            get(people::hours).put(people::set_hours),
        )
        .route("/attendance", get(people::day).put(people::correct))
        .route("/attendance/today", get(people::today))
        .route("/attendance/look", post(people::look))
        .route("/attendance/scan", post(people::scan))
        .route(
            "/attendance/late",
            get(late_scans::list).post(late_scans::add),
        )
        .route("/attendance/late/{id}/answer", post(late_scans::answer))
        .route("/attendance/days", get(people::days))
        .route("/attendance/waiting", get(people::waiting))
        .route("/attendance/absences", post(people::add_absences))
        .route("/attendance/summary", get(people::summary))
        .route("/attendance/{id}/answer", post(people::answer))
        .route("/arrivals", get(arrivals::arrivals).post(arrivals::arrive))
        .route("/arrivals/{id}/purchase", put(arrivals::entered))
        .route("/arrivals/{id}/cancel", post(arrivals::cancel_arrival))
        .route("/owed-goods", get(arrivals::owed).post(arrivals::owe))
        .route("/owed-goods/{id}", put(arrivals::change_owed))
        .route("/owed-goods/{id}/deliver", post(arrivals::deliver))
        .route("/owed-goods/{id}/cancel", post(arrivals::cancel_owed))
}

/// Preparing what customers ordered and bringing it to them.
fn orders_and_deliveries() -> Router<App> {
    Router::new()
        .route("/orders", get(orders::list).post(orders::create))
        .route("/orders/{id}", get(orders::show).put(orders::change))
        .route("/orders/{id}/start", post(orders::start))
        .route("/orders/{id}/finish", post(orders::finish))
        .route("/orders/{id}/back", post(orders::send_back))
        .route("/orders/{id}/collected", post(orders::collected))
        .route("/orders/{id}/cancel", post(orders::cancel))
        .route("/orders/{id}/settled", post(sent::settle))
        .route("/customers/{id}/missed", get(sent::missed))
        .route(
            "/customer-groups",
            get(customer_groups::list).post(customer_groups::create),
        )
        .route(
            "/customer-groups/{id}",
            get(customer_groups::show).put(customer_groups::update),
        )
        .route(
            "/customer-groups/{id}/members",
            post(customer_groups::change_members),
        )
        .route("/new-books", get(new_books::list).post(new_books::create))
        .route(
            "/new-books/{id}",
            get(new_books::show).put(new_books::update),
        )
        .route("/new-books/{id}/close", post(new_books::close))
        .route(
            "/new-books/{id}/customers",
            post(new_books::choose_customers),
        )
        .route(
            "/new-books/{id}/customers/remove",
            post(new_books::remove_customers),
        )
        .route("/new-books/{id}/told", post(new_books::told))
        .route(
            "/new-books/{id}/customers/{customer_id}/answer",
            post(new_books::answer),
        )
        .route("/new-books/{id}/orders", post(new_books::make_orders))
        .route("/order-work", get(orders::work))
        .route("/assorted", get(assorted::suggest))
        .route("/products/lately", get(assorted::lately))
        .route(
            "/deliveries",
            get(orders::deliveries).post(orders::send_out),
        )
        .route("/deliveries/{id}/deliver", post(orders::deliver))
        .route("/deliveries/{id}/cancel", post(orders::cancel_delivery))
        .route("/sales/{id}/steps", post(steps::mark))
        .route("/sale-steps/{id}/take-back", post(steps::take_back))
}

/// Counting goods on the shelf, and what the owner says about differences.
fn checking_the_shelves() -> Router<App> {
    Router::new()
        .route(
            "/stock-checks",
            get(stock_checks::list).post(stock_checks::create),
        )
        .route(
            "/stock-check-lines/{id}/correct",
            post(stock_checks::correct),
        )
        .route("/stock-check-lines/{id}/accept", post(stock_checks::accept))
}

/// Finding electronic payments in the bank's statements.
fn checking_the_bank() -> Router<App> {
    Router::new()
        .route(
            "/noted-payments",
            get(noted_payments::list).post(noted_payments::record),
        )
        .route("/noted-payments/{id}", get(noted_payments::show))
        .route("/noted-payments/{id}/void", post(noted_payments::void))
        .route(
            "/bank-accounts",
            get(bank::accounts).post(bank::add_account),
        )
        .route("/bank-accounts/{id}", put(bank::change_account))
        .route(
            "/bank-statements",
            get(bank::statements).post(bank::add_statement),
        )
        .route("/bank-statements/{id}/undo", post(bank::undo_statement))
        .route("/bank-days", get(bank::days))
        .route("/bank-day", get(bank::day))
        .route("/receipts/{id}/likely-lines", get(bank::likely))
        .route(
            "/bank-matches",
            get(bank::matches).post(bank::match_by_hand),
        )
        .route("/bank-matches/find", post(bank::find_again))
        .route("/bank-matches/{id}/undo", post(bank::undo_match))
}
