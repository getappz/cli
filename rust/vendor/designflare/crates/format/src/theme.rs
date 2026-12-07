//! Terminal theme colors and status icons (port of `lib/formatters/theme.ts`).
//!
//! Colors are the ANSI 16-color palette, so the user's terminal theme remaps them and they stay
//! legible on light and dark backgrounds. Each function wraps text the way chalk does: a
//! nested close code is replaced by this color's open code, and every line is wrapped on its own.

pub(super) fn paint(open: u8, close: u8, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let (open, close) = (format!("\x1b[{open}m"), format!("\x1b[{close}m"));
    let text = text.replace(&close, &open);
    let mut wrapped = String::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find('\n') {
        let (line, tail) = rest.split_at(i);
        let (line, cr) = line.strip_suffix('\r').map_or((line, ""), |l| (l, "\r"));
        wrapped.push_str(&format!("{line}{close}{cr}\n{open}"));
        rest = &tail[1..];
    }
    wrapped.push_str(rest);
    format!("{open}{wrapped}{close}")
}

/// Semantic colors; each is `color::success("done")`.
pub mod color {
    use super::paint;

    /// Completed steps, high confidence.
    pub fn success(text: &str) -> String {
        paint(32, 39, text)
    }
    /// Recoverable issues, medium confidence.
    pub fn warning(text: &str) -> String {
        paint(33, 39, text)
    }
    /// Failures.
    pub fn error(text: &str) -> String {
        paint(31, 39, text)
    }
    /// Links, file paths, context labels.
    pub fn info(text: &str) -> String {
        paint(36, 39, text)
    }
    /// Summary line, special highlights.
    pub fn accent(text: &str) -> String {
        paint(35, 39, text)
    }
    /// Section titles.
    pub fn heading(text: &str) -> String {
        paint(1, 22, text)
    }
    /// Low confidence, secondary text.
    pub fn muted(text: &str) -> String {
        paint(90, 39, text)
    }
    /// Tree lines, metadata.
    pub fn faint(text: &str) -> String {
        paint(2, 22, text)
    }
}

/// Canonical status icons, all single display-column on every terminal.
pub mod icon {
    pub const SUCCESS: &str = "\u{2713}";
    pub const WARNING: &str = "!";
    pub const ERROR: &str = "\u{2717}";
    pub const INFO: &str = "i";
    pub const ARROW: &str = "\u{2192}";
    pub const BULLET: &str = "\u{25cf}";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_like_chalk() {
        assert_eq!(color::success("ok"), "\x1b[32mok\x1b[39m");
        assert_eq!(color::heading(""), "");
        assert_eq!(color::muted("a\nb"), "\x1b[90ma\x1b[39m\n\x1b[90mb\x1b[39m");
        assert_eq!(
            color::error(&format!("a{}b", color::info("x"))),
            "\x1b[31ma\x1b[36mx\x1b[31mb\x1b[39m"
        );
        assert_eq!(icon::SUCCESS, "✓");
    }
}
