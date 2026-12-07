use chrono::Local;
use serde_json::Value;
use std::{
    cell::Cell,
    env,
    io::{self, IsTerminal},
};

// The Node reference ends at 127. Rust-only migrations still run.
const NODE_HEAD: i64 = 127;

fn info(message: &str) -> String {
    format!(
        "[{}] INFO (#31): {message}",
        Local::now().format("%H:%M:%S%.3f")
    )
}

fn quote(value: &str, color: bool) -> String {
    if color {
        format!("\x1b[32m'{value}'\x1b[39m")
    } else {
        format!("'{value}'")
    }
}

fn color_enabled() -> bool {
    if let Some(force) = env::var_os("FORCE_COLOR") {
        return matches!(force.to_str(), Some("" | "true" | "1" | "2" | "3"));
    }
    io::stdout().is_terminal()
        && env::var("TERM").as_deref() != Ok("dumb")
        && ["NO_COLOR", "NODE_DISABLE_COLORS"]
            .iter()
            .all(|name| env::var_os(name).is_none_or(|value| value.is_empty()))
}

fn finished(migrations: &[String], color: bool) {
    let heading = info("Migrations ran successfully");
    let visible = migrations.len().min(100);
    let inline_len = migrations.iter().map(|name| name.len() + 2).sum::<usize>()
        + 2 * migrations.len().saturating_sub(1);
    let items = migrations[..visible]
        .iter()
        .map(|name| quote(name, color))
        .collect::<Vec<_>>();
    if inline_len + "{ migrations: [  ] }".len() <= 80 {
        println!("{heading} {{ migrations: [ {} ] }}", items.join(", "));
    } else if inline_len + "  [  ]".len() <= 80 {
        println!("{heading} {{\n  migrations: [ {} ]\n}}", items.join(", "));
    } else {
        println!("{heading} {{\n  migrations: [");
        let remaining = migrations.len() - visible;
        for (index, item) in items.iter().enumerate() {
            let trailing = if index + 1 < visible || remaining > 0 {
                ","
            } else {
                ""
            };
            println!("    {item}{trailing}");
        }
        if remaining > 0 {
            println!(
                "    ... {remaining} more {}",
                if remaining == 1 { "item" } else { "items" }
            );
        }
        println!("  ]\n}}");
    }
}

pub(super) fn reporter() -> impl Fn(Value) -> io::Result<()> {
    let level = env::var("T3CODE_LOG_LEVEL").unwrap_or_else(|_| "info".into());
    let enabled = matches!(
        level.to_ascii_lowercase().as_str(),
        "all" | "trace" | "debug" | "info"
    );
    let started = Cell::new(false);
    let color = color_enabled();
    let start = move || {
        if !started.replace(true) {
            println!("{}", info("Running database migrations"));
        }
    };
    move |event| {
        if !enabled {
            return Ok(());
        }
        match event["type"].as_str() {
            Some("progress") => {
                let Some(id) = event["id"].as_i64().filter(|id| *id <= NODE_HEAD) else {
                    return Ok(());
                };
                start();
                if event["log"] == true {
                    let current = event["current"].as_i64().unwrap_or_default();
                    // Upstream migration IDs are consecutive through the recorded head.
                    let total = current + NODE_HEAD - id;
                    let position = format!("{current} of {total}");
                    let migration = format!("{id}_{}", event["name"].as_str().unwrap_or_default());
                    let heading = info(&format!("Upgrading database ({position})"));
                    let annotations = (quote(&migration, color), quote(&position, color));
                    if migration.len() + position.len() + "{ migration: '', progress: '' }".len()
                        <= 80
                    {
                        println!(
                            "{heading} {{ migration: {}, progress: {} }}",
                            annotations.0, annotations.1
                        );
                    } else {
                        println!(
                            "{heading} {{\n  migration: {},\n  progress: {}\n}}",
                            annotations.0, annotations.1
                        );
                    }
                }
            }
            Some("complete") => {
                let migrations: Vec<_> = event["executed"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| {
                        let id = entry[0].as_i64()?;
                        let name = entry[1].as_str()?;
                        (id <= NODE_HEAD).then(|| format!("{id}_{name}"))
                    })
                    .collect();
                if !migrations.is_empty() {
                    start();
                    finished(&migrations, color);
                }
            }
            _ => {}
        }
        Ok(())
    }
}
