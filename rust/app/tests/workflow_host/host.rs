#[path = "../../src/workflow_host/bridge.rs"]
mod bridge;

use bridge::{LocalModules, TypeScript, finish, install_commonjs, sqlite};
use rquickjs::{
    CatchResultExt, Context, Ctx, Error, Exception, Module, Promise, Runtime, function::Func,
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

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
    runtime.set_loader(LocalModules(root), TypeScript(vec![file.clone()]));
    let context = Context::full(&runtime)?;
    let db = std::rc::Rc::new(Connection::open_in_memory()?);
    let transaction_db = db.clone();
    let output = context.with(|ctx| {
        let run = || -> rquickjs::Result<String> {
            ctx.globals().set(
                "workflowHostSql",
                Func::from(
                    move |ctx: Ctx<'_>, sql: String, input: String, safe: bool| {
                        sqlite(&db, &sql, &input, safe)
                            .map_err(|error| Exception::throw_message(&ctx, &error.to_string()))
                    },
                ),
            )?;
            ctx.globals().set(
                "workflowHostInTransaction",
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
            install_commonjs(&ctx)?;
            ctx.eval::<(), _>(include_str!("../../src/workflow_host/prelude.mjs"))?;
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
