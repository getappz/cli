use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
};

const USAGE: &str = "Usage: t3 design <status|select <path> [--tokens <file>] [--components <file>]|clear|import <file>> [--project <id>] [--base-dir <path>] [--json]";

pub(crate) fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str() != Some("design") {
        return None;
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Some(ExitCode::SUCCESS);
    }
    Some(match run(&args[1..]) {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    })
}

fn project_at(
    db: &Connection,
    cwd: &Path,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let cwd = cwd.canonicalize()?;
    let mut stmt = db.prepare(
        "SELECT project_id,workspace_root FROM projection_projects WHERE deleted_at IS NULL",
    )?;
    let roots = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut found = None;
    for row in roots {
        let (id, path) = row?;
        if PathBuf::from(path)
            .canonicalize()
            .is_ok_and(|root| cwd.starts_with(root))
        {
            if found.is_some() {
                return Err(
                    "Multiple projects contain this directory. Supply --project <id>.".into(),
                );
            }
            found = Some(id);
        }
    }
    found.ok_or_else(|| "Supply --project <id> outside a registered project.".into())
}

fn run(args: &[OsString]) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let mut args = args
        .iter()
        .map(|arg| arg.to_str().ok_or("Invalid UTF-8 argument"));
    let action = args.next().transpose()?.ok_or(USAGE)?;
    let mut payload = json!({"action":action});
    match action {
        "select" => {
            payload["selection"] = json!({"designFile":args.next().transpose()?.ok_or(USAGE)?})
        }
        "import" => payload["sourceFile"] = args.next().transpose()?.ok_or(USAGE)?.into(),
        "status" | "clear" => (),
        _ => return Err(USAGE.into()),
    }
    let mut project = None;
    let mut base = None;
    while let Some(arg) = args.next() {
        match arg? {
            "--base-dir" => base = Some(args.next().transpose()?.ok_or(USAGE)?),
            "--project" => project = Some(args.next().transpose()?.ok_or(USAGE)?.to_owned()),
            "--tokens" if action == "select" => {
                payload["selection"]["tokensFile"] = args.next().transpose()?.ok_or(USAGE)?.into()
            }
            "--components" if action == "select" => {
                payload["selection"]["componentsFile"] =
                    args.next().transpose()?.ok_or(USAGE)?.into()
            }
            "--json" => (),
            _ => return Err(USAGE.into()),
        }
    }
    let dir = crate::policy_cli::state_directory(base);
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    payload["projectId"] = match project {
        Some(id) => id,
        None => project_at(&db, &std::env::current_dir()?)?,
    }
    .into();
    match crate::serve::ownership(&dir) {
        Ok(_owner) => Ok(crate::design::apply(&dir, &db, &payload)?),
        Err(error) if error.is::<crate::serve::StateDirOwned>() => {
            let session = crate::serve::auth::cli_session(&dir, crate::design::scopes(action))
                .map_err(|e| e.to_string())?;
            let response = crate::project_cli::post(
                &session.origin,
                &session.token,
                crate::design::PATH,
                &payload,
            )?;
            Ok(serde_json::from_reader(response.into_reader())?)
        }
        Err(error) => Err(error.to_string().into()),
    }
}
