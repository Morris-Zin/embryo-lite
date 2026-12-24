use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use tokio::sync::Semaphore;

use crate::clock;
use crate::costs;
use crate::error::{ApiError, ApiResult};

pub const SCHEMA_VERSION: i64 = 10;
/// The oldest version that can still be upgraded.
const OLDEST_VERSION: i64 = 2;
/// Each step takes the database one version further, starting at `OLDEST_VERSION`.
/// A released step is never edited: databases that already ran it would differ.
const UPGRADES: [&str; (SCHEMA_VERSION - OLDEST_VERSION) as usize] = [
    include_str!("upgrade_3.sql"),
    include_str!("upgrade_4.sql"),
    include_str!("upgrade_5.sql"),
    include_str!("upgrade_6.sql"),
    include_str!("upgrade_7.sql"),
    include_str!("upgrade_8.sql"),
    include_str!("upgrade_9.sql"),
    include_str!("upgrade_10.sql"),
];
const READERS: usize = 3;
/// The log is copied into the main file this often while vouchers are being saved.
const TIDY_SECONDS: i64 = 2;
/// Pages in the log, 32 MB, after which saving a voucher copies it after all. Only a flood
/// of vouchers, such as an import, gets there first.
const LONGEST_LOG: i64 = 8192;

struct Pool {
    connections: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

impl Pool {
    fn new(connections: Vec<Connection>) -> Self {
        let permits = Arc::new(Semaphore::new(connections.len()));
        Self {
            connections: Mutex::new(connections),
            permits,
        }
    }
}

/// Copies the log of recent vouchers into the main file, so that saving never waits for it.
struct Tidier {
    connection: Mutex<Connection>,
    last: AtomicI64,
}

/// One writer and a few readers over a single SQLite file.
#[derive(Clone)]
pub struct Db {
    tidier: Arc<Tidier>,
    // Closed first: only the writer can tidy the log file away when it closes last.
    readers: Arc<Pool>,
    writer: Arc<Pool>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut writer = Self::open_writer(path).map_err(|error| error.to_string())?;
        migrate(&mut writer, path)?;
        Self::with_readers(path, writer).map_err(|error| error.to_string())
    }

    fn open_writer(path: &Path) -> rusqlite::Result<Connection> {
        let writer = Connection::open(path)?;
        tune(&writer)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        // A confirmed voucher must survive a power cut.
        writer.pragma_update(None, "synchronous", "FULL")?;
        writer.pragma_update(None, "wal_autocheckpoint", LONGEST_LOG)?;
        Ok(writer)
    }

    fn with_readers(path: &Path, writer: Connection) -> rusqlite::Result<Self> {
        let mut readers = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let reader = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            tune(&reader)?;
            readers.push(reader);
        }
        let tidier = Connection::open(path)?;
        tune(&tidier)?;
        // Copying needs no memory of its own.
        tidier.pragma_update(None, "cache_size", 16)?;
        Ok(Self {
            tidier: Arc::new(Tidier {
                connection: Mutex::new(tidier),
                last: AtomicI64::new(0),
            }),
            writer: Arc::new(Pool::new(vec![writer])),
            readers: Arc::new(Pool::new(readers)),
        })
    }

    /// Runs `work` in one transaction. Any error rolls everything back.
    pub async fn write<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction) -> ApiResult<T> + Send + 'static,
    {
        let result = run(self.writer.clone(), move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = work(&tx)?;
            tx.commit()?;
            Ok(result)
        })
        .await;
        self.tidy();
        result
    }

    /// Starts copying the log if it is time to. Nobody waits for it, and other vouchers can
    /// be saved meanwhile. A failure is harmless: the log is kept until a later try works.
    fn tidy(&self) {
        let (now, last) = (clock::now(), self.tidier.last.load(Ordering::Relaxed));
        if now.abs_diff(last) < TIDY_SECONDS.unsigned_abs() {
            return;
        }
        self.tidier.last.store(now, Ordering::Relaxed);
        let tidier = self.tidier.clone();
        tokio::task::spawn_blocking(move || {
            if let Ok(connection) = tidier.connection.try_lock() {
                let _ = connection.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
            }
        });
    }

    /// Runs `work` against one consistent snapshot.
    pub async fn read<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction) -> ApiResult<T> + Send + 'static,
    {
        run(self.readers.clone(), move |connection| {
            let tx = connection.transaction()?;
            work(&tx)
        })
        .await
    }
}

async fn run<T, F>(pool: Arc<Pool>, work: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce(&mut Connection) -> ApiResult<T> + Send + 'static,
{
    let permit = pool
        .permits
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    // The permit moves into the job, so a client that disconnects cannot free it early.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut lease = Lease::take(&pool)?;
        work(lease.connection())
    })
    .await
    .map_err(ApiError::internal)?
}

/// Returns the connection to its pool even if the work panics.
struct Lease<'a> {
    pool: &'a Pool,
    connection: Option<Connection>,
}

impl<'a> Lease<'a> {
    fn take(pool: &'a Pool) -> ApiResult<Self> {
        let connection = pool.connections.lock().map_err(ApiError::internal)?.pop();
        if connection.is_none() {
            return Err(ApiError::internal("connection pool is empty"));
        }
        Ok(Self { pool, connection })
    }

    fn connection(&mut self) -> &mut Connection {
        self.connection
            .as_mut()
            .expect("the lease holds a connection until it is dropped")
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let (Some(connection), Ok(mut free)) =
            (self.connection.take(), self.pool.connections.lock())
        {
            free.push(connection);
        }
    }
}

fn tune(connection: &Connection) -> rusqlite::Result<()> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "cache_size", -4096)?;
    connection.set_prepared_statement_cache_capacity(64);
    Ok(())
}

/// Creates the tables, or brings an older database up to date. The file as it was is
/// kept beside it first, so going back to the older program stays possible.
fn migrate(connection: &mut Connection, path: &Path) -> Result<(), String> {
    let found = version(connection)?;
    if found == SCHEMA_VERSION {
        return Ok(());
    }
    if found == 0 {
        return in_one_step(connection, 0, |tx| {
            if tx.prepare("SELECT 1 FROM sqlite_master")?.exists([])? {
                return Err(refused("this is not a shop database"));
            }
            tx.execute_batch(include_str!("schema.sql"))
        });
    }
    if !(OLDEST_VERSION..SCHEMA_VERSION).contains(&found) {
        return Err(format!(
            "this program cannot open database version {found}, only {OLDEST_VERSION} to {SCHEMA_VERSION}"
        ));
    }
    let kept = keep_copy(connection, path, found)?;
    let upgraded = in_one_step(connection, found, |tx| {
        for sql in &UPGRADES[(found - OLDEST_VERSION) as usize..] {
            tx.execute_batch(sql)?;
        }
        if tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
            return Err(refused("rows point to missing records"));
        }
        if found < 7 {
            // From here on the latest cost of each product is kept, and goods that only a
            // voided purchase explains are costed like a sale below zero.
            costs::rebuild(tx).map_err(|error| refused(error.code))?;
        }
        Ok(())
    });
    if upgraded.is_err() {
        // Nothing changed, and a retry makes its own copy. Many retries must not fill the disk.
        let _ = fs::remove_file(&kept);
    } else {
        eprintln!(
            "upgraded the database; the old one is kept as {}",
            kept.display()
        );
    }
    upgraded
}

fn refused(reason: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName(reason.to_owned())
}

/// Runs a change of the tables whole or not at all, and only once if two programs start together.
fn in_one_step(
    connection: &mut Connection,
    from: i64,
    change: impl FnOnce(&Transaction) -> rusqlite::Result<()>,
) -> Result<(), String> {
    let run = |connection: &mut Connection| -> rusqlite::Result<()> {
        // Rebuilding a table would otherwise trip over rows that point to it.
        connection.pragma_update(None, "foreign_keys", false)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        let now: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if now == from {
            change(&tx)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        tx.commit()?;
        connection.pragma_update(None, "foreign_keys", true)
    };
    run(connection).map_err(|error| format!("cannot prepare the database: {error}"))
}

pub fn version(connection: &Connection) -> Result<i64, String> {
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())
}

fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(ending);
    PathBuf::from(name)
}

fn keep_copy(connection: &Connection, path: &Path, version: i64) -> Result<PathBuf, String> {
    // What an interrupted attempt left behind is useless and may be large.
    let part = beside(path, ".upgrade.part");
    for leftover in [beside(&part, "-journal"), part.clone()] {
        if leftover.exists() {
            fs::remove_file(&leftover).map_err(|error| error.to_string())?;
        }
    }
    let name = part.to_str().ok_or("the database path is not valid text")?;
    let copied = connection
        .execute("VACUUM INTO ?1", [name])
        .map_err(|error| error.to_string())
        .and_then(|_| {
            let file = fs::File::open(&part).map_err(|error| error.to_string())?;
            file.sync_all().map_err(|error| error.to_string())
        });
    if let Err(error) = copied {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "cannot copy the database before the upgrade: {error}"
        ));
    }
    let mut kept = beside(path, &format!(".version{version}"));
    if kept.exists() {
        kept = beside(path, &format!(".version{version}-{}", clock::now()));
    }
    fs::rename(&part, &kept).map_err(|error| error.to_string())?;
    Ok(kept)
}
