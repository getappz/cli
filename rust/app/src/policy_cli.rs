use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

#[path = "policy/platform.rs"]
mod platform;
pub(crate) use platform::alive;
#[path = "policy/validation.rs"]
mod validation;
pub(crate) use validation::{validate_project_override, validate_setting};

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "policy" {
        return None;
    }
    let args: Vec<_> = args[1..]
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    Some(match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, e)) => {
            eprintln!("{e}");
            ExitCode::from(code)
        }
    })
}

type Result<T> = std::result::Result<T, (u8, String)>;
pub(crate) fn installed_policy() -> std::result::Result<Option<(PathBuf, Value)>, String> {
    #[cfg(test)]
    if let Some(document) = TEST_POLICY.with_borrow(Clone::clone) {
        return Ok(Some((PathBuf::new(), document)));
    }
    platform::installed().map_err(|(_, message)| message)
}

// Per thread, so a test can apply a policy without racing tests that expect none.
#[cfg(test)]
thread_local! {
    static TEST_POLICY: std::cell::RefCell<Option<Value>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_policy<T>(document: Option<Value>, run: impl FnOnce() -> T) -> T {
    let previous = TEST_POLICY.replace(document);
    let result = run();
    TEST_POLICY.set(previous);
    result
}
pub(crate) fn state_directory(base: Option<&str>) -> PathBuf {
    platform::state(base).0
}
fn cli_error(s: impl Into<String>) -> (u8, String) {
    (1, s.into())
}
fn invalid(path: &Path, why: impl std::fmt::Display) -> (u8, String) {
    (
        77,
        format!(
            "Appz Studio cannot use the managed policy at {}: {why}. It will not start until an administrator fixes this.",
            path.display()
        ),
    )
}
pub(super) fn home() -> PathBuf {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default()
}
pub(super) fn expand(s: &str) -> PathBuf {
    if s == "~" {
        home()
    } else if let Some(s) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        home().join(s)
    } else {
        s.into()
    }
}
fn read(path: &Path) -> Result<Option<Value>> {
    let bytes = match fs::read(path) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid(path, "the file cannot be read")),
    };
    let v = serde_json::from_slice(&bytes).map_err(|e| {
        invalid(
            path,
            format!("it is not valid JSON or does not match the policy schema ({e})"),
        )
    })?;
    validation::validate(v)
        .map(Some)
        .map_err(|e| invalid(path, e))
}
fn required(s: &str) -> Result<(PathBuf, Value)> {
    let path = expand(s);
    let v = read(&path)?.ok_or_else(|| cli_error(format!("No policy file at {s}.")))?;
    Ok((path, v))
}
fn fingerprint(doc: &Value) -> String {
    format!("{:x}", Sha256::digest(doc.to_string().as_bytes()))[..12].to_owned()
}
fn describe(policy: Option<(&Path, &Value)>) {
    let Some((path, doc)) = policy else {
        println!("No managed policy on this machine. Every setting belongs to the user.\n");
        return;
    };
    println!(
        "Managed by {} ({}, fingerprint {}).",
        doc["organization"].as_str().unwrap(),
        path.display(),
        fingerprint(doc)
    );
    if let Some(url) = doc["supportUrl"].as_str() {
        println!("Support: {url}");
    }
    println!();
    if let Some(settings) = doc["settings"].as_object().filter(|s| !s.is_empty()) {
        println!("Settings:");
        for (k, setting) in settings {
            println!(
                "  {k} = {} ({})",
                setting["value"],
                if setting["locked"] == true {
                    "locked"
                } else {
                    "default"
                }
            );
        }
    } else {
        println!("No managed settings.");
    }
    if let Some(l) = doc.get("limits") {
        println!("\nLimits:\n{}", serde_json::to_string_pretty(l).unwrap());
    }
    println!();
}
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\r', "&#13;")
}
fn plist(v: &Value, depth: usize, path: &mut Vec<String>) -> Result<String> {
    let pad = "  ".repeat(depth);
    Ok(match v {
        Value::Null => {
            if path.first().is_some_and(|k| k == "settings")
                && path.last().is_some_and(|k| k == "value")
            {
                path.pop();
            }
            return Err(cli_error(format!(
                "{} is null, which a configuration profile cannot hold; deploy this policy as a file.",
                path.join(".")
            )));
        }
        Value::Bool(v) => format!("{pad}<{v} />"),
        Value::String(v) => format!("{pad}<string>{}</string>", xml(v)),
        Value::Number(v) => {
            let tag = if v.as_f64().is_some_and(|n| n.fract() == 0.0) {
                "integer"
            } else {
                "real"
            };
            format!("{pad}<{tag}>{v}</{tag}>")
        }
        Value::Array(a) => {
            let mut rows = Vec::new();
            for (i, item) in a.iter().enumerate() {
                path.push(i.to_string());
                rows.push(plist(item, depth + 1, path)?);
                path.pop();
            }
            format!("{pad}<array>\n{}\n{pad}</array>", rows.join("\n"))
        }
        Value::Object(o) => {
            let mut rows = Vec::new();
            for (k, item) in o {
                path.push(k.clone());
                rows.push(format!(
                    "{pad}  <key>{}</key>\n{}",
                    xml(k),
                    plist(item, depth + 1, path)?
                ));
                path.pop();
            }
            format!("{pad}<dict>\n{}\n{pad}</dict>", rows.join("\n"))
        }
    })
}
fn templates(dir: &str, doc: Value) -> Result<()> {
    if dir.trim().is_empty() {
        return Err(cli_error("The output directory cannot be empty."));
    }
    plist(&doc, 0, &mut vec![])?;
    let id = uuid::Uuid::new_v4().to_string();
    let mut payload = json!({"PayloadDisplayName":"Appz Studio policy","PayloadIdentifier":format!("com.t3tools.t3code.policy.{id}"),"PayloadType":"com.t3tools.t3code","PayloadUUID":id,"PayloadVersion":1});
    payload
        .as_object_mut()
        .unwrap()
        .extend(doc.as_object().unwrap().clone());
    let org = doc["organization"].as_str().unwrap();
    let profile = json!({"PayloadContent":[payload],"PayloadDescription":"Configures Appz Studio for every user on this Mac.","PayloadDisplayName":format!("Appz Studio policy for {org}"),"PayloadIdentifier":"com.t3tools.t3code.policy","PayloadOrganization":org,"PayloadScope":"System","PayloadType":"Configuration","PayloadUUID":uuid::Uuid::new_v4().to_string(),"PayloadVersion":1});
    let profile = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n{}\n</plist>\n",
        plist(&profile, 0, &mut vec![])?
    );
    for (rel, body) in [
        ("windows/t3code.admx", include_str!("policy/t3code.admx")),
        (
            "windows/en-US/t3code.adml",
            include_str!("policy/t3code.adml"),
        ),
        ("macos/t3code.mobileconfig", profile.as_str()),
    ] {
        let path = expand(dir).join(rel);
        fs::create_dir_all(path.parent().unwrap())
            .and_then(|_| fs::write(&path, body))
            .map_err(|e| cli_error(format!("{}: {e}", path.display())))?;
        println!("{}", path.display());
    }
    Ok(())
}
fn take_option(args: &mut Vec<String>, flag: &str) -> Result<Option<String>> {
    if let Some(idx) = args
        .iter()
        .position(|s| s == flag || s.starts_with(&format!("{flag}=")))
    {
        let s = args.remove(idx);
        if let Some((_, v)) = s.split_once('=') {
            return Ok(Some(v.to_string()));
        }
        if idx == args.len() {
            return Err(cli_error(format!("Missing value for flag {flag}.")));
        }
        return Ok(Some(args.remove(idx)));
    }
    Ok(None)
}
fn run(args: &[String]) -> Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub.is_empty() || args.iter().any(|s| s == "--help" || s == "-h") {
        println!(
            "t3 policy [COMMAND]\n\nInspect the administrator's managed policy.\n\nCommands:\n  show [--base-dir DIRECTORY]\n  check FILE\n  settings\n  templates DIRECTORY [--policy FILE]"
        );
        return Ok(());
    }
    let mut rest = args[1..].to_vec();
    match sub {
        "settings" if rest.is_empty() => {
            print!("{}", include_str!("policy/settings.txt"));
            Ok(())
        }
        "check" if rest.len() == 1 => {
            let (p, v) = required(&rest[0])?;
            describe(Some((&p, &v)));
            Ok(())
        }
        "templates" => {
            let draft = take_option(&mut rest, "--policy")?;
            if rest.len() != 1 {
                return Err(cli_error("Expected one output directory."));
            }
            templates(
                &rest[0],
                match draft {
                    Some(f) => required(&f)?.1,
                    None => {
                        json!({"schemaVersion":1,"organization":"Example Corp","limits":{"maxRuntimeMode":"auto-accept-edits","clients":["desktop"],"telemetry":false}})
                    }
                },
            )
        }
        "show" => {
            let base = take_option(&mut rest, "--base-dir")?;
            if !rest.is_empty() {
                return Err(cli_error("Unexpected argument to policy show."));
            }
            let doc = platform::installed()?;
            describe(doc.as_ref().map(|(p, v)| (p.as_path(), v)));
            platform::running(base.as_deref(), doc.as_ref().map(|(_, v)| v));
            Ok(())
        }
        _ => Err(cli_error(format!("Invalid arguments for t3 policy {sub}."))),
    }
}
