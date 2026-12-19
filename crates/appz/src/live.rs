//! Show a listing at once from its saved copy, then replace it with the live
//! one. The live request is always made: a teammate may have changed anything.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use appz_deploy::saved;

use crate::ui;

static OFFLINE: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_offline() {
    OFFLINE.store(true, Ordering::Relaxed);
    saved::set_offline();
}

pub(crate) fn offline() -> bool {
    OFFLINE.load(Ordering::Relaxed)
}

fn saved_ago(at: SystemTime) -> String {
    let ms = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    ui::fmt::ago(ms as i64)
}

/// `get` the data for `what`, or exit with its error.
///
/// On a terminal, `show` first renders the saved copy under a line that says
/// so, and that is erased when the live answer arrives. Pipes and `--json`
/// only ever get the live answer, unless `--offline` asked for the copy.
pub(crate) fn fetch<T>(
    what: &str,
    json: bool,
    get: impl Fn() -> Result<T, String>,
    show: impl Fn(&T),
) -> (T, ui::Fetch) {
    if offline() {
        let Some((data, at)) = saved::replay(&get) else {
            ui::error(&format!(
                "no saved copy of {what} on this machine: run this once without --offline (the API does not let every reply be saved)"
            ));
        };
        ui::warning(&format!(
            "Offline: {what} as saved {}, may have changed since",
            saved_ago(at)
        ));
        return (data, ui::fetching(what));
    }

    let mut shown = None;
    // An explicit team may be a slug, which needs the network to resolve.
    if !json && ui::can_redraw() && !appz_deploy::team::is_explicit() {
        // Captured too: reading the vault can warn, and the live pass repeats it.
        let (copy, _) = ui::capture(|| saved::replay(&get));
        if let Some((data, at)) = copy.filter(|(_, at)| !saved::predates_change(*at)) {
            let ((), body) = ui::capture(|| show(&data));
            let ago = saved_ago(at);
            let head = ui::render_hint(&format!("Saved {ago}, checking for changes…"));
            shown = ui::Draft::print(&format!("{head}\n{body}")).map(|d| (d, ago));
        }
    }
    let progress = match shown {
        Some(_) => ui::fetching_quietly(),
        None => ui::fetching(what),
    };
    match get() {
        Ok(data) => {
            if let Some((draft, _)) = shown {
                draft.erase();
            }
            (data, progress)
        }
        Err(e) => {
            match shown {
                Some((_, ago)) if saved::unreachable() => ui::warning(&format!(
                    "Could not check for changes: showing {what} saved {ago}"
                )),
                Some((draft, _)) => draft.erase(),
                None => {}
            }
            drop(progress);
            ui::error(&e)
        }
    }
}
