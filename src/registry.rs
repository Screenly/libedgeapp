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
//!   `abort_id` is minted per serve, so the outgoing page cannot abort the
//!   build that replaced it.
//! * Ready and abort each fire at most once per serve.
//! * Stopping the last reference forgets the app; serving it again rotates
//!   the id.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use base64::Engine as _;
use rand::Rng as _;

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
    pub abort_id: String,
    pub kind: EntrypointKind,
    /// `false` when the host must wait for [`Event::ReadyForRender`].
    pub ready_to_render: bool,
}

/// Something the page did that the host's playback logic must react to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    ReadyForRender { name: String },
    Aborted { name: String },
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
    ScreenlyJs { name: String },
    File { path: PathBuf, content_type: String },
    NotFound,
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    abort_id: String,
    count: u32,
    kind: EntrypointKind,
    source: AppSource,
    settings: BTreeMap<String, String>,
    secrets: BTreeMap<String, String>,
    /// Added by host-side auth flows (e.g. a Power BI embed token).
    generated: BTreeMap<String, String>,
    /// Never exposed to the page (credentials turned into headers).
    excluded: BTreeSet<String>,
    headers: Vec<(String, String)>,
    ready_to_render: bool,
    abort_requested: bool,
}

#[derive(Debug, Default)]
pub struct Registry {
    apps: HashMap<String, Entry>,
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

        let abort_id = self.generate_id();
        let fresh_id = self.generate_id();
        let entry = self.apps.entry(req.name.clone()).or_insert_with(|| Entry {
            id: fresh_id,
            abort_id: String::new(),
            count: 0,
            kind,
            source: req.source.clone(),
            settings: BTreeMap::new(),
            secrets: BTreeMap::new(),
            generated: BTreeMap::new(),
            excluded: BTreeSet::new(),
            headers: Vec::new(),
            ready_to_render,
            abort_requested: false,
        });

        entry.count += 1;
        entry.kind = kind;
        entry.source = req.source;
        entry.settings = req.settings;
        entry.secrets = req.secrets;
        // Recomputed, not appended: Octo appended per serve, so a refcounted
        // app accumulated duplicate Authorization headers.
        entry.headers = headers;
        entry.excluded.extend(excluded);
        entry.ready_to_render = ready_to_render;
        entry.abort_requested = false;
        entry.abort_id = abort_id;

        tracing::info!(
            "Serving edge app {} ({} reference(s)), ready to render: {}",
            req.name,
            entry.count,
            ready_to_render
        );

        Served {
            id: entry.id.clone(),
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

    pub fn is_served(&self, name: &str) -> bool {
        self.apps.contains_key(name)
    }

    pub fn app_id(&self, name: &str) -> Option<&str> {
        self.apps.get(name).map(|e| e.id.as_str())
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
            return Lookup::ScreenlyJs {
                name: name.to_owned(),
            };
        }
        match self.apps[name].source.lookup(path) {
            Some(file) => Lookup::File {
                content_type: content_type(path),
                path: file,
            },
            None => Lookup::NotFound,
        }
    }

    /// `POST /edge/ready/<id>`.
    pub fn signal_ready(&mut self, id: &str) -> Signal {
        let Some((name, entry)) = self.apps.iter_mut().find(|(_, e)| e.id == id) else {
            tracing::info!("Ready signal for unknown id {}", for_log(id));
            return Signal::NotFound;
        };
        if entry.ready_to_render {
            return Signal::Duplicate;
        }
        entry.ready_to_render = true;
        Signal::Accepted(Event::ReadyForRender { name: name.clone() })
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
        Signal::Accepted(Event::Aborted { name: name.clone() })
    }

    /// Settings as the page sees them: settings, overridden by secrets, plus
    /// generated values, minus excluded keys.
    pub fn js_settings(&self, name: &str) -> BTreeMap<String, String> {
        let Some(e) = self.apps.get(name) else {
            return BTreeMap::new();
        };
        let mut merged = merge(&e.settings, &e.secrets);
        merged.extend(e.generated.clone());
        merged.retain(|k, _| !e.excluded.contains(k));
        merged
    }

    /// All settings and secrets, unfiltered, for host-side auth flows.
    pub fn merged_settings(&self, name: &str) -> BTreeMap<String, String> {
        self.apps
            .get(name)
            .map(|e| merge(&e.settings, &e.secrets))
            .unwrap_or_default()
    }

    /// Headers the webview must attach to a remote entrypoint's requests.
    pub fn http_headers(&self, name: &str) -> Vec<(String, String)> {
        self.apps
            .get(name)
            .map(|e| e.headers.clone())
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
            e.generated.insert(key.to_owned(), value.to_owned());
        }
    }

    /// Host-side auth hook: hide `key` from the page.
    pub fn exclude_setting(&mut self, name: &str, key: &str) {
        if let Some(e) = self.apps.get_mut(name) {
            e.excluded.insert(key.to_owned());
        }
    }

    /// Host-side auth hook: attach a header (e.g. an OAuth bearer token).
    pub fn add_http_header(&mut self, name: &str, key: &str, value: &str) {
        if let Some(e) = self.apps.get_mut(name) {
            e.headers.push((key.to_owned(), value.to_owned()));
        }
    }

    pub fn set_secrets(&mut self, name: &str, secrets: BTreeMap<String, String>) {
        if let Some(e) = self.apps.get_mut(name) {
            e.secrets = secrets;
        }
    }

    /// Random 64-bit id, unique across both `id` and `abort_id` of every app.
    fn generate_id(&self) -> String {
        let mut rng = rand::thread_rng();
        loop {
            let id = rng.gen::<u64>().to_string();
            if !self.apps.values().any(|e| e.id == id || e.abort_id == id) {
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
    fn serves_files_and_screenly_js() {
        let f = fixture();
        let mut r = Registry::new();
        let s = r.serve(req(&f, "app", "index.html", &[]));
        assert!(s.ready_to_render);
        match r.lookup(&s.id, "index.html") {
            Lookup::File { content_type, .. } => assert_eq!(content_type, "text/html"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            r.lookup(&s.id, "/screenly.js"),
            Lookup::ScreenlyJs { name: "app".into() }
        );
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
            r.signal_ready(&s.id),
            Signal::Accepted(Event::ReadyForRender { name: "app".into() })
        );
        assert_eq!(r.signal_ready(&s.id), Signal::Duplicate);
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
            Signal::Accepted(Event::Aborted { name: "app".into() })
        );
        assert_eq!(r.signal_abort(&second.abort_id), Signal::Duplicate);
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
