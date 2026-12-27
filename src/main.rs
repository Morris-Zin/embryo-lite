use std::path::Path;
use std::process::ExitCode;
use std::{env, io};

use embryo_lite::{
    App, SCHEMA_VERSION, Side, THREADS, admin, ops, photo_copies, router, serve, standby, upgrades,
};

const DATABASE: &str = "postgresql://embryo@localhost/embryo";
const USAGE: &str = "usage:
  embryo-lite serve
  embryo-lite create-owner <username>
  embryo-lite reset-password <username>
  embryo-lite import products|customers|suppliers|sellers <file.csv>
  embryo-lite import stock <shop code> <file.csv>
  embryo-lite import debts <shop code> <file.csv>
  embryo-lite import people|attendance|arrivals|owed-goods|photos <file.csv>
  embryo-lite import old-sales <shop code> <file.csv>
  embryo-lite import old-purchases <shop code> <file.csv>
  embryo-lite import old-records <file.csv>
  embryo-lite remove-old-sales|remove-old-purchases <shop code> <from> <to>
  embryo-lite remove-old-records <kind> <shop code> <from> <to>
  embryo-lite check
  embryo-lite upgrade
  embryo-lite save-photos <folder>
  embryo-lite restore-photos <folder>

EMBRYO_DB is the address of the PostgreSQL database, such as
  postgresql://embryo@localhost/embryo
EMBRYO_URL is where the internet finds this server, for AI assistants that sign in.
EMBRYO_COURIER is the SHA-256 of the key of a courier, see docs/api.md";

fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(THREADS)
        .enable_all()
        .build();
    let result = match runtime {
        Ok(runtime) => runtime.block_on(run()),
        Err(error) => Err(error.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let address = env::var("EMBRYO_DB").unwrap_or_else(|_| DATABASE.to_owned());
    let args: Vec<String> = env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["serve"] => start(&address).await,
        ["create-owner", username] => admin::create_owner(
            &App::open(&address)?.for_job(&address),
            username,
            &ask_password()?,
        )
        .await
        .map_err(|error| error.code.to_owned()),
        ["reset-password", username] => admin::reset_password(
            &App::open_existing(&address)?.for_job(&address),
            username,
            &ask_password()?,
        )
        .await
        .map_err(|error| error.code.to_owned()),
        ["import", kind, file] => import(&address, kind, None, file).await,
        ["import", kind, shop, file] => import(&address, kind, Some(shop), file).await,
        [
            what @ ("remove-old-sales" | "remove-old-purchases"),
            shop,
            from,
            to,
        ] => {
            let app = App::open_existing(&address)?.for_job(&address);
            let side = match *what {
                "remove-old-sales" => Side::Sales,
                _ => Side::Purchases,
            };
            let count = ops::remove_old(&app, side, shop, from, to).await?;
            println!("removed {count} vouchers");
            Ok(())
        }
        ["remove-old-records", kind, shop, from, to] => {
            let app = App::open_existing(&address)?.for_job(&address);
            let count = ops::remove_old_records(&app, kind, shop, from, to).await?;
            println!("removed {count} records");
            Ok(())
        }
        ["check"] => {
            let problems = ops::check(&address)?;
            if problems.is_empty() {
                println!("everything adds up");
                Ok(())
            } else {
                Err(problems.join("\n"))
            }
        }
        ["upgrade"] => {
            let found = upgrades::upgrade(&address)?;
            println!("the database had version {found} and now has {SCHEMA_VERSION}");
            Ok(())
        }
        ["save-photos", folder] => {
            let (saved, missing) = photo_copies::save(&address, Path::new(folder))?;
            println!("{saved} new photos in {folder}");
            match missing {
                0 => Ok(()),
                _ => Err(format!("{missing} photos have no picture in the database")),
            }
        }
        ["restore-photos", folder] => match photo_copies::restore(&address, Path::new(folder))? {
            (back, 0) => {
                println!("{back} photos put back");
                Ok(())
            }
            (back, missing) => Err(format!("{back} photos put back, {missing} are missing")),
        },
        _ => Err(USAGE.to_owned()),
    }
}

fn ask_password() -> Result<String, String> {
    eprintln!("Type the new password, then press Enter:");
    let mut password = String::new();
    io::stdin()
        .read_line(&mut password)
        .map_err(|error| error.to_string())?;
    Ok(password.trim_end_matches(['\r', '\n']).to_owned())
}

async fn import(address: &str, kind: &str, shop: Option<&str>, file: &str) -> Result<(), String> {
    let count = ops::import(
        &App::open_existing(address)?.for_job(address),
        kind,
        shop,
        Path::new(file),
    )
    .await?;
    println!("imported {count} rows");
    Ok(())
}

async fn start(database: &str) -> Result<(), String> {
    let reign = tokio::select! {
        reign = standby::wait_to_serve(database) => reign?,
        () = stop_signal() => return Ok(()),
    };
    let mut app = App::open_existing(database)?;
    if let Ok(url) = env::var("EMBRYO_URL") {
        app = app.found_at(&url);
    }
    if let Ok(hash) = env::var("EMBRYO_COURIER") {
        app = app.with_courier(&hash);
    }
    app.begin().await?;
    // systemd names the folder of the service.
    if let Some(folders) = env::var_os("STATE_DIRECTORY")
        && let Some(folder) = env::split_paths(&folders).next()
    {
        app = app.kept_in(&folder);
    }
    let address = env::var("EMBRYO_BIND").unwrap_or_else(|_| "127.0.0.1:8088".to_owned());
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|error| format!("cannot listen on {address}: {error}"))?;
    let bound = listener.local_addr().map_err(|error| error.to_string())?;
    println!("listening on {bound}");
    let stop = async {
        tokio::select! {
            () = stop_signal() => {}
            () = standby::reign_ended(database, reign) => {
                println!("another server has taken over, so this one starts again");
            }
        }
    };
    serve::serve(listener, router(app.clone()), stop).await;
    app.put_down().await;
    Ok(())
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::USAGE;

    #[test]
    fn the_readme_lists_every_command() {
        // A bar would end the cell of the table there.
        let readme = include_str!("../README.md").replace("\\|", "|");
        let commands = USAGE
            .lines()
            .filter_map(|line| line.trim().strip_prefix("embryo-lite "));
        let missing: Vec<_> = commands
            .filter(|command| !readme.contains(&format!("| `{command}` |")))
            .collect();
        assert!(
            missing.is_empty(),
            "add these to the table of commands in README.md, written as in USAGE: {missing:?}"
        );
    }
}
