use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use oxc::{
    allocator::Allocator,
    codegen::Codegen,
    parser::Parser,
    semantic::SemanticBuilder,
    span::SourceType,
    transformer::{TransformOptions, Transformer},
};
use rquickjs::{
    Ctx, Error, Exception, Function, Module, Promise,
    function::Func,
    loader::{ImportAttributes, Loader, Resolver},
    module::Declared,
};
use rusqlite::{
    Connection, params_from_iter,
    types::{Value as SqlValue, ValueRef},
};
use serde_json::{Value, json};

/// Resolves imports the way Node does for a definition: local files under the definitions
/// folder, and packages from the `node_modules` folders above the importing file.
pub(super) struct LocalModules(pub(super) PathBuf);

impl Resolver for LocalModules {
    fn resolve<'js>(
        &mut self,
        _: &Ctx<'js>,
        importer: &str,
        specifier: &str,
        attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let refuse = |message: &str| Error::new_resolving_message(importer, specifier, message);
        let json = match &attributes {
            None => false,
            Some(attributes) => {
                let keys = attributes
                    .keys()
                    .collect::<rquickjs::Result<Vec<String>>>()?;
                if keys.iter().any(|key| key != "type")
                    || attributes.get_type()?.as_deref() != Some("json")
                {
                    return Err(refuse(
                        "only the import attribute type: \"json\" is supported",
                    ));
                }
                true
            }
        };
        let resolved = resolve(Path::new(importer), specifier, Mode::Import)
            .map_err(|error| refuse(&error))?;
        if !resolved.starts_with(&self.0) && !in_node_modules(&resolved) {
            return Err(Error::new_resolving(importer, specifier));
        }
        let is_json = resolved
            .extension()
            .is_some_and(|extension| extension == "json");
        if json != is_json {
            return Err(refuse(if is_json {
                "a JSON module needs the import attribute type: \"json\""
            } else {
                "the import attribute type: \"json\" needs a .json file"
            }));
        }
        resolved
            .into_os_string()
            .into_string()
            .map_err(|_| Error::new_resolving(importer, specifier))
    }
}

/// Loads ESM, CommonJS and JSON modules. Holds the definition files, whose CommonJS default
/// export is read the way the Node server reads it.
pub(super) struct TypeScript(pub(super) Vec<PathBuf>);

impl Loader for TypeScript {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let fail = |message: String| Error::new_loading_message(name, message);
        let path = Path::new(name);
        let source = read_source(path).map_err(fail)?;
        let source = match kind(path, &source).map_err(fail)? {
            Kind::Json => {
                serde_json::from_str::<Value>(&source).map_err(|error| fail(error.to_string()))?;
                format!("export default JSON.parse({});", json!(source))
            }
            Kind::CommonJs => {
                let code = code(name, path, &source, Kind::CommonJs)?;
                commonjs_module(name, &code, self.0.iter().any(|file| file == path))
            }
            Kind::Esm => code(name, path, &source, Kind::Esm)?,
        };
        Module::declare(ctx.clone(), name, source)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Import,
    Require,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Esm,
    CommonJs,
    Json,
}

const BUILTINS: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

fn in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str() == "node_modules")
}

/// Joins a `/`-separated specifier without leaving `.` or `..` in a verbatim Windows path.
fn join(base: &Path, relative: &str) -> PathBuf {
    let mut path = base.to_owned();
    for part in relative.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                path.pop();
            }
            part => path.push(part),
        }
    }
    path
}

pub(super) fn resolve(importer: &Path, specifier: &str, mode: Mode) -> Result<PathBuf, String> {
    let name = specifier.strip_prefix("node:").unwrap_or(specifier);
    if specifier.starts_with("node:") || BUILTINS.contains(&name.split('/').next().unwrap_or(name))
    {
        return Err(format!(
            "the Node built-in module {specifier} is not available in the embedded workflow host"
        ));
    }
    let base = importer.parent().unwrap_or(Path::new("."));
    let found = if matches!(specifier, "." | "..")
        || specifier.starts_with("./")
        || specifier.starts_with("../")
        || Path::new(specifier).is_absolute()
    {
        let path = if Path::new(specifier).is_absolute() {
            PathBuf::from(specifier)
        } else {
            join(base, specifier)
        };
        match mode {
            Mode::Import => path.is_file().then_some(path),
            Mode::Require => as_file(&path).or_else(|| as_directory(&path)),
        }
    } else if specifier.starts_with('#') || specifier.contains(':') {
        return Err(format!(
            "the specifier {specifier} is not supported by the embedded workflow host"
        ));
    } else {
        package(base, specifier, mode)?
    };
    found
        .ok_or_else(|| format!("Cannot find module '{specifier}'"))?
        .canonicalize()
        .map_err(|error| format!("Cannot find module '{specifier}': {error}"))
}

fn as_file(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_owned());
    }
    ["js", "json"].into_iter().find_map(|extension| {
        let mut name = path.as_os_str().to_owned();
        name.push(".");
        name.push(extension);
        Some(PathBuf::from(name)).filter(|path| path.is_file())
    })
}

fn as_directory(path: &Path) -> Option<PathBuf> {
    let main = manifest(path).and_then(|manifest| Some(manifest.get("main")?.as_str()?.to_owned()));
    let index = |path: &Path| {
        ["index.js", "index.json"]
            .into_iter()
            .map(|name| path.join(name))
            .find(|path| path.is_file())
    };
    main.and_then(|main| {
        let main = join(path, &main);
        as_file(&main).or_else(|| index(&main))
    })
    .or_else(|| index(path))
}

fn manifest(directory: &Path) -> Option<Value> {
    let text = fs::read_to_string(directory.join("package.json")).ok()?;
    Some(serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn package(base: &Path, specifier: &str, mode: Mode) -> Result<Option<PathBuf>, String> {
    let split = if specifier.starts_with('@') {
        specifier.match_indices('/').nth(1).map(|(index, _)| index)
    } else {
        specifier.find('/')
    };
    let (name, rest) = split.map_or((specifier, ""), |index| specifier.split_at(index));
    if name.is_empty() || (name.starts_with('@') && !name.contains('/')) {
        return Err(format!("{specifier} is not a valid package name"));
    }
    for directory in base.ancestors() {
        if directory
            .file_name()
            .is_some_and(|name| name == "node_modules")
        {
            continue;
        }
        let root = join(&directory.join("node_modules"), name);
        if !root.is_dir() {
            continue;
        }
        let exports = manifest(&root).and_then(|manifest| manifest.get("exports").cloned());
        if let Some(exports) = exports.filter(|exports| !exports.is_null()) {
            let conditions: &[&str] = match mode {
                Mode::Import => &["node", "import", "default"],
                Mode::Require => &["node", "require", "default"],
            };
            let subpath = format!(".{rest}");
            return exported(&root, &exports, &subpath, conditions)
                .map(Some)
                .ok_or_else(|| {
                    format!("Package subpath '{subpath}' is not defined by \"exports\" in {name}")
                });
        }
        if rest.is_empty() {
            return Ok(as_directory(&root));
        }
        let path = join(&root, rest);
        return Ok(match mode {
            Mode::Import => path.is_file().then_some(path),
            Mode::Require => as_file(&path).or_else(|| as_directory(&path)),
        });
    }
    Ok(None)
}

fn exported(root: &Path, exports: &Value, subpath: &str, conditions: &[&str]) -> Option<PathBuf> {
    let Some(map) = exports
        .as_object()
        .filter(|map| map.keys().next().is_some_and(|key| key.starts_with('.')))
    else {
        return (subpath == ".")
            .then(|| target(root, exports, "", conditions))
            .flatten();
    };
    if let Some(value) = map.get(subpath) {
        return target(root, value, "", conditions);
    }
    let mut best: Option<(&str, &Value, usize)> = None;
    for (key, value) in map {
        let Some((prefix, suffix)) = key.split_once('*') else {
            continue;
        };
        if subpath.len() >= prefix.len() + suffix.len()
            && subpath.starts_with(prefix)
            && subpath.ends_with(suffix)
            && best.is_none_or(|(_, _, length)| prefix.len() > length)
        {
            best = Some((
                &subpath[prefix.len()..subpath.len() - suffix.len()],
                value,
                prefix.len(),
            ));
        }
    }
    let (star, value, _) = best?;
    target(root, value, star, conditions)
}

fn target(root: &Path, value: &Value, star: &str, conditions: &[&str]) -> Option<PathBuf> {
    match value {
        Value::String(path) => {
            let path = path.strip_prefix("./")?.replace('*', star);
            let escapes = path
                .split(['/', '\\'])
                .any(|part| matches!(part, "." | ".." | "node_modules"));
            (!escapes).then(|| join(root, &path))
        }
        Value::Array(targets) => targets
            .iter()
            .find_map(|value| target(root, value, star, conditions)),
        Value::Object(map) => map
            .iter()
            .find(|(condition, _)| {
                *condition == "default" || conditions.contains(&condition.as_str())
            })
            .and_then(|(_, value)| target(root, value, star, conditions)),
        _ => None,
    }
}

/// The sources one engine loaded, by path. A reload compares them with the files on disk, and
/// a definition set that cannot start is replaced by the last one that did, read from here.
pub(super) type Sources = std::collections::BTreeMap<PathBuf, String>;

thread_local! {
    static PINNED: std::cell::RefCell<Option<Sources>> = const { std::cell::RefCell::new(None) };
    static READ: std::cell::RefCell<Sources> = const { std::cell::RefCell::new(Sources::new()) };
}

/// Loads the next engine from disk, or from `pinned` where it holds the file; returns what the
/// previous engine read.
pub(super) fn track_sources(pinned: Option<Sources>) -> Sources {
    PINNED.with(|cell| *cell.borrow_mut() = pinned);
    READ.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

/// What the engine has read so far.
pub(super) fn sources_read() -> Sources {
    READ.with(|cell| cell.borrow().clone())
}

/// A source as `read_source` would take it from disk, or nothing for a file that is gone.
pub(super) fn read_disk(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn read_source(path: &Path) -> Result<String, String> {
    let pinned = PINNED.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|sources| sources.get(path).cloned())
    });
    let source = match pinned {
        Some(source) => source,
        None => fs::read_to_string(path).map_err(|error| error.to_string())?,
    };
    READ.with(|cell| cell.borrow_mut().insert(path.to_owned(), source.clone()));
    let source = source.strip_prefix('\u{feff}').unwrap_or(&source);
    // Node ignores a leading hashbang line, which no wrapper can hold.
    Ok(match source.strip_prefix("#!") {
        Some(rest) => format!("//{rest}"),
        None => source.to_owned(),
    })
}

/// How Node reads a file: by extension, then by the nearest package.json `type`, then by
/// whether the source only parses as a module.
fn kind(path: &Path, source: &str) -> Result<Kind, String> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");
    let typescript = matches!(extension, "ts" | "mts" | "cts");
    if typescript && in_node_modules(path) {
        return Err("TypeScript files under node_modules are not supported".into());
    }
    Ok(match extension {
        "mjs" | "mts" => Kind::Esm,
        "cjs" | "cts" => Kind::CommonJs,
        "json" => Kind::Json,
        "js" | "ts" => {
            let declared = path
                .ancestors()
                .skip(1)
                .find_map(manifest)
                .and_then(|manifest| Some(manifest.get("type")?.as_str()?.to_owned()));
            match declared.as_deref() {
                Some("module") => Kind::Esm,
                Some("commonjs") => Kind::CommonJs,
                _ => detect(source, typescript),
            }
        }
        _ => return Err("expected a JavaScript, TypeScript or JSON module".into()),
    })
}

fn detect(source: &str, typescript: bool) -> Kind {
    let allocator = Allocator::default();
    let module = if typescript {
        SourceType::ts()
    } else {
        SourceType::mjs()
    };
    let parsed = Parser::new(&allocator, source, module).parse();
    if parsed.module_record.has_module_syntax || !parsed.module_record.import_metas.is_empty() {
        return Kind::Esm;
    }
    let script = Parser::new(&allocator, source, module.with_script(true)).parse();
    // Top-level await parses only as a module, and then Node runs the file as one.
    if script.errors.is_empty() || !parsed.errors.is_empty() {
        Kind::CommonJs
    } else {
        Kind::Esm
    }
}

fn code(name: &str, path: &Path, source: &str, kind: Kind) -> rquickjs::Result<String> {
    let extension = path.extension().and_then(|extension| extension.to_str());
    if !matches!(extension, Some("ts" | "mts" | "cts")) {
        return Ok(source.to_owned());
    }
    let source_type = SourceType::ts().with_script(kind == Kind::CommonJs);
    transpile(name, path, source, source_type)
}

/// An ES module over a CommonJS file. Its named exports come from a scan of the source, as
/// Node's CommonJS lexer finds them, and are read once the file has run.
fn commonjs_module(name: &str, source: &str, definition: bool) -> String {
    static ASSIGNED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"\bexports\s*(?:\.\s*([A-Za-z_$][\w$]*)|\[\s*["']([^"'\\]+)["']\s*\])\s*=[^=]|Object\.defineProperty\(\s*(?:module\.)?exports\s*,\s*["']([^"'\\]+)["']"#,
        )
        .unwrap()
    });
    static LITERAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\bmodule\.exports\s*=\s*\{([^{}]*)\}").unwrap()
    });
    let mut names = Vec::new();
    for found in ASSIGNED.captures_iter(source) {
        names.extend(
            found
                .iter()
                .skip(1)
                .flatten()
                .map(|name| name.as_str().to_owned()),
        );
    }
    for found in LITERAL.captures_iter(source) {
        for entry in found[1].split(',') {
            let key = entry
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches("...");
            let key = key.trim_matches(['"', '\'']);
            if !key.is_empty()
                && key
                    .chars()
                    .all(|c| c == '_' || c == '$' || c.is_alphanumeric())
            {
                names.push(key.to_owned());
            }
        }
    }
    names.retain(|name| name != "default" && name != "module.exports");
    names.sort();
    names.dedup();
    // An empty `module.exports` says nothing about what a definition file defines.
    let default = if definition {
        "typeof exported === \"object\" && exported !== null && !Array.isArray(exported) && Object.keys(exported).length === 0 ? undefined : exported"
    } else {
        "exported"
    };
    let mut module = format!(
        "const exported = globalThis.workflowHostCommonJs({});\nexport default {default};\nexport {{ exported as \"module.exports\" }};\n",
        json!(name)
    );
    for (index, name) in names.iter().enumerate() {
        module.push_str(&format!(
            "const named{index} = exported[{0}];\nexport {{ named{index} as {0} }};\n",
            json!(name)
        ));
    }
    module
}

/// Gives the prelude what `require` needs: Node's CommonJS resolution and a compiler that
/// runs a file as Node's module wrapper would, outside strict mode.
pub(super) fn install_commonjs(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    ctx.globals().set(
        "workflowHostResolve",
        Func::from(|ctx: Ctx<'_>, from: String, specifier: String| {
            resolve(Path::new(&from), &specifier, Mode::Require)
                .and_then(|path| {
                    path.into_os_string()
                        .into_string()
                        .map_err(|_| "the module path is not UTF-8".into())
                })
                .map_err(|error| Exception::throw_message(&ctx, &error))
        }),
    )?;
    ctx.globals()
        .set("workflowHostCompile", Func::from(compile))?;
    Ok(())
}

fn compile<'js>(ctx: Ctx<'js>, file: String) -> rquickjs::Result<rquickjs::Value<'js>> {
    let path = Path::new(&file);
    let throw = |message: String| Exception::throw_message(&ctx, &message);
    let source = read_source(path).map_err(throw)?;
    match kind(path, &source).map_err(throw)? {
        Kind::Json => ctx.json_parse(source),
        Kind::Esm => Err(throw(format!(
            "require() of the ES module {file} is not supported by the embedded workflow host. Use import instead."
        ))),
        Kind::CommonJs => {
            let code = code(&file, path, &source, Kind::CommonJs)?;
            let mut options = rquickjs::context::EvalOptions::default();
            options.strict = false;
            options.filename = Some(file.clone());
            ctx.eval_with_options(
                format!(
                    "(function (exports, require, module, __filename, __dirname) {{{code}\n}})"
                ),
                options,
            )
        }
    }
}

fn transpile(
    name: &str,
    path: &Path,
    source: &str,
    source_type: SourceType,
) -> rquickjs::Result<String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    check_diagnostics(name, parsed.errors)?;
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program);
    check_diagnostics(name, semantic.errors)?;
    let transformed = Transformer::new(&allocator, path, &TransformOptions::default())
        .build_with_scoping(semantic.semantic.into_scoping(), &mut program);
    check_diagnostics(name, transformed.errors)?;
    Ok(Codegen::new().build(&program).code)
}

fn check_diagnostics(
    name: &str,
    diagnostics: Vec<oxc::diagnostics::OxcDiagnostic>,
) -> rquickjs::Result<()> {
    match diagnostics.first() {
        Some(error) => Err(Error::new_loading_message(name, error.to_string())),
        None => Ok(()),
    }
}

pub(super) fn sqlite(
    db: &Connection,
    sql: &str,
    input: &str,
    safe: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let params: Vec<Value> = serde_json::from_str(input)?;
    let params: Vec<SqlValue> = params
        .into_iter()
        .map(|param| {
            Ok(match param {
                Value::Null => SqlValue::Null,
                Value::Number(number) => match number.as_i64() {
                    Some(value) => SqlValue::Integer(value),
                    None => SqlValue::Real(number.as_f64().ok_or("invalid SQLite number")?),
                },
                Value::String(value) => SqlValue::Text(value),
                Value::Object(ref value) if value.contains_key("integer") => SqlValue::Integer(
                    value["integer"]
                        .as_str()
                        .ok_or("invalid SQLite integer")?
                        .parse()?,
                ),
                Value::Object(ref value) if value.contains_key("blob") => {
                    SqlValue::Blob(serde_json::from_value(value["blob"].clone())?)
                }
                _ => return Err("unsupported SQLite parameter".into()),
            })
        })
        .collect::<Result<_, Box<dyn std::error::Error>>>()?;
    let mut statement = db.prepare(sql)?;
    let columns: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut rows = statement.query(params_from_iter(params))?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let cells = (0..columns.len())
            .map(|index| {
                Ok(match row.get_ref(index)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(value) if safe => json!({"integer": value.to_string()}),
                    ValueRef::Integer(value) => json!(value),
                    ValueRef::Real(value) if value.is_finite() => json!(value),
                    ValueRef::Real(_) => return Err("non-finite SQLite value".into()),
                    ValueRef::Text(value) => json!(std::str::from_utf8(value)?),
                    ValueRef::Blob(value) => json!({"blob": value}),
                })
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
        result.push(cells);
    }
    Ok(serde_json::to_string(&(columns, result))?)
}

pub(super) fn finish(
    ctx: &Ctx<'_>,
    result: &Promise<'_>,
    deadline: Instant,
) -> rquickjs::Result<String> {
    let tick: Function = ctx.globals().get("workflowProbeTick")?;
    loop {
        match result.finish() {
            Err(Error::WouldBlock) if Instant::now() < deadline => {
                let wait: i64 = tick.call(())?;
                if wait < 0 {
                    return Err(Exception::throw_message(
                        ctx,
                        "workflow stopped with no jobs or timers",
                    ));
                }
                std::thread::sleep(
                    Duration::from_millis(wait as u64)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(Error::WouldBlock) => {
                return Err(Exception::throw_message(ctx, "workflow deadline exceeded"));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, name: &str, text: &str) -> PathBuf {
        let path = join(root, name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn packages_resolve_through_exports_main_and_conditions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let importer = write(&root, "defs/release.ts", "");
        write(
            &root,
            "node_modules/dual/package.json",
            r#"{"exports":{".":{"import":"./esm.js","require":"./cjs.js"},"./parts/*":"./lib/*.js","./hidden":null}}"#,
        );
        for name in ["esm.js", "cjs.js", "lib/one.js"] {
            write(&root, &format!("node_modules/dual/{name}"), "");
        }
        write(
            &root,
            "node_modules/legacy/package.json",
            r#"{"main":"lib/main"}"#,
        );
        write(&root, "node_modules/legacy/lib/main.js", "");
        write(&root, "node_modules/@scope/pkg/index.js", "");
        let found = |specifier, mode| {
            resolve(&importer, specifier, mode)
                .map(|path| path.strip_prefix(&root).unwrap().to_owned())
        };
        assert_eq!(
            found("dual", Mode::Import).unwrap(),
            join(Path::new(""), "node_modules/dual/esm.js")
        );
        assert_eq!(
            found("dual", Mode::Require).unwrap(),
            join(Path::new(""), "node_modules/dual/cjs.js")
        );
        assert_eq!(
            found("dual/parts/one", Mode::Import).unwrap(),
            join(Path::new(""), "node_modules/dual/lib/one.js")
        );
        assert!(
            found("dual/hidden", Mode::Import)
                .unwrap_err()
                .contains("not defined by \"exports\"")
        );
        assert!(found("dual/esm.js", Mode::Import).is_err());
        assert_eq!(
            found("legacy", Mode::Import).unwrap(),
            join(Path::new(""), "node_modules/legacy/lib/main.js")
        );
        assert_eq!(
            found("@scope/pkg", Mode::Require).unwrap(),
            join(Path::new(""), "node_modules/@scope/pkg/index.js")
        );
        assert!(
            found("node:fs", Mode::Import)
                .unwrap_err()
                .contains("built-in")
        );
        assert!(
            found("fs/promises", Mode::Require)
                .unwrap_err()
                .contains("built-in")
        );
        assert!(
            found("missing", Mode::Import)
                .unwrap_err()
                .contains("Cannot find module")
        );
    }

    #[test]
    fn relative_requires_probe_extensions_but_imports_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let importer = write(&root, "release.ts", "");
        write(&root, "helper.js", "");
        write(&root, "lib/index.json", "{}");
        assert!(resolve(&importer, "./helper", Mode::Require).is_ok());
        assert!(
            resolve(&importer, "./lib", Mode::Require)
                .unwrap()
                .ends_with("index.json")
        );
        assert!(resolve(&importer, "./helper", Mode::Import).is_err());
        assert!(resolve(&importer, "./helper.js", Mode::Import).is_ok());
    }

    #[test]
    fn module_kind_follows_extension_package_type_then_syntax() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let plain = write(&root, "plain.ts", "");
        assert!(kind(&plain, "module.exports = 1;").unwrap() == Kind::CommonJs);
        assert!(kind(&plain, "T3.workflow('x');").unwrap() == Kind::CommonJs);
        assert!(kind(&plain, "export {};").unwrap() == Kind::Esm);
        assert!(kind(&plain, "await Promise.resolve();").unwrap() == Kind::Esm);
        assert!(kind(&plain, "console.log(import.meta.url);").unwrap() == Kind::Esm);
        assert!(kind(&write(&root, "a.cts", ""), "export {};").unwrap() == Kind::CommonJs);
        let typed = write(&root, "typed/x.js", "");
        write(&root, "typed/package.json", r#"{"type":"module"}"#);
        assert!(kind(&typed, "module.exports = 1;").unwrap() == Kind::Esm);
        let packaged = write(&root, "node_modules/p/x.ts", "");
        assert!(kind(&packaged, "").unwrap_err().contains("node_modules"));
    }

    #[test]
    fn commonjs_modules_name_the_exports_a_lexer_finds() {
        let module = commonjs_module(
            "C:/x.js",
            "exports.a = 1; module.exports.b = 2; exports['c-d'] = 3; Object.defineProperty(exports, 'e', {}); exports.f === 1; module.exports = { g, h: 1 };",
            true,
        );
        for name in ["\"a\"", "\"b\"", "\"c-d\"", "\"e\"", "\"g\"", "\"h\""] {
            assert!(module.contains(&format!("as {name}")), "{name} in {module}");
        }
        assert!(!module.contains("as \"f\""));
        assert!(module.contains("Object.keys(exported).length === 0 ? undefined"));
    }
}
