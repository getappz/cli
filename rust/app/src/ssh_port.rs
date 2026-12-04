use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::process::ExitCode;

fn available(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    // On macOS a wildcard listener can coexist with the loopback bind.
    #[cfg(target_os = "macos")]
    {
        use std::{net::TcpStream, time::Duration};
        if TcpListener::bind(address).is_err() {
            return false;
        }
        return match TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
            Ok(_) => false,
            Err(error) => !matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
        };
    }
    #[cfg(not(target_os = "macos"))]
    TcpListener::bind(address).is_ok()
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let [helper, action, file, default, window] = args else {
        return None;
    };
    if helper != "__ssh-helper" || action != "pick-port" || file.to_str()?.starts_with('-') {
        return None;
    }
    let default: u16 = default.to_str()?.parse().ok()?;
    let window: u32 = window.to_str()?.parse().ok()?;
    let saved = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    // Match the launcher's decimal parseInt for existing port files.
    let text = saved.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = unsigned.bytes().take_while(u8::is_ascii_digit).count();
    let start = if digits == 0 {
        default
    } else {
        if text.starts_with('-') && unsigned[..digits].bytes().any(|b| b != b'0') {
            return None;
        }
        unsigned[..digits].parse().ok()?
    };
    let port = (start..=u16::MAX)
        .take(window as usize)
        .find(|port| available(*port));
    Some(match port {
        Some(port) => {
            print!("{port}");
            ExitCode::SUCCESS
        }
        None => ExitCode::FAILURE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_occupied_only_candidate_fails() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!available(port));
    }
}
