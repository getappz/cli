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
    loader::{ImportAttributes, Loader, Resolver},
    module::Declared,
};
use rusqlite::{
    Connection, params_from_iter,
    types::{Value as SqlValue, ValueRef},
};
use serde_json::{Value, json};

pub(super) struct LocalModules(pub(super) PathBuf);

impl Resolver for LocalModules {
    fn resolve<'js>(
        &mut self,
        _: &Ctx<'js>,
        importer: &str,
        specifier: &str,
        attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let path = if specifier.starts_with("./") || specifier.starts_with("../") {
            Path::new(importer).with_file_name(specifier)
        } else if Path::new(specifier).is_absolute() {
            PathBuf::from(specifier)
        } else {
            return Err(Error::new_resolving_message(
                importer,
                specifier,
                "only local ESM imports are supported by the embedded workflow host",
            ));
        };
        let resolved = path.canonicalize().map_err(|error| {
            Error::new_resolving_message(importer, specifier, error.to_string())
        })?;
        if attributes.is_some() || !resolved.starts_with(&self.0) {
            return Err(Error::new_resolving(importer, specifier));
        }
        resolved
            .into_os_string()
            .into_string()
            .map_err(|_| Error::new_resolving(importer, specifier))
    }
}

pub(super) struct TypeScript;

impl Loader for TypeScript {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let source = fs::read_to_string(name)
            .map_err(|error| Error::new_loading_message(name, error.to_string()))?;
        let path = Path::new(name);
        let source = match path.extension().and_then(|extension| extension.to_str()) {
            Some("ts" | "mts") => transpile(name, path, &source)?,
            Some("js" | "mjs") => source,
            _ => {
                return Err(Error::new_loading_message(
                    name,
                    "expected an ESM JavaScript or TypeScript module",
                ));
            }
        };
        Module::declare(ctx.clone(), name, source)
    }
}

fn transpile(name: &str, path: &Path, source: &str) -> rquickjs::Result<String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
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
