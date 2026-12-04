use std::{collections::BTreeMap, ffi::OsString, path::Path, process::ExitCode};

use clap::{Arg, Command, value_parser};
use serde::Serialize;

use crate::migrations::{self, History, Migration};

const MANIFEST: &[(i64, &str)] = include!(concat!(env!("OUT_DIR"), "/migration_manifest.rs"));
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Outcome {
    Ready {
        version: &'static str,
        #[serde(rename = "launcherProtocol")]
        launcher_protocol: i64,
    },
    Blocked {
        version: &'static str,
        reason: String,
    },
}

fn incompatible(history: &[Migration]) -> Vec<String> {
    let later = history.iter().filter(|m| m.id >= 53);
    if let Some(preview) = later
        .clone()
        .find(|m| matches!(m.id, 53 | 54) && m.name == "OrchestrationV2")
    {
        let valid = later.clone().all(|m| {
            std::ptr::eq(m, preview)
                || (preview.id == 54
                    && matches!(
                        (m.id, m.name.as_str()),
                        (53, "PullRequestFilesViewed") | (55, "RemoveRedundantProjectionIndexes")
                    ))
        });
        // Startup reconciles a valid preview to the canonical 53–55 (or 53–56) sequence.
        return if valid {
            Vec::new()
        } else {
            vec!["an unexpected V2 preview history".into()]
        };
    }
    let names: BTreeMap<_, _> = later.map(|m| (m.id, m.name.as_str())).collect();
    let latest = names.last_key_value().map_or(0, |(&id, _)| id);
    MANIFEST
        .iter()
        .filter(|(id, _)| (55..=latest).contains(id))
        .filter_map(|(id, name)| {
            let actual = names.get(id).copied();
            (actual != Some(*name))
                .then(|| format!("{id}_{name} (recorded: {})", actual.unwrap_or("nothing")))
        })
        .collect()
}

fn blocked(reason: String) -> Outcome {
    Outcome::Blocked {
        version: VERSION,
        reason,
    }
}

fn check(path: &Path, protocol: i64) -> Option<Outcome> {
    if !matches!(protocol, 3 | 4) {
        return Some(blocked(format!(
            "The installed service launcher speaks protocol {protocol}, but t3@{VERSION} requires protocol 4. On the server machine, install this exact CLI: `curl -fsSL https://t3.codes/install.sh | T3CODE_VERSION={VERSION} sh`. Check that `t3 --version` prints {VERSION} and that `which -a t3` lists no older t3 (such as an npm or nvm install) first, then run `~/.local/bin/t3 service install` (the installer's default path). Updating the desktop app does not update this CLI, and `t3 service update` only repairs the service with whichever CLI runs it."
        )));
    }
    let history = match migrations::history(path) {
        History::Recorded(rows) => rows,
        History::NonstandardColumns => return None,
        History::Unreadable => {
            return Some(blocked(format!(
                "Could not read this database to confirm t3@{VERSION} supports it."
            )));
        }
    };
    let head = MANIFEST.last().unwrap().0;
    let newer: Vec<_> = history
        .iter()
        .filter(|m| m.id > head)
        .map(|m| format!("{}_{}", m.id, m.name))
        .collect();
    if !newer.is_empty() {
        return Some(blocked(format!(
            "This database has migrations that t3@{VERSION} does not know: {}. A newer build wrote them, and running t3@{VERSION} on this database is not safe. Stay on the newer release, or wait for a release that includes these migrations.",
            newer.join(", ")
        )));
    }
    let conflicts = incompatible(&history);
    if !conflicts.is_empty() {
        return Some(blocked(format!(
            "This database has incompatible migration history: {}. Start the build that wrote it, or report this migration history so an upgrade path can be added.",
            conflicts.join(", ")
        )));
    }
    Some(Outcome::Ready {
        version: VERSION,
        launcher_protocol: protocol,
    })
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "__service-preflight" {
        return None;
    }
    let flags = Command::new("__service-preflight")
        .arg(
            Arg::new("database-path")
                .long("database-path")
                .required(true)
                .value_parser(value_parser!(std::path::PathBuf)),
        )
        .arg(
            Arg::new("launcher-protocol")
                .long("launcher-protocol")
                .required(true)
                .allow_negative_numbers(true)
                .value_parser(value_parser!(i64)),
        )
        .try_get_matches_from(args)
        .ok()?;
    let protocol = *flags.get_one::<i64>("launcher-protocol")?;
    if protocol.unsigned_abs() >= 1 << 53 {
        return None;
    }
    let outcome = check(
        flags.get_one::<std::path::PathBuf>("database-path")?,
        protocol,
    )?;
    println!(
        "{}",
        serde_json::to_string(&outcome).expect("serialize service preflight")
    );
    Some(ExitCode::SUCCESS)
}
