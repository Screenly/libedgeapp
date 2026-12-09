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
    assert!(js.contains(&format!("/edge/ready/{}", served.id)));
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
    let ready = format!("{origin}/edge/ready/{}", served.id);
    assert_eq!(client.post(&ready).send().await.unwrap().status(), 200);
    assert_eq!(client.post(&ready).send().await.unwrap().status(), 200);
    assert_eq!(
        events.recv().await,
        Some(Event::ReadyForRender { name: "app".into() })
    );

    let abort = format!("{origin}/edge/abort/{}", served.abort_id);
    assert_eq!(client.post(&abort).send().await.unwrap().status(), 200);
    assert_eq!(
        events.recv().await,
        Some(Event::Aborted { name: "app".into() })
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
