//! Accepting connections, and giving up on those that got stuck.
//!
//! A till can lose its network in the middle of a request, and a hostile client can stop there
//! on purpose. Neither may keep a connection for ever, or no other till gets one.

use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{Instant, Sleep, sleep, timeout, timeout_at};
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
/// The same for a photo, which can be a hundred times as large.
const PHOTO: Duration = Duration::from_secs(60);
/// How long an answer may be stuck because nobody reads it.
const ANSWER: Duration = Duration::from_secs(30);
/// For the first line and the headers together. Bodies are not kept here.
const BUFFER: usize = 32 * 1024;
/// How long requests that are being answered may still take when the server stops.
const LAST_ANSWERS: Duration = Duration::from_secs(5);

/// Gives up on a body that does not arrive in time. It is read only when a route asks for it,
/// which is after the route knows who is asking. So strangers cannot fill the memory with it.
pub async fn body_in_time(request: Request, next: Next) -> Response {
    in_time(BODY, request, next).await
}

pub async fn photo_in_time(request: Request, next: Next) -> Response {
    in_time(PHOTO, request, next).await
}

async fn in_time(limit: Duration, request: Request, next: Next) -> Response {
    let too_slow = Arc::new(AtomicBool::new(false));
    let request = request.map(|body| {
        let (deadline, too_slow) = (Instant::now() + limit, too_slow.clone());
        let parts = stream::unfold(Some(body.into_data_stream()), move |body| {
            let too_slow = too_slow.clone();
            async move {
                let mut body = body?;
                match timeout_at(deadline, body.next()).await {
                    Ok(part) => Some((part?, Some(body))),
                    Err(late) => {
                        too_slow.store(true, Ordering::Relaxed);
                        Some((Err(axum::Error::new(late)), None))
                    }
                }
            }
        });
        Body::from_stream(parts)
    });
    let response = next.run(request).await;
    if too_slow.load(Ordering::Relaxed) {
        return ApiError::new(StatusCode::REQUEST_TIMEOUT, "too_slow").into_response();
    }
    response
}

/// A connection that ends when the other side takes nothing for `ANSWER`.
struct Patient {
    stream: TcpStream,
    /// Runs while an answer cannot be sent.
    stuck: Option<Pin<Box<Sleep>>>,
}

impl Patient {
    fn watch<T>(
        &mut self,
        context: &mut Context<'_>,
        sent: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if sent.is_ready() {
            self.stuck = None;
            return sent;
        }
        let stuck = self.stuck.get_or_insert_with(|| Box::pin(sleep(ANSWER)));
        match stuck.as_mut().poll(context) {
            Poll::Ready(()) => Poll::Ready(Err(io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for Patient {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for Patient {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let sent = Pin::new(&mut self.stream).poll_write(context, bytes);
        self.watch(context, sent)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        parts: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let sent = Pin::new(&mut self.stream).poll_write_vectored(context, parts);
        self.watch(context, sent)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

/// Serves until `stop` is done, and then answers what has already been asked.
pub async fn serve(listener: TcpListener, router: Router, stop: impl Future<Output = ()>) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(HEADERS)
        .max_buf_size(BUFFER);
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
        let connection = connections.watch(http.serve_connection(
            TokioIo::new(Patient {
                stream,
                stuck: None,
            }),
            answer,
        ));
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
    use axum::extract::DefaultBodyLimit;
    use axum::middleware::from_fn;
    use axum::routing::post;
    use tokio::io::AsyncWriteExt;
    use tower::ServiceExt;

    use super::*;

    async fn status(body: Body) -> StatusCode {
        let router: Router = Router::new()
            .route(
                "/",
                post(|body: Bytes| async move { body.len().to_string() }),
            )
            .layer(from_fn(body_in_time))
            .layer(DefaultBodyLimit::max(MAX_BODY));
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

    #[tokio::test]
    async fn whoever_does_not_read_the_answer_loses_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap());
        let (client, server) = tokio::join!(client, listener.accept());
        let mut server = Patient {
            stream: server.unwrap().0,
            stuck: None,
        };
        // Fill everything between the two first. Time stands still only after that.
        let part = vec![0; 1 << 20];
        while timeout(Duration::from_millis(200), server.write_all(&part))
            .await
            .is_ok()
        {}
        server.stuck = None;
        tokio::time::pause();
        let began = Instant::now();
        let error = server.write_all(&part).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(began.elapsed() >= ANSWER);
        drop(client);
    }
}
