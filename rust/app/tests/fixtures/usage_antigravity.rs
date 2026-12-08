use std::{env, fs, path::PathBuf};

fn main() {
    assert_eq!(env::args().skip(1).collect::<Vec<_>>(), ["usage", "--json"]);
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    assert_eq!(env::current_dir().unwrap(), home);
    assert_eq!(
        env::var_os("USERPROFILE"),
        Some(home.clone().into_os_string())
    );
    assert!(env::var_os("GEMINI_HOME").is_none());
    assert!(env::var_os("GOOGLE_API_KEY").is_none());
    assert!(env::var_os("SSH_CONNECTION").is_some());
    assert_eq!(env::var("AGY_CLI_DISABLE_AUTO_UPDATE").unwrap(), "true");
    assert_eq!(env::var("AGY_ACP_FORCE_FILE_STORAGE").unwrap(), "1");
    assert_eq!(
        fs::read_to_string(home.join(".gemini/antigravity-cli/antigravity-oauth-token")).unwrap(),
        "fixture-token"
    );
    println!(
        "{}",
        r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"week","window":"weekly","remaining_fraction":0.25,"reset_time":"2026-12-08T06:54:52Z"},{"id":"5-hour","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#
    );
}
