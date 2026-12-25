//! C++ bindings to [`libedgeapp::EdgeServer`], through [`cxx`].
//!
//! The server runs on its own Tokio runtime, so the host needs no async
//! runtime. Every call is synchronous and may come from any thread. Most only
//! take the registry lock; `inject_script` and `assets_exist` read the disk,
//! and dropping the [`Server`] waits up to [`SHUTDOWN_GRACE`] for responses
//! still being sent. `start` and `set_metadata_json` report failure by
//! throwing `rust::Error`.
//!
//! Events the page raises (ready, abort) are queued for the host to collect
//! on its own thread, the way libraries usually join a foreign event loop:
//! watch [`Server::event_fd`] for readability (Qt: a `QSocketNotifier`), then
//! call [`Server::next_event`] until it returns false. Nothing calls back into
//! C++, so the host's objects are never touched from another thread.
//!
//! An event from a page whose app has since been served again is skipped, so
//! a page being replaced can neither mark its replacement ready nor abort it.
//! Each event is checked as it is handed out, so this holds even when the
//! host serves the app while handling the event before. A serve on another
//! thread after an event is handed out cannot be taken into account.
//!
//! This crate is an `rlib`. A C++ host wraps it in its own `staticlib` crate
//! (`pub use libedgeapp_cxx;`) and includes the generated header from that
//! build's target directory: `<target>/cxxbridge/libedgeapp-cxx/src/lib.rs.h`.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Mutex, PoisonError};
use std::time::Duration;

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
        /// Request name → `Content-Type`. Names left out get a type guessed
        /// from their extension.
        content_types: Vec<KeyValue>,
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
        /// a log subscriber is already installed. Each line starts with its
        /// syslog priority (`<3>` error, `<4>` warning, `<6>` info, `<7>`
        /// debug), which journald strips and records, so a systemd service's
        /// library errors are logged as errors rather than as plain output.
        fn init_stderr_logging();

        fn is_local_entrypoint(entrypoint: &str) -> bool;
        /// True when every `file_tree` value resolves to a file inside
        /// `apps_path`. Players check this before serving.
        fn assets_exist(apps_path: &str, file_names: &[String]) -> bool;

        fn port(self: &Server) -> u16;

        /// Becomes readable when events are waiting. Owned by the server:
        /// stop watching it before the server is destroyed.
        fn event_fd(self: &Server) -> i32;
        /// Writes the oldest waiting event to `event` and returns true, or
        /// returns false when none is left. Events from a serve that has since
        /// been replaced are skipped. Call until it returns false each time
        /// `event_fd` turns readable; a wake-up may find none. A host that
        /// stops early is woken again for what is left.
        fn next_event(self: &Server, event: &mut Event) -> bool;

        fn serve(self: &Server, request: ServeRequest) -> Served;
        fn stop(self: &Server, name: &str);
        /// Empty when the app is not served.
        fn app_id(self: &Server, name: &str) -> String;
        /// False while a served app still owes its ready signal.
        fn ready_to_render(self: &Server, name: &str) -> bool;
        /// Sorted by name.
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

        /// `screenly.metadata`: this JSON object, exactly as given. Throws if
        /// it is not a JSON object.
        fn set_metadata_json(self: &Server, json: &str) -> Result<()>;
        fn set_secrets(self: &Server, name: &str, secrets: Vec<KeyValue>);

        fn set_generated_setting(self: &Server, name: &str, key: &str, value: &str);
        fn exclude_setting(self: &Server, name: &str, key: &str);
        fn set_http_header(self: &Server, name: &str, key: &str, value: &str);
    }
}

use ffi::{Event, EventKind, KeyValue, ServeRequest, Served};

/// How long dropping a [`Server`] waits for responses still being sent, such
/// as a video a paused page stopped reading, before cutting them off.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

pub struct Server {
    // `None` only while dropping.
    runtime: Option<tokio::runtime::Runtime>,
    server: EdgeServer,
    apps_root: AppRoot,
    events: Mutex<Events>,
}

struct Events {
    queue: mpsc::Receiver<libedgeapp::Event>,
    // Read end of a socket pair; the runtime writes a byte per event.
    wake: UnixStream,
    // A second handle on the write end, to keep `wake` readable while events
    // are left in `pending`.
    rewake: UnixStream,
    // Taken off `queue` at the last wake-up, not handed out yet.
    pending: VecDeque<libedgeapp::Event>,
}

fn start(apps_path: &str) -> Result<Box<Server>, libedgeapp::Error> {
    // Timers too: axum backs off with a sleep when accept() fails (e.g. out
    // of file descriptors), and without them that sleep kills the server.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("edgeapp")
        .enable_all()
        .build()?;
    let (server, mut server_events) = runtime.block_on(EdgeServer::start(
        libedgeapp::ServerConfig::default(),
        Metadata::default(),
    ))?;

    let (wake, wake_writer) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    wake_writer.set_nonblocking(true)?;
    let rewake = wake_writer.try_clone()?;
    let (events_tx, events) = mpsc::channel();
    runtime.spawn(async move {
        while let Some(event) = server_events.recv().await {
            if events_tx.send(event).is_err() {
                return;
            }
            // A full buffer means wake-ups are already pending, and one is
            // enough: the host takes events until none is left per wake-up.
            let _ = (&wake_writer).write(&[1]);
        }
    });

    Ok(Box::new(Server {
        runtime: Some(runtime),
        server,
        apps_root: AppRoot::new(apps_path),
        events: Mutex::new(Events {
            queue: events,
            wake,
            rewake,
            pending: VecDeque::new(),
        }),
    }))
}

fn init_stderr_logging() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .event_format(SyslogPriority(
            tracing_subscriber::fmt::format()
                .with_ansi(false)
                .without_time(),
        ))
        .try_init();
}

/// Prefixes each line with its syslog priority. Without a time: the journal
/// stamps every line itself.
struct SyslogPriority<F>(F);

fn syslog_priority(level: tracing::Level) -> u8 {
    match level {
        tracing::Level::ERROR => 3,
        tracing::Level::WARN => 4,
        tracing::Level::INFO => 6,
        tracing::Level::DEBUG | tracing::Level::TRACE => 7,
    }
}

impl<S, N, F> tracing_subscriber::fmt::FormatEvent<S, N> for SyslogPriority<F>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
    F: tracing_subscriber::fmt::FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        write!(writer, "<{}>", syslog_priority(*event.metadata().level()))?;
        self.0.format_event(ctx, writer, event)
    }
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
        self.lock_events().wake.as_raw_fd()
    }

    fn lock_events(&self) -> std::sync::MutexGuard<'_, Events> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next_event(&self, out: &mut Event) -> bool {
        let mut guard = self.lock_events();
        let events = &mut *guard;
        loop {
            if events.pending.is_empty() {
                // Wake-ups first, then events: an event queued in between
                // leaves its byte behind, so the host is woken again instead
                // of missing it.
                let mut buffer = [0u8; 64];
                while matches!((&events.wake).read(&mut buffer), Ok(read) if read > 0) {}
                events.pending.extend(events.queue.try_iter());
            }
            let Some(event) = events.pending.pop_front() else {
                return false;
            };
            // Checked now, not when it was queued, so a serve the host made
            // while handling the previous event counts.
            if !self.server.with_registry(|r| r.is_current(&event)) {
                continue;
            }
            // The fd was drained when `pending` was filled. If the host stops
            // before `false` (one event per wake-up, or a handler that
            // throws), what is left must still wake it.
            if !events.pending.is_empty() {
                let _ = (&events.rewake).write(&[1]);
            }
            *out = match event {
                libedgeapp::Event::ReadyForRender { name, .. } => Event {
                    kind: EventKind::ReadyForRender,
                    name,
                },
                libedgeapp::Event::Aborted { name, .. } => Event {
                    kind: EventKind::Aborted,
                    name,
                },
            };
            return true;
        }
    }

    fn serve(&self, request: ServeRequest) -> Served {
        let name = request.name.clone();
        let content_types = to_map(request.content_types);
        let source = AppSource::file_tree(self.apps_root.path(), to_map(request.file_tree));
        // Under one lock, so no request sees the app without its types.
        let served = self.server.with_registry(|r| {
            let served = r.serve(libedgeapp::ServeRequest {
                name: request.name,
                entrypoint: request.entrypoint,
                ready_signal: request.ready_signal,
                source,
                settings: to_map(request.settings),
                secrets: to_map(request.secrets),
            });
            r.set_content_types(&name, content_types);
            served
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
        let mut names: Vec<String> = self
            .server
            .with_registry(|r| r.names().map(str::to_owned).collect());
        names.sort();
        names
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
        let object: serde_json::Map<String, serde_json::Value> = serde_json::from_str(json)?;
        self.server.set_metadata_json(object.into());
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
        // Graceful shutdown waits for every response to finish, and a client
        // that stopped reading never lets one finish. Dropping the runtime
        // after the grace period cancels whatever is left.
        runtime.block_on(async {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, self.server.shutdown()).await;
        });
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

    /// Waits until `count` wake-up bytes are on the fd. The runtime writes
    /// each after queueing its event, so `count` events are then queued.
    fn wait_until_queued(server: &Server, count: i32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut available: libc::c_int = 0;
            // SAFETY: FIONREAD writes one c_int through the pointer.
            let result = unsafe { libc::ioctl(server.event_fd(), libc::FIONREAD, &mut available) };
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
            if available >= count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{available} of {count} events queued"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn next(server: &Server) -> Option<Event> {
        let mut event = Event {
            kind: EventKind::ReadyForRender,
            name: String::new(),
        };
        server.next_event(&mut event).then_some(event)
    }

    fn take_all(server: &Server) -> Vec<Event> {
        std::iter::from_fn(|| next(server)).collect()
    }

    /// Ready and abort from the served app's page, queued and woken for.
    fn page_signals_ready_and_abort(server: &Server) {
        let ready = signal_id(server, "ready");
        let abort = signal_id(server, "abort");
        assert!(request(server.port(), "POST", &format!("/edge/ready/{ready}")).contains("200"));
        assert!(request(server.port(), "POST", &format!("/edge/abort/{abort}")).contains("200"));
        assert!(readable(server, 5000), "no wake-up on the event fd");
    }

    fn serve(server: &Server, ready_signal: bool) -> Served {
        server.serve(ServeRequest {
            name: "app".into(),
            entrypoint: "index.html".into(),
            ready_signal,
            file_tree: vec![],
            content_types: vec![],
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
        assert!(take_all(&server).is_empty());

        page_signals_ready_and_abort(&server);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        while events.len() < 2 {
            assert!(Instant::now() < deadline, "events: {}", events.len());
            events.extend(take_all(&server));
        }

        assert!(events[0].kind == EventKind::ReadyForRender && events[0].name == "app");
        assert!(events[1].kind == EventKind::Aborted && events[1].name == "app");
        assert!(server.ready_to_render("app"));

        // One wake-up byte per event, so at most two more wake-ups, each
        // with nothing left to take. A take that left the fd readable would
        // run this out.
        for _ in 0..3 {
            if !readable(&server, 200) {
                break;
            }
            assert!(take_all(&server).is_empty());
        }
        assert!(!readable(&server, 0), "taking events drains the fd");
    }

    #[test]
    fn events_from_a_replaced_serve_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        serve(&server, true);
        page_signals_ready_and_abort(&server);

        // The host preloads the app again before it gets to the events.
        assert!(!serve(&server, true).ready_to_render);
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            assert!(take_all(&server).is_empty(), "stale event delivered");
            readable(&server, 50);
        }
        assert!(!server.ready_to_render("app"));
    }

    #[test]
    fn a_serve_while_handling_an_event_drops_the_events_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        serve(&server, true);
        page_signals_ready_and_abort(&server);

        wait_until_queued(&server, 2);

        let first = next(&server).expect("ready");
        assert!(first.kind == EventKind::ReadyForRender);
        // Handling ready, the host serves the app again (a preload). The
        // abort behind it, already queued, came from the page being replaced.
        serve(&server, true);
        assert!(next(&server).is_none(), "stale abort delivered");
    }

    #[test]
    fn a_host_that_stops_early_is_woken_for_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        serve(&server, true);
        page_signals_ready_and_abort(&server);
        wait_until_queued(&server, 2);

        // One event per wake-up, then back to the event loop.
        assert!(next(&server).expect("ready").kind == EventKind::ReadyForRender);
        assert!(
            readable(&server, 0),
            "an event is left, so the fd must stay readable"
        );
        assert!(next(&server).expect("abort").kind == EventKind::Aborted);
        assert!(next(&server).is_none());
        assert!(!readable(&server, 0));
    }

    #[test]
    fn the_runtime_has_timers() {
        // axum sleeps before retrying a failed accept(); without timers that
        // sleep panics and takes the server down.
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        server
            .runtime
            .as_ref()
            .unwrap()
            .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    }

    #[test]
    fn apps_that_are_not_served_have_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        server.stop("nope");
        server.set_secrets("nope", vec![]);
        server.set_generated_setting("nope", "k", "v");
        server.exclude_setting("nope", "k");
        server.set_http_header("nope", "Authorization", "Bearer t");

        assert_eq!(server.app_id("nope"), "");
        assert!(!server.ready_to_render("nope"));
        assert!(server.served_apps().is_empty());
        assert!(server.js_settings("nope").is_empty());
        assert!(server.merged_settings("nope").is_empty());
        assert!(server.http_headers("nope").is_empty());
        assert_eq!(server.inject_script("nope"), "");
    }

    #[test]
    fn pass_throughs_reach_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blob-inject"), "console.log(1)").unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        server.serve(ServeRequest {
            name: "remote".into(),
            entrypoint: "https://example.com".into(),
            ready_signal: false,
            file_tree: vec![KeyValue {
                key: "screenly_inject.js".into(),
                value: "blob-inject".into(),
            }],
            content_types: vec![],
            settings: vec![KeyValue {
                key: "screenly_http_bearer_token".into(),
                value: "t".into(),
            }],
            secrets: vec![],
        });
        let headers = server.http_headers("remote");
        assert_eq!(headers.len(), 1);
        assert_eq!(
            (headers[0].key.as_str(), headers[0].value.as_str()),
            ("Authorization", "Bearer t")
        );
        assert!(
            server.js_settings("remote").is_empty(),
            "the token is hidden from the page"
        );
        assert_eq!(server.merged_settings("remote")[0].value, "t");
        assert_eq!(server.inject_script("remote"), "console.log(1)");

        server.set_generated_setting("remote", "embed_token", "e");
        assert_eq!(server.js_settings("remote")[0].key, "embed_token");

        assert!(assets_exist(
            dir.path().to_str().unwrap(),
            &["blob-inject".into()]
        ));
        assert!(!assets_exist(
            dir.path().to_str().unwrap(),
            &["../blob-inject".into()]
        ));
        assert!(is_local_entrypoint("index.html"));
        assert!(!is_local_entrypoint("https://example.com"));
    }

    #[test]
    fn content_types_and_metadata_come_from_the_host() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blob"), "x").unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        let metadata = r#"{"coordinates":[1.5,2],"location":null,"tags":["t"]}"#;
        server.set_metadata_json(metadata).unwrap();
        server.serve(ServeRequest {
            name: "app".into(),
            entrypoint: "index.html".into(),
            ready_signal: false,
            file_tree: vec![KeyValue {
                key: "worker.cjs".into(),
                value: "blob".into(),
            }],
            content_types: vec![KeyValue {
                key: "worker.cjs".into(),
                value: "text/javascript".into(),
            }],
            settings: vec![],
            secrets: vec![],
        });
        let id = server.app_id("app");

        let file = request(server.port(), "GET", &format!("/edge/{id}/worker.cjs"));
        assert!(
            file.to_ascii_lowercase()
                .contains("content-type: text/javascript"),
            "{file}"
        );
        let js = request(
            server.port(),
            "GET",
            &format!("/edge/{id}/screenly.js?version=1"),
        );
        let start = js.find("metadata: ").unwrap() + "metadata: ".len();
        let end = js.find(",\nsettings: ").unwrap();
        let rendered: serde_json::Value = serde_json::from_str(&js[start..end]).unwrap();
        assert_eq!(
            rendered,
            serde_json::from_str::<serde_json::Value>(metadata).unwrap()
        );
    }

    #[test]
    fn log_lines_carry_the_journal_priority_of_their_level() {
        use tracing_subscriber::layer::SubscriberExt as _;

        #[derive(Clone, Default)]
        struct Captured(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .event_format(SyslogPriority(
                    tracing_subscriber::fmt::format()
                        .with_ansi(false)
                        .without_time(),
                )),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("refused");
            tracing::warn!("odd");
            tracing::info!("serving");
            tracing::debug!("detail");
        });

        let output = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 4, "{output}");
        for (line, (priority, text)) in lines.iter().zip([
            ("<3>", "refused"),
            ("<4>", "odd"),
            ("<6>", "serving"),
            ("<7>", "detail"),
        ]) {
            assert!(line.starts_with(priority) && line.ends_with(text), "{line}");
        }
    }

    #[test]
    fn server_can_be_shared_across_threads() {
        fn check<T: Send + Sync>() {}
        check::<Server>();
    }

    #[test]
    fn a_client_that_stops_reading_does_not_block_drop() {
        let dir = tempfile::tempdir().unwrap();
        // Larger than any socket buffers, so the response stays in flight.
        std::fs::File::create(dir.path().join("blob-video"))
            .unwrap()
            .set_len(256 << 20)
            .unwrap();
        let server = start(dir.path().to_str().unwrap()).unwrap();
        server.serve(ServeRequest {
            name: "app".into(),
            entrypoint: "index.html".into(),
            ready_signal: false,
            file_tree: vec![KeyValue {
                key: "video.mp4".into(),
                value: "blob-video".into(),
            }],
            content_types: vec![],
            settings: vec![],
            secrets: vec![],
        });

        let mut stalled = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        write!(
            stalled,
            "GET /edge/{}/video.mp4 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            server.app_id("app")
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));

        // Drop on another thread, so a regression fails here instead of
        // hanging the test run.
        let (dropped, done) = mpsc::channel();
        std::thread::spawn(move || {
            drop(server);
            let _ = dropped.send(());
        });
        assert!(
            done.recv_timeout(SHUTDOWN_GRACE + Duration::from_secs(2))
                .is_ok(),
            "dropping the server blocked on a stalled client"
        );
        drop(stalled);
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
