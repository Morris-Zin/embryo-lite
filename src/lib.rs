pub mod admin;
mod auth;
mod clock;
mod db;
mod error;
mod history;
mod money;
pub mod ops;
mod parties;
mod products;
mod purchases;
mod reports;
mod sales;
mod voids;
mod vouchers;

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post, put};
use tokio::sync::Semaphore;

pub use error::ApiError;

#[derive(Clone)]
pub struct App {
    db: db::Db,
    logins: Arc<Semaphore>,
    /// Checked when a username does not exist, so both cases take equally long.
    decoy_hash: Arc<str>,
}

impl App {
    pub fn open(path: &Path) -> Result<Self, String> {
        let db = db::Db::open(path).map_err(|error| error.to_string())?;
        let decoy =
            auth::hash_password("no account has this").map_err(|error| error.code.to_owned())?;
        Ok(Self {
            db,
            logins: Arc::new(Semaphore::new(1)),
            decoy_hash: decoy.into(),
        })
    }
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/health", get(async || "ok"))
        .merge(accounts())
        .merge(masters())
        .merge(selling())
        .merge(buying())
        .merge(money_out_and_reports())
        .layer(DefaultBodyLimit::max(256 * 1024))
        .with_state(app)
}

fn accounts() -> Router<App> {
    Router::new()
        .route("/login", post(auth::login))
        .route("/logout", post(auth::logout))
        .route("/me", get(auth::me))
        .route("/password", put(admin::set_password))
        .route("/shops", get(admin::list_shops).post(admin::create_shop))
        .route("/shops/{id}", put(admin::update_shop))
        .route(
            "/staff",
            get(admin::list_staff)
                .post(admin::create_staff)
                .put(admin::update_staff),
        )
}

fn masters() -> Router<App> {
    Router::new()
        .route(
            "/parties/{kind}",
            get(parties::search).post(parties::create),
        )
        .route("/parties/{kind}/{id}", put(parties::update))
        .route("/products", get(products::search).post(products::create))
        .route("/products/{id}", put(products::update))
        .route(
            "/products/{id}/prices",
            get(products::price_history).put(products::change_prices),
        )
        .route("/products/{id}/stock", get(products::stock_everywhere))
        .route("/stock-adjustments", post(admin::adjust_stock))
}

fn selling() -> Router<App> {
    Router::new()
        .route("/sales", get(sales::list).post(sales::create))
        .route("/sales/{id}", get(sales::show))
        .route("/sales/{id}/receipts", post(sales::pay))
        .route("/customers/{id}/unpaid", get(sales::unpaid))
        .route("/receipts", get(history::receipts))
        .route("/returns", get(history::returns).post(sales::give_back))
        .route("/returns/{id}", get(history::show_return))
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
}

fn money_out_and_reports() -> Router<App> {
    Router::new()
        .route(
            "/expenses",
            get(history::expenses).post(reports::add_expense),
        )
        .route("/expenses/{id}/void", post(voids::expense))
        .route("/reports/today", get(reports::today))
        .route("/reports/profit", get(reports::profit))
}
