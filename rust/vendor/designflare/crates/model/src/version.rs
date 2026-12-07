use serde_json::{Value, json};

pub const REFERENCE_VERSION: &str = "0.39.2";
pub const SCHEMA_VERSION: &str = "1.19.0";
pub const DTCG_VERSION: &str = "2025.10";

/// Reverse-domain key under which all designflare-specific data lives in DTCG `$extensions`.
pub const EXTENSION_KEY: &str = "com.designflare";

/// The extraction's hostname without a leading `www.`, or `unknown`.
fn domain_of(url: &Value) -> String {
    url.as_str()
        .filter(|url| !url.is_empty())
        .and_then(|url| url::Url::parse(url).ok())
        .and_then(|url| url.host_str().map(String::from))
        .map(|host| host.strip_prefix("www.").map(String::from).unwrap_or(host))
        .unwrap_or_else(|| "unknown".into())
}

/// Document-level `com.designflare` provenance block for DTCG `$extensions`, read off a
/// serialized extraction result (port of `buildDesignflareProvenance`).
pub fn build_designflare_provenance(result: &Value) -> Value {
    let or_null = |value: &Value| {
        if value.is_null() {
            Value::Null
        } else {
            value.clone()
        }
    };
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "toolVersion": or_null(&result["meta"]["designflareVersion"]),
        "specVersion": DTCG_VERSION,
        "generator": "designflare",
        "source": {
            "url": or_null(&result["url"]),
            "domain": domain_of(&result["url"]),
        },
        "extractedAt": or_null(&result["extractedAt"]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provenance_reads_url_version_and_timestamp() {
        let result = json!({
            "url": "https://www.Example.com/a",
            "extractedAt": "2026-01-01T00:00:00Z",
            "meta": {"designflareVersion": "0.39.2"},
        });
        let provenance = build_designflare_provenance(&result);
        assert_eq!(provenance["source"]["domain"], "example.com");
        assert_eq!(provenance["toolVersion"], "0.39.2");
        assert_eq!(provenance["specVersion"], DTCG_VERSION);
        let empty = build_designflare_provenance(&json!({"url": "not a url"}));
        assert_eq!(empty["source"]["domain"], "unknown");
        assert_eq!(empty["toolVersion"], Value::Null);
        assert_eq!(empty["extractedAt"], Value::Null);
    }
}
