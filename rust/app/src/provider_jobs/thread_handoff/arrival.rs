//! Node's `HandoffImport.applyBundle` and `HandoffGit.apply`: the checkout a moved thread works
//! in here. It touches only the checkout it creates, moves a branch only forward, and takes
//! itself back unless the import keeps it.
use super::departure::require_portable;
use super::*;
use std::io::{Read, Seek};
use std::process::Stdio;
use std::time::Instant;

pub(crate) struct Bundle<'a> {
    pub(crate) attachment: &'a str,
    pub(crate) branch: Option<&'a str>,
    pub(crate) tip: &'a str,
    pub(crate) snapshot: &'a str,
}

/// The applied checkout. Dropping it undoes the checkout and the branch change.
pub(crate) struct Arrival {
    pub(crate) worktree: String,
    pub(crate) branch: Option<String>,
    root: PathBuf,
    undo: Vec<Vec<String>>,
}

impl Arrival {
    pub(crate) fn keep(mut self) {
        self.undo.clear();
    }

    fn on_failure(&mut self, args: &[&str]) {
        self.undo
            .push(args.iter().map(|arg| (*arg).to_owned()).collect());
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        for args in self.undo.drain(..).rev() {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let _ = exec(&self.root, &args);
        }
    }
}

/// The repository can keep its hooks in the working tree, which holds what another machine sent.
const NO_HOOKS: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];

/// Git's exit status and trimmed stdout. Its own reason for a failure only goes to the log.
fn exec(cwd: &Path, args: &[&str]) -> std::result::Result<(bool, String), String> {
    let step = if args[0] == "-c" { args[2] } else { args[0] };
    let failed = || format!("git {step} failed.");
    let mut stdout = tempfile::tempfile().map_err(|_| failed())?;
    let mut stderr = tempfile::tempfile().map_err(|_| failed())?;
    let mut command = crate::provider_jobs::checkpoint::git(cwd);
    command
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(|_| failed())?)
        .stderr(stderr.try_clone().map_err(|_| failed())?);
    let mut child = provider_run::Tree::new(&mut command).map_err(|_| failed())?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| failed())? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(failed());
        }
        thread::sleep(Duration::from_millis(10));
    };
    let mut read = |file: &mut fs::File| {
        let mut bytes = Vec::new();
        file.seek(std::io::SeekFrom::Start(0))
            .and_then(|_| file.read_to_end(&mut bytes))
            .map_err(|_| failed())?;
        Ok::<_, String>(String::from_utf8_lossy(&bytes).trim().to_owned())
    };
    if !status.success() {
        eprintln!("handoff-git {step} failed: {}", read(&mut stderr)?);
    }
    Ok((status.success(), read(&mut stdout)?))
}

fn step(cwd: &Path, args: &[&str]) -> std::result::Result<String, String> {
    match exec(cwd, args)? {
        (true, out) => Ok(out),
        _ => Err(format!(
            "git {} failed.",
            if args[0] == "-c" { args[2] } else { args[0] }
        )),
    }
}

fn holds(cwd: &Path, args: &[&str]) -> std::result::Result<bool, String> {
    Ok(exec(cwd, args)?.0)
}

/// Where the checkout goes: `<worktrees>/<repository>/<branch>`, beside an earlier move's.
fn destination(parent: &Path, root: &Path, handoff: &str, branch: Option<&str>) -> PathBuf {
    let branch = branch.unwrap_or_default().replace('/', "-");
    // Stored worktree paths are trimmed, and a lone "." would name the parent itself.
    let name = match branch.trim() {
        "" | "." => format!("handoff-{handoff}"),
        name => name.to_owned(),
    };
    let parent = parent.join(root.file_name().unwrap_or_default());
    let preferred = parent.join(&name);
    if preferred.try_exists().unwrap_or(true) {
        parent.join(format!(
            "{name}-{}",
            handoff.chars().take(8).collect::<String>()
        ))
    } else {
        preferred
    }
}

/// Applies the bundle in a new worktree of `root` under `parent`, with the working tree as it
/// was. Nothing is left behind on failure.
pub(crate) fn apply(
    root: &Path,
    parent: &Path,
    handoff: &str,
    file: &Path,
    bundle: &Bundle,
) -> std::result::Result<Arrival, String> {
    let path = destination(parent, root, handoff, bundle.branch);
    let worktree = path.to_string_lossy().into_owned();
    let file = file.to_string_lossy();
    let reference = format!("refs/t3code/handoff/{handoff}/snapshot");
    let mut arrival = Arrival {
        worktree: worktree.clone(),
        branch: bundle.branch.map(str::to_owned),
        root: root.to_owned(),
        undo: Vec::new(),
    };
    // The bundle builds on commits the remote has; fetch them if missing.
    let verify = ["bundle", "verify", &file];
    if !holds(root, &verify)? {
        exec(root, &["fetch", "--quiet", "origin"])?;
        if !holds(root, &verify)? {
            return Err("This checkout lacks the commits the handoff builds on, even after fetching. Push the branch where it came from, then hand off again.".into());
        }
    }
    let refspec = format!("{reference}:{reference}");
    step(root, &["fetch", "--quiet", "--no-tags", &file, &refspec])?;
    arrival.on_failure(&["update-ref", "-d", &reference]);
    if step(root, &["rev-parse", &reference])? != bundle.snapshot {
        return Err("The bundle does not hold the snapshot it was sent with.".into());
    }
    // The snapshot is the working tree on top of the tip, and of nothing else.
    if step(root, &["rev-list", "--parents", "-n", "1", &reference])?
        != format!("{} {}", bundle.snapshot, bundle.tip)
    {
        return Err("The snapshot was not made on the commit it was sent with.".into());
    }
    require_portable(root, bundle.snapshot)?;
    // The branch here may only move forward to the tip, and only when no checkout has it.
    if let Some(branch) = bundle.branch {
        let head = format!("refs/heads/{branch}");
        let (exists, current) = exec(root, &["rev-parse", "--verify", "--quiet", &head])?;
        if exists {
            let line = format!("branch {head}");
            let checked_out = step(root, &["worktree", "list", "--porcelain"])?
                .lines()
                .any(|found| found == line);
            if current != bundle.tip {
                if checked_out {
                    return Err(format!(
                        "{branch} is checked out in another worktree here and differs. Switch that checkout off it, then hand off again."
                    ));
                }
                if !holds(root, &["merge-base", "--is-ancestor", &current, bundle.tip])? {
                    return Err(format!(
                        "{branch} here has commits the handed-off work lacks. Reconcile the branches, then hand off again."
                    ));
                }
                // Compare-and-swap: fails if the branch moved since it was read.
                step(root, &["update-ref", &head, bundle.tip, &current])?;
                arrival.on_failure(&["update-ref", &head, &current, bundle.tip]);
            }
            if checked_out {
                arrival.branch = None;
            }
        } else {
            step(root, &["update-ref", &head, bundle.tip, ""])?;
            // Only while it is still the tip: a branch moved on since keeps its commits.
            arrival.on_failure(&["update-ref", "-d", &head, bundle.tip]);
        }
    }
    // The removal is forced, so it must never meet a checkout that was already there.
    if path.try_exists().unwrap_or(true) {
        return Err("A checkout already sits where this one would go.".into());
    }
    // Registered first: a failing post-checkout hook leaves the worktree behind.
    arrival.on_failure(&["worktree", "remove", "--force", &worktree]);
    let mut add = NO_HOOKS.to_vec();
    add.extend(["worktree", "add"]);
    match arrival.branch.as_deref() {
        Some(branch) => add.extend([worktree.as_str(), branch]),
        None => add.extend(["--detach", &worktree, bundle.tip]),
    }
    step(root, &add)?;
    // The branch may have moved between the check above and the checkout.
    if step(&path, &["rev-parse", "HEAD"])? != bundle.tip {
        return Err("The branch moved while the handed-off work was being checked out.".into());
    }
    // The working tree as it was, then the index back on the tip so changes show as uncommitted.
    // A sparse checkout would otherwise leave out files outside its patterns.
    let [option, hooks] = NO_HOOKS;
    step(
        &path,
        &[
            option,
            hooks,
            "checkout",
            "--no-overlay",
            "--ignore-skip-worktree-bits",
            bundle.snapshot,
            "--",
            ".",
        ],
    )?;
    step(
        &path,
        &[option, hooks, "reset", "--quiet", bundle.tip, "--", "."],
    )?;
    exec(root, &["update-ref", "-d", &reference])?;
    Ok(arrival)
}
