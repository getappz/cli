use super::*;

pub(in crate::serve::attachments) fn from_file(file: &fs::File) -> Option<Value> {
    let mut bytes = Vec::new();
    Read::take(file, 256 * 1024).read_to_end(&mut bytes).ok()?;
    from_bytes(&bytes)
}

pub(super) fn from_bytes(b: &[u8]) -> Option<Value> {
    let le16 = |i| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?) as u32);
    let be32 = |i| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let (w, h) = if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.get(12..16) == Some(b"IHDR") {
        (be32(16)?, be32(20)?)
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        (le16(6)?, le16(8)?)
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        match b.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let n = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
                (1 + (n & 0x3fff), 1 + ((n >> 14) & 0x3fff))
            }
            b"VP8X" => {
                let size = |i| {
                    Some(1 + u32::from_le_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, 0]))
                };
                (size(24)?, size(27)?)
            }
            _ => return None,
        }
    } else if b.starts_with(&[0xff, 0xd8]) {
        jpeg(b)?
    } else {
        return None;
    };
    (w > 0 && h > 0).then(|| json!({"width":w,"height":h}))
}

fn jpeg(b: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    let mut frame = None;
    let mut rotated = false;
    while b.get(i) == Some(&0xff) {
        let marker = *b.get(i + 1)?;
        if marker == 0xff {
            i += 1;
            continue;
        }
        if matches!(marker, 0xd9 | 0xda) {
            break;
        }
        if marker == 1 || (0xd0..=0xd7).contains(&marker) {
            i += 2;
            continue;
        }
        let short = |at| Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?));
        let len = usize::from(short(i + 2)?);
        if len < 2 {
            break;
        }
        if (0xc0..=0xcf).contains(&marker)
            && !matches!(marker, 0xc4 | 0xc8 | 0xcc)
            && frame.is_none()
        {
            frame = Some((u32::from(short(i + 7)?), u32::from(short(i + 5)?)));
        }
        if marker == 0xe1
            && let Some(segment) = b.get(i + 4..i + 2 + len)
        {
            rotated |= exif_orientation(segment).is_some_and(|n| (5..=8).contains(&n));
        }
        i += 2 + len;
        if i >= b.len() {
            break;
        }
    }
    frame.map(|(w, h)| if rotated { (h, w) } else { (w, h) })
}

fn exif_orientation(segment: &[u8]) -> Option<u16> {
    let t = segment.strip_prefix(b"Exif\0\0")?;
    let little = match t.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |i| {
        let b = t.get(i..i + 2)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let offset = t.get(4..8)?.try_into().ok()?;
    let start = usize::try_from(if little {
        u32::from_le_bytes(offset)
    } else {
        u32::from_be_bytes(offset)
    })
    .ok()?;
    if start >= t.len() {
        return None;
    }
    for j in 0..usize::from(u16_at(start)?) {
        let i = start + 2 + j * 12;
        if u16_at(i)? == 0x112 {
            return u16_at(i + 8);
        }
    }
    None
}
