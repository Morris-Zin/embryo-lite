use std::future::IntoFuture;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use std::{env, io};

use embryo_lite::{App, admin, ops, router};

const USAGE: &str = "usage:
  embryo-lite serve
  embryo-lite create-owner <username>
  embryo-lite reset-password <username>
  embryo-lite import products|customers|suppliers <file.csv>
  embryo-lite import stock <shop code> <file.csv>
  embryo-lite backup <new file>
  embryo-lite check
  embryo-lite upgrade";

fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(6)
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
    let path = env::var_os("EMBRYO_DB").map_or_else(|| PathBuf::from("embryo.db"), PathBuf::from);
    let args: Vec<String> = env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["serve"] => serve(App::open_existing(&path)?).await,
        ["create-owner", username] => {
            admin::create_owner(&App::open(&path)?, username, &ask_password()?)
                .await
                .map_err(|error| error.code.to_owned())
        }
        ["reset-password", username] => {
            admin::reset_password(&App::open_existing(&path)?, username, &ask_password()?)
                .await
                .map_err(|error| error.code.to_owned())
        }
        ["import", kind, file] => import(&path, kind, None, file).await,
        ["import", kind, shop, file] => import(&path, kind, Some(shop), file).await,
        ["backup", target] => {
            ops::backup(&path, Path::new(target))?;
            println!("saved and checked {target}");
            Ok(())
        }
        // Any start does this. On its own it prepares a restored backup.
        ["upgrade"] => App::open_existing(&path).map(drop),
        ["check"] => {
            let problems = ops::check(&path)?;
            if problems.is_empty() {
                println!("everything adds up");
                Ok(())
            } else {
                Err(problems.join("\n"))
            }
        }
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

async fn import(path: &Path, kind: &str, shop: Option<&str>, file: &str) -> Result<(), String> {
    let count = ops::import(&App::open_existing(path)?, kind, shop, Path::new(file)).await?;
    println!("imported {count} rows");
    Ok(())
}

async fn serve(app: App) -> Result<(), String> {
    let address = env::var("EMBRYO_BIND").unwrap_or_else(|_| "127.0.0.1:8088".to_owned());
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|error| format!("cannot listen on {address}: {error}"))?;
    let bound = listener.local_addr().map_err(|error| error.to_string())?;
    println!("listening on {bound}");
    let service = router(app).into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, service).with_graceful_shutdown(stop_signal());
    tokio::select! {
        ended = server.into_future() => ended.map_err(|error| error.to_string()),
        // A client that stalls halfway through a request must not hold up a restart.
        // A voucher that is being saved still finishes, or is undone as a whole.
        () = async { stop_signal().await; tokio::time::sleep(Duration::from_secs(5)).await } => Ok(()),
    }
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
