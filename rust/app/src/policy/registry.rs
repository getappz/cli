use super::{Result, invalid};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    ptr,
};

const SUBKEY: &str = r"SOFTWARE\Policies\T3Tools\T3Code";
const SOURCE: &str = r"HKLM\SOFTWARE\Policies\T3Tools\T3Code";
type Key = isize;
#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(
        parent: Key,
        name: *const u16,
        options: u32,
        access: u32,
        key: *mut Key,
    ) -> i32;
    fn RegCloseKey(key: Key) -> i32;
    fn RegEnumValueW(
        key: Key,
        index: u32,
        name: *mut u16,
        chars: *mut u32,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        bytes: *mut u32,
    ) -> i32;
    fn RegEnumKeyExW(
        key: Key,
        index: u32,
        name: *mut u16,
        chars: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        len: *mut u32,
        time: *mut u64,
    ) -> i32;
}
struct Handle(Key);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
fn error(s: impl std::fmt::Display) -> (u8, String) {
    invalid(Path::new(SOURCE), s)
}
fn os_error(code: i32) -> (u8, String) {
    error(format!("Windows error {code}"))
}
fn text(s: &[u16]) -> Result<String> {
    String::from_utf16(s).map_err(|_| error("invalid UTF-16 registry string"))
}
fn open(parent: Key, path: &str) -> Result<Option<Handle>> {
    let name: Vec<_> = path.encode_utf16().chain([0]).collect();
    let mut key = 0;
    let status = unsafe { RegOpenKeyExW(parent, name.as_ptr(), 0, 0x20019 | 0x0100, &mut key) };
    match status {
        0 => Ok(Some(Handle(key))),
        2 | 3 => Ok(None),
        _ => Err(os_error(status)),
    }
}
#[derive(Debug)]
enum Data {
    String(String),
    Dword(u32),
    Other,
}
fn values(key: Key) -> Result<Vec<(String, Data)>> {
    let mut result = Vec::new();
    for i in 0.. {
        let mut name = vec![0u16; 16384];
        let mut data = vec![0u8; 128];
        let mut kind = 0;
        loop {
            let mut chars = name.len() as u32;
            let mut bytes = data.len() as u32;
            let status = unsafe {
                RegEnumValueW(
                    key,
                    i,
                    name.as_mut_ptr(),
                    &mut chars,
                    ptr::null_mut(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut bytes,
                )
            };
            match status {
                259 => return Ok(result),
                234 => {
                    data.resize((bytes as usize).max(data.len() * 2), 0);
                    continue;
                }
                0 => {}
                _ => return Err(os_error(status)),
            }
            let data = &data[..bytes as usize];
            let value = match kind {
                1 if data.len() % 2 == 0 => {
                    let mut wide: Vec<_> = data
                        .chunks_exact(2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]))
                        .collect();
                    if wide.last() == Some(&0) {
                        wide.pop();
                    }
                    Data::String(text(&wide)?)
                }
                4 if data.len() == 4 => Data::Dword(u32::from_le_bytes(data.try_into().unwrap())),
                _ => Data::Other,
            };
            result.push((text(&name[..chars as usize])?, value));
            break;
        }
    }
    unreachable!()
}
fn children(key: Key) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 256];
        let mut chars = name.len() as u32;
        match unsafe {
            RegEnumKeyExW(
                key,
                i,
                name.as_mut_ptr(),
                &mut chars,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } {
            0 => out.push(text(&name[..chars as usize])?),
            259 => break,
            code => return Err(os_error(code)),
        }
    }
    Ok(out)
}
fn boolean(name: &str, d: &Data) -> Result<bool> {
    match d {
        Data::Dword(0) => Ok(false),
        Data::Dword(1) => Ok(true),
        _ => Err(error(format!("{name} must be a DWORD of 0 or 1"))),
    }
}
fn put(doc: &mut Value, path: &str, v: Value, disabled: &HashSet<&str>) {
    if disabled
        .iter()
        .any(|s| path == *s || path.strip_prefix(*s).is_some_and(|s| s.starts_with('.')))
    {
        return;
    }
    let mut target = doc;
    for key in path.split('.') {
        target = &mut target[key];
    }
    *target = v;
}
const FIELDS: &[(&str, &str, &str)] = &[
    ("Organization", "organization", "string"),
    ("SupportUrl", "supportUrl", "string"),
    ("Settings", "settings", "json"),
    ("MaxRuntimeMode", "limits.maxRuntimeMode", "string"),
    ("Connect", "limits.connect", "bool"),
    ("WebhookTasks", "limits.webhookTasks", "bool"),
    ("Telemetry", "limits.telemetry", "bool"),
    ("BrowserCookieImport", "limits.browserCookieImport", "bool"),
    ("PreviewTunnel", "limits.previewTunnel", "bool"),
    (
        "WorktreeLayoutCommands",
        "limits.worktreeLayoutCommands",
        "bool",
    ),
    ("ProviderInstances", "limits.providers.instances", "json"),
    ("UpdatesMode", "limits.updates.mode", "string"),
    ("UpdatesFeedUrl", "limits.updates.feedUrl", "string"),
    ("AllowNightly", "limits.updates.allowNightly", "bool"),
];
const GROUPS: &[(&str, &str)] = &[
    ("Clients", "limits.clients"),
    ("AllowedDrivers", "limits.providers.allowedDrivers"),
    ("Updates", "limits.updates"),
];
pub(super) fn installed() -> Result<Option<(PathBuf, Value)>> {
    let Some(root) = open(-2147483646, SUBKEY)? else {
        return Ok(None);
    };
    let entries = values(root.0)?;
    let children = children(root.0)?
        .into_iter()
        .map(|s| {
            let h =
                open(root.0, &s)?.ok_or_else(|| error("the registry key changed while reading"))?;
            Ok((s, h))
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some((_, policy)) = entries
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Policy"))
    {
        let mut mixed = entries.len() > 1;
        for (_, h) in children {
            if !values(h.0)?.is_empty() || !self::children(h.0)?.is_empty() {
                mixed = true;
            }
        }
        if mixed {
            return Err(error(
                "it holds both a Policy value and Group Policy settings; deploy the policy one way",
            ));
        }
        let Data::String(raw) = policy else {
            return Err(error("its Policy value is not a string (REG_SZ)"));
        };
        return Ok(Some((
            SOURCE.into(),
            serde_json::from_str(raw).map_err(error)?,
        )));
    }
    let mut doc = json!({"schemaVersion":1});
    let mut disabled = HashSet::new();
    let mut lists: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (k, v) in &entries {
        if let Some(&(group, path)) = GROUPS.iter().find(|(name, _)| k.eq_ignore_ascii_case(name)) {
            if !boolean(group, v)? {
                disabled.insert(path);
            } else if group != "Updates" {
                lists.entry(path).or_default();
            }
        }
    }
    for (k, v) in entries {
        if GROUPS.iter().any(|(name, _)| k.eq_ignore_ascii_case(name)) {
            continue;
        }
        let Some(&(name, path, kind)) = FIELDS
            .iter()
            .find(|(name, _, _)| k.eq_ignore_ascii_case(name))
        else {
            return Err(error(format!("{k} is not a Appz Studio policy value")));
        };
        let value = if kind == "bool" {
            json!(boolean(name, &v)?)
        } else {
            let Data::String(text) = v else {
                return Err(error(format!("{name} must be a string (REG_SZ)")));
            };
            if text.is_empty() {
                continue;
            }
            if kind == "json" {
                serde_json::from_str(&text)
                    .map_err(|_| error(format!("{name} is not valid JSON")))?
            } else {
                Value::String(text)
            }
        };
        put(&mut doc, path, value, &disabled);
    }
    let drivers: Value = serde_json::from_str(include_str!("drivers.json")).unwrap();
    for (key, h) in children {
        let Some(&(group, path)) = GROUPS[..2]
            .iter()
            .find(|(name, _)| key.eq_ignore_ascii_case(name))
        else {
            return Err(error(format!("{key} is not a Appz Studio policy key")));
        };
        if let Some(nested) = self::children(h.0)?.first() {
            return Err(error(format!(
                "{key}\\{nested} is not a Appz Studio policy key"
            )));
        }
        for (name, d) in values(h.0)? {
            let a = lists.entry(path).or_default();
            if boolean(&format!("{group}\\{name}"), &d)? {
                let canonical = if group == "Clients" {
                    ["desktop", "local-browser", "remote"]
                        .into_iter()
                        .find(|s| name.eq_ignore_ascii_case(s))
                } else {
                    drivers
                        .as_object()
                        .unwrap()
                        .keys()
                        .map(String::as_str)
                        .chain(["grok"])
                        .find(|s| name.eq_ignore_ascii_case(s))
                };
                a.push(canonical.unwrap_or(&name).to_owned());
            }
        }
    }
    for (path, list) in lists {
        put(&mut doc, path, json!(list), &disabled);
    }
    Ok((doc.as_object().unwrap().len() > 1).then(|| (SOURCE.into(), doc)))
}
