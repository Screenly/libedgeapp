# Migration plan

Read from Screenly/cli `9f7396e`, Screenly/Octo-Avenger `da38398b8` and
Screenly/Anthias `5555c448`.

## What was duplicated, and how it had drifted

| Concern | CLI (`src/commands/edge_app/server.rs`) | Octo (`viewer/screenly-lib/edge-apps/`) | libedgeapp |
|---|---|---|---|
| `screenly.js` generator | own copy | `screenlyjsgenerator.cpp` | `screenly_js::render` |
| `signalReadyForRendering` | `function() {}` | POSTs `/edge/ready/<id>` (the app id, so the outgoing page can mark its replacement ready) | POSTs `/edge/ready/<ready_id>` (minted per serve), or a logging no-op in emulator mode |
| `signalAbort` | **missing**, so apps calling it throw under the emulator | POSTs `/edge/abort/<abort_id>` | always present |
| `cors_proxy_url` | `:8080` (nothing listens there) | `:3030` (`warp-cors` in the snap) | configurable, default 3030; the CLI keeps 8080 for now |
| File serving | whole directory minus `.ignore` | `file_tree` only, canonical containment check | both, through the one containment check |
| Path traversal | relies on `warp::fs::dir` | `resolveAppFile` | `AppRoot::resolve` (Octo's rules, tested) |
| Remote auth headers | none | Basic/Bearer from settings, hidden from JS | same |
| Mock metadata | all six fields required (this tripped Anthias) | n/a | every field optional, unknown fields pass through |

Bugs fixed in the port:

- Octo: `updateHeadersAndSecretsForAuth` appended headers on every serve, so a
  refcounted remote app collected duplicate `Authorization` headers. They are
  now recomputed per serve; host-set headers replace by name.
- Octo: ready was keyed on the app id, which is shared by the page on screen
  and the page preloading behind it, so a repeat ready from the old page let
  the new one on screen before it had rendered. Ready now has a per-serve id,
  like abort.
- CLI: `.ignore` wildcards only escaped `.`, so `+`, `(`, `?` acted as regex
  syntax and `file(1)*.txt` never matched its file. Patterns are now fully
  escaped. A symlink to an ignored file no longer serves it under another
  name.

## Repository

1. Create `Screenly/libedgeapp` (MIT, so it can link into Octo (proprietary)
   and Anthias (GPL-2.0)). Push this tree as the initial commit.
2. Make it a workspace once a second crate exists:
   - `libedgeapp/`: this crate.
   - `libedgeapp-cxx/`: the Octo bridge (phase 3). `staticlib`.
   PyO3 bindings stay in Anthias's `anthias_native` so Python packaging stays
   in one place.
3. CI: `cargo test`, `cargo test --no-default-features`, clippy `-D warnings`,
   and a cross-build for `aarch64-unknown-linux-gnu` (Pi players).
4. Consumers pin a git tag (`libedgeapp = { git = "...", tag = "v0.1.0" }`)
   until the crate is published.

## Phase 1: Screenly CLI (prepared, branch `refactor/use-libedgeapp`)

Done on a local branch; it uses a path dependency until the repo exists.

- `run_server` is now ~40 lines on `EdgeServer`: directory source, emulator
  metadata, signals off, and a `MockDataProvider` that re-reads
  `mock-data.yml` per request. Edits still show on reload, and a missing file
  still 404s `screenly.js` with the same hint.
- `warp` is gone from the dependency tree; `Metadata`, `MockData`,
  `format_js` and friends were deleted from the CLI.
- All 222 CLI tests pass. The byte-exact `screenly.js` assertion became a
  semantic one, because the output now matches the player's format.
- User-visible changes: the URL is `/edge/<random id>/index.html`, not
  `/edge/1/index.html` (it is printed and opened as before), and `screenly.js`
  gains `signalAbort`.

To land: swap the path dependency for the git tag and open the PR.
Follow-up: `commands::ignorer::Ignorer` (still used by `deploy`) should switch
to `libedgeapp::Ignorer` so deploy and run cannot disagree about what is in an
app.

## Phase 2: Anthias

`master` has no Edge App support. The knowledge base
(`.claude/skills/anthias-viewer/SKILL.md`, "Edge App CLI runtime") describes an
attempt that ran `screenly edge-app run` in the viewer container. It needed a
CLI built from source per board, a fake `API_TOKEN`, an `xdg-open` shim,
byte-exact mock data and a Python CORS proxy. All of that goes away.

1. Add `libedgeapp = { git = ..., default-features = true }` to
   `rust/anthias_native` and expose a `#[pyclass] EdgeServer` behind the
   existing `python` feature. Own a Tokio runtime on a background thread and
   return `serve()` → `(url, ready_to_render)`. Events go to a
   `queue.SimpleQueue` or a callback.
   `unsafe_code = "forbid"` is unaffected: PyO3 and libedgeapp need no
   `unsafe` in Anthias.
2. `anthias_viewer` calls it for Edge App assets and hands the URL to the
   webview over the existing D-Bus path.
3. The CORS proxy is a gap. Either keep a tiny proxy or add one to libedgeapp
   (see "Not moved yet").

## Phase 3: Octo-Avenger

Octo already links Rust into the viewer: `furiousfilter` is built with
`ExternalProject_Add` + `cargo build` and linked as a `.a` in
`viewer/screenly-lib/CMakeLists.txt`. Not a second static library next to
it: two Rust static libraries in one binary each carry the standard library,
and with the workspace's LTO they fail to link. Instead, one `staticlib`
crate in `rust-services` re-exports both furiousfilter and `libedgeapp-cxx`
(from a git tag), and the viewer links only that.

1. `libedgeapp-cxx` (this repository) wraps `EdgeServer` with a
   `cxx::bridge`: `start`, `port`, `serve`, `stop`, `app_id`,
   `ready_to_render`, `served_apps`, `js_settings`, `merged_settings`,
   `http_headers`, `inject_script`, `set_metadata_json`, `set_secrets`, the
   auth hooks `set_generated_setting` / `exclude_setting` /
   `set_http_header`, and the free functions `is_local_entrypoint` and
   `assets_exist`. Dropping the server shuts it down. Events are queued: a
   `QSocketNotifier` on `event_fd()` calls `take_events()` on the GUI thread
   and emits the existing signals, so no callback crosses threads.
2. Keep `class EdgeServer : QObject` and its `Q_INVOKABLE` surface exactly as
   it is, so `EdgeAppSurfaceQt6.qml`, `ScreenlyWebViewQt6.qml` and
   `WebViewSurface.qml` do not change. Its body delegates to the bridge.
   Delete `screenlyjsgenerator.*`, the `QHttpServer` routes and
   `resolveAppFile`.
3. `PowerBiAuthManager` and `GenericOauth2Manager` stay in Qt for now. On
   success they call the auth hooks instead of mutating `EdgeApp` directly.
   The registry already exposes `merged_settings()` for their
   `isConfigValid` checks.
4. Secrets: Octo re-reads decrypted secrets from `ScreenlyMetadata` at
   `screenly.js` time. Call `set_secrets` on serve and again from
   `updateMetadata`.
5. Tests: `tests/testedgeserver.cpp` maps one-to-one onto the registry and
   server tests here (containment, refcount, ready/abort once, previous serve
   can neither ready nor abort the current one, auth exclusion, inject
   script). Keep a thin gtest smoke test
   over the bridge, and drop the rest once parity is confirmed.
6. Roll out behind a build flag (`USE_LIBEDGEAPP`) for one release, on a
   canary group first.

## Not moved yet (candidates)

- **Manifest types** (`EdgeAppManifest`, `Setting`, `SettingType`). Anthias
  needs them to install an app from a bundle. In the CLI they are tangled with
  the API client (`api::edge_app::setting`) and validation helpers. Moving
  them is its own PR: pull the serde types and validation into
  `libedgeapp::manifest` and leave the API calls in the CLI.
- **CORS proxy.** Players run `warp-cors` on 3030, the CLI points at a dead
  8080, and the Anthias attempt had a Python proxy. A `cors` feature in
  libedgeapp would give every host the same proxy.
- **OAuth / Power BI flows.** These are pure HTTP and could move behind an
  `auth` feature once Octo is on the lib, so Anthias gets Power BI apps for
  free.

## Open questions

1. Repo name and org: `Screenly/libedgeapp`?
2. Should the CLI switch `cors_proxy_url` to 3030 to match players, and
   perhaps start the proxy itself?
3. Publish to crates.io, or git tags only?
