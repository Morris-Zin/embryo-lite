//! Photos as files, for backups.
//!
//! They never change, so each is written once and then left alone. A backup of the database
//! leaves them out and stays small.
//!
//! The faces of sign-ins are not copied. They are deleted after three months, and nobody could
//! delete a copy that has left this machine.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::db::{self, Connection, params};
use crate::photos;

/// Every photo that something names, but no faces of sign-ins, with the month it was taken in.
const NAMED: &str =
    "SELECT p.id, to_char(to_timestamp(p.created_at) AT TIME ZONE 'UTC', 'YYYY-MM'), p.hash, p.bytes
    FROM photos p WHERE NOT p.waiting AND (
        NOT EXISTS (SELECT 1 FROM photo_links l WHERE l.photo_id = p.id AND l.kind = 'sign_in')
        OR EXISTS (SELECT 1 FROM photo_links l WHERE l.photo_id = p.id AND l.kind <> 'sign_in'))";

struct Copy {
    id: i64,
    file: PathBuf,
    hash: String,
    bytes: u64,
}

fn copies(db: &Connection, folder: &Path, which: &str) -> Result<Vec<Copy>, String> {
    let sql = format!("{NAMED} AND {which} ORDER BY p.id");
    db.query(&sql, (), |row| {
        let (id, month): (i64, String) = (row.get(0)?, row.get(1)?);
        Ok(Copy {
            id,
            file: folder.join(month).join(format!("{id}.jpg")),
            hash: row.get(2)?,
            bytes: u64::try_from(row.get::<i64>(3)?).unwrap_or(0),
        })
    })
    .map_err(|error| error.to_string())
}

/// Writes every photo that the folder does not have yet or only in part. Returns how many those
/// were, and how many the database itself has no picture for. Those never keep others waiting.
pub fn save(address: &str, folder: &Path) -> Result<(usize, usize), String> {
    db::apart(|| {
        let db = db::prepare(address, false)?;
        fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        let (mut saved, mut missing) = (0, 0);
        let mut months = HashSet::new();
        // Also here, because a month can pass without anybody signing in with a card. A standby
        // gets this from the main server.
        let standby: bool = db
            .query_one("SELECT pg_is_in_recovery()", (), |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if !standby {
            loop {
                match photos::forget_faces(&db) {
                    Ok(0) => break,
                    Ok(_) => {}
                    // The others still have to be saved.
                    Err(error) => {
                        eprintln!("old faces of sign-ins are still there: {}", error.code);
                        break;
                    }
                }
            }
        }
        for copy in copies(&db, folder, "true")? {
            if fs::metadata(&copy.file).is_ok_and(|file| file.len() == copy.bytes) {
                continue;
            }
            let told = |error: std::io::Error| format!("{}: {error}", copy.file.display());
            let whole: Option<Vec<u8>> = db
                .query_opt(
                    "SELECT whole FROM photo_files WHERE photo_id = $1",
                    [copy.id],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let Some(whole) = whole else {
                eprintln!("the database has no picture for photo {}", copy.id);
                missing += 1;
                continue;
            };
            let month = copy.file.parent().unwrap_or(folder);
            if months.insert(month.to_owned()) {
                fs::create_dir_all(month).map_err(told)?;
            }
            // Under its own name only once it is complete and on the disk.
            let part = copy.file.with_extension("part");
            let mut file = File::create(&part).map_err(told)?;
            file.write_all(&whole)
                .and_then(|()| file.sync_all())
                .and_then(|()| fs::rename(&part, &copy.file))
                .map_err(told)?;
            saved += 1;
        }
        Ok((saved, missing))
    })
}

/// Puts back the pictures that a restored database does not have. Returns how many it put
/// back, and how many the folder does not have either or only damaged.
pub fn restore(address: &str, folder: &Path) -> Result<(usize, usize), String> {
    db::apart(|| {
        let db = db::prepare(address, false)?;
        let (mut back, mut missing) = (0, 0);
        let without = "NOT EXISTS (SELECT 1 FROM photo_files f WHERE f.photo_id = p.id)";
        for copy in copies(&db, folder, without)? {
            let whole = match fs::read(&copy.file) {
                Ok(whole) => whole,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    eprintln!("{} is missing", copy.file.display());
                    missing += 1;
                    continue;
                }
                Err(error) => return Err(format!("{}: {error}", copy.file.display())),
            };
            let right = hex::encode(Sha256::digest(&whole)) == copy.hash;
            let Some((_, _, small)) = photos::shrink(&whole).filter(|_| right) else {
                eprintln!("{} is damaged", copy.file.display());
                missing += 1;
                continue;
            };
            db.execute(
                "INSERT INTO photo_files (photo_id, small, whole) VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
                params![copy.id, small, whole],
            )
            .map_err(|error| error.to_string())?;
            back += 1;
        }
        // Nothing names these yet, and backups leave them out. The app sends them again.
        db.execute(
            "DELETE FROM photos p WHERE p.waiting
             AND NOT EXISTS (SELECT 1 FROM photo_files f WHERE f.photo_id = p.id)",
            (),
        )
        .map_err(|error| error.to_string())?;
        photos::forget_lost_faces(&db).map_err(|error| error.code.to_owned())?;
        Ok((back, missing))
    })
}
