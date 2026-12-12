use crate::policy_cli::{expand, state_directory};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, SystemTime},
};
use tempfile::NamedTempFile;
pub(crate) mod mcp;

const BUILTINS: &[&str] = &["t3-chat", "grove", "ocean", "ember", "iris"];
const MAX_FILE: u64 = 616_384;
const MAX_TOTAL: usize = 2 * 1024 * 1024;
const INVALID: &str =
    "is not a valid theme id (lowercase letters, digits, and hyphens; not an appearance keyword)";
type Result<T> = std::result::Result<T, String>;

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && !["system", "light", "dark"].contains(&s)
        && s.bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_lowercase() || b.is_ascii_digit() || (i > 0 && b == b'-'))
}
fn publishable(s: &str) -> bool {
    valid_id(s)
        && !BUILTINS.contains(&s)
        && ![
            "t3-code",
            "t3-chat-dark",
            "t3-grove",
            "t3-ocean",
            "t3-ember",
            "t3-iris",
        ]
        .contains(&s)
}
fn colors(v: &Value) -> bool {
    v.as_object().is_some_and(|obj| {
        obj.iter().all(|(k, v)| {
            k.len() <= 64
                && k.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && k.bytes().all(|c| c.is_ascii_alphanumeric())
                && v.as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s.trim().encode_utf16().count() <= 64)
        })
    })
}
fn validate(v: &Value) -> bool {
    v["name"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && s.trim().encode_utf16().count() <= 48)
        && matches!(v["appearance"].as_str(), Some("light" | "dark"))
        && v.get("version").is_none_or(|x| x.as_f64() == Some(1.0))
        && ["canvas", "accent"].iter().all(|k| {
            v.get(k).is_none_or(|x| {
                x.as_str()
                    .and_then(|s| s.strip_prefix('#'))
                    .is_some_and(|s| {
                        [3, 6].contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
                    })
            })
        })
        && v.get("colors").is_none_or(colors)
        && v.get("variants").is_none_or(|x| {
            x.is_object()
                && ["light", "dark"]
                    .iter()
                    .all(|k| x.get(k).is_none_or(colors))
        })
        && v.get("css").is_none_or(|x| {
            x.as_str()
                .is_some_and(|s| s.encode_utf16().count() <= 100_000)
        })
}
fn has_colors(v: &Value) -> bool {
    v.get("canvas").is_some() && v.get("accent").is_some()
        || v["colors"].as_object().is_some_and(|o| !o.is_empty())
}
fn read_guarded(path: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE {
        return Err(io::Error::other("invalid file or size"));
    }
    let mut text = String::new();
    file.take(MAX_FILE + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE {
        return Err(io::Error::other("theme too large"));
    }
    Ok(text)
}
fn published(dir: &Path) -> Result<BTreeSet<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut files = Vec::new();
    for e in entries {
        let entry = e.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".json"))
            .filter(|s| publishable(s))
        {
            files.push((id.to_owned(), entry.path()));
        }
    }
    files.sort_unstable();
    let mut ids = BTreeSet::new();
    let mut size = 0;
    for (id, path) in files.into_iter().take(32) {
        let Ok(text) = read_guarded(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str(&text) else {
            continue;
        };
        if !validate(&v) || !has_colors(&v) {
            continue;
        }
        size += text.len();
        if size > MAX_TOTAL {
            break;
        }
        ids.insert(id);
    }
    Ok(ids)
}
pub(crate) fn parse_settings(text: &str) -> Option<Value> {
    if text.trim().is_empty() {
        return Some(json!({}));
    }
    let mut s = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        if quoted {
            s.push(c);
            if c == '\\' {
                s.push(chars.next()?);
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                quoted = true;
                s.push(c);
            }
            ('/', Some('/')) => {
                chars.next();
                while chars.peek().is_some_and(|c| *c != '\r' && *c != '\n') {
                    chars.next();
                }
                s.push(' ');
            }
            ('/', Some('*')) => {
                chars.next();
                loop {
                    if chars.next()? == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
                s.push(' ');
            }
            _ => s.push(c),
        }
    }
    let mut clean = String::new();
    let mut i = s.chars().peekable();
    let mut quoted = false;
    while let Some(c) = i.next() {
        if quoted {
            clean.push(c);
            if c == '\\' {
                clean.push(i.next()?);
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        if c == '"' {
            quoted = true;
        }
        if c == ','
            && !matches!(clean.trim_end().chars().last(), Some('{' | '['))
            && matches!(i.clone().find(|c| !c.is_whitespace()), Some('}' | ']'))
        {
            continue;
        }
        clean.push(c);
    }
    serde_json::from_str::<Value>(&clean)
        .ok()
        .filter(Value::is_object)
}
fn read_settings(path: &Path) -> Result<(String, Value)> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(_) => {
            return Err(format!(
                "Could not read {}. Fix its permissions, then run this again.",
                path.display()
            ));
        }
    };
    let v = parse_settings(&raw).ok_or_else(|| {
        format!(
            "{} is not a JSON object. Fix or remove it, then run this again.",
            path.display()
        )
    })?;
    Ok((raw, v))
}
pub(crate) fn atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.persist(path)?;
    Ok(())
}
fn select(path: &Path, id: Option<&str>) -> Result<()> {
    update_settings(path, |o| {
        if let Some(id) = id {
            o.insert("defaultTheme".into(), json!(id));
            o.insert("defaultThemeSetAt".into(), json!(now()));
        } else {
            o.remove("defaultTheme");
            o.remove("defaultThemeSetAt");
        }
    })
}
fn now() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}
/// Rewrites the settings file with `change` applied, retrying when it changes underneath.
fn update_settings(
    path: &Path,
    change: impl Fn(&mut serde_json::Map<String, Value>),
) -> Result<()> {
    for _ in 0..5 {
        let (before, mut v) = read_settings(path)?;
        change(v.as_object_mut().unwrap());
        let mut bytes = serde_json::to_vec_pretty(&v).unwrap();
        bytes.push(b'\n');
        if read_settings(path)?.0 != before {
            continue;
        }
        return atomic(path, &bytes).map_err(|_| format!("Could not write {}.", path.display()));
    }
    Err(format!(
        "{} kept changing while writing (gave up after 5 attempts). Try again.",
        path.display()
    ))
}
struct Lock {
    path: PathBuf,
    marker: PathBuf,
}
impl Drop for Lock {
    fn drop(&mut self) {
        if fs::remove_file(&self.marker).is_ok() {
            let _ = fs::remove_dir(&self.path);
        }
    }
}
fn lock(dir: &Path, id: &str) -> Result<Lock> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join(".t3-theme-publish.lock");
    if let Err(e) = fs::create_dir(&path) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e.to_string());
        }
        if !fs::symlink_metadata(&path).ok().is_some_and(|m| {
            m.is_dir()
                && m.modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|t| t > Duration::from_secs(60))
        }) {
            return Err(format!(
                "Theme \"{id}\" could not be published because the themes directory is busy. Try again."
            ));
        }
        let stale = dir.join(format!(".stale-theme-lock-{}", uuid::Uuid::new_v4()));
        fs::rename(&path, &stale).map_err(|e| e.to_string())?;
        // A crashed writer may have left its marker. Never recurse into an unfamiliar lock directory.
        if let Ok(items) = fs::read_dir(&stale) {
            for e in items.flatten() {
                if uuid::Uuid::parse_str(&e.file_name().to_string_lossy()).is_ok() {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        let _ = fs::remove_dir(stale);
        fs::create_dir(&path).map_err(|e| e.to_string())?;
    }
    let marker = path.join(uuid::Uuid::new_v4().to_string());
    if let Err(e) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
    {
        let _ = fs::remove_dir(&path);
        return Err(e.to_string());
    }
    Ok(Lock { path, marker })
}
fn publish(settings: &Path, dir: &Path, source: &Path, explicit: Option<&str>) -> Result<String> {
    read_settings(settings)?;
    let label = source.display();
    let unreadable = || format!("Could not read {label}.");
    let info = fs::metadata(source).map_err(|_| unreadable())?;
    if !info.is_file() {
        return Err(unreadable());
    }
    if info.len() > MAX_FILE {
        return Err(format!(
            "{label} is larger than {MAX_FILE} bytes, which is more than a theme can publish."
        ));
    }
    let contents = read_guarded(&source.canonicalize().map_err(|_| unreadable())?)
        .map_err(|_| unreadable())?;
    let v:Value=serde_json::from_str(&contents).ok().filter(validate).ok_or_else(||format!("{label} is not a valid theme file. Use a theme exported from Appz Studio, or a seeded file with name, appearance, canvas, and accent."))?;
    if !has_colors(&v) {
        return Err(format!("{label} has no colors to publish."));
    }
    let name = source.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let id = explicit.unwrap_or_else(|| {
        if name.to_ascii_lowercase().ends_with(".json") {
            &name[..name.len() - 5]
        } else {
            name
        }
    });
    if !publishable(id) {
        return Err(format!("\"{id}\" {INVALID}. Pass one with --id."));
    }
    let guard = lock(dir, id)?;
    let dest = dir.join(format!("{id}.json"));
    let backup = dir.join(format!("{id}.json.rollback-{}", uuid::Uuid::new_v4()));
    if fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
        return Err(format!(
            "{} is a directory, so the theme cannot be published as \"{id}\". Move it, or pass another id with --id.",
            dest.display()
        ));
    }
    let before = published(dir)?;
    let saved = match fs::rename(&dest, &backup) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.to_string()),
    };
    let result = (|| {
        atomic(&dest, contents.as_bytes()).map_err(|e| e.to_string())?;
        let after = published(dir)?;
        if !after.contains(id) || !before.is_subset(&after) {
            return Err(format!(
                "Theme \"{id}\" could not be published. Check the theme count and total size in {}.",
                dir.display()
            ));
        }
        select(settings, Some(id))
    })();
    if result.is_err() && guard.marker.exists() {
        let _ = fs::remove_file(&dest);
        if saved {
            fs::rename(&backup, &dest).map_err(|e| e.to_string())?;
        }
    }
    if result.is_ok() && saved {
        fs::remove_file(backup).map_err(|e| e.to_string())?;
    }
    result.map(|_| id.to_owned())
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "theme" {
        return None;
    }
    if let Some(command) = args.get(1).and_then(|arg| arg.to_str())
        && !command.starts_with('-')
        && !crate::cli::known_command(&format!("theme {command}"))
    {
        return Some(crate::cli::emit_usage_error(
            "theme",
            &format!("Unknown subcommand {command:?} for \"t3 theme\""),
        ));
    }
    let args: Vec<_> = args[1..]
        .iter()
        .map(|v| v.to_string_lossy().into_owned())
        .collect();
    Some(match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    })
}
fn run(args: &[String]) -> Result<()> {
    if args.is_empty() || args.iter().any(|s| s == "--help" || s == "-h") {
        println!(
            "t3 theme [COMMAND]\n\nInspect and set environment-wide theme defaults.\n\nCommands:\n  set THEME [--id ID] [--base-dir DIRECTORY]\n  clear [--base-dir DIRECTORY]\n  show [--base-dir DIRECTORY]"
        );
        return Ok(());
    }
    let cmd = &args[0];
    let mut base = None;
    let mut id = None;
    let mut positional = Vec::new();
    let mut iter = args[1..].iter();
    while let Some(arg) = iter.next() {
        let (key, v) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if key == "--base-dir" || key == "--id" && cmd == "set" {
            let value = v
                .or_else(|| iter.next().map(String::as_str))
                .ok_or_else(|| format!("Missing value for {key}"))?;
            if key == "--id" {
                id = Some(value)
            } else {
                base = Some(value)
            }
        } else if arg.starts_with('-') {
            return Err(format!("Unknown flag {arg}"));
        } else {
            positional.push(arg.as_str());
        }
    }
    let state = state_directory(base);
    let settings = state.join("settings.json");
    let themes = state.join("themes");
    match (cmd.as_str(), positional.as_slice()) {
        ("show", []) => {
            let (_, o) = read_settings(&settings)?;
            if let Some(t) = o["defaultTheme"].as_str().filter(|s| !s.is_empty()) {
                println!("Environment theme: \"{t}\".\n");
            } else {
                println!("Environment theme: not set.\n");
            }
            let ids = published(&themes)?;
            if ids.is_empty() {
                println!(
                    "Published themes: none (publish into {}).\n",
                    themes.display()
                );
            } else {
                println!(
                    "Published themes: {}.\n",
                    ids.into_iter().collect::<Vec<_>>().join(", ")
                );
            }
        }
        ("clear", []) => {
            select(&settings, None)?;
            println!("Environment theme cleared in {}.\n", settings.display());
        }
        ("set", [input]) => {
            let target = input.trim();
            if target.is_empty() {
                return Err(
                    "Provide a theme id or file, or run `t3 theme clear` to remove the theme."
                        .into(),
                );
            }
            if target.to_ascii_lowercase().ends_with(".json")
                || target.contains(['/', '\\'])
                || target.starts_with('~')
            {
                let as_typed = expand(input);
                let path = if as_typed.is_file() {
                    as_typed
                } else {
                    expand(target)
                };
                let selected = publish(&settings, &themes, &path, id)?;
                println!(
                    "Published {} as \"{selected}\" and set it as the environment theme.\n",
                    path.display()
                );
            } else {
                if id.is_some() {
                    return Err(format!(
                        "--id names a theme file's published id, but \"{target}\" is a theme id, not a file."
                    ));
                }
                if !valid_id(target) {
                    return Err(format!("\"{target}\" {INVALID}."));
                }
                let mut ids = published(&themes)?;
                ids.extend(BUILTINS.iter().map(|s| s.to_string()));
                if !ids.contains(target) {
                    return Err(format!(
                        "No theme named \"{target}\". Available: {}. Publish one by passing a theme file instead of an id.",
                        ids.into_iter().collect::<Vec<_>>().join(", ")
                    ));
                }
                select(&settings, Some(target))?;
                println!(
                    "Environment theme set to \"{target}\" in {}.\n",
                    settings.display()
                );
            }
        }
        _ => return Err(format!("Invalid arguments for t3 theme {cmd}.")),
    }
    Ok(())
}
