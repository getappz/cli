use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};
use tempfile::NamedTempFile;
#[path = "install_release.rs"]
mod release;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const IMAGE_ID: &str = concat!(
    "T3CODE-STANDALONE-RUST/1/v",
    env!("CARGO_PKG_VERSION"),
    "/END"
);
const BIN: &str = if cfg!(windows) { "appz-code.exe" } else { "appz-code" };
const LAUNCHER: &str = if cfg!(windows) { "appz-code.cmd" } else { "appz-code" };
/// The web app the server reads from beside its executable.
const CLIENT: &str = "client";
fn metadata(p: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn plain(p: &Path, m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    let _ = p;
    !m.file_type().is_symlink()
}
fn check_dir(dir: &Path) -> Result<()> {
    if let Some(m) = metadata(dir)?
        && (!plain(dir, &m) || !m.is_dir())
    {
        return Err(format!("Refusing redirected runtime directory {}.", dir.display()).into());
    }
    Ok(())
}
fn regular(p: &Path) -> Result<bool> {
    let Some(m) = metadata(p)? else {
        return Ok(false);
    };
    if !plain(p, &m) || !m.is_file() {
        return Err(format!("Refusing redirected runtime file {}.", p.display()).into());
    }
    Ok(true)
}
fn checked_version(v: &str) -> Result<&str> {
    if regex::Regex::new(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(nightly|preview)\.[0-9]{8}\.[0-9]+)?$")?.is_match(v){Ok(v)}else{Err(format!("Invalid release version: {v}").into())}
}
fn real_image(path: &Path, version: &str) -> Result<bool> {
    if !regular(path)? {
        return Ok(false);
    }
    let bytes = fs::read(path)?;
    let prefix = if cfg!(windows) {
        bytes.starts_with(b"MZ")
    } else if cfg!(target_os = "macos") {
        matches!(
            bytes.get(..4),
            Some([0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] | [0xca, 0xfe, 0xba, 0xbf])
        )
    } else {
        bytes.starts_with(b"\x7fELF")
    };
    let id = format!("T3CODE-STANDALONE-RUST/1/v{version}/END");
    Ok(prefix && regex::bytes::Regex::new(&regex::escape(&id))?.is_match(&bytes))
}
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
/// cmd reads a batch file in the console's code page, so only plain ASCII survives it. A user
/// folder outside that is left out by writing the target relative to the launcher (`%~dp0`).
#[cfg(windows)]
const LAUNCHER_HEAD: &str = "@echo off\r\nsetlocal DisableDelayedExpansion\r\n";
// cmd reads a batch file line by line, and uninstall and update delete or rewrite this one while
// it runs. `(goto)` leaves the batch file first, so there is nothing left to read afterwards.
#[cfg(windows)]
const LAUNCHER_LEAVE: &str = "(goto) 2>nul & ";
#[cfg(windows)]
fn batch_path(launcher_dir: &Path, target: &Path) -> Option<String> {
    let safe = |path: &&str| path.is_ascii() && !path.contains(['%', '"', '\n', '\r']);
    if let Some(path) = target.to_str().filter(safe) {
        return Some(path.to_owned());
    }
    let shared = launcher_dir
        .components()
        .zip(target.components())
        .take_while(|(a, b)| a == b)
        .count();
    if shared == 0 {
        return None;
    }
    let mut relative = PathBuf::new();
    for _ in launcher_dir.components().skip(shared) {
        relative.push("..");
    }
    relative.extend(target.components().skip(shared));
    relative.to_str().filter(safe).map(|path| format!("%~dp0{path}"))
}
/// The executable a launcher written by `batch_path` starts.
#[cfg(windows)]
fn launcher_target(launcher_dir: &Path, written: &str) -> PathBuf {
    let Some(relative) = written.strip_prefix("%~dp0") else {
        return PathBuf::from(written);
    };
    let mut path = launcher_dir.to_owned();
    for part in Path::new(relative).components() {
        match part {
            std::path::Component::ParentDir => {
                path.pop();
            }
            part => path.push(part),
        }
    }
    path
}
struct Layout {
    base: PathBuf,
    runtime: PathBuf,
    versions: PathBuf,
    bin: PathBuf,
}
impl Layout {
    fn new(base: Option<&str>) -> Result<Self> {
        let base = std::path::absolute(
            crate::policy_cli::state_directory(base)
                .parent()
                .ok_or("Missing home")?,
        )?;
        let runtime = base.join("runtime");
        let versions = runtime.join("standalone");
        let bin = std::path::absolute(
            env::var_os("T3CODE_INSTALL_BIN_DIR")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| crate::policy_cli::home().join(".local/bin")),
        )?;
        for d in [&runtime, &versions] {
            check_dir(d)?
        }
        Ok(Self {
            base,
            runtime,
            versions,
            bin,
        })
    }
    fn lock(&self) -> Result<fs::File> {
        fs::create_dir_all(&self.runtime)?;
        let path = self.runtime.join("standalone.lock");
        regular(&path)?;
        let f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        f.try_lock()
            .map_err(|_| "Another installation operation is in progress.")?;
        Ok(f)
    }
    fn image(&self, v: &str) -> Result<PathBuf> {
        let p = self.versions.join(checked_version(v)?);
        check_dir(&self.versions)?;
        check_dir(&p)?;
        Ok(p.join(BIN))
    }
    fn target(&self, link: &Path) -> Result<Option<PathBuf>> {
        if link.file_name() != Some(LAUNCHER.as_ref()) {
            return Ok(None);
        }
        let Some(m) = metadata(link)? else {
            return Ok(None);
        };
        #[cfg(unix)]
        let target = {
            if !m.file_type().is_symlink() {
                return Ok(None);
            }
            link.parent().unwrap().join(fs::read_link(link)?)
        };
        #[cfg(windows)]
        let target = {
            if !plain(link, &m) || !m.is_file() || m.len() > 32768 {
                return Ok(None);
            }
            let text = fs::read_to_string(link).unwrap_or_default();
            // 0.1.13 wrote the program call without `LAUNCHER_LEAVE`.
            let Some(p) = text
                .strip_prefix(LAUNCHER_HEAD)
                .map(|s| s.strip_prefix(LAUNCHER_LEAVE).unwrap_or(s))
                .and_then(|s| s.strip_prefix('"')?.strip_suffix("\" %*\r\n"))
            else {
                return Ok(None);
            };
            launcher_target(link.parent().unwrap(), p)
        };
        let Some(v) = target
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
        else {
            return Ok(None);
        };
        if checked_version(v).is_err() || self.image(v)? != target || !real_image(&target, v)? {
            return Ok(None);
        }
        Ok(Some(target))
    }
    fn links(&self) -> Result<BTreeSet<PathBuf>> {
        let path = self.runtime.join("launchers");
        let mut links = BTreeSet::from([self.bin.join(LAUNCHER)]);
        if regular(&path)? {
            links.extend(
                fs::read_to_string(path)?
                    .lines()
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute() && p.file_name() == Some(LAUNCHER.as_ref())),
            )
        }
        Ok(links)
    }
    fn record(&self, link: &Path) -> Result<()> {
        let path = self.runtime.join("launchers");
        regular(&path)?;
        let text = if path.exists() {
            fs::read_to_string(&path)?
        } else {
            String::new()
        };
        let name = link.to_str().ok_or("Unsupported launcher path")?;
        if name.contains(['\n', '\r']) {
            return Err("Unsupported launcher path".into());
        }
        if !text.lines().any(|s| s == name) {
            let mut tmp = NamedTempFile::new_in(&self.runtime)?;
            write!(tmp, "{text}\n{name}\n")?;
            tmp.persist(&path)?;
        }
        Ok(())
    }
    fn link(&self, link: &Path, target: &Path) -> Result<()> {
        let existing = metadata(link)?.is_some();
        if existing && self.target(link)?.is_none() {
            return Err(format!(
                "Another appz-code is already at {}. Remove it, then run this again.",
                link.display()
            )
            .into());
        }
        let parent = link.parent().ok_or("Missing launcher directory")?;
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            if existing {
                let dir = tempfile::tempdir_in(parent)?;
                let stage = dir.path().join("t3");
                symlink(target, &stage)?;
                fs::rename(stage, link)?;
            } else {
                symlink(target, link)?
            }
        }
        #[cfg(windows)]
        {
            let s = batch_path(parent, target)
                .ok_or("This path cannot be represented safely in a Windows launcher.")?;
            let mut tmp = NamedTempFile::new_in(parent)?;
            write!(tmp, "{LAUNCHER_HEAD}{LAUNCHER_LEAVE}\"{s}\" %*\r\n")?;
            if existing {
                tmp.persist(link)?;
            } else {
                tmp.persist_noclobber(link)?;
            }
        }
        Ok(())
    }
    fn pin_current(&self) -> Result<PathBuf> {
        let target = self.image(VERSION)?;
        if !real_image(&target, VERSION)? {
            if target.exists() {
                return Err(
                    "The install destination already contains an unrecognized executable.".into(),
                );
            }
            let dir = target.parent().unwrap();
            fs::create_dir_all(dir)?;
            let temp = NamedTempFile::new_in(dir)?;
            fs::copy(env::current_exe()?, temp.path())?;
            release::persist_durably(temp.into_temp_path(), &target)?;
        }
        let source = fs::canonicalize(env::current_exe()?)?.with_file_name(CLIENT);
        let client = target.with_file_name(CLIENT);
        if source.is_dir() && metadata(&client)?.is_none() {
            let staged = tempfile::tempdir_in(target.parent().unwrap())?;
            copy_tree(&source, &staged.path().join(CLIENT))?;
            fs::rename(staged.path().join(CLIENT), &client)?;
        }
        Ok(target)
    }
    fn install(&self) -> Result<()> {
        let link = self.bin.join(LAUNCHER);
        if metadata(&link)?.is_some() && self.target(&link)?.is_none() {
            return Err(format!(
                "Another appz-code is already at {}. Remove it, then run this again.",
                link.display()
            )
            .into());
        }
        let target = self.pin_current()?;
        self.record(&link)?;
        self.link(&link, &target)?;
        println!("Installed appz-code {VERSION} at {}.", link.display());
        Ok(())
    }
    fn uninstall(&self, yes: bool) -> Result<()> {
        let service = crate::service_cli::owned_for_lifecycle(&self.base)?;
        let links = self
            .links()?
            .into_iter()
            .filter_map(|p| match self.target(&p) {
                Ok(Some(_)) => Some(Ok(p)),
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            })
            .collect::<Result<Vec<_>>>()?;
        let mut images = Vec::new();
        if self.versions.is_dir() {
            for entry in fs::read_dir(&self.versions)? {
                let e = entry?;
                let Some(v) = e.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if checked_version(&v).is_err() || !e.file_type()?.is_dir() {
                    continue;
                }
                let p = self.image(&v)?;
                if real_image(&p, &v)? {
                    images.push((p, v))
                }
            }
        }
        if !service && links.is_empty() && images.is_empty() {
            println!("No standalone appz-code installation was found.");
            return Ok(());
        }
        println!(
            "Uninstall appz-code from {}. Projects, threads, and settings will be kept.",
            self.base.display()
        );
        if !yes && !confirm("Remove this installation?")? {
            return Ok(());
        }
        if service {
            crate::service_cli::uninstall_owned(&self.base)?;
        }
        for link in links {
            if self.target(&link)?.is_some() {
                fs::remove_file(&link)?;
                println!("Removed {}.", link.display())
            }
        }
        for (p, v) in images {
            if real_image(&p, &v)? {
                let client = p.with_file_name(CLIENT);
                check_dir(&client)?;
                if client.is_dir() {
                    fs::remove_dir_all(&client)?;
                }
                remove_image(&p)?;
                let _ = fs::remove_dir(p.parent().unwrap());
            }
        }
        let _ = fs::remove_dir(&self.versions);
        Ok(())
    }
}
#[cfg(not(windows))]
fn remove_image(p: &Path) -> Result<()> {
    Ok(fs::remove_file(p)?)
}
#[cfg(windows)]
fn remove_image(p: &Path) -> Result<()> {
    let err = match fs::remove_file(p) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    // The image currently mapped by this process may be renamed, but Windows
    // permits final unlink only after the process exits. A unique name ensures
    // an immediate reinstall can never be removed by the delayed cleanup.
    if p.canonicalize()? != env::current_exe()?.canonicalize()? {
        return Err(err.into());
    }
    let dir = p.parent().ok_or("Missing runtime directory")?;
    let pending = dir.join(format!(".t3-remove-{}.exe", uuid::Uuid::new_v4()));
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match fs::rename(p, &pending) {
            Ok(()) => break,
            Err(error)
                if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                return Err(format!("Could not move {} for removal: {error}", p.display()).into());
            }
        }
    }
    let shell = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .ok_or("Missing SystemRoot")?
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    use std::os::windows::process::CommandExt;
    let task=Command::new(shell).creation_flags(0x08000000).args(["-NoLogo","-NoProfile","-NonInteractive","-Command",r#"
        $p=$env:T3_PENDING_DELETE
        # Expand 8.3 names like $root below, or a short install path never matches it.
        $d=[IO.Path]::GetFullPath([IO.Path]::GetDirectoryName($p))
        $root=[IO.Path]::GetFullPath($env:T3_STANDALONE_DIR)
        if ([IO.Path]::GetDirectoryName($d) -ne $root -or [IO.Path]::GetFileName($p) -notmatch '^\.t3-remove-[0-9a-f-]{36}\.exe$') {exit 1}
        for($i=0;$i -lt 100;$i++) {
            try {
                foreach($x in @($root,$d,$p)){if(([IO.File]::GetAttributes($x) -band [IO.FileAttributes]::ReparsePoint) -ne 0){exit 1}}
                [IO.File]::Delete($p)
                try {[IO.Directory]::Delete($d,$false)}catch{}
                try {[IO.Directory]::Delete($root,$false)}catch{}
                exit 0
            }catch{Start-Sleep -Milliseconds 100}
        }
    "#]).env("T3_PENDING_DELETE",&pending).env("T3_STANDALONE_DIR",dir.parent().unwrap()).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
    if let Err(e) = task {
        fs::rename(pending, p)?;
        return Err(e.into());
    }
    Ok(())
}
pub(crate) fn pin_service_binary(base: &Path) -> std::result::Result<PathBuf, String> {
    Layout::new(base.to_str())
        .and_then(|s| s.pin_current())
        .map_err(|e| e.to_string())
}

pub(crate) fn prepare_service_update(
    state_dir: PathBuf,
    version: String,
    target_migration: Option<i64>,
) -> std::result::Result<impl FnOnce() -> std::result::Result<String, String> + Send, String> {
    let base = state_dir
        .parent()
        .and_then(Path::to_str)
        .ok_or("Invalid T3 home path")?;
    let layout = Layout::new(Some(base)).map_err(|error| error.to_string())?;
    let database = state_dir.join("statev2.sqlite");
    let (source, require_published) = release::stage_source(&database, &version, target_migration)
        .map_err(|error| error.to_string())?;
    let lock = layout.lock().map_err(|error| error.to_string())?;
    Ok(move || {
        let _lock = lock;
        release::download(&layout, &version, &source, None, require_published, &database)
            .map_err(|error| error.to_string())?;
        Ok(version)
    })
}
pub(crate) fn pinned_service_candidate_exists(
    base: &Path,
    v: &str,
) -> std::result::Result<bool, String> {
    if checked_version(v).is_err() {
        return Ok(false);
    }
    let base = base.to_str().ok_or("Invalid T3 home path")?;
    (|| -> Result<bool> { real_image(&Layout::new(Some(base))?.image(v)?, v) })()
        .map_err(|error| error.to_string())
}
pub(crate) fn pinned_service_binary(base: &Path, v: &str) -> std::result::Result<PathBuf, String> {
    (|| -> Result<PathBuf> {
        let p = Layout::new(base.to_str())?.image(v)?;
        if !real_image(&p, v)? {
            return Err(
                "The active standalone service executable is missing or unrecognized.".into(),
            );
        }
        Ok(p)
    })()
    .map_err(|e| e.to_string())
}
fn confirm(message: &str) -> Result<bool> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "Not a terminal, so nothing was removed. Rerun with --yes to confirm from a script."
                .into(),
        );
    }
    print!("{message} [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let cmd = args.first()?.to_str()?;
    if !matches!(cmd, "install" | "update" | "uninstall") {
        return None;
    }
    std::hint::black_box(IMAGE_ID);
    let result = (|| -> Result<()> {
        let mut base = None;
        let mut yes = false;
        let mut opts = release::Options::default();
        let mut a = args[1..].iter();
        while let Some(s) = a.next() {
            let s = s.to_str().ok_or("Invalid argument")?;
            let (key, inline) = s.split_once('=').map_or((s, None), |(k, v)| (k, Some(v)));
            let mut value = || {
                inline
                    .or_else(|| a.next()?.to_str())
                    .ok_or_else(|| format!("Missing value for {key}"))
            };
            match key {
                "--base-dir" => base = Some(value()?),
                "--yes" | "-y" if cmd != "install" => yes = true,
                "--allow-downgrade" if cmd == "update" => opts.downgrade = true,
                "--channel" if cmd == "update" => opts.channel = Some(value()?.into()),
                "--github-token" if cmd == "update" => opts.token = Some(value()?.into()),
                _ if cmd == "update" && !s.starts_with('-') && opts.version.is_none() => {
                    opts.version = Some(s.into())
                }
                _ => return Err(format!("Unexpected argument: {s}").into()),
            }
        }
        let layout = Layout::new(base)?;
        if cmd == "uninstall"
            && !layout.runtime.exists()
            && !crate::service_cli::owned_for_lifecycle(&layout.base)?
        {
            println!("No standalone appz-code installation was found.");
            return Ok(());
        }
        let _lock = layout.lock()?;
        match cmd {
            "install" => layout.install(),
            "uninstall" => layout.uninstall(yes),
            _ => release::update(&layout, opts, yes),
        }
    })();
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}
