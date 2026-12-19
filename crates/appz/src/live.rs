//! Show a listing at once from its saved copy, then replace it with the live
//! one. The live request is always made: a teammate may have changed anything.

use std::time::{SystemTime, UNIX_EPOCH};

use appz_deploy::saved;

use crate::ui;

fn saved_ago(at: SystemTime) -> String {
    let ms = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    ui::fmt::ago(ms as i64)
}

/// `get` the data for `what`, or exit with its error.
///
/// On a terminal, `show` first renders the saved copy under a line that says
/// so, and that is erased when the live answer arrives. If the API cannot be
/// reached, the copy stays, with a warning. Pipes and `--json` only ever get
/// the live answer.
pub(crate) fn fetch<T>(
    what: &str,
    json: bool,
    get: impl Fn() -> Result<T, String>,
    show: impl Fn(&T),
) -> (T, ui::Fetch) {
    // An explicit team may be a slug, which needs the network to resolve.
    let copy = (!json && ui::can_redraw() && !appz_deploy::team::is_explicit())
        // Captured too: reading the vault can warn, and the live pass repeats it.
        .then(|| ui::capture(|| saved::replay(&get)).0)
        .flatten()
        .map(|(data, at)| (ui::capture(|| show(&data)).1, at));
    let draft = copy
        .as_ref()
        .filter(|(_, at)| !saved::predates_change(*at))
        .and_then(|(body, at)| {
            let head = format!("Saved {}, checking for changes…", saved_ago(*at));
            ui::Draft::print(&format!("{}\n{body}", ui::render_hint(&head)))
        });
    // Anything printed below the draft would move the rows it has to erase.
    let (progress, (answer, messages)) = if draft.is_some() {
        (ui::fetching_quietly(), ui::capture(&get))
    } else {
        (ui::fetching(what), (get(), String::new()))
    };
    let e = match answer {
        Ok(data) => {
            if let Some(d) = draft {
                d.erase();
            }
            eprint!("{messages}");
            return (data, progress);
        }
        Err(e) => e,
    };
    drop(progress);
    match (copy, draft) {
        (Some((body, at)), draft) if saved::unreachable() => {
            if draft.is_none() {
                print!("{body}");
            }
            ui::warning(&format!(
                "Could not check for changes: showing {what} saved {}",
                saved_ago(at)
            ));
        }
        (_, Some(d)) => d.erase(),
        _ => {}
    }
    eprint!("{messages}");
    ui::error(&e)
}
