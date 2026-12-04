//! The Rust port of `packages/shared/src/gitPatchPath.ts`.

#![forbid(unsafe_code)]

/// Port of `quoteGitPatchPath` (`packages/shared/src/gitPatchPath.ts:35`).
pub fn quote_git_patch_path(path: String) -> Result<String, String> {
    let mut body = String::with_capacity(path.len());
    for character in path.chars() {
        let escape = match character {
            '"' => r#"\""#,
            '\\' => r"\\",
            '\x07' => r"\a",
            '\x08' => r"\b",
            '\t' => r"\t",
            '\n' => r"\n",
            '\x0b' => r"\v",
            '\x0c' => r"\f",
            '\r' => r"\r",
            '\0'..='\x1f' | '\x7f' => {
                body.push_str(&format!("\\{:03o}", u32::from(character)));
                continue;
            }
            _ => {
                body.push(character);
                continue;
            }
        };
        body.push_str(escape);
    }
    Ok(if body.len() == path.len() {
        path
    } else {
        format!("\"{body}\"")
    })
}

/// Port of `unquoteGitPatchPath` (`packages/shared/src/gitPatchPath.ts:103`).
pub fn unquote_git_patch_path(token: String) -> Result<String, String> {
    let body = token
        .strip_prefix('"')
        .and_then(|body| body.strip_suffix('"'))
        .unwrap_or(&token);
    if !body.contains('\\') {
        return Ok(body.to_owned());
    }

    let mut input = body.as_bytes();
    let mut decoded = Vec::with_capacity(input.len());
    while let Some((&byte, tail)) = input.split_first() {
        input = tail;
        if byte != b'\\' {
            decoded.push(byte);
            continue;
        }
        match input {
            [a @ b'0'..=b'7', b @ b'0'..=b'7', c @ b'0'..=b'7', rest @ ..] => {
                // JavaScript's Uint8Array keeps only the low byte of each octal escape.
                decoded.push(((a - b'0') << 6) | ((b - b'0') << 3) | (c - b'0'));
                input = rest;
            }
            [escaped, rest @ ..] => {
                decoded.push(match escaped {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    other => *other,
                });
                input = rest;
            }
            [] => decoded.push(b'\\'),
        }
    }
    Ok(String::from_utf8_lossy(&decoded).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_git_filename_escapes() {
        let name = "a/\u{feff}café\t🚀\u{7f}.txt";
        let quoted = quote_git_patch_path(name.into()).unwrap();
        assert_eq!(quoted, "\"a/\u{feff}café\\t🚀\\177.txt\"");
        assert_eq!(unquote_git_patch_path(quoted).unwrap(), name);
        assert_eq!(
            unquote_git_patch_path(r"\357\273\277caf\303\251.txt".into()).unwrap(),
            "\u{feff}café.txt",
        );
    }
}
