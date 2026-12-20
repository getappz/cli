//! Remember what the last successful dependency install saw, so `build`, `test`,
//! `lint`, `format` and `dev` can skip `mise install` and the package manager
//! when nothing they read has changed.
//!
//! Only plain JavaScript projects are tracked. Anything whose install can depend
//! on other files (install scripts, workspaces, local-path dependencies, custom
//! commands, other toolchains) is installed every time.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::detect::DetectedToolchain;
use crate::storage::FnvHasher;

/// Reinstall at least this often: `latest`/`lts` tools and registry ranges move
/// without any file in the project changing.
const MAX_AGE: Duration = Duration::from_hours(24);

const PROJECT_FILES: &[&str] = &["package.json", ".pnpmfile.cjs", ".nvmrc", ".node-version"];

/// Hashed apart from the rest, because an install rewrites them.
const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];

/// Settings that apply from the project directory or any directory above it.
const INHERITED_FILES: &[&str] = &[
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    "bunfig.toml",
    ".bunfig.toml",
    ".config/pnpm/rc",
    "AppData/Local/pnpm/config/rc",
    "Library/Preferences/pnpm/rc",
    ".tool-versions",
];

/// Variables that name another settings file, and the file's place under them.
const SELECTED_FILES: &[(&str, &str)] = &[
    ("npm_config_userconfig", ""),
    ("npm_config_globalconfig", ""),
    ("xdg_config_home", "pnpm/rc"),
    ("xdg_config_home", ".bunfig.toml"),
];

/// The mise configs a directory can hold. Any of them can redefine `install`.
const MISE_CONFIGS: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise.local.toml",
    ".mise.local.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
    "mise/config.toml",
    ".mise/config.toml",
];

const MISE_CONFIG_DIRS: &[&str] = &[".config/mise/conf.d", "mise/conf.d", ".mise/conf.d"];

/// Where mise looks for tasks written as files.
const MISE_TASK_DIRS: &[&str] = &[
    "mise-tasks",
    ".mise-tasks",
    "mise/tasks",
    ".mise/tasks",
    ".config/mise/tasks",
];

/// Variables with these prefixes, in any case, configure a package manager.
const ENV_PREFIXES: &[&str] = &["npm_config_", "yarn_", "pnpm_", "bun_", "corepack_"];

const INSTALL_COMMANDS: &[&str] = &["npm install", "pnpm install", "yarn install", "bun install"];

const INSTALL_SCRIPTS: &[&str] = &[
    "preinstall",
    "install",
    "postinstall",
    "prepublish",
    "preprepare",
    "prepare",
    "postprepare",
];

fn stamp_path(root: &Path) -> PathBuf {
    root.join(".appz").join("install.stamp")
}

fn add(hasher: &mut FnvHasher, name: &str, content: &[u8]) {
    // Length-prefixed, so content cannot pose as the next entry.
    hasher.update(format!("{name}\0{}\0", content.len()).as_bytes());
    hasher.update(content);
}

fn add_file(hasher: &mut FnvHasher, path: &Path) {
    if let Ok(content) = fs::read(path) {
        add(hasher, &path.to_string_lossy(), &content);
    }
}

/// Note the variables a settings file expands: `$NAME`, `${NAME}`, `${NAME?}`,
/// `${NAME:-default}`. A false match only costs a reinstall.
fn referenced_variables(content: &[u8], names: &mut BTreeSet<String>) {
    for rest in String::from_utf8_lossy(content).split('$').skip(1) {
        let rest = rest.strip_prefix('{').unwrap_or(rest);
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        names.insert(rest[..end].to_ascii_lowercase());
    }
}

fn add_settings_file(hasher: &mut FnvHasher, path: &Path, referenced: &mut BTreeSet<String>) {
    if let Ok(content) = fs::read(path) {
        referenced_variables(&content, referenced);
        add(hasher, &path.to_string_lossy(), &content);
    }
}

fn package_json(dir: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(dir.join("package.json")).ok()?).ok()
}

/// Whether an install of this manifest reads only the files that are hashed.
fn is_self_contained(manifest: &serde_json::Value) -> bool {
    let has = |key: &str| manifest.get(key).is_some();
    if has("workspaces") || has("pnpm") || has("patchedDependencies") {
        return false;
    }
    let scripts = manifest.get("scripts");
    // `husky` only points git at its hooks, which reads nothing that can change.
    let reads_files = |name: &&str| {
        scripts.and_then(|v| v.get(name)).is_some_and(|script| {
            !(*name == "prepare" && matches!(script.as_str(), Some("husky" | "husky install")))
        })
    };
    if INSTALL_SCRIPTS.iter().any(reads_files) {
        return false;
    }
    [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ]
    .iter()
    .filter_map(|k| manifest.get(k).and_then(|v| v.as_object()))
    .flat_map(|deps| deps.values().filter_map(|v| v.as_str()))
    .all(|spec| {
        !["file:", "link:", "portal:", "workspace:", ".", "/", "~/"]
            .iter()
            .any(|p| spec.starts_with(p))
    })
}

fn mise_configs(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = MISE_CONFIGS
        .iter()
        .map(|n| dir.join(n))
        .filter(|p| p.is_file())
        .collect();
    for conf in MISE_CONFIG_DIRS {
        let Ok(entries) = fs::read_dir(dir.join(conf)) else {
            continue;
        };
        let mut extra: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        extra.sort();
        found.extend(extra);
    }
    found
}

/// Whether a config can give the install variables from somewhere not hashed:
/// env files and scripts, plugins, or templates that read outside the config.
fn loads_env_from_elsewhere(config: &toml::Table) -> bool {
    if config.contains_key("env_file")
        || config
            .get("settings")
            .is_some_and(|s| s.get("env_file").is_some())
    {
        return true;
    }
    let Some(env) = config.get("env") else {
        return false;
    };
    let entries = env
        .as_array()
        .map_or_else(|| vec![env], |list| list.iter().collect());
    let directive = entries.iter().any(|entry| {
        ["_", "mise"].iter().any(|key| {
            entry
                .get(key)
                .and_then(toml::Value::as_table)
                .is_some_and(|d| d.keys().any(|k| k != "path"))
        })
    });
    let templates = env
        .to_string()
        .replace("{{config_root}}", "")
        .replace("{{ config_root }}", "");
    directive || templates.contains("{{") || templates.contains("{%")
}

/// A `[tasks.install]` the user has changed may do more than install.
fn install_task_is_plain(config: &Path) -> bool {
    let Some(config) = fs::read_to_string(config)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
    else {
        return false;
    };
    // Tasks can be pulled in from anywhere.
    if config.contains_key("task_config") || loads_env_from_elsewhere(&config) {
        return false;
    }
    let Some(task) = config.get("tasks").and_then(|t| t.get("install")) else {
        return true;
    };
    let Some(task) = task.as_table() else {
        return false;
    };
    let plain = |v: &toml::Value| v.as_str().is_some_and(|c| INSTALL_COMMANDS.contains(&c));
    task.keys()
        .all(|k| ["run", "sources", "outputs"].contains(&k.as_str()))
        && task.get("run").is_some_and(|run| match run.as_array() {
            Some(commands) => commands.iter().all(plain),
            None => plain(run),
        })
}

fn has_install_task_file(dir: &Path) -> bool {
    MISE_TASK_DIRS.iter().any(|tasks| {
        fs::read_dir(dir.join(tasks)).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().file_stem().is_some_and(|n| n == "install"))
        })
    })
}

/// Hash the settings `dir` passes down, or `None` if it changes what installing does.
fn add_inherited(
    hasher: &mut FnvHasher,
    dir: &Path,
    referenced: &mut BTreeSet<String>,
) -> Option<()> {
    for name in INHERITED_FILES {
        add_settings_file(hasher, &dir.join(name), referenced);
    }
    if has_install_task_file(dir) {
        return None;
    }
    for config in mise_configs(dir) {
        if !install_task_is_plain(&config) {
            return None;
        }
        add_file(hasher, &config);
    }
    Some(())
}

#[cfg(not(test))]
fn env_vars() -> Vec<(String, String)> {
    std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Tests choose the variables, so the developer's own cannot change a result.
#[cfg(test)]
fn env_vars() -> Vec<(String, String)> {
    tests::ENV.with_borrow(Clone::clone)
}

/// Hash the settings files that variables point npm, pnpm or Bun at.
fn add_selected_files(
    hasher: &mut FnvHasher,
    root: &Path,
    env: &[(String, String)],
    referenced: &mut BTreeSet<String>,
) {
    for (variable, under) in SELECTED_FILES {
        for (_, value) in env
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(variable))
        {
            let mut path = match (value.strip_prefix("~/"), std::env::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => root.join(value),
            };
            if !under.is_empty() {
                path.push(under);
            }
            add_settings_file(hasher, &path, referenced);
        }
    }
}

/// Hash the variables that configure a package manager or that a settings file
/// expands.
fn add_env(hasher: &mut FnvHasher, env: &[(String, String)], referenced: &BTreeSet<String>) {
    let mut vars: Vec<&(String, String)> = env
        .iter()
        .filter(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            lower == "node_env"
                || lower == "husky"
                || referenced.contains(&lower)
                || ENV_PREFIXES.iter().any(|p| lower.starts_with(p))
        })
        .collect();
    vars.sort();
    for (name, value) in vars {
        add(hasher, name, value.as_bytes());
    }
}

/// Hash of everything an install reads and does not itself rewrite, or `None`
/// if that cannot be known.
fn settings(root: &Path, toolchains: &[DetectedToolchain]) -> Option<FnvHasher> {
    let env = env_vars();
    let is_set = |variable: &str| {
        env.iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(variable))
    };
    let trackable = toolchains.iter().all(|tc| {
        tc.slug != "rust"
            && tc
                .install_command
                .as_deref()
                .is_none_or(|c| INSTALL_COMMANDS.contains(&c))
    });
    if !trackable
        || !is_self_contained(&package_json(root)?)
        // npm builds this with node-gyp on every install.
        || root.join("binding.gyp").exists()
        || root.join("pnpm-workspace.yaml").exists()
        // Plug'n'Play keeps packages somewhere this does not look.
        || root.join(".pnp.cjs").exists()
        || root.join(".pnp.js").exists()
        // `mise.<env>.toml` files are not followed.
        || is_set("mise_env")
        || is_set("mise_env_file")
        // Nor is a renamed Yarn settings file.
        || is_set("yarn_rc_filename")
    {
        return None;
    }

    let root = crate::paths::canonicalize(root).ok()?;
    let mut hasher = FnvHasher::new();
    // husky does nothing until there is a repository.
    if root.join(".git").exists() {
        add(&mut hasher, "git", b"");
    }
    let mut referenced = BTreeSet::new();
    for tc in toolchains {
        let entry = format!("{} {} {:?}", tc.slug, tc.version, tc.install_command);
        add(&mut hasher, "toolchain", entry.as_bytes());
    }
    for name in PROJECT_FILES {
        add_file(&mut hasher, &root.join(name));
    }
    for dir in root.ancestors() {
        let member = dir != root
            && (dir.join("pnpm-workspace.yaml").exists()
                || package_json(dir).is_some_and(|p| p.get("workspaces").is_some()));
        if member {
            return None;
        }
        add_inherited(&mut hasher, dir, &mut referenced)?;
    }
    if let Some(home) = std::env::home_dir() {
        add_inherited(&mut hasher, &home, &mut referenced)?;
    }
    add_selected_files(&mut hasher, &root, &env, &mut referenced);
    add_env(&mut hasher, &env, &referenced);
    Some(hasher)
}

/// `settings` plus the lockfiles: everything an install reads.
fn inputs(root: &Path, toolchains: &[DetectedToolchain]) -> Option<FnvHasher> {
    let mut hasher = settings(root, toolchains)?;
    for name in LOCKFILES {
        add_file(&mut hasher, &root.join(name));
    }
    Some(hasher)
}

/// Whether every package the manifest asks for is there. Optional and peer
/// dependencies may be left out on purpose.
fn declared_packages_present(root: &Path) -> bool {
    let Some(manifest) = package_json(root) else {
        return false;
    };
    ["dependencies", "devDependencies"]
        .iter()
        .filter_map(|k| manifest.get(k).and_then(|v| v.as_object()))
        .flat_map(|deps| deps.keys())
        .all(|name| {
            root.join("node_modules")
                .join(name)
                .join("package.json")
                .is_file()
        })
}

/// `inputs` plus the state of what was installed. A directory's mtime changes
/// when a package is added to or removed from it.
fn fingerprint(root: &Path, toolchains: &[DetectedToolchain]) -> Option<String> {
    let mut hasher = inputs(root, toolchains)?;
    if !declared_packages_present(root) {
        return None;
    }
    let mut installed = false;
    for name in [
        "node_modules",
        "node_modules/.bin",
        "node_modules/.package-lock.json",
        "node_modules/.modules.yaml",
        "node_modules/.yarn-state.yml",
        ".husky/_",
    ] {
        if let Ok(modified) = fs::metadata(root.join(name)).and_then(|m| m.modified()) {
            installed |= name == "node_modules";
            add(&mut hasher, name, format!("{modified:?}").as_bytes());
        }
    }
    installed.then(|| hasher.finish_hex())
}

/// Whether a successful install of this project can be remembered.
#[must_use]
pub fn install_is_trackable(root: &Path, toolchains: &[DetectedToolchain]) -> bool {
    inputs(root, toolchains).is_some()
}

/// Whether nothing an install reads or wrote has changed since the recorded one.
#[must_use]
pub fn install_is_current(root: &Path, toolchains: &[DetectedToolchain]) -> bool {
    let path = stamp_path(root);
    let fresh = fs::metadata(&path)
        .and_then(|m| m.modified())
        .is_ok_and(|t| {
            SystemTime::now()
                .duration_since(t)
                .is_ok_and(|age| age < MAX_AGE)
        });
    fresh
        && fs::read_to_string(&path)
            .is_ok_and(|saved| fingerprint(root, toolchains).as_deref() == Some(saved.as_str()))
}

/// The settings as they were when an install started.
pub struct InstallRequest(Option<String>);

/// Call before installing, so a half-finished install is not taken as current.
#[must_use]
pub fn begin_install(root: &Path, toolchains: &[DetectedToolchain]) -> InstallRequest {
    let _ = fs::remove_file(stamp_path(root));
    InstallRequest(settings(root, toolchains).map(|h| h.finish_hex()))
}

/// Call after an install that succeeded. Nothing is recorded if a setting
/// changed meanwhile. Best effort: without a stamp the next command installs
/// again.
pub fn record_install(root: &Path, toolchains: &[DetectedToolchain], request: InstallRequest) {
    if settings(root, toolchains).map(|h| h.finish_hex()) != request.0 {
        return;
    }
    if let Some(hash) = fingerprint(root, toolchains) {
        let _ = fs::create_dir_all(root.join(".appz"));
        let _ = fs::write(stamp_path(root), hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        pub(super) static ENV: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    }

    fn set_env(vars: &[(&str, &str)]) {
        ENV.set(
            vars.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        );
    }

    const MANIFEST: &str = r#"{"dependencies":{"a":"1.0.0"},"devDependencies":{"@s/b":"1.0.0"}}"#;

    fn project(manifest: &str) -> tempfile::TempDir {
        set_env(&[]);
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("package.json"), manifest).unwrap();
        for name in ["a", "@s/b"] {
            let package = dir.path().join("node_modules").join(name);
            fs::create_dir_all(&package).unwrap();
            fs::write(package.join("package.json"), "{}").unwrap();
        }
        dir
    }

    fn toolchain(slug: &'static str, install: Option<&str>) -> DetectedToolchain {
        DetectedToolchain {
            name: "t",
            slug,
            mise_plugin: slug,
            version: "lts".into(),
            version_files: &[],
            frameworks: Vec::new(),
            build_command: None,
            install_command: install.map(String::from),
            dev_command: None,
            test_command: None,
            lint_command: None,
            format_command: None,
            format_tool: None,
            output_directory: None,
            env_prefix: None,
        }
    }

    fn node() -> Vec<DetectedToolchain> {
        vec![toolchain("node", None)]
    }

    fn record(dir: &tempfile::TempDir) {
        record_install(dir.path(), &node(), begin_install(dir.path(), &node()));
    }

    fn recorded(manifest: &str) -> tempfile::TempDir {
        let dir = project(manifest);
        record(&dir);
        dir
    }

    #[test]
    fn current_only_after_a_recorded_install() {
        let dir = project(MANIFEST);
        assert!(!install_is_current(dir.path(), &node()));
        record(&dir);
        assert!(install_is_current(dir.path(), &node()));
    }

    #[test]
    fn source_edits_keep_it_current() {
        let dir = recorded(MANIFEST);
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.js"), "1").unwrap();
        assert!(install_is_current(dir.path(), &node()));
    }

    #[test]
    fn any_changed_input_reinstalls() {
        for name in [
            "package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            ".npmrc",
            ".yarnrc",
            ".yarnrc.yml",
            "bunfig.toml",
            ".nvmrc",
            "mise.toml",
        ] {
            let dir = recorded(MANIFEST);
            // Still valid, so the content and not a parse failure is what counts.
            let changed = match name {
                "package.json" => r#"{"dependencies":{"a":"2.0.0"}}"#,
                _ => "# changed",
            };
            fs::write(dir.path().join(name), changed).unwrap();
            assert!(!install_is_current(dir.path(), &node()), "{name}");
        }
    }

    #[test]
    fn a_changed_toolchain_version_reinstalls() {
        let dir = recorded(MANIFEST);
        let mut changed = node();
        changed[0].version = "22".into();
        assert!(!install_is_current(dir.path(), &changed));
    }

    #[test]
    fn removed_dependencies_reinstall() {
        for gone in ["node_modules", "node_modules/a", "node_modules/@s/b"] {
            let dir = recorded(MANIFEST);
            fs::remove_dir_all(dir.path().join(gone)).unwrap();
            assert!(!install_is_current(dir.path(), &node()), "{gone}");
        }
        // Gutted, with the directory left in place.
        let dir = recorded(MANIFEST);
        fs::remove_file(dir.path().join("node_modules/a/package.json")).unwrap();
        assert!(!install_is_current(dir.path(), &node()));
    }

    #[test]
    fn a_removed_transitive_package_reinstalls() {
        let dir = project(MANIFEST);
        let transitive = dir.path().join("node_modules/transitive");
        fs::create_dir_all(&transitive).unwrap();
        record(&dir);
        // Coarse filesystem clocks must still see the directory change.
        std::thread::sleep(Duration::from_millis(50));
        fs::remove_dir_all(transitive).unwrap();
        assert!(!install_is_current(dir.path(), &node()));
    }

    #[test]
    fn a_missing_declared_package_is_never_recorded() {
        let dir = recorded(r#"{"dependencies":{"not-there":"1.0.0"}}"#);
        assert!(!stamp_path(dir.path()).exists());
    }

    #[test]
    fn absent_optional_packages_are_allowed() {
        let dir = recorded(r#"{"optionalDependencies":{"other-os":"1.0.0"}}"#);
        assert!(install_is_current(dir.path(), &node()));
    }

    #[test]
    fn an_old_stamp_reinstalls() {
        let dir = recorded(MANIFEST);
        fs::File::options()
            .write(true)
            .open(stamp_path(dir.path()))
            .unwrap()
            .set_modified(SystemTime::now() - MAX_AGE - Duration::from_secs(1))
            .unwrap();
        assert!(!install_is_current(dir.path(), &node()));
    }

    #[test]
    fn projects_that_read_other_files_are_never_current() {
        for manifest in [
            r#"{"scripts":{"postinstall":"prisma generate"}}"#,
            r#"{"scripts":{"prepare":"x"}}"#,
            r#"{"workspaces":["packages/*"]}"#,
            r#"{"pnpm":{"patchedDependencies":{}}}"#,
            r#"{"dependencies":{"a":"file:../a"}}"#,
            r#"{"devDependencies":{"a":"workspace:*"}}"#,
            r#"{"dependencies":{"a":"../a"}}"#,
            "not json",
        ] {
            let dir = recorded(manifest);
            assert!(!install_is_trackable(dir.path(), &node()), "{manifest}");
            assert!(!install_is_current(dir.path(), &node()), "{manifest}");
        }
    }

    #[test]
    fn what_husky_depends_on_reinstalls() {
        let manifest = r#"{"scripts":{"prepare":"husky"}}"#;
        let dir = project(manifest);
        set_env(&[("HUSKY", "0")]);
        record(&dir);
        set_env(&[]);
        assert!(!install_is_current(dir.path(), &node()), "HUSKY");

        let dir = recorded(manifest);
        fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(!install_is_current(dir.path(), &node()), "git init");

        let dir = project(manifest);
        fs::create_dir_all(dir.path().join(".husky/_")).unwrap();
        record(&dir);
        assert!(install_is_current(dir.path(), &node()));
        fs::remove_dir(dir.path().join(".husky/_")).unwrap();
        assert!(!install_is_current(dir.path(), &node()), "hooks removed");
    }

    #[test]
    fn a_husky_prepare_script_is_trackable() {
        for script in ["husky", "husky install"] {
            let dir = project(&format!(r#"{{"scripts":{{"prepare":"{script}"}}}}"#));
            assert!(install_is_trackable(dir.path(), &node()), "{script}");
        }
        let dir = project(r#"{"scripts":{"postinstall":"husky"}}"#);
        assert!(!install_is_trackable(dir.path(), &node()));
    }

    #[test]
    fn other_toolchains_and_custom_installs_are_never_current() {
        for extra in [
            toolchain("rust", None),
            toolchain("python", Some("pip install -r requirements.txt")),
            toolchain("nextjs", Some("npm ci && ./gen.sh")),
        ] {
            let dir = project(MANIFEST);
            let mut all = node();
            all.push(extra);
            assert!(!install_is_trackable(dir.path(), &all));
        }
    }

    #[test]
    fn a_native_addon_or_workspace_is_never_current() {
        for name in ["binding.gyp", "pnpm-workspace.yaml"] {
            let dir = project(MANIFEST);
            fs::write(dir.path().join(name), "").unwrap();
            assert!(!install_is_trackable(dir.path(), &node()), "{name}");
        }
        let parent = project(r#"{"workspaces":["app"]}"#);
        let app = parent.path().join("app");
        fs::create_dir_all(app.join("node_modules")).unwrap();
        fs::write(app.join("package.json"), MANIFEST).unwrap();
        assert!(!install_is_trackable(&app, &node()));
    }

    #[test]
    fn a_setting_inherited_from_a_parent_reinstalls() {
        set_env(&[]);
        let parent = tempfile::tempdir().unwrap();
        let app = parent.path().join("app");
        fs::create_dir_all(app.join("node_modules")).unwrap();
        fs::write(app.join("package.json"), "{}").unwrap();
        fs::write(
            parent.path().join(".yarnrc"),
            "--install.ignore-optional true",
        )
        .unwrap();
        record_install(&app, &node(), begin_install(&app, &node()));
        assert!(install_is_current(&app, &node()));
        fs::remove_file(parent.path().join(".yarnrc")).unwrap();
        assert!(!install_is_current(&app, &node()));
    }

    #[test]
    fn a_manifest_edited_during_the_install_is_not_recorded() {
        let dir = project(MANIFEST);
        let request = begin_install(dir.path(), &node());
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        record_install(dir.path(), &node(), request);
        assert!(!install_is_current(dir.path(), &node()));
    }

    #[test]
    fn a_setting_edited_during_the_install_is_not_recorded() {
        for name in [".npmrc", "mise.toml", ".nvmrc"] {
            let dir = project(MANIFEST);
            let request = begin_install(dir.path(), &node());
            fs::write(dir.path().join(name), "# changed").unwrap();
            record_install(dir.path(), &node(), request);
            assert!(!stamp_path(dir.path()).exists(), "{name}");
        }
    }

    #[test]
    fn a_lockfile_written_by_the_install_is_recorded() {
        let dir = project(MANIFEST);
        let request = begin_install(dir.path(), &node());
        fs::write(dir.path().join("package-lock.json"), "{}").unwrap();
        record_install(dir.path(), &node(), request);
        assert!(install_is_current(dir.path(), &node()));
    }

    #[test]
    fn a_variable_a_settings_file_expands_reinstalls() {
        for reference in [
            "$INSTALL_OMIT",
            "${INSTALL_OMIT}",
            "${INSTALL_OMIT?}",
            "${INSTALL_OMIT:-dev}",
        ] {
            let dir = project(MANIFEST);
            fs::write(dir.path().join(".npmrc"), format!("omit={reference}\n")).unwrap();
            set_env(&[("INSTALL_OMIT", "optional")]);
            record(&dir);
            set_env(&[("INSTALL_OMIT", "optional"), ("UNRELATED", "1")]);
            assert!(install_is_current(dir.path(), &node()), "{reference}");
            for changed in [&[("INSTALL_OMIT", "peer")][..], &[]] {
                set_env(changed);
                assert!(!install_is_current(dir.path(), &node()), "{reference}");
            }
        }
    }

    #[test]
    fn a_settings_file_named_by_a_variable_reinstalls() {
        let elsewhere = tempfile::tempdir().unwrap();
        let base = elsewhere.path().to_str().unwrap();
        for (variable, under) in SELECTED_FILES {
            let dir = project(MANIFEST);
            let file = elsewhere.path().join(under);
            let file = if under.is_empty() {
                elsewhere.path().join("npmrc")
            } else {
                file
            };
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "a=1").unwrap();
            let value = if under.is_empty() {
                file.to_str().unwrap()
            } else {
                base
            };
            set_env(&[(variable, value)]);
            record(&dir);
            assert!(
                install_is_current(dir.path(), &node()),
                "{variable} {under}"
            );
            fs::write(&file, "a=2").unwrap();
            assert!(
                !install_is_current(dir.path(), &node()),
                "{variable} {under}"
            );
        }
    }

    #[test]
    fn variables_that_redirect_settings_are_never_current() {
        for variable in ["MISE_ENV", "MISE_ENV_FILE", "YARN_RC_FILENAME"] {
            let dir = project(MANIFEST);
            set_env(&[(variable, "x")]);
            assert!(!install_is_trackable(dir.path(), &node()), "{variable}");
        }
    }

    #[test]
    fn plug_and_play_is_never_current() {
        let dir = project(MANIFEST);
        fs::write(dir.path().join(".pnp.cjs"), "").unwrap();
        assert!(!install_is_trackable(dir.path(), &node()));
    }

    #[test]
    fn an_install_task_defined_elsewhere_is_never_current() {
        for file in [
            "mise.local.toml",
            ".mise.toml",
            ".config/mise/config.toml",
            ".config/mise/conf.d/extra.toml",
            "mise-tasks/install",
            ".mise/tasks/install.sh",
        ] {
            let dir = recorded(MANIFEST);
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "[tasks.install]\nrun = \"./gen.sh\"\n").unwrap();
            assert!(!install_is_trackable(dir.path(), &node()), "{file}");
            assert!(!install_is_current(dir.path(), &node()), "{file}");
        }
    }

    #[test]
    fn a_config_that_loads_variables_from_elsewhere_is_never_current() {
        let dir = project(MANIFEST);
        let trackable = |config: &str| {
            fs::write(dir.path().join("mise.toml"), config).unwrap();
            install_is_trackable(dir.path(), &node())
        };
        for config in [
            "[env]\n_.file = \".env\"",
            "[env]\n_.source = \"env.sh\"",
            "[[env]]\n_.file = \".env\"",
            "[env]\nmise.file = \".env\"",
            "env_file = \".env\"",
            "[settings]\nenv_file = \".env\"",
            "[env]\nNODE_ENV = \"{{env.BUILD}}\"",
        ] {
            assert!(!trackable(config), "{config}");
        }
        assert!(trackable(
            "[env]\nA = \"1\"\nDIR = \"{{config_root}}/x\"\n_.path = \"bin\""
        ));
    }

    #[test]
    fn only_the_generated_install_task_is_trackable() {
        let dir = project(MANIFEST);
        let task = |body: &str| {
            fs::write(
                dir.path().join("mise.toml"),
                format!("[tasks.install]\n{body}"),
            )
            .unwrap();
            install_is_trackable(dir.path(), &node())
        };
        assert!(task("run = [\"npm install\"]\nsources = [\"**/*\"]"));
        assert!(task("run = \"pnpm install\""));
        assert!(!task("run = \"npm install && ./gen.sh\""));
        assert!(!task("run = \"npm install\"\ndepends = [\"gen\"]"));
    }
}
