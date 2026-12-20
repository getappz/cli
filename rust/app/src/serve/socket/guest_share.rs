//! `guestShare.create`. Guest links are HMAC tokens derived from the share id and a server key,
//! so nothing secret is stored and replacing the share in the thread revokes every older link.
use super::{RpcId, Value, auth, exit, failure, json, rpc_config, scope_denied};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{fs, io, path::Path};

const SIGNING_SECRET: &str = "guest-share-signing-key";
const SHARE_ID_BYTES: usize = 16;
// A truncated HMAC keeps invite links short; 128 bits is still far beyond guessing range.
const INVITE_SIGNATURE_BYTES: usize = 16;
const SHARE_TTL: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// Node's `ServerSecretStore.getOrCreateRandom`: a private file that concurrent callers create once.
fn signing_key(dir: &Path) -> io::Result<Vec<u8>> {
    // Node's `emptySecretRepair` permit: a caller that saw the empty file must not remove a key
    // another caller has created since.
    static REPAIR: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _repairing = REPAIR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let secrets = dir.join("secrets");
    fs::create_dir_all(&secrets)?;
    let path = secrets.join(format!("{SIGNING_SECRET}.bin"));
    loop {
        match fs::read(&path) {
            Ok(key) if !key.is_empty() => return Ok(key),
            // Older builds could leave an empty file, which is never a usable key.
            Ok(_) => fs::remove_file(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut key = [0; 32];
                getrandom::fill(&mut key).map_err(io::Error::other)?;
                let mut file = tempfile::NamedTempFile::new_in(&secrets)?;
                io::Write::write_all(&mut file, &key)?;
                file.as_file().sync_all()?;
                match file.persist_noclobber(&path) {
                    Ok(_) => {}
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.error),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn invite(key: &[u8], share_id: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("guest-invite:{share_id}").as_bytes());
    let tag = mac.finalize().into_bytes();
    format!(
        "{share_id}.{}",
        URL_SAFE_NO_PAD.encode(&tag[..INVITE_SIGNATURE_BYTES])
    )
}

/// The reason is Node's `GuestShareCreateError`; `None` is a defect Node does not describe.
fn open(dir: &Path, host: Option<&str>, payload: &Value) -> Result<Value, Option<&'static str>> {
    let thread = payload["threadId"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or(None)?;
    if rpc_config::get_settings(dir)["guestSharingEnabled"] != true {
        return Err(Some("disabled"));
    }
    let host = host.ok_or(Some("connect_unavailable"))?;
    let key = signing_key(dir).map_err(|_| None)?;
    let mut id = [0; SHARE_ID_BYTES];
    getrandom::fill(&mut id).map_err(|_| None)?;
    let id = URL_SAFE_NO_PAD.encode(id);
    let expires =
        (chrono::Utc::now() + SHARE_TTL).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let share = crate::provider_jobs::guest_share::open_share(dir, thread, &id, host, &expires)
        .map_err(|_| Some("thread_unavailable"))?;
    Ok(json!({"url": format!("https://{host}/guest#{}", invite(&key, &id)), "share": share}))
}

/// Creating a link hands out a credential that reads the thread, so it needs both scopes.
pub(super) fn create(
    authority: &auth::Authority,
    session: &str,
    id: &RpcId,
    payload: &Value,
    host: Option<&str>,
) -> Value {
    if let Some(scope) = ["access:write", "orchestration:read"]
        .into_iter()
        .find(|scope| !authority.has_scope(session, scope))
    {
        return scope_denied(id, scope);
    }
    match open(authority.dir(), host, payload) {
        Ok(result) => exit(id, Some(result)),
        Err(Some(reason)) => failure(id, json!({"_tag":"GuestShareCreateError","reason":reason})),
        Err(None) => exit(id, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share_link(result: &Value) -> (&str, &str, &str) {
        let url = result["url"].as_str().unwrap();
        let (host, credential) = url
            .strip_prefix("https://")
            .unwrap()
            .split_once("/guest#")
            .unwrap();
        let (id, signature) = credential.split_once('.').unwrap();
        (host, id, signature)
    }

    fn enabled(dir: &Path) {
        fs::write(dir.join("settings.json"), r#"{"guestSharingEnabled":true}"#).unwrap();
    }

    #[test]
    fn creates_a_link_the_node_server_would_accept() {
        let dir = crate::provider_jobs::guest_share::test_database(false);
        enabled(dir.path());
        let result = open(
            dir.path(),
            Some("env.t3.test"),
            &json!({"threadId":" thread "}),
        )
        .unwrap();
        let (host, id, signature) = share_link(&result);
        assert_eq!(host, "env.t3.test");
        assert_eq!((id.len(), signature.len()), (22, 22));
        assert_eq!(result["share"]["id"], id);
        assert_eq!(result["share"]["host"], "env.t3.test");

        // The signature is the first 16 bytes of HMAC-SHA256 over `guest-invite:<id>`.
        let key = fs::read(dir.path().join("secrets/guest-share-signing-key.bin")).unwrap();
        assert_eq!(key.len(), 32);
        assert_eq!(invite(&key, id), format!("{id}.{signature}"));

        let created =
            chrono::DateTime::parse_from_rfc3339(result["share"]["createdAt"].as_str().unwrap())
                .unwrap();
        let expires =
            chrono::DateTime::parse_from_rfc3339(result["share"]["expiresAt"].as_str().unwrap())
                .unwrap();
        // Node also reads the clock twice: once for the expiry, once in the decider.
        let ttl = expires - created;
        assert!(ttl <= SHARE_TTL && ttl > SHARE_TTL - chrono::TimeDelta::seconds(5));

        // A second link replaces the first and reuses the key.
        let second = open(
            dir.path(),
            Some("env.t3.test"),
            &json!({"threadId":"thread"}),
        )
        .unwrap();
        assert_ne!(share_link(&second).1, id);
        assert_eq!(
            fs::read(dir.path().join("secrets/guest-share-signing-key.bin")).unwrap(),
            key
        );
    }

    #[test]
    fn refuses_with_the_reasons_node_reports() {
        let dir = crate::provider_jobs::guest_share::test_database(false);
        let payload = json!({"threadId":"thread"});
        assert_eq!(
            open(dir.path(), Some("env.t3.test"), &payload).unwrap_err(),
            Some("disabled")
        );
        enabled(dir.path());
        assert_eq!(
            open(dir.path(), None, &payload).unwrap_err(),
            Some("connect_unavailable")
        );
        assert_eq!(
            open(
                dir.path(),
                Some("env.t3.test"),
                &json!({"threadId":"missing"})
            )
            .unwrap_err(),
            Some("thread_unavailable")
        );
        assert_eq!(
            open(dir.path(), Some("env.t3.test"), &json!({"threadId":"  "})).unwrap_err(),
            None
        );

        let archived = crate::provider_jobs::guest_share::test_database(true);
        enabled(archived.path());
        assert_eq!(
            open(archived.path(), Some("env.t3.test"), &payload).unwrap_err(),
            Some("thread_unavailable")
        );
    }

    #[test]
    fn replaces_an_empty_signing_key() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("secrets")).unwrap();
        let path = dir.path().join("secrets/guest-share-signing-key.bin");
        fs::write(&path, []).unwrap();
        assert_eq!(signing_key(dir.path()).unwrap().len(), 32);
        assert_eq!(fs::read(path).unwrap().len(), 32);
    }

    #[test]
    fn needs_access_write_and_thread_read_to_hand_out_a_link() {
        let dir = crate::provider_jobs::guest_share::test_database(false);
        enabled(dir.path());
        let authority =
            auth::Authority::new(dir.path(), "c".into(), "http://127.0.0.1:1".into()).unwrap();
        let session = |scopes: &[&str]| {
            let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_owned()).collect();
            let (code, _) =
                auth::issue_code(dir.path(), &scopes, "one-time-token", None, 60_000).unwrap();
            let (_, token) = authority.redeem(&code, None, None, None).unwrap();
            authority.session(&token).unwrap()["sessionId"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let id = RpcId::Text("1".into());
        let payload = json!({"threadId":"thread"});
        let denied = |sid: &str| {
            create(&authority, sid, &id, &payload, Some("env.t3.test"))["exit"]["cause"][0]["error"]
                ["requiredPermission"]
                .as_str()
                .map(str::to_owned)
        };
        assert_eq!(
            denied(&session(&["orchestration:read"])).as_deref(),
            Some("access:write")
        );
        assert_eq!(
            denied(&session(&["access:write"])).as_deref(),
            Some("orchestration:read")
        );
        assert_eq!(
            denied(&session(&["orchestration:operate"])).as_deref(),
            Some("access:write")
        );

        let both = create(
            &authority,
            &session(&["access:write", "orchestration:read"]),
            &id,
            &payload,
            Some("env.t3.test"),
        );
        assert_eq!(both["exit"]["_tag"], "Success");
        assert!(
            both["exit"]["value"]["url"]
                .as_str()
                .unwrap()
                .starts_with("https://env.t3.test/guest#")
        );
    }
}
