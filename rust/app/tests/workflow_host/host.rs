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
    CatchResultExt, Context, Ctx, Error, Exception, Function, Module, Promise, Runtime,
    function::Func,
    loader::{ImportAttributes, Loader, Resolver},
    module::Declared,
};
use rusqlite::{
    Connection, params_from_iter,
    types::{Value as SqlValue, ValueRef},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

struct LocalModules(PathBuf);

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
                "only local ESM imports are supported by the probe",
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

struct TypeScript;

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

fn sqlite(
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

fn finish(ctx: &Ctx<'_>, result: &Promise<'_>, deadline: Instant) -> rquickjs::Result<String> {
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let result = std::thread::Builder::new()
        .name("workflow-host".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| execute().map_err(|error| error.to_string()))?
        .join()
        .map_err(|_| "workflow host panicked")?;
    println!("{}", result?);
    Ok(())
}

fn execute() -> Result<String, Box<dyn std::error::Error>> {
    let [bundle, file] = std::env::args_os()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: workflow-host-probe <runtime.mjs> <definition.ts>")?;
    let bundle = PathBuf::from(bundle).canonicalize()?;
    let file = PathBuf::from(file).canonicalize()?;
    let root = file
        .parent()
        .ok_or("definition has no parent directory")?
        .to_path_buf();
    let deadline = Instant::now() + Duration::from_secs(20);
    let runtime = Runtime::new()?;
    runtime.set_memory_limit(128 * 1024 * 1024);
    runtime.set_max_stack_size(4 * 1024 * 1024);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    runtime.set_loader(LocalModules(root), TypeScript);
    let context = Context::full(&runtime)?;
    let db = std::rc::Rc::new(Connection::open_in_memory()?);
    let transaction_db = db.clone();
    let output = context.with(|ctx| {
        let run = || -> rquickjs::Result<String> {
            ctx.globals().set(
                "workflowProbeSql",
                Func::from(
                    move |ctx: Ctx<'_>, sql: String, input: String, safe: bool| {
                        sqlite(&db, &sql, &input, safe)
                            .map_err(|error| Exception::throw_message(&ctx, &error.to_string()))
                    },
                ),
            )?;
            ctx.globals().set(
                "workflowProbeInTransaction",
                Func::from(move || !transaction_db.is_autocommit()),
            )?;
            ctx.globals().set(
                "workflowProbeSha256",
                Func::from(|data: Vec<u8>| Sha256::digest(data).to_vec()),
            )?;
            ctx.globals().set(
                "workflowProbeUtf8",
                Func::from(|text: String| text.into_bytes()),
            )?;
            ctx.globals().set(
                "workflowProbeDecodeUtf8",
                Func::from(|ctx: Ctx<'_>, bytes: Vec<u8>, fatal: bool| {
                    if fatal {
                        String::from_utf8(bytes)
                            .map_err(|error| Exception::throw_type(&ctx, &error.to_string()))
                    } else {
                        Ok(String::from_utf8_lossy(&bytes).into_owned())
                    }
                }),
            )?;
            ctx.eval::<(), _>(include_str!("prelude.mjs"))?;
            ctx.globals().set(
                "workflowDefinitionPath",
                file.to_str().ok_or(Error::Unknown)?,
            )?;
            let (_, loaded) = Module::declare(
                ctx.clone(),
                bundle.to_string_lossy().as_bytes(),
                fs::read(&bundle)?,
            )?
            .eval()?;
            loaded.finish::<()>()?;
            let result: Promise = ctx.globals().get("workflowProbeResult")?;
            finish(&ctx, &result, deadline)
        };
        run().catch(&ctx).map_err(|error| error.to_string())
    })?;
    Ok(output)
}
