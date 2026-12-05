use icu_collator::Collator;
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

fn help(summary: bool) -> &'static str {
    let mut args = vec![OsString::from("trace")];
    if summary {
        args.push("summary".into());
    }
    args.push("--help".into());
    crate::cli::help(&args).expect("registered trace help page")
}

#[derive(Default)]
struct Group {
    order: usize,
    durations: Vec<f64>,
    interrupted: usize,
    failed: usize,
}

#[derive(Default)]
struct Report {
    groups: HashMap<String, Group>,
    count: usize,
    skipped: usize,
    bounds: Option<(i128, i128)>,
    printed: Option<(i64, i64)>,
}

struct Span<'a> {
    name: &'a str,
    duration: f64,
    nanos: i128,
    millis: i64,
    end_float: Option<f64>,
    interrupted: bool,
    failed: bool,
}

fn decode(v: &Value) -> Option<Span<'_>> {
    let name = v.get("name")?.as_str()?;
    let duration = v.get("durationMs")?.as_f64()?;
    if !duration.is_finite() {
        return None;
    }
    let raw = v.get("endTimeUnixNano")?.as_str()?;
    let integer = raw.parse::<i128>().ok();
    let number = raw.parse::<f64>().ok()?;
    if !number.is_finite() || (number / 1e6).abs() > 8.64e15 {
        return None;
    }
    let nanos = integer.unwrap_or_else(|| js_round(number) as i128);
    let millis = integer.map_or((number / 1e6) as i64, |n| (n / 1_000_000) as i64);
    let exit = match v.get("exit") {
        None => None,
        Some(value) => Some(value.get("_tag")?.as_str()?),
    };
    let mut code = None;
    let mut message = None;
    if let Some(status) = v.get("status") {
        let status = status.as_object()?;
        if let Some(value) = status.get("code") {
            code = Some(value.as_str()?);
        }
        if let Some(value) = status.get("message") {
            message = Some(value.as_str()?);
        }
    }
    let interrupted = match v.get("attributes") {
        None => false,
        Some(attrs) => {
            attrs.as_object()?.get("effect.fiber.interrupted") == Some(&Value::Bool(true))
        }
    };
    Some(Span {
        name,
        duration,
        nanos,
        millis,
        end_float: integer.is_none().then_some(number),
        interrupted: interrupted
            || exit == Some("Interrupted")
            || (code == Some("1") && message == Some("Interrupted")),
        failed: exit == Some("Failure") || code == Some("2"),
    })
}

impl Report {
    fn line(&mut self, bytes: &[u8], cutoff: Option<i128>) {
        let text = String::from_utf8_lossy(bytes);
        if text.trim().is_empty() {
            return;
        }
        let value = serde_json::from_str::<Value>(&text).ok();
        let Some(span) = value.as_ref().and_then(decode) else {
            self.skipped += 1;
            return;
        };
        if cutoff.is_some_and(|c| span.end_float.map_or(span.nanos < c, |f| f < c as f64)) {
            return;
        }
        self.count += 1;
        let (first, last) = self.bounds.get_or_insert((span.nanos, span.nanos));
        *first = (*first).min(span.nanos);
        *last = (*last).max(span.nanos);
        let (first, last) = self.printed.get_or_insert((span.millis, span.millis));
        *first = (*first).min(span.millis);
        *last = (*last).max(span.millis);
        let order = self.groups.len();
        let group = self
            .groups
            .entry(span.name.to_owned())
            .or_insert_with(|| Group {
                order,
                ..Group::default()
            });
        group.durations.push(span.duration);
        group.interrupted += usize::from(span.interrupted);
        group.failed += usize::from(span.failed);
    }
    fn skipped_message(&self) -> String {
        if self.skipped == 1 {
            "Skipped 1 line that is not a span.".into()
        } else {
            format!("Skipped {} lines that are not spans.", self.skipped)
        }
    }
    fn print(&mut self, path: &Path, limit: usize, window: bool) {
        let Some((first, last)) = self.bounds else {
            let when = if window { " in that window" } else { "" };
            let note = if self.skipped > 0 {
                format!(" {}", self.skipped_message())
            } else {
                String::new()
            };
            println!(
                "No spans found in {} or its rotated files{when}.{note}",
                path.display()
            );
            return;
        };
        let minutes = (last - first) as f64 / 60_000_000_000.;
        let rounded = fixed_one(minutes);
        let (start, end) = self.printed.unwrap();
        println!(
            "{} span{} ended from {} to {} ({} min).",
            self.count,
            plural(self.count),
            iso(start),
            iso(end),
            rounded.strip_suffix(".0").unwrap_or(&rounded)
        );
        if self.skipped > 0 {
            println!("{}", self.skipped_message());
        }
        println!();
        let collator = Collator::try_new(Default::default(), Default::default())
            .expect("bundled collation data");
        let mut groups: Vec<_> = self.groups.iter_mut().collect();
        groups.sort_by(|a, b| {
            b.1.durations
                .len()
                .cmp(&a.1.durations.len())
                .then_with(|| collator.compare(a.0, b.0))
                .then_with(|| a.1.order.cmp(&b.1.order))
        });
        let hidden = groups.len().saturating_sub(limit);
        let mut rows = vec![
            [
                "span",
                "count",
                "/min",
                "p50",
                "p90",
                "max",
                "interrupted",
                "failed",
            ]
            .map(str::to_owned),
        ];
        for (name, g) in groups.into_iter().take(limit) {
            g.durations.sort_unstable_by(f64::total_cmp);
            let n = g.durations.len();
            let rate = n as f64 / minutes;
            let rate = if minutes == 0. {
                "-".into()
            } else if rate < 0.1 {
                "<0.1".into()
            } else {
                fixed_one(rate)
            };
            rows.push([
                name.clone(),
                n.to_string(),
                rate,
                ms(g.durations[n.div_ceil(2) - 1]),
                ms(g.durations[(9 * n).div_ceil(10) - 1]),
                ms(g.durations[n - 1]),
                g.interrupted.to_string(),
                g.failed.to_string(),
            ]);
        }
        let widths: [usize; 8] = std::array::from_fn(|i| {
            rows.iter()
                .map(|row| row[i].encode_utf16().count())
                .max()
                .unwrap()
        });
        for row in rows {
            let cells: Vec<_> = row
                .into_iter()
                .enumerate()
                .map(|(i, cell)| {
                    let pad = " ".repeat(widths[i] - cell.encode_utf16().count());
                    if i == 0 { cell + &pad } else { pad + &cell }
                })
                .collect();
            println!("{}", cells.join("  "));
        }
        if hidden > 0 {
            println!(
                "\n{hidden} more span name{}. Use --limit to show more.",
                plural(hidden)
            );
        }
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}
fn fixed_one(x: f64) -> String {
    // At exactly .25 Rust rounds ties to even while Number.toFixed(1) rounds upward.
    if x.fract() == 0.25 {
        format!("{:.0}.3", x.floor())
    } else {
        format!("{x:.1}")
    }
}
fn js_round(x: f64) -> f64 {
    let lo = x.floor();
    if x - lo >= 0.5 { lo + 1. } else { lo }
}
fn ms(x: f64) -> String {
    let rounded = js_round(x);
    if rounded < 1000. {
        format!("{}ms", if rounded == 0. { 0. } else { rounded })
    } else {
        format!("{}s", js_round(x / 100.) / 10.)
    }
}

// Gregorian conversion across the entire ECMAScript Date range, including expanded years.
fn iso(ms: i64) -> String {
    let z = ms.div_euclid(86_400_000) + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{year:+07}")
    };
    let time = ms.rem_euclid(86_400_000);
    format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        time / 3_600_000,
        time / 60_000 % 60,
        time / 1000 % 60,
        time % 1000
    )
}

fn duration(value: &str) -> Option<i128> {
    let s = value.trim();
    if s == "Infinity" {
        return Some(i128::MAX);
    }
    if s == "-Infinity" {
        return Some(i128::MIN);
    }
    let split = s.find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')?;
    let (number, tail) = s.split_at(split);
    let scale: i64 = if tail.starts_with(char::is_whitespace) {
        let n = number.strip_prefix('-').unwrap_or(number);
        if n.is_empty() || n.starts_with('.') || n.ends_with('.') {
            return None;
        }
        match tail
            .trim_start()
            .strip_suffix('s')
            .unwrap_or(tail.trim_start())
        {
            "nano" => 1,
            "micro" => 1000,
            "milli" => 1_000_000,
            "second" => 1_000_000_000,
            "minute" => 60_000_000_000,
            "hour" => 3_600_000_000_000,
            "day" => 86_400_000_000_000,
            "week" => 604_800_000_000_000,
            _ => return None,
        }
    } else {
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        match tail.to_ascii_lowercase().as_str() {
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            "d" => 86_400_000_000_000,
            "w" => 604_800_000_000_000,
            _ => return None,
        }
    };
    Some((number.parse::<f64>().ok()? * scale as f64).round() as i128)
}

fn trace_path(base: Option<OsString>) -> PathBuf {
    if let Some(path) = std::env::var_os("T3CODE_TRACE_FILE") {
        return path.into();
    }
    let home = std::env::home_dir().unwrap_or_default();
    let base = base.or_else(|| std::env::var_os("T3CODE_HOME"));
    let base = match base.as_deref().and_then(OsStr::to_str).map(str::trim) {
        None | Some("") => home.join(".t3"),
        Some("~") => home,
        Some(s) if s.starts_with("~/") || s.starts_with("~\\") => home.join(&s[2..]),
        Some(s) => PathBuf::from(s),
    };
    let absolute = std::path::absolute(&base).unwrap_or(base);
    let mut normalized = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
        .join("userdata")
        .join("logs")
        .join("server.trace.ndjson")
}

fn read_file(path: &Path, report: &mut Report, cutoff: Option<i128>) -> io::Result<bool> {
    let f = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    let mut reader = BufReader::new(f);
    let mut line = Vec::new();
    let mut first = true;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        report.line(
            if first {
                line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
            } else {
                &line
            },
            cutoff,
        );
        first = false;
    }
    Ok(true)
}

struct Flags {
    base: Option<OsString>,
    limit: usize,
    since: Option<i128>,
}

fn flags(args: &[OsString]) -> Result<Flags, String> {
    let mut flags = Flags {
        base: None,
        limit: 25,
        since: None,
    };
    let mut seen = HashMap::new();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let raw = flag.to_string_lossy();
        let (key, inline) = raw
            .split_once('=')
            .map_or((raw.as_ref(), None), |(k, v)| (k, Some(v)));
        let kind = match key {
            "--base-dir" | "--since" => "string",
            "--limit" => "integer",
            _ if key.starts_with('-') => {
                return Err(format!(
                    "Unrecognized flag: {key} in command t3 trace summary"
                ));
            }
            _ => return Err(format!("Unexpected positional argument: {raw:?}")),
        };
        let value = inline
            .map(OsString::from)
            .or_else(|| iter.next().cloned())
            .ok_or_else(|| format!("Missing value for flag {key}. Expected: {kind}"))?;
        let text = value.to_string_lossy();
        let count = seen.entry(key.to_owned()).or_insert(0usize);
        *count += 1;
        let error = |reason: &str| format!("Invalid value for flag {key}: {text:?}. {reason}");
        match key {
            "--since" => flags.since = Some(duration(&text).ok_or_else(||error("Expected: Schema validation failed: Invalid duration. Use values like 5m, 1h, 30d, or 15 minutes."))?),
            "--limit" => {
                let n = text.parse::<f64>().ok().filter(|n| n.is_finite()).ok_or_else(||error("Expected a string representing a finite number"))?;
                if n.fract()!=0. || n.abs()>9_007_199_254_740_991. {return Err(error("Expected an integer"));}
                if n<1. {return Err(error("Expected: Schema validation failed: Expected a value greater than or equal to 1"));}
                flags.limit=n as usize;
            }
            _ => flags.base = Some(value),
        }
    }
    for key in ["--base-dir", "--since", "--limit"] {
        if let Some(n) = seen.get(key).filter(|&&n| n > 1) {
            return Err(format!(
                "Invalid value for flag {key}: \"{n} occurrences\". Expected: at most 1 value"
            ));
        }
    }
    Ok(flags)
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "trace" {
        return None;
    }
    let args = &args[1..];
    let summary = args.first().is_some_and(|arg| arg == "summary");
    if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{}", help(summary));
        return Some(ExitCode::SUCCESS);
    }
    let fail = |message: String| {
        print!("{}", help(summary));
        if help(summary).starts_with('\x1b') {
            eprintln!("\n\x1b[1m\x1b[31mERROR\x1b[0m\n  {message}\x1b[0m");
        } else {
            eprintln!("\nERROR\n  {message}");
        }
        Some(ExitCode::FAILURE)
    };
    if !summary {
        return fail(format!(
            "Unknown subcommand {:?} for \"t3 trace\"",
            args[0].to_string_lossy()
        ));
    }
    let flags = match flags(&args[1..]) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let path = trace_path(flags.base);
    let max = match std::env::var("T3CODE_TRACE_MAX_FILES") {
        Ok(s) => match s.parse::<i64>() {
            Ok(n) => n.max(0),
            Err(_) => {
                eprintln!("Invalid integer for T3CODE_TRACE_MAX_FILES: {s}");
                return Some(ExitCode::FAILURE);
            }
        },
        Err(_) => 10,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i128
        * 1_000_000;
    let cutoff = flags.since.map(|n| now.saturating_sub(n));
    let mut report = Report::default();
    let mut read_any = false;
    let mut errors = Vec::new();
    for i in (0..=max).rev() {
        let mut filename = path.clone().into_os_string();
        if i != 0 {
            filename.push(format!(".{i}"));
        }
        let file = Path::new(&filename);
        match read_file(file, &mut report, cutoff) {
            Ok(read) => read_any |= read,
            Err(_) => errors.push(format!(
                "Failed to read local trace file '{}'.",
                file.display()
            )),
        }
    }
    if !read_any
        && report.count == 0
        && let Some(error) = errors.first()
    {
        eprintln!("{error}");
        return Some(ExitCode::FAILURE);
    }
    for error in errors {
        eprintln!("{error}");
    }
    report.print(&path, flags.limit, flags.since.is_some());
    Some(ExitCode::SUCCESS)
}
