//! Loopback HTTP server in front of a [`Registry`].
//!
//! Routes (identical to Octo-Avenger's `EdgeServer`, so existing apps and the
//! players' QML keep working):
//!
//! * `GET  /edge/<id>/<path>` — app files; `screenly.js?version=1` is virtual.
//! * `POST /edge/ready/<id>`  — `screenly.signalReadyForRendering()`.
//! * `POST /edge/abort/<abort_id>` — `screenly.signalAbort()`.
//!
//! The server binds `127.0.0.1` only. Events the page raises are delivered on
//! an unbounded channel so the host's playback loop (Qt main thread, Python
//! viewer, CLI) can consume them however it likes.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::metadata::{Metadata, MockData};
use crate::registry::{Event, Lookup, Registry, ServeRequest, Served, Signal};
use crate::screenly_js::{self, ScreenlyJsEndpoints, SCREENLY_JS_VERSION};
use crate::Error;

/// Players run the CORS proxy here; the CLI used 8080 historically.
pub const DEFAULT_CORS_PROXY_PORT: u16 = 3030;

const NO_STORE: &str = "no-store, no-cache, must-revalidate, max-age=0";

/// Called on every `screenly.js` request for the app's name. Lets a dev
/// emulator pick up edits to `mock-data.yml` without a restart. `None` makes
/// `screenly.js` 404, which is how the CLI reports missing mock data. The
/// returned settings sit underneath the app's own settings and secrets.
pub type MockDataProvider = Arc<dyn Fn(&str) -> Option<MockData> + Send + Sync>;

#[derive(Clone)]
pub struct ServerConfig {
    /// `0` picks a free port.
    pub port: u16,
    pub cors_proxy_url: String,
    /// When `false`, `screenly.js` signal functions are no-ops (CLI emulator).
    pub signal_endpoints: bool,
    pub mock_data: Option<MockDataProvider>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("port", &self.port)
            .field("cors_proxy_url", &self.cors_proxy_url)
            .field("signal_endpoints", &self.signal_endpoints)
            .field("mock_data", &self.mock_data.is_some())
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
        }
    }
}

struct Shared {
    registry: Mutex<Registry>,
    metadata: RwLock<Metadata>,
    config: ServerConfig,
    addr: SocketAddr,
    events: mpsc::UnboundedSender<Event>,
}

/// Handle to a running server. Cheap to clone; every clone drives the same
/// registry.
#[derive(Clone)]
pub struct EdgeServer {
    shared: Arc<Shared>,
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
            metadata: RwLock::new(metadata),
            config,
            addr,
            events: tx,
        });

        let app = Router::new()
            .route("/edge/ready/:id", post(ready))
            .route("/edge/abort/:abort_id", post(abort))
            .route("/edge/:id/", get(file_root))
            .route("/edge/:id/*path", get(file))
            .with_state(shared.clone());

        tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                tracing::error!("Edge app server stopped: {err}");
            }
        });
        tracing::info!("Edge app server listening on {addr}");

        Ok((Self { shared }, rx))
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
            crate::EntrypointKind::Remote => entrypoint.to_owned(),
            crate::EntrypointKind::Local => format!("{}{entrypoint}", self.base_url(&served.id)),
        }
    }

    pub fn serve(&self, req: ServeRequest) -> Served {
        self.registry().serve(req)
    }

    pub fn stop(&self, name: &str) {
        self.registry().stop(name)
    }

    pub fn set_metadata(&self, metadata: Metadata) {
        *self.shared.metadata.write().unwrap() = metadata;
    }

    /// Run `f` against the registry (auth hooks, settings queries, …).
    pub fn with_registry<T>(&self, f: impl FnOnce(&mut Registry) -> T) -> T {
        f(&mut self.registry())
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.shared.registry.lock().unwrap()
    }
}

async fn file_root(
    state: State<Arc<Shared>>,
    Path(id): Path<String>,
    q: Query<HashMap<String, String>>,
) -> Response {
    serve_path(&state, &id, "", &q)
}

async fn file(
    state: State<Arc<Shared>>,
    Path((id, path)): Path<(String, String)>,
    q: Query<HashMap<String, String>>,
) -> Response {
    serve_path(&state, &id, &path, &q)
}

fn serve_path(shared: &Shared, id: &str, path: &str, query: &HashMap<String, String>) -> Response {
    let lookup = shared.registry.lock().unwrap().lookup(id, path);
    match lookup {
        Lookup::NotFound => StatusCode::NOT_FOUND.into_response(),
        Lookup::ScreenlyJs { name } => {
            if query.get("version").map(String::as_str) != Some(&SCREENLY_JS_VERSION.to_string()) {
                tracing::warn!("Invalid or missing screenly.js version requested");
                return StatusCode::NOT_FOUND.into_response();
            }
            let Some(body) = render_screenly_js(shared, &name) else {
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
        Lookup::File { path, content_type } => match std::fs::read(&path) {
            Ok(bytes) => {
                let ct = HeaderValue::from_str(&content_type)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream"));
                (
                    [
                        (header::CONTENT_TYPE, ct),
                        (header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE)),
                    ],
                    bytes,
                )
                    .into_response()
            }
            Err(err) => {
                tracing::warn!("Failed to read {}: {err}", path.display());
                StatusCode::NOT_FOUND.into_response()
            }
        },
    }
}

fn render_screenly_js(shared: &Shared, name: &str) -> Option<String> {
    let mock = match &shared.config.mock_data {
        Some(provider) => Some(provider(name)?),
        None => None,
    };
    let (app_settings, id, abort_id): (BTreeMap<_, _>, _, _) = {
        let reg = shared.registry.lock().unwrap();
        (
            reg.js_settings(name),
            reg.app_id(name).unwrap_or_default().to_owned(),
            reg.abort_id(name).unwrap_or_default().to_owned(),
        )
    };
    let base = format!("http://{}", shared.addr);
    let endpoints = ScreenlyJsEndpoints {
        cors_proxy_url: shared.config.cors_proxy_url.clone(),
        ready_url: shared
            .config
            .signal_endpoints
            .then(|| format!("{base}/edge/ready/{id}")),
        abort_url: shared
            .config
            .signal_endpoints
            .then(|| format!("{base}/edge/abort/{abort_id}")),
    };
    let (metadata, settings) = match mock {
        Some(mock) => {
            let mut settings = mock.settings;
            settings.extend(app_settings);
            (mock.metadata.to_json(), settings)
        }
        None => (shared.metadata.read().unwrap().to_json(), app_settings),
    };
    Some(screenly_js::render(&metadata, &settings, &endpoints))
}

async fn ready(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> StatusCode {
    let signal = shared.registry.lock().unwrap().signal_ready(&id);
    deliver(&shared, signal)
}

async fn abort(State(shared): State<Arc<Shared>>, Path(abort_id): Path<String>) -> StatusCode {
    let signal = shared.registry.lock().unwrap().signal_abort(&abort_id);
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
