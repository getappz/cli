//! `keybindings` and `issues` for `server.getConfig`, and the keybinding edits: a port of the Node
//! server's apps/server/src/keybindings.ts with the compile and merge helpers
//! from packages/shared/src/keybindings.ts. The default rules come from `data/config-defaults.json`,
//! which `scripts/gen_config_defaults.mjs` generates from the Node sources.
//!
//! Issue messages are what Node prints for `Cause.pretty` of the `KeybindingRule` decode. Tests
//! compare them with Node's own output (tests/fixtures/keybindings-node.json).
use regex::{Captures, Regex};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::LazyLock};

const MAX_RULES: usize = 256;
const MAX_WHEN_DEPTH: usize = 64;

pub(super) static DEFAULTS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../data/config-defaults.json")).expect("config defaults")
});

fn defaults() -> &'static [Value] {
    DEFAULTS["defaultResolvedKeybindings"]
        .as_array()
        .expect("default keybindings")
}

/// `(keybindings, issues)` for `<dir>/keybindings.json`, read on every call so edits show up.
/// An unreadable file counts as absent; Node fails the whole request instead.
pub(super) fn load(dir: &Path) -> (Vec<Value>, Vec<Value>) {
    match fs::read(dir.join("keybindings.json")) {
        Ok(bytes) => load_text(&String::from_utf8_lossy(&bytes)),
        Err(_) => (merge(Vec::new()), Vec::new()),
    }
}

fn load_text(text: &str) -> (Vec<Value>, Vec<Value>) {
    let entries = match parse_lenient_json(text) {
        Some(Value::Array(entries)) => entries,
        other => {
            let detail = if other.is_some() {
                "Expected array"
            } else {
                "Expected a valid JSON string"
            };
            let message = format!("expected JSON array (SchemaError: {detail})");
            return (
                merge(Vec::new()),
                vec![json!({"kind": "keybindings.malformed-config", "message": message})],
            );
        }
    };
    let (mut rules, mut issues) = (Vec::new(), Vec::new());
    for (index, entry) in entries.iter().enumerate() {
        match resolve_entry(entry) {
            Ok(rule) => rules.push(rule),
            Err(message) => issues.push(
                json!({"kind": "keybindings.invalid-entry", "index": index, "message": message}),
            ),
        }
    }
    let keep = rules.len().saturating_sub(MAX_RULES);
    (merge(rules.split_off(keep)), issues)
}

/// `mergeWithDefaultKeybindings`: a custom rule replaces every default for the same command.
fn merge(custom: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = defaults()
        .iter()
        .filter(|d| !custom.iter().any(|c| c["command"] == d["command"]))
        .cloned()
        .collect();
    merged.extend(custom);
    let keep = merged.len().saturating_sub(MAX_RULES);
    merged.split_off(keep)
}

/// Node's pretty-printed schema failure: each problem is followed by its path.
fn fail(field: &str, problems: &[&str]) -> String {
    let lines: Vec<_> = problems
        .iter()
        .map(|p| format!("{p}\n  at [\"{field}\"]"))
        .collect();
    format!("SchemaError: {}", lines.join("\n"))
}

/// `server.upsertKeybinding` and `server.removeKeybinding`: a port of the Node server's
/// `upsertKeybindingRule` and `removeKeybindingRule`. `Err(Value::Null)` is a payload Node
/// would not decode.
pub(super) fn mutate(dir: &Path, upsert: bool, payload: &Value) -> Result<Value, Value> {
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let rule = decode_rule(payload).map_err(|_| Value::Null)?;
    let replace = match payload.get("replace").filter(|_| upsert) {
        Some(target) => Some(decode_rule(target).map_err(|_| Value::Null)?),
        None => None,
    };
    let _writing = WRITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = dir.join("keybindings.json");
    let error = |detail: &str| json!({"_tag": "KeybindingsConfigParseError", "configPath": path, "detail": detail});
    let mut entries = writable_entries(&path).map_err(error)?;
    let next = if upsert {
        upserted(entries, rule, replace).ok_or_else(|| {
            error("Not enough room to save this shortcut and its inherited shortcuts.")
        })?
    } else {
        let target = identity(&rule);
        entries.retain(|(entry, decoded)| !*decoded || identity(entry) != target);
        entries.into_iter().map(|(entry, _)| entry).collect()
    };
    write_entries(&path, next).map_err(|_| error("failed to write keybindings config"))?;
    let (keybindings, issues) = load(dir);
    Ok(json!({"keybindings": keybindings, "issues": issues}))
}

/// The file's entries, each marked as a rule this build decodes. The rest, such as a typo or a
/// command from a newer build, are written back unchanged.
fn writable_entries(path: &Path) -> Result<Vec<(Value, bool)>, &'static str> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("failed to read keybindings config"),
    };
    let Some(Value::Array(entries)) = parse_lenient_json(&String::from_utf8_lossy(&bytes)) else {
        return Err("expected JSON array");
    };
    Ok(entries
        .into_iter()
        .map(|entry| match decode_rule(&entry) {
            Ok(rule) if compiled(&rule).is_some() => (rule, true),
            _ => (entry, false),
        })
        .collect())
}

/// The new file contents, or `None` when the inherited shortcuts do not fit.
fn upserted(
    entries: Vec<(Value, bool)>,
    rule: Value,
    replace: Option<Value>,
) -> Option<Vec<Value>> {
    let id = identity(&rule);
    let replaced = replace.as_ref().map(identity);
    let command = &rule["command"];
    let default_rules = DEFAULTS["defaultKeybindings"]
        .as_array()
        .expect("default keybindings");
    // A saved rule overrides every inherited default for its command, so the first one for a
    // command also saves the defaults that stay visible.
    let inherits = replace.as_ref().is_none_or(|target| {
        target["command"] == *command && default_rules.iter().any(|d| Some(identity(d)) == replaced)
    }) && !entries
        .iter()
        .any(|(entry, decoded)| *decoded && entry["command"] == *command)
        && compiled(&rule).is_some();
    let mut next = Vec::new();
    if inherits {
        let custom = entries
            .iter()
            .filter(|(_, decoded)| *decoded)
            .filter_map(|(entry, _)| compiled(entry))
            .collect();
        let visible = merge(custom);
        next.extend(
            default_rules
                .iter()
                .filter(|d| {
                    d["command"] == *command
                        && Some(identity(d)) != replaced
                        && identity(d) != id
                        && compiled(d).is_some_and(|d| visible.contains(&d))
                })
                .cloned(),
        );
    }
    let retained: Vec<Value> = entries
        .into_iter()
        .filter(|(entry, decoded)| {
            !*decoded || {
                let existing = Some(identity(entry));
                existing != replaced && existing.as_ref() != Some(&id)
            }
        })
        .map(|(entry, _)| entry)
        .collect();
    let slots = MAX_RULES - 1;
    if !next.is_empty() && retained.len() + next.len() > slots {
        return None;
    }
    let skip = retained.len().saturating_sub(slots);
    next.extend(retained.into_iter().skip(skip));
    next.push(rule);
    Some(next)
}

/// Settings sends targets in its own spelling ("cmd+k" for "meta+k", "a&&b" for "a && b"), so
/// rules compare by their parsed forms.
fn identity(rule: &Value) -> Value {
    let key = rule["key"].as_str().unwrap_or_default();
    let when = rule["when"]
        .as_str()
        .map(|when| parse_when(when).unwrap_or_else(|| when.into()));
    json!([
        rule["command"],
        parse_shortcut(key).unwrap_or_else(|| key.into()),
        when
    ])
}

fn write_entries(path: &Path, entries: Vec<Value>) -> std::io::Result<()> {
    // A symlinked file is written through, not replaced.
    let target = if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink()) {
        fs::canonicalize(path)?
    } else {
        path.to_owned()
    };
    let mut bytes = serde_json::to_vec_pretty(&entries)?;
    bytes.push(b'\n');
    crate::theme_cli::atomic(&target, &bytes)
}

fn compiled(rule: &Value) -> Option<Value> {
    compile_rule(
        rule["key"].as_str()?,
        rule["command"].as_str()?,
        rule["when"].as_str(),
    )
}

/// `KeybindingRule` decode, then `ResolvedKeybindingFromConfig`.
fn resolve_entry(entry: &Value) -> Result<Value, String> {
    compiled(&decode_rule(entry)?).ok_or_else(|| "SchemaError: Invalid keybinding rule".into())
}

/// `KeybindingRule` decode (first failing field in schema order wins): trimmed strings, and no
/// other fields.
fn decode_rule(entry: &Value) -> Result<Value, String> {
    let rule = entry.as_object().ok_or("SchemaError: Expected object")?;
    let get = |name: &str| rule.get(name).ok_or_else(|| fail(name, &["Missing key"]));
    let text = |name: &str, value: &Value, expected: &str, max: usize| {
        let text = js_trim(value.as_str().ok_or_else(|| fail(name, &[expected]))?);
        match text.encode_utf16().count() {
            0 => Err(fail(
                name,
                &["Expected a value with a length of at least 1"],
            )),
            n if n > max => Err(fail(
                name,
                &[&format!("Expected a value with a length of at most {max}")],
            )),
            _ => Ok(text.to_owned()),
        }
    };
    let key = text("key", get("key")?, "Expected string", 64)?;
    let command = get("command")?;
    let Some(command) = command.as_str().filter(|c| is_command(c)) else {
        let commands = DEFAULTS["commands"].as_array().expect("commands");
        let list = commands
            .iter()
            .filter_map(Value::as_str)
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(match command.is_string() {
            true => fail(
                "command",
                &[
                    &format!("Expected {list}"),
                    "Expected a string matching template literal parts",
                ],
            ),
            false => fail("command", &[&format!("Expected {list} | string")]),
        });
    };
    let when = rule
        .get("when")
        .map(|v| text("when", v, "Expected string | undefined", 256))
        .transpose()?;
    let mut decoded = json!({"key": key, "command": command});
    if let Some(when) = when {
        decoded["when"] = when.into();
    }
    Ok(decoded)
}

fn is_command(command: &str) -> bool {
    static SCRIPT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^script\.[a-z0-9][a-z0-9-]{0,23}\.run$").unwrap());
    SCRIPT.is_match(command)
        || DEFAULTS["commands"]
            .as_array()
            .is_some_and(|all| all.iter().any(|c| c == command))
}

/// `compileResolvedKeybindingRule`; field order matches the Node object.
fn compile_rule(key: &str, command: &str, when: Option<&str>) -> Option<Value> {
    let mut rule = json!({"command": command, "shortcut": parse_shortcut(key)?});
    if let Some(when) = when {
        rule["whenAst"] = parse_when(when)?;
    }
    Some(rule)
}

/// JS `/\s/` and `String.prototype.trim`: Rust's whitespace plus U+FEFF, minus U+0085.
const JS_SPACE: &str = r"[\s\x{FEFF}&&[^\x{85}]]";

fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

fn parse_shortcut(value: &str) -> Option<Value> {
    let lowered = value.to_lowercase();
    let mut tokens: Vec<&str> = lowered.split('+').map(js_trim).collect();
    let empty = tokens.iter().rev().take_while(|t| t.is_empty()).count();
    tokens.truncate(tokens.len() - empty);
    match empty {
        0 => {}
        2 => tokens.push("+"),
        _ => return None,
    }
    if tokens.is_empty() || tokens.contains(&"") {
        return None;
    }
    let (mut key, mut flags) = (None, [false; 5]); // meta, ctrl, shift, alt, mod
    for token in tokens {
        match token {
            "cmd" | "meta" => flags[0] = true,
            "ctrl" | "control" => flags[1] = true,
            "shift" => flags[2] = true,
            "alt" | "option" => flags[3] = true,
            "mod" => flags[4] = true,
            _ if key.is_some() || token.contains(is_js_space) => return None,
            "space" => key = Some(" "),
            "esc" => key = Some("escape"),
            _ => key = Some(token),
        }
    }
    let [meta, ctrl, shift, alt, modifier] = flags;
    Some(
        json!({"key": key?, "metaKey": meta, "ctrlKey": ctrl, "shiftKey": shift, "altKey": alt, "modKey": modifier}),
    )
}

/// `parseKeybindingWhenExpression`: `!` binds tighter than `&&`, which binds tighter than `||`.
fn parse_when(expression: &str) -> Option<Value> {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"^(?:{JS_SPACE}+|(&&|\|\||[!()]|[A-Za-z_][A-Za-z0-9_.-]*))"
        ))
        .unwrap()
    });
    struct Parser<'a> {
        tokens: Vec<&'a str>,
        at: usize,
    }
    impl Parser<'_> {
        fn eat(&mut self, token: &str) -> bool {
            let found = self.tokens.get(self.at) == Some(&token);
            self.at += usize::from(found);
            found
        }
        fn primary(&mut self, depth: usize) -> Option<Value> {
            let token = *self
                .tokens
                .get(self.at)
                .filter(|_| depth <= MAX_WHEN_DEPTH)?;
            self.at += 1;
            match token {
                "(" => {
                    let inner = self.binary(depth + 1, 0)?;
                    self.eat(")").then_some(inner)
                }
                _ if token.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => {
                    Some(json!({"type": "identifier", "name": token}))
                }
                _ => None,
            }
        }
        fn unary(&mut self, depth: usize) -> Option<Value> {
            let mut nots = 0;
            while self.eat("!") {
                nots += 1;
                (nots <= MAX_WHEN_DEPTH).then_some(())?;
            }
            let mut node = self.primary(depth)?;
            for _ in 0..nots {
                node = json!({"type": "not", "node": node});
            }
            Some(node)
        }
        /// Level 0 is `||`, 1 is `&&`; both are left-associative.
        fn binary(&mut self, depth: usize, level: usize) -> Option<Value> {
            let Some(&(operator, kind)) = [("||", "or"), ("&&", "and")].get(level) else {
                return self.unary(depth);
            };
            let mut left = self.binary(depth, level + 1)?;
            while self.eat(operator) {
                let right = self.binary(depth, level + 1)?;
                left = json!({"type": kind, "left": left, "right": right});
            }
            Some(left)
        }
    }
    let (mut tokens, mut rest) = (Vec::new(), expression);
    while !rest.is_empty() {
        let found = TOKEN.captures(rest)?;
        tokens.extend(found.get(1).map(|t| t.as_str()));
        rest = &rest[found[0].len()..];
    }
    let mut parser = Parser { tokens, at: 0 };
    let ast = parser.binary(0, 0)?;
    (parser.at == parser.tokens.len()).then_some(ast)
}

/// `fromLenientJson` (packages/shared/src/schemaJson.ts): `//` and `/* */` comments and trailing
/// commas are accepted. A comma right after an opener trails nothing, so it stays and fails.
pub(crate) fn parse_lenient_json(text: &str) -> Option<Value> {
    // A string literal; JS `.` excludes line terminators.
    const STRING: &str = r#""(?:[^"\\]|\\[^\n\r\x{2028}\x{2029}])*""#;
    static COMMENTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"({STRING})|//[^\r\n]*|/\*(?s:.*?)\*/")).unwrap());
    static COMMAS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"({STRING})|([\[{{]{JS_SPACE}*,)|,({JS_SPACE}*[}}\]])"
        ))
        .unwrap()
    });
    let stripped = COMMENTS.replace_all(text, |c: &Captures| {
        if c.get(1).is_some() {
            c[0].to_owned()
        } else {
            " ".into()
        }
    });
    let clean = COMMAS.replace_all(&stripped, |c: &Captures| {
        c.get(3)
            .unwrap_or_else(|| c.get(0).unwrap())
            .as_str()
            .to_owned()
    });
    serde_json::from_str(&clean).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Node's output for fixed inputs, from scripts/gen_config_defaults.mjs.
    static NODE: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../../tests/fixtures/keybindings-node.json")).unwrap()
    });

    fn key_of(value: &str) -> Value {
        parse_shortcut(value).unwrap()["key"].clone()
    }

    fn valid_when(expression: &str) -> bool {
        parse_when(expression).is_some()
    }

    /// Fixtures abbreviate the list of static commands.
    fn expand(message: &Value) -> String {
        let commands = DEFAULTS["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| format!("\"{}\"", c.as_str().unwrap()));
        message
            .as_str()
            .unwrap()
            .replace("{commands}", &commands.collect::<Vec<_>>().join(" | "))
    }

    #[test]
    fn default_rules_compile_to_node_resolved_defaults() {
        let compiled: Vec<Value> = DEFAULTS["defaultKeybindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                compile_rule(
                    r["key"].as_str().unwrap(),
                    r["command"].as_str().unwrap(),
                    r["when"].as_str(),
                )
                .unwrap()
            })
            .collect();
        // Serialized, so object key order is compared too.
        assert_eq!(
            Value::Array(compiled).to_string(),
            Value::Array(defaults().to_vec()).to_string()
        );
    }

    #[test]
    fn shortcuts() {
        assert_eq!(
            parse_shortcut("mod+shift++").unwrap(),
            json!({"key":"+","metaKey":false,"ctrlKey":false,"shiftKey":true,"altKey":false,"modKey":true})
        );
        for (input, key) in [
            ("+", "+"),
            ("mod++", "+"),
            ("space", " "),
            ("Esc", "escape"),
            (" CMD + Option + K ", "k"),
        ] {
            assert_eq!(key_of(input), key, "{input:?}");
        }
        assert_eq!(parse_shortcut("control+a").unwrap()["ctrlKey"], true);
        for invalid in [
            "", "mod", "a+", "mod+", "a+b", "a++", "a+++", "a+ +b", "mod+a b", "+a",
        ] {
            assert_eq!(parse_shortcut(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn when_expressions() {
        assert_eq!(
            parse_when("a").unwrap().to_string(),
            r#"{"type":"identifier","name":"a"}"#
        );
        // `&&` binds tighter than `||`, `!` tightest, and both operators associate left.
        let or = parse_when("a || b && !c || d").unwrap();
        assert_eq!(
            (or["type"].as_str(), or["right"]["name"].as_str()),
            (Some("or"), Some("d"))
        );
        assert_eq!(or["left"]["right"]["type"], "and");
        assert_eq!(or["left"]["right"]["right"]["type"], "not");
        assert_eq!(parse_when("(a || b) && c").unwrap()["type"], "and");
        assert_eq!(parse_when("!!a").unwrap()["node"]["node"]["name"], "a");
        assert_eq!(parse_when("a.b-c_d").unwrap()["name"], "a.b-c_d");
        for invalid in [
            "", "  ", "a &&", "&& a", "a b", "(a", "a)", "()", "a & b", "a | b", "!", "1a", "a ?",
        ] {
            assert!(!valid_when(invalid), "{invalid:?}");
        }
        let nested = |n: usize| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        assert!(valid_when(&nested(64)) && !valid_when(&nested(65)));
        assert!(
            valid_when(&format!("{}a", "!".repeat(64)))
                && !valid_when(&format!("{}a", "!".repeat(65)))
        );
    }

    #[test]
    fn custom_rules_replace_defaults_and_the_list_is_capped() {
        assert_eq!(merge(Vec::new()), defaults());
        let rule = |key: &str, command: &str| compile_rule(key, command, None).unwrap();
        let custom = vec![rule("mod+j", "chat.new"), rule("mod+k", "script.build.run")];
        let merged = merge(custom.clone());
        let replaced = defaults()
            .iter()
            .filter(|d| d["command"] == "chat.new")
            .count();
        assert!(replaced > 0);
        assert_eq!(merged.len(), defaults().len() - replaced + 2);
        assert_eq!(merged[merged.len() - 2..], custom);
        assert_eq!(
            merged.iter().filter(|r| r["command"] == "chat.new").count(),
            1
        );

        let many: Vec<_> = (0..300)
            .map(|i| json!({"key": format!("mod+{i}"), "command": "chat.new"}))
            .collect();
        let (rules, issues) = load_text(&Value::Array(many).to_string());
        assert!(issues.is_empty());
        assert_eq!(
            (rules.len(), rules[0]["shortcut"]["key"].as_str()),
            (MAX_RULES, Some("44"))
        );
    }

    #[test]
    fn lengths_count_utf16_code_units() {
        let key = |key: &str| resolve_entry(&json!({"key": key, "command": "chat.new"}));
        // U+1F600 is one char but two UTF-16 code units.
        assert!(key(&"\u{1F600}".repeat(32)).is_ok());
        assert!(key(&format!("{}b", "\u{1F600}".repeat(31))).is_ok());
        assert!(
            key(&"\u{1F600}".repeat(33))
                .unwrap_err()
                .contains("at most 64")
        );
        let when = |n: usize| {
            resolve_entry(
                &json!({"key": "a", "command": "chat.new", "when": "\u{1F600}".repeat(n)}),
            )
        };
        assert!(!when(128).unwrap_err().contains("length"));
        assert!(when(129).unwrap_err().contains("at most 256"));
        // JS trims U+FEFF but not U+0085.
        assert_eq!(key("\u{feff} A \u{a0}").unwrap()["shortcut"]["key"], "a");
        assert_eq!(key("\u{85}").unwrap()["shortcut"]["key"], "\u{85}");
    }

    #[test]
    fn valid_rules_trim_and_ignore_extra_properties() {
        let entry =
            json!({"key": " mod+k ", "command": "script.a-1.run", "when": " x ", "extra": 1});
        assert_eq!(
            resolve_entry(&entry).unwrap().to_string(),
            r#"{"command":"script.a-1.run","shortcut":{"key":"k","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true},"whenAst":{"type":"identifier","name":"x"}}"#
        );
    }

    #[test]
    fn issues_match_node_byte_for_byte() {
        let (entries, files) = (
            NODE["keybindingIssueFixtures"].as_array().unwrap(),
            NODE["keybindingFileFixtures"].as_array().unwrap(),
        );
        assert!(entries.len() > 30 && files.len() > 10);
        for fixture in entries {
            let message = resolve_entry(&fixture["entry"]).unwrap_err();
            assert_eq!(message, expand(&fixture["message"]), "{}", fixture["entry"]);
        }
        for fixture in files {
            let text = fixture["text"].as_str().unwrap();
            let (keybindings, issues) = load_text(text);
            let summary = |issues: &[Value], expand_messages: bool| -> Vec<_> {
                let message = |i: &Value| {
                    if expand_messages {
                        Value::from(expand(&i["message"]))
                    } else {
                        i["message"].clone()
                    }
                };
                issues
                    .iter()
                    .map(|i| (i["kind"].clone(), i.get("index").cloned(), message(i)))
                    .collect()
            };
            assert_eq!(
                summary(&issues, false),
                summary(fixture["issues"].as_array().unwrap(), true),
                "{text:?}"
            );
            let custom = fixture["custom"].as_array().unwrap();
            assert_eq!(
                keybindings.len() as u64,
                fixture["total"].as_u64().unwrap(),
                "{text:?}"
            );
            assert_eq!(
                &keybindings[keybindings.len() - custom.len()..],
                custom,
                "{text:?}"
            );
        }
    }

    #[test]
    fn files_report_entry_indices() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), (defaults().to_vec(), Vec::new()));

        let path = dir.path().join("keybindings.json");
        let entries = r#"[{"key":"mod+j","command":"chat.new"}, 7, {"key":"a","command":"nope"}, {"key":"a+b","command":"chat.new"}, {"key":"mod+l","command":"script.x.run"}]"#;
        fs::write(&path, entries).unwrap();
        let (keybindings, issues) = load(dir.path());
        let reported: Vec<_> = issues
            .iter()
            .map(|i| (i["kind"].as_str().unwrap(), i["index"].as_u64().unwrap()))
            .collect();
        assert_eq!(
            reported,
            [
                ("keybindings.invalid-entry", 1),
                ("keybindings.invalid-entry", 2),
                ("keybindings.invalid-entry", 3)
            ]
        );
        let tail: Vec<_> = keybindings[keybindings.len() - 2..]
            .iter()
            .map(|r| r["command"].as_str().unwrap())
            .collect();
        assert_eq!(tail, ["chat.new", "script.x.run"]);

        fs::write(&path, r#"{"key":"a"}"#).unwrap();
        let (keybindings, issues) = load(dir.path());
        assert_eq!(keybindings, defaults());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0]["kind"], "keybindings.malformed-config");
        assert!(issues[0].get("index").is_none());
    }
}
