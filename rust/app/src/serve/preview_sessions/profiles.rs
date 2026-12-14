use super::{Reply, Sessions, trimmed};
use serde_json::{Value, json};
use std::{io::Write, path::Path};

#[derive(Default)]
// shortcut: catalog and frame rate have no browser consumers yet; wire them when profile-aware browser contexts are ported.
pub(super) struct Profiles {
    reports: Vec<(String, Value)>,
    catalog: Option<Value>,
    frame_rate: u64,
}

pub(crate) struct Reporter<'a> {
    sessions: &'a Sessions,
    client: String,
}

impl Sessions {
    pub(crate) fn reporter(&self) -> Reporter<'_> {
        Reporter {
            sessions: self,
            client: uuid::Uuid::new_v4().to_string(),
        }
    }
}

impl Reporter<'_> {
    pub(crate) fn report(&self, dir: &Path, input: &Value) -> Reply {
        let report = decode(input).ok_or(Value::Null)?;
        let mut state = self.sessions.profiles.lock().unwrap();
        if let Some(rate) = input.get("recordingFrameRate") {
            state.frame_rate = rate
                .as_u64()
                .filter(|rate| matches!(rate, 30 | 60))
                .ok_or(Value::Null)?;
        }
        state.reports.retain(|(client, _)| client != &self.client);
        state.reports.push((self.client.clone(), report));
        state.rebuild();
        let mut saved = state.catalog.clone().unwrap();
        saved["profiles"]
            .as_array_mut()
            .unwrap()
            .retain(|profile| !matches!(profile["id"].as_str(), Some("default" | "incognito")));
        let path = dir.join("server-browser/reported-profiles.json");
        let save = || -> std::io::Result<()> {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
            file.write_all(saved.to_string().as_bytes())?;
            file.persist(&path).map_err(|error| error.error)?;
            Ok(())
        };
        if let Err(error) = save() {
            eprintln!("failed to save reported browser profiles: {error}");
        }
        Ok(Value::Null)
    }
}

impl Drop for Reporter<'_> {
    fn drop(&mut self) {
        let mut state = self.sessions.profiles.lock().unwrap();
        state.reports.retain(|(client, _)| client != &self.client);
        state.rebuild();
    }
}

impl Profiles {
    fn rebuild(&mut self) {
        let Some((_, latest)) = self.reports.last() else {
            return;
        };
        let mut profiles = vec![
            json!({"id":"default","name":"Default","kind":"persistent"}),
            json!({"id":"incognito","name":"Incognito","kind":"incognito"}),
        ];
        for (_, report) in &self.reports {
            for profile in report["profiles"].as_array().unwrap() {
                let id = profile["id"].as_str().unwrap();
                if matches!(id, "default" | "incognito") {
                    continue;
                }
                let mut profile = profile.clone();
                profile["kind"] = json!("persistent");
                if let Some(old) = profiles.iter_mut().find(|old| old["id"] == id) {
                    *old = profile;
                } else {
                    profiles.push(profile);
                }
            }
        }
        let default = &latest["defaultProfileId"];
        let default = if profiles.iter().any(|p| &p["id"] == default) {
            default.clone()
        } else {
            json!("default")
        };
        self.catalog = Some(json!({"profiles":profiles,"defaultProfileId":default}));
    }
}

fn profile_id(value: &Value) -> Option<&str> {
    trimmed(value, 64).filter(|id| !id.chars().any(char::is_control))
}

fn decode(input: &Value) -> Option<Value> {
    let profiles = input.get("profiles")?.as_array()?;
    if profiles.len() > 24 {
        return None;
    }
    if let Some(rate) = input.get("recordingFrameRate") {
        rate.as_u64().filter(|rate| matches!(rate, 30 | 60))?;
    }
    let profiles = profiles.iter().map(|profile| {
        Some(json!({"id":profile_id(&profile["id"])?,"name":trimmed(&profile["name"],48)?,
            "kind":profile["kind"].as_str().filter(|kind| matches!(*kind,"persistent" | "incognito"))?}))
    }).collect::<Option<Vec<_>>>()?;
    Some(json!({"profiles":profiles,"defaultProfileId":profile_id(&input["defaultProfileId"])?}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_union_disconnect_and_persist_without_shrinking_saved_catalog() {
        let sessions = Sessions::default();
        let dir = tempfile::tempdir().unwrap();
        let a = sessions.reporter();
        let b = sessions.reporter();
        let report = |id: &str| json!({"profiles":[{"id":id,"name":id,"kind":"incognito"}],"defaultProfileId":id});
        a.report(dir.path(), &report("a")).unwrap();
        b.report(dir.path(), &report("b")).unwrap();
        assert_eq!(
            sessions.profiles.lock().unwrap().catalog.as_ref().unwrap()["profiles"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        drop(b);
        assert_eq!(
            sessions.profiles.lock().unwrap().catalog.as_ref().unwrap()["defaultProfileId"],
            "a"
        );
        drop(a);
        let saved: Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("server-browser/reported-profiles.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["profiles"].as_array().unwrap().len(), 2);
        assert_eq!(saved["profiles"][1]["kind"], "persistent");
        assert_eq!(saved["defaultProfileId"], "b");
    }

    #[test]
    fn validates_reports_before_mutating_or_saving() {
        let sessions = Sessions::default();
        let dir = tempfile::tempdir().unwrap();
        let client = sessions.reporter();
        for input in [
            json!({}),
            json!({"profiles":[],"defaultProfileId":"a\0b"}),
            json!({"profiles":[],"defaultProfileId":"default","recordingFrameRate":24}),
            json!({"profiles":[{"id":"a","name":"","kind":"persistent"}],"defaultProfileId":"a"}),
        ] {
            assert_eq!(client.report(dir.path(), &input), Err(Value::Null));
        }
        assert!(!dir.path().join("server-browser").exists());
        client
            .report(
                dir.path(),
                &json!({"profiles":[],"defaultProfileId":"missing","recordingFrameRate":60}),
            )
            .unwrap();
        assert_eq!(
            sessions.profiles.lock().unwrap().catalog.as_ref().unwrap()["defaultProfileId"],
            "default"
        );
    }
}
