#![forbid(unsafe_code)]

/// The server caps each write at 65,536 UTF-16 units. Splitting on Rust chars
/// preserves surrogate pairs when pasted text straddles that boundary.
pub fn chunks(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut units = 0;
        let end = text
            .char_indices()
            .find_map(|(i, c)| {
                units += c.len_utf16();
                (units > 65536).then_some(i)
            })
            .unwrap_or(text.len());
        let (chunk, rest) = text.split_at(end);
        text = rest;
        Some(chunk)
    })
}

pub fn chunk_terminal_write(data: String) -> Result<Vec<String>, String> {
    Ok(chunks(&data).map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn astral_character_moves_whole_to_next_write() {
        let prefix = "a".repeat(65535);
        let paste = format!("{prefix}😀b");
        assert_eq!(chunks(&paste).collect::<Vec<_>>(), [prefix.as_str(), "😀b"]);
    }
}
