//! What a shell command did to pull requests, read as Node's `PullRequestSyncReactor` does.
use crate::forge_urls::{self, Forge, Key};
use fancy_regex::Regex;
use std::sync::LazyLock;

// Where a shell starts a command, past `NAME=value` assignments and wrappers like `timeout 60`.
// A create command anywhere else, as in `echo "gh pr create"`, is text, not a command that runs.
const COMMAND_START: &str =
    r"(?:^|[;&|({`\n]|\b(?:do|then|else)\s)\s*(?:(?:\w+=\S*|env|time|nohup|timeout\s+\S+)\s+)*";
const CREATE_SOURCES: [(Forge, &str); 3] = [
    (Forge::GitHub, r"\bgh\s+pr\s+(?:create|new)\b"),
    (Forge::GitLab, r"\bglab\s+mr\s+(?:create|new)\b"),
    (Forge::TanStack, r"\bsrc\s+pr\s+(?:create|new)\b"),
];
const CLOSE_SOURCES: [&str; 7] = [
    r"\bgh\s+(?:pr\s+(?:merge|close)|stack\s+merge)\b",
    r"\bglab\s+mr\s+(?:merge|accept|close)\b",
    r"\bsrc\s+pr\s+(?:merge|close)\b",
    r"\borigin\s+pr\s+(?:merge|close)\b",
    r"\b(?:tea\s+(?:pr|pulls?)|(?:fj|gt)\s+pr)\s+(?:merge|m|close)\b",
    r"\bcafe\s+(?:pr|stack)\s+(?:merge|close)\b",
    r#"\baz\s+repos\s+pr\s+update\b[^;&|]*--status[\s=]+["']?(?:completed|abandoned)\b"#,
];

fn compiled(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a constant pattern")
}

struct Create {
    forge: Forge,
    command: Regex,
    // The subcommand must end its shell word: `gh pr create#x` runs another one.
    run: Regex,
}

static CREATES: LazyLock<Vec<Create>> = LazyLock::new(|| {
    CREATE_SOURCES
        .iter()
        .map(|(forge, source)| Create {
            forge: *forge,
            command: compiled(source),
            run: compiled(&format!(r"{COMMAND_START}{source}(?=$|[\s;&|)])")),
        })
        .collect()
});
static CLOSES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    CLOSE_SOURCES
        .iter()
        .map(|source| compiled(source))
        .collect()
});
// Codex runs each command as `/bin/zsh -lc <script>`, quoting the script in pieces.
static SHELL_WRAPPER: LazyLock<Regex> =
    LazyLock::new(|| compiled(r#"^\s*(?:\S*/)?(?:ba|z|da|k)?sh\s+-l?c\s+(?=["'])([\s\S]*)$"#));
static SHELL_WORD_PIECE: LazyLock<Regex> =
    LazyLock::new(|| compiled(r#""((?:\\[\s\S]|[^"\\])*)"|'([^']*)'|\\([\s\S])|(\S)"#));
static HEREDOC_OPENER: LazyLock<Regex> = LazyLock::new(|| compiled(r#"^<<-?[ \t]*(['"]?)(\w+)\1"#));
static SEPARATOR: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"&&|\|\||[;|\n]").expect("a constant pattern"));
// Commands that print other change requests' URLs, so output beside them proves nothing.
static LISTS: LazyLock<Regex> = LazyLock::new(|| {
    compiled(r"\b(?:gh\s+(?:pr\s+(?:list|status)|search\s+prs|api)|glab\s+(?:mr\s+list|api))\b")
});
static URL_LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?mR)^[ \t]*(https?://\S+)[ \t]*$").expect("a constant pattern")
});

fn matches(regex: &Regex, text: &str) -> bool {
    regex.is_match(text).unwrap_or(false)
}

/// A host CLI command that merges or closes a change request.
pub(super) fn closes(input: &str) -> bool {
    CLOSES.iter().any(|regex| matches(regex, input))
}

/// The script a shell input runs, unwrapped from Codex's `sh -lc`.
fn shell_script(input: &str) -> String {
    let wrapped = SHELL_WRAPPER
        .captures(input)
        .ok()
        .flatten()
        .and_then(|captures| captures.get(1));
    let Some(wrapped) = wrapped else {
        return input.to_owned();
    };
    let mut script = String::new();
    for piece in SHELL_WORD_PIECE.captures_iter(wrapped.as_str()).flatten() {
        if let Some(double) = piece.get(1) {
            let mut chars = double.as_str().chars().peekable();
            while let Some(c) = chars.next() {
                match chars.peek() {
                    Some(&next) if c == '\\' && "\\\"$`".contains(next) => {
                        script.push(next);
                        chars.next();
                    }
                    _ => script.push(c),
                }
            }
        } else if let Some(other) = piece
            .get(2)
            .or_else(|| piece.get(3))
            .or_else(|| piece.get(4))
        {
            script.push_str(other.as_str());
        }
    }
    script
}

/// Where a heredoc opened at `at` ends: after its terminator line, or at the end of the script.
fn heredoc_end(script: &str, at: usize) -> Option<usize> {
    if !script.as_bytes().get(at..)?.starts_with(b"<<") {
        return None;
    }
    let captures = HEREDOC_OPENER.captures(&script[at..]).ok().flatten()?;
    let opener = captures.get(0)?.end();
    let tag = captures.get(2)?.as_str();
    let newline = |from: usize| script[from..].find('\n').map(|i| from + i);
    let mut line_start = newline(at + opener)?;
    loop {
        let line_end = newline(line_start + 1);
        let end = line_end.unwrap_or(script.len());
        if script[line_start + 1..end].trim() == tag {
            return Some(end);
        }
        match line_end {
            Some(next) => line_start = next,
            None => return Some(script.len()),
        }
    }
}

/// Where a double-quoted string opened at `at` ends. A heredoc that `$(` opens inside it is read
/// first.
fn double_quote_end(script: &str, at: usize) -> usize {
    let bytes = script.as_bytes();
    let mut index = at + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => return index + 1,
            b'\\' => index += 2,
            b'$' if bytes.get(index + 1) == Some(&b'(') => {
                let mut opener = index + 2;
                while opener < bytes.len()
                    && !b"\"()".contains(&bytes[opener])
                    && !bytes[opener..].starts_with(b"<<")
                {
                    opener += 1;
                }
                index = heredoc_end(script, opener).unwrap_or(index + 2);
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Escape,
    Text,
    Heredoc,
}

/// The text a script carries rather than runs: escapes, quoted strings, comments and heredoc
/// bodies, read in one left-to-right scan as the shell does.
fn carried_text(script: &str) -> Vec<(usize, usize, Kind)> {
    let bytes = script.as_bytes();
    let mut pieces = Vec::new();
    let (mut index, mut word_start) = (0, true);
    while index < bytes.len() {
        let piece = match bytes[index] {
            b'\\' => {
                let escaped = script[index + 1..].chars().next().map_or(0, char::len_utf8);
                Some((index + 1 + escaped, Kind::Escape))
            }
            b'$' if bytes.get(index + 1) == Some(&b'\'') => {
                let mut end = index + 2;
                while end < bytes.len() && bytes[end] != b'\'' {
                    end += if bytes[end] == b'\\' { 2 } else { 1 };
                }
                Some((end + 1, Kind::Text))
            }
            b'\'' => {
                let close = script[index + 1..].find('\'');
                Some((close.map_or(bytes.len(), |i| index + i + 2), Kind::Text))
            }
            b'"' => Some((double_quote_end(script, index), Kind::Text)),
            b'#' if word_start => {
                let line_end = script[index..].find('\n');
                Some((line_end.map_or(bytes.len(), |i| index + i), Kind::Text))
            }
            _ => heredoc_end(script, index).map(|end| (end, Kind::Heredoc)),
        };
        match piece {
            Some((end, kind)) => {
                let end = end.min(bytes.len());
                pieces.push((index, end, kind));
                index = end;
                word_start = false;
            }
            None => {
                word_start = bytes[index].is_ascii_whitespace() || b";&|(".contains(&bytes[index]);
                index += 1;
            }
        }
    }
    pieces
}

/// The commands a script runs, without the text it carries.
fn shell_code(script: &str) -> String {
    let (mut code, mut index) = (String::new(), 0);
    for (start, end, kind) in carried_text(script) {
        code.push_str(&script[index..start]);
        code.push_str(match kind {
            Kind::Escape => &script[start..end],
            Kind::Heredoc => "<<",
            Kind::Text => "''",
        });
        index = end;
    }
    code.push_str(&script[index..]);
    code
}

/// A script split at the command separators in its code, leaving carried text intact.
fn shell_segments(script: &str) -> Vec<&str> {
    let mut masked = script.as_bytes().to_vec();
    for (start, end, _) in carried_text(script) {
        masked[start..end].fill(b'_');
    }
    let masked = String::from_utf8_lossy(&masked);
    let (mut segments, mut start) = (Vec::new(), 0);
    for separator in SEPARATOR.find_iter(&masked) {
        segments.push(&script[start..separator.start()]);
        start = separator.end();
    }
    segments.push(&script[start..]);
    segments
}

fn create_count(code: &str) -> usize {
    CREATES
        .iter()
        .map(|create| create.run.find_iter(code).flatten().count())
        .sum()
}

/// The change requests a shell command opened: URLs on lines of their own in the output of a
/// command that runs a host's create command. One the command also names existed before it ran.
/// More URLs than create commands means something else printed some, so none are taken.
pub(super) fn created(input: &str, output: &str) -> Vec<(Key, String)> {
    if !CREATES.iter().any(|create| matches(&create.command, input)) {
        return Vec::new();
    }
    let script = shell_script(input);
    let code = shell_code(&script);
    let creates = create_count(&code);
    if creates == 0 {
        return Vec::new();
    }
    let other_commands: Vec<&str> = SEPARATOR
        .split(&code)
        .filter(|part| create_count(part) == 0)
        .collect();
    if matches(&LISTS, &other_commands.join("\n")) {
        return Vec::new();
    }
    let other_script: Vec<&str> = shell_segments(&script)
        .into_iter()
        .filter(|segment| create_count(&shell_code(segment)) == 0)
        .collect();
    let other_script = other_script.join("\n");
    let creators: Vec<Forge> = CREATES
        .iter()
        .filter(|create| matches(&create.run, &code))
        .map(|create| create.forge)
        .collect();
    let mut created: Vec<(Key, String)> = Vec::new();
    for captures in URL_LINE.captures_iter(output) {
        let url = &captures[1];
        // Only the host whose create command ran can have printed a new change request.
        let Some((forge, link)) = forge_urls::parse_change_request_url_with_forge(url) else {
            continue;
        };
        if !creators.contains(&forge) {
            continue;
        }
        // Quoted text in the other commands counts, as in `printf '.../pull/12'`.
        let named = compiled(&format!(
            r#"(?:^|(?<=[\s#/=("'])){}(?=$|[\s);&|/"'])"#,
            link.number
        ));
        if matches(&named, &other_script) {
            continue;
        }
        let key = forge_urls::normalize_link(&link);
        created.retain(|(held, _)| *held != key);
        created.push((key, url.to_owned()));
    }
    if created.len() > creates {
        created.clear();
    }
    created
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_the_pull_requests_a_command_opened() {
        let pr = |n: u64| format!("https://github.com/owner/repository/pull/{n}");
        let two = format!("{}\n{}", pr(120), pr(124));
        let gitlab = "!3 Fix (feature)\n https://gitlab.com/owner/repository/-/merge_requests/3\n";
        let cases: Vec<(&str, String, Vec<u64>)> = vec![
            (
                r#"gh pr create --base main --title "fix: 7 things""#,
                format!("{}\r\n", pr(124)),
                vec![124],
            ),
            (
                r#"/bin/zsh -lc "git push -u origin feature 2>&1 | tail -2 && gh pr create --fill""#,
                pr(124),
                vec![124],
            ),
            (
                "/bin/zsh -lc \"cat > /tmp/body.md <<'EOF'\nSet the \"'`hidden`'\" flag.\nEOF\ngh pr create --fill\"",
                pr(62),
                vec![62],
            ),
            (
                "gh pr view 120 --json url --jq .url && gh pr create --fill",
                two.clone(),
                vec![124],
            ),
            (
                "gh pr create --head a --fill && gh pr create --head b --fill",
                two.clone(),
                vec![120, 124],
            ),
            ("timeout 60 gh pr create --fill", pr(60), vec![60]),
            ("glab mr create --fill --yes", gitlab.into(), vec![3]),
            ("gh pr create --fill", gitlab.into(), vec![]),
            (
                "gh pr create#typo; gh pr view --json url --jq .url",
                pr(124),
                vec![],
            ),
            (
                "cat > /tmp/notes.md <<'EOF'\nEOF\ngh pr create --fill",
                pr(124),
                vec![124],
            ),
            ("echo '<<EOF'; gh pr create --fill\ntrue", pr(31), vec![31]),
            (
                "gh pr create --title \"x\" --body \"$(cat <<'EOF'\nA 5\" margin; see gh pr status\nEOF\n)\"",
                pr(42),
                vec![42],
            ),
            (
                "sqlite3 a.db \"select output where input like '%gh pr create%'\"",
                pr(124),
                vec![],
            ),
            (
                "echo 'gh pr create; gh pr create --fill' && gh pr view --json url",
                pr(124),
                vec![],
            ),
            (
                "gh pr view --json url --jq .url && gh pr create --fill",
                two,
                vec![],
            ),
            (
                "echo \\' <<EOF \\'\ngh pr create --fill\nEOF\ngh pr view --json url",
                pr(31),
                vec![],
            ),
            (
                "printf '%s\\n' $'it\\'s'; cat <<EOF\n'\ngh pr create --fill\nEOF\ngh pr view",
                pr(124),
                vec![],
            ),
            (
                "# don't <<EOF\ngh pr create --fill >/dev/null\ngh pr view 31 --json url",
                pr(31),
                vec![],
            ),
            (
                "gh pr view --json url;# note; gh pr create --fill",
                pr(124),
                vec![],
            ),
            (
                "gh pr list --json url && gh pr create --fill > /dev/null",
                pr(120),
                vec![],
            ),
        ];
        for (input, output, linked) in cases {
            let found: Vec<u64> = created(input, &output)
                .iter()
                .map(|(key, _)| key.number)
                .collect();
            assert_eq!(found, linked, "{input}");
        }
        let unclosed = format!("gh pr create --body \"{}", "$(<<A\nA\n".repeat(200));
        assert_eq!(created(&unclosed, &pr(42)).len(), 1);
        assert!(closes("gh pr merge 19 --squash") && !closes("gh pr view 19"));
    }
}
