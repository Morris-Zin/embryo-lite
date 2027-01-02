//! The PostgreSQL database: its connections, transactions and queries.
//!
//! Work runs on plain blocking threads, one connection each. A voucher is one transaction,
//! and `lock` says what it may not share with others.
//!
//! Asking the database costs more than most answers, so statements whose answer nobody needs
//! at once (`later`) travel together with the next one that does.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::io;
use std::panic::resume_unwind;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use time::{Date, macros::date};
use tokio::runtime::{self, Runtime};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::private::BytesMut;
use tokio_postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{Client, Config, NoTls, Statement, config::TargetSessionAttrs};

use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::unflushed::Unflushed;

pub const SCHEMA_VERSION: i64 = 51;

/// Vouchers saved at the same time. Fewer keep two processor cores and the disk busy, but on a
/// busy day several wait for goods that another voucher is just taking, and they must not keep a
/// badge scan or an expense waiting too.
const WRITERS: usize = 14;
/// Kept apart from the writers, so that a scan never waits behind vouchers.
const READERS: usize = 4;
/// Apart again, because every request, also a sale, looks up who sent it.
const LOOKUPS: usize = 2;
/// And again, because a report can take long.
const REPORTS: usize = 2;
/// And again, because someone who writes an order asks for a list with every word, and four of
/// those at once would hold up every scan. Not together with the reports, because that is where
/// the copies on the shops' computers come from.
const LISTS: usize = 2;
/// And again, because a page of photos asks for dozens at once.
const PHOTOS: usize = 2;
/// All together. PostgreSQL allows 40 (deploy/embryo.conf) and keeps 3 of them for itself. The
/// backup, `check` and whoever looks at the database need some too.
pub const CONNECTIONS: usize = WRITERS + READERS + LOOKUPS + REPORTS + LISTS + PHOTOS;
const _: () = assert!(CONNECTIONS <= 30);
/// How long a request waits for a database that is not there.
const RESTART: Duration = Duration::from_secs(5);
/// How long a request waits for its turn.
const PATIENCE: Duration = Duration::from_secs(6);
/// How often a voucher is tried again after it got in the way of another one.
const TRIES: usize = 10;

type BoxedError = Box<dyn StdError + Sync + Send>;

#[derive(Debug)]
pub enum Error {
    /// A row that had to be there was not.
    NoRow,
    /// A value could not be sent, or a connection could not be prepared.
    Value(BoxedError),
    Database(tokio_postgres::Error),
}

impl From<tokio_postgres::Error> for Error {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NoRow => f.write_str("no row found"),
            Self::Value(error) => write!(f, "{error}"),
            Self::Database(error) => match error.as_db_error() {
                Some(told) => write!(f, "{} ({})", told.message(), told.code().code()),
                None => write!(f, "{error}"),
            },
        }
    }
}

impl Error {
    pub fn is_missing_reference(&self) -> bool {
        // A name that is looked up inside a statement gives nothing if it does not exist.
        matches!(
            self.state(),
            Some(&SqlState::FOREIGN_KEY_VIOLATION | &SqlState::NOT_NULL_VIOLATION)
        )
    }

    /// The field that has a value another row already has.
    pub fn repeated_field(&self) -> Option<&str> {
        let Self::Database(error) = self else {
            return None;
        };
        let told = error.as_db_error()?;
        if *told.code() != SqlState::UNIQUE_VIOLATION {
            return None;
        }
        // PostgreSQL names such an index after the table and the field: shops_code_key.
        let index = told.constraint()?.strip_suffix("_key")?;
        index.strip_prefix(told.table()?)?.strip_prefix('_')
    }

    /// True when trying again can work, because two vouchers waited for each other.
    pub fn is_clash(&self) -> bool {
        [
            Some(&SqlState::T_R_DEADLOCK_DETECTED),
            Some(&SqlState::T_R_SERIALIZATION_FAILURE),
        ]
        .contains(&self.state())
    }

    /// The work belongs to the other program. See `goes_along` in work.sql.
    pub fn is_other_side(&self) -> bool {
        self.state().is_some_and(|state| state.code() == "EL001")
    }

    /// Text with a character that PostgreSQL cannot store, such as an empty byte.
    pub fn is_bad_text(&self) -> bool {
        self.state() == Some(&SqlState::CHARACTER_NOT_IN_REPERTOIRE)
    }

    fn state(&self) -> Option<&SqlState> {
        match self {
            Self::Database(error) => error.code(),
            Self::NoRow | Self::Value(_) => None,
        }
    }

    /// True when the database is starting, stopping or gone, or took too long to answer.
    /// Nothing is wrong with the request then, and it can be sent again.
    pub fn is_unavailable(&self) -> bool {
        let Self::Database(error) = self else {
            return false;
        };
        match error.code() {
            Some(code) => [
                SqlState::ADMIN_SHUTDOWN,
                SqlState::CRASH_SHUTDOWN,
                SqlState::CANNOT_CONNECT_NOW,
                SqlState::TOO_MANY_CONNECTIONS,
                SqlState::QUERY_CANCELED,
                SqlState::LOCK_NOT_AVAILABLE,
                SqlState::IDLE_IN_TRANSACTION_SESSION_TIMEOUT,
            ]
            .contains(code),
            // The database refused nothing, so the connection broke or was never made.
            None => {
                error.is_closed()
                    || error
                        .source()
                        .is_some_and(|source| source.is::<io::Error>())
            }
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A value sent to the database. Dates are text in the program and dates in the tables.
pub trait Param: Sync {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError>;
}

impl Param for i64 {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        match *ty {
            Type::INT4 => i32::try_from(*self)?.to_sql_checked(ty, out),
            _ => self.to_sql_checked(ty, out),
        }
    }
}

impl Param for str {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        match *ty {
            Type::DATE => {
                let day = clock::parse(self).ok_or("not a date")?;
                let days = (day - EPOCH).whole_days();
                Param::send(&i32::try_from(days)?, &Type::INT4, out)
            }
            _ => self.to_sql_checked(ty, out),
        }
    }
}

macro_rules! sent_as_is {
    ($($ty:ty),*) => {$(
        impl Param for $ty {
            fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
                self.to_sql_checked(ty, out)
            }
        }
    )*};
}
sent_as_is!(
    i32,
    bool,
    [u8],
    [i64],
    [Option<i64>],
    [bool],
    [&str],
    [String]
);

impl Param for String {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        self.as_str().send(ty, out)
    }
}

impl<T: Sync> Param for Vec<T>
where
    [T]: Param,
{
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        self.as_slice().send(ty, out)
    }
}

impl<T: Param> Param for Option<T> {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        match self {
            Some(value) => value.send(ty, out),
            None => Ok(IsNull::Yes),
        }
    }
}

impl<T: Param + ?Sized> Param for &T {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        (**self).send(ty, out)
    }
}

/// Lets the driver send a `Param`.
struct Sent<'a>(&'a dyn Param);

impl fmt::Debug for Sent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a value")
    }
}

impl ToSql for Sent<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        self.0.send(ty, out)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

/// The values for `$1`, `$2` and so on.
pub trait Params {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param>;
}

impl Params for () {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        std::iter::empty()
    }
}

impl<T: Param, const N: usize> Params for [T; N] {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        self.iter().map(|value| value as &dyn Param)
    }
}

impl<T: Param> Params for Vec<T> {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        self.iter().map(|value| value as &dyn Param)
    }
}

impl Params for &[&dyn Param] {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        self.iter().copied()
    }
}

/// Values of different types in one list.
macro_rules! params {
    ($($value:expr),* $(,)?) => { &[$(&$value as &dyn $crate::db::Param),*][..] };
}
pub(crate) use params;

const EPOCH: Date = date!(2000 - 01 - 01);

/// A value read from the database.
pub trait Column: Sized {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError>;

    fn missing() -> std::result::Result<Self, BoxedError> {
        Err("the value is empty".into())
    }
}

impl Column for i64 {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::INT8 => i64::from_sql(ty, bytes),
            Type::INT4 => i32::from_sql(ty, bytes).map(Self::from),
            // What adding up whole numbers gives.
            Type::NUMERIC => whole_number(bytes),
            _ => Err(format!("{ty} is not a whole number").into()),
        }
    }
}

impl Column for bool {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::BOOL => bool::from_sql(ty, bytes),
            _ => Err(format!("{ty} is not yes or no").into()),
        }
    }
}

impl Column for String {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::DATE => {
                let days = i32::from_sql(&Type::INT4, bytes)?;
                Ok(clock::text(EPOCH + time::Duration::days(days.into())))
            }
            _ if <&str as FromSql>::accepts(ty) => <&str>::from_sql(ty, bytes).map(str::to_owned),
            _ => Err(format!("{ty} is not text").into()),
        }
    }
}

impl Column for serde_json::Value {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::JSON => Ok(serde_json::from_slice(bytes)?),
            _ => Err(format!("{ty} is not JSON").into()),
        }
    }
}

impl Column for Vec<i64> {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::INT8_ARRAY => Self::from_sql(ty, bytes),
            _ => Err(format!("{ty} is not a list of whole numbers").into()),
        }
    }
}

impl Column for Vec<u8> {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::BYTEA => Ok(bytes.to_vec()),
            _ => Err(format!("{ty} is not a file").into()),
        }
    }
}

impl<T: Column> Column for Option<T> {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        T::read(ty, bytes).map(Some)
    }

    fn missing() -> std::result::Result<Self, BoxedError> {
        Ok(None)
    }
}

/// Reads PostgreSQL's NUMERIC: digits in base 10,000, the first one worth 10,000 to the
/// power of `weight`.
fn whole_number(bytes: &[u8]) -> std::result::Result<i64, BoxedError> {
    let refused = || BoxedError::from("not a whole number of 64 bits");
    let mut words = bytes
        .chunks_exact(2)
        .map(|pair| i16::from_be_bytes([pair[0], pair[1]]));
    let mut next = || words.next().ok_or_else(refused);
    let (count, weight, sign, _) = (next()?, next()?, next()?, next()?);
    let mut value: i128 = 0;
    for _ in 0..count {
        value = value * 10_000 + i128::from(next()?);
    }
    // Zeros at the end are left out. Fewer places than digits means some follow the point.
    let places = match count {
        0 => 0,
        _ => i32::from(weight) + 1 - i32::from(count),
    };
    let zeros = u32::try_from(places).map_err(|_| refused())?;
    let value = 10_000_i128
        .checked_pow(zeros)
        .and_then(|factor| value.checked_mul(factor))
        .ok_or_else(refused)?;
    match sign {
        0 => Ok(i64::try_from(value)?),
        0x4000 => Ok(i64::try_from(-value)?),
        _ => Err(refused()),
    }
}

/// Lets the driver read a `Column`.
struct Read<T>(T);

impl<'a, T: Column> FromSql<'a> for Read<T> {
    fn from_sql(ty: &Type, bytes: &'a [u8]) -> std::result::Result<Self, BoxedError> {
        T::read(ty, bytes).map(Self)
    }

    fn from_sql_null(_: &Type) -> std::result::Result<Self, BoxedError> {
        T::missing().map(Self)
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

pub struct Row(tokio_postgres::Row);

impl Row {
    pub fn get<T: Column>(&self, index: usize) -> Result<T> {
        Ok(self.0.try_get::<_, Read<T>>(index)?.0)
    }

    pub fn text(&self, index: usize) -> Result<&str> {
        Ok(self.0.try_get(index)?)
    }

    pub fn optional_text(&self, index: usize) -> Result<Option<&str>> {
        Ok(self.0.try_get(index)?)
    }

    /// The name and type of every column.
    pub fn columns(&self) -> impl Iterator<Item = (&str, &Type)> {
        self.0
            .columns()
            .iter()
            .map(|column| (column.name(), column.type_()))
    }
}

/// A value that is ready to travel, for statements that are sent now and answered later.
struct Packed {
    bytes: BytesMut,
    /// The end of each value in bytes. A missing end sends SQL NULL, even next to
    /// an empty string or byte array.
    ends: Vec<Option<usize>>,
}

impl Packed {
    fn all(statement: &Statement, values: &impl Params) -> Result<Self> {
        let mut bytes = BytesMut::new();
        let mut ends = Vec::with_capacity(statement.params().len());
        for (ty, value) in statement.params().iter().zip(values.each()) {
            let start = bytes.len();
            match value.send(ty, &mut bytes).map_err(Error::Value)? {
                IsNull::Yes => {
                    bytes.truncate(start);
                    ends.push(None);
                }
                IsNull::No => ends.push(Some(bytes.len())),
            }
        }
        Ok(Self { bytes, ends })
    }

    fn each(&self) -> impl ExactSizeIterator<Item = Encoded<'_>> {
        let mut start = 0;
        self.ends.iter().map(move |end| {
            Encoded(end.map(|end| {
                let part = &self.bytes[start..end];
                start = end;
                part
            }))
        })
    }
}

struct Encoded<'a>(Option<&'a [u8]>);

impl fmt::Debug for Encoded<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a value")
    }
}

impl ToSql for Encoded<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        Ok(match self.0 {
            Some(bytes) => {
                out.extend_from_slice(bytes);
                IsNull::No
            }
            None => IsNull::Yes,
        })
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

type Answer = Pin<Box<dyn Future<Output = std::result::Result<(), tokio_postgres::Error>> + Send>>;

/// One connection, usually inside a transaction.
pub struct Connection {
    address: Box<str>,
    runtime: Runtime,
    client: Arc<Client>,
    /// Statements the database has already planned, by their text.
    prepared: RefCell<HashMap<Box<str>, Statement>>,
    /// Statements that are on their way and whose answers nobody has looked at yet.
    unread: RefCell<VecDeque<Answer>>,
    /// Set once a statement failed. PostgreSQL then throws the transaction away, even if
    /// the program asks to keep it.
    failed: Cell<bool>,
    /// How many lines this request left in the activity. See `activity::told`.
    pub history_lines: Cell<usize>,
}

impl Connection {
    pub fn open(address: &str) -> Result<Self> {
        Self::open_with(address, "", false)
    }

    /// `settings` are PostgreSQL's, such as `-c lock_timeout=5s`. With `shops_only`, a standby
    /// counts as not there: nobody may be served from a copy.
    fn open_with(address: &str, settings: &str, shops_only: bool) -> Result<Self> {
        let mut config: Config = address.parse()?;
        config.application_name("embryo-lite");
        config.connect_timeout(Duration::from_secs(5));
        if !settings.is_empty() {
            let given = config.get_options().unwrap_or_default();
            config.options(format!("{given} {settings}"));
        }
        if shops_only {
            config.target_session_attrs(TargetSessionAttrs::ReadWrite);
        }
        let runtime = runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| Error::Value(error.into()))?;
        let (client, connection) = runtime.block_on(config.connect(NoTls))?;
        // It only moves while a statement is waited for, and ends when the client is gone.
        runtime.spawn(connection);
        Ok(Self {
            address: address.into(),
            runtime,
            client: Arc::new(client),
            prepared: RefCell::default(),
            unread: RefCell::default(),
            failed: Cell::new(false),
            history_lines: Cell::new(0),
        })
    }

    /// Lets the driver send and receive what it can without waiting.
    fn turn(&self) {
        self.runtime.block_on(async {
            // First it looks at the network, then it deals with what it saw there.
            for _ in 0..2 {
                tokio::task::yield_now().await;
            }
        });
    }

    /// Looks whether the database has hung up.
    fn is_closed(&self) -> bool {
        self.turn();
        self.client.is_closed()
    }

    fn note<T>(&self, result: std::result::Result<T, tokio_postgres::Error>) -> Result<T> {
        if result.is_err() {
            self.failed.set(true);
        }
        Ok(result?)
    }

    fn prepared(&self, sql: &str) -> Result<Statement> {
        if let Some(known) = self.prepared.borrow().get(sql) {
            return Ok(known.clone());
        }
        self.settle()?;
        let statement = self.note(self.runtime.block_on(self.client.prepare(sql)))?;
        self.prepared
            .borrow_mut()
            .insert(sql.into(), statement.clone());
        Ok(statement)
    }

    /// Hands a statement to the driver without waiting for its answer.
    fn send(
        &self,
        statement: impl Future<Output = std::result::Result<(), tokio_postgres::Error>> + Send + 'static,
    ) {
        let mut answer: Answer = Box::pin(statement);
        // The driver queues a statement the first time it is polled, so this keeps the order.
        let ready = answer
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
        self.unread.borrow_mut().push_back(match ready {
            Poll::Pending => answer,
            Poll::Ready(result) => Box::pin(std::future::ready(result)),
        });
    }

    /// Reads the answers that nobody has looked at yet. The first failure counts, because
    /// it makes PostgreSQL refuse everything after it.
    fn settle(&self) -> Result<()> {
        let mut unread = self.unread.borrow_mut();
        if unread.is_empty() {
            return Ok(());
        }
        let first = self.runtime.block_on(async {
            let mut first = Ok(());
            for answer in unread.drain(..) {
                first = first.and(answer.await);
            }
            first
        });
        self.note(first)
    }

    /// Waits for `answer`, after everything that was sent before it.
    fn wait<T>(
        &self,
        answer: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        let mut answer = std::pin::pin!(answer);
        // Sent first, so that it leaves together with those before it.
        let ready = answer
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
        let before = self.settle();
        let result = match ready {
            Poll::Ready(result) => result,
            Poll::Pending => self.runtime.block_on(answer),
        };
        before?;
        self.note(result)
    }

    fn rows(&self, sql: &str, values: impl Params) -> Result<Vec<tokio_postgres::Row>> {
        let statement = self.prepared(sql)?;
        let values = values.each().map(Sent);
        self.wait(async {
            let rows = self.client.query_raw(&statement, values).await?;
            rows.try_collect().await
        })
    }

    /// Runs a statement and returns how many rows it changed.
    pub fn execute(&self, sql: &str, values: impl Params) -> Result<u64> {
        let statement = self.prepared(sql)?;
        let values = values.each().map(Sent);
        self.wait(self.client.execute_raw(&statement, values))
    }

    /// Runs a statement whose answer nobody needs. It leaves with the next one, and if it
    /// fails, the next one or the end of the transaction says so.
    pub fn later(&self, sql: &str, values: impl Params) -> Result<()> {
        let statement = self.prepared(sql)?;
        let values = Packed::all(&statement, &values)?;
        let client = self.client.clone();
        self.send(async move {
            client
                .execute_raw(&statement, values.each())
                .await
                .map(drop)
        });
        Ok(())
    }

    /// Asks for rows that are only needed after other questions. It leaves with the next
    /// statement that is waited for.
    pub fn ask<T: Send + 'static>(
        &self,
        sql: &str,
        values: impl Params,
        read: fn(&Row) -> Result<T>,
    ) -> Result<Asked<'_, T>> {
        let statement = self.prepared(sql)?;
        let values = Packed::all(&statement, &values)?;
        let client = self.client.clone();
        let rows = Arc::new(Mutex::new(Ok(Vec::new())));
        let found = rows.clone();
        self.send(async move {
            let answer = client.query_raw(&statement, values.each()).await?;
            // Decode while receiving. Keep the first conversion error for the caller,
            // and still drain every row so a database error takes precedence.
            let mut answer = std::pin::pin!(answer);
            let mut decoded = Ok(Vec::new());
            while let Some(row) = answer.try_next().await? {
                if let Ok(rows) = &mut decoded {
                    match read(&Row(row)) {
                        Ok(value) => rows.push(value),
                        Err(error) => decoded = Err(error),
                    }
                }
            }
            *found.lock().unwrap_or_else(PoisonError::into_inner) = decoded;
            Ok(())
        });
        Ok(Asked { db: self, rows })
    }

    /// Lets PostgreSQL plan each statement once instead of for every use, until this
    /// transaction ends. For work that happens all the time and finds a few rows by their
    /// numbers, where planning takes longer than looking. A search with optional conditions, or
    /// one through a long history, needs a plan of its own.
    pub fn keep_plans(&self) {
        self.batch_later("SET LOCAL plan_cache_mode = force_generic_plan");
    }

    /// Plans each statement for its own values until this transaction ends. After five uses
    /// PostgreSQL may otherwise keep one plan for any product, and that can be one that reads
    /// the whole history of a popular one.
    pub fn plan_each_time(&self) {
        self.batch_later("SET LOCAL plan_cache_mode = force_custom_plan");
    }

    /// Runs several statements without values.
    pub fn batch(&self, sql: &str) -> Result<()> {
        self.wait(self.client.batch_execute(sql))
    }

    fn batch_later(&self, sql: &'static str) {
        let client = self.client.clone();
        self.send(async move { client.batch_execute(sql).await });
    }

    pub fn query<T>(
        &self,
        sql: &str,
        values: impl Params,
        mut read: impl FnMut(&Row) -> Result<T>,
    ) -> Result<Vec<T>> {
        self.rows(sql, values)?
            .into_iter()
            .map(|row| read(&Row(row)))
            .collect()
    }

    pub fn query_opt<T>(
        &self,
        sql: &str,
        values: impl Params,
        read: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<Option<T>> {
        let first = self.rows(sql, values)?.into_iter().next();
        first.map(|row| read(&Row(row))).transpose()
    }

    /// The first row, which must be there.
    pub fn query_one<T>(
        &self,
        sql: &str,
        values: impl Params,
        read: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        self.query_opt(sql, values, read)?.ok_or(Error::NoRow)
    }

    /// Adds a row with `INSERT … RETURNING id` and returns its number.
    pub fn insert(&self, sql: &str, values: impl Params) -> Result<i64> {
        self.query_one(sql, values, |row| row.get(0))
    }

    /// Numbers for new rows, for when other rows have to name them in the same statement.
    pub fn new_ids(&self, table: &str, count: usize) -> Result<Vec<i64>> {
        self.ask_ids(table, count)?.one()
    }

    pub fn ask_ids(&self, table: &str, count: usize) -> Result<Asked<'_, Vec<i64>>> {
        // Resolve the sequence once per batch. NEXTVAL must still run once per row.
        self.ask(
            "SELECT ARRAY(SELECT NEXTVAL((SELECT PG_GET_SERIAL_SEQUENCE($1, 'id')::regclass))
                          FROM GENERATE_SERIES(1, $2))",
            params![table, count as i64],
            |row| row.get(0),
        )
    }

    pub fn exists(&self, sql: &str, values: impl Params) -> Result<bool> {
        Ok(!self.rows(sql, values)?.is_empty())
    }

    /// Reads rows one by one, so that a long history never has to fit in memory. `read`
    /// runs inside the connection’s runtime and must not start another blocking database call.
    pub fn stream(
        &self,
        sql: &str,
        values: impl Params,
        mut read: impl FnMut(&Row) -> ApiResult<()>,
    ) -> ApiResult<()> {
        let statement = self.prepared(sql)?;
        let values = values.each().map(Sent);
        let rows = self.wait(self.client.query_raw(&statement, values))?;
        let mut rows = std::pin::pin!(rows);
        self.runtime.block_on(async {
            while let Some(row) = self.note(rows.try_next().await)? {
                read(&Row(row))?;
            }
            Ok(())
        })
    }

    /// Runs `work` in one transaction. Any error undoes everything.
    pub fn transaction<T>(
        &self,
        unflushed: &Arc<Unflushed>,
        work: impl FnOnce(&Self) -> ApiResult<T>,
    ) -> ApiResult<T> {
        self.settle()?;
        self.failed.set(false);
        self.batch_later("BEGIN");
        let undo = Undo(self);
        let done = work(self)?;
        // Nobody can see this voucher yet, and it may still wait for a lock. If it already
        // counted as seen, everyone who only looks would wait for that lock too.
        self.settle()?;
        if self.failed.get() {
            return Err(ApiError::internal("a statement failed and was ignored"));
        }
        // Asked for first, because asking takes a trip of its own the first time.
        let flush = self.prepared(FLUSH)?;
        std::mem::forget(undo);
        let address = self.address.clone();
        let voucher = unflushed.add(move || Self::open(&address).and_then(|db| db.flush()).is_ok());
        // After a statement that failed on the way, this undoes everything, and says so.
        self.batch_later("COMMIT");
        // Leaves together with the commit, but has an answer of its own.
        let mut flushed = std::pin::pin!(self.client.query_opt(&flush, &[]));
        let ready = flushed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
        let saved = self.settle();
        let flushed = match ready {
            Poll::Ready(result) => result,
            Poll::Pending => self.runtime.block_on(flushed),
        };
        // Without `settled`, the voucher counts as one that may be lost.
        let lost = match (saved, flushed) {
            (Ok(()), Ok(_)) => {
                voucher.settled();
                return Ok(done);
            }
            // The database said no.
            (Err(error), _) if error.state().is_some() && !error.is_unavailable() => {
                voucher.settled();
                return Err(error.into());
            }
            // Its answer never came.
            (Err(error), _) => error,
            (Ok(()), Err(error)) => error.into(),
        };
        Err(ApiError::outcome_unknown(lost))
    }

    /// Runs `work` against one consistent snapshot.
    fn look<T>(&self, work: impl FnOnce(&Self) -> ApiResult<T>) -> ApiResult<T> {
        self.settle()?;
        self.failed.set(false);
        self.batch_later(SNAPSHOT);
        // Nothing can be lost, so nobody waits for the end of it.
        let _end = End(self);
        work(self)
    }

    /// Writes everything that this connection has saved or seen to the disk, here and on the
    /// standby.
    ///
    /// A voucher holds its shop's counter and the stock of its products until it is saved. If
    /// that included waiting for the disk, everyone behind it would wait too. So `COMMIT` does
    /// not wait (`synchronous_commit` is off), and this does it right afterwards, when others
    /// can already go on. Whatever they build on comes earlier in the log, so a crash can only
    /// lose the newest vouchers together, and no till was told about those.
    ///
    /// It has to be the same connection. A crash ends every connection, so if this one still
    /// answers, nothing it saved or saw was lost before.
    pub fn flush(&self) -> Result<()> {
        self.query_one(FLUSH, (), |_| Ok(()))
    }

    /// The same for this disk only, which also works in the middle of a snapshot.
    pub fn flush_here(&self) -> Result<()> {
        self.query_one(FLUSH_HERE, (), |_| Ok(()))
    }
}

/// An empty note in the database's log. Saving it writes everything before it to the disk, and
/// to the disk of the standby if there is one (docs/standby.md). PostgreSQL only waits for a
/// standby when a transaction changes something and `synchronous_commit` is on, so this is one.
const FLUSH: &str = "SELECT set_config('synchronous_commit', 'on', true),
    pg_logical_emit_message(true, '', '')::TEXT";
const FLUSH_HERE: &str = "SELECT pg_logical_emit_message(false, '', '', true)::TEXT";

/// The answer to a question that is on its way.
#[must_use]
pub struct Asked<'a, T> {
    db: &'a Connection,
    rows: Arc<Mutex<Result<Vec<T>>>>,
}

impl<T> Asked<'_, T> {
    pub fn all(self) -> Result<Vec<T>> {
        self.db.settle()?;
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *rows, Ok(Vec::new()))
    }

    /// The first row, which must be there.
    pub fn one(self) -> Result<T> {
        self.all()?.into_iter().next().ok_or(Error::NoRow)
    }
}

/// Rolls back when it is dropped, which also happens if the work panics.
struct Undo<'a>(&'a Connection);

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        let _ = self.0.batch("ROLLBACK");
    }
}

/// Ends a snapshot when it is dropped.
struct End<'a>(&'a Connection);

impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.batch_later("COMMIT");
        self.0.turn();
    }
}

struct Pool {
    address: Arc<str>,
    settings: &'static str,
    free: Mutex<Vec<Connection>>,
    turns: Arc<Semaphore>,
}

impl Pool {
    fn new(address: &Arc<str>, size: usize, settings: &'static str) -> Arc<Self> {
        Arc::new(Self {
            address: address.clone(),
            settings,
            free: Mutex::default(),
            turns: Arc::new(Semaphore::new(size)),
        })
    }

    /// The connection used last, or a new one if none is free or the database restarted.
    fn take(&self) -> ApiResult<Connection> {
        loop {
            let free = self.free.lock().map_err(ApiError::internal)?.pop();
            match free {
                Some(connection) if connection.is_closed() => {}
                Some(connection) => return Ok(connection),
                None => return self.open(),
            }
        }
    }

    /// A server can run for hours without a connection. If somebody upgraded the tables since it
    /// started, it must not write to them. While that is going on, this waits.
    fn open(&self) -> ApiResult<Connection> {
        let db = Connection::open_with(&self.address, self.settings, true)?;
        db.batch(&lock::same_tables(SCHEMA_VERSION))?;
        Ok(db)
    }

    /// Runs `work`, and starts again if the database was not there. Also returns what `start`
    /// said just before.
    fn run<T, S>(
        &self,
        work: impl Fn(&Connection) -> ApiResult<T>,
        start: impl Fn() -> S,
    ) -> (ApiResult<T>, S) {
        let began = Instant::now();
        loop {
            let start = start();
            let result = self.take().and_then(|connection| {
                let result = work(&connection);
                self.give_back(connection);
                result
            });
            match result {
                // It restarts. Nothing was saved.
                Err(error) if error.is_unavailable() && began.elapsed() < RESTART => {
                    thread::sleep(Duration::from_millis(50));
                }
                result => return (result, start),
            }
        }
    }

    fn give_back(&self, connection: Connection) {
        if let Ok(mut free) = self.free.lock() {
            free.push(connection);
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Ok(free) = self.free.get_mut() {
            apart(|| free.clear());
        }
    }
}

#[derive(Clone)]
pub struct Db {
    writers: Arc<Pool>,
    readers: Arc<Pool>,
    lookups: Arc<Pool>,
    reports: Arc<Pool>,
    lists: Arc<Pool>,
    photos: Arc<Pool>,
    /// One program at a time serves a database, so it knows of every voucher.
    unflushed: Arc<Unflushed>,
}

impl Db {
    /// Opens a database whose tables are there already.
    pub fn open(address: &str) -> Self {
        Self::with_writers(
            address,
            "-c synchronous_commit=off -c statement_timeout=60s",
        )
    }

    /// For a job on the server itself. The program that serves the shops does not know what it
    /// saves, so nobody may see that before it is on the disk.
    pub fn for_job(address: &str) -> Self {
        Self::with_writers(address, "")
    }

    fn with_writers(address: &str, settings: &'static str) -> Self {
        let address = Arc::from(address);
        Self {
            writers: Pool::new(&address, WRITERS, settings),
            readers: Pool::new(&address, READERS, "-c statement_timeout=10s"),
            lookups: Pool::new(&address, LOOKUPS, "-c statement_timeout=10s"),
            reports: Pool::new(&address, REPORTS, "-c statement_timeout=60s"),
            lists: Pool::new(&address, LISTS, "-c statement_timeout=10s"),
            photos: Pool::new(&address, PHOTOS, "-c statement_timeout=10s"),
            unflushed: Arc::default(),
        }
    }

    /// Runs `work` in one transaction. Any error undoes everything. When it gets in the way
    /// of another one it is run again from the start, so it must only change the database.
    pub async fn write<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        let unflushed = self.unflushed.clone();
        let work = move |connection: &Connection| {
            for _ in 1..TRIES {
                match connection.transaction(&unflushed, &work) {
                    Err(error) if error.is_clash() => {}
                    result => return result,
                }
            }
            connection.transaction(&unflushed, &work)
        };
        // Its own voucher is on the disk. A refusal can rest on what others have just saved.
        self.run(&self.writers, work, ApiResult::is_err).await
    }

    /// Runs `work` against one consistent snapshot. For answers a till waits for.
    pub async fn read<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        let look = move |connection: &Connection| connection.look(&work);
        self.run(&self.readers, look, |_| true).await
    }

    /// The same for something small that every request needs and nobody is shown. It does not
    /// wait for the disk.
    pub async fn look_up<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        let look = move |connection: &Connection| connection.look(&work);
        self.run(&self.lookups, look, |_| false).await
    }

    /// The same for reports, which can take long and must not keep a till waiting.
    pub async fn report<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        let look = move |connection: &Connection| connection.look(&work);
        self.run(&self.reports, look, |_| true).await
    }

    /// The same for a list that has to look through a long history or many goods. When several
    /// people ask for one, they wait for each other instead of making a till wait.
    pub async fn list<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        let look = move |connection: &Connection| connection.look(&work);
        self.run(&self.lists, look, |_| true).await
    }

    /// For lists that only take long when somebody searches far back.
    pub async fn read_or_list<T, F>(&self, long: bool, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        match long {
            true => self.list(work).await,
            false => self.read(work).await,
        }
    }

    /// The same for a photo.
    pub async fn photo<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        let look = move |connection: &Connection| connection.look(&work);
        self.run(&self.photos, look, |_| true).await
    }

    /// Runs `work` on a connection of `pool`. If `rests_on_others` says so, the answer waits
    /// until every voucher that it can have seen is on the disk.
    async fn run<T, F>(
        &self,
        pool: &Arc<Pool>,
        mut work: F,
        rests_on_others: fn(&ApiResult<T>) -> bool,
    ) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        loop {
            // Whoever waits longer than this has mostly given up, and working for nobody would
            // make everyone else wait longer too.
            let turn = timeout(PATIENCE, pool.turns.clone().acquire_owned())
                .await
                .map_err(|_| ApiError::busy())?
                .map_err(ApiError::internal)?;
            let (pool, unflushed) = (pool.clone(), self.unflushed.clone());
            // The turn moves into the job, so a client that disconnects cannot free it early.
            let job = tokio::task::spawn_blocking(move || {
                let _turn = turn;
                let (result, start) = pool.run(&work, || unflushed.start());
                (work, result, unflushed.seen(start))
            });
            let (again, result, seen) = job.await.map_err(ApiError::internal)?;
            let nothing_shown = matches!(&result, Err(error) if error.is_try_again());
            if nothing_shown || !rests_on_others(&result) {
                return result;
            }
            match timeout(PATIENCE, self.unflushed.wait(seen)).await {
                Ok(true) => return result,
                // It may have shown a voucher that is lost.
                Ok(false) => work = again,
                Err(_) => return Err(ApiError::busy()),
            }
        }
    }
}

const SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// What a transaction may not share with others. Everything is held until it ends, and is
/// always taken in the order below, so that two can never wait for each other.
pub mod lock {
    use super::{Connection, Result};

    /// Numbers below 0, because products have the others.
    const LINKS: i64 = -1;
    const PRODUCT_LIST: i64 = -2;
    const TABLES: i64 = -3;
    const PARTIES: i64 = -4;
    const BANK: i64 = -5;
    const OLD_SALES: i64 = -6;
    /// Undoing a purchase of product 7 is this plus 7.
    const UNDOING: i64 = i64::MIN;

    /// For vouchers: codes keep their links until this one is saved.
    pub fn keep_links(db: &Connection) -> Result<()> {
        db.later("SELECT pg_advisory_xact_lock_shared($1)", [LINKS])
    }

    /// Waits until no voucher is being saved, and lets none start. `Stock::while_nobody_sells`
    /// rests on every change of stock taking `keep_links` first.
    pub fn change_links(db: &Connection) -> Result<()> {
        exclusive(db, LINKS)
    }

    /// Different prices may be saved together. A product edit must not get
    /// its revision between a price getting its number and becoming visible.
    pub fn keep_product_list(db: &Connection) -> Result<()> {
        db.later("SELECT pg_advisory_xact_lock_shared($1)", [PRODUCT_LIST])
    }

    /// One change to the product list at a time, so that its newest version always tells
    /// whether names in memory are complete.
    pub fn product_list(db: &Connection) -> Result<()> {
        exclusive(db, PRODUCT_LIST)
    }

    /// One new customer or supplier at a time, so that a phone number is noticed twice.
    pub fn parties(db: &Connection) -> Result<()> {
        exclusive(db, PARTIES)
    }

    /// One change to what was found in the bank's statements at a time. Taken before any
    /// receipt is locked.
    pub fn bank(db: &Connection) -> Result<()> {
        exclusive(db, BANK)
    }

    /// One file with vouchers or records from before at a time, so that two for the same days are not both kept.
    pub fn old_sales(db: &Connection) -> Result<()> {
        exclusive(db, OLD_SALES)
    }

    /// One change to the photos of a voucher at a time, so that they are counted right.
    pub fn photos_of(db: &Connection, kind: &str, id: i64) -> Result<()> {
        db.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, $2))",
            super::params![kind, id],
        )?;
        Ok(())
    }

    /// One program at a time creates the tables.
    pub fn tables(db: &Connection) -> Result<()> {
        exclusive(db, TABLES)
    }

    /// Fails unless the tables have this version. Waits for whoever is changing them.
    pub fn same_tables(version: i64) -> String {
        format!(
            "DO $$ BEGIN
                 PERFORM pg_advisory_xact_lock_shared({TABLES});
                 IF NOT EXISTS (SELECT 1 FROM schema_version WHERE version = {version}) THEN
                     RAISE 'the tables no longer have version {version}. This program must stop';
                 END IF;
             END $$"
        )
    }

    /// One voucher, so that nobody else can change it or pay for it meanwhile.
    pub fn row(db: &Connection, table: &str, id: i64) -> Result<()> {
        let sql = format!("SELECT 1 FROM {table} WHERE id = $1 FOR NO KEY UPDATE");
        db.exists(&sql, [id]).map(drop)
    }

    /// What a shop owes some suppliers, and what they owe it. Whoever changes any of it takes
    /// this first, because goods that go back can make every unpaid purchase cheaper.
    pub fn suppliers(db: &Connection, ids: &[i64]) -> Result<()> {
        let sql = "SELECT 1 FROM suppliers WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE";
        db.query(sql, params![ids], |_| Ok(())).map(drop)
    }

    /// What a customer owes. Whoever changes any of it takes this first, because a payment or
    /// goods that come back clear the oldest voucher, whichever that is. A new sale
    /// takes it only if something is left to pay, because money paid ahead may pay that.
    pub fn customer(db: &Connection, id: i64) -> Result<()> {
        row(db, "customers", id)
    }

    /// The same, without waiting for the answer before the next question is sent.
    pub fn customer_later(db: &Connection, id: i64) -> Result<()> {
        db.later(
            "SELECT 1 FROM customers WHERE id = $1 FOR NO KEY UPDATE",
            [id],
        )
    }

    /// The same for several.
    pub fn customers(db: &Connection, ids: &[i64]) -> Result<()> {
        let sql = "SELECT 1 FROM customers WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE";
        db.query(sql, params![ids], |_| Ok(())).map(drop)
    }

    /// One purchase at a time is undone for each of these products, because undoing writes down
    /// what goods should have cost long before it locks the stock.
    pub fn undoing(db: &Connection, products: impl IntoIterator<Item = i64>) -> Result<()> {
        all(db, products.into_iter().map(|product| UNDOING + product))
    }

    /// Exclusive across shops. Required for any change of known cost and
    /// for transactions that can touch more than one shop or take more locks.
    pub fn stock(db: &Connection, products: impl IntoIterator<Item = i64>) -> Result<()> {
        all(db, products)
    }

    /// A standalone sale only reads the shared cost and changes one shop's
    /// shelves. Other sales may do that in parallel in different shops.
    ///
    /// A purchase undo reads a prefix of the movement history before taking
    /// the exclusive stock lock. Its UNDOING lock waits for parallel sales to
    /// finish first. While it replays, new sales fall back to exclusive stock
    /// locks so it cannot see a later id before an earlier one commits.
    /// Never wait for UNDOING here: the replay may itself be waiting for us.
    pub fn checkout(db: &Connection, shop: i64, products: &[i64]) -> Result<()> {
        // Bound the extra lock slots for large wholesale vouchers.
        if products.len() > 64 {
            return stock(db, products.iter().copied());
        }
        // Products arrive sorted and distinct. Finish locking all of them
        // before taking any shelf lock, in a separate two-key namespace.
        // Sort the actual keys so even hash collisions only cause waiting.
        db.later(
            "WITH locked AS MATERIALIZED (
                 SELECT id, CASE WHEN pg_try_advisory_xact_lock_shared($2 + id)
                                 THEN pg_advisory_xact_lock_shared(id)
                                 ELSE pg_advisory_xact_lock(id) END
                 FROM UNNEST($1::BIGINT[]) id
             )
             SELECT pg_advisory_xact_lock(hashint8($3), shelf)
             FROM (SELECT DISTINCT hashint8(id) AS shelf FROM locked ORDER BY shelf) keys",
            super::params![products, UNDOING, shop],
        )
    }

    /// The totals of some shops on some days. Many vouchers change more than one of them, and
    /// their order depends on the voucher. Voucher numbers are always taken before.
    pub fn days(db: &Connection, places: &[(i64, &str)]) -> Result<()> {
        let (shops, dates): (Vec<i64>, Vec<&str>) = places.iter().copied().unzip();
        db.later(
            "INSERT INTO day_totals (shop_id, business_date)
             SELECT DISTINCT shop, day::DATE FROM UNNEST($1::BIGINT[], $2::TEXT[]) AS d(shop, day)
             ORDER BY 2, 1
             ON CONFLICT (shop_id, business_date) DO UPDATE SET vouchers = day_totals.vouchers",
            params![shops, dates],
        )
    }

    fn all(db: &Connection, numbers: impl IntoIterator<Item = i64>) -> Result<()> {
        let mut numbers: Vec<i64> = numbers.into_iter().collect();
        numbers.sort_unstable();
        numbers.dedup();
        db.later(
            "SELECT pg_advisory_xact_lock(id) FROM UNNEST($1::BIGINT[]) id",
            [numbers],
        )
    }

    fn exclusive(db: &Connection, number: i64) -> Result<()> {
        db.query_one("SELECT pg_advisory_xact_lock($1)", [number], |_| Ok(()))
    }
}

/// Runs `work` on a thread of its own, because the driver cannot start inside a thread that
/// already serves requests.
pub fn apart<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    thread::scope(|scope| match scope.spawn(work).join() {
        Ok(result) => result,
        Err(panic) => resume_unwind(panic),
    })
}

/// The number of the reign, or `None` if the database only copies another one, which then
/// serves the shops. See `reign`.
pub fn reign_of(address: &str) -> Result<Option<i64>> {
    let db = Connection::open(address)?;
    let read_only: String = db.query_one("SHOW transaction_read_only", (), |row| row.get(0))?;
    if read_only == "on" {
        return Ok(None);
    }
    reign(&db).map(Some)
}

/// Whenever a copy takes over, a new reign begins with a higher number, and vouchers that no
/// till was told about may be gone.
///
/// PostgreSQL calls it the timeline, which begins at 1 again when everything is set up anew
/// from a backup. So the second in which that was done comes before it.
pub fn reign(db: &Connection) -> Result<i64> {
    let sql = "SELECT ((system_identifier >> 32) << 20)
            + ('x' || left(pg_walfile_name(pg_current_wal_lsn()), 8))::BIT(32)::BIGINT
        FROM pg_control_system()";
    db.query_one(sql, (), |row| row.get(0))
}

/// Creates the tables in an empty database, or checks that they fit this program.
pub fn prepare(address: &str, create: bool) -> std::result::Result<Connection, String> {
    let connection =
        Connection::open(address).map_err(|error| format!("cannot open the database: {error}"))?;
    let found = connection.transaction(&Arc::default(), |db| {
        lock::tables(db)?;
        let found = version(db)?;
        if found.is_none() && create {
            if db.exists("SELECT 1 FROM pg_tables WHERE schemaname = 'public'", ())? {
                return Err(ApiError::conflict("this is not a shop database"));
            }
            db.batch(include_str!("schema.sql"))?;
            db.batch(include_str!("work.sql"))?;
            db.execute("INSERT INTO schema_version VALUES ($1)", [SCHEMA_VERSION])?;
            return Ok(Some(SCHEMA_VERSION));
        }
        Ok(found)
    });
    fits(found.map_err(|error| error.code.to_owned())?).map(|()| connection)
}

fn fits(found: Option<i64>) -> std::result::Result<(), String> {
    match found {
        Some(SCHEMA_VERSION) => Ok(()),
        Some(other) => Err(format!(
            "this program cannot open database version {other}, only {SCHEMA_VERSION}. The command \
             upgrade can bring an older one there"
        )),
        None => Err("there are no shops in this database. create-owner sets it up.".to_owned()),
    }
}

/// Whether this program could serve the shops from a copy, should it have to take over.
pub fn check_copy(address: &str) -> std::result::Result<(), String> {
    let found = Connection::open(address).and_then(|db| version(&db));
    fits(found.map_err(|error| format!("cannot open the database: {error}"))?)
}

pub fn version(db: &Connection) -> Result<Option<i64>> {
    if !db.exists(
        "SELECT 1 FROM pg_tables WHERE tablename = 'schema_version'",
        (),
    )? {
        return Ok(None);
    }
    db.query_opt("SELECT version FROM schema_version", (), |row| row.get(0))
}

/// One consistent moment of a database, for a job on the server itself.
pub fn snapshot<T>(
    connection: &Connection,
    work: impl FnOnce(&Connection) -> ApiResult<T>,
) -> ApiResult<T> {
    connection.look(work)
}

#[cfg(test)]
mod tests {
    use super::{Connection, FLUSH, whole_number};

    #[test]
    fn a_sale_is_confirmed_only_once_the_standby_has_it() {
        let address = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        let db = Connection::open_with(&address, "-c synchronous_commit=off", true).unwrap();
        db.batch("BEGIN").unwrap();
        db.query_one(FLUSH, (), |_| Ok(())).unwrap();
        // PostgreSQL waits for a standby at the end of a transaction only if both are true.
        let waits = "SELECT current_setting('synchronous_commit') = 'on'
            AND pg_current_xact_id_if_assigned() IS NOT NULL";
        assert!(db.query_one(waits, (), |row| row.get::<bool>(0)).unwrap());
        db.batch("COMMIT").unwrap();
        // Vouchers themselves must not wait, or everyone behind them would.
        let after: String = db
            .query_one("SHOW synchronous_commit", (), |row| row.get(0))
            .unwrap();
        assert_eq!(after, "off");
    }

    #[test]
    fn a_plan_is_made_each_time_only_where_it_was_asked_for() {
        let address = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        let db = Connection::open_with(&address, "", true).unwrap();
        let kept = |each_time: bool| {
            let sql = "SELECT oid::BIGINT FROM pg_class WHERE oid = $1::BIGINT";
            for _ in 0..10 {
                db.batch("BEGIN").unwrap();
                if each_time {
                    db.plan_each_time();
                }
                db.query_opt(sql, [1259_i64], |row| row.get::<i64>(0))
                    .unwrap();
                db.batch("COMMIT").unwrap();
            }
            let plans = "SELECT generic_plans FROM pg_prepared_statements WHERE statement = $1";
            db.query_one(plans, [sql], |row| row.get::<i64>(0)).unwrap()
        };
        assert_eq!(kept(true), 0);
        // Without it one plan is kept, and what is asked next is not touched by the setting.
        assert!(kept(false) > 0);
    }

    #[test]
    fn queued_answers_keep_empty_values_and_report_errors_in_order() {
        let address = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        let db = Connection::open_with(&address, "", true).unwrap();
        let values = || {
            db.ask(
                "SELECT $1::TEXT, $2::TEXT, $3::TEXT, $4::BIGINT[], $5::TEXT, $6::BIGINT",
                params![
                    "a",
                    None::<String>,
                    "",
                    [1_i64, 2, 3].as_slice(),
                    "က",
                    -9_i64
                ],
                |row| {
                    assert_eq!(row.text(0)?, "a");
                    assert_eq!(row.get::<Option<String>>(1)?, None);
                    assert_eq!(row.text(2)?, "");
                    assert_eq!(row.get::<Vec<i64>>(3)?, [1, 2, 3]);
                    assert_eq!(row.text(4)?, "က");
                    row.get::<i64>(5)
                },
            )
            .unwrap()
        };
        let wrong = || {
            db.ask("SELECT i FROM GENERATE_SERIES(1, 10000) i", (), |row| {
                row.get::<bool>(0)
            })
            .unwrap()
        };
        // Once both are prepared the answers come together, in the opposite order
        // to the one in which the caller needs them.
        for _ in 0..2 {
            let bad = wrong();
            let good = values();
            assert_eq!(good.one().unwrap(), -9);
            assert!(bad.all().is_err());
        }
        // A database failure still takes precedence over a conversion error.
        let fail = "SELECT 1 / (i - 10000) FROM GENERATE_SERIES(1, 10000) i";
        let bad = db.ask(fail, (), |row| row.get::<bool>(0)).unwrap();
        assert!(bad.all().unwrap_err().state().is_some());
        assert_eq!(values().one().unwrap(), -9);
    }

    fn numeric(weight: i16, sign: i16, digits: &[i16]) -> Vec<u8> {
        [&[digits.len() as i16, weight, sign, 0], digits]
            .concat()
            .iter()
            .flat_map(|word| word.to_be_bytes())
            .collect()
    }

    #[test]
    fn sums_are_read_exactly() {
        for (bytes, value) in [
            (numeric(0, 0, &[]), 0),
            (numeric(0, 0, &[7]), 7),
            (numeric(1, 0x4000, &[12, 34]), -120_034),
            (numeric(2, 0, &[5]), 500_000_000),
            (
                numeric(4, 0, &[922, 3372, 368, 5477, 5807]),
                9_223_372_036_854_775_807,
            ),
        ] {
            assert_eq!(whole_number(&bytes).unwrap(), value);
        }
        assert!(whole_number(&numeric(4, 0, &[922, 3372, 368, 5477, 5808])).is_err());
        assert!(whole_number(&numeric(-1, 0, &[5000])).is_err());
        assert!(whole_number(&numeric(0, -0x4000, &[])).is_err());
    }
}
