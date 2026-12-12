//! Node's `gitHubIssueTemplates.ts`: markdown templates as GitHub lists them, and typed issue
//! forms flattened to a body.
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(untagged)]
enum Names {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Choice {
    Label(String),
    Option {
        label: String,
        required: Option<bool>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Defaults {
    One(i64),
    Many(Vec<i64>),
}

#[derive(Default, Deserialize)]
struct Attributes {
    label: Option<String>,
    description: Option<String>,
    value: Option<String>,
    placeholder: Option<String>,
    render: Option<String>,
    multiple: Option<bool>,
    default: Option<Defaults>,
    options: Option<Vec<Choice>>,
}

#[derive(Default, Deserialize)]
struct Validations {
    required: Option<bool>,
    accept: Option<String>,
}

#[derive(Deserialize)]
struct Field {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    attributes: Option<Attributes>,
    validations: Option<Validations>,
}

#[derive(Deserialize)]
struct Form {
    name: String,
    description: String,
    title: Option<String>,
    labels: Option<Names>,
    assignees: Option<Names>,
    body: Vec<Field>,
}

#[derive(Default, Deserialize)]
struct Config {
    blank_issues_enabled: Option<bool>,
}

fn names(value: Option<Names>) -> Vec<String> {
    let all = match value {
        Some(Names::One(list)) => list.split(',').map(str::to_owned).collect(),
        Some(Names::Many(list)) => list,
        None => Vec::new(),
    };
    all.iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

fn markdown(field: Field) -> String {
    let attributes = field.attributes.unwrap_or_default();
    let validations = field.validations.unwrap_or_default();
    if field.kind == "markdown" {
        return attributes.value.unwrap_or_default();
    }
    let present = |text: Option<String>| text.filter(|text| !text.is_empty());
    let title = attributes.label.or(field.id);
    let mut sections = vec![format!("### {}", title.as_deref().unwrap_or(&field.kind))];
    sections.extend(present(attributes.description));
    if validations.required == Some(true) {
        sections.push("Required.".into());
    }
    if let Some(placeholder) = present(attributes.placeholder) {
        sections.push(format!(
            "Example:\n> {}",
            placeholder.trim().replace('\n', "\n> ")
        ));
    }
    sections.extend(present(attributes.render).map(|render| format!("Format: {render}")));
    sections.extend(present(validations.accept).map(|accept| format!("Accepted files: {accept}")));
    let options = attributes.options.unwrap_or_default();
    if field.kind == "checkboxes" {
        let lines: Vec<String> = options
            .iter()
            .map(|option| match option {
                Choice::Label(label) => format!("- [ ] {label}"),
                Choice::Option { label, required } => {
                    let mark = if *required == Some(true) {
                        " (required)"
                    } else {
                        ""
                    };
                    format!("- [ ] {label}{mark}")
                }
            })
            .collect();
        sections.push(lines.join("\n"));
    } else if field.kind == "dropdown" {
        let defaults = match attributes.default {
            Some(Defaults::One(index)) => vec![index],
            Some(Defaults::Many(indices)) => indices,
            None => Vec::new(),
        };
        sections.push(
            if attributes.multiple == Some(true) {
                "Choose one or more:"
            } else {
                "Choose one:"
            }
            .into(),
        );
        let lines: Vec<String> = options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let (Choice::Label(label) | Choice::Option { label, .. }) = option;
                let mark = if defaults.contains(&(index as i64)) {
                    " (default)"
                } else {
                    ""
                };
                format!("- {label}{mark}")
            })
            .collect();
        sections.push(lines.join("\n"));
    }
    sections.extend(present(attributes.value));
    sections.retain(|section| !section.is_empty());
    sections.join("\n\n")
}

fn form(text: &str) -> Option<Form> {
    serde_yaml_ng::from_str::<Form>(text)
        .ok()
        .filter(|form| !form.name.trim().is_empty())
}

/// `None` when the file is not a readable configuration.
fn blank_issues(text: &str) -> Option<bool> {
    let config: Option<Config> = serde_yaml_ng::from_str(text).ok()?;
    Some(config.unwrap_or_default().blank_issues_enabled.unwrap_or(true))
}

/// `repository` is the answer to [`QUERY`]; the error is what Node reports.
pub(super) fn read(repository: &Value) -> Result<Value, &'static str> {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let each = |connection: &Value, key: &str| -> Vec<Value> {
        list(&connection["nodes"])
            .iter()
            .filter(|node| node[key].is_string())
            .map(|node| node[key].clone())
            .collect()
    };
    // Keyed by file name, so a form replaces the listing GitHub gave for the same file.
    let mut templates: Vec<(String, Value)> = Vec::new();
    for template in list(&repository["issueTemplates"]) {
        let file = template["filename"].as_str().unwrap_or_default();
        if file.trim().is_empty() {
            continue;
        }
        let text = |key: &str| template[key].as_str().unwrap_or_default();
        let name = file.rsplit('/').next().unwrap_or(file).to_owned();
        templates.push((
            name,
            json!({"key":file,"name":template["name"],"about":text("about"),
                "title":text("title"),"body":text("body"),
                "labels":each(&template["labels"], "name"),
                "assignees":each(&template["assignees"], "login")}),
        ));
    }
    let mut blank = true;
    for entry in list(&repository["templateDirectory"]["entries"]) {
        let file = entry["name"].as_str().unwrap_or_default();
        let lower = file.to_ascii_lowercase();
        if !lower.ends_with(".yml") && !lower.ends_with(".yaml") {
            continue;
        }
        let blob = &entry["object"];
        let text = blob["text"]
            .as_str()
            .filter(|_| blob["isTruncated"] != true)
            .ok_or("GitHub returned incomplete issue template contents.")?;
        if matches!(lower.as_str(), "config.yml" | "config.yaml") {
            blank = blank_issues(text)
                .ok_or("The repository has an unreadable issue template or configuration.")?;
        } else if let Some(form) = form(text) {
            let template = json!({"key":file,"name":form.name.trim(),"about":form.description,
                "title":form.title.unwrap_or_default(),"labels":names(form.labels),
                "assignees":names(form.assignees),
                "body":form.body.into_iter().map(markdown).filter(|part| !part.is_empty())
                    .collect::<Vec<_>>().join("\n\n")});
            match templates.iter_mut().find(|(name, _)| name == file) {
                Some(found) => found.1 = template,
                None => templates.push((file.to_owned(), template)),
            }
        }
    }
    Ok(json!({
        "templates":templates.into_iter().map(|(_, template)| template).collect::<Vec<_>>(),
        "blankIssuesEnabled":blank,
    }))
}

pub(super) const QUERY: &str = "query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    templateDirectory: object(expression: \"HEAD:.github/ISSUE_TEMPLATE\") {
      ... on Tree { entries { name object { ... on Blob { text isTruncated } } } }
    }
    issueTemplates {
      filename name about title body
      assignees(first: 25) { nodes { login } }
      labels(first: 50) { nodes { name } }
    }
  }
}";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_becomes_a_body_and_replaces_the_listing_of_its_file() {
        let form = "name: Bug\ndescription: Report\nlabels: bug, ui\nbody:\n\
            - type: markdown\n  attributes:\n    value: Thanks\n\
            - type: dropdown\n  id: os\n  attributes:\n    options: [mac, win]\n    default: 1\n  validations:\n    required: true\n\
            - type: checkboxes\n  attributes:\n    label: Terms\n    options:\n    - label: Agree\n      required: true\n";
        let blob = |name: &str, text: &str| json!({"name":name,"object":{"text":text,"isTruncated":false}});
        let repository = json!({
            "issueTemplates":[
                {"filename":"bug.yml","name":"Listed","labels":{"nodes":[]},"assignees":{"nodes":[]}},
                {"filename":".github/ISSUE_TEMPLATE/idea.md","name":"Idea","body":"why",
                    "labels":{"nodes":[{"name":"idea"}]},"assignees":{"nodes":[{"login":"a"}]}},
            ],
            "templateDirectory":{"entries":[
                blob("bug.yml", form),
                blob("broken.yml", "name: [\n"),
                blob("config.yml", "blank_issues_enabled: false\n"),
                {"name":"idea.md","object":{}},
            ]},
        });
        let found = read(&repository).unwrap();
        assert_eq!(found["blankIssuesEnabled"], false);
        assert_eq!(
            found["templates"],
            json!([
                {"key":"bug.yml","name":"Bug","about":"Report","title":"","labels":["bug","ui"],
                    "assignees":[],
                    "body":"Thanks\n\n### os\n\nRequired.\n\nChoose one:\n\n- mac\n- win (default)\n\n### Terms\n\n- [ ] Agree (required)"},
                {"key":".github/ISSUE_TEMPLATE/idea.md","name":"Idea","about":"","title":"",
                    "body":"why","labels":["idea"],"assignees":["a"]},
            ])
        );
    }

    #[test]
    fn unreadable_configuration_or_cut_off_contents_are_refused() {
        let entry = |name: &str, object: Value| {
            json!({"templateDirectory":{"entries":[{"name":name,"object":object}]}})
        };
        assert!(read(&entry("config.yml", json!({"text":": :"}))).is_err());
        assert!(read(&entry("a.yml", json!({"text":"x","isTruncated":true}))).is_err());
        assert_eq!(read(&json!({})).unwrap()["blankIssuesEnabled"], true);
    }
}
