#![cfg(feature = "server")]

use std::collections::BTreeMap;
use std::fs;

use libedgeapp::{AppSource, EdgeServer, Event, Metadata, ServeRequest, ServerConfig};

fn request(root: &std::path::Path, ready_signal: bool) -> ServeRequest {
    ServeRequest {
        name: "app".into(),
        entrypoint: "index.html".into(),
        ready_signal,
        source: AppSource::file_tree(
            root,
            [("index.html".to_string(), "blob".to_string())].into(),
        ),
        settings: [("greeting".to_string(), "hi".to_string())].into(),
        secrets: BTreeMap::new(),
    }
}

#[tokio::test]
async fn serves_files_screenly_js_and_signals() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "<html>ok</html>").unwrap();
    fs::write(dir.path().join("secret"), "nope").unwrap();

    let metadata = Metadata {
        hostname: Some("player-1".into()),
        ..Default::default()
    };
    let (server, mut events) = EdgeServer::start(ServerConfig::default(), metadata)
        .await
        .unwrap();
    let served = server.serve(request(dir.path(), true));
    assert!(!served.ready_to_render);
    let base = server.base_url(&served.id);
    assert_eq!(
        server.entry_url(&served, "index.html"),
        format!("{base}index.html")
    );

    let client = reqwest::Client::new();

    let index = client
        .get(format!("{base}index.html"))
        .send()
        .await
        .unwrap();
    assert_eq!(index.status(), 200);
    assert_eq!(index.headers()["content-type"], "text/html");
    assert!(index.headers()["cache-control"]
        .to_str()
        .unwrap()
        .contains("no-store"));
    assert_eq!(index.text().await.unwrap(), "<html>ok</html>");

    // Not in the file tree, even though it sits in the apps directory.
    assert_eq!(
        client
            .get(format!("{base}secret"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        client
            .get(format!("{base}../blob"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    let js = client
        .get(format!("{base}screenly.js?version=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(js.status(), 200);
    let js = js.text().await.unwrap();
    assert!(js.contains("\"hostname\": \"player-1\""));
    assert!(js.contains("\"greeting\": \"hi\""));
    assert!(js.contains(&format!("/edge/ready/{}", served.ready_id)));
    assert!(js.contains(&format!("/edge/abort/{}", served.abort_id)));
    assert!(js.contains("http://127.0.0.1:3030"));

    assert_eq!(
        client
            .get(format!("{base}screenly.js?version=2"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        client
            .get(format!("{base}screenly.js"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    let origin = format!("http://127.0.0.1:{}", server.port());
    let ready = format!("{origin}/edge/ready/{}", served.ready_id);
    assert_eq!(client.post(&ready).send().await.unwrap().status(), 200);
    assert_eq!(client.post(&ready).send().await.unwrap().status(), 200);
    assert_eq!(
        events.recv().await,
        Some(Event::ReadyForRender {
            name: "app".into(),
            ready_id: served.ready_id.clone()
        })
    );

    let abort = format!("{origin}/edge/abort/{}", served.abort_id);
    assert_eq!(client.post(&abort).send().await.unwrap().status(), 200);
    assert_eq!(
        events.recv().await,
        Some(Event::Aborted {
            name: "app".into(),
            abort_id: served.abort_id.clone()
        })
    );
    assert!(
        events.try_recv().is_err(),
        "duplicate ready must not re-emit"
    );

    assert_eq!(
        client
            .post(format!("{origin}/edge/abort/unknown"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    server.stop("app");
    assert_eq!(
        client
            .get(format!("{base}index.html"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test]
async fn cli_emulator_mode_serves_a_directory_with_no_op_signals() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("index.html"), "<html>dev</html>").unwrap();
    fs::write(dir.path().join("notes.txt"), "private").unwrap();
    fs::write(dir.path().join(".ignore"), "notes.txt\n").unwrap();

    let config = ServerConfig {
        signal_endpoints: false,
        ..Default::default()
    };
    let (server, _events) = EdgeServer::start(config, Metadata::emulator_default())
        .await
        .unwrap();
    let served = server.serve(ServeRequest {
        name: "dev".into(),
        entrypoint: "index.html".into(),
        ready_signal: false,
        source: AppSource::directory(dir.path()).unwrap(),
        settings: BTreeMap::new(),
        secrets: BTreeMap::new(),
    });
    let base = server.base_url(&served.id);
    let client = reqwest::Client::new();

    assert_eq!(
        client
            .get(&base)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "<html>dev</html>"
    );
    assert_eq!(
        client
            .get(format!("{base}notes.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let js = client
        .get(format!("{base}screenly.js?version=1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!js.contains("fetch("));
    assert!(js.contains("Code Cafe Display"));
}

#[tokio::test]
async fn mock_data_provider_is_read_per_request_and_can_404() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("index.html"), "x").unwrap();
    let present = Arc::new(AtomicBool::new(false));
    let flag = present.clone();
    let config = ServerConfig {
        mock_data: Some(Arc::new(move |_name: &str| {
            flag.load(Ordering::SeqCst).then(|| libedgeapp::MockData {
                metadata: Metadata {
                    screen_name: Some("Mock".into()),
                    ..Default::default()
                },
                settings: [
                    ("k".to_string(), "mock".to_string()),
                    ("s".to_string(), "mock".to_string()),
                ]
                .into(),
            })
        })),
        ..Default::default()
    };
    let (server, _events) = EdgeServer::start(config, Metadata::default())
        .await
        .unwrap();
    let served = server.serve(ServeRequest {
        name: "dev".into(),
        entrypoint: "index.html".into(),
        ready_signal: false,
        source: AppSource::directory(dir.path()).unwrap(),
        settings: BTreeMap::new(),
        secrets: [("s".to_string(), "secret".to_string())].into(),
    });
    let url = format!("{}screenly.js?version=1", server.base_url(&served.id));

    assert_eq!(reqwest::get(&url).await.unwrap().status(), 404);
    present.store(true, Ordering::SeqCst);
    let js = reqwest::get(&url).await.unwrap().text().await.unwrap();
    assert!(js.contains("\"screen_name\": \"Mock\""));
    assert!(js.contains("\"k\": \"mock\""));
    assert!(
        js.contains("\"s\": \"secret\""),
        "secrets override mock settings"
    );
}

fn blob_request(root: &std::path::Path, name: &str, blob: &str, entrypoint: &str) -> ServeRequest {
    ServeRequest {
        name: "app".into(),
        entrypoint: entrypoint.into(),
        ready_signal: false,
        source: AppSource::file_tree(root, [(name.to_string(), blob.to_string())].into()),
        settings: BTreeMap::new(),
        secrets: BTreeMap::new(),
    }
}

#[tokio::test]
async fn files_support_range_and_head_with_the_requested_names_type() {
    let dir = tempfile::tempdir().unwrap();
    // Content-addressed blob: no extension, so the type must come from the name.
    fs::write(dir.path().join("Xy7blob"), b"0123456789").unwrap();
    let (server, _events) = EdgeServer::start(ServerConfig::default(), Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(
        dir.path(),
        "media/clip.mp4",
        "Xy7blob",
        "index.html",
    ));
    let url = format!("{}media/clip.mp4", server.base_url(&served.id));
    let client = reqwest::Client::new();

    let partial = client
        .get(&url)
        .header("Range", "bytes=2-5")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 206);
    assert_eq!(partial.headers()["content-type"], "video/mp4");
    assert_eq!(partial.headers()["content-range"], "bytes 2-5/10");
    assert!(partial.headers()["cache-control"]
        .to_str()
        .unwrap()
        .contains("no-store"));
    assert_eq!(partial.bytes().await.unwrap().as_ref(), b"2345");

    let head = client.head(&url).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], "10");
    assert_eq!(head.headers()["accept-ranges"], "bytes");
}

#[tokio::test]
async fn a_host_chosen_content_type_replaces_the_guess() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "export {}").unwrap();
    let (server, _events) = EdgeServer::start(ServerConfig::default(), Metadata::default())
        .await
        .unwrap();
    let mut req = blob_request(dir.path(), "worker.cjs", "blob", "index.html");
    if let AppSource::FileTree { tree, .. } = &mut req.source {
        tree.insert("clip.wav".into(), "blob".into());
    }
    let served = server.serve(req);
    server.with_registry(|r| {
        r.set_content_types(
            "app",
            [("worker.cjs".into(), "text/javascript".into())].into(),
        )
    });

    let client = reqwest::Client::new();
    let get = |name: &str| {
        client
            .get(format!("{}{name}", server.base_url(&served.id)))
            .send()
    };
    let chosen = get("worker.cjs").await.unwrap();
    assert_eq!(chosen.headers()["content-type"], "text/javascript");
    let guessed = get("clip.wav").await.unwrap();
    assert_eq!(guessed.headers()["content-type"], "audio/wav");
}

#[tokio::test]
async fn metadata_set_as_json_reaches_screenly_js_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _events) = EdgeServer::start(ServerConfig::default(), Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    // `location` null and numeric coordinates do not fit `Metadata`; nothing
    // may be added (`hardware`, `screenly_version`) or dropped.
    let metadata = serde_json::json!({
        "coordinates": [40.73, -73.94],
        "hostname": "player-1",
        "location": null,
        "screen_name": "Lobby",
        "tags": ["a"],
        "custom": {"nested": true}
    });
    server.set_metadata_json(metadata.clone());

    let js = reqwest::get(format!(
        "{}screenly.js?version=1",
        server.base_url(&served.id)
    ))
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    let start = js.find("metadata: ").unwrap() + "metadata: ".len();
    let end = js.find(",\nsettings: ").unwrap();
    let rendered: serde_json::Value = serde_json::from_str(&js[start..end]).unwrap();
    assert_eq!(rendered, metadata);

    // The headers still come from what parses; with numeric coordinates
    // nothing does.
    assert!(server
        .http_headers("app")
        .iter()
        .all(|(k, _)| !k.starts_with("X-Screenly")));
    server.set_metadata_json(serde_json::json!({"hostname": "player-2"}));
    assert!(server
        .http_headers("app")
        .contains(&("X-Screenly-hostname".into(), "player-2".into())));
}

#[tokio::test]
async fn shutdown_stops_the_server_and_dropping_handles_does_not() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "x").unwrap();
    let (server, _events) = EdgeServer::start(ServerConfig::default(), Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let url = format!("{}index.html", server.base_url(&served.id));

    // A dropped clone must not take the server down.
    drop(server.clone());
    assert_eq!(reqwest::get(&url).await.unwrap().status(), 200);

    server.shutdown().await;
    server.shutdown().await; // idempotent
    assert!(
        reqwest::get(&url).await.is_err(),
        "connection should be refused"
    );
}

#[tokio::test]
async fn http_headers_combine_device_and_app_headers() {
    let dir = tempfile::tempdir().unwrap();
    let metadata = Metadata {
        hostname: Some("player-1".into()),
        ..Default::default()
    };
    let (server, _events) = EdgeServer::start(ServerConfig::default(), metadata)
        .await
        .unwrap();
    let mut req = blob_request(dir.path(), "index.html", "blob", "https://example.com");
    req.settings
        .insert("screenly_http_bearer_token".into(), "t".into());
    server.serve(req);
    let headers = server.http_headers("app");
    assert!(headers.contains(&("X-Screenly-hostname".into(), "player-1".into())));
    assert!(headers.contains(&("Authorization".into(), "Bearer t".into())));
    assert!(server.http_headers("unknown").is_empty());
}

#[tokio::test]
async fn screenly_js_for_a_stopped_app_is_404() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "x").unwrap();
    let (server, _events) = EdgeServer::start(ServerConfig::default(), Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let url = format!("{}screenly.js?version=1", server.base_url(&served.id));
    assert_eq!(reqwest::get(&url).await.unwrap().status(), 200);
    server.stop("app");
    assert_eq!(reqwest::get(&url).await.unwrap().status(), 404);
}

#[tokio::test]
async fn screenly_js_points_at_the_current_serves_ids() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "x").unwrap();
    let (server, _events) = EdgeServer::start(ServerConfig::default(), Metadata::default())
        .await
        .unwrap();
    let first = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let second = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let js = reqwest::get(format!(
        "{}screenly.js?version=1",
        server.base_url(&second.id)
    ))
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(js.contains(&format!("/edge/ready/{}", second.ready_id)));
    assert!(!js.contains(&format!("/edge/ready/{}", first.ready_id)));
    // Known metadata keys are present even with no device metadata.
    assert!(js.contains("\"tags\": []"));
}

// `#[tokio::test]` is single-threaded: the server task cannot run between
// the two manual polls below, so both callers must still be waiting.
#[tokio::test]
async fn concurrent_shutdowns_on_clones_all_wait_for_the_server_to_stop() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let (server, _events) = EdgeServer::start(ServerConfig::default(), Metadata::default())
        .await
        .unwrap();
    let (a, b) = (server.clone(), server.clone());
    let first = a.shutdown();
    let second = b.shutdown();
    tokio::pin!(first, second);

    let mut cx = Context::from_waker(Waker::noop());
    assert!(first.as_mut().poll(&mut cx).is_pending());
    assert!(
        matches!(second.as_mut().poll(&mut cx), Poll::Pending),
        "a second caller returned before the server had stopped"
    );

    first.await;
    second.await;
    let url = format!("http://127.0.0.1:{}/", server.port());
    assert!(reqwest::get(&url).await.is_err());
}

/// The URL `screenly.js` posts to for `signal` ("ready" or "abort").
fn signal_url(js: &str, signal: &str) -> String {
    let marker = format!("/edge/{signal}/");
    let at = js.find(&marker).expect("signal URL in screenly.js");
    let start = js[..at].rfind('"').unwrap() + 1;
    let end = at + js[at..].find('"').unwrap();
    js[start..end].to_owned()
}

/// The abort id a page reports: the last segment of its abort URL.
fn aborted(signal_url: &str) -> Option<Event> {
    Some(Event::Aborted {
        name: "app".into(),
        abort_id: signal_url.rsplit('/').next().unwrap().to_owned(),
    })
}

async fn load_screenly_js(client: &reqwest::Client, url: &str) -> String {
    let resp = client.get(url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    resp.text().await.unwrap()
}

#[tokio::test]
async fn abort_reaches_the_host_and_rearm_on_load_reports_it_once_per_load() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "x").unwrap();
    let config = ServerConfig {
        rearm_on_load: true,
        ..Default::default()
    };
    let (server, mut events) = EdgeServer::start(config, Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let js_url = format!("{}screenly.js?version=1", server.base_url(&served.id));
    let client = reqwest::Client::new();

    for _load in 0..2 {
        // A page load fetches screenly.js, then the app calls signalAbort().
        let abort = signal_url(&load_screenly_js(&client, &js_url).await, "abort");
        assert_eq!(client.post(&abort).send().await.unwrap().status(), 200);
        assert_eq!(events.recv().await, aborted(&abort));
        // A second abort within the same load is not reported again.
        assert_eq!(client.post(&abort).send().await.unwrap().status(), 200);
        assert!(events.try_recv().is_err());
    }
}

#[tokio::test]
async fn signals_from_a_page_loaded_before_a_reload_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "x").unwrap();
    let config = ServerConfig {
        rearm_on_load: true,
        ..Default::default()
    };
    let (server, mut events) = EdgeServer::start(config, Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let js_url = format!("{}screenly.js?version=1", server.base_url(&served.id));
    let client = reqwest::Client::new();

    let old_page = load_screenly_js(&client, &js_url).await;
    let new_page = load_screenly_js(&client, &js_url).await;
    assert_ne!(
        signal_url(&old_page, "abort"),
        signal_url(&new_page, "abort")
    );

    // The stale page (an old tab, or a late request) signals after the reload.
    for signal in ["ready", "abort"] {
        let resp = client
            .post(signal_url(&old_page, signal))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }
    assert!(
        events.try_recv().is_err(),
        "stale signals must not reach the host"
    );

    // The current page still can.
    let abort = signal_url(&new_page, "abort");
    assert_eq!(client.post(&abort).send().await.unwrap().status(), 200);
    assert_eq!(events.recv().await, aborted(&abort));
}

#[tokio::test]
async fn rejected_screenly_js_requests_do_not_start_a_new_load() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "x").unwrap();
    let mock_present = Arc::new(AtomicBool::new(true));
    let flag = mock_present.clone();
    let config = ServerConfig {
        rearm_on_load: true,
        mock_data: Some(Arc::new(move |_name: &str| {
            flag.load(Ordering::SeqCst)
                .then(libedgeapp::MockData::default)
        })),
        ..Default::default()
    };
    let (server, mut events) = EdgeServer::start(config, Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let base = server.base_url(&served.id);
    let client = reqwest::Client::new();

    let page = load_screenly_js(&client, &format!("{base}screenly.js?version=1")).await;
    let abort = signal_url(&page, "abort");
    client.post(&abort).send().await.unwrap();
    assert_eq!(events.recv().await, aborted(&abort));

    // Neither a bad version nor a 404 from missing mock data is a page load:
    // the loaded page's ids stay valid and its abort stays consumed.
    let bad = client
        .get(format!("{base}screenly.js?version=2"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 404);
    mock_present.store(false, Ordering::SeqCst);
    let missing = client
        .get(format!("{base}screenly.js?version=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    assert_eq!(client.post(&abort).send().await.unwrap().status(), 200);
    assert!(
        events.try_recv().is_err(),
        "duplicate abort must not be reported"
    );
}

#[tokio::test]
async fn concurrent_loads_of_one_serve_all_get_screenly_js() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blob"), "x").unwrap();
    let config = ServerConfig {
        rearm_on_load: true,
        ..Default::default()
    };
    let (server, mut events) = EdgeServer::start(config, Metadata::default())
        .await
        .unwrap();
    let served = server.serve(blob_request(dir.path(), "index.html", "blob", "index.html"));
    let js_url = format!("{}screenly.js?version=1", server.base_url(&served.id));
    let client = reqwest::Client::new();

    // Many tabs / quick reloads at once: none of them may 404.
    let loads = (0..32).map(|_| {
        let (client, url) = (client.clone(), js_url.clone());
        tokio::spawn(async move { client.get(&url).send().await.unwrap() })
    });
    let mut pages = Vec::new();
    for load in loads {
        let resp = load.await.unwrap();
        assert_eq!(resp.status(), 200);
        pages.push(resp.text().await.unwrap());
    }

    // Exactly one of them is the live load; its abort is reported.
    let mut accepted = Vec::new();
    for page in &pages {
        let abort = signal_url(page, "abort");
        if client.post(&abort).send().await.unwrap().status() == 200 {
            accepted.push(abort);
        }
    }
    assert_eq!(accepted.len(), 1);
    assert_eq!(events.recv().await, aborted(&accepted[0]));
}
