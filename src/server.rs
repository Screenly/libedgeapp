//! Loopback HTTP server in front of a [`Registry`].
//!
//! Routes (as in Octo-Avenger's `EdgeServer`, so existing apps and the
//! players' QML keep working):
//!
//! * `GET  /edge/<id>/<path>` — app files; `screenly.js?version=1` is virtual.
//! * `POST /edge/ready/<ready_id>` — `screenly.signalReadyForRendering()`.
//! * `POST /edge/abort/<abort_id>` — `screenly.signalAbort()`.
//!
//! The ready and abort ids come from `screenly.js`, so pages never build
//! these URLs themselves.
//!
//! The server binds `127.0.0.1` only. Files are streamed with `Range`, `HEAD`
//! and conditional-request support, so `<video>` in an app can seek without
//! the file being read into memory. Filesystem work runs on Tokio's blocking
//! pool, never on the async workers. Events the page raises are delivered on
//! an unbounded channel so the host's playback loop (Qt main thread, Python
//! viewer, CLI) can consume them however it likes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use mime_guess::mime::{self, Mime};
use parking_lot::{Mutex, RwLock};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tower::ServiceExt as _;
use tower_http::services::ServeFile;

use crate::metadata::{Metadata, MockData};
use crate::registry::{
    EntrypointKind, Event, Lookup, Registry, ScreenlyJsContext, ServeRequest, Served, Signal,
};
use crate::screenly_js::{self, ScreenlyJsEndpoints, SCREENLY_JS_VERSION};
use crate::Error;

/// Players run the CORS proxy here; the CLI used 8080 historically.
pub const DEFAULT_CORS_PROXY_PORT: u16 = 3030;

const NO_STORE: &str = "no-store, no-cache, must-revalidate, max-age=0";

/// Called on every `screenly.js` request for the app's name. Lets a dev
/// emulator pick up edits to `mock-data.yml` without a restart. `None` makes
/// `screenly.js` 404, which is how the CLI reports missing mock data. The
/// returned settings sit underneath the app's own settings and secrets.
///
/// Runs on Tokio's blocking pool, so reading a file here is fine.
pub type MockDataProvider = Arc<dyn Fn(&str) -> Option<MockData> + Send + Sync>;

#[derive(Clone)]
pub struct ServerConfig {
    /// `0` picks a free port.
    pub port: u16,
    pub cors_proxy_url: String,
    /// When `false`, `screenly.js` signal functions are no-ops (CLI emulator).
    pub signal_endpoints: bool,
    pub mock_data: Option<MockDataProvider>,
    /// Dev emulators: every `screenly.js` load re-arms the app's ready and
    /// abort signals (see [`Registry::rearm`]), so each browser reload can
    /// report them again. Players leave this off and serve again instead.
    pub rearm_on_load: bool,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("port", &self.port)
            .field("cors_proxy_url", &self.cors_proxy_url)
            .field("signal_endpoints", &self.signal_endpoints)
            .field("mock_data", &self.mock_data.is_some())
            .field("rearm_on_load", &self.rearm_on_load)
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 0,
            cors_proxy_url: format!("http://127.0.0.1:{DEFAULT_CORS_PROXY_PORT}"),
            signal_endpoints: true,
            mock_data: None,
            rearm_on_load: false,
        }
    }
}

// `parking_lot` locks do not poison: a panic in one request must not turn
// every later request into a panic and take the player's app server down.
struct Shared {
    registry: Mutex<Registry>,
    metadata: RwLock<DeviceMetadata>,
    config: ServerConfig,
    addr: SocketAddr,
    events: mpsc::UnboundedSender<Event>,
}

/// The device metadata, typed for the `X-Screenly-*` headers, and the JSON
/// `screenly.metadata` shows. Set from a [`Metadata`] the JSON is its
/// serialisation; set from JSON it is that JSON, untouched.
struct DeviceMetadata {
    typed: Metadata,
    json: serde_json::Value,
}

impl From<Metadata> for DeviceMetadata {
    fn from(typed: Metadata) -> Self {
        Self {
            json: typed.to_json(),
            typed,
        }
    }
}

/// Handle to a running server. Cheap to clone; every clone drives the same
/// registry. The server runs until [`EdgeServer::shutdown`] is called;
/// dropping handles does not stop it (the CLI hands out a URL and lets its
/// handle go).
#[derive(Clone)]
pub struct EdgeServer {
    shared: Arc<Shared>,
    shutdown: Arc<watch::Sender<bool>>,
    /// Flips to `true` when the server task has finished. Every
    /// `shutdown()` caller waits on its own receiver, so concurrent callers
    /// on different clones all wait for the drain, not just the first.
    stopped: watch::Receiver<bool>,
}

impl EdgeServer {
    /// Binds the listener and spawns the server on the current Tokio runtime.
    pub async fn start(
        config: ServerConfig,
        metadata: Metadata,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Event>), Error> {
        let listener = TcpListener::bind(("127.0.0.1", config.port)).await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            registry: Mutex::new(Registry::new()),
            metadata: RwLock::new(metadata.into()),
            config,
            addr,
            events: tx,
        });

        let app = Router::new()
            .route("/edge/ready/{ready_id}", post(ready))
            .route("/edge/abort/{abort_id}", post(abort))
            .route("/edge/{id}/", get(file_root))
            .route("/edge/{id}/{*path}", get(file))
            .with_state(shared.clone());

        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let (stopped_tx, stopped) = watch::channel(false);
        tokio::spawn(async move {
            // Only an explicit shutdown stops the server. If every handle is
            // dropped the sender goes with them; keep serving in that case.
            let signal = async move {
                if shutdown_rx.wait_for(|stop| *stop).await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            if let Err(err) = axum::serve(listener, app)
                .with_graceful_shutdown(signal)
                .await
            {
                tracing::error!("Edge app server stopped: {err}");
            }
            tracing::info!("Edge app server on {addr} shut down");
            stopped_tx.send_replace(true);
        });
        tracing::info!("Edge app server listening on {addr}");

        Ok((
            Self {
                shared,
                shutdown: Arc::new(shutdown),
                stopped,
            },
            rx,
        ))
    }

    /// Stops accepting connections, lets in-flight requests finish, and
    /// waits for the server task to end. Idempotent; affects every clone.
    pub async fn shutdown(&self) {
        self.shutdown.send_replace(true);
        let mut stopped = self.stopped.clone();
        // Err means the task is gone without reporting, e.g. it panicked or
        // the runtime is shutting down; either way there is nothing to wait
        // for.
        let _ = stopped.wait_for(|done| *done).await;
    }

    pub fn port(&self) -> u16 {
        self.shared.addr.port()
    }

    /// `http://127.0.0.1:<port>/edge/<id>/`
    pub fn base_url(&self, id: &str) -> String {
        format!("http://{}/edge/{id}/", self.shared.addr)
    }

    /// URL the webview should load for a served app.
    pub fn entry_url(&self, served: &Served, entrypoint: &str) -> String {
        match served.kind {
            EntrypointKind::Remote => entrypoint.to_owned(),
            EntrypointKind::Local => format!("{}{entrypoint}", self.base_url(&served.id)),
        }
    }

    pub fn serve(&self, req: ServeRequest) -> Served {
        self.shared.registry.lock().serve(req)
    }

    pub fn stop(&self, name: &str) {
        self.shared.registry.lock().stop(name)
    }

    pub fn set_metadata(&self, metadata: Metadata) {
        *self.shared.metadata.write() = metadata.into();
    }

    /// Sets `screenly.metadata` to exactly `json`: no fields added, none
    /// dropped, no types changed. For a host that already holds the metadata
    /// as JSON and whose apps saw it as-is. The `X-Screenly-*` headers come
    /// from the fields that parse as [`Metadata`]; none if they don't.
    pub fn set_metadata_json(&self, json: serde_json::Value) {
        let typed = serde_json::from_value(json.clone()).unwrap_or_default();
        *self.shared.metadata.write() = DeviceMetadata { typed, json };
    }

    /// Every header the webview must attach to a remote entrypoint's
    /// requests: the device's `X-Screenly-*` headers, then the app's own
    /// (Basic/Bearer from settings and whatever host auth flows set).
    /// Empty for apps that are not served.
    pub fn http_headers(&self, name: &str) -> Vec<(String, String)> {
        let app = {
            let registry = self.shared.registry.lock();
            if !registry.is_served(name) {
                return Vec::new();
            }
            registry.http_headers(name)
        };
        let mut headers = self.shared.metadata.read().typed.http_headers();
        headers.extend(app);
        headers
    }

    /// Run `f` against the registry (auth hooks, settings queries, …).
    /// Keep `f` short: requests wait on the same lock.
    pub fn with_registry<T>(&self, f: impl FnOnce(&mut Registry) -> T) -> T {
        f(&mut self.shared.registry.lock())
    }
}

async fn file_root(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    serve_path(shared, id, String::new(), query, request).await
}

async fn file(
    State(shared): State<Arc<Shared>>,
    Path((id, path)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    serve_path(shared, id, path, query, request).await
}

async fn serve_path(
    shared: Arc<Shared>,
    id: String,
    path: String,
    query: HashMap<String, String>,
    request: Request,
) -> Response {
    // `lookup` canonicalises paths; keep it off the async workers.
    let lookup = {
        let shared = shared.clone();
        tokio::task::spawn_blocking(move || shared.registry.lock().lookup(&id, &path)).await
    };
    let Ok(lookup) = lookup else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    match lookup {
        Lookup::NotFound => StatusCode::NOT_FOUND.into_response(),
        Lookup::ScreenlyJs(ctx) => {
            if query.get("version").map(String::as_str)
                != Some(SCREENLY_JS_VERSION.to_string().as_str())
            {
                tracing::warn!("Invalid or missing screenly.js version requested");
                return StatusCode::NOT_FOUND.into_response();
            }
            let body = tokio::task::spawn_blocking(move || {
                // Missing mock data is a 404, not a page load: resolve it
                // before touching any signal state.
                let mock = match &shared.config.mock_data {
                    Some(provider) => Some(provider(&ctx.name)?),
                    None => None,
                };
                // In emulator mode each served script is a new page load with
                // its own ready/abort ids, so signals from an earlier load
                // cannot be counted for this one. `rearm` is keyed on the
                // serve this request was looked up for (not on its ids, which
                // a concurrent load may already have rotated), and returns
                // `None` (404) only if that serve has been stopped or replaced.
                let ctx = if shared.config.rearm_on_load {
                    let (ready_id, abort_id) =
                        shared.registry.lock().rearm(&ctx.name, ctx.serve_seq)?;
                    ScreenlyJsContext {
                        ready_id,
                        abort_id,
                        ..ctx
                    }
                } else {
                    ctx
                };
                Some(render_screenly_js(&shared, ctx, mock))
            })
            .await;
            let Ok(Some(body)) = body else {
                return StatusCode::NOT_FOUND.into_response();
            };
            (
                [
                    (header::CONTENT_TYPE, "application/javascript"),
                    (header::CACHE_CONTROL, NO_STORE),
                    (header::PRAGMA, "no-cache"),
                    (header::EXPIRES, "0"),
                ],
                body,
            )
                .into_response()
        }
        Lookup::File { path, content_type } => {
            // The blob on disk is content-addressed and has no extension, so
            // the type comes from the requested name, not the file.
            let mime: Mime = content_type
                .parse()
                .unwrap_or(mime::APPLICATION_OCTET_STREAM);
            match ServeFile::new_with_mime(&path, &mime)
                .oneshot(request)
                .await
            {
                Ok(response) => {
                    let mut response = response.map(Body::new);
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
                    response
                }
                Err(err) => {
                    tracing::warn!("Failed to serve {}: {err}", path.display());
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        }
    }
}

fn render_screenly_js(shared: &Shared, ctx: ScreenlyJsContext, mock: Option<MockData>) -> String {
    let base = format!("http://{}", shared.addr);
    let signals = shared.config.signal_endpoints;
    let endpoints = ScreenlyJsEndpoints {
        cors_proxy_url: shared.config.cors_proxy_url.clone(),
        ready_url: signals.then(|| format!("{base}/edge/ready/{}", ctx.ready_id)),
        abort_url: signals.then(|| format!("{base}/edge/abort/{}", ctx.abort_id)),
    };
    let (metadata, settings) = match mock {
        Some(mock) => {
            let mut settings = mock.settings;
            settings.extend(ctx.settings);
            (mock.metadata.to_json(), settings)
        }
        None => (shared.metadata.read().json.clone(), ctx.settings),
    };
    screenly_js::render(&metadata, &settings, &endpoints)
}

async fn ready(State(shared): State<Arc<Shared>>, Path(ready_id): Path<String>) -> StatusCode {
    let signal = shared.registry.lock().signal_ready(&ready_id);
    deliver(&shared, signal)
}

async fn abort(State(shared): State<Arc<Shared>>, Path(abort_id): Path<String>) -> StatusCode {
    let signal = shared.registry.lock().signal_abort(&abort_id);
    deliver(&shared, signal)
}

fn deliver(shared: &Shared, signal: Signal) -> StatusCode {
    match signal {
        Signal::Accepted(event) => {
            // The receiver going away means the host is shutting down.
            let _ = shared.events.send(event);
            StatusCode::OK
        }
        Signal::Duplicate => StatusCode::OK,
        Signal::NotFound => StatusCode::NOT_FOUND,
    }
}
