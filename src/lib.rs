//! Shared Screenly Edge App runtime.
//!
//! One implementation of "serve an Edge App to a webview" for every host:
//!
//! * **Screenly CLI** — `screenly edge-app run` (directory source, mock data,
//!   no-op signals).
//! * **Octo-Avenger** — the Qt viewer, linked as a static library through a
//!   C++ bridge (replaces `viewer/screenly-lib/edge-apps/edgeserver.cpp`).
//! * **Anthias** — the Python viewer, through `anthias_native`'s PyO3
//!   bindings.
//!
//! Layers, from the bottom:
//!
//! * [`files`] — path containment and `.ignore` rules.
//! * [`metadata`] / [`screenly_js`] — what the page sees.
//! * [`registry`] — sans-IO serve/stop/ready/abort state machine.
//! * [`server`] (feature `server`) — loopback HTTP front end.

pub mod files;
pub mod metadata;
pub mod registry;
pub mod screenly_js;
#[cfg(feature = "server")]
pub mod server;

pub use files::{AppRoot, AppSource, Ignorer};
pub use metadata::{Metadata, MockData, MOCK_DATA_FILENAME};
pub use registry::{
    EntrypointKind, Event, Lookup, Registry, ScreenlyJsContext, ServeRequest, Served, Signal,
};
#[cfg(feature = "server")]
pub use server::{EdgeServer, MockDataProvider, ServerConfig};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid .ignore pattern: {0}")]
    Ignore(#[from] regex::Error),
    #[error("invalid YAML: {0}")]
    Yaml(#[from] serde_norway::Error),
}
