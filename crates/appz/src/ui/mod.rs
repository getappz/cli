//! Output design system. Every human-readable line goes through here.
//!
//! Data (tables, key/value blocks, URLs, IDs) goes to **stdout**; chrome
//! (progress, status, warnings, errors, hints) goes to **stderr**, so
//! `appz ls | grep x` sees only data. `--json` output never passes through
//! this module.

use std::cell::RefCell;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub(crate) mod fmt;
pub(crate) mod link;
pub(crate) mod table;
pub(crate) mod theme;

pub(crate) use table::{Table, print_kv};

use theme::err;

static JSON_MODE: AtomicBool = AtomicBool::new(false);
/// A live `> Fetching …` line is on stderr without its newline; the next
/// ui line ends it first.
static LIVE_PENDING: AtomicBool = AtomicBool::new(false);
/// Set once a fetch line (`> 0 webhooks found [T]`) has reported the count,
/// so the empty state doesn't repeat it.
static FETCH_REPORTED: AtomicBool = AtomicBool::new(false);
/// The first heading of a view skips its leading blank line.
static HEADING_SHOWN: AtomicBool = AtomicBool::new(false);

fn no_color_env() -> bool {
    std::env::var_os("NO_COLOR").is_some() || std::env::var("TERM").as_deref() == Ok("dumb")
}

thread_local! {
    /// Set inside [`capture`]: where this thread's output goes instead.
    static CAPTURED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Append to the running [`capture`], if there is one.
fn captured(s: &str) -> bool {
    CAPTURED.with_borrow_mut(|c| c.as_mut().map(|c| c.push_str(s)).is_some())
}

/// Run `f` and return what it would have printed through this module's tables,
/// hints and messages (both streams, in order) instead of printing it.
pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, String) {
    CAPTURED.set(Some(String::new()));
    let out = f();
    (out, CAPTURED.take().unwrap_or_default())
}

/// Both streams are this terminal, so printed lines can be taken back.
pub(crate) fn can_redraw() -> bool {
    is_stdout_tty() && is_stderr_tty()
}

/// Text on the terminal that will be erased when its replacement is ready.
pub(crate) struct Draft {
    rows: usize,
    size: (u16, u16),
}

impl Draft {
    /// Print `text`, unless it is too tall to be erased again.
    pub(crate) fn print(text: &str) -> Option<Draft> {
        let size = console::Term::stdout().size_checked()?;
        let rows = rows_on_screen(text, size.1 as usize);
        (rows < size.0 as usize).then(|| {
            print!("{text}");
            let _ = std::io::stdout().flush();
            Draft { rows, size }
        })
    }

    /// Put the cursor back where the draft began and clear from there. After a
    /// resize the rows have reflowed, so the draft (which says it is a saved
    /// copy) stays and the replacement goes below it.
    pub(crate) fn erase(self) {
        let term = console::Term::stdout();
        if term.size_checked() == Some(self.size) {
            let _ = term.move_cursor_up(self.rows);
            let _ = term.clear_to_end_of_screen();
        }
    }
}

/// Terminal rows `text` takes when wrapped at `cols`.
fn rows_on_screen(text: &str, cols: usize) -> usize {
    text.lines()
        .map(|l| link::width(l).div_ceil(cols.max(1)).max(1))
        .sum()
}

fn eline(s: &str) {
    if captured(&format!("{s}\n")) {
        return;
    }
    end_live_line();
    eprintln!("{s}");
}

fn end_live_line() {
    if LIVE_PENDING.swap(false, Ordering::Relaxed) {
        eprintln!();
    }
}

/// Apply `NO_COLOR` / `TERM=dumb` to both streams (console ignores them) and
/// remember `--json`, which silences progress chrome. Call once at startup.
pub(crate) fn init(json: bool) {
    JSON_MODE.store(json, Ordering::Relaxed);
    if no_color_env() {
        console::set_colors_enabled(false);
        console::set_colors_enabled_stderr(false);
    }
}

pub(crate) fn is_stdout_tty() -> bool {
    !no_color_env() && std::io::stdout().is_terminal()
}

fn is_stderr_tty() -> bool {
    !no_color_env() && std::io::stderr().is_terminal()
}

pub(crate) fn is_interactive_tty() -> bool {
    is_stdout_tty() && std::io::stdin().is_terminal()
}

pub(crate) fn is_tty() -> bool {
    is_interactive_tty()
}

// ── Frame (multi-step interactive flows only) ───────────────────

pub(crate) fn intro(msg: &str) {
    if is_stdout_tty() {
        let _ = cliclack::intro(msg);
    } else {
        eline(&format!("> {msg}"));
    }
}

pub(crate) fn outro(msg: &str) {
    if is_stdout_tty() {
        let _ = cliclack::outro(msg);
    } else {
        eline(&format!("✓ {msg}"));
    }
}

/// Body text inside an interactive frame (TTY); plain indented stdout otherwise.
pub(crate) fn info(msg: &str) {
    if is_stdout_tty() {
        let _ = cliclack::log::info(msg);
    } else {
        for line in msg.lines() {
            println!("    {line}");
        }
    }
}

pub(crate) fn step(msg: &str) {
    if is_stdout_tty() {
        let _ = cliclack::log::step(msg);
    } else {
        eline(&format!("  • {msg}"));
    }
}

pub(crate) fn with_spinner<T>(start: &str, done: &str, f: impl FnOnce() -> T) -> T {
    if !is_stdout_tty() {
        let r = f();
        eline(&format!("> {done}"));
        return r;
    }
    let sp = cliclack::spinner();
    sp.start(start);
    let r = f();
    sp.stop(done);
    r
}

/// Section title for detail views (stdout): bold title, separated from the
/// previous section by a blank line.
pub(crate) fn heading(title: &str) {
    if HEADING_SHOWN.swap(true, Ordering::Relaxed) {
        println!();
    }
    println!("{}", theme::out::bold(title));
}

// ── Messages (stderr) ───────────────────────────────────────────

pub(crate) fn render_error(msg: &str) -> String {
    format!("{} {msg}", err::red(&err::bold("Error:")))
}

pub(crate) fn render_hint(msg: &str) -> String {
    err::dim(&format!("> {msg}"))
}

pub(crate) fn render_warning(msg: &str) -> String {
    format!("{} {msg}", err::yellow("!"))
}

pub(crate) fn render_success(msg: &str) -> String {
    format!("{} {msg}", err::green("✓"))
}

pub(crate) fn error(msg: &str) -> ! {
    eline(&render_error(msg));
    std::process::exit(1);
}

pub(crate) fn warning(msg: &str) {
    eline(&render_warning(msg));
}

pub(crate) fn success(msg: &str) {
    eline(&render_success(msg));
}

pub(crate) fn hint(msg: &str) {
    eline(&render_hint(msg));
}

/// `> No {what} found.` (unless a fetch line already reported the count)
/// plus an optional next-step hint.
pub(crate) fn empty(what: &str, next: Option<&str>) {
    if !FETCH_REPORTED.load(Ordering::Relaxed) {
        eline(&format!("> No {what} found."));
    }
    if let Some(n) = next {
        hint(n);
    }
}

/// A timed fetch: `> Fetching {what}…` while running (stderr TTY, not
/// `--json`), then `> {summary} [312ms]`.
///
/// The live line is written without a newline and replaced in place with
/// a carriage return + clear-line, never by moving the cursor up: provider CLIs, prompts
/// and cliclack can write to the terminal meanwhile without going through
/// `eline`, and erasing "the last line" would then erase their output.
pub(crate) struct Fetch {
    started: Instant,
}

pub(crate) fn fetching(what: &str) -> Fetch {
    if is_stderr_tty() && !JSON_MODE.load(Ordering::Relaxed) {
        end_live_line();
        eprint!("{}", err::dim(&format!("> Fetching {what}…")));
        LIVE_PENDING.store(true, Ordering::Relaxed);
    }
    Fetch {
        started: Instant::now(),
    }
}

/// Time a fetch without a live line, while a [`Draft`] is on screen.
pub(crate) fn fetching_quietly() -> Fetch {
    Fetch {
        started: Instant::now(),
    }
}

impl Drop for Fetch {
    fn drop(&mut self) {
        end_live_line();
    }
}

impl Fetch {
    /// Pass a summary that states the count (`20 projects found`): the empty
    /// state then skips its own `No … found.` line.
    pub(crate) fn done(self, summary: &str) {
        // Clears the live line if it is still unfinished, or else the empty
        // line the cursor sits on after someone else's output: never theirs.
        if LIVE_PENDING.swap(false, Ordering::Relaxed) {
            let _ = console::Term::stderr().clear_line();
        }
        let took = fmt::duration_ms(self.started.elapsed().as_millis() as u64);
        eline(&format!("> {summary} {}", err::dim(&format!("[{took}]"))));
        FETCH_REPORTED.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_render_plain_without_color() {
        console::set_colors_enabled_stderr(false);
        assert_eq!(render_error("boom"), "Error: boom");
        assert_eq!(render_hint("run x"), "> run x");
        assert_eq!(render_warning("careful"), "! careful");
        assert_eq!(render_success("done"), "✓ done");
    }

    #[test]
    fn capture_takes_tables_and_messages_in_order() {
        console::set_colors_enabled(false);
        console::set_colors_enabled_stderr(false);
        let (n, text) = capture(|| {
            let mut t = Table::new(&["A"]);
            t.row(vec!["x".into()]);
            t.print();
            hint("next");
            7
        });
        assert_eq!((n, text.as_str()), (7, "  A\n  x\n> next\n"));
        assert!(!captured("after"), "ends with the closure");
    }

    #[test]
    fn wrapped_lines_count_as_several_rows() {
        assert_eq!(rows_on_screen("abcde\n\nabcdefghijk\n", 5), 1 + 1 + 3);
        assert_eq!(rows_on_screen("\x1b[2mabcde\x1b[0m\n", 5), 1, "colors");
    }
}
