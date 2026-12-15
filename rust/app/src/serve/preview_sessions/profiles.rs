use super::{Reply, Sessions, trimmed};
use serde_json::{Value, json};
use std::{io::Write, path::Path};

#[derive(Default)]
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
    pub(in crate::serve) fn resolve_open_profile(
        &self,
        requested: Option<&str>,
    ) -> Result<Option<String>, String> {
        let status = self.profile_status();
        let Some(requested) = requested else {
            return Ok(status["defaultProfileId"].as_str().map(str::to_owned));
        };
        let profiles = status["profiles"].as_array().unwrap();
        let wanted = requested.to_lowercase();
        let matched = profiles
            .iter()
            .find(|profile| profile["id"] == requested)
            .or_else(|| {
                profiles
                    .iter()
                    .find(|profile| profile["name"].as_str().unwrap().to_lowercase() == wanted)
            });
        if let Some(profile) = matched {
            return Ok(Some(profile["id"].as_str().unwrap().to_owned()));
        }
        let choices = profiles
            .iter()
            .map(|profile| {
                format!(
                    "{} (id {})",
                    profile["name"].as_str().unwrap(),
                    profile["id"].as_str().unwrap()
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!(
            "No browser profile is named \"{requested}\". Use one of: {choices}."
        ))
    }

    pub(in crate::serve) fn recording_frame_rate(&self) -> u32 {
        let rate = self.profiles.lock().unwrap().frame_rate;
        if rate == 60 { 60 } else { 30 }
    }

    pub(in crate::serve) fn profile_status(&self) -> Value {
        let state = self.profiles.lock().unwrap();
        let builtins = json!([
            {"id":"default","name":"Default","kind":"persistent"},
            {"id":"incognito","name":"Incognito","kind":"incognito"}
        ]);
        let profiles = state
            .catalog
            .as_ref()
            .map(|catalog| &catalog["profiles"])
            .unwrap_or(&builtins);
        let mut status = json!({"profiles": profiles.as_array().unwrap().iter().map(|profile| {
            let mut value = json!({"id":profile["id"],"name":profile["name"]});
            if profile["kind"] == "incognito" { value["incognito"] = json!(true); }
            value
        }).collect::<Vec<_>>()});
        if let Some(catalog) = &state.catalog {
            status["defaultProfileId"] = catalog["defaultProfileId"].clone();
        }
        status
    }

    pub(in crate::serve) fn new(dir: &Path) -> Self {
        let sessions = Self::default();
        let path = dir.join("server-browser/reported-profiles.json");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let report = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|value| decode(&value, usize::MAX));
                if let Some(mut report) = report {
                    let mut seen = std::collections::HashSet::new();
                    report["profiles"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|profile| seen.insert(profile["id"].as_str().unwrap().to_owned()));
                    let mut state = sessions.profiles.lock().unwrap();
                    state.reports.push((String::new(), report));
                    state.rebuild();
                    state.reports.clear();
                } else if !bytes.is_empty() {
                    eprintln!(
                        "ignoring invalid saved browser profiles: {}",
                        path.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("failed to read saved browser profiles: {error}"),
        }
        sessions
    }

    pub(crate) fn reporter(&self) -> Reporter<'_> {
        Reporter {
            sessions: self,
            client: uuid::Uuid::new_v4().to_string(),
        }
    }
}

impl Reporter<'_> {
    pub(crate) fn report(&self, dir: &Path, input: &Value) -> Reply {
        let report = decode(input, 24).ok_or(Value::Null)?;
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

fn decode(input: &Value, max_profiles: usize) -> Option<Value> {
    let profiles = input.get("profiles")?.as_array()?;
    if profiles.len() > max_profiles {
        return None;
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
    fn open_profile_selection_matches_node() {
        let sessions = Sessions::default();
        assert_eq!(sessions.resolve_open_profile(None).unwrap(), None);
        assert_eq!(
            sessions.resolve_open_profile(Some("INCOGNITO")).unwrap(),
            Some("incognito".into())
        );
        assert!(
            sessions
                .resolve_open_profile(Some("missing"))
                .unwrap_err()
                .contains("Default (id default), Incognito (id incognito)")
        );
        let dir = tempfile::tempdir().unwrap();
        let reporter = sessions.reporter();
        reporter
            .report(
                dir.path(),
                &json!({"profiles":[
            {"id":"profile-work","name":"Work","kind":"persistent"},
            {"id":"Work","name":"Other","kind":"persistent"}
        ],"defaultProfileId":"profile-work"}),
            )
            .unwrap();
        assert_eq!(
            sessions.resolve_open_profile(None).unwrap(),
            Some("profile-work".into())
        );
        assert_eq!(
            sessions.resolve_open_profile(Some("WORK")).unwrap(),
            Some("profile-work".into())
        );
        assert_eq!(
            sessions.resolve_open_profile(Some("Work")).unwrap(),
            Some("Work".into())
        );
        drop(reporter);
        let loaded = Sessions::new(dir.path());
        assert_eq!(
            loaded.resolve_open_profile(Some("work")).unwrap(),
            Some("profile-work".into())
        );
        assert_eq!(
            loaded.resolve_open_profile(None).unwrap(),
            Some("profile-work".into())
        );
    }

    #[test]
    fn reloads_saved_union_without_applying_the_client_report_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server-browser/reported-profiles.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let profiles = (0..30)
            .map(|i| json!({"id":format!("p{i}"),"name":"Saved","kind":"persistent"}))
            .collect::<Vec<_>>();
        let saved = json!({"profiles":profiles,"defaultProfileId":"p29"});
        std::fs::write(&path, saved.to_string()).unwrap();
        let sessions = Sessions::new(dir.path());
        assert_eq!(
            sessions.profiles.lock().unwrap().catalog.as_ref().unwrap()["profiles"]
                .as_array()
                .unwrap()
                .len(),
            32
        );
        assert_eq!(
            sessions.profiles.lock().unwrap().catalog.as_ref().unwrap()["defaultProfileId"],
            "p29"
        );
        let duplicate = json!({"profiles":[
            {"id":"work","name":"First","kind":"incognito"},
            {"id":"work","name":"Last","kind":"persistent"}
        ],"defaultProfileId":"missing","recordingFrameRate":24});
        std::fs::write(&path, duplicate.to_string()).unwrap();
        let loaded = Sessions::new(dir.path());
        let catalog = loaded.profiles.lock().unwrap().catalog.clone().unwrap();
        assert_eq!(
            catalog["profiles"][2],
            json!({"id":"work","name":"First","kind":"persistent"})
        );
        assert_eq!(catalog["defaultProfileId"], "default");
        let client = sessions.reporter();
        client
            .report(
                dir.path(),
                &json!({"profiles":[],"defaultProfileId":"default"}),
            )
            .unwrap();
        assert_eq!(
            sessions.profiles.lock().unwrap().catalog.as_ref().unwrap()["profiles"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        for invalid in ["not json", r#"{"profiles":[],"defaultProfileId":""}"#] {
            std::fs::write(&path, invalid).unwrap();
            assert!(
                Sessions::new(dir.path())
                    .profiles
                    .lock()
                    .unwrap()
                    .catalog
                    .is_none()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }
    }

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
            sessions.profile_status()["profiles"][3],
            json!({"id":"b","name":"b"})
        );
        assert_eq!(sessions.profile_status()["defaultProfileId"], "b");
        assert_eq!(
            sessions.profiles.lock().unwrap().catalog.as_ref().unwrap()["profiles"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        drop(b);
        assert_eq!(sessions.profile_status()["defaultProfileId"], "a");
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
        assert_eq!(sessions.recording_frame_rate(), 30);
        assert_eq!(sessions.profile_status()["profiles"][1]["incognito"], true);
        assert!(sessions.profile_status().get("defaultProfileId").is_none());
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
        assert_eq!(sessions.recording_frame_rate(), 60);
        assert_eq!(sessions.profile_status()["defaultProfileId"], "default");
        client
            .report(
                dir.path(),
                &json!({"profiles":[],"defaultProfileId":"default"}),
            )
            .unwrap();
        assert_eq!(sessions.recording_frame_rate(), 60);
        client
            .report(
                dir.path(),
                &json!({"profiles":[],"defaultProfileId":"default","recordingFrameRate":30}),
            )
            .unwrap();
        drop(client);
        assert_eq!(sessions.recording_frame_rate(), 30);
    }
}
