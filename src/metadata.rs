//! Device metadata exposed to apps as `screenly.metadata`, and the CLI's
//! `mock-data.yml` that stands in for it during development.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::Error;

/// The CLI's mock data file name inside an Edge App directory.
pub const MOCK_DATA_FILENAME: &str = "mock-data.yml";

/// `screenly.metadata`. The well-known fields are typed; anything else the
/// player knows rides along in `extra` so the lib never has to be released
/// just to pass a new field through.
///
/// Known fields are always serialised, even when empty: apps index into
/// them (`screenly.metadata.tags.join(",")`, `coordinates[0]`), and a
/// missing key turns into a TypeError on the device. Unknown values are
/// `null`, empty lists are `[]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    #[serde(default)]
    pub coordinates: Vec<String>,
    #[serde(default)]
    pub hardware: Option<String>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub screen_name: Option<String>,
    #[serde(default)]
    pub screenly_version: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Metadata {
    /// The CLI's emulator defaults.
    pub fn emulator_default() -> Self {
        Self {
            coordinates: vec!["37.3861".into(), "-122.0839".into()],
            hardware: Some("x86".into()),
            hostname: Some("srly-t6kb0ta1jrd9o0w".into()),
            location: Some("Silicon Valley, USA".into()),
            screen_name: Some("Code Cafe Display".into()),
            screenly_version: None,
            tags: vec!["All Screens".into()],
            extra: Map::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("Metadata always serialises")
    }

    /// `X-Screenly-*` headers players attach to remote-entrypoint requests.
    /// Empty values are omitted, matching Octo's `addHeaderIfNotEmpty`.
    pub fn http_headers(&self) -> Vec<(String, String)> {
        let lat = self.coordinates.first().cloned();
        let lng = self.coordinates.get(1).cloned();
        let tags = (!self.tags.is_empty()).then(|| self.tags.join(","));
        [
            ("X-Screenly-hostname", self.hostname.clone()),
            ("X-Screenly-screen-name", self.screen_name.clone()),
            ("X-Screenly-location-name", self.location.clone()),
            ("X-Screenly-hardware", self.hardware.clone()),
            ("X-Screenly-version", self.screenly_version.clone()),
            ("X-Screenly-lat", lat),
            ("X-Screenly-lng", lng),
            ("X-Screenly-tags", tags),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.filter(|v| !v.is_empty()).map(|v| (k.to_owned(), v)))
        .collect()
    }
}

/// `mock-data.yml`: what `screenly edge-app run` serves instead of a real
/// device's metadata and settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MockData {
    pub metadata: Metadata,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
}

impl MockData {
    pub fn from_yaml(content: &str) -> Result<Self, Error> {
        Ok(serde_norway::from_str(content)?)
    }

    pub fn to_yaml(&self) -> Result<String, Error> {
        Ok(serde_norway::to_string(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_mock_data() {
        let yaml = r#"
metadata:
  coordinates: ["37.3861", "-122.0839"]
  hardware: x86
  hostname: srly-t6kb0ta1jrd9o0w
  location: Silicon Valley, USA
  screen_name: Code Cafe Display
  tags: [All Screens]
settings:
  greeting: hello
"#;
        let data = MockData::from_yaml(yaml).unwrap();
        assert_eq!(data.metadata, Metadata::emulator_default());
        assert_eq!(data.settings["greeting"], "hello");
    }

    #[test]
    fn mock_data_metadata_fields_are_optional() {
        // The CLI required all six; Anthias tripped over that. The lib does not.
        let data = MockData::from_yaml("metadata:\n  hostname: h\n").unwrap();
        assert_eq!(data.metadata.hostname.as_deref(), Some("h"));
    }

    #[test]
    fn empty_known_fields_are_still_serialised() {
        let m: Metadata =
            serde_json::from_str(r#"{"hostname":"h","tags":[],"coordinates":[]}"#).unwrap();
        let json = m.to_json();
        assert_eq!(json["tags"], serde_json::json!([]));
        assert_eq!(json["coordinates"], serde_json::json!([]));
        assert!(json["location"].is_null());
        for key in [
            "coordinates",
            "hardware",
            "hostname",
            "location",
            "screen_name",
            "screenly_version",
            "tags",
        ] {
            assert!(json.get(key).is_some(), "{key} missing");
        }
    }

    #[test]
    fn unknown_metadata_fields_pass_through() {
        let m: Metadata = serde_json::from_str(r#"{"hostname":"h","timezone":"UTC"}"#).unwrap();
        assert_eq!(m.to_json()["timezone"], "UTC");
    }

    #[test]
    fn headers_skip_empty_values() {
        let m = Metadata {
            hostname: Some("h".into()),
            location: Some(String::new()),
            coordinates: vec!["1".into(), "2".into()],
            tags: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        let h = m.http_headers();
        assert!(h.contains(&("X-Screenly-hostname".into(), "h".into())));
        assert!(h.contains(&("X-Screenly-lng".into(), "2".into())));
        assert!(h.contains(&("X-Screenly-tags".into(), "a,b".into())));
        assert!(!h.iter().any(|(k, _)| k == "X-Screenly-location-name"));
    }
}
