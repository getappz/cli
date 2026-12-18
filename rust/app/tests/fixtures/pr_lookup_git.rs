use std::io::{Read, Write};

fn main() {
    let exe = std::env::current_exe().unwrap();
    let folder = if matches!(
        exe.file_stem().unwrap().to_str(),
        Some("gh" | "fj" | "gt" | "cafe" | "src")
    ) {
        std::path::PathBuf::from(
            std::fs::read_to_string(exe.parent().unwrap().join("fixture-target")).unwrap(),
        )
    } else {
        std::path::PathBuf::from(".")
    };
    let args: Vec<_> = std::env::args().skip(1).collect();
    let stage = std::fs::read_to_string(folder.join("blocked-stage")).unwrap();
    let hold_git_read = || {
        let mut socket = std::net::TcpStream::connect(
            std::fs::read_to_string(folder.join("child-address")).unwrap(),
        )
        .unwrap();
        socket.write_all(b"started").unwrap();
        let mut release = [0];
        socket.read_exact(&mut release).unwrap();
        assert_eq!(&release, b"p");
        socket.write_all(b"alive").unwrap();
        socket.read_exact(&mut release).unwrap();
    };
    if stage.starts_with("reftable-branch-") {
        assert_eq!(args, ["branch", "--show-current"]);
        if stage == "reftable-branch-held" {
            hold_git_read();
        } else if stage == "reftable-branch-error" {
            std::process::exit(1);
        }
        println!("fixture-branch");
        return;
    }
    if matches!(
        stage.as_str(),
        "subscription-status-held" | "subscription-numstat-held" | "subscription-branch-totals-held"
    ) {
        if args
            == [
                "--no-optional-locks",
                "status",
                "--porcelain=v2",
                "--branch",
            ]
        {
            if stage == "subscription-status-held" {
                hold_git_read();
            }
            println!("# branch.head (detached)");
            if stage == "subscription-numstat-held" {
                println!("1 .M N... 100644 100644 100644 0000 0000 tracked.txt");
            }
        } else if args == ["rev-parse", "--show-toplevel"] {
            println!("{}", std::env::current_dir().unwrap().display());
        } else if args == ["--no-optional-locks", "diff", "--numstat", "HEAD"] {
            assert_eq!(stage, "subscription-numstat-held");
            hold_git_read();
            println!("2\t1\ttracked.txt");
        } else if args == ["rev-parse", "--verify", "HEAD"] {
            assert_eq!(stage, "subscription-numstat-held");
        } else if args == ["diff-index", "-M", "--numstat", "-z", "HEAD", "--"] {
            assert_eq!(stage, "subscription-branch-totals-held");
            hold_git_read();
            print!("3\t1\ttracked.txt\0");
        } else if args == ["ls-files", "--others", "--exclude-standard", "-z"] {
            assert_eq!(stage, "subscription-branch-totals-held");
        } else if args != ["remote"] {
            std::process::exit(1);
        }
        return;
    }
    if stage.starts_with("refs-revision-") {
        if args == ["show-ref", "--head"] {
            if stage == "refs-revision-held" {
                hold_git_read();
            }
            if stage == "refs-revision-error" {
                std::process::exit(1);
            }
            println!("{stage} HEAD");
        } else if args == ["symbolic-ref", "--quiet", "HEAD"] {
            println!("refs/heads/main");
        } else if args == ["rev-parse", "--git-common-dir"] {
            println!(".git");
        } else {
            assert_eq!(args, ["worktree", "list", "--porcelain"]);
        }
        return;
    }
    if stage.starts_with("fetch-upstream") {
        if args == ["symbolic-ref", "--quiet", "HEAD"] {
            println!("refs/heads/main");
        } else if args
            == [
                "for-each-ref",
                "--format=%(upstream:remotename)",
                "refs/heads/main",
            ]
        {
            if stage == "fetch-upstream-error" {
                std::process::exit(1);
            }
            if stage == "fetch-upstream-held" {
                hold_git_read();
            }
            println!("origin");
        } else {
            assert_eq!(
                args,
                [
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--",
                    "origin"
                ]
            );
        }
        return;
    }
    if stage.starts_with("forgejo-") || matches!(stage.as_str(), "gitcafe" | "tanstack-source") {
        let base = match stage.as_str() {
            "gitcafe" => "https://git.cafe".to_owned(),
            "tanstack-source" => "https://source.tanstack.com".to_owned(),
            _ => std::fs::read_to_string(folder.join("forgejo-base")).unwrap(),
        };
        let remote = format!("{base}/fixture/repository.git");
        let hold_output = std::fs::read_to_string(folder.join("hold-output"));
        let start_output_holder = || {
            let _parent_socket = std::net::TcpStream::connect(
                std::fs::read_to_string(folder.join("child-address")).unwrap(),
            )
            .unwrap();
            let _helper = std::process::Command::new(&exe)
                .arg("hold-output")
                .spawn()
                .unwrap();
        };
        let src_auth = stage == "tanstack-source"
            && args == ["auth", "token", "--hostname", "source.tanstack.com"];
        if src_auth {
            assert_eq!(std::env::var("SRC_TOKEN").unwrap(), "");
            assert_eq!(std::env::var("SRC_NO_TELEMETRY").unwrap(), "1");
            if matches!(hold_output.as_deref(), Ok("src-auth")) {
                start_output_holder();
                std::process::exit(1);
            }
            if !folder.join("hold-auth").exists() {
                std::fs::write(folder.join("src-retried"), b"called").unwrap();
                std::process::exit(1);
            }
        }
        let cafe_auth = stage == "gitcafe"
            && args
                == [
                    "auth",
                    "http",
                    "credential",
                    "--host",
                    "https://git.cafe/api",
                    "get",
                ];
        let hold_auth = folder.join("hold-auth").exists();
        if cafe_auth {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).unwrap();
            assert_eq!(input, "protocol=https\nhost=git.cafe\n\n");
            assert_eq!(std::env::var("CAFE_NO_UPDATE_CHECK").unwrap(), "1");
            if matches!(hold_output.as_deref(), Ok("cafe-auth")) {
                start_output_holder();
                std::process::exit(1);
            }
            if !hold_auth {
                std::fs::write(folder.join("cafe-retried"), b"called").unwrap();
                std::process::exit(1);
            }
        }
        let hold_auth = hold_auth
            && (cafe_auth
                || args == ["--host", &base, "whoami"]
                || args == ["auth", "status", "--json", "host,user,active"]
                || src_auth);
        if hold_auth || args == ["hold-output"] {
            let mut socket = std::net::TcpStream::connect(
                std::fs::read_to_string(folder.join("child-address")).unwrap(),
            )
            .unwrap();
            socket.write_all(b"started").unwrap();
            let mut release = [0];
            socket.read_exact(&mut release).unwrap();
            assert_eq!(&release, b"p");
            socket.write_all(b"alive").unwrap();
            socket.read_exact(&mut release).unwrap();
            std::process::exit(1);
        }
        if args == ["remote", "-v"] {
            println!("origin {remote} (fetch)");
            if matches!(hold_output.as_deref(), Ok("pre-provider-remote")) {
                start_output_holder();
            } else if matches!(hold_output.as_deref(), Ok("git-remote")) {
                // Let initial PR discovery finish before holding Forgejo's own remote scan.
                let listed = folder.join("remote-listed");
                if listed.exists() {
                    start_output_holder();
                } else {
                    std::fs::write(listed, b"called").unwrap();
                }
            }
        } else if args == ["remote", "get-url", "origin"] {
            println!("{remote}");
        } else if args == ["config", "--get", "branch.child.remote"] {
            println!("origin");
        } else if args == ["version"] {
            if matches!(hold_output.as_deref(), Ok("fj-version")) {
                assert_eq!(exe.file_stem().unwrap(), "fj");
                start_output_holder();
            }
            if let Ok(code) = std::fs::read_to_string(folder.join("fj-version-retry")) {
                assert_eq!(exe.file_stem().unwrap(), "fj");
                std::fs::write(folder.join("fj-version-retried"), b"called").unwrap();
                std::process::exit(code.parse().unwrap());
            }
            if matches!(hold_output.as_deref(), Ok("gt-version")) {
                assert_eq!(exe.file_stem().unwrap(), "gt");
                start_output_holder();
            }
            if folder.join("gt-version-error").exists() {
                std::process::exit(1);
            }
            println!("fixture");
        } else if args == ["--host", &base, "whoami"] {
            assert_eq!(stage, "forgejo-fj");
            if matches!(hold_output.as_deref(), Ok("fj-auth")) {
                start_output_holder();
                return;
            }
            if folder.join("retry").exists() {
                std::fs::write(folder.join("fj-retried"), b"called").unwrap();
                std::process::exit(1);
            }
            std::fs::write(folder.join("whoami"), b"called").unwrap();
        } else if args == ["auth", "status", "--json", "host,user,active"] {
            assert_eq!(stage, "forgejo-gt");
            if folder.join("gt-auth-error").exists()
                || matches!(hold_output.as_deref(), Ok("gt-version"))
            {
                std::process::exit(1);
            }
            if matches!(hold_output.as_deref(), Ok("gt-auth")) {
                start_output_holder();
            }
            println!("[{{\"host\":\"{base}\",\"user\":\"fixture-user\",\"active\":true}}]");
        } else if args.first().is_some_and(|arg| arg == "api") {
            assert_eq!(stage, "forgejo-gt");
            let mutation = folder.join("mutation").exists();
            let prefix = if mutation { 10 } else { 8 };
            assert_eq!(
                &args[..8],
                [
                    "api",
                    "--include",
                    "--host",
                    &base,
                    "--user",
                    "fixture-user",
                    "--method",
                    if mutation { "POST" } else { "GET" },
                ]
            );
            assert_eq!(args.len(), prefix + 1);
            if mutation {
                assert_eq!(&args[8..10], ["--input", "-"]);
                let mut body = String::new();
                std::io::stdin().read_to_string(&mut body).unwrap();
                assert_eq!(body, "{\"title\":\"fixture\"}");
                assert_eq!(
                    args[prefix],
                    format!("{base}/api/v1/repos/fixture/repository/issues")
                );
            } else {
                assert!(
                    args[prefix]
                        .starts_with(&format!("{base}/api/v1/repos/fixture/repository/pulls?"))
                );
            }
            std::fs::write(folder.join("gt-api"), b"called").unwrap();
            if folder.join("gt-api-error").exists() {
                eprintln!("HTTP/1.1 500 Internal Server Error");
                println!("fixture error");
                std::process::exit(1);
            }
            if matches!(hold_output.as_deref(), Ok("gt-api")) {
                start_output_holder();
                eprintln!("HTTP/1.1 200 OK");
                println!("[]");
                std::process::exit(0);
            }
            if folder.join("child-address").exists() {
                let mut socket = std::net::TcpStream::connect(
                    std::fs::read_to_string(folder.join("child-address")).unwrap(),
                )
                .unwrap();
                socket.write_all(b"started").unwrap();
                let mut release = [0];
                socket.read_exact(&mut release).unwrap();
                assert_eq!(&release, b"p");
                socket.write_all(b"alive").unwrap();
                socket.read_exact(&mut release).unwrap();
            }
            eprintln!("HTTP/1.1 200 OK");
            println!("[]");
        } else {
            std::process::exit(1);
        }
        return;
    }
    if stage == "bitbucket-http" {
        if args == ["remote", "-v"] {
            println!("origin https://bitbucket.org/fixture/repository.git (fetch)");
            return;
        }
        if args == ["remote", "get-url", "origin"] {
            println!("https://bitbucket.org/fixture/repository.git");
            return;
        }
        if args == ["config", "--get", "branch.child.remote"] {
            println!("origin");
            return;
        }
        std::process::exit(1);
    }
    if matches!(
        stage.as_str(),
        "github-token" | "github-output" | "origin-token" | "origin-output"
    ) {
        let remote = if stage.starts_with("origin-") {
            "https://origin.cursor.com/fixture/repository.git"
        } else {
            "https://github.com/fixture/repository.git"
        };
        if args == ["remote", "-v"] {
            println!("origin {remote} (fetch)");
            return;
        }
        if args == ["remote", "get-url", "origin"] {
            println!("{remote}");
            return;
        }
        if args == ["config", "--get-regexp", r"^remote\..*\.gh-resolved$"] {
            println!("remote.origin.gh-resolved base");
            return;
        }
        if args == ["config", "--get", "branch.child.remote"] {
            println!("origin");
            return;
        }
        if stage == "origin-output" && args == ["auth", "token"] {
            if folder.join("retry").exists() {
                std::fs::write(folder.join("origin-retried"), b"called").unwrap();
            } else {
                let _helper = std::process::Command::new(&exe)
                    .arg("hold-output")
                    .spawn()
                    .unwrap();
            }
            std::process::exit(1);
        }
        if stage == "github-output" && args == ["auth", "token", "--hostname", "github.com"] {
            if folder.join("retry").exists() {
                std::fs::write(folder.join("github-retried"), b"called").unwrap();
                std::process::exit(1);
            }
            let mut parent = std::net::TcpStream::connect(
                std::fs::read_to_string(folder.join("child-address")).unwrap(),
            )
            .unwrap();
            parent.write_all(&std::process::id().to_le_bytes()).unwrap();
            parent.read_exact(&mut [0]).unwrap();
            let _helper = std::process::Command::new(&exe)
                .arg("hold-output")
                .spawn()
                .unwrap();
            println!("offline-fixture-token");
            return;
        }
        if args == ["auth", "token", "--hostname", "github.com"]
            || args == ["auth", "token"]
            || (stage.ends_with("-output") && args == ["hold-output"])
        {
            let mut socket = std::net::TcpStream::connect(
                std::fs::read_to_string(folder.join("child-address")).unwrap(),
            )
            .unwrap();
            socket.write_all(b"started").unwrap();
            let mut release = [0];
            socket.read_exact(&mut release).unwrap();
            assert_eq!(&release, b"p");
            socket.write_all(b"alive").unwrap();
            socket.read_exact(&mut release).unwrap();
        }
        std::process::exit(1);
    }
    if matches!(
        stage.as_str(),
        "gitlab-list"
            | "gitlab-output"
            | "gitlab-head-url-output"
            | "gitlab-ancestry-output"
            | "azure-list"
            | "azure-output"
    ) {
        let azure = stage.starts_with("azure-");
        let remote = if azure {
            "https://dev.azure.com/fixture/project/_git/repository"
        } else {
            "https://gitlab.com/fixture/repository.git"
        };
        if args == ["remote", "-v"] {
            println!("origin {remote} (fetch)");
            return;
        }
        let ancestry = stage == "gitlab-ancestry-output";
        if ancestry && args == ["rev-parse", "--verify", "--quiet", "refs/heads/child"] {
            println!("local");
            return;
        }
        if ancestry
            && args
                == [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "refs/remotes/origin/child",
                ]
        {
            println!("remote");
            return;
        }
        let remote_url = args == ["remote", "get-url", "origin"];
        if (stage == "gitlab-head-url-output" && remote_url)
            || (ancestry && args == ["merge-base", "--is-ancestor", "remote", "local"])
        {
            match std::fs::read_to_string(folder.join("retry")).as_deref() {
                Ok("denied") => std::process::exit(if ancestry { 128 } else { 1 }),
                Ok(_) => {}
                Err(_) => {
                    let mut parent = std::net::TcpStream::connect(
                        std::fs::read_to_string(folder.join("child-address")).unwrap(),
                    )
                    .unwrap();
                    parent.write_all(&std::process::id().to_le_bytes()).unwrap();
                    let _child = std::process::Command::new(&exe)
                        .arg("hold-output")
                        .spawn()
                        .unwrap();
                    parent.read_exact(&mut [0]).unwrap();
                }
            }
            if ancestry {
                return;
            }
        }
        if remote_url {
            println!("{remote}");
            return;
        }
        if args == ["config", "--get", "branch.child.remote"] {
            println!("origin");
            return;
        }
        let listing = if azure { "repos" } else { "mr" };
        if stage.ends_with("-output") && args.first().is_some_and(|arg| arg == listing) {
            if azure {
                assert_eq!(&args[..3], ["repos", "pr", "list"]);
                assert!(args.iter().any(|arg| arg == "--source-branch=child"));
                assert_eq!(
                    &args[args.len() - 3..],
                    ["--only-show-errors", "--output", "json"]
                );
            }
            match std::fs::read_to_string(folder.join("retry")).as_deref() {
                Ok("denied") => {
                    eprintln!(
                        "{}",
                        if azure {
                            "please run az login"
                        } else {
                            "authentication failed"
                        }
                    );
                    std::process::exit(1);
                }
                Ok(_) => {}
                Err(_) => {
                    let _child = std::process::Command::new(&exe)
                        .arg("hold-output")
                        .spawn()
                        .unwrap();
                }
            }
            println!("[]");
            return;
        }
        if args
            .first()
            .is_some_and(|arg| matches!(arg.as_str(), "mr" | "repos" | "hold-output"))
        {
            let mut socket =
                std::net::TcpStream::connect(std::fs::read_to_string("child-address").unwrap())
                    .unwrap();
            socket.write_all(b"started").unwrap();
            let mut release = [0];
            socket.read_exact(&mut release).unwrap();
            assert_eq!(&release, b"p");
            socket.write_all(b"alive").unwrap();
            socket.read_exact(&mut release).unwrap();
            println!("[]");
            return;
        }
        std::process::exit(1);
    }
    if stage.starts_with("published-") {
        if args == ["remote", "-v"] {
            println!("origin https://github.com/fixture/repository.git (fetch)");
            return;
        }
        if args == ["config", "--get-regexp", r"^remote\..*\.gh-resolved$"] {
            println!("remote.origin.gh-resolved base");
            return;
        }
        if args == ["remote", "get-url", "origin"] {
            println!("https://github.com/fixture/repository.git");
            return;
        }
        if args == ["for-each-ref", "--count=1", "refs/remotes"] {
            println!("refs/remotes/origin/other");
            return;
        }
        if args == ["rev-parse", "--verify", "--quiet", "refs/heads/child"] {
            if stage != "published-local" {
                println!("local");
                return;
            }
        } else if args
            == [
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/remotes/origin/child",
            ]
        {
            if stage != "published-remote" {
                println!("remote");
                return;
            }
        } else if args != ["merge-base", "--is-ancestor", "remote", "local"] {
            std::process::exit(1);
        }
        let mut socket =
            std::net::TcpStream::connect(std::fs::read_to_string("child-address").unwrap())
                .unwrap();
        socket.write_all(b"started").unwrap();
        let mut release = [0];
        socket.read_exact(&mut release).unwrap();
        assert_eq!(&release, b"p");
        socket.write_all(b"alive").unwrap();
        socket.read_exact(&mut release).unwrap();
        // No published branch is found after the controlled probe completes.
        std::process::exit(1);
    }
    if stage.starts_with("unpublished-") {
        if args == ["config", "--get", "branch.child.remote"] {
            let marker = std::path::Path::new("head-read");
            if stage != "unpublished-remote" || !marker.exists() {
                std::fs::write(marker, b"").unwrap();
                println!("origin");
                return;
            }
        } else if args == ["config", "--get", "branch.child.merge"] {
            if stage != "unpublished-merge" {
                std::process::exit(1);
            }
        } else if args == ["for-each-ref", "--count=1", "refs/remotes"] {
            if stage != "unpublished-refs" {
                println!("refs/remotes/origin/other");
                return;
            }
        } else if args == ["remote", "get-url", "origin"] {
            println!("https://github.com/fixture/repository.git");
            return;
        } else if args != ["remote", "-v"]
            && args != ["config", "--get-regexp", r"^remote\..*\.gh-resolved$"]
        {
            std::process::exit(1);
        }
    }
    if args == ["remote", "-v"] {
        let marker = std::path::Path::new("remote-read");
        if stage != "remote" || !marker.exists() {
            std::fs::write(marker, b"").unwrap();
            println!("origin https://github.com/fixture/repository.git (fetch)");
            return;
        }
    } else if stage.starts_with("unpublished-") {
        if args == ["config", "--get-regexp", r"^remote\..*\.gh-resolved$"] {
            println!("remote.origin.gh-resolved base");
            return;
        }
    } else if args == ["config", "--get-regexp", r"^remote\..*\.gh-resolved$"] {
        if matches!(
            stage.as_str(),
            "head" | "base" | "legacy-base" | "head-url" | "tracking"
        ) {
            println!("remote.origin.gh-resolved base");
            return;
        }
        if stage != "config" {
            std::process::exit(1);
        }
    } else if matches!(stage.as_str(), "head-url" | "tracking")
        && args == ["config", "--get", "branch.child.remote"]
    {
        println!("origin");
        return;
    } else if matches!(stage.as_str(), "head-url" | "tracking")
        && args == ["config", "--get", "branch.child.t3-merge-base"]
    {
        println!("other");
        return;
    } else if stage == "tracking" && args == ["remote", "get-url", "origin"] {
        println!("https://github.com/fixture/repository.git");
        return;
    } else if stage == "tracking"
        && args
            == [
                "for-each-ref",
                "--format=%(refname)",
                "refs/remotes/origin/child",
            ]
    {
    } else if stage == "head-url" && args == ["remote", "get-url", "origin"] {
        let marker = std::path::Path::new("url-read");
        if marker.exists() {
            println!("https://github.com/fixture/repository.git");
            return;
        }
        std::fs::write(marker, b"").unwrap();
    } else if stage == "head" && args == ["for-each-ref", "--count=1", "refs/remotes"] {
        println!("refs/remotes/origin/other");
        return;
    } else if stage == "head" && args == ["config", "--get", "branch.child.remote"] {
        let marker = std::path::Path::new("head-read");
        if marker.exists() {
            println!(".");
            return;
        }
        std::fs::write(marker, b"").unwrap();
    } else if matches!(stage.as_str(), "base" | "legacy-base")
        && args == ["config", "--get", "branch.child.remote"]
    {
        println!("origin");
        return;
    } else if (stage == "base" && args == ["config", "--get", "branch.child.t3-merge-base"])
        || (stage == "legacy-base" && args == ["config", "--get", "branch.child.gh-merge-base"])
    {
    } else {
        std::process::exit(1);
    }
    let mut socket =
        std::net::TcpStream::connect(std::fs::read_to_string("child-address").unwrap()).unwrap();
    socket.write_all(b"started").unwrap();
    let mut release = [0];
    socket.read_exact(&mut release).unwrap();
    assert_eq!(&release, b"p");
    socket.write_all(b"alive").unwrap();
    socket.read_exact(&mut release).unwrap();
    if stage == "unpublished-refs" {
        println!("refs/remotes/origin/other");
    } else if stage == "head-url" {
        println!("https://github.com/fixture/repository.git");
    } else if stage == "config" {
        println!("remote.origin.gh-resolved invalid");
    } else if stage == "head" {
        println!(".");
    } else if matches!(stage.as_str(), "base" | "legacy-base") {
        println!("other");
    }
}
