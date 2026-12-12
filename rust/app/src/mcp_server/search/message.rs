//! Message grading and snippets, ported from `messageMatcher` and `buildSearchSnippet`.
//! Offsets are UTF-16 units, as in Node.

use super::palette::{
    alphanumeric, combining_accent, exact_query, find, fold_in_place, has_cjk_word, mark_class,
    marks_continue_word, space, symbol, unit, units, unwrap_query, word_start,
};
use regex::Regex;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

const MID_WORD: f64 = 0.3;
const PREFIX: f64 = 0.8;
const PHRASE_BONUS: f64 = 0.25;
const NEAR_BONUS: f64 = 0.1;
const NEAR_SPAN: usize = 60;
/// A token shorter than this must start a word: "fts" is not in "drafts".
const WORD_START_LENGTH: usize = 4;
/// The most whitespace between two words of an exact query.
pub(super) const EXACT_PHRASE_GAP: usize = 16;
/// The most decomposed accents on the last letter of a phrase's word.
pub(super) const PHRASE_WORD_ACCENTS: usize = 3;
/// The separate accents the server's index drops.
pub(super) const DROPPED_ACCENTS: &str = "\u{300}\u{301}\u{302}\u{303}\u{304}\u{306}\u{307}\u{308}\u{309}\u{30a}\u{30b}\u{30c}\u{30f}\u{311}\u{31b}\u{323}\u{324}\u{325}\u{326}\u{327}\u{328}\u{32d}\u{32e}\u{330}\u{331}";

pub(super) struct Tokens {
    /// Every token that must be searched for.
    pub long: Vec<String>,
    /// Tokens that only narrow hits.
    pub short: Vec<String>,
    /// Every token, in the order typed.
    pub words: Vec<String>,
    pub exact: bool,
}

pub(super) fn tokens(query: &str) -> Tokens {
    let words: Vec<String> = unwrap_query(query)
        .replace(['‘', '’'], "'")
        .nfc()
        .collect::<String>()
        .to_lowercase()
        .split(space)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect();
    let searchable = |token: &&String| {
        let length = token.chars().count();
        length >= 3 || length == 2 && has_cjk_word(token)
    };
    let (long, short) = words.iter().partition::<Vec<_>, _>(searchable);
    Tokens {
        long: long.into_iter().cloned().collect(),
        short: short.into_iter().cloned().collect(),
        exact: exact_query(query),
        words,
    }
}

fn code(text: &[u16], index: usize) -> Option<char> {
    text.get(index).map(|&c| unit(c))
}

fn is_alphanumeric(text: &[u16], index: usize) -> bool {
    code(text, index).is_some_and(alphanumeric)
}

fn is_accent(text: &[u16], index: usize) -> bool {
    code(text, index).is_some_and(combining_accent)
}

fn dropped_accent(text: &[u16], index: usize) -> bool {
    code(text, index).is_some_and(|c| DROPPED_ACCENTS.contains(c))
}

fn skip_accents(text: &[u16], mut from: usize) -> usize {
    while is_accent(text, from) {
        from += 1;
    }
    from
}

fn starts_word_at(text: &[u16], index: usize) -> bool {
    let Some(character) = code(text, index) else {
        return true;
    };
    // A token that opens with punctuation (such as ".ts") brings its own boundary.
    if !alphanumeric(character) && !symbol(character) {
        return true;
    }
    word_start(
        index.checked_sub(2).and_then(|at| code(text, at)),
        index.checked_sub(1).and_then(|at| code(text, at)),
        character,
        code(text, skip_accents(text, index + 1)),
    )
}

/// Decomposed accents belong to the letter before them: "cafe" does not end a word in "Caféteria".
fn ends_word_at(text: &[u16], end: usize) -> bool {
    let accent_before = end > 0 && is_accent(text, end - 1);
    if !is_accent(text, end) && !accent_before {
        return end >= text.len()
            || !marks_continue_word(text, end)
                && (!is_alphanumeric(text, end) || starts_word_at(text, end));
    }
    let mut start = end;
    while start > 0 && is_accent(text, start - 1) {
        start -= 1;
    }
    let after = skip_accents(text, end);
    let Some(next) = code(text, after) else {
        return true;
    };
    if marks_continue_word(text, after) {
        return false;
    }
    !alphanumeric(next)
        || word_start(
            start.checked_sub(2).and_then(|at| code(text, at)),
            start.checked_sub(1).and_then(|at| code(text, at)),
            next,
            code(text, after + 1),
        )
}

fn step(searched: &[u16], index: usize) -> usize {
    let pair = (0xd800..0xdc00).contains(&searched[index])
        && searched
            .get(index + 1)
            .is_some_and(|c| (0xdc00..0xe000).contains(c));
    if pair { 2 } else { 1 }
}

/// Where `word` ends at `at`, also reading dropped accents on its letters.
fn accented_end(searched: &[u16], word: &[u16], at: usize) -> Option<usize> {
    let mut end = at;
    for (index, &expected) in word.iter().enumerate() {
        if index > 0 && is_alphanumeric(searched, end - 1) {
            while searched.get(end) != Some(&expected) && dropped_accent(searched, end) {
                end += 1;
            }
        }
        if searched.get(end) != Some(&expected) {
            return None;
        }
        end += 1;
    }
    Some(end)
}

enum Needle {
    Plain(Vec<u16>),
    Accented(Vec<u16>),
}

fn hits(searched: &[u16], needle: &Needle) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    match needle {
        Needle::Plain(word) => {
            let mut from = 0;
            while let Some(index) = find(searched, word, from) {
                found.push((index, index + word.len()));
                from = index + 1;
            }
        }
        Needle::Accented(word) => {
            let mut index = 0;
            while index < searched.len() {
                if let Some(end) = accented_end(searched, word, index) {
                    found.push((index, end));
                    index += step(searched, index);
                } else {
                    index += 1;
                }
            }
        }
    }
    found
}

struct Found {
    at: Vec<usize>,
    quality: f64,
}

/// Where `needle` best sits: as a whole word, else a word start, else inside a word.
fn best_hits(text: &[u16], searched: &[u16], needle: &Needle, first_only: bool) -> Option<Found> {
    let mut found = Found {
        at: Vec::new(),
        quality: 0.0,
    };
    // The letters-and-digits run around the last hit, and whether it reads as a hex ID.
    let (mut run_start, mut run_end, mut hex) = (0, 0, false);
    for (index, end) in hits(searched, needle) {
        if end > run_end {
            run_start = index;
            while run_start > 0 && is_alphanumeric(text, run_start - 1) {
                run_start -= 1;
            }
            run_end = end;
            while is_alphanumeric(text, run_end) {
                run_end += 1;
            }
            let run = &text[run_start..run_end];
            hex = run.len() >= 7
                && run
                    .iter()
                    .all(|&c| char::from_u32(c.into()).is_some_and(|c| c.is_ascii_hexdigit()))
                && run.iter().any(|&c| (0x30..=0x39).contains(&c));
        }
        // Hits past the start of a hex ID do not count: "cafe" in "7cafe52bb8".
        if hex && run_start < index {
            continue;
        }
        let quality = if !starts_word_at(text, index) {
            MID_WORD
        } else if ends_word_at(text, end) {
            1.0
        } else {
            PREFIX
        };
        if quality > found.quality {
            found = Found {
                at: vec![index],
                quality,
            };
            if first_only && quality == 1.0 {
                break;
            }
        } else if !first_only && quality == found.quality {
            found.at.push(index);
        }
    }
    (!found.at.is_empty()).then_some(found)
}

/// Where the phrase starting at `at` ends. An exact phrase leaves word boundaries to the caller.
fn phrase_end(searched: &[u16], words: &[Vec<u16>], exact: bool, at: usize) -> Option<usize> {
    if !exact && at > 0 && is_alphanumeric(searched, at - 1) {
        return None;
    }
    let mut end = at;
    for (position, word) in words.iter().enumerate() {
        if position > 0 {
            if is_alphanumeric(searched, end - 1) {
                let mut accents = 0;
                while accents < PHRASE_WORD_ACCENTS && is_accent(searched, end) {
                    end += 1;
                    accents += 1;
                }
            }
            let gap = if exact { EXACT_PHRASE_GAP } else { usize::MAX };
            let mut spaces = 0;
            while spaces < gap && code(searched, end).is_some_and(space) {
                end += 1;
                spaces += 1;
            }
            if spaces == 0 {
                return None;
            }
        }
        end = accented_end(searched, word, end)?;
    }
    if exact {
        if is_alphanumeric(searched, end - 1) {
            end = skip_accents(searched, end);
        }
    } else if is_alphanumeric(searched, skip_accents(searched, end)) {
        return None;
    }
    Some(end)
}

fn find_phrase(text: &[u16], searched: &[u16], words: &[Vec<u16>], exact: bool) -> Option<usize> {
    if words.len() < 2 || words.iter().any(Vec::is_empty) {
        return None;
    }
    (0..searched.len()).find(|&at| {
        phrase_end(searched, words, exact, at)
            .is_some_and(|end| starts_word_at(text, at) && ends_word_at(text, end))
    })
}

/// The start and length of the shortest stretch holding one place of each word.
fn shortest_span(places: &[Vec<usize>]) -> (usize, usize) {
    let mut hits: Vec<(usize, usize)> = places
        .iter()
        .enumerate()
        .flat_map(|(word, at)| at.iter().map(move |&index| (index, word)))
        .collect();
    hits.sort_by_key(|&(index, _)| index);
    let mut counts = vec![0_usize; places.len()];
    let (mut covered, mut left) = (0, 0);
    let mut best = (hits.first().map_or(0, |hit| hit.0), usize::MAX);
    for &(index, word) in &hits {
        counts[word] += 1;
        if counts[word] == 1 {
            covered += 1;
        }
        while covered == places.len() {
            let (first_index, first_word) = hits[left];
            if index - first_index < best.1 {
                best = (first_index, index - first_index);
            }
            counts[first_word] -= 1;
            if counts[first_word] == 0 {
                covered -= 1;
            }
            left += 1;
        }
    }
    best
}

struct Token {
    token: Vec<u16>,
    folded: Vec<u16>,
    non_ascii: bool,
    must_start_word: bool,
    /// Too short to search, so it only narrows and does not grade.
    grades: bool,
}

pub(super) struct Match {
    pub quality: f64,
    /// Where a snippet should start to show the match.
    pub offset: usize,
}

pub(super) struct Matcher {
    tokens: Vec<Token>,
    long: usize,
    short: usize,
    words: usize,
    exact: bool,
    phrase: Vec<Vec<u16>>,
    folded_phrase: Vec<Vec<u16>>,
    non_ascii: bool,
}

fn without_accents(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, '\u{300}'..='\u{36f}'))
        .collect()
}

fn straight(value: &[u16]) -> Vec<u16> {
    value
        .iter()
        .map(|&c| {
            if matches!(c, 0x2018 | 0x2019) {
                0x27
            } else {
                c
            }
        })
        .collect()
}

impl Matcher {
    pub(super) fn new(query: &str) -> Self {
        let Tokens {
            long,
            short,
            words,
            exact,
        } = tokens(query);
        let prepared = long
            .iter()
            .map(|token| (token, true))
            .chain(short.iter().map(|token| (token, false)))
            .map(|(token, grades)| Token {
                token: units(token),
                folded: units(&without_accents(&fold_in_place(token))),
                non_ascii: !token.is_ascii(),
                must_start_word: token.chars().count() < WORD_START_LENGTH,
                grades,
            })
            .collect();
        Self {
            tokens: prepared,
            long: long.len(),
            short: short.len(),
            words: words.len(),
            exact,
            phrase: words.iter().map(|word| units(word)).collect(),
            folded_phrase: words
                .iter()
                .map(|word| units(&without_accents(&fold_in_place(word))))
                .collect(),
            non_ascii: !query.is_ascii(),
        }
    }

    pub(super) fn grade(&self, text: &str) -> Option<Match> {
        let original = units(text);
        let lower = units(&text.to_lowercase());
        // "İ" lowercases to two units, which would shift every offset after it.
        let plain = if lower.len() == original.len() {
            lower
        } else {
            units(&fold_in_place(text))
        };
        let folded = LazyLock::new(move || units(&fold_in_place(text)));
        let non_ascii_text = !text.is_ascii();
        let accented = text.chars().any(|c| DROPPED_ACCENTS.contains(c));
        let first_only = self.tokens.len() == 1;
        let mut quality = 1.0_f64;
        let mut positions = Vec::new();
        for token in &self.tokens {
            let mut found = best_hits(
                &original,
                &plain,
                &Needle::Plain(token.token.clone()),
                first_only,
            );
            // Accents typed or left out: "cafe" finds "Café".
            if found.as_ref().is_none_or(|found| found.quality != 1.0)
                && !token.folded.is_empty()
                && (token.non_ascii || non_ascii_text)
            {
                let needle = if accented {
                    Needle::Accented(token.folded.clone())
                } else {
                    Needle::Plain(token.folded.clone())
                };
                let other = best_hits(&original, &folded, &needle, first_only);
                if let Some(other) = other
                    && found
                        .as_ref()
                        .is_none_or(|found| other.quality >= found.quality)
                {
                    found = Some(other);
                }
            }
            let found = found?;
            if found.quality == MID_WORD && token.must_start_word {
                return None;
            }
            if token.grades {
                quality = quality.min(found.quality);
            }
            positions.push(found.at);
        }
        let together =
            find_phrase(&original, &straight(&plain), &self.phrase, self.exact).or_else(|| {
                (self.non_ascii || non_ascii_text).then(|| {
                    find_phrase(
                        &original,
                        &straight(&folded),
                        &self.folded_phrase,
                        self.exact,
                    )
                })?
            });
        if let Some(offset) = together {
            return Some(Match {
                quality: quality + PHRASE_BONUS,
                offset,
            });
        }
        // An exact query matches only written together; a single word must be whole.
        if self.exact && (self.words > 1 || quality < 1.0) {
            return None;
        }
        let (start, length) = shortest_span(&positions);
        Some(Match {
            quality: if self.long > 1 && length <= NEAR_SPAN {
                quality + NEAR_BONUS
            } else {
                quality
            },
            offset: if self.short > 0 && self.long > 0 && length > NEAR_SPAN {
                shortest_span(&positions[..self.long]).0
            } else {
                start
            },
        })
    }
}

const SNIPPET_LENGTH: usize = 240;
const SNIPPET_LEAD: usize = 24;

/// ASCII, the Katakana block, and basic Han break between one another, except for CRLF.
fn simple_around(text: &[u16], index: usize) -> bool {
    let simple = |at: Option<usize>| {
        at.and_then(|at| text.get(at)).is_some_and(|&c| {
            c < 0x80 || (0x30a0..=0x30ff).contains(&c) || (0x4e00..=0x9fff).contains(&c)
        })
    };
    simple(index.checked_sub(1)) && simple(Some(index))
}

/// The grapheme cluster of `text` holding unit `index`, as `(start, end)`.
fn grapheme_at(text: &[u16], index: usize) -> Option<(usize, usize)> {
    let mut start = 0;
    for grapheme in String::from_utf16_lossy(text).graphemes(true) {
        let end = start + grapheme.encode_utf16().count();
        if index < end {
            return Some((start, end));
        }
        start = end;
    }
    None
}

/// Marks, joiners, presentation selectors and skin tones draw on the character before them.
fn attached(text: &[u16], at: usize) -> bool {
    char::decode_utf16(text[at..text.len().min(at + 2)].iter().copied())
        .next()
        .and_then(Result::ok)
        .is_some_and(|c| mark_class(c) || matches!(c, '\u{1f3fb}'..='\u{1f3ff}' | '\u{200d}'))
}

/// Up to 240 characters starting a few words before the match, cut between graphemes.
pub(super) fn snippet(value: &str, match_start: usize) -> String {
    let text = units(value);
    let match_start = match_start.min(text.len());
    let mut start = match_start.saturating_sub(SNIPPET_LEAD);
    let word_space = (start..match_start).find(|&at| space(unit(text[at])));
    if start > 0
        && let Some(at) = word_space
    {
        start = at + 1;
    }
    while start < match_start && ((0xdc00..0xe000).contains(&text[start]) || attached(&text, start))
    {
        start += 1;
    }
    if start > 0 && start < text.len() && !simple_around(&text, start) {
        // Start at a pair that resets flag pairing.
        let mut segment_start = start;
        while segment_start > 0 && !simple_around(&text, segment_start) {
            segment_start -= 1;
        }
        let segment_end = text.len().min(start + SNIPPET_LENGTH * 2);
        if let Some((from, to)) =
            grapheme_at(&text[segment_start..segment_end], start - segment_start)
            && from < start - segment_start
        {
            if segment_start + to <= match_start {
                start = segment_start + to;
            } else if match_start - (segment_start + from) <= SNIPPET_LEAD {
                start = segment_start + from;
            }
        }
    }
    let mut raw_end = text.len().min(start + SNIPPET_LENGTH * 2);
    if raw_end < text.len() {
        if text[raw_end - 1] == 0x0d && text[raw_end] == 0x0a {
            raw_end += 1;
        } else if !simple_around(&text, raw_end)
            && let Some((_, to)) = grapheme_at(
                &text[start..text.len().min(raw_end + SNIPPET_LENGTH)],
                raw_end - start - 1,
            )
        {
            raw_end = start + to;
        }
    }
    static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*|`+").unwrap());
    let raw = String::from_utf16_lossy(&text[start..raw_end]);
    let shown = units(
        &MARKS
            .replace_all(&raw, "")
            .split(space)
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
    );
    let mut end = shown.len().min(SNIPPET_LENGTH - 2);
    if end < shown.len() && !simple_around(&shown, end) {
        end = grapheme_at(&shown, end).map_or(end, |(from, _)| from);
    }
    let cut = end < shown.len() || raw_end < text.len();
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        String::from_utf16_lossy(&shown[..end]),
        if cut { "…" } else { "" }
    )
}

/// A link as its text, which is how a thread shows it.
pub(super) fn link_text(value: &str) -> std::borrow::Cow<'_, str> {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(!?\[)((?:[^\[\]\n]|\[[^\[\]\n]*\])*)(\]\((?:<(?:\\.|[^<>\\\n])*>|(?:\\\S|[^()\s\\]|\([^()\s]*\))*)(?:[ \t]+(?:"[^"\n]*"|'[^'\n]*'|\((?:\\.|[^()\\\n])*\)))?[ \t]*\))"#)
            .unwrap()
    });
    LINK.replace_all(value, "${2}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grades_and_cuts_like_node() {
        let grade = |query: &str, text: &str| Matcher::new(query).grade(text);
        assert_eq!(grade("fts", "drafts only").map(|m| m.offset), None);
        assert_eq!(
            grade("cafe open", "Café open").map(|m| m.quality),
            Some(1.25)
        );
        assert_eq!(grade("mode", "a model").map(|m| m.quality), Some(PREFIX));
        assert!(grade("cafe", "7cafe52bb8").is_none());
        assert!(grade("\"alpha beta\"", "beta alpha").is_none());
        // The cut moves past the first space before the match, else keeps 24 units of lead.
        assert_eq!(
            snippet(&format!("{} needle", "x".repeat(30)), 31),
            "…needle"
        );
        assert_eq!(
            snippet(&format!("{}needle", "x".repeat(30)), 30),
            format!("…{}needle", "x".repeat(24))
        );
        assert_eq!(
            link_text("see [the docs](https://a.test/x) now"),
            "see the docs now"
        );
    }
}
