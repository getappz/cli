use regex::Regex;
use std::sync::LazyLock;
pub const OK: i32 = 0;
pub const DRIFT: i32 = 1;
pub const RUNTIME: i32 = 2;
pub const SYNC_FAILED: i32 = 3;
pub const ROBOTS_DENIED: i32 = 4;
pub const TIMEOUT: i32 = 67;
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ClassifiedError {
    pub code: &'static str,
    pub exit: i32,
}
pub fn classify_error(message: Option<&str>) -> ClassifiedError {
    static TIMEOUT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)Timeout|net::ERR_|ECONNREFUSED|ETIMEDOUT|ENOTFOUND|ERR_NAME_NOT_RESOLVED")
            .expect("constant regex")
    });
    if TIMEOUT_PATTERN.is_match(message.unwrap_or("")) {
        ClassifiedError {
            code: "NAVIGATION_TIMEOUT",
            exit: TIMEOUT,
        }
    } else {
        ClassifiedError {
            code: "EXTRACTION_FAILED",
            exit: RUNTIME,
        }
    }
}
