use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
type Delivered = (Source, &'static str, Option<String>);

const FAVICONS: &[&str] = &[
    "favicon.svg",
    "favicon.ico",
    "favicon.png",
    "public/favicon.svg",
    "public/favicon.ico",
    "public/favicon.png",
    "app/favicon.ico",
    "app/favicon.png",
    "app/icon.svg",
    "app/icon.png",
    "app/icon.ico",
    "src/favicon.ico",
    "src/favicon.svg",
    "src/app/favicon.ico",
    "src/app/icon.svg",
    "src/app/icon.png",
    "assets/icon.svg",
    "assets/icon.png",
    "assets/logo.svg",
    "assets/logo.png",
    ".idea/icon.svg",
    "Resources/AppIcon.icns",
    "AppIcon.icns",
    "web/favicon.png",
];

fn favicon(dir: &Path, cwd: &str) -> std::result::Result<Option<(PathBuf, PathBuf)>, ()> {
    let saved: Option<String> = shell::open(dir).map_err(|_|())?.query_row(
        "SELECT favicon_path FROM projection_projects WHERE workspace_root=?1 AND archived_at IS NULL AND deleted_at IS NULL",
        [cwd],|row| row.get(0)).map_err(|_|())?;
    let root = Path::new(cwd).canonicalize().map_err(|_| ())?;
    let candidates = saved
        .iter()
        .map(String::as_str)
        .chain(FAVICONS.iter().copied());
    for candidate in candidates {
        let source = Path::new(candidate);
        let Ok(path) = root.join(source).canonicalize() else {
            continue;
        };
        if (!source.is_absolute() && !path.starts_with(&root))
            || internal(dir, &path)
            || !path.is_file()
        {
            continue;
        }
        if mime(&path).is_some_and(|mime| mime.starts_with("image/")) || extension(&path) == "icns"
        {
            return Ok(Some((source.to_owned(), path)));
        }
    }
    Ok(None)
}

fn icon_png(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.get(..4)? != b"icns" {
        return None;
    }
    let mut chunks = bytes.get(8..)?;
    let mut best: Option<(&[u8], u32)> = None;
    while !chunks.is_empty() {
        let len = u32::from_be_bytes(chunks.get(4..8)?.try_into().ok()?) as usize;
        let data = chunks.get(8..len)?;
        if data.starts_with(b"\x89PNG\r\n\x1a\n")
            && let Some(width) = data.get(16..20)
        {
            let w = u32::from_be_bytes(width.try_into().ok()?);
            if best.is_none_or(|(_, old)| w.abs_diff(128) < old.abs_diff(128)) {
                best = Some((data, w));
            }
        }
        chunks = chunks.get(len..)?;
    }
    Some(best?.0.to_vec())
}

fn image_bytes(dir: &Path, r: &Value) -> Option<(&'static str, Vec<u8>)> {
    let index: usize = r["index"].as_u64()?.try_into().ok()?;
    if index >= 8 {
        return None;
    }
    let raw: String = shell::open(dir).ok()?.query_row(
        "SELECT json_extract(i.payload_json,'$.output') FROM orchestration_v2_projection_turn_items i
        JOIN orchestration_v2_projection_threads t ON i.thread_id=t.thread_id WHERE i.thread_id=?1
        AND i.turn_item_id=?2 AND t.deleted_at IS NULL AND json_extract(i.payload_json,'$.type')='dynamic_tool'",
        [r["threadId"].as_str()?,r["itemId"].as_str()?], |row|row.get(0)).ok()?;
    let output: Value = serde_json::from_str(&raw).ok()?;
    let blocks = output
        .as_array()
        .or_else(|| output["content"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(&output));
    let (mime, data) = blocks
        .iter()
        .filter_map(|b| {
            if b["type"] != "image" {
                return None;
            }
            let (mime, data) = if b["source"].is_object() {
                if b["source"]["type"] != "base64" {
                    return None;
                }
                (&b["source"]["media_type"], &b["source"]["data"])
            } else {
                (&b["mimeType"], &b["data"])
            };
            let requested = mime.as_str()?;
            let (mime, _) = IMAGE_TYPES
                .iter()
                .find(|(m, _)| requested.eq_ignore_ascii_case(m))?;
            Some((*mime, data))
        })
        .nth(index)?;
    let encoded = data.as_str()?;
    if encoded.len() > MAX_IMAGE_BYTES.div_ceil(3) as usize * 4 {
        return None;
    }
    Some((mime, STANDARD.decode(encoded).ok()?))
}

fn app_valid(r: &Value) -> bool {
    let app = &r["app"];
    match app["_tag"].as_str() {
        Some("app-id") => app["appId"].as_str().is_some_and(|s| {
            !s.is_empty()
                && s.len() <= 512
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }),
        Some("display-name") => app["displayName"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 160 && !s.chars().any(char::is_control)),
        Some("app-path") => app["path"].as_str().is_some_and(local_path),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn native_icon(dir: &Path, app: &Value) -> Option<Vec<u8>> {
    use std::process::Command;
    let path = if app["_tag"] == "app-path" {
        let path = app["path"].as_str()?;
        if let Some(tail) = path.strip_prefix("~/") {
            std::env::home_dir()?.join(tail)
        } else {
            PathBuf::from(path)
        }
    } else {
        let query = if app["_tag"] == "app-id" {
            format!("kMDItemCFBundleIdentifier == '{}'", app["appId"].as_str()?)
        } else {
            let name = app["displayName"]
                .as_str()?
                .replace('\\', "\\\\")
                .replace('\'', "\\'")
                .replace('*', "\\*")
                .replace('?', "\\?");
            format!(
                "kMDItemContentType == 'com.apple.application-bundle' && kMDItemDisplayName == '{name}'"
            )
        };
        let result = Command::new("/usr/bin/mdfind").arg(query).output().ok()?;
        PathBuf::from(
            std::str::from_utf8(&result.stdout)
                .ok()?
                .lines()
                .find(|s| s.ends_with(".app"))?,
        )
    };
    if !path.is_absolute() || extension(&path) != "app" {
        return None;
    }
    let root = path.canonicalize().ok()?.join("Contents/Resources");
    if root.canonicalize().ok()? != root {
        return None;
    }
    let plist = root.parent()?.join("Info.plist");
    let mut candidates = Vec::new();
    if plist.canonicalize().ok().as_deref() == Some(plist.as_path()) {
        for key in ["CFBundleIconFile", "CFBundleIconName"] {
            let output = Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-o", "-"])
                .arg(&plist)
                .output()
                .ok()?;
            let Ok(name) = std::str::from_utf8(&output.stdout) else {
                continue;
            };
            let name = name.trim();
            if !output.status.success()
                || !matches!(
                    Path::new(name).components().collect::<Vec<_>>().as_slice(),
                    [Component::Normal(_)]
                )
            {
                continue;
            }
            let path = root.join(name);
            candidates.push(if path.extension().is_some() {
                path
            } else {
                path.with_extension("icns")
            });
            break;
        }
    }
    candidates.push(root.join("AppIcon.icns"));
    candidates.extend(
        fs::read_dir(&root)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| extension(p) == "icns"),
    );
    for path in candidates {
        if !path.starts_with(&root) {
            continue;
        }
        let Some((mut f, _)) = open_checked(dir, &path) else {
            continue;
        };
        let Some(bytes) = bounded_bytes(&mut f) else {
            continue;
        };
        // sips also handles older icon bundles with no embedded PNG rendition.
        let temporary = tempfile::tempdir().ok()?;
        let input = temporary.path().join("icon.icns");
        let output = temporary.path().join("icon.png");
        fs::write(&input, &bytes).ok()?;
        let converted = Command::new("/usr/bin/sips")
            .args(["-z", "128", "128", "-s", "format", "png"])
            .arg(&input)
            .arg("--out")
            .arg(&output)
            .output()
            .ok()?;
        if converted.status.success() {
            return fs::read(output).ok();
        }
        if let Some(png) = icon_png(&bytes) {
            return Some(png);
        }
    }
    None
}

fn bounded_bytes(f: &mut fs::File) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let max = 16 * 1024 * 1024;
    if f.metadata().ok()?.len() > max {
        return None;
    }
    Read::take(f, max + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

pub(super) fn create(a: &auth::Authority, sid: &str, r: &Value) -> AssetResult {
    let err = |tag| json!({"_tag":tag,"resource":r});
    let mut source = None;
    let mut dimensions = None;
    let label = match r["_tag"].as_str() {
        Some("environment-theme-background") => {
            let id = r["themeId"]
                .as_str()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 48
                        && !s.starts_with('-')
                        && !matches!(*s, "system" | "light" | "dark")
                        && s.bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                })
                .ok_or_else(|| err(MISSING))?;
            format!("{id}-background")
        }
        Some("native-app-icon") if app_valid(r) => "native-app-icon.png".into(),
        Some("tool-output-image") => {
            let (mime, bytes) = image_bytes(a.dir(), r).ok_or_else(|| err(MISSING))?;
            dimensions = image_dimensions::from_bytes(&bytes);
            format!(
                "image-{}.{}",
                r["index"].as_u64().unwrap() + 1,
                mime.trim_start_matches("image/")
            )
        }
        Some("project-favicon") => {
            let cwd = r["cwd"]
                .as_str()
                .filter(|s| local_path(s))
                .ok_or_else(|| err("AssetWorkspaceContextNotFoundError"))?;
            if let Some((src, p)) =
                favicon(a.dir(), cwd).map_err(|_| err("AssetWorkspaceContextNotFoundError"))?
            {
                let (mut f, _) = open_checked(a.dir(), &p)
                    .ok_or_else(|| err("AssetProjectFaviconNotFoundError"))?;
                let bytes =
                    bounded_bytes(&mut f).ok_or_else(|| err("AssetProjectFaviconNotFoundError"))?;
                let label = format!(
                    "v{:x}-{}",
                    Sha256::digest(&bytes),
                    p.file_name().unwrap().to_string_lossy()
                );
                source = Some(src);
                label
            } else {
                "project-favicon-missing".into()
            }
        }
        Some("github-media") => return github_media::issue(a, sid, r),
        _ => return Err(err(MISSING)),
    };
    // Include only validated selectors in the grant; callers may send unrelated fields.
    let selector = match r["_tag"].as_str() {
        Some("project-favicon") => json!({"_tag":"project-favicon","cwd":r["cwd"],"label":label}),
        Some("tool-output-image") => {
            json!({"_tag":"tool-output-image","threadId":r["threadId"],"itemId":r["itemId"],"index":r["index"]})
        }
        Some("native-app-icon") => json!({"_tag":"native-app-icon","app":r["app"]}),
        _ => json!({"_tag":"environment-theme-background","themeId":r["themeId"]}),
    };
    let mut result = sign(a, sid, asset_scope(r), json!({"resource":selector}), &label);
    if let Some(dim) = dimensions {
        result["imageDimensions"] = dim;
    }
    if let Some(src) = source {
        result["sourcePath"] = json!(src);
    }
    Ok(result)
}

pub(super) fn resolve(dir: &Path, r: &Value) -> Option<Delivered> {
    let (source, kind) = match r["_tag"].as_str()? {
        "environment-theme-background" => {
            let root = dir.join("themes").canonicalize().ok()?;
            let (file, kind) = ["webp", "png", "jpg", "jpeg"].iter().find_map(|ext| {
                let path = root.join(format!("{}.{ext}", r["themeId"].as_str()?));
                let (f, _) = open_checked(dir, &path)?;
                if f.metadata().ok()?.len() > 16 * 1024 * 1024 {
                    return None;
                }
                Some((f, mime(&path)?))
            })?;
            (Source::File(file), kind)
        }
        "project-favicon" => {
            let (_, path) = favicon(dir, r["cwd"].as_str()?).ok()??;
            let (mut f, _) = open_checked(dir, &path)?;
            let bytes = bounded_bytes(&mut f)?;
            let expected = format!(
                "v{:x}-{}",
                Sha256::digest(&bytes),
                path.file_name()?.to_string_lossy()
            );
            if r["label"] != expected {
                return None;
            }
            if extension(&path) == "icns" {
                (Source::Bytes(icon_png(&bytes)?), "image/png")
            } else {
                (Source::Bytes(bytes), mime(&path)?)
            }
        }
        "tool-output-image" => {
            let (kind, bytes) = image_bytes(dir, r)?;
            (Source::Bytes(bytes), kind)
        }
        #[cfg(target_os = "macos")]
        "native-app-icon" => (Source::Bytes(native_icon(dir, &r["app"])?), "image/png"),
        _ => return None,
    };
    Some((source, kind, None))
}
