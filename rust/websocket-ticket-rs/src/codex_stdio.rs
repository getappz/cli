#[cfg(feature = "node")]
use napi_derive::napi;

#[cfg_attr(feature = "node", napi(object))]
#[derive(Default)]
pub struct Frames {
    pub lines: Vec<String>,
    pub overflow: bool,
}

#[cfg_attr(feature = "node", napi)]
pub struct CodexStdioFramer {
    limit: usize,
    line: String,
    partial_utf8: Vec<u8>,
    start: bool,
}

impl CodexStdioFramer {
    pub fn new(limit: u32) -> Self {
        Self {
            limit: limit as usize,
            line: String::new(),
            partial_utf8: Vec::new(),
            start: true,
        }
    }

    fn text(&mut self, mut s: &str, frames: &mut Frames) {
        if self.start && !s.is_empty() {
            s = s.strip_prefix('\u{feff}').unwrap_or(s);
            self.start = false;
        }
        for part in s.split_inclusive('\n') {
            let fragment = part.strip_suffix('\n').unwrap_or(part);
            if fragment.len() > self.limit - self.line.len() {
                self.line.clear();
                frames.overflow = true;
                return;
            }
            self.line.push_str(fragment);
            if part.ends_with('\n') {
                if self.line.ends_with('\r') {
                    self.line.pop();
                }
                frames.lines.push(std::mem::take(&mut self.line));
            }
        }
    }

    pub fn decode(&mut self, bytes: &[u8], end: bool) -> Frames {
        let mut frames = Frames::default();
        let mut joined;
        let mut bytes = if self.partial_utf8.is_empty() {
            bytes
        } else {
            joined = std::mem::take(&mut self.partial_utf8);
            joined.extend_from_slice(bytes);
            &joined
        };
        while !bytes.is_empty() && !frames.overflow {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    self.text(text, &mut frames);
                    break;
                }
                Err(error) => {
                    let (valid, rest) = bytes.split_at(error.valid_up_to());
                    self.text(std::str::from_utf8(valid).unwrap(), &mut frames);
                    if frames.overflow {
                        break;
                    }
                    if let Some(length) = error.error_len() {
                        self.text("�", &mut frames);
                        bytes = &rest[length..];
                    } else {
                        if end {
                            self.text("�", &mut frames);
                        } else {
                            self.partial_utf8.extend_from_slice(rest);
                        }
                        break;
                    }
                }
            }
        }
        if end && !frames.overflow {
            frames.lines.push(std::mem::take(&mut self.line));
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_utf8_bom_newlines_and_eof() {
        let data = "\u{feff}one\r\n🐟\n\nlast\r".as_bytes();
        for width in 1..=data.len() {
            let mut framer = CodexStdioFramer::new(18);
            let mut lines = Vec::new();
            for chunk in data.chunks(width) {
                lines.extend(framer.decode(chunk, false).lines);
            }
            lines.extend(framer.decode(&[], true).lines);
            assert_eq!(lines, ["one", "🐟", "", "last\r"]);
        }
    }

    #[test]
    fn malformed_and_truncated_utf8_count_as_replacement_text() {
        let mut framer = CodexStdioFramer::new(3);
        assert!(framer.decode(b"ok\n\xff\nx\xf0", false).lines == ["ok", "�"]);
        assert!(framer.decode(&[], true).overflow);
        let mut framer = CodexStdioFramer::new(3);
        let frames = framer.decode(b"ok\nlong\na\n", false);
        assert_eq!(frames.lines, ["ok"]);
        assert!(frames.overflow);
    }
}

#[cfg(feature = "node")]
#[napi]
impl CodexStdioFramer {
    #[napi(constructor)]
    pub fn create(limit: u32) -> Self {
        Self::new(limit)
    }
    #[napi]
    pub fn push(&mut self, bytes: napi::bindgen_prelude::Uint8Array) -> Frames {
        self.decode(&bytes, false)
    }
    #[napi]
    pub fn finish(&mut self) -> Frames {
        self.decode(&[], true)
    }
}
