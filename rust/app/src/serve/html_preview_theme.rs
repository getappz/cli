use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::{Arc, LazyLock, Mutex, Weak};

#[derive(Clone)]
pub(crate) struct Theme {
    pub(crate) appearance: &'static str,
    colors: Map<String, Value>,
}

impl Theme {
    pub(crate) fn parse(value: &Value) -> Option<Self> {
        let appearance = match value["appearance"].as_str()? {
            "light" => "light",
            "dark" => "dark",
            _ => return None,
        };
        let colors = value["colors"].as_object()?;
        static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^--[a-z0-9-]{1,40}$").unwrap());
        static COLOR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?i:#[0-9a-f]{3,8}|[a-z]+|(?:rgba?|hsla?|oklch|oklab|lch|lab|hwb|color)\([a-z0-9.,%+ /-]+\))$").unwrap()
        });
        if colors.len() > 48
            || colors.iter().any(|(key, value)| {
                !KEY.is_match(key)
                    || !value
                        .as_str()
                        .is_some_and(|color| color.len() <= 96 && COLOR.is_match(color))
            })
        {
            return None;
        }
        Some(Self {
            appearance,
            colors: colors.clone(),
        })
    }

    pub(crate) fn apply(&self, fragment: &str) -> Option<String> {
        let decoded = percent_decode_str(fragment.strip_prefix("#t3-theme=")?)
            .decode_utf8()
            .ok()?;
        let mut theme: Value = serde_json::from_str(&decoded).ok()?;
        for (key, value) in theme["variables"].as_object_mut()? {
            if key != "--radius" && !key.starts_with("--font-") {
                if let Some(color) = self.colors.get(key) {
                    *value = color.clone();
                }
            }
        }
        Some(format!(
            "#t3-theme={}",
            utf8_percent_encode(&theme.to_string(), NON_ALPHANUMERIC)
        ))
    }
}

#[derive(Default)]
pub(crate) struct Viewers(Mutex<Vec<(String, Weak<Theme>)>>);

impl Viewers {
    pub(crate) fn register(&self, thread: &str, theme: &Arc<Theme>) {
        let mut entries = self.0.lock().unwrap();
        entries.retain(|(_, theme)| theme.strong_count() != 0);
        entries.push((thread.to_owned(), Arc::downgrade(theme)));
    }

    pub(crate) fn latest(&self, thread: &str) -> Option<Theme> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .filter(|(id, _)| id == thread)
            .find_map(|(_, theme)| theme.upgrade().map(|theme| (*theme).clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uses_latest_live_palette_for_the_thread() {
        let viewers = Viewers::default();
        let first = Arc::new(
            Theme::parse(&json!({
                "appearance":"dark", "colors":{"--background":"#123456", "--radius":"red"}
            }))
            .unwrap(),
        );
        let second = Arc::new(
            Theme::parse(&json!({
                "appearance":"light", "colors":{}
            }))
            .unwrap(),
        );
        viewers.register("thread", &first);
        viewers.register("thread", &second);
        assert_eq!(viewers.latest("thread").unwrap().appearance, "light");
        assert!(viewers.latest("other").is_none());
        drop(second);
        let palette = viewers.latest("thread").unwrap();
        let fragment = "#t3-theme=%7B%22variables%22%3A%7B%22--background%22%3A%22black%22%2C%22--radius%22%3A%228px%22%7D%7D";
        let applied = palette.apply(fragment).unwrap();
        let decoded = percent_decode_str(&applied[10..]).decode_utf8().unwrap();
        let value: Value = serde_json::from_str(&decoded).unwrap();
        assert_eq!(value["variables"]["--background"], "#123456");
        assert_eq!(value["variables"]["--radius"], "8px");
        drop(first);
        assert!(viewers.latest("thread").is_none());
    }
}
