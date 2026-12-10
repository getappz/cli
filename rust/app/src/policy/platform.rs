use super::{Result, expand, fingerprint, home, invalid, read, validation};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[cfg(windows)]
#[path = "registry.rs"]
mod registry;

const MACHINE_FILE: &str = if cfg!(windows) {
    r"C:\Program Files\T3Code\policy.json"
} else if cfg!(target_os = "macos") {
    "/Library/Application Support/T3Code/policy.json"
} else {
    "/etc/t3code/policy.json"
};

pub(super) fn installed() -> Result<Option<(PathBuf, Value)>> {
    // Only development binaries accept an unprivileged path override.
    if cfg!(debug_assertions)
        && let Some(p) = env::var_os("T3CODE_DEV_MANAGED_POLICY_PATH")
    {
        let p = PathBuf::from(p);
        return Ok(read(&p)?.map(|v| (p, v)));
    }
    let file = Path::new(MACHINE_FILE);
    let doc = read(file)?;
    #[cfg(windows)]
    let native = registry::installed()?;
    #[cfg(target_os = "macos")]
    let native = mac_policy()?;
    #[cfg(not(any(windows, target_os = "macos")))]
    let native: Option<(PathBuf, Value)> = None;
    if let Some((source, v)) = native {
        if doc.is_some() {
            return Err(invalid(
                &source,
                format!("a policy file at {MACHINE_FILE} also exists; deploy the policy one way"),
            ));
        }
        return Ok(Some((
            source.clone(),
            validation::validate(v).map_err(|s| invalid(&source, s))?,
        )));
    }
    Ok(doc.map(|v| (file.into(), v)))
}

#[cfg(target_os = "macos")]
fn mac_policy() -> Result<Option<(PathBuf, Value)>> {
    let path = Path::new("/Library/Managed Preferences/com.t3tools.t3code.plist");
    if !path
        .try_exists()
        .map_err(|_| invalid(path, "the profile cannot be checked"))?
    {
        return Ok(None);
    }
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(path)
        .output()
        .map_err(|_| invalid(path, "the profile cannot be read"))?;
    if !output.status.success() {
        return Err(invalid(path, "the profile cannot be read"));
    }
    let mut v: Value = serde_json::from_slice(&output.stdout).map_err(|e| invalid(path, e))?;
    let strip = |o: &mut Value| {
        if let Some(m) = o.as_object_mut() {
            m.retain(|k, _| !k.starts_with('_') && !k.starts_with("Payload"));
        }
    };
    strip(&mut v);
    if v.as_object().is_some_and(|o| o.len() == 1)
        && let Some(f) = v["Forced"].as_array().filter(|a| a.len() == 1)
        && let Some(p) = f[0].get("mcx_preference_settings")
    {
        v = p.clone();
        strip(&mut v);
    }
    Ok(Some((path.into(), v)))
}

#[cfg(windows)]
pub(crate) fn alive(pid: u32) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn WaitForSingleObject(handle: isize, timeout: u32) -> u32;
        fn CloseHandle(handle: isize) -> i32;
    }
    if pid == 0 {
        return false;
    }
    unsafe {
        let h = OpenProcess(0x0010_0000, 0, pid);
        if h == 0 {
            return false;
        }
        let running = WaitForSingleObject(h, 0) == 258;
        CloseHandle(h);
        running
    }
}
#[cfg(unix)]
pub(crate) fn alive(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    pid > 0
        && pid <= i32::MAX as u32
        && (unsafe { kill(pid as i32, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(1))
}

pub(super) fn state(base: Option<&str>) -> (PathBuf, Option<Value>) {
    let configured = base
        .map(str::to_owned)
        .or_else(|| env::var("T3CODE_HOME").ok())
        .filter(|s| !s.trim().is_empty());
    let base = configured
        .as_deref()
        .map(|p| expand(p.trim()))
        .unwrap_or_else(|| home().join(".appz"));
    let base = std::path::absolute(&base).unwrap_or(base);
    let dirs = if configured.is_some() {
        &["userdata"][..]
    } else {
        &["userdata", "dev"][..]
    };
    let state = dirs.iter().find_map(|dir| {
        let state: Value =
            serde_json::from_slice(&fs::read(base.join(dir).join("server-runtime.json")).ok()?)
                .ok()?;
        let pid = u32::try_from(state["pid"].as_u64()?).ok()?;
        if !alive(pid) || !state["startedAt"].is_string() {
            return None;
        }
        Some((base.join(dir), Some(state)))
    });
    state.unwrap_or_else(|| (base.join("userdata"), None))
}
pub(super) fn running(base: Option<&str>, installed: Option<&Value>) {
    let (_, state) = state(base);
    let Some(s) = state else {
        println!(
            "No Appz Studio server is running from this T3 home. The installed policy applies when one starts."
        );
        return;
    };
    let server = format!(
        "The running server (pid {}, started {})",
        s["pid"],
        s["startedAt"].as_str().unwrap()
    );
    if let Some(loaded) = s.get("managedPolicy") {
        if loaded["fingerprint"].as_str() == installed.map(fingerprint).as_deref() {
            println!(
                "{server} {}.",
                if loaded.is_null() {
                    "runs without a policy, as installed"
                } else {
                    "loaded this policy"
                }
            );
            return;
        }
        let what = if loaded.is_null() {
            "no policy".into()
        } else {
            format!(
                "{}'s policy from {} (fingerprint {})",
                loaded["organization"].as_str().unwrap_or(""),
                loaded["source"].as_str().unwrap_or(""),
                loaded["fingerprint"].as_str().unwrap_or("")
            )
        };
        println!("{server} loaded {what}. Restart Appz Studio to apply the installed policy.");
    } else {
        println!(
            "{server} does not report which policy it loaded. Restart it to apply the installed policy."
        );
    }
}
