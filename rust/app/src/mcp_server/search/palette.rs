//! Thread title ranking, ported from `packages/shared/src/paletteSearch.ts`.
//! Text is held as UTF-16 units so lengths and offsets agree with Node.

use regex::Regex;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

macro_rules! class {
    ($name:ident, $pattern:literal) => {
        pub(super) fn $name(character: char) -> bool {
            static PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
            PATTERN.is_match(character.encode_utf8(&mut [0; 4]))
        }
    };
}

class!(alphanumeric, r"[\p{L}\p{N}]");
class!(mark_class, r"\p{M}");
class!(spacing_or_nonspacing_mark, r"[\p{Mn}\p{Mc}]");
class!(lowercase, r"\p{Ll}");
class!(uppercase, r"\p{Lu}");
class!(digit, r"\p{N}");
class!(letter, r"\p{L}");
class!(symbol, r"\p{So}");

/// What JavaScript's `\s` matches.
pub(super) fn space(character: char) -> bool {
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{85}')
}

/// The character a lone unit tests as: half a surrogate pair is in no class.
pub(super) fn unit(value: u16) -> char {
    char::from_u32(value.into()).unwrap_or('\0')
}

pub(super) fn units(value: &str) -> Vec<u16> {
    value.encode_utf16().collect()
}

/// A decomposed accent stays in folded text.
pub(super) fn combining_accent(character: char) -> bool {
    matches!(character, '\u{300}'..='\u{36f}' | '\u{1ab0}'..='\u{1aff}'
        | '\u{1dc0}'..='\u{1dff}' | '\u{fe20}'..='\u{fe2f}')
}

fn spaceless(character: char) -> bool {
    matches!(character, '\u{e00}'..='\u{eff}' | '\u{1000}'..='\u{109f}' | '\u{1780}'..='\u{17ff}')
}

fn letter_mark(character: char) -> bool {
    !matches!(character, '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
        && spacing_or_nonspacing_mark(character)
}

fn cjk(character: char) -> bool {
    matches!(character, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}')
}

pub(super) fn has_cjk_word(token: &str) -> bool {
    token
        .chars()
        .any(|c| cjk(c) || matches!(c, '\u{ac00}'..='\u{d7af}'))
}

pub(super) fn marks_continue_word(text: &[u16], end: usize) -> bool {
    let character = unit(text[end]);
    letter_mark(character) && !combining_accent(character)
        || matches!(character, '\u{200c}' | '\u{200d}')
            && text.get(end + 1).is_some_and(|&c| alphanumeric(unit(c)))
}

fn continues_word(previous: char, character: char) -> bool {
    alphanumeric(previous)
        || letter_mark(previous) && alphanumeric(character) && !spaceless(character)
}

/// `None` is the start or end of the text.
pub(super) fn word_start(
    before_previous: Option<char>,
    previous: Option<char>,
    character: char,
    next: Option<char>,
) -> bool {
    let after_apostrophe = previous.is_some_and(|c| matches!(c, '\'' | '’'))
        && before_previous.is_some_and(alphanumeric);
    (alphanumeric(character) || symbol(character))
        && !after_apostrophe
        && previous.is_none_or(|previous| {
            !continues_word(previous, character)
                || lowercase(previous) && uppercase(character)
                || uppercase(previous) && uppercase(character) && next.is_some_and(lowercase)
                || digit(previous) != digit(character)
                || cjk(character)
        })
}

fn fold_character(character: char) -> char {
    let mut bytes = [0; 4];
    let mut folded = character
        .encode_utf8(&mut bytes)
        .nfkd()
        .filter(|&c| !mark_class(c))
        .flat_map(char::to_lowercase);
    let (Some(first), None) = (folded.next(), folded.next()) else {
        return character;
    };
    if first.len_utf16() != 1 {
        return character;
    }
    match first {
        'ς' => 'σ',
        '‘' | '’' => '\'',
        'ł' => 'l',
        'ø' => 'o',
        'đ' | 'ð' => 'd',
        'ħ' => 'h',
        'ı' => 'i',
        _ => first,
    }
}

/// Case and accents folded one UTF-16 unit at a time, so offsets still read from `text`.
pub(super) fn fold_in_place(text: &str) -> String {
    text.chars()
        .map(|c| {
            if ('\u{80}'..='\u{ffff}').contains(&c) {
                fold_character(c)
            } else {
                c
            }
        })
        .collect::<String>()
        .to_lowercase()
}

pub(super) struct Field {
    pub text: Vec<u16>,
    word_starts: Vec<bool>,
}

fn field(source: &str) -> Field {
    let characters: Vec<char> = source.chars().collect();
    let mut word_starts = vec![false; source.encode_utf16().count()];
    let (mut before_previous, mut previous) = (None, None);
    let (mut index, mut next_position) = (0, 0);
    for (position, &character) in characters.iter().enumerate() {
        if next_position <= position {
            next_position = position + 1;
            while characters
                .get(next_position)
                .is_some_and(|&c| combining_accent(c))
            {
                next_position += 1;
            }
        }
        if word_start(
            before_previous,
            previous,
            character,
            characters.get(next_position).copied(),
        ) {
            word_starts[index] = true;
        }
        if !combining_accent(character) || previous.is_none() {
            before_previous = previous;
            previous = Some(character);
        }
        index += character.len_utf16();
    }
    let text = units(&fold_in_place(source));
    word_starts.resize(text.len(), false);
    Field { text, word_starts }
}

fn double_quote(character: char) -> bool {
    matches!(character, '"' | '“' | '”')
}

/// Without the quotes and spaces around a query.
pub(super) fn unwrap_query(query: &str) -> &str {
    query.trim_matches(|c| double_quote(c) || matches!(c, '\'' | '`' | '‘' | '’') || space(c))
}

/// Double quotes around the whole query ask for its words together, as typed.
pub(super) fn exact_query(query: &str) -> bool {
    let trimmed = query.trim_matches(space);
    trimmed.encode_utf16().count() > 2
        && trimmed.starts_with(double_quote)
        && trimmed.ends_with(double_quote)
}

pub(super) fn fold_search_query(query: &str) -> String {
    let nfc: String = unwrap_query(query).nfc().collect();
    let words = fold_in_place(&nfc)
        .split(space)
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !words.is_empty() && exact_query(query) {
        format!("\"{words}\"")
    } else {
        words
    }
}

fn exact_phrase(query: &str) -> Option<&str> {
    if query.encode_utf16().count() > 2 {
        query.strip_prefix('"')?.strip_suffix('"')
    } else {
        None
    }
}

pub(super) fn find(text: &[u16], token: &[u16], from: usize) -> Option<usize> {
    if token.is_empty() || from + token.len() > text.len() {
        return None;
    }
    (from..=text.len() - token.len()).find(|&at| text[at..at + token.len()] == *token)
}

fn at(text: &[u16], index: usize) -> bool {
    text.get(index).is_some_and(|&c| alphanumeric(unit(c)))
}

fn word_end(field: &Field, index: usize) -> usize {
    let mut end = index + 1;
    while end < field.text.len() && !field.word_starts[end] && at(&field.text, end) {
        end += 1;
    }
    end
}

/// One substitution, insertion, deletion, or swap of neighbours; with `swap_only`, only a swap.
fn within_one_edit(left: &[u16], right: &[u16], swap_only: bool) -> bool {
    if left.len().abs_diff(right.len()) > usize::from(!swap_only) {
        return false;
    }
    let index = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    let (left, right) = (&left[index..], &right[index..]);
    let tail = |value: &[u16]| value.get(1..).unwrap_or(&[]).to_vec();
    let swapped = left.len() > 1
        && right.len() > 1
        && left[0] == right[1]
        && left[1] == right[0]
        && left[2..] == right[2..];
    if swap_only {
        return swapped;
    }
    swapped
        || left == right
        || tail(left) == tail(right)
        || tail(left) == right
        || left == tail(right)
}

const WHOLE_WORD: f64 = 1.0;
const WHOLE_NAME: f64 = 1.5;
const MID_WORD: f64 = 0.3;
const TYPO: f64 = 0.45;
const JOINED_WORDS: f64 = 0.6;
const PICK_PREFIX_MIN_LENGTH: usize = 3;
const FILLER_WORDS: [&str; 10] = [
    "a", "an", "and", "for", "in", "of", "on", "the", "to", "with",
];

#[derive(Default, Clone, Copy)]
struct Weighted<'a> {
    value: &'a str,
    weight: f64,
    context: bool,
    mid_word: bool,
}

fn match_token(
    field: &Field,
    token: &[u16],
    typos: bool,
    primary: bool,
    mid_word: bool,
) -> Option<f64> {
    if token.is_empty() {
        return None;
    }
    let text = &field.text;
    let own_boundary = !alphanumeric(unit(token[0])) && !symbol(unit(token[0]));
    let mut best: Option<f64> = None;
    let mut from = 0;
    while let Some(index) = find(text, token, from) {
        from = index + 1;
        if field.word_starts[index] || own_boundary {
            let end = index + token.len();
            let whole = end >= text.len() || field.word_starts[end] || !at(text, end);
            let mut run_end = end;
            while at(text, run_end) {
                run_end += 1;
            }
            let score = if whole {
                WHOLE_WORD
            } else {
                0.7 + 0.2 * token.len() as f64 / (run_end - index) as f64
            };
            if best.is_none_or(|best| score > best) {
                best = Some(score);
            }
            if whole {
                return best;
            }
        } else if mid_word && token.len() >= 4 && best.is_none() {
            best = Some(MID_WORD);
        }
    }
    if best.is_none_or(|best| best <= MID_WORD) && primary && joined_words(field, token) {
        return Some(JOINED_WORDS);
    }
    if best.is_some_and(|best| best > MID_WORD) || !typos || token.len() < 3 {
        return best;
    }
    // Numbers skip typos to keep pull requests distinct.
    if char::decode_utf16(token.iter().copied()).any(|c| c.is_ok_and(letter)) {
        for index in (0..text.len()).filter(|&index| field.word_starts[index]) {
            let first = text[index];
            let keeps_first = first == token[0]
                || token.len() > 3 && first == token[1] && text.get(index + 1) == Some(&token[0]);
            if !keeps_first {
                continue;
            }
            let mut run_end = index + 1;
            while at(text, run_end) {
                run_end += 1;
            }
            let word = &text[index..run_end];
            let short = token.len() <= 4;
            let lengths: &[usize] = if short {
                &[token.len(), token.len() + 1]
            } else {
                &[token.len(), token.len() - 1, token.len() + 1]
            };
            if lengths.iter().any(|&length| {
                length <= word.len()
                    && within_one_edit(token, &word[..length], short && length == token.len())
            }) {
                return Some(TYPO);
            }
        }
    }
    best
}

fn joined_words(field: &Field, token: &[u16]) -> bool {
    let text = &field.text;
    let mut from = 0;
    while let Some(start) = find(text, &token[..1], from) {
        from = start + 1;
        if !field.word_starts[start] {
            continue;
        }
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let (mut position, mut rest) = (start, token);
        while !rest.is_empty() && position < text.len() {
            let end = word_end(field, position);
            if rest.len() <= end - position && text[position..].starts_with(rest) {
                runs.push((position, position + rest.len()));
                rest = &[];
            } else if rest.starts_with(&text[position..end]) {
                runs.push((position, end));
                rest = &rest[end - position..];
                position = end;
                while position < text.len() && !field.word_starts[position] {
                    position += 1;
                }
            } else {
                break;
            }
        }
        let Some(&(last_start, last_end)) = runs.last() else {
            continue;
        };
        if !rest.is_empty() || runs.len() < 2 {
            continue;
        }
        if last_end == word_end(field, last_start)
            || last_end - last_start >= 3
            || Some(start) == field.word_starts.iter().position(|&is| is)
            || runs[..runs.len() - 1].iter().all(|(a, b)| b - a >= 3)
        {
            return true;
        }
    }
    false
}

fn accent_at(text: &[u16], index: usize) -> bool {
    text.get(index).is_some_and(|&c| combining_accent(unit(c)))
}

fn phrase_word_end(text: &[u16], word: &[u16], from: usize) -> Option<usize> {
    let mut end = from;
    let mut after_letter = false;
    for &expected in word {
        while after_letter
            && end < text.len()
            && text[end] != expected
            && combining_accent(unit(text[end]))
        {
            end += 1;
        }
        if text.get(end) != Some(&expected) {
            return None;
        }
        if !combining_accent(unit(expected)) {
            after_letter = at(text, end);
        }
        end += 1;
    }
    Some(end)
}

/// Where `words` sit side by side in `field` as whole words, as `(start, end)`.
fn whole_phrase(field: &Field, words: &[Vec<u16>]) -> Option<(usize, usize)> {
    let text = &field.text;
    let first = &words[0];
    let own_boundary = !alphanumeric(unit(first[0])) && !symbol(unit(first[0]));
    let mut from = 0;
    while let Some(start) = find(text, &first[..1], from) {
        from = start + 1;
        if !field.word_starts[start] && !own_boundary {
            continue;
        }
        let mut end = phrase_word_end(text, first, start);
        for word in &words[1..] {
            end = end.and_then(|end| {
                let mut separator = end;
                while accent_at(text, separator) {
                    separator += 1;
                }
                let mut next = separator;
                while next < text.len() && space(unit(text[next])) {
                    next += 1;
                }
                (next > separator).then(|| phrase_word_end(text, word, next))?
            });
        }
        let Some(mut end) = end else { continue };
        while accent_at(text, end) {
            end += 1;
        }
        if end >= text.len()
            || !marks_continue_word(text, end) && (field.word_starts[end] || !at(text, end))
        {
            return Some((start, end));
        }
    }
    None
}

struct FieldsMatch {
    quality: f64,
    whole_words: bool,
    strong: bool,
    /// The first field, the title, shows part of the match.
    shown: bool,
}

fn match_fields(query: &str, fields: &[(Weighted, Field)], typos: bool) -> Option<FieldsMatch> {
    if query.is_empty() {
        return None;
    }
    if let Some(phrase) = exact_phrase(query) {
        let words: Vec<_> = phrase
            .split(' ')
            .filter(|word| !word.is_empty())
            .map(units)
            .collect();
        if words.is_empty() {
            return None;
        }
        let mut best = 0.0_f64;
        let mut primary = None;
        for (position, (weighted, field)) in fields.iter().enumerate() {
            if weighted.value.is_empty() {
                continue;
            }
            if let Some(range) = whole_phrase(field, &words) {
                best = best.max(weighted.weight);
                if position == 0 {
                    primary = Some(range);
                }
            }
        }
        if best == 0.0 {
            return None;
        }
        let whole_name =
            primary.is_some_and(|(start, end)| start == 0 && end == fields[0].1.text.len());
        let bonus = if whole_name {
            WHOLE_NAME - WHOLE_WORD
        } else if primary.is_some() && words.len() > 1 {
            0.25
        } else {
            0.0
        };
        return Some(FieldsMatch {
            quality: best + bonus,
            whole_words: best >= WHOLE_WORD,
            strong: true,
            shown: primary.is_some(),
        });
    }
    let tokens: Vec<&str> = query.split(' ').filter(|token| !token.is_empty()).collect();
    if tokens.is_empty() {
        return None;
    }
    let filler_optional = tokens.iter().any(|token| !FILLER_WORDS.contains(token));
    let has_primary = fields.first().is_some_and(|(f, _)| !f.value.is_empty());
    let (mut total, mut counted) = (0.0, 0);
    let (mut shown, mut not_whole, mut strong) = (false, false, true);
    for &token in &tokens {
        let token_units = units(token);
        let mut best = 0.0_f64;
        let mut at_word_start = false;
        for (position, (weighted, field)) in fields.iter().enumerate() {
            if weighted.value.is_empty() {
                continue;
            }
            let primary = has_primary && position == 0;
            if best >= weighted.weight && !primary && at_word_start {
                continue;
            }
            let Some(score) = match_token(field, &token_units, typos, primary, weighted.mid_word)
            else {
                continue;
            };
            shown |= primary;
            if score >= 0.7 && !weighted.context {
                at_word_start = true;
            }
            best = best.max(score * weighted.weight);
        }
        let filler = FILLER_WORDS.contains(&token);
        if best == 0.0 {
            if filler_optional && filler {
                continue;
            }
            return None;
        }
        strong &= at_word_start;
        total += best;
        counted += 1;
        if filler {
            not_whole |= !filler_optional;
        } else {
            not_whole |= token_units.len() < PICK_PREFIX_MIN_LENGTH || best < WHOLE_WORD;
        }
    }
    let mut quality = total / f64::from(counted);
    if has_primary {
        let primary = &fields[0].1.text;
        let query = units(query);
        if *primary == query {
            quality += WHOLE_NAME - WHOLE_WORD;
        } else if tokens.len() > 1 && find(primary, &query, 0).is_some() {
            quality += 0.25;
        }
    }
    Some(FieldsMatch {
        quality,
        whole_words: !not_whole,
        strong,
        shown,
    })
}

pub(super) struct PullRequest {
    pub number: u64,
    pub title: Option<String>,
    /// `owner/repo#123` and the URL, matched only by a whole query.
    pub references: Vec<String>,
}

pub(super) struct Opens {
    pub opened_at: f64,
    pub scored_at: Option<f64>,
    pub score: f64,
    /// `(query, at)` of the thread's latest search picks.
    pub picks: Vec<(String, f64)>,
}

#[derive(Default)]
pub(super) struct Subject {
    pub id: String,
    pub title: String,
    pub branch: Option<String>,
    pub project_title: String,
    /// The client's name for this environment; empty when it sent none.
    pub environment_label: String,
    pub pull_requests: Vec<PullRequest>,
    /// Latest user activity, in epoch milliseconds.
    pub activity_at: Option<f64>,
    pub opens: Option<Opens>,
}

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// The latest exact pick of the thread for this query, else the latest pick the query starts,
/// as `(at, exact)`.
pub(super) fn active_pick(subject: &Subject, query: &str, now: f64) -> Option<(f64, bool)> {
    let mut length = 0;
    let cut: String = unwrap_query(query)
        .chars()
        .take_while(|c| {
            length += c.len_utf16();
            length <= 32
        })
        .collect();
    let query = cut.trim_matches(space);
    let prefix = query.encode_utf16().count() >= PICK_PREFIX_MIN_LENGTH;
    let (mut exact, mut latest) = (None::<f64>, None::<f64>);
    for (picked, at) in subject.opens.iter().flat_map(|opens| &opens.picks) {
        if now - at > 21.0 * DAY_MS {
            continue;
        }
        if picked == query {
            exact = Some(exact.map_or(*at, |seen| seen.max(*at)));
        }
        if picked == query || (prefix && picked.starts_with(query)) {
            latest = Some(latest.map_or(*at, |seen| seen.max(*at)));
        }
    }
    exact.map(|at| (at, true)).or(latest.map(|at| (at, false)))
}

/// 1 for a stale, never-opened thread, up to 2.5 for one opened often.
pub(super) fn usage_boost(subject: &Subject, now: f64) -> f64 {
    let decay = |age: f64| 2f64.powf(-age.max(0.0) / (14.0 * DAY_MS));
    let recency = subject.activity_at.map_or(0.0, |at| decay(now - at));
    let opens = subject.opens.as_ref().map_or(0.0, |opens| {
        opens.score * decay(now - opens.scored_at.unwrap_or(opens.opened_at))
    });
    (1.0 + recency + 0.5 * (1.0 + opens).log2()).min(2.5)
}

/// Without the app's own worktree branch prefix, so "t3" does not match every thread.
fn without_branch_prefix(value: &str) -> &str {
    for prefix in ["t3/", "t3code/"] {
        if let Some(rest) = value.strip_prefix(prefix)
            && rest.starts_with(|c| !space(c))
        {
            return rest;
        }
    }
    match value.strip_prefix("t3-") {
        Some(rest) if rest.len() == 8 && lower_hex(rest) => rest,
        _ => value,
    }
}

fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// Without pull request and worktree prefixes, so the query matches the stored fields.
fn field_query(query: &str) -> String {
    let phrase = exact_phrase(query);
    let mut value = phrase.unwrap_or(query);
    for prefix in ["pr", "pull request", "pull"] {
        if let Some(rest) = value.strip_prefix(prefix) {
            let rest = rest.trim_start_matches(space);
            if rest
                .strip_prefix('#')
                .unwrap_or(rest)
                .starts_with(|c: char| c.is_ascii_digit())
            {
                value = rest;
                break;
            }
        }
    }
    if let Some(rest) = value.strip_prefix('#') {
        value = rest.trim_start_matches(space);
    }
    let stripped = without_branch_prefix(value)
        .split(' ')
        .map(|word| match word.strip_prefix("t3-") {
            Some(rest) if (1..=8).contains(&rest.len()) && lower_hex(rest) => rest,
            _ => word,
        })
        .collect::<Vec<_>>()
        .join(" ");
    if phrase.is_none() || stripped.is_empty() {
        stripped
    } else {
        format!("\"{stripped}\"")
    }
}

fn thread_fields(subject: &Subject) -> Vec<(Weighted<'_>, Field)> {
    fn push<'a>(fields: &mut Vec<(Weighted<'a>, Field)>, weighted: Weighted<'a>) {
        fields.push((weighted, field(weighted.value)));
    }
    let mut fields = Vec::new();
    push(
        &mut fields,
        Weighted {
            value: &subject.title,
            weight: 1.0,
            mid_word: true,
            ..Default::default()
        },
    );
    for pull in &subject.pull_requests {
        // `value` is only checked for being empty; the number has no borrowed text.
        let number = Weighted {
            value: "#",
            weight: 1.0,
            ..Default::default()
        };
        fields.push((number, field(&format!("#{}", pull.number))));
        if let Some(title) = pull.title.as_deref().filter(|title| !title.is_empty()) {
            push(
                &mut fields,
                Weighted {
                    value: title,
                    weight: 0.5,
                    ..Default::default()
                },
            );
        }
    }
    if let Some(branch) = subject
        .branch
        .as_deref()
        .filter(|branch| !branch.is_empty())
    {
        let branch = without_branch_prefix(branch);
        if !branch.is_empty() {
            push(
                &mut fields,
                Weighted {
                    value: branch,
                    weight: 0.6,
                    ..Default::default()
                },
            );
        }
    }
    if !subject.project_title.is_empty() {
        push(
            &mut fields,
            Weighted {
                value: &subject.project_title,
                weight: 0.25,
                context: true,
                ..Default::default()
            },
        );
    }
    if !subject.environment_label.is_empty() {
        push(
            &mut fields,
            Weighted {
                value: &subject.environment_label,
                weight: 0.25,
                context: true,
                ..Default::default()
            },
        );
    }
    fields
}

fn holds(query: &str, value: &str, typos: bool) -> Option<FieldsMatch> {
    let weighted = Weighted {
        value,
        weight: 1.0,
        ..Default::default()
    };
    match_fields(query, &[(weighted, field(value))], typos)
}

/// Whether a field the title does not show explains the match.
fn explained(query: &str, subject: &Subject, typos: bool) -> bool {
    let candidates: Vec<String> = subject
        .pull_requests
        .iter()
        .map(|pull| match pull.title.as_deref() {
            Some(title) if !title.is_empty() => format!("#{} {title}", pull.number),
            _ => format!("#{}", pull.number),
        })
        .chain(
            subject
                .branch
                .as_deref()
                .map(|branch| without_branch_prefix(branch).to_owned()),
        )
        .chain([
            subject.project_title.clone(),
            subject.environment_label.clone(),
        ])
        .filter(|text| !text.is_empty())
        .collect();
    let hint = |query: &str| {
        candidates
            .iter()
            .any(|text| holds(query, text, typos).is_some())
    };
    if hint(query) {
        return true;
    }
    let tokens: Vec<&str> = query.split(' ').filter(|token| !token.is_empty()).collect();
    let filler_optional = tokens.iter().any(|token| !FILLER_WORDS.contains(token));
    let mut rest = Vec::new();
    let (mut words, mut in_project) = (0, false);
    for token in tokens {
        if filler_optional && FILLER_WORDS.contains(&token) {
            continue;
        }
        words += 1;
        match (!subject.project_title.is_empty())
            .then(|| holds(token, &subject.project_title, typos))
            .flatten()
        {
            Some(found) => in_project |= found.shown,
            None if subject.environment_label.is_empty()
                || holds(token, &subject.environment_label, typos).is_none() =>
            {
                rest.push(token)
            }
            None => {}
        }
    }
    if rest.len() == words {
        return false;
    }
    if !rest.is_empty() {
        return hint(&rest.join(" "));
    }
    in_project
}

/// An ID or pull request link, typed far enough to name one thread.
fn reference_match(query: &str, subject: &Subject) -> bool {
    if query.encode_utf16().count() < 8 {
        return false;
    }
    let anywhere = query.chars().any(digit);
    // A number is never cut short: ".../pull/2288" is not pull request 22889.
    let not_cut = |text: &str, end: usize| !text[end..].starts_with(digit);
    let matches = |reference: &str| {
        let folded = reference.to_lowercase();
        let found = folded.find(query);
        if anywhere {
            found.is_some_and(|at| not_cut(&folded, at + query.len()))
                || query.starts_with(&folded) && not_cut(query, folded.len())
        } else {
            found == Some(0)
        }
    };
    !subject.id.is_empty() && matches(&subject.id)
        || subject
            .pull_requests
            .iter()
            .any(|pull| pull.references.iter().any(|value| matches(value)))
}

pub(super) struct Score {
    score: f64,
    quality: f64,
    whole_words: bool,
    strong: bool,
}

/// Scores a thread for a folded query.
fn score(query: &str, subject: &Subject, now: f64, typos: bool) -> Option<Score> {
    let fields = thread_fields(subject);
    let stripped = field_query(query);
    let field_match = match_fields(&stripped, &fields, typos);
    let reference =
        field_match.is_none() && reference_match(exact_phrase(query).unwrap_or(query), subject);
    let found = field_match.or_else(|| {
        reference.then_some(FieldsMatch {
            quality: 0.6,
            whole_words: false,
            strong: true,
            shown: false,
        })
    })?;
    // Words spread over unrelated fields, with no field to explain the row, are a coincidence.
    if !found.shown && !reference && stripped.contains(' ') && !explained(&stripped, subject, typos)
    {
        return None;
    }
    Some(Score {
        score: found.quality * usage_boost(subject, now),
        quality: found.quality,
        whole_words: found.whole_words,
        strong: found.strong,
    })
}

fn match_class(quality: f64) -> u8 {
    match quality {
        q if q >= WHOLE_NAME => 3,
        q if q >= 0.7 => 2,
        q if q >= 0.4 => 1,
        _ => 0,
    }
}

/// Matching subjects, best first. Typos are tried only when nothing matches at a word start.
/// `picks` off where a pick would show up unexplained, such as an agent's search.
pub(super) fn rank(query: &str, subjects: &[Subject], now: f64, picks: bool) -> Vec<usize> {
    let pass = |typos: bool| {
        subjects
            .iter()
            .enumerate()
            .filter_map(|(index, subject)| {
                score(query, subject, now, typos).map(|score| (index, score))
            })
            .collect::<Vec<_>>()
    };
    let mut ranked = pass(false);
    if !ranked.iter().any(|(_, score)| score.strong) {
        ranked = pass(true);
    }
    let mut ranked: Vec<_> = ranked
        .into_iter()
        .map(|(index, score)| {
            let pick = picks
                .then(|| active_pick(&subjects[index], query, now))
                .flatten();
            (index, score, pick)
        })
        .collect();
    ranked.sort_by(|(_, left, left_pick), (_, right, right_pick)| {
        let words = |score: &Score| match_class(score.quality).min(2);
        let exact = |pick: &Option<(f64, bool)>| match pick {
            Some((at, true)) => *at,
            _ => 0.0,
        };
        let at = |pick: &Option<(f64, bool)>| pick.map_or(0.0, |(at, _)| at);
        words(right)
            .cmp(&words(left))
            .then(exact(right_pick).total_cmp(&exact(left_pick)))
            .then(match_class(right.quality).cmp(&match_class(left.quality)))
            .then(at(right_pick).total_cmp(&at(left_pick)))
            .then(right.whole_words.cmp(&left.whole_words))
            .then(right.score.total_cmp(&left.score))
    });
    ranked.into_iter().map(|(index, _, _)| index).collect()
}
