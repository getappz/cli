#![forbid(unsafe_code)]

use icu_properties::{
    CodePointMapData, CodePointSetData,
    props::{
        DefaultIgnorableCodePoint, Emoji, EmojiModifierBase, ExtendedPictographic, GeneralCategory,
    },
};
use std::fmt::Write as _;

#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    pub text: String,
    pub named: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Scan {
    pub parts: Vec<Part>,
    pub tail: Vec<Part>,
    pub hidden_length: usize,
}

#[derive(Clone, Copy)]
pub(super) struct Limit {
    pub length: f64,
    pub named_runs: usize,
    pub tail_length: f64,
    pub tail_named_runs: usize,
}

impl Default for Limit {
    fn default() -> Self {
        Self {
            length: 100_000.0,
            named_runs: 2_000,
            tail_length: 4_000.0,
            tail_named_runs: 200,
        }
    }
}

struct Span {
    start: usize,
    part: Part,
}

fn undrawn(c: char) -> bool {
    matches!(c, '\0'..='\u{0008}' | '\u{000b}'..='\u{001f}' | '\u{007f}'..='\u{009f}')
        || (c >= '\u{00a0}'
            && (CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(c)
                || matches!(
                    CodePointMapData::<GeneralCategory>::new().get(c),
                    GeneralCategory::LineSeparator
                        | GeneralCategory::ParagraphSeparator
                        | GeneralCategory::Format
                )))
}

fn skin_tone(c: char) -> bool {
    ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
}

fn picture(c: char) -> bool {
    !skin_tone(c)
        && CodePointSetData::new::<ExtendedPictographic>().contains(c)
        && CodePointSetData::new::<Emoji>().contains(c)
}

fn inside_emoji(text: &str, at: usize, c: char) -> bool {
    const JOINER: char = '\u{200d}';
    const TEXT_SELECTOR: char = '\u{fe0e}';
    const EMOJI_SELECTOR: char = '\u{fe0f}';
    if !matches!(c, JOINER | TEXT_SELECTOR | EMOJI_SELECTOR) {
        return false;
    }
    let mut previous = text[..at].chars().rev();
    let Some(before) = previous.next() else {
        return false;
    };
    let after = text[at + c.len_utf8()..].chars().next();
    if c != JOINER {
        return picture(before)
            || (c == EMOJI_SELECTOR
                && (before.is_ascii_digit() || matches!(before, '#' | '*'))
                && after == Some('\u{20e3}'));
    }
    if !after.is_some_and(picture) {
        return false;
    }
    picture(before)
        || previous.next().is_some_and(|base| {
            (before == EMOJI_SELECTOR && picture(base))
                || (skin_tone(before)
                    && CodePointSetData::new::<EmojiModifierBase>().contains(base))
        })
}

fn push_plain(parts: &mut Vec<Span>, text: &str, start: usize, end: usize) {
    if start < end {
        parts.push(Span {
            start,
            part: Part {
                text: text[start..end].to_owned(),
                named: false,
            },
        });
    }
}

fn scan_runs(text: &str, max_runs: usize) -> (Vec<Span>, usize) {
    let mut parts = Vec::<Span>::new();
    let mut stop = text.len();
    let mut end = 0;
    let mut runs = 0;
    for (index, c) in text.char_indices() {
        if !undrawn(c) || inside_emoji(text, index, c) {
            continue;
        }
        if index != end || parts.is_empty() {
            if runs == max_runs {
                stop = index;
                break;
            }
            push_plain(&mut parts, text, end, index);
            parts.push(Span {
                start: index,
                part: Part {
                    text: String::new(),
                    named: true,
                },
            });
            runs += 1;
        }
        if let Some(last) = parts.last_mut() {
            let name = &mut last.part.text;
            match c {
                '\r' => name.push_str("\\r"),
                '\u{0008}' => name.push_str("\\b"),
                '\u{001b}' => name.push_str("\\e"),
                _ => {
                    let _ = write!(name, "U+{:04X}", u32::from(c));
                }
            }
        }
        end = index + c.len_utf8();
    }
    push_plain(&mut parts, text, end, stop);
    (parts, stop)
}

fn prefix_at_most(text: &str, mut units: usize) -> &str {
    for (index, c) in text.char_indices() {
        if units < c.len_utf16() {
            return &text[..index];
        }
        units -= c.len_utf16();
    }
    text
}

fn suffix_at_most(text: &str, mut units: usize) -> (&str, bool) {
    for (index, c) in text.char_indices().rev() {
        if units < c.len_utf16() {
            return (&text[index + c.len_utf8()..], units > 0);
        }
        units -= c.len_utf16();
    }
    (text, false)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn approval_text_parts(text: &str) -> Scan {
    with_limit(text, Limit::default()).0
}

// The bridge forwards JavaScript numbers, including a fractional limit. The desktop uses whole units.
pub(super) fn with_limit(text: &str, limit: Limit) -> (Scan, usize, usize, f64) {
    let length = utf16_len(text);
    let len = length as f64;
    let tail_capacity = if limit.tail_length.is_nan() || limit.length.is_nan() {
        f64::NAN
    } else {
        limit.tail_length.min(limit.length).max(0.0)
    };
    let prefix_limit = if len > limit.length {
        limit.length - tail_capacity
    } else {
        len
    };
    let prefix = if prefix_limit < len {
        prefix_at_most(text, prefix_limit as usize)
    } else {
        text
    };
    let (head, stop) = scan_runs(prefix, limit.named_runs);
    let shown = if stop == text.len() {
        length
    } else {
        utf16_len(&prefix[..stop])
    };
    let mut parts: Vec<_> = head.into_iter().map(|span| span.part).collect();
    if shown == length {
        return (
            Scan {
                parts,
                tail: vec![],
                hidden_length: 0,
            },
            shown,
            length,
            0.0,
        );
    }

    let mut start = if tail_capacity.is_nan() {
        f64::NAN
    } else {
        (len - tail_capacity).max(shown as f64)
    };
    let (suffix, split) = suffix_at_most(text, length.saturating_sub(start as usize));
    if split {
        start += 1.0;
    }
    let (tail, stop) = scan_runs(suffix, usize::MAX);
    let first = tail
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, span)| span.part.named)
        .nth(limit.tail_named_runs)
        .map_or(0, |(index, _)| index + 1);
    start += utf16_len(&suffix[..tail.get(first).map_or(stop, |span| span.start)]) as f64;
    let hidden = start - shown as f64;
    let mut tail: Vec<_> = tail.into_iter().skip(first).map(|span| span.part).collect();
    let shown = if hidden == 0.0 {
        parts.append(&mut tail);
        length
    } else {
        shown
    };
    (
        Scan {
            parts,
            tail,
            hidden_length: hidden as usize,
        },
        shown,
        length,
        hidden,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(parts: &[Part]) -> String {
        parts
            .iter()
            .map(|part| {
                if part.named {
                    format!("<{}>", part.text)
                } else {
                    part.text.clone()
                }
            })
            .collect()
    }

    #[test]
    fn names_hidden_characters_without_splitting_drawn_emoji() {
        let text = approval_text_parts("a\r\x1b\n👩‍💻 é‍x\u{202e}\u{e0072}");
        assert_eq!(
            describe(&text.parts),
            "a<\\r\\e>\n👩‍💻 é<U+200D>x<U+202EU+E0072>"
        );
        assert_eq!(text.hidden_length, 0);
    }

    #[test]
    fn tail_keeps_the_last_named_runs_and_adjusts_a_surrogate_cut() {
        let limit = Limit {
            length: 8.0,
            named_runs: 2,
            tail_length: 3.0,
            tail_named_runs: 1,
        };
        let (cut, shown, length, _) = with_limit("abcd👩\u{200d}💻", limit);
        assert_eq!((shown, cut.hidden_length, length), (4, 2, 9));
        assert_eq!(describe(&cut.tail), "<U+200D>💻");

        let (cut, _, _, _) = with_limit("abcdefg\ra\r", limit);
        assert_eq!(describe(&cut.parts), "abcde");
        assert_eq!(describe(&cut.tail), "a<\\r>");
        assert_eq!(cut.hidden_length, 3);
    }

    #[test]
    fn large_approval_keeps_the_actual_end_and_names_its_format_characters() {
        let text = format!("start {}\nend\u{202e}", "a".repeat(101_000));
        let approval = approval_text_parts(&text);
        assert!(approval.parts[0].text.starts_with("start "));
        assert!(describe(&approval.tail).ends_with("\nend<U+202E>"));
        assert_eq!(approval.hidden_length, utf16_len(&text) - 100_000);
    }
}
