//! Ingress serve machinery (moved verbatim from `ingress.rs`):
//! axum router construction, the owned accept loop with header-read
//! timeout and connection cap, and per-connection serving.

use super::{
    axum_handler, header_timeout_from_env, max_connections_from_env, rejection_log_due, AppState,
    CallbackRecorder, IngressConfig, ServeLimits, DEFAULT_HEADER_TIMEOUT_SECS, MAX_BODY_LEN,
};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Serve the ingress on a real HTTP stack (axum/hyper, T00 Q8).
///
/// Signature unchanged from the hand-written parser era: a std
/// `TcpListener`, the store/config arcs, and a stop flag tests can
/// flip to shut the server down (graceful shutdown). Internally a
/// current-thread tokio runtime drives axum on this thread, so
/// callers keep spawning it on a plain std thread.
///
/// T00b B2 hardening, applied on top of the axum router: a hyper
/// HTTP/1 header-read timeout ([`DEFAULT_HEADER_TIMEOUT_SECS`]s,
/// `EMBER_INGRESS_HEADER_TIMEOUT_SECS`) so slow-header clients are
/// cut off before headers are even parsed, and a concurrent-connection
/// cap ([`DEFAULT_MAX_CONNECTIONS`], `EMBER_INGRESS_MAX_CONNECTIONS`)
/// enforced with a semaphore in the accept loop.
pub fn serve<R: CallbackRecorder + 'static>(
    listener: TcpListener,
    store: Arc<R>,
    config: Arc<IngressConfig>,
    stop: Arc<AtomicBool>,
) {
    let limits = ServeLimits {
        header_timeout: header_timeout_from_env(Duration::from_secs(DEFAULT_HEADER_TIMEOUT_SECS)),
        max_connections: max_connections_from_env(),
        ..ServeLimits::default()
    };
    serve_with_limits(listener, store, config, stop, limits);
}

/// [`serve`] with an explicit per-request timeout (slow-client
/// cut-off). Tests use a short timeout for the slowloris case.
///
/// The header-read timeout falls back to `timeout` unless
/// `EMBER_INGRESS_HEADER_TIMEOUT_SECS` is set; the connection cap
/// comes from `EMBER_INGRESS_MAX_CONNECTIONS` or its default.
pub fn serve_with_request_timeout<R: CallbackRecorder + 'static>(
    listener: TcpListener,
    store: Arc<R>,
    config: Arc<IngressConfig>,
    stop: Arc<AtomicBool>,
    timeout: Duration,
) {
    let limits = ServeLimits {
        request_timeout: timeout,
        header_timeout: header_timeout_from_env(timeout),
        max_connections: max_connections_from_env(),
    };
    serve_with_limits(listener, store, config, stop, limits);
}

/// [`serve`] with explicit [`ServeLimits`]. The accept loop is owned
/// here (instead of `axum::serve`) so each connection can be served
/// through a `hyper_util::server::conn::auto::Builder` carrying the
/// header-read timeout, and gated by a semaphore connection cap.
/// Graceful shutdown mirrors `axum::serve`: flipping `stop` stops
/// accepting, asks in-flight connections to shut down gracefully,
/// and returns once they have finished.
pub fn serve_with_limits<R: CallbackRecorder + 'static>(
    listener: TcpListener,
    store: Arc<R>,
    config: Arc<IngressConfig>,
    stop: Arc<AtomicBool>,
    limits: ServeLimits,
) {
    let header_timeout = if limits.header_timeout.is_zero() {
        Duration::from_secs(DEFAULT_HEADER_TIMEOUT_SECS)
    } else {
        limits.header_timeout
    };
    let max_connections = limits.max_connections.max(1);
    let app = build_ingress_app(store, config, limits.request_timeout);

    let _ = listener.set_nonblocking(true);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ember-ingress: cannot start tokio runtime: {e}");
            return;
        }
    };
    runtime.block_on(run_ingress_loop(
        listener,
        app,
        header_timeout,
        max_connections,
        stop,
    ));
}

/// The axum router: fallback handler, body limit, per-request
/// timeout layer, ledger state. Extracted verbatim from
/// `serve_with_limits`.
fn build_ingress_app<R: CallbackRecorder + 'static>(
    store: Arc<R>,
    config: Arc<IngressConfig>,
    request_timeout: Duration,
) -> axum::Router<()> {
    use axum::extract::DefaultBodyLimit;
    use tower_http::timeout::TimeoutLayer;

    let state = AppState {
        store: store as Arc<dyn CallbackRecorder>,
        config,
    };
    axum::Router::new()
        .fallback(axum_handler)
        .layer(DefaultBodyLimit::max(MAX_BODY_LEN))
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .with_state(state)
}

/// Accept loop + graceful drain. Extracted verbatim from
/// `serve_with_limits`.
async fn run_ingress_loop(
    listener: TcpListener,
    app: axum::Router<()>,
    header_timeout: Duration,
    max_connections: usize,
    stop: Arc<AtomicBool>,
) {
    let tokio_listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ember-ingress: cannot convert listener: {e}");
            return;
        }
    };
    let semaphore = Arc::new(tokio::sync::Semaphore::new(max_connections));
    // Shutdown signal: the watcher task drops its receiver when
    // `stop` flips, which closes every `signal_tx.closed()` future
    // (accept loop and per-connection tasks), as in axum::serve.
    let (signal_tx, signal_rx) = tokio::sync::watch::channel(());
    spawn_stop_watcher(stop, signal_rx);
    // Completion signal: each connection task holds a clone of
    // `close_rx`; the accept loop waits on `close_tx.closed()`
    // once it stops accepting.
    let (close_tx, close_rx) = tokio::sync::watch::channel(());
    let mut last_rejection_log: Option<std::time::Instant> = None;

    loop {
        let accepted = tokio::select! {
            conn = tokio_listener.accept() => conn,
            _ = signal_tx.closed() => break,
        };
        let (socket, _remote_addr) = match accepted {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("ember-ingress: accept error: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = signal_tx.closed() => break,
                }
                continue;
            }
        };
        // Connection cap: excess connections are closed at once,
        // logged at most once per minute. The permit is held by
        // the connection task for the connection's lifetime.
        let permit = match try_acquire_permit(&semaphore, max_connections, &mut last_rejection_log)
        {
            Some(permit) => permit,
            None => continue,
        };
        tokio::spawn(serve_one_connection(
            socket,
            app.clone(),
            header_timeout,
            permit,
            signal_tx.clone(),
            close_rx.clone(),
        ));
    }

    drop(close_rx);
    drop(tokio_listener);
    close_tx.closed().await;
}

/// Poll `stop` and drop the shutdown receiver when it flips.
/// Extracted verbatim from `serve_with_limits`.
fn spawn_stop_watcher(stop: Arc<AtomicBool>, signal_rx: tokio::sync::watch::Receiver<()>) {
    tokio::spawn(async move {
        while !stop.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(signal_rx);
    });
}

/// Acquire one connection permit, logging (throttled) when the cap
/// is reached. Extracted verbatim from `serve_with_limits`.
fn try_acquire_permit(
    semaphore: &Arc<tokio::sync::Semaphore>,
    max_connections: usize,
    last_rejection_log: &mut Option<std::time::Instant>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    match semaphore.clone().try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            let now = std::time::Instant::now();
            if rejection_log_due(*last_rejection_log, now) {
                eprintln!(
                    "ember-ingress: connection cap {max_connections} reached; closing excess connection"
                );
                *last_rejection_log = Some(now);
            }
            None
        }
    }
}

/// Serve one accepted connection through hyper with the header-read
/// timeout, holding its semaphore permit until the connection ends.
/// Extracted verbatim from `serve_with_limits`.
async fn serve_one_connection(
    socket: tokio::net::TcpStream,
    app: axum::Router<()>,
    header_timeout: Duration,
    permit: tokio::sync::OwnedSemaphorePermit,
    signal_tx: tokio::sync::watch::Sender<()>,
    close_rx: tokio::sync::watch::Receiver<()>,
) {
    use tower::ServiceExt as _;

    let _permit = permit;
    let hyper_service = hyper_util::service::TowerToHyperService::new(app.clone().map_request(
        |req: axum::http::Request<hyper::body::Incoming>| req.map(axum::body::Body::new),
    ));
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_timeout);
    let builder = builder.http1_only();
    let io = hyper_util::rt::TokioIo::new(socket);
    let mut conn = std::pin::pin!(builder.serve_connection_with_upgrades(io, hyper_service));
    tokio::select! {
        result = conn.as_mut() => {
            // Connection errors (incl. header timeouts) are
            // client faults; axum::serve likewise only
            // traces them. Nothing to do but move on.
            let _ = result;
        }
        _ = signal_tx.closed() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
    drop(close_rx);
}
