use super::codex_models;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::Read, time::Duration};

pub(super) const URL: &str = "https://api.openai.com/v1/models";

#[derive(Clone, Default, Deserialize)]
pub(super) struct Catalog {
    models: Vec<Model>,
}

#[derive(Clone, Deserialize)]
struct Model {
    slug: String,
    display_name: String,
    visibility: String,
    default_reasoning_level: Option<String>,
    supported_reasoning_levels: Option<Vec<Level>>,
}

#[derive(Clone, Deserialize)]
struct Level {
    effort: String,
    #[serde(rename = "description")]
    _description: Option<String>,
}

impl Catalog {
    pub(super) fn fetch(url: &str, token: &str) -> Option<Self> {
        const MAX_BYTES: u64 = 2 * 1024 * 1024;
        let response = ureq::AgentBuilder::new()
            .redirects(0)
            .build()
            .get(url)
            .timeout(Duration::from_secs(15))
            .set("Authorization", &format!("Bearer {token}"))
            .call()
            .ok()?;
        if response.status() != 200 {
            return None;
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .take(MAX_BYTES + 1)
            .read_to_end(&mut body)
            .ok()?;
        if body.len() as u64 > MAX_BYTES {
            return None;
        }
        let catalog: Self = serde_json::from_slice(&body).ok()?;
        catalog.models.iter().all(Model::valid).then_some(catalog)
    }

    pub(super) fn listed(&self, native: &[Value]) -> Vec<Value> {
        self.models
            .iter()
            .filter(|model| model.visibility == "list")
            .map(|model| {
                let mut row = native
                    .iter()
                    .find(|candidate| candidate["slug"] == model.slug)
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if row["capabilities"].is_null() {
                    row["capabilities"] = model.capabilities();
                }
                row["slug"] = json!(model.slug);
                row["name"] = json!(model.display_name);
                row["isCustom"] = json!(false);
                if let Some(options) = row["capabilities"]
                    .get_mut("optionDescriptors")
                    .and_then(Value::as_array_mut)
                {
                    options.retain(|option| option["id"] != "serviceTier");
                }
                row
            })
            .collect()
    }
}

impl Model {
    fn valid(&self) -> bool {
        !self.slug.is_empty()
            && !self.display_name.is_empty()
            && self
                .default_reasoning_level
                .as_ref()
                .is_none_or(|level| !level.is_empty())
            && self
                .supported_reasoning_levels
                .iter()
                .flatten()
                .all(|level| !level.effort.is_empty())
    }

    fn capabilities(&self) -> Value {
        let Some((default, levels)) = self
            .default_reasoning_level
            .as_ref()
            .zip(self.supported_reasoning_levels.as_ref())
        else {
            return Value::Null;
        };
        let efforts: Vec<_> = levels
            .iter()
            .map(|level| json!({"reasoningEffort":level.effort}))
            .collect();
        codex_models::capabilities(&json!({
            "model":self.slug, "defaultReasoningEffort":default, "supportedReasoningEfforts":efforts,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    fn serve(status: &str, body: &str) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/models", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut headers = BufReader::new(&stream).lines().map(Result::unwrap);
            assert_eq!(headers.next().as_deref(), Some("GET /v1/models HTTP/1.1"));
            assert!(
                headers
                    .take_while(|line| !line.is_empty())
                    .any(|line| line.eq_ignore_ascii_case("authorization: Bearer account-a"))
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (url, server)
    }

    #[test]
    fn direct_catalog_controls_visibility_order_and_names() {
        let (url, server) = serve(
            "200 OK",
            r#"{"models":[
            {"slug":"second","display_name":"Second from OpenAI","visibility":"list",
             "default_reasoning_level":"low","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
            {"slug":"hidden","display_name":"Hidden","visibility":"hidden"},
            {"slug":"first","display_name":"First from OpenAI","visibility":"list"}]}"#,
        );
        let catalog = Catalog::fetch(&url, "account-a").unwrap();
        server.join().unwrap();
        let rows = catalog.listed(&[
            json!({"slug":"first","name":"Cached first","capabilities":{"optionDescriptors":[{"id":"serviceTier"},{"id":"reasoningEffort"}]}}),
            json!({"slug":"not-entitled","name":"Cached other"}),
        ]);
        assert_eq!(
            rows.iter()
                .map(|row| row["slug"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["second", "first"]
        );
        assert_eq!(rows[0]["name"], "Second from OpenAI");
        assert_eq!(
            rows[0]["capabilities"]["optionDescriptors"][0],
            json!({
                "id":"reasoningEffort","label":"Reasoning","type":"select","currentValue":"low",
                "options":[{"id":"low","label":"Low","isDefault":true},{"id":"high","label":"High"}],
            })
        );
        assert_eq!(rows[1]["name"], "First from OpenAI");
        assert_eq!(
            rows[1]["capabilities"]["optionDescriptors"],
            json!([{"id":"reasoningEffort"}])
        );
    }

    #[test]
    fn direct_catalog_rejects_unavailable_or_malformed_responses() {
        for (status, body) in [
            ("503 Service Unavailable", "{}"),
            (
                "200 OK",
                r#"{"models":[{"slug":"","display_name":"Invalid","visibility":"hidden"}]}"#,
            ),
        ] {
            let (url, server) = serve(status, body);
            assert!(Catalog::fetch(&url, "account-a").is_none());
            server.join().unwrap();
        }
    }
}
