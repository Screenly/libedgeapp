# libedgeapp

The shared Screenly Edge App runtime: serve an app to a webview, generate
`screenly.js`, and run the ready/abort handshake. One implementation for every
host:

| Host | Today | With libedgeapp |
|---|---|---|
| Screenly CLI (`edge-app run`) | `warp` server + its own `screenly.js` generator | `EdgeServer` in emulator mode |
| Octo-Avenger viewer | Qt `EdgeServer` + `ScreenlyJSGenerator` (C++) | static lib through a cxx bridge, behind the same QML API |
| Anthias | nothing on `master` (an earlier attempt shelled out to the CLI) | `anthias_native` PyO3 binding |

## Layers

```
files        path containment (AppRoot), .ignore rules, file-tree vs directory sources
metadata     screenly.metadata, X-Screenly-* headers, mock-data.yml
screenly_js  the one screenly.js generator
registry     sans-IO serve/stop/ready/abort state machine (port of Octo's EdgeServer)
server       loopback HTTP front end (feature "server", axum/tokio)
```

`registry` has no I/O at all, so a host that keeps its own HTTP stack can
drive it directly, and every ready/abort/refcount rule is unit-tested without
sockets.

## HTTP contract

Same paths as Octo, so the QML keeps working:

- `GET /edge/<id>/<path>`: app files, streamed, with `Range`/`HEAD` support.
  `screenly.js?version=1` is virtual.
- `POST /edge/ready/<ready_id>`: `screenly.signalReadyForRendering()`.
- `POST /edge/abort/<abort_id>`: `screenly.signalAbort()`.

`ready_id` and `abort_id` are minted per serve and written into `screenly.js`,
so a page that is being replaced can neither mark its replacement ready nor
abort it. Octo used the app id for ready, which let the outgoing page mark
the incoming one ready early.

## Signals

An app tells the player about itself through two calls in `screenly.js`:

- `screenly.signalReadyForRendering()`: "I have rendered, show me". This only
  matters for apps with `ready_signal: true`; the host gets
  `Event::ReadyForRender` and can swap the app on screen.
- `screenly.signalAbort()`: the inverse, "do not show me" (no data, a failed
  login, nothing to display right now). The host gets `Event::Aborted` and
  should skip the app. Abort works whether or not the app uses the ready
  signal, and can arrive after ready.

On a player each signal fires at most once per serve; the app is served
again for its next slot. Dev emulators (the CLI) set `rearm_on_load`
instead: there, each load of `screenly.js` is a new page load with its own
ready/abort ids, so each signal fires at most once per page load, and
signals from an earlier load of the page are ignored.

`screenly.metadata` always carries `coordinates`, `hardware`, `hostname`,
`location`, `screen_name`, `screenly_version` and `tags` (`null`/`[]` when
unknown), so apps can index into them without guarding.

## Example

```rust
use libedgeapp::{AppSource, EdgeServer, Event, Metadata, ServeRequest, ServerConfig};

let (server, mut events) = EdgeServer::start(ServerConfig::default(), metadata).await?;
let served = server.serve(ServeRequest {
    name: asset_id.into(),
    entrypoint: "index.html".into(),
    ready_signal: manifest_ready_signal,
    source: AppSource::file_tree("/var/lib/screenly/apps", file_tree),
    settings,
    secrets,
});
webview.load(server.entry_url(&served, "index.html"));
if !served.ready_to_render {
    // wait for Event::ReadyForRender { name } on `events`
}
// Remote entrypoints: attach these to the webview's requests.
let headers = server.http_headers(asset_id);
// On exit:
server.shutdown().await;
```

See [docs/MIGRATION.md](docs/MIGRATION.md) for the per-consumer plan.

## C++ hosts

`libedgeapp-cxx` exposes `EdgeServer` to C++ through
[cxx](https://cxx.rs). It runs the server on its own Tokio runtime, so the
host needs none. Page events are queued rather than called back: watch
`event_fd()` in your event loop (Qt: `QSocketNotifier`) and, when it turns
readable, call `next_event()` until it returns false. Nothing touches host
objects from another thread.

The crate is an `rlib`. A host wraps it in its own `staticlib` crate:

```toml
[lib]
crate-type = ["staticlib"]

[dependencies]
libedgeapp-cxx = { git = "https://github.com/Screenly/libedgeapp", tag = "..." }
```

```rust
pub use libedgeapp_cxx;
```

and compiles against the generated header from that build's target
directory: `<target>/cxxbridge/libedgeapp-cxx/src/lib.rs.h` (with
`<target>/cxxbridge` on the include path, which also holds `rust/cxx.h`).

Link one Rust static library per binary. Each one carries its own copy of
the Rust standard library, so a second (with LTO, certainly) fails to link
with duplicate `std` symbols. A host that already links Rust code re-exports
it from the same wrapper crate:

```rust
pub use furiousfilter;
pub use libedgeapp_cxx;
```

Calls may come from any thread. `start` and `set_metadata_json` throw
`rust::Error` on failure. Events from a serve the host has since replaced
(the page being swapped out) are skipped by `next_event()`, which checks each
event as it hands it out; hosts that use
the Rust API directly get the same with `Registry::is_current`.

## Development

```
cargo test --workspace              # core, HTTP integration and C++ bridge tests
cargo test --no-default-features    # sans-IO core only
cargo clippy --workspace --all-targets -- -D warnings
```
