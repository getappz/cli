use std::{collections::BTreeMap, env, ffi::OsString};

#[derive(Clone)]
pub(super) struct Environment {
    pub(super) path: OsString,
    pub(super) variables: BTreeMap<&'static str, String>,
}

fn inherited() -> Environment {
    Environment {
        path: env::var_os("PATH").unwrap_or_default(),
        variables: BTreeMap::new(),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn environment() -> Environment {
    inherited()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn environment() -> Environment {
    use std::{
        path::PathBuf,
        process::Command,
        sync::Mutex,
        time::{Duration, Instant},
    };
    static CACHE: Mutex<Option<(Instant, Environment)>> = Mutex::new(None);
    let mut cached = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, value)) = &*cached
        && at.elapsed() < Duration::from_secs(10)
    {
        return value.clone();
    }
    let shell = env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh".into()
            } else {
                "/bin/bash".into()
            }
        });
    // The fixed inner command reads exported variables with identical syntax in bash, zsh and fish.
    let command = r#"/bin/sh -c 'printf "T3_DISCOVERY_ENV\000%s\000%s\000%s\000%s\000%s\000" "$PATH" "$__MISE_DIFF" "$FNM_MULTISHELL_PATH" "$JAVA_HOME" "$T3CODE_FEATURE_FLAGS"'"#;
    let mut child = Command::new(shell);
    child.args(["-ilc", command]);
    let mut value = inherited();
    if let Ok(output) = super::capture(&mut child, Duration::from_secs(5), 128 * 1024)
        && output.ok
    {
        merge(&mut value, &output.out);
    }
    *cached = Some((Instant::now(), value.clone()));
    value
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn merge(value: &mut Environment, output: &str) {
    let Some((_, capture)) = output.rsplit_once("T3_DISCOVERY_ENV\0") else {
        return;
    };
    let fields: Vec<_> = capture.splitn(6, '\0').collect();
    if fields.len() != 6 || fields[0].is_empty() {
        return;
    }
    let mut paths = Vec::new();
    for path in env::split_paths(fields[0]).chain(env::split_paths(&value.path)) {
        if path.is_absolute() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    if let Ok(path) = env::join_paths(paths) {
        value.path = path;
    }
    for (name, field) in [
        "__MISE_DIFF",
        "FNM_MULTISHELL_PATH",
        "JAVA_HOME",
        "T3CODE_FEATURE_FLAGS",
    ]
    .into_iter()
    .zip(&fields[1..5])
    {
        if !field.is_empty()
            && (matches!(name, "__MISE_DIFF" | "FNM_MULTISHELL_PATH")
                || env::var_os(name).is_none())
        {
            value.variables.insert(name, (*field).into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_path_precedes_inherited_path_without_sharing_shell_banner() {
        let base = env::temp_dir();
        let new = base.join("new-tools");
        let old = base.join("old-tools");
        let mut shell = Environment {
            path: old.clone().into_os_string(),
            variables: BTreeMap::new(),
        };
        let paths = env::join_paths([&new, &old]).unwrap();
        merge(
            &mut shell,
            &format!(
                "welcome\nT3_DISCOVERY_ENV\0{}\0mise\0\0\0\0logout",
                paths.to_string_lossy()
            ),
        );
        assert_eq!(
            env::split_paths(&shell.path).collect::<Vec<_>>(),
            [new, old]
        );
        assert_eq!(shell.variables["__MISE_DIFF"], "mise");
    }
}
