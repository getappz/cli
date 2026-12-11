//! MCP `t3_theme_read`, as Node's `apps/server/src/mcp/toolkits/theme` and
//! `environmentTheme.ts` serve it.
use super::{MAX_TOTAL, has_colors, publishable, read_guarded, read_settings, valid_id, validate};
use serde_json::{Map, Value, json};
use std::{fs, path::Path};

/// Node's `THEME_GUIDE` (`packages/shared/src/themeCss.ts`), verbatim.
const GUIDE: &str = include_str!("../theme_guide.txt");
/// Node's `MOBILE_THEME_IDS`: the stock theme, then the built-ins.
const BUILT_IN: [&str; 6] = ["t3-code", "t3-chat", "grove", "ocean", "ember", "iris"];
const MAX_FILES: usize = 32;
const MAX_BACKGROUND: u64 = 16 * 1024 * 1024;
type Failure = (&'static str, String);

fn unavailable() -> Failure {
    (
        "orchestration_error",
        "The operation could not be completed.".into(),
    )
}

/// A theme file as Node's schema decodes it: known fields only, with names and colors trimmed.
fn decode(v: &Value) -> Option<Map<String, Value>> {
    if !validate(v) {
        return None;
    }
    let trimmed = |colors: &Value| -> Value {
        colors
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), json!(v.as_str().unwrap_or_default().trim())))
            .collect::<Map<_, _>>()
            .into()
    };
    let mut file = Map::new();
    if v.get("version").is_some() {
        file.insert("version".into(), json!(1));
    }
    file.insert("name".into(), json!(v["name"].as_str()?.trim()));
    file.insert("appearance".into(), v["appearance"].clone());
    for key in ["canvas", "accent"] {
        if let Some(x) = v.get(key) {
            file.insert(key.into(), x.clone());
        }
    }
    if let Some(colors) = v.get("colors") {
        file.insert("colors".into(), trimmed(colors));
    }
    if let Some(variants) = v.get("variants") {
        let picked = ["light", "dark"]
            .into_iter()
            .filter_map(|k| Some((k.to_owned(), trimmed(variants.get(k)?))))
            .collect::<Map<_, _>>();
        file.insert("variants".into(), picked.into());
    }
    if let Some(css) = v.get("css") {
        file.insert("css".into(), css.clone());
    }
    Some(file)
}

/// `findThemeBackground`: a regular file (not a link) of at most 16 MiB beside the theme.
fn has_background(dir: &Path, id: &str) -> bool {
    ["webp", "png", "jpg", "jpeg"].iter().any(|ext| {
        fs::symlink_metadata(dir.join(format!("{id}.{ext}")))
            .is_ok_and(|m| m.is_file() && m.len() <= MAX_BACKGROUND)
    })
}

/// `readPublishedThemes`: files sorted by name, at most 32 examined, unusable ones skipped,
/// stopping past 2 MiB in total. An unreadable directory has none.
fn scan(dir: &Path) -> Vec<(String, Map<String, Value>)> {
    let mut names = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect::<Vec<_>>();
    names.sort_unstable();
    let mut themes = Vec::new();
    let mut total = 0;
    let candidates = names.iter().filter_map(|name| {
        let id = name.strip_suffix(".json")?;
        (valid_id(id) && publishable(id)).then_some((id, name))
    });
    for (id, name) in candidates.take(MAX_FILES) {
        let Ok(raw) = read_guarded(&dir.join(name)) else {
            continue;
        };
        let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        if raw.trim().is_empty() {
            continue;
        }
        let Some(file) = serde_json::from_str(raw).ok().as_ref().and_then(decode) else {
            continue;
        };
        if !has_colors(&Value::Object(file.clone())) {
            continue;
        }
        total += raw.len();
        if total > MAX_TOTAL {
            break;
        }
        themes.push((id.to_owned(), file));
    }
    themes
}

/// `t3_theme_read`. Node gives it no caller check.
pub(crate) fn read(state: &Path, args: &Value) -> Result<Value, Failure> {
    let wanted = match args.get("themeId") {
        None => None,
        Some(Value::String(id)) if valid_id(id) => Some(id.as_str()),
        Some(_) => return Err(("invalid_params", "Invalid themeId.".into())),
    };
    let (_, settings) = read_settings(&state.join("settings.json")).map_err(|_| unavailable())?;
    let dir = state.join("themes");
    let published = scan(&dir);
    let theme = match wanted {
        None => None,
        Some(id) => Some(
            published
                .iter()
                .find(|(published, _)| published == id)
                .map(|(_, file)| file.clone())
                .ok_or_else(|| {
                    let ids = published
                        .iter()
                        .map(|(id, _)| id.as_str())
                        .collect::<Vec<_>>();
                    (
                        "invalid_request",
                        format!(
                            "Theme \"{id}\" is not a published theme. Available: {}.",
                            ids.join(", ")
                        ),
                    )
                })?,
        ),
    };
    let mut out = json!({
        "current": settings["defaultTheme"].as_str().unwrap_or_default(),
        "builtIn": BUILT_IN,
        "published": published.iter().map(|(id, file)| json!({
            "id": id,
            "name": file["name"],
            "hasCss": file.get("css").and_then(Value::as_str).is_some_and(|css| !css.is_empty()),
            "hasBackground": has_background(&dir, id),
        })).collect::<Vec<_>>(),
    });
    if let Some(theme) = theme {
        out["theme"] = theme.into();
    }
    out["themesDir"] = json!(dir.display().to_string());
    out["guide"] = json!(GUIDE);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn the_guide_is_node_s_verbatim() {
        assert_eq!(GUIDE.len(), 3793);
        assert_eq!(
            format!("{:x}", Sha256::digest(GUIDE.as_bytes())),
            "4199e62bb546cad317d72fdf5a77bea63d4d01bda10563b50471d1b46004f2ca"
        );
    }

    #[test]
    fn reads_published_themes_as_node_lists_and_decodes_them() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let themes = state.join("themes");
        fs::create_dir_all(&themes).unwrap();
        fs::write(state.join("settings.json"), r#"{"defaultTheme":"a-b"}"#).unwrap();
        // Node sorts by file name, so "a-b.json" comes before "a.json".
        fs::write(
            themes.join("a.json"),
            "\u{feff}{\"name\":\" Plain \",\"appearance\":\"light\",\"colors\":{\"canvas\":\" #fff \"},\"extra\":1}",
        )
        .unwrap();
        fs::write(
            themes.join("a-b.json"),
            r##"{"version":1,"name":"Dashed","appearance":"dark","canvas":"#101010","accent":"#7aa2f7","css":"x{}"}"##,
        )
        .unwrap();
        fs::write(themes.join("a-b.png"), [0u8; 4]).unwrap();
        // Skipped as Node skips them: no colors, a bad schema, a reserved id, not JSON.
        fs::write(
            themes.join("bare.json"),
            r#"{"name":"Bare","appearance":"dark"}"#,
        )
        .unwrap();
        fs::write(
            themes.join("bad.json"),
            r##"{"name":"Bad","appearance":"dim","canvas":"#000","accent":"#fff"}"##,
        )
        .unwrap();
        fs::write(
            themes.join("grove.json"),
            r##"{"name":"G","appearance":"dark","canvas":"#000","accent":"#fff"}"##,
        )
        .unwrap();
        fs::write(themes.join("blank.json"), "  ").unwrap();

        let out = read(state, &json!({})).unwrap();
        assert_eq!(out["current"], "a-b");
        assert_eq!(out["builtIn"], json!(BUILT_IN));
        assert_eq!(
            out["published"],
            json!([
                {"id":"a-b","name":"Dashed","hasCss":true,"hasBackground":true},
                {"id":"a","name":"Plain","hasCss":false,"hasBackground":false},
            ])
        );
        assert!(out.get("theme").is_none());
        assert_eq!(out["themesDir"], themes.display().to_string());
        let keys = out.as_object().unwrap().keys().collect::<Vec<_>>();
        assert_eq!(
            keys,
            ["current", "builtIn", "published", "themesDir", "guide"]
        );

        let one = read(state, &json!({"themeId":"a"})).unwrap();
        assert_eq!(
            one["theme"],
            json!({"name":"Plain","appearance":"light","colors":{"canvas":"#fff"}})
        );
        assert_eq!(
            read(state, &json!({"themeId":"grove"})).unwrap_err(),
            (
                "invalid_request",
                "Theme \"grove\" is not a published theme. Available: a-b, a.".to_owned()
            )
        );
        assert_eq!(
            read(state, &json!({"themeId":"Grove"})).unwrap_err().0,
            "invalid_params"
        );
    }

    #[test]
    fn without_themes_or_settings_nothing_is_published() {
        let tmp = tempfile::tempdir().unwrap();
        let out = read(tmp.path(), &json!({})).unwrap();
        assert_eq!(out["current"], "");
        assert_eq!(out["published"], json!([]));
        assert_eq!(
            read(tmp.path(), &json!({"themeId":"mine"})).unwrap_err().1,
            "Theme \"mine\" is not a published theme. Available: ."
        );
    }
}
