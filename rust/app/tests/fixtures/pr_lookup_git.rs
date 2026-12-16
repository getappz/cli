use std::io::{Read, Write};

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let stage = std::fs::read_to_string("blocked-stage").unwrap();
    if args == ["remote", "-v"] {
        let marker = std::path::Path::new("remote-read");
        if stage != "remote" || !marker.exists() {
            std::fs::write(marker, b"").unwrap();
            println!("origin https://github.com/fixture/repository.git (fetch)");
            return;
        }
    } else if args == ["config", "--get-regexp", r"^remote\..*\.gh-resolved$"] {
        if stage == "head" {
            println!("remote.origin.gh-resolved base");
            return;
        }
        if stage != "config" {
            std::process::exit(1);
        }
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
    if stage == "config" {
        println!("remote.origin.gh-resolved invalid");
    } else if stage == "head" {
        println!(".");
    }
}
