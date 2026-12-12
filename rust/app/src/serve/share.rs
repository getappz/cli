//! `serve --share`: a Cloudflare quick tunnel to this server and a pairing link for it.

use super::{Result, auth};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, BufReader};

/// Holds the tunnel's address while it is up, so `pair` can link further devices through it.
const URL_FILE: &str = "share-url";
/// Locked by the process whose tunnel is up, so a leftover address is never mistaken for one.
const LOCK_FILE: &str = "share.lock";

/// The sharing lock, or `None` while another process holds it.
fn claim(dir: &Path) -> Result<Option<fs::File>> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// The address of the tunnel that is up, if any.
pub(super) fn url(dir: &Path) -> Option<String> {
    match claim(dir) {
        Ok(None) => fs::read_to_string(dir.join(URL_FILE)).ok(),
        _ => None,
    }
}

/// The link that opens the hosted web app already pointed at `tunnel`.
pub(super) fn hosted_link(tunnel: &str, code: &str) -> Result<String> {
    let base = crate::connect_cli::configured_value(
        "T3CODE_HOSTED_APP_URL",
        option_env!("T3CODE_HOSTED_APP_URL"),
    )
    .unwrap_or_else(|| "https://code.appz.dev".into());
    let mut link = url::Url::parse(&base)?.join("pair")?;
    link.query_pairs_mut().append_pair("host", tunnel);
    link.set_fragment(Some(&format!("token={code}")));
    Ok(link.into())
}

/// The quick tunnel address in a line of `cloudflared` output. `api.` is where it asks for one.
fn tunnel_address(line: &str) -> Option<&str> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let end = rest[8..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '.')))
        .map_or(rest.len(), |end| end + 8);
    let address = &rest[..end];
    (address.ends_with(".trycloudflare.com") && address != "https://api.trycloudflare.com")
        .then_some(address)
}

/// `serve --share` while a server, such as the desktop app's, already owns this computer's data.
pub(super) async fn running(dir: PathBuf) -> Result<()> {
    // Refuses a server that does not pair devices.
    let origin = auth::local_origin(&dir)?;
    println!("A server is already running at {origin}; sharing that one.");
    let gone = async {
        let mut misses = 0;
        // One slow answer is not a stopped server.
        while misses < 3 {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let (dir, origin) = (dir.clone(), origin.clone());
            let alive = tokio::task::spawn_blocking(move || {
                auth::local_origin(&dir).is_ok_and(|now| now == origin)
            });
            misses = if alive.await.unwrap_or(false) {
                0
            } else {
                misses + 1
            };
        }
    };
    tokio::select! {
        result = run(dir.clone(), origin.clone()) => result,
        () = gone => {
            println!("The server stopped, so sharing has ended.");
            Ok(())
        }
    }
}

/// Shares the server at `target` until `cloudflared` exits; dropping the future stops it.
/// When a tunnel is already up, prints another link to it instead.
pub(super) async fn run(dir: PathBuf, target: String) -> Result<()> {
    let Some(_lock) = claim(&dir)? else {
        let address = fs::read_to_string(dir.join(URL_FILE))
            .map_err(|_| "Another process is still opening the tunnel; try again shortly")?;
        return auth::print_share_link(&dir, &address);
    };
    let _ = fs::remove_file(dir.join(URL_FILE));
    println!("Opening a tunnel to share this computer...");
    let state = dir.clone();
    let cloudflared =
        tokio::task::spawn_blocking(move || crate::connect_cli::cloudflared(&state)).await??;
    // No new console: closing the terminal or pressing Ctrl+C reaches cloudflared too.
    let mut child = tokio::process::Command::new(cloudflared)
        .args(["tunnel", "--no-autoupdate", "--url", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut output = BufReader::new(child.stderr.take().ok_or("No cloudflared output")?).lines();
    let (mut address, mut shared, mut problem) = (None, false, String::new());
    while let Some(line) = output.next_line().await? {
        if address.is_none() {
            address = tunnel_address(&line).map(str::to_owned);
        }
        if line.contains(" ERR ") {
            problem.clone_from(&line);
        }
        // The address answers only once a connection to Cloudflare is registered.
        if !shared
            && let Some(address) = &address
            && line.contains("Registered tunnel connection")
        {
            fs::write(dir.join(URL_FILE), address)?;
            auth::print_share_link(&dir, address)?;
            shared = true;
        }
    }
    Err(format!("cloudflared exited with {}. {problem}", child.wait().await?).into())
}
