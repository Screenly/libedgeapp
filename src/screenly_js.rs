//! Generates `screenly.js`, the object every Edge App reads its metadata and
//! settings from and signals readiness/abort through.
//!
//! Before this crate the CLI and Octo each had a generator and they had
//! drifted: the CLI hard-coded a no-op ready signal, had no `signalAbort`, and
//! pointed `cors_proxy_url` at port 8080 while players use 3030. There is now
//! one generator; the host only chooses the endpoints.

use std::collections::BTreeMap;

use serde_json::Value;

/// The only `screenly.js?version=` the runtime serves.
pub const SCREENLY_JS_VERSION: u32 = 1;

/// Where the generated functions talk to. `None` signal URLs produce a
/// function that only logs, which is what a dev emulator without a playback
/// state machine wants.
#[derive(Clone, Debug, Default)]
pub struct ScreenlyJsEndpoints {
    pub cors_proxy_url: String,
    pub ready_url: Option<String>,
    pub abort_url: Option<String>,
}

/// Renders `screenly.js`. Every value goes through `serde_json`, so settings
/// containing quotes, newlines or `</script>` cannot break out of the literal.
pub fn render(
    metadata: &Value,
    settings: &BTreeMap<String, String>,
    endpoints: &ScreenlyJsEndpoints,
) -> String {
    let metadata = serde_json::to_string_pretty(metadata).expect("JSON value serialises");
    let settings = serde_json::to_string_pretty(settings).expect("map serialises");
    let cors = json_str(&endpoints.cors_proxy_url);
    let ready = signal_fn(
        endpoints.ready_url.as_deref(),
        "readiness",
        "App ready for rendering signal sent.",
    );
    let abort = signal_fn(
        endpoints.abort_url.as_deref(),
        "abort",
        "App abort signal sent.",
    );

    format!(
        "var screenly = {{\n\
         metadata: {metadata},\n\
         settings: {settings},\n\
         cors_proxy_url: {cors},\n\
         signalReadyForRendering: {ready},\n\
         signalAbort: {abort}\n\
         }};\n"
    )
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).expect("string serialises")
}

fn signal_fn(url: Option<&str>, what: &str, ok_message: &str) -> String {
    match url {
        None => format!(
            "function() {{ console.log({}); }}",
            json_str(&format!("screenly: {what} signal (no-op in this runtime)"))
        ),
        Some(url) => format!(
            "function() {{\n\
             \x20   fetch({url}, {{ method: 'POST' }}).then(response => {{\n\
             \x20       if (!response.ok) throw new Error({err});\n\
             \x20       console.log({ok});\n\
             \x20   }}).catch(error => {{\n\
             \x20       console.error({errlog}, error);\n\
             \x20   }});\n\
             }}",
            url = json_str(url),
            err = json_str(&format!("Failed signaling {what}")),
            ok = json_str(ok_message),
            errlog = json_str(&format!("Error signaling {what}:")),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn contains_all_members() {
        let js = render(
            &json!({"hostname": "h"}),
            &settings(&[("a", "1")]),
            &ScreenlyJsEndpoints {
                cors_proxy_url: "http://127.0.0.1:3030".into(),
                ready_url: Some("http://127.0.0.1:9/edge/ready/1".into()),
                abort_url: Some("http://127.0.0.1:9/edge/abort/2".into()),
            },
        );
        assert!(js.starts_with("var screenly = {"));
        assert!(js.contains("\"hostname\": \"h\""));
        assert!(js.contains("\"a\": \"1\""));
        assert!(js.contains("cors_proxy_url: \"http://127.0.0.1:3030\""));
        assert!(js.contains("\"http://127.0.0.1:9/edge/ready/1\""));
        assert!(js.contains("\"http://127.0.0.1:9/edge/abort/2\""));
        assert!(js.contains("signalAbort:"));
    }

    #[test]
    fn escapes_hostile_values() {
        let js = render(
            &json!({}),
            &settings(&[("x", "\"};alert(1);//\n")]),
            &ScreenlyJsEndpoints::default(),
        );
        assert!(js.contains(r#""\"};alert(1);//\n""#));
    }

    #[test]
    fn no_op_signals_without_urls() {
        let js = render(
            &json!({}),
            &BTreeMap::new(),
            &ScreenlyJsEndpoints::default(),
        );
        assert!(!js.contains("fetch("));
        assert!(js.contains("signalReadyForRendering: function()"));
    }
}
