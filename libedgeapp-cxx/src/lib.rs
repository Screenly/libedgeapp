//! C++ bindings to [`libedgeapp::EdgeServer`], through [`cxx`].
//!
//! The server runs on its own Tokio runtime, so the host needs no async
//! runtime. Every call here is synchronous and short.
//!
//! Events the page raises (ready, abort) are queued for the host to collect
//! on its own thread, the way libraries usually join a foreign event loop:
//! watch [`Server::event_fd`] for readability (Qt: a `QSocketNotifier`), then
//! call [`Server::take_events`]. Nothing calls back into C++, so the host's
//! objects are never touched from another thread.
//!
//! This crate is an `rlib`. A C++ host wraps it in its own `staticlib` crate
//! (`pub use libedgeapp_cxx;`) and includes the generated header from that
//! build's target directory: `<target>/cxxbridge/libedgeapp-cxx/src/lib.rs.h`.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;

use libedgeapp::{files, AppRoot, AppSource, EdgeServer, EntrypointKind, Metadata};

#[cxx::bridge(namespace = "edgeapp")]
mod ffi {
    struct KeyValue {
        key: String,
        value: String,
    }

    struct ServeRequest {
        name: String,
        entrypoint: String,
        ready_signal: bool,
        /// Request name → file name under the apps directory.
        file_tree: Vec<KeyValue>,
        settings: Vec<KeyValue>,
        secrets: Vec<KeyValue>,
    }

    struct Served {
        id: String,
        ready_to_render: bool,
    }

    enum EventKind {
        /// The page called `screenly.signalReadyForRendering()`.
        ReadyForRender,
        /// The page called `screenly.signalAbort()`.
        Aborted,
    }

    struct Event {
        kind: EventKind,
        /// The app's name, as given to `serve`.
        name: String,
    }

    extern "Rust" {
        type Server;

        /// Binds `127.0.0.1` on a free port.
        fn start(apps_path: &str) -> Result<Box<Server>>;

        /// Sends the library's log output to stderr. Optional, and a no-op if
        /// a log subscriber is already installed.
        fn init_stderr_logging();

        fn is_local_entrypoint(entrypoint: &str) -> bool;
        /// True when every `file_tree` value resolves to a file inside
        /// `apps_path`. Players check this before serving.
        fn assets_exist(apps_path: &str, file_names: &[String]) -> bool;

        fn port(self: &Server) -> u16;

        /// Becomes readable when events are waiting. Owned by the server:
        /// stop watching it before the server is destroyed.
        fn event_fd(self: &Server) -> i32;
        /// Every event raised since the last call, oldest first.
        fn take_events(self: &Server) -> Vec<Event>;

        fn serve(self: &Server, request: ServeRequest) -> Served;
        fn stop(self: &Server, name: &str);
        /// Empty when the app is not served.
        fn app_id(self: &Server, name: &str) -> String;
        /// False while a served app still owes its ready signal.
        fn ready_to_render(self: &Server, name: &str) -> bool;
        fn served_apps(self: &Server) -> Vec<String>;

        /// Settings as `screenly.js` exposes them.
        fn js_settings(self: &Server, name: &str) -> Vec<KeyValue>;
        /// Settings and secrets, unfiltered, for host-side auth flows.
        fn merged_settings(self: &Server, name: &str) -> Vec<KeyValue>;
        /// The app's own headers for a remote entrypoint (Basic/Bearer and
        /// whatever host auth flows set), without the device's
        /// `X-Screenly-*` headers.
        fn http_headers(self: &Server, name: &str) -> Vec<KeyValue>;
        /// Contents of the app's `screenly_inject.js`; empty when absent.
        fn inject_script(self: &Server, name: &str) -> String;

        /// `screenly.metadata`, as a JSON object.
        fn set_metadata_json(self: &Server, json: &str) -> Result<()>;
        fn set_secrets(self: &Server, name: &str, secrets: Vec<KeyValue>);

        fn set_generated_setting(self: &Server, name: &str, key: &str, value: &str);
        fn exclude_setting(self: &Server, name: &str, key: &str);
        fn set_http_header(self: &Server, name: &str, key: &str, value: &str);
    }
}

use ffi::{Event, EventKind, KeyValue, ServeRequest, Served};

pub struct Server {
    // `None` only while dropping.
    runtime: Option<tokio::runtime::Runtime>,
    server: EdgeServer,
    apps_root: AppRoot,
    events: mpsc::Receiver<libedgeapp::Event>,
    // Read end of a socket pair; the runtime writes a byte per event.
    wake: UnixStream,
}

fn start(apps_path: &str) -> Result<Box<Server>, libedgeapp::Error> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("edgeapp")
        .enable_io()
        .build()?;
    let (server, mut server_events) = runtime.block_on(EdgeServer::start(
        libedgeapp::ServerConfig::default(),
        Metadata::default(),
    ))?;

    let (wake, wake_writer) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    wake_writer.set_nonblocking(true)?;
    let (events_tx, events) = mpsc::channel();
    runtime.spawn(async move {
        while let Some(event) = server_events.recv().await {
            if events_tx.send(event).is_err() {
                return;
            }
            // A full buffer means wake-ups are already pending, and one is
            // enough: the host takes every queued event per wake-up.
            let _ = (&wake_writer).write(&[1]);
        }
    });

    Ok(Box::new(Server {
        runtime: Some(runtime),
        server,
        apps_root: AppRoot::new(apps_path),
        events,
        wake,
    }))
}

fn init_stderr_logging() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

fn is_local_entrypoint(entrypoint: &str) -> bool {
    EntrypointKind::detect(entrypoint) == EntrypointKind::Local
}

fn assets_exist(apps_path: &str, file_names: &[String]) -> bool {
    files::assets_exist(
        &AppRoot::new(apps_path),
        file_names.iter().map(String::as_str),
    )
}

fn to_map(pairs: Vec<KeyValue>) -> BTreeMap<String, String> {
    pairs.into_iter().map(|kv| (kv.key, kv.value)).collect()
}

fn to_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Vec<KeyValue> {
    pairs
        .into_iter()
        .map(|(key, value)| KeyValue { key, value })
        .collect()
}

impl Server {
    fn port(&self) -> u16 {
        self.server.port()
    }

    fn event_fd(&self) -> i32 {
        self.wake.as_raw_fd()
    }

    fn take_events(&self) -> Vec<Event> {
        // Wake-ups first, then events: an event queued in between leaves its
        // byte behind, so the host is woken again instead of missing it.
        let mut buffer = [0u8; 64];
        while matches!((&self.wake).read(&mut buffer), Ok(read) if read > 0) {}

        self.events
            .try_iter()
            .map(|event| match event {
                libedgeapp::Event::ReadyForRender { name } => Event {
                    kind: EventKind::ReadyForRender,
                    name,
                },
                libedgeapp::Event::Aborted { name } => Event {
                    kind: EventKind::Aborted,
                    name,
                },
            })
            .collect()
    }

    fn serve(&self, request: ServeRequest) -> Served {
        let served = self.server.serve(libedgeapp::ServeRequest {
            name: request.name,
            entrypoint: request.entrypoint,
            ready_signal: request.ready_signal,
            source: AppSource::file_tree(self.apps_root.path(), to_map(request.file_tree)),
            settings: to_map(request.settings),
            secrets: to_map(request.secrets),
        });
        Served {
            id: served.id,
            ready_to_render: served.ready_to_render,
        }
    }

    fn stop(&self, name: &str) {
        self.server.stop(name)
    }

    fn app_id(&self, name: &str) -> String {
        self.server
            .with_registry(|r| r.app_id(name).unwrap_or_default().to_owned())
    }

    fn ready_to_render(&self, name: &str) -> bool {
        self.server.with_registry(|r| r.ready_to_render(name))
    }

    fn served_apps(&self) -> Vec<String> {
        self.server
            .with_registry(|r| r.names().map(str::to_owned).collect())
    }

    fn js_settings(&self, name: &str) -> Vec<KeyValue> {
        to_pairs(self.server.with_registry(|r| r.js_settings(name)))
    }

    fn merged_settings(&self, name: &str) -> Vec<KeyValue> {
        to_pairs(self.server.with_registry(|r| r.merged_settings(name)))
    }

    fn http_headers(&self, name: &str) -> Vec<KeyValue> {
        to_pairs(self.server.with_registry(|r| r.http_headers(name)))
    }

    fn inject_script(&self, name: &str) -> String {
        self.server
            .with_registry(|r| r.inject_script(name))
            .unwrap_or_default()
    }

    fn set_metadata_json(&self, json: &str) -> Result<(), serde_json::Error> {
        self.server.set_metadata(serde_json::from_str(json)?);
        Ok(())
    }

    fn set_secrets(&self, name: &str, secrets: Vec<KeyValue>) {
        self.server
            .with_registry(|r| r.set_secrets(name, to_map(secrets)))
    }

    fn set_generated_setting(&self, name: &str, key: &str, value: &str) {
        self.server
            .with_registry(|r| r.set_generated_setting(name, key, value))
    }

    fn exclude_setting(&self, name: &str, key: &str) {
        self.server.with_registry(|r| r.exclude_setting(name, key))
    }

    fn set_http_header(&self, name: &str, key: &str, value: &str) {
        self.server
            .with_registry(|r| r.set_http_header(name, key, value))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        runtime.block_on(self.server.shutdown());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    fn request(port: u16, method: &str, path: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    // The ready or abort id, read from screenly.js as a page would.
    fn signal_id(server: &Server, signal: &str) -> String {
        let js = request(
            server.port(),
            "GET",
            &format!("/edge/{}/screenly.js?version=1", server.app_id("app")),
        );
        let marker = format!("/edge/{signal}/");
        let start = js.find(&marker).expect("signal url in screenly.js") + marker.len();
        js[start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect()
    }

    /// Waits up to `timeout_ms` for the event fd to turn readable, as a
    /// host's event loop would.
    fn readable(server: &Server, timeout_ms: i32) -> bool {
        let mut fd = libc::pollfd {
            fd: server.event_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, for the length given.
        let ready = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
        assert!(ready >= 0, "{}", std::io::Error::last_os_error());
        ready == 1
    }

    fn serve(server: &Server, ready_signal: bool) -> Served {
        server.serve(ServeRequest {
            name: "app".into(),
            entrypoint: "index.html".into(),
            ready_signal,
            file_tree: vec![],
            settings: vec![KeyValue {
                key: "k".into(),
                value: "v".into(),
            }],
            secrets: vec![],
        })
    }

    #[test]
    fn serves_and_reports_state() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        assert_ne!(server.port(), 0);

        let served = serve(&server, false);
        assert!(served.ready_to_render);
        assert_eq!(server.app_id("app"), served.id);
        assert_eq!(server.served_apps(), vec!["app".to_string()]);
        assert_eq!(server.js_settings("app")[0].value, "v");

        server
            .set_metadata_json(r#"{"hostname":"h","coordinates":["1","2"]}"#)
            .unwrap();
        assert!(server.set_metadata_json("[]").is_err());

        server.stop("app");
        assert_eq!(server.app_id("app"), "");
    }

    #[test]
    fn page_signals_wake_the_host_and_are_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        assert!(server.event_fd() >= 0);
        assert!(!serve(&server, true).ready_to_render);
        assert!(!readable(&server, 0));
        assert!(server.take_events().is_empty());

        let ready = signal_id(&server, "ready");
        let abort = signal_id(&server, "abort");
        assert!(request(server.port(), "POST", &format!("/edge/ready/{ready}")).contains("200"));
        assert!(request(server.port(), "POST", &format!("/edge/abort/{abort}")).contains("200"));
        assert!(readable(&server, 5000), "no wake-up on the event fd");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        while events.len() < 2 {
            assert!(Instant::now() < deadline, "events: {}", events.len());
            events.extend(server.take_events());
        }

        assert!(events[0].kind == EventKind::ReadyForRender && events[0].name == "app");
        assert!(events[1].kind == EventKind::Aborted && events[1].name == "app");
        assert!(server.ready_to_render("app"));

        // Let the runtime write its last wake-up byte, then drain it.
        std::thread::sleep(Duration::from_millis(50));
        assert!(server.take_events().is_empty());
        assert!(!readable(&server, 0), "taking events drains the fd");
    }

    #[test]
    fn dropping_the_server_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        let port = server.port();
        drop(server);
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    }
}
