//! Which apps are being served, and the ready/abort state machine.
//!
//! This is a port of the bookkeeping in Octo-Avenger's
//! `viewer/screenly-lib/edge-apps/edgeserver.cpp`, with no I/O: no sockets, no
//! threads, no clock. The HTTP server in [`crate::server`] is one front end for
//! it; a host that keeps its own HTTP stack (or a test) can drive it directly.
//!
//! Semantics carried over from Octo, each pinned by a test below:
//!
//! * Serving the same app name twice shares one entry and a reference count.
//!   The page on screen and the page preloading behind it are the same app.
//! * `id` addresses the app's files and stays stable while the app is served.
//!   `ready_id` and `abort_id` are minted per serve, so the outgoing page can
//!   neither mark the replacement ready nor abort it. (Octo keyed ready on
//!   `id`, so a repeat ready from the page on screen let the preloading page
//!   through before it had rendered.)
//! * Ready and abort each fire at most once per serve.
//! * Host-side auth state (headers, generated and hidden settings set through
//!   the `set_*`/`exclude_*` hooks) survives re-serves; state derived from
//!   settings is recomputed on every serve.
//! * Stopping the last reference forgets the app; serving it again rotates
//!   the id.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use base64::Engine as _;

use crate::files::{for_log, AppSource};

/// Setting that opts an app into the legacy ready signal.
pub const LEGACY_RENDER_NOTIFICATION: &str = "screenly_render_notification";
pub const BASIC_AUTH_USERNAME: &str = "screenly_http_basic_auth_username";
pub const BASIC_AUTH_PASSWORD: &str = "screenly_http_basic_auth_password";
pub const BEARER_TOKEN: &str = "screenly_http_bearer_token";
/// Optional script injected into the page by the player's webview.
pub const INJECT_SCRIPT: &str = "screenly_inject.js";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntrypointKind {
    /// Served from the app's own files by this runtime.
    Local,
    /// An `http(s)://` page the webview loads directly.
    Remote,
}

impl EntrypointKind {
    pub fn detect(entrypoint: &str) -> Self {
        if entrypoint.starts_with("http://") || entrypoint.starts_with("https://") {
            Self::Remote
        } else {
            Self::Local
        }
    }
}

/// Everything a host knows about an app at the moment it asks to serve it.
#[derive(Clone, Debug)]
pub struct ServeRequest {
    /// Stable name the host uses for the app (Octo: the asset `source`).
    pub name: String,
    pub entrypoint: String,
    /// Manifest `ready_signal: true`.
    pub ready_signal: bool,
    pub source: AppSource,
    pub settings: BTreeMap<String, String>,
    /// Decrypted secrets. They override settings of the same name.
    pub secrets: BTreeMap<String, String>,
}

/// What [`Registry::serve`] tells the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Served {
    pub id: String,
    pub ready_id: String,
    pub abort_id: String,
    pub kind: EntrypointKind,
    /// `false` when the host must wait for [`Event::ReadyForRender`].
    pub ready_to_render: bool,
}

/// Something the page did that the host's playback logic must react to.
///
/// Each event names the serve it came from. A host that handles events
/// asynchronously (any host but one driving [`Registry`] inline) can see an
/// event after it has served the same app again: check
/// [`Registry::is_current`] first, or the page being replaced can mark its
/// replacement ready or abort it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    ReadyForRender { name: String, ready_id: String },
    Aborted { name: String, abort_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signal {
    /// First signal for this serve; the host should be told.
    Accepted(Event),
    /// Already signalled for this serve; answer 200, tell no one.
    Duplicate,
    NotFound,
}

/// The answer to a GET under `/edge/<id>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// A consistent snapshot taken under one lock, so a concurrent `stop`
    /// cannot leave `screenly.js` pointing at empty ids.
    ScreenlyJs(ScreenlyJsContext),
    File {
        path: PathBuf,
        content_type: String,
    },
    NotFound,
}

/// What `screenly.js` needs to know about one app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenlyJsContext {
    pub name: String,
    pub settings: BTreeMap<String, String>,
    pub ready_id: String,
    pub abort_id: String,
    /// Identifies the serve this snapshot was taken from; see
    /// [`Registry::rearm`].
    pub serve_seq: u64,
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    ready_id: String,
    abort_id: String,
    count: u32,
    kind: EntrypointKind,
    source: AppSource,
    settings: BTreeMap<String, String>,
    secrets: BTreeMap<String, String>,
    /// Basic/Bearer headers derived from settings; recomputed per serve.
    auth_headers: Vec<(String, String)>,
    /// Credential settings turned into headers; recomputed per serve.
    auth_excluded: BTreeSet<String>,
    /// Host auth flows: added settings (e.g. a Power BI embed token).
    host_generated: BTreeMap<String, String>,
    /// Host auth flows: settings never shown to the page.
    host_excluded: BTreeSet<String>,
    /// Host auth flows: headers (e.g. an OAuth bearer token), one per name.
    host_headers: Vec<(String, String)>,
    /// Host-chosen `Content-Type` per request name; see
    /// [`Registry::set_content_types`].
    content_types: BTreeMap<String, String>,
    /// Whether this serve waits for the ready signal (manifest or legacy
    /// setting); what [`Registry::rearm`] restores.
    waits_for_ready: bool,
    /// Bumped on every serve. Unlike the ready/abort ids it does not change
    /// on [`Registry::rearm`], so it tells "another load of this serve" apart
    /// from "this serve was replaced".
    serve_seq: u64,
    ready_to_render: bool,
    abort_requested: bool,
}

#[derive(Debug, Default)]
pub struct Registry {
    apps: HashMap<String, Entry>,
    /// Source of `Entry::serve_seq`; never reused.
    next_serve_seq: u64,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn serve(&mut self, req: ServeRequest) -> Served {
        let kind = EntrypointKind::detect(&req.entrypoint);
        let merged = merge(&req.settings, &req.secrets);

        // `screenly_render_notification` is legacy and kept so old apps keep
        // working. Remote apps never wait: their page is not ours to signal.
        let ready_to_render = match kind {
            EntrypointKind::Local => !req.ready_signal && !requires_legacy_ready(&merged),
            EntrypointKind::Remote => true,
        };

        let (headers, excluded) = match kind {
            EntrypointKind::Remote => auth_headers(&merged),
            EntrypointKind::Local => (Vec::new(), BTreeSet::new()),
        };

        let ready_id = self.generate_id(&[]);
        let abort_id = self.generate_id(&[&ready_id]);
        if !self.apps.contains_key(&req.name) {
            let id = self.generate_id(&[&ready_id, &abort_id]);
            self.apps.insert(
                req.name.clone(),
                Entry {
                    id,
                    ready_id: String::new(),
                    abort_id: String::new(),
                    count: 0,
                    kind,
                    source: req.source.clone(),
                    settings: BTreeMap::new(),
                    secrets: BTreeMap::new(),
                    auth_headers: Vec::new(),
                    auth_excluded: BTreeSet::new(),
                    host_generated: BTreeMap::new(),
                    host_excluded: BTreeSet::new(),
                    host_headers: Vec::new(),
                    content_types: BTreeMap::new(),
                    waits_for_ready: !ready_to_render,
                    serve_seq: 0,
                    ready_to_render,
                    abort_requested: false,
                },
            );
        }
        let entry = self.apps.get_mut(&req.name).expect("inserted above");

        entry.count += 1;
        entry.kind = kind;
        entry.source = req.source;
        entry.settings = req.settings;
        entry.secrets = req.secrets;
        // Recomputed, not appended: Octo appended per serve, so a refcounted
        // app accumulated duplicate Authorization headers, and a credential
        // dropped from settings stayed hidden forever.
        entry.auth_headers = headers;
        entry.auth_excluded = excluded;
        entry.ready_to_render = ready_to_render;
        entry.waits_for_ready = !ready_to_render;
        self.next_serve_seq += 1;
        entry.serve_seq = self.next_serve_seq;
        entry.abort_requested = false;
        entry.ready_id = ready_id;
        entry.abort_id = abort_id;

        tracing::info!(
            "Serving edge app {} ({} reference(s)), ready to render: {}",
            req.name,
            entry.count,
            ready_to_render
        );

        Served {
            id: entry.id.clone(),
            ready_id: entry.ready_id.clone(),
            abort_id: entry.abort_id.clone(),
            kind,
            ready_to_render,
        }
    }

    pub fn stop(&mut self, name: &str) {
        let Some(entry) = self.apps.get_mut(name) else {
            tracing::info!("App {name} is not served");
            return;
        };
        entry.count -= 1;
        if entry.count == 0 {
            tracing::info!("App {name} is no longer served");
            self.apps.remove(name);
        }
    }

    /// Names of every app being served.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.apps.keys().map(String::as_str)
    }

    pub fn is_served(&self, name: &str) -> bool {
        self.apps.contains_key(name)
    }

    pub fn app_id(&self, name: &str) -> Option<&str> {
        self.apps.get(name).map(|e| e.id.as_str())
    }

    /// `false` while the app still owes its ready signal, or is not served.
    pub fn ready_to_render(&self, name: &str) -> bool {
        self.apps.get(name).is_some_and(|e| e.ready_to_render)
    }

    pub fn ready_id(&self, name: &str) -> Option<&str> {
        self.apps.get(name).map(|e| e.ready_id.as_str())
    }

    pub fn abort_id(&self, name: &str) -> Option<&str> {
        self.apps.get(name).map(|e| e.abort_id.as_str())
    }

    fn name_for_id(&self, id: &str) -> Option<&str> {
        self.apps
            .iter()
            .find(|(_, e)| e.id == id)
            .map(|(n, _)| n.as_str())
    }

    /// Resolves `GET /edge/<id>/<path>`.
    pub fn lookup(&self, id: &str, path: &str) -> Lookup {
        let Some(name) = self.name_for_id(id) else {
            tracing::info!("App with id {} is not served", for_log(id));
            return Lookup::NotFound;
        };
        let path = path.trim_start_matches('/');
        if path == "screenly.js" {
            let entry = &self.apps[name];
            return Lookup::ScreenlyJs(ScreenlyJsContext {
                name: name.to_owned(),
                settings: self.js_settings(name),
                ready_id: entry.ready_id.clone(),
                abort_id: entry.abort_id.clone(),
                serve_seq: entry.serve_seq,
            });
        }
        let entry = &self.apps[name];
        match entry.source.lookup(path) {
            Some(file) => Lookup::File {
                content_type: entry
                    .content_types
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| content_type(path)),
                path: file,
            },
            None => Lookup::NotFound,
        }
    }

    /// `POST /edge/ready/<ready_id>`.
    pub fn signal_ready(&mut self, ready_id: &str) -> Signal {
        let Some((name, entry)) = self.apps.iter_mut().find(|(_, e)| e.ready_id == ready_id) else {
            tracing::info!("Ready signal for unknown ready id {}", for_log(ready_id));
            return Signal::NotFound;
        };
        if entry.ready_to_render {
            return Signal::Duplicate;
        }
        entry.ready_to_render = true;
        Signal::Accepted(Event::ReadyForRender {
            name: name.clone(),
            ready_id: ready_id.to_owned(),
        })
    }

    /// `POST /edge/abort/<abort_id>`. Independent of readiness: an app may
    /// abort whether or not it uses the ready signal.
    pub fn signal_abort(&mut self, abort_id: &str) -> Signal {
        let Some((name, entry)) = self.apps.iter_mut().find(|(_, e)| e.abort_id == abort_id) else {
            tracing::info!("Abort signal for unknown abort id {}", for_log(abort_id));
            return Signal::NotFound;
        };
        if entry.abort_requested {
            return Signal::Duplicate;
        }
        entry.abort_requested = true;
        Signal::Accepted(Event::Aborted {
            name: name.clone(),
            abort_id: abort_id.to_owned(),
        })
    }

    /// False once the app has been served again (or stopped) since `event`
    /// was raised: the event belongs to a page that is being replaced.
    pub fn is_current(&self, event: &Event) -> bool {
        match event {
            Event::ReadyForRender { name, ready_id } => self.ready_id(name) == Some(ready_id),
            Event::Aborted { name, abort_id } => self.abort_id(name) == Some(abort_id),
        }
    }

    /// Starts a new page load of `name`'s serve `serve_seq` (from
    /// [`ScreenlyJsContext`]): mints fresh ready/abort ids and lets them fire
    /// once more. For dev emulators, where reloading the page is a new run of
    /// the app; players serve again instead.
    ///
    /// Returns the new `(ready_id, abort_id)` for the page being loaded. The
    /// most recent load is the live one: signals carrying an earlier load's
    /// ids (a stale tab, a late request) no longer match and are ignored
    /// rather than counted for the new load. Concurrent loads of the same
    /// serve each succeed; the last one to get here wins. Returns `None`, and
    /// changes nothing, only when that serve is gone (stopped, or replaced by
    /// a later serve). The file id (`id`) does not change.
    pub fn rearm(&mut self, name: &str, serve_seq: u64) -> Option<(String, String)> {
        if self.apps.get(name)?.serve_seq != serve_seq {
            return None;
        }
        let new_ready = self.generate_id(&[]);
        let new_abort = self.generate_id(&[&new_ready]);
        let e = self.apps.get_mut(name).expect("checked above");
        e.ready_id = new_ready.clone();
        e.abort_id = new_abort.clone();
        e.ready_to_render = !e.waits_for_ready;
        e.abort_requested = false;
        Some((new_ready, new_abort))
    }

    /// Settings as the page sees them: settings, overridden by secrets, plus
    /// generated values, minus excluded keys.
    pub fn js_settings(&self, name: &str) -> BTreeMap<String, String> {
        let Some(e) = self.apps.get(name) else {
            return BTreeMap::new();
        };
        let mut merged = merge(&e.settings, &e.secrets);
        merged.extend(e.host_generated.clone());
        merged.retain(|k, _| !e.auth_excluded.contains(k) && !e.host_excluded.contains(k));
        merged
    }

    /// All settings and secrets, unfiltered, for host-side auth flows.
    pub fn merged_settings(&self, name: &str) -> BTreeMap<String, String> {
        self.apps
            .get(name)
            .map(|e| merge(&e.settings, &e.secrets))
            .unwrap_or_default()
    }

    /// App-specific headers the webview must attach to a remote
    /// entrypoint's requests: Basic/Bearer from settings, then whatever host
    /// auth flows set. Device headers (`X-Screenly-*`) are added by
    /// [`crate::EdgeServer::http_headers`], which knows the metadata.
    pub fn http_headers(&self, name: &str) -> Vec<(String, String)> {
        self.apps
            .get(name)
            .map(|e| {
                let mut headers = e.auth_headers.clone();
                headers.extend(e.host_headers.iter().cloned());
                headers
            })
            .unwrap_or_default()
    }

    /// Contents of the app's `screenly_inject.js`, if bundled.
    pub fn inject_script(&self, name: &str) -> Option<String> {
        let path = self.apps.get(name)?.source.lookup(INJECT_SCRIPT)?;
        match std::fs::read_to_string(&path) {
            Ok(s) => Some(s),
            Err(err) => {
                tracing::warn!("Failed to read {}: {err}", path.display());
                None
            }
        }
    }

    /// Host-side auth hook: expose `key` to the page (e.g. an embed token).
    pub fn set_generated_setting(&mut self, name: &str, key: &str, value: &str) {
        if let Some(e) = self.apps.get_mut(name) {
            e.host_generated.insert(key.to_owned(), value.to_owned());
        }
    }

    /// Host-side auth hook: hide `key` from the page.
    pub fn exclude_setting(&mut self, name: &str, key: &str) {
        if let Some(e) = self.apps.get_mut(name) {
            e.host_excluded.insert(key.to_owned());
        }
    }

    /// Host-side auth hook: set a header (e.g. an OAuth bearer token).
    /// Replaces an earlier host header of the same name (case-insensitive),
    /// so re-running a login flow on every serve does not pile up copies.
    /// Survives re-serves, so the page still on screen keeps its token.
    pub fn set_http_header(&mut self, name: &str, key: &str, value: &str) {
        if let Some(e) = self.apps.get_mut(name) {
            e.host_headers.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
            e.host_headers.push((key.to_owned(), value.to_owned()));
        }
    }

    /// Host hook: the `Content-Type` to send for each request name, in place
    /// of the guess from its extension. A host whose earlier server used its
    /// platform's MIME database (Qt's, in Octo) keeps sending what it always
    /// did. Replaces the previous map; names it leaves out are guessed.
    /// Survives re-serves, so set it after each serve.
    pub fn set_content_types(&mut self, name: &str, content_types: BTreeMap<String, String>) {
        if let Some(e) = self.apps.get_mut(name) {
            e.content_types = content_types;
        }
    }

    pub fn set_secrets(&mut self, name: &str, secrets: BTreeMap<String, String>) {
        if let Some(e) = self.apps.get_mut(name) {
            e.secrets = secrets;
        }
    }

    /// Random 64-bit id from the OS-seeded CSPRNG, unique across every id of
    /// every app and the ids in `taken` (minted earlier in the same serve).
    fn generate_id(&self, taken: &[&str]) -> String {
        loop {
            let id = rand::random::<u64>().to_string();
            let clash = taken.contains(&id.as_str())
                || self
                    .apps
                    .values()
                    .any(|e| e.id == id || e.ready_id == id || e.abort_id == id);
            if !clash {
                return id;
            }
        }
    }
}

fn merge(
    settings: &BTreeMap<String, String>,
    secrets: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = settings.clone();
    merged.extend(secrets.clone());
    merged
}

fn requires_legacy_ready(merged: &BTreeMap<String, String>) -> bool {
    merged.get(LEGACY_RENDER_NOTIFICATION).map(String::as_str) == Some("1")
}

fn auth_headers(merged: &BTreeMap<String, String>) -> (Vec<(String, String)>, BTreeSet<String>) {
    let mut headers = Vec::new();
    let mut excluded = BTreeSet::new();
    if let (Some(user), Some(pass)) = (
        merged.get(BASIC_AUTH_USERNAME),
        merged.get(BASIC_AUTH_PASSWORD),
    ) {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        headers.push(("Authorization".to_owned(), format!("Basic {token}")));
        excluded.insert(BASIC_AUTH_USERNAME.to_owned());
        excluded.insert(BASIC_AUTH_PASSWORD.to_owned());
    }
    if let Some(token) = merged.get(BEARER_TOKEN) {
        headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        excluded.insert(BEARER_TOKEN.to_owned());
    }
    (headers, excluded)
}

fn content_type(name: &str) -> String {
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    mime.essence_str().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::write(root.join("blob-index"), "<html></html>").unwrap();
        fs::write(root.join("blob-inject"), "console.log('inject')").unwrap();
        Fixture { _dir: dir, root }
    }

    fn req(f: &Fixture, name: &str, entrypoint: &str, settings: &[(&str, &str)]) -> ServeRequest {
        ServeRequest {
            name: name.into(),
            entrypoint: entrypoint.into(),
            ready_signal: false,
            source: AppSource::file_tree(
                &f.root,
                [
                    ("index.html".to_string(), "blob-index".to_string()),
                    (INJECT_SCRIPT.to_string(), "blob-inject".to_string()),
                ]
                .into(),
            ),
            settings: settings
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            secrets: BTreeMap::new(),
        }
    }

    #[test]
    fn host_content_types_replace_the_guess_and_survive_a_re_serve() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(&f, "app", "index.html", &[]));
        r.set_content_types(
            "app",
            [("index.html".into(), "text/x-custom".into())].into(),
        );
        let content_type_of = |r: &Registry, name: &str| match r.lookup(&s.id, name) {
            Lookup::File { content_type, .. } => content_type,
            other => panic!("{other:?}"),
        };
        assert_eq!(content_type_of(&r, "index.html"), "text/x-custom");
        assert_eq!(content_type_of(&r, INJECT_SCRIPT), "text/javascript");
        r.serve(req(&f, "app", "index.html", &[]));
        assert_eq!(content_type_of(&r, "index.html"), "text/x-custom");
        r.set_content_types("app", BTreeMap::new());
        assert_eq!(content_type_of(&r, "index.html"), "text/html");
        r.set_content_types("unknown", BTreeMap::new());
    }

    #[test]
    fn serves_files_and_screenly_js() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(&f, "app", "index.html", &[]));
        assert!(s.ready_to_render);
        match r.lookup(&s.id, "index.html") {
            Lookup::File { content_type, .. } => assert_eq!(content_type, "text/html"),
            other => panic!("{other:?}"),
        }
        match r.lookup(&s.id, "/screenly.js") {
            Lookup::ScreenlyJs(ctx) => {
                assert_eq!(ctx.name, "app");
                assert_eq!(ctx.ready_id, s.ready_id);
                assert_eq!(ctx.abort_id, s.abort_id);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(r.lookup(&s.id, "missing.css"), Lookup::NotFound);
        assert_eq!(r.lookup("nope", "index.html"), Lookup::NotFound);
    }

    #[test]
    fn ready_signal_fires_once() {
        let f = fixture();
        let mut r = Registry::new();
        let mut rq = req(&f, "app", "index.html", &[]);
        rq.ready_signal = true;
        let s = r.serve(rq);
        assert!(!s.ready_to_render);
        assert_eq!(
            r.signal_ready(&s.ready_id),
            Signal::Accepted(Event::ReadyForRender {
                name: "app".into(),
                ready_id: s.ready_id.clone()
            })
        );
        assert_eq!(r.signal_ready(&s.ready_id), Signal::Duplicate);
        assert_eq!(r.signal_ready("nope"), Signal::NotFound);
    }

    #[test]
    fn legacy_render_notification_setting_requires_ready() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(
            &f,
            "app",
            "index.html",
            &[(LEGACY_RENDER_NOTIFICATION, "1")],
        ));
        assert!(!s.ready_to_render);
    }

    #[test]
    fn previous_serve_cannot_abort_current_one() {
        let f = fixture();
        let mut r = Registry::new();
        let first = r.serve(req(&f, "app", "index.html", &[]));
        let second = r.serve(req(&f, "app", "index.html", &[]));
        assert_eq!(first.id, second.id, "file id is shared");
        assert_ne!(first.abort_id, second.abort_id);
        assert_eq!(r.signal_abort(&first.abort_id), Signal::NotFound);
        assert_eq!(
            r.signal_abort(&second.abort_id),
            Signal::Accepted(Event::Aborted {
                name: "app".into(),
                abort_id: second.abort_id.clone()
            })
        );
        assert_eq!(r.signal_abort(&second.abort_id), Signal::Duplicate);
    }

    #[test]
    fn previous_serve_cannot_mark_current_one_ready() {
        let f = fixture();
        let mut r = Registry::new();
        let mut rq = req(&f, "app", "index.html", &[]);
        rq.ready_signal = true;
        let on_screen = r.serve(rq.clone());
        assert!(matches!(
            r.signal_ready(&on_screen.ready_id),
            Signal::Accepted(_)
        ));
        let preloading = r.serve(rq);
        assert_eq!(on_screen.id, preloading.id, "file id is shared");
        assert_ne!(on_screen.ready_id, preloading.ready_id);
        // The page on screen signals again (e.g. after a data refresh).
        assert_eq!(r.signal_ready(&on_screen.ready_id), Signal::NotFound);
        assert_eq!(
            r.signal_ready(&preloading.ready_id),
            Signal::Accepted(Event::ReadyForRender {
                name: "app".into(),
                ready_id: preloading.ready_id.clone()
            })
        );
    }

    #[test]
    fn event_from_an_earlier_serve_is_not_current() {
        let f = fixture();
        let mut r = Registry::new();
        let mut rq = req(&f, "app", "index.html", &[]);
        rq.ready_signal = true;
        let on_screen = r.serve(rq.clone());
        let Signal::Accepted(ready) = r.signal_ready(&on_screen.ready_id) else {
            panic!("ready not accepted");
        };
        let Signal::Accepted(abort) = r.signal_abort(&on_screen.abort_id) else {
            panic!("abort not accepted");
        };
        assert!(r.is_current(&ready));
        assert!(r.is_current(&abort));

        // The host serves the app again before it gets to the events.
        r.serve(rq);
        assert!(!r.is_current(&ready));
        assert!(!r.is_current(&abort));

        r.stop("app");
        r.stop("app");
        assert!(!r.is_current(&ready), "a stopped app has no current events");
    }

    #[test]
    fn ids_are_distinct_within_a_serve() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(&f, "app", "index.html", &[]));
        assert_ne!(s.id, s.ready_id);
        assert_ne!(s.id, s.abort_id);
        assert_ne!(s.ready_id, s.abort_id);
    }

    #[test]
    fn host_headers_survive_reserve_and_do_not_duplicate() {
        let f = fixture();
        let mut r = Registry::new();
        r.serve(req(&f, "app", "https://example.com", &[]));
        r.set_http_header("app", "Authorization", "Bearer one");
        r.serve(req(&f, "app", "https://example.com", &[]));
        assert_eq!(
            r.http_headers("app"),
            vec![("Authorization".to_string(), "Bearer one".to_string())]
        );
        r.set_http_header("app", "authorization", "Bearer two");
        assert_eq!(
            r.http_headers("app"),
            vec![("authorization".to_string(), "Bearer two".to_string())]
        );
    }

    #[test]
    fn credential_exclusion_follows_current_settings() {
        let f = fixture();
        let mut r = Registry::new();
        r.serve(req(
            &f,
            "app",
            "https://example.com",
            &[(BEARER_TOKEN, "t")],
        ));
        assert!(!r.js_settings("app").contains_key(BEARER_TOKEN));
        // Same app re-served as a local app: no header, so nothing to hide.
        r.serve(req(&f, "app", "index.html", &[(BEARER_TOKEN, "t")]));
        assert!(r.http_headers("app").is_empty());
        assert_eq!(r.js_settings("app")[BEARER_TOKEN], "t");
    }

    fn seq(r: &Registry, s: &Served) -> u64 {
        match r.lookup(&s.id, "screenly.js") {
            Lookup::ScreenlyJs(ctx) => ctx.serve_seq,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rearm_starts_a_new_load_with_fresh_ids() {
        let f = fixture();
        let mut r = Registry::new();
        let mut rq = req(&f, "app", "index.html", &[]);
        rq.ready_signal = true;
        let s = r.serve(rq);
        assert!(matches!(r.signal_ready(&s.ready_id), Signal::Accepted(_)));
        assert!(matches!(r.signal_abort(&s.abort_id), Signal::Accepted(_)));

        let (ready, abort) = r.rearm("app", seq(&r, &s)).unwrap();
        assert_ne!(ready, s.ready_id);
        assert_ne!(abort, s.abort_id);
        assert_eq!(r.app_id("app"), Some(s.id.as_str()), "file id is stable");
        // The new load can signal once more...
        assert!(matches!(r.signal_ready(&ready), Signal::Accepted(_)));
        assert!(matches!(r.signal_abort(&abort), Signal::Accepted(_)));
        assert_eq!(r.signal_abort(&abort), Signal::Duplicate);

        // ...and an app that never waits for ready stays ready after a rearm.
        let s2 = r.serve(req(&f, "other", "index.html", &[]));
        let (ready2, _) = r.rearm("other", seq(&r, &s2)).unwrap();
        assert_eq!(r.signal_ready(&ready2), Signal::Duplicate);
    }

    #[test]
    fn signals_from_an_earlier_load_are_ignored_after_rearm() {
        let f = fixture();
        let mut r = Registry::new();
        let mut rq = req(&f, "app", "index.html", &[]);
        rq.ready_signal = true;
        let first_load = r.serve(rq);
        let (ready, abort) = r.rearm("app", seq(&r, &first_load)).unwrap();
        // The page from before the reload sends a late signal.
        assert_eq!(r.signal_ready(&first_load.ready_id), Signal::NotFound);
        assert_eq!(r.signal_abort(&first_load.abort_id), Signal::NotFound);
        // The current load is unaffected and still armed.
        assert!(matches!(r.signal_ready(&ready), Signal::Accepted(_)));
        assert!(matches!(r.signal_abort(&abort), Signal::Accepted(_)));
    }

    #[test]
    fn rearm_for_a_replaced_serve_does_nothing() {
        let f = fixture();
        let mut r = Registry::new();
        let mut rq = req(&f, "app", "index.html", &[]);
        rq.ready_signal = true;
        let old = r.serve(rq.clone());
        let old_seq = seq(&r, &old);
        r.stop("app");
        let new = r.serve(rq);
        assert!(matches!(r.signal_abort(&new.abort_id), Signal::Accepted(_)));
        // A request looked up for the old serve finishes late.
        assert_eq!(r.rearm("app", old_seq), None);
        assert_eq!(r.signal_abort(&new.abort_id), Signal::Duplicate);
        assert_eq!(r.ready_id("app"), Some(new.ready_id.as_str()));
    }

    #[test]
    fn concurrent_loads_of_the_same_serve_both_get_ids() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(&f, "app", "index.html", &[]));
        // Two loads take their snapshot before either re-arms.
        let (a, b) = (seq(&r, &s), seq(&r, &s));
        let first = r.rearm("app", a).expect("first load gets ids");
        let second = r.rearm("app", b).expect("second load gets ids too");
        assert_ne!(first, second);
        // The most recent load is the live one.
        assert_eq!(r.signal_abort(&first.1), Signal::NotFound);
        assert!(matches!(r.signal_abort(&second.1), Signal::Accepted(_)));
    }

    #[test]
    fn reserve_after_abort_can_abort_again() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(&f, "app", "index.html", &[]));
        assert!(matches!(r.signal_abort(&s.abort_id), Signal::Accepted(_)));
        let s2 = r.serve(req(&f, "app", "index.html", &[]));
        assert!(matches!(r.signal_abort(&s2.abort_id), Signal::Accepted(_)));
    }

    #[test]
    fn refcount_keeps_entry_until_last_stop_then_rotates_id() {
        let f = fixture();
        let mut r = Registry::new();
        let a = r.serve(req(&f, "app", "index.html", &[]));
        r.serve(req(&f, "app", "index.html", &[]));
        r.stop("app");
        assert!(r.is_served("app"));
        assert_eq!(r.app_id("app"), Some(a.id.as_str()));
        r.stop("app");
        assert!(!r.is_served("app"));
        r.stop("app"); // surplus stop is harmless
        assert!(!r.is_served("app"));
        let b = r.serve(req(&f, "app", "index.html", &[]));
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn remote_app_turns_credentials_into_headers_and_hides_them() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(
            &f,
            "app",
            "https://example.com",
            &[
                (BASIC_AUTH_USERNAME, "u"),
                (BASIC_AUTH_PASSWORD, "p"),
                (BEARER_TOKEN, "t"),
                ("greeting", "hi"),
            ],
        ));
        assert_eq!(s.kind, EntrypointKind::Remote);
        assert!(s.ready_to_render);
        let headers = r.http_headers("app");
        assert!(headers.contains(&("Authorization".into(), "Basic dTpw".into())));
        assert!(headers.contains(&("Authorization".into(), "Bearer t".into())));
        let js = r.js_settings("app");
        assert_eq!(js.len(), 1);
        assert_eq!(js["greeting"], "hi");

        // Re-serving must not duplicate headers.
        r.serve(req(
            &f,
            "app",
            "https://example.com",
            &[(BEARER_TOKEN, "t")],
        ));
        assert_eq!(r.http_headers("app").len(), 1);
    }

    #[test]
    fn secrets_override_settings_and_hooks_apply() {
        let f = fixture();
        let mut r = Registry::new();
        let mut rq = req(
            &f,
            "app",
            "index.html",
            &[("k", "setting"), ("client_secret", "s")],
        );
        rq.secrets.insert("k".into(), "secret".into());
        r.serve(rq);
        r.set_generated_setting("app", "embed_token", "tok");
        r.exclude_setting("app", "client_secret");
        let js = r.js_settings("app");
        assert_eq!(js["k"], "secret");
        assert_eq!(js["embed_token"], "tok");
        assert!(!js.contains_key("client_secret"));
        assert_eq!(r.merged_settings("app")["client_secret"], "s");
    }

    #[test]
    fn inject_script_is_read_through_the_file_tree() {
        let f = fixture();
        let mut r = Registry::new();
        r.serve(req(&f, "app", "index.html", &[]));
        assert_eq!(
            r.inject_script("app").as_deref(),
            Some("console.log('inject')")
        );
        assert_eq!(r.inject_script("other"), None);
    }

    #[test]
    fn entrypoint_detection() {
        assert_eq!(EntrypointKind::detect("index.html"), EntrypointKind::Local);
        assert_eq!(EntrypointKind::detect("https://x"), EntrypointKind::Remote);
        assert_eq!(EntrypointKind::detect("http://x"), EntrypointKind::Remote);
    }
}
