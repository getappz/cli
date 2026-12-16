use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

fn login(name: &str, url: &str, default: bool) -> Login {
    Login {
        name: name.into(),
        url: url.into(),
        default,
        ssh_host: None,
    }
}

#[test]
fn the_deepest_mount_and_then_the_default_account_win() {
    let logins = [
        login("root", "https://git.test", false),
        login("a", "https://git.test/forge", false),
        login("b", "https://git.test/forge", true),
        login("other", "https://elsewhere.test", true),
    ];
    let remote = |path: &str| Remote {
        host: "git.test".into(),
        path: path.into(),
        ssh_hostname: None,
    };
    assert_eq!(
        match_login(&logins, &remote("forge/a/b"), false),
        Some(logins[2].clone())
    );
    assert_eq!(
        match_login(&logins, &remote("a/b"), false),
        Some(logins[0].clone())
    );
    assert_eq!(match_login(&logins, &remote(""), true), None);
}

#[test]
fn the_remote_names_the_scheme_and_a_mounted_server_keeps_its_own_route() {
    let listing = "origin\thttp://git.test:3000/forge/a/b.git (fetch)\n\
                   origin\thttp://git.test:3000/forge/a/b.git (push)\n\
                   mirror\tssh://git@git.test/a/b.git (fetch)";
    let url = remote_of(listing, "git.test:3000").unwrap();
    assert_eq!(url, "http://git.test:3000/forge/a/b.git");
    let keys =
        parse_keys(r#"{"hosts":{"git.test:3000":{"type":"Application","token":"t"}}}"#).unwrap();
    assert_eq!(fj_logins(&keys, Some(&url))[0].url, "http://git.test:3000");
    assert_eq!(
        repository_below("http://git.test:3000/forge", "forge/a/b").unwrap(),
        "a/b"
    );
    assert_eq!(
        rerouted("repos/forge/a/b/issues?x=1", "forge/a/b", "a/b"),
        "repos/a/b/issues?x=1"
    );
    assert!(repository_below("https://git.test", "a/..").is_err());
}

#[test]
fn gt_reports_failures_by_the_status_it_printed() {
    let ran = |code, stderr: &str| Ran {
        code: Some(code),
        stdout: "[]".into(),
        stderr: stderr.into(),
    };
    let ok = gt_answer(&ran(
        0,
        "HTTP/2.0 200 OK\nLink: <x>; rel=\"next\"\nX-Total-Count: 7\n",
    ))
    .unwrap();
    assert_eq!(
        ok,
        json!({"body":"[]","link":"<x>; rel=\"next\"","total":7})
    );
    let reason = |code, stderr| gt_answer(&ran(code, stderr)).unwrap_err().reason;
    assert_eq!(reason(1, "HTTP/1.1 404 Not Found\n"), "not-found");
    assert_eq!(reason(1, "HTTP/1.1 403 Forbidden\n"), "forbidden");
    assert_eq!(reason(4, ""), "unauthenticated");
    assert_eq!(reason(1, "HTTP/1.1 200 OK\n"), "failed");
}

/// Answers each connection with the next response, and returns the requests' first lines.
fn server(responses: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let served = std::thread::spawn(move || {
        responses
            .iter()
            .map(|response| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                for line in lines {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                stream.write_all(response.as_bytes()).unwrap();
                first
            })
            .collect()
    });
    (base, served)
}

#[test]
fn fj_follows_a_redirect_only_below_the_api_base() {
    let moved = |to: &str| {
        format!(
            "HTTP/1.1 301 Moved\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    };
    let ok =
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Total-Count: 2\r\nConnection: close\r\n\r\n[]";
    let (base, served) = server(vec![moved("/api/v1/repos/a/c"), ok.into()]);
    let answer = read_fj(&base, "t", "repos/a/b", None, &|| false).unwrap();
    assert_eq!(answer["total"], 2);
    assert_eq!(
        served.join().unwrap(),
        [
            "GET /api/v1/repos/a/b HTTP/1.1",
            "GET /api/v1/repos/a/c HTTP/1.1"
        ]
    );

    let (base, served) = server(vec![moved("http://elsewhere.test/api/v1/repos/a/b")]);
    let refused = read_fj(&base, "t", "repos/a/b", None, &|| false).unwrap_err();
    assert_eq!(refused.reason, "failed");
    served.join().unwrap();

    let (base, served) = server(vec![format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        BODY_LIMIT + 1
    )]);
    assert_eq!(
        read_fj(&base, "t", "repos/a/b", None, &|| false)
            .unwrap_err()
            .detail,
        "Forgejo returned an oversized or invalid response."
    );
    served.join().unwrap();

    let (base, served) = server(vec![
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
    ]);
    assert_eq!(
        read_fj(&base, "t", "repos/a/b", None, &|| false)
            .unwrap_err()
            .reason,
        "rate-limited"
    );
    served.join().unwrap();
}

#[test]
fn an_ssh_remote_is_served_by_the_login_that_names_its_host_or_alias() {
    let raw = r#"{"hosts":{"git.test":{"type":"Application","token":"t"},"other.test":{"type":"Application","token":"t"}},"aliases":{"ssh.test":"git.test"}}"#;
    let logins = aliased(
        fj_logins(&parse_keys(raw).unwrap(), None),
        &parse_aliases(raw).unwrap(),
    );
    let served = |url: &str| {
        let remote = parse_git_remote(url).unwrap();
        match_login(&logins, &remote, false).map(|login| login.url)
    };
    let git = Some("https://git.test".to_owned());
    assert_eq!(served("git@SSH.test:group/project.git"), git);
    assert_eq!(served("ssh://git@git.test:2222/group/project.git"), git);
    assert_eq!(served("git@nowhere.test:group/project.git"), None);
    assert!(parse_git_remote("git://git.test/group/project").is_none());
}

#[test]
fn an_ssh_remote_on_an_ipv6_address_finds_the_login_on_that_server() {
    let served = |url: &str| {
        let logins = [login("a", url, false)];
        let remote = parse_git_remote("ssh://git@[2001:db8::1]/group/project.git").unwrap();
        match_login(&logins, &remote, false).map(|login| login.url)
    };
    for url in ["https://[2001:db8::1]", "https://[2001:db8::1]:3000"] {
        assert_eq!(served(url), Some(url.to_owned()));
    }
    assert_eq!(served("https://[2001:db8::2]"), None);
}
