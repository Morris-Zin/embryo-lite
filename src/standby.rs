//! Two servers, of which only one may serve the shops. See docs/standby.md.
//!
//! Each program only uses the database on its own machine. While that is a copy of the other
//! one, the program waits. When it takes over, the program begins to serve.

use std::time::Duration;

use tokio::time::sleep;

use crate::db;

/// How often the program looks whether its database became the main one, or stopped being it.
const LOOK: Duration = Duration::from_secs(1);

/// Waits until the database is not a copy, and returns its reign.
pub async fn wait_to_serve(address: &str) -> Result<i64, String> {
    let mut told = false;
    loop {
        match reign(address).await {
            Ok(Some(reign)) => return Ok(reign),
            Ok(None) if !told => {
                // Found out now, and not when it has to take over.
                let address = address.to_owned();
                tokio::task::spawn_blocking(move || db::check_copy(&address))
                    .await
                    .map_err(|error| error.to_string())??;
                println!("the database here is a copy, so this server waits");
                told = true;
            }
            Ok(None) => {}
            // It restarts while it changes from one to the other.
            Err(_) if told => {}
            Err(error) => return Err(format!("cannot open the database: {error}")),
        }
        sleep(LOOK).await;
    }
}

/// Returns once the database is a copy, or was one since the reign `began`. What this program remembers,
/// such as who waits for which voucher, is then about something that may be gone.
pub async fn reign_ended(address: &str, began: i64) {
    loop {
        sleep(LOOK).await;
        // Without an answer nobody can say, and nothing can be sold either.
        if let Ok(now) = reign(address).await
            && now != Some(began)
        {
            return;
        }
    }
}

async fn reign(address: &str) -> db::Result<Option<i64>> {
    let address = address.to_owned();
    match tokio::task::spawn_blocking(move || db::reign_of(&address)).await {
        Ok(reign) => reign,
        Err(panic) => Err(db::Error::Value(panic.into())),
    }
}
