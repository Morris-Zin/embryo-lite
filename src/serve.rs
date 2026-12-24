//! Accepting connections, and giving up on those that got stuck.
//!
//! A till can lose its network in the middle of a request, and a hostile client can stop there
//! on purpose. Neither may keep a connection for ever, or no other till gets one.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};
use tower_service::Service;

use crate::error::ApiError;

/// Largest request: a voucher with 500 lines needs far less.
pub const MAX_BODY: usize = 256 * 1024;
/// More than this wait to be let in. The service file allows more open files than this.
const CONNECTIONS: usize = 4000;
/// For the first line and the headers. It also ends a connection that nobody uses.
const HEADERS: Duration = Duration::from_secs(30);
/// For the rest of the request, also on a poor mobile network.
const BODY: Duration = Duration::from_secs(15);
/// How long requests that are being answered may still take when the server stops.
const LAST_ANSWERS: Duration = Duration::from_secs(5);

/// Reads the whole request before anyone works on it.
pub async fn whole_request(request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    match timeout(BODY, to_bytes(body, MAX_BODY)).await {
        Ok(Ok(body)) => next.run(Request::from_parts(parts, Body::from(body))).await,
        Ok(Err(_)) => ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large").into_response(),
        Err(_) => ApiError::new(StatusCode::REQUEST_TIMEOUT, "too_slow").into_response(),
    }
}

/// Serves until `stop` is done, and then answers what has already been asked.
pub async fn serve(listener: TcpListener, router: Router, stop: impl Future<Output = ()>) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(HEADERS);
    let open = Arc::new(Semaphore::new(CONNECTIONS));
    let connections = GracefulShutdown::new();
    let mut stop = std::pin::pin!(stop);
    loop {
        let next = async {
            let place = open.clone().acquire_owned().await;
            (place, listener.accept().await)
        };
        let (place, accepted) = tokio::select! {
            next = next => next,
            () = &mut stop => break,
        };
        let (stream, client) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                // The client left already, or there are too many open files.
                eprintln!("cannot accept a connection: {error}");
                sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let answer = service_fn(move |mut request: hyper::Request<Incoming>| {
            request
                .extensions_mut()
                .insert::<ConnectInfo<SocketAddr>>(ConnectInfo(client));
            router.clone().call(request)
        });
        let connection = connections.watch(http.serve_connection(TokioIo::new(stream), answer));
        tokio::spawn(async move {
            let _place = place;
            // An error only means that the client left or got stuck.
            let _ = connection.await;
        });
    }
    drop(listener);
    // A voucher that is still being saved then either finishes or is undone as a whole.
    let _ = timeout(LAST_ANSWERS, connections.shutdown()).await;
}

#[cfg(test)]
mod tests {
    use axum::body::Bytes;
    use axum::middleware::from_fn;
    use axum::routing::post;
    use futures_util::stream;
    use tower::ServiceExt;

    use super::*;

    async fn status(body: Body) -> StatusCode {
        let router: Router = Router::new()
            .route(
                "/",
                post(|body: Bytes| async move { body.len().to_string() }),
            )
            .layer(from_fn(whole_request));
        let request = Request::post("/").body(body).unwrap();
        router.oneshot(request).await.unwrap().status()
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_stops_halfway_is_given_up() {
        let stuck = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
        assert_eq!(status(stuck).await, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(status(Body::from(vec![0; MAX_BODY])).await, StatusCode::OK);
        let large = Body::from(vec![0; MAX_BODY + 1]);
        assert_eq!(status(large).await, StatusCode::PAYLOAD_TOO_LARGE);
    }
}
