use sha2::{Digest, Sha256};
use std::{env, path::Path};

pub(super) struct SourceIds {
    scope: String,
    #[cfg(target_os = "linux")]
    mounts: String,
}

impl SourceIds {
    pub(super) fn read() -> Option<Self> {
        let scope = env::var("T3CODE_DESKTOP_HOST_SCOPE").ok()?;
        let scope = scope.trim().to_owned();
        if scope.is_empty() {
            return None;
        }
        Some(Self {
            scope,
            #[cfg(target_os = "linux")]
            mounts: std::fs::read_to_string("/proc/self/mountinfo").ok()?,
        })
    }

    pub(super) fn get(&self, root: &Path) -> Option<String> {
        #[cfg(windows)]
        let path =
            normalize_windows(super::muse::canonical_root(root.canonicalize().ok()?).to_str()?);
        #[cfg(target_os = "linux")]
        let path = windows_path(&self.mounts, root)?;
        #[cfg(not(any(windows, target_os = "linux")))]
        let path: String = {
            let _ = root;
            return None;
        };
        Some(hash(&self.scope, &path))
    }
}

fn hash(scope: &str, path: &str) -> String {
    let bytes = Sha256::digest(format!("{scope}\0{path}"));
    bytes[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(any(windows, target_os = "linux", test))]
fn normalize_windows(path: &str) -> String {
    let mut path = path.trim_end_matches('\\').to_owned();
    if path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_lowercase() {
        path[..1].make_ascii_uppercase();
    }
    path
}

#[cfg(any(target_os = "linux", test))]
fn windows_mount(info: &str, dir: &Path) -> Option<(String, String)> {
    static ESCAPE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\\([0-7]{3})").expect("a mountinfo field escape")
    });
    let decode = |field: &str| {
        ESCAPE
            .replace_all(field, |caps: &regex::Captures<'_>| {
                u32::from_str_radix(&caps[1], 8)
                    .ok()
                    .and_then(char::from_u32)
                    .unwrap_or('\u{fffd}')
                    .to_string()
            })
            .into_owned()
    };
    let mut deepest: Option<(String, Option<String>)> = None;
    for line in info.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        let Some(sep) = fields
            .iter()
            .enumerate()
            .skip(6)
            .find_map(|(i, field)| (*field == "-").then_some(i))
        else {
            continue;
        };
        let mount = decode(fields[4]);
        if !dir.starts_with(&mount)
            || deepest
                .as_ref()
                .is_some_and(|(best, _)| best.len() > mount.len())
        {
            continue;
        }
        let options: Vec<_> = fields
            .get(sep + 3)
            .copied()
            .unwrap_or("")
            .split([',', ';'])
            .collect();
        let source = if options.contains(&"aname=drvfs") {
            options
                .iter()
                .find_map(|s| s.strip_prefix("path="))
                .map(str::to_owned)
        } else if fields.get(sep + 1) == Some(&"drvfs") {
            fields.get(sep + 2).map(|s| decode(s))
        } else {
            None
        };
        let windows = source.and_then(|source| {
            let root = normalize_windows(&source);
            let drive = root.as_bytes();
            let unc = root.strip_prefix(r"\\").is_some_and(|tail| {
                tail.split_once('\\').is_some_and(|(server, share)| {
                    !server.is_empty() && !share.is_empty() && !share.contains('\\')
                })
            });
            if !unc && !(drive.len() == 2 && drive[0].is_ascii_alphabetic() && drive[1] == b':') {
                return None;
            }
            let nested = decode(fields[3]);
            Some(
                std::iter::once(root.as_str())
                    .chain(nested.split('/').filter(|part| !part.is_empty()))
                    .collect::<Vec<_>>()
                    .join("\\"),
            )
        });
        deepest = Some((mount, windows));
    }
    let (mount, root) = deepest?;
    Some((mount, root?))
}

#[cfg(target_os = "linux")]
fn windows_path(info: &str, dir: &Path) -> Option<String> {
    let (mount, mut windows) = windows_mount(info, dir)?;
    let mut current = std::path::PathBuf::from(&mount);
    for part in dir.strip_prefix(&mount).ok()? {
        let part = part.to_str()?;
        let folded = part.to_uppercase();
        let mut names = std::fs::read_dir(&current)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.to_uppercase() == folded)
            .collect::<Vec<_>>();
        let name = if names.iter().any(|name| name == part) {
            part.to_owned()
        } else if names.len() == 1 {
            names.pop()?
        } else {
            return None;
        };
        current.push(&name);
        windows.push('\\');
        windows.push_str(&name);
    }
    Some(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_deepest_drive_mount_and_not_a_nested_linux_mount() {
        let info = r"1 0 0:1 / / rw - ext4 /dev/root rw
2 1 0:2 /Users /drives/Main\040Disk rw - 9p share rw,aname=drvfs;path=c:\
3 2 0:3 / /drives/Main\040Disk/Linux rw - ext4 /dev/linux rw";
        assert_eq!(
            windows_mount(info, Path::new("/drives/Main Disk/Sample")),
            Some(("/drives/Main Disk".into(), r"C:\Users".into()))
        );
        assert!(windows_mount(info, Path::new("/drives/Main Disk/Linux/Sample")).is_none());
        assert_ne!(hash("one", r"C:\Users"), hash("two", r"C:\Users"));
    }
}
