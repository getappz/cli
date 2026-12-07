use std::ffi::OsString;
use std::io::IsTerminal;
use std::process::ExitCode;

use std::{collections::BTreeMap, sync::LazyLock};

static PAGES: LazyLock<BTreeMap<String, [String; 2]>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../data/help.json")).expect("CLI help catalog")
});

pub fn known_command(path: &str) -> bool {
    PAGES.contains_key(path)
}

fn use_color() -> bool {
    let env = |name| std::env::var(name).unwrap_or_default();
    let force = env("FORCE_COLOR");
    env("TERM") != "dumb"
        && env("NO_COLOR").is_empty()
        && (std::io::stdout().is_terminal()
            || (!force.is_empty() && force != "0" && !force.eq_ignore_ascii_case("false")))
}

pub fn invalid_serve_flag(args: &[OsString]) -> Option<ExitCode> {
    let (command, flags) = args.split_first()?;
    if command != "serve" {
        return None;
    }
    let (name, value) = match flags {
        [option] => {
            let option = option.to_str()?;
            option
                .split_once('=')
                .map_or((option, None), |(name, value)| (name, Some(value)))
        }
        [option, value] => {
            let value = value.to_str()?;
            // Other flag-shaped tokens have their own parser diagnostics.
            if value.starts_with('-') && !value.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            (option.to_str()?, Some(value))
        }
        _ => return None,
    };
    if name == "--mode" {
        let value =
            value.filter(|value| !value.is_empty() && !value.chars().any(char::is_control))?;
        if matches!(value, "web" | "desktop") {
            return None;
        }
        return Some(emit_usage_error(
            "serve",
            &format!(
                "Invalid value for flag --mode: \"{value}\". Expected: \"web\" | \"desktop\""
            ),
        ));
    }
    if name != "--port" {
        return None;
    }
    let finite = "Expected a string representing a finite number";
    let message = match value {
        None => "Missing value for flag --port. Expected: integer".to_owned(),
        Some("") => format!("Missing value for flag --port. {finite}"),
        Some(raw) => {
            if raw.chars().any(char::is_control) {
                return None;
            }
            // Effect's decimal grammar requires a digit after a decimal point.
            let number = raw.parse::<f64>().ok().filter(|_| {
                raw.bytes()
                    .all(|b| b.is_ascii_digit() || b"+-.Ee".contains(&b))
                    && raw
                        .split_once('.')
                        .is_none_or(|(_, tail)| tail.starts_with(|c: char| c.is_ascii_digit()))
            });
            let (value, expected) = match number {
                None => (raw.to_owned(), finite),
                Some(n) if n.fract() != 0.0 || n.abs() > 9_007_199_254_740_991.0 => {
                    (raw.to_owned(), "Expected an integer")
                }
                Some(n) if !(1.0..=65535.0).contains(&n) => (
                    (n as i64).to_string(),
                    "Expected: Schema validation failed: Expected a value between 1 and 65535",
                ),
                _ => return None,
            };
            format!("Invalid value for flag --port: \"{value}\". {expected}")
        }
    };
    Some(emit_usage_error("serve", &message))
}

pub(crate) fn emit_usage_error(command: &str, message: &str) -> ExitCode {
    let color = use_color();
    print!("{}", PAGES[command][usize::from(color)]);
    if color {
        eprintln!("\n\x1b[1m\x1b[31mERROR\x1b[0m\n  {message}\x1b[0m");
    } else {
        eprintln!("\nERROR\n  {message}");
    }
    ExitCode::FAILURE
}

pub fn help(args: &[OsString]) -> Option<&'static str> {
    let group = match args {
        [name] => name.to_str().filter(|s| {
            matches!(
                *s,
                "auth"
                    | "browser"
                    | "environment"
                    | "policy"
                    | "project"
                    | "service"
                    | "theme"
                    | "thread"
                    | "trace"
                    | "workflow"
            )
        }),
        [group, name] if group == "auth" => match name.to_str()? {
            "pairing" => Some("auth pairing"),
            "session" => Some("auth session"),
            "connect-device" => Some("auth connect-device"),
            _ => None,
        },
        [group, name] if group == "workflow" && name == "store" => Some("workflow store"),
        _ => None,
    };
    if let Some(group) = group {
        return Some(&PAGES[group][usize::from(use_color())]);
    }
    if args == [OsString::from("help")] {
        return Some(&PAGES[""][usize::from(use_color())]);
    }
    if !args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg.to_str(), Some("--help" | "-h" | "--help=true")))
    {
        return None;
    }
    let mut path = String::new();
    for arg in args {
        let word = arg.to_str()?;
        if word.starts_with('-') {
            break;
        }
        let next = if path.is_empty() {
            word.into()
        } else {
            format!("{path} {word}")
        };
        if !PAGES.contains_key(next.as_str()) {
            break;
        }
        path = next;
    }
    Some(&PAGES[path.as_str()][usize::from(use_color())])
}

pub fn completions(args: &[OsString]) -> Option<&'static str> {
    use std::{collections::BTreeMap, sync::LazyLock};
    static SCRIPTS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../data/completions.json"))
            .expect("CLI shell completions")
    });
    let shell = match args {
        [flag, shell] if flag == "--completions" => shell.to_str()?,
        [flag] => flag.to_str()?.strip_prefix("--completions=")?,
        _ => return None,
    };
    SCRIPTS
        .get(match shell {
            "sh" => "bash",
            "pwsh" => "powershell",
            s => s,
        })
        .map(String::as_str)
}
