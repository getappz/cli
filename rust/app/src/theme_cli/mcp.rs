//! MCP `t3_theme_read` and `t3_theme_set`, as Node's `apps/server/src/mcp/toolkits/theme` and
//! `environmentTheme.ts` serve them.
use super::{
    MAX_FILE, MAX_TOTAL, has_colors, lock, now, publishable, read_guarded, read_settings,
    update_settings, valid_id, validate,
};
use crate::mcp_server::access::unavailable;
use serde_json::{Map, Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::{LazyLock, Mutex},
};

/// Node's `THEME_GUIDE` (`packages/shared/src/themeCss.ts`), verbatim.
const GUIDE: &str = include_str!("../theme_guide.txt");
/// Node's `MOBILE_THEME_IDS`: the stock theme, then the built-ins.
const BUILT_IN: [&str; 6] = ["t3-code", "t3-chat", "grove", "ocean", "ember", "iris"];
const MAX_FILES: usize = 32;
const MAX_BACKGROUND: u64 = 16 * 1024 * 1024;
type Failure = crate::mcp_server::access::Failure;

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

/// Node holds a publish semaphore and the caller thread's command lock through a set.
static SETTING: Mutex<()> = Mutex::new(());
const NOT_PUBLISHED: &str =
    "could not be published. The themes directory may be full or not writable.";

/// `t3_theme_set`. `check` is the caller check, run again once the lock is held, as Node does
/// after waiting for the thread's command lock.
pub(crate) fn set(
    state: &Path,
    args: &Value,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Value, Failure> {
    let params = |name: &str| ("invalid_params", format!("Invalid {name}."));
    let theme_id = match args.get("themeId") {
        None => None,
        Some(Value::String(id)) if valid_id(id) => Some(id.as_str()),
        Some(_) => return Err(params("themeId")),
    };
    let theme = match args.get("theme") {
        None => None,
        Some(theme) => Some(decode(theme).ok_or_else(|| params("theme"))?),
    };
    let appearance = match args.get("appearance").map(Value::as_str) {
        None => None,
        Some(Some(a @ ("light" | "dark" | "system"))) => Some(a),
        Some(_) => return Err(params("appearance")),
    };
    check()?;
    if theme_id.is_none() && (theme.is_some() || appearance.is_none()) {
        return Err((
            "invalid_request",
            "Give `themeId`, `appearance`, or both. `theme` needs a `themeId`.".into(),
        ));
    }
    let _held = SETTING.lock().unwrap_or_else(|e| e.into_inner());
    check()?;
    apply(state, theme_id, theme.as_ref(), appearance)?;
    let mut out = json!({});
    if let Some(id) = theme_id {
        out["themeId"] = json!(id);
    }
    if let Some(appearance) = appearance {
        out["appearance"] = json!(appearance);
    }
    out["published"] = json!(theme.is_some());
    Ok(out)
}

/// `EnvironmentThemeService.apply`: publish, then select; a failed select puts back what the
/// publish replaced.
fn apply(
    state: &Path,
    id: Option<&str>,
    theme: Option<&Map<String, Value>>,
    appearance: Option<&str>,
) -> Result<(), Failure> {
    let dir = state.join("themes");
    let select = || {
        let at = now();
        update_settings(&state.join("settings.json"), |o| {
            if let Some(id) = id {
                // The stock theme is an empty default with a set time.
                o.insert(
                    "defaultTheme".into(),
                    json!(if id == "t3-code" { "" } else { id }),
                );
                o.insert("defaultThemeSetAt".into(), json!(at));
            }
            if let Some(appearance) = appearance {
                o.insert("defaultAppearance".into(), json!(appearance));
                o.insert("defaultAppearanceSetAt".into(), json!(at));
            }
        })
        .map_err(|_| unavailable())
    };
    let Some(id) = id else {
        return select();
    };
    let refused = |problem: &str| ("invalid_request", format!("Theme \"{id}\" {problem}"));
    let Some(theme) = theme else {
        let known = BUILT_IN
            .iter()
            .map(|id| id.to_string())
            .chain(scan(&dir).into_iter().map(|(id, _)| id))
            .collect::<Vec<_>>();
        if !known.iter().any(|known| known == id) {
            return Err(refused(&format!(
                "is not a built-in or published theme. Available: {}.",
                known.join(", ")
            )));
        }
        return select();
    };
    if !publishable(id) {
        return Err(refused(
            "is not a valid theme id. Use lowercase letters, digits, and hyphens, and not a built-in name.",
        ));
    }
    if !has_colors(&Value::Object(theme.clone())) {
        return Err(refused(
            "has no colors. Give canvas and accent, or at least one color role.",
        ));
    }
    if theme
        .get("css")
        .and_then(Value::as_str)
        .is_some_and(css_loads_remote_files)
    {
        return Err(refused(
            "has CSS that loads files. Remove @import, image-set(), and url() that is not data: or #id.",
        ));
    }
    let contents = serde_json::to_string_pretty(theme).map_err(|_| refused(NOT_PUBLISHED))?;
    if contents.len() as u64 > MAX_FILE {
        return Err(refused(&format!("is larger than {MAX_FILE} bytes.")));
    }
    // Held through the settings write, so CLI and server publishers share one catalog snapshot.
    let _guard = lock(&dir, id).map_err(|e| {
        if e.ends_with("is busy. Try again.") {
            ("invalid_request", e)
        } else {
            refused(NOT_PUBLISHED)
        }
    })?;
    let destination = dir.join(format!("{id}.json"));
    let staging = dir.join(format!("{id}.json.staging-{}", std::process::id()));
    // Exclusive create: a link left at the staging path is removed, never written through.
    let replace = |next: &str| -> io::Result<()> {
        let _ = fs::remove_file(&staging);
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .and_then(|mut file| file.write_all(next.as_bytes()))
            .and_then(|()| fs::rename(&staging, &destination));
        if written.is_err() {
            let _ = fs::remove_file(&staging);
        }
        written
    };
    let previous = read_guarded(&destination).ok();
    // A file it cannot read back, such as one over the size limit, could not be restored.
    if previous.is_none() && fs::symlink_metadata(&destination).is_ok() {
        return Err(refused(
            "would replace a file that could not be backed up. Use another theme id.",
        ));
    }
    let served_before = scan(&dir).into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    let revert = || {
        let _ = match &previous {
            Some(previous) => replace(previous),
            None => fs::remove_file(&destination),
        };
    };
    replace(&contents).map_err(|_| refused(NOT_PUBLISHED))?;
    // The scan stops at its count and size limits, so this file can go unserved, or push another
    // theme out. Both count as a failed publish.
    let served = scan(&dir).into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    if !served.iter().any(|s| s == id) || !served_before.iter().all(|s| served.contains(s)) {
        revert();
        return Err(refused(NOT_PUBLISHED));
    }
    select().inspect_err(|_| revert())
}

/// Node's `themeCssLoadsRemoteFiles`: strings and comments removed, keeping `url(` where a
/// quoted url() can load a file, then `@import`, `image-set(`, `src(`, or a url() that is not
/// data: or #id. A pattern that fails to run counts as loading.
fn css_loads_remote_files(css: &str) -> bool {
    use fancy_regex::Regex;
    const ESCAPE: &str = r"\\(?:(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{1,5}(?![0-9a-fA-F]))(?:\r\n|[\n\r\f])?|\r\n|[^0-9a-fA-F])";
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        let string = format!(r#""(?:{ESCAPE}|[^"\\\n\r\f])*"|'(?:{ESCAPE}|[^'\\\n\r\f])*'"#);
        Regex::new(&format!(
            r#"(?i)/\*[\s\S]*?\*/|url\((?![ \t\n\f\r]*["'])([^)]*)|url\([ \t\n\f\r]*({string})|{string}|{ESCAPE}"#
        ))
        .unwrap()
    });
    static LOCAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)^[ \t\n\f\r]*["']?(?:data:|#)"#).unwrap());
    static LOADS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)@import|image-set\(|\bsrc\(|url\((?![ \t\n\f\r]*["']?(?:data:|#))"#)
            .unwrap()
    });
    let mut code = String::with_capacity(css.len());
    let mut last = 0;
    for token in TOKENS.captures_iter(css) {
        let Ok(token) = token else {
            return true;
        };
        let whole = token.get(0).expect("match");
        code.push_str(&css[last..whole.start()]);
        last = whole.end();
        let text = whole.as_str();
        if let Some(url) = token.get(1).or_else(|| token.get(2)) {
            if !LOCAL.is_match(url.as_str()).unwrap_or(false) {
                code.push_str("url(");
            }
        } else if !text.starts_with("/*") && !text.starts_with(['"', '\'']) {
            code.push_str(text);
        }
    }
    code.push_str(&css[last..]);
    LOADS.is_match(&code).unwrap_or(true)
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

    const SVG_WITH_OWN_GRADIENT: &str = "data:image/svg+xml,%3Csvg xmlns=%22http://www.w3.org/2000/svg%22%3E%3ClinearGradient id=%22g%22/%3E%3Crect fill=%22url(%23g)%22/%3E%3C/svg%3E";

    #[test]
    fn css_that_loads_files_is_found_as_node_s_check_finds_it() {
        // Node's themeCss.test.ts cases for themeCssLoadsRemoteFiles.
        let svg = format!(".repro {{ background-image: url('{SVG_WITH_OWN_GRADIENT}'); }}");
        for (css, loads) in [
            (
                r#"[data-chat-header]::after { content: "@import"; }"#,
                false,
            ),
            (r#".a::after { content: "say \"@import\""; }"#, false),
            (".a::after { content: \"a\\\r\n@import\"; }", false),
            (".a::after { content: \"\\22\r\n@import\"; }", false),
            (
                r#".a::after { content: "/*"; } /* note */ .b::after { content: "@import"; }"#,
                false,
            ),
            (
                r#"/* @import "x.css"; */ .a::after { content: "*/"; }"#,
                false,
            ),
            (
                ".a { background-image: url(data:image/svg+xml,%3Csvg%20xmlns=%22http://www.w3.org/2000/svg%22%3E%3C!--/*@import*/--%3E%3C/svg%3E); }",
                false,
            ),
            (r#"@import "x.css";"#, true),
            (r#".a\" {} @import "x.css"; .b\" {}"#, true),
            (r#".a::after { content: "\\"; } @import "x.css";"#, true),
            (
                ".a { background: url(https://example.invalid/x.png); }",
                true,
            ),
            (svg.as_str(), false),
        ] {
            assert_eq!(css_loads_remote_files(css), loads, "{css}");
        }
    }

    fn settings(state: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(state.join("settings.json")).unwrap()).unwrap()
    }
    fn file(path: std::path::PathBuf) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn sets_as_node_s_theme_toolkit_does() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let ok = || Ok(());
        let theme = json!({"name":"Agent Look","appearance":"dark","canvas":"#101010","accent":"#7aa2f7","css":"[data-chat-header] { border-bottom: 1px solid red; }"});
        // The cases in Node's handlers.test.ts.
        assert_eq!(
            set(state, &json!({"themeId":"agent-look","theme":theme}), ok).unwrap(),
            json!({"themeId":"agent-look","published":true})
        );
        assert_eq!(file(state.join("themes/agent-look.json")), theme);
        assert_eq!(settings(state)["defaultTheme"], "agent-look");
        assert_eq!(
            set(state, &json!({"themeId":"grove"}), ok).unwrap(),
            json!({"themeId":"grove","published":false})
        );
        assert_eq!(
            set(state, &json!({"appearance":"dark"}), ok).unwrap(),
            json!({"appearance":"dark","published":false})
        );
        let neither = (
            "invalid_request",
            "Give `themeId`, `appearance`, or both. `theme` needs a `themeId`.".to_owned(),
        );
        assert_eq!(
            set(state, &json!({"theme":theme}), ok).unwrap_err(),
            neither
        );
        assert_eq!(set(state, &json!({}), ok).unwrap_err(), neither);
        assert_eq!(
            set(state, &json!({"themeId":"missing"}), ok).unwrap_err(),
            (
                "invalid_request",
                "Theme \"missing\" is not a built-in or published theme. Available: t3-code, t3-chat, grove, ocean, ember, iris, agent-look.".to_owned()
            )
        );
        // The stock theme is stored as an empty default; both pairs share one set time.
        set(
            state,
            &json!({"themeId":"t3-code","appearance":"system"}),
            ok,
        )
        .unwrap();
        let saved = settings(state);
        assert_eq!(saved["defaultTheme"], "");
        assert_eq!(saved["defaultAppearance"], "system");
        assert_eq!(saved["defaultThemeSetAt"], saved["defaultAppearanceSetAt"]);
        // Publish refusals.
        let refused = |args: Value| set(state, &args, ok).unwrap_err().1;
        assert_eq!(
            refused(json!({"themeId":"grove","theme":theme})),
            "Theme \"grove\" is not a valid theme id. Use lowercase letters, digits, and hyphens, and not a built-in name."
        );
        assert_eq!(
            refused(json!({"themeId":"bare","theme":{"name":"Bare","appearance":"dark"}})),
            "Theme \"bare\" has no colors. Give canvas and accent, or at least one color role."
        );
        assert_eq!(
            refused(
                json!({"themeId":"remote","theme":{"name":"R","appearance":"dark","canvas":"#000","accent":"#fff","css":"@import \"x.css\";"}})
            ),
            "Theme \"remote\" has CSS that loads files. Remove @import, image-set(), and url() that is not data: or #id."
        );
        assert!(!state.join("themes/remote.json").exists());
        // Schema failures are invalid parameters, found before the caller check.
        let denied = || Err(("capability_denied", "no".to_owned()));
        for args in [
            json!({"themeId":"Bad"}),
            json!({"appearance":"dim"}),
            json!({"themeId":"x","theme":{"name":"x"}}),
        ] {
            assert_eq!(
                set(state, &args, denied).unwrap_err().0,
                "invalid_params",
                "{args}"
            );
        }
        assert_eq!(
            set(state, &json!({}), denied).unwrap_err().0,
            "capability_denied"
        );
    }

    #[test]
    fn a_failed_select_puts_back_the_replaced_theme() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        let first = json!({"name":"First","appearance":"dark","canvas":"#000","accent":"#fff"});
        set(state, &json!({"themeId":"mine","theme":first}), || Ok(())).unwrap();
        // A settings file that is not an object cannot be updated.
        fs::write(state.join("settings.json"), "[]").unwrap();
        let second = json!({"name":"Second","appearance":"light","canvas":"#fff","accent":"#000"});
        assert_eq!(
            set(state, &json!({"themeId":"mine","theme":second}), || Ok(())).unwrap_err(),
            unavailable()
        );
        assert_eq!(file(state.join("themes/mine.json")), first);
    }
}
