use eframe::egui;

#[derive(Default, PartialEq)]
struct Credentials {
    url: String,
    token: String,
}

impl Credentials {
    fn complete(&self) -> bool {
        !self.url.trim().is_empty() && !self.token.trim().is_empty()
    }

    fn fields(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let url = ui.label("Server URL");
        ui.add(
            egui::TextEdit::singleline(&mut self.url)
                .desired_width(360.)
                .hint_text("https://t3.example.com"),
        )
        .labelled_by(url.id);
        let token = ui.label("Session token");
        ui.add(
            egui::TextEdit::singleline(&mut self.token)
                .desired_width(360.)
                .password(true),
        )
        .labelled_by(token.id);
        ui.add_enabled(self.complete(), egui::Button::new("Connect"))
    }
}

pub struct ConnectionForm {
    active: Option<Credentials>,
    editing: Option<Credentials>,
    editor_id: u64,
}

impl ConnectionForm {
    pub fn launch(
        packaged: bool,
        benchmark: bool,
        url: Option<String>,
        token: Option<String>,
    ) -> Option<Self> {
        if benchmark || (!packaged && url.is_none() && token.is_none()) {
            return None;
        }
        let mut input = Credentials {
            url: url.unwrap_or_default().trim().into(),
            token: token.unwrap_or_default().trim().into(),
        };
        let (active, editing) = if input.complete() {
            (Some(input), None)
        } else {
            input.token.clear();
            (None, Some(input))
        };
        Some(Self {
            active,
            editing,
            editor_id: 0,
        })
    }

    pub fn values(&self) -> Option<(&str, &str)> {
        self.active
            .as_ref()
            .map(|c| (c.url.as_str(), c.token.as_str()))
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn edit(&mut self) {
        self.editor_id += 1;
        self.editing = Some(Credentials {
            url: self
                .active
                .as_ref()
                .map(|c| c.url.clone())
                .unwrap_or_default(),
            token: String::new(),
        });
    }

    fn accept(&mut self) -> Option<bool> {
        if !self.editing.as_ref()?.complete() {
            return None;
        }
        let mut next = self.editing.take()?;
        next.url = next.url.trim().into();
        next.token = next.token.trim().into();
        let changed = self.active.as_ref() != Some(&next);
        self.active = Some(next);
        Some(changed)
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Option<bool> {
        let fields = self.editing.as_mut()?;
        ui.heading("Connect to T3");
        if self.active.is_some() {
            ui.label("Changing the server or token clears this window’s drafts.");
        }
        let connect = ui
            .push_id(("connection-form", self.editor_id), |ui| fields.fields(ui))
            .inner;
        if connect.clicked() {
            return self.accept();
        }
        if self.active.is_some() && ui.button("Cancel").clicked() {
            self.editing = None;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_startup_prompts_while_checkout_replay_and_benchmark_stay_isolated() {
        let fresh = ConnectionForm::launch(true, false, None, None).unwrap();
        assert!(fresh.is_editing());
        assert_eq!(fresh.values(), None);
        let partial = ConnectionForm::launch(true, false, None, Some("old-token".into())).unwrap();
        assert!(partial.editing.unwrap().token.is_empty());
        assert!(ConnectionForm::launch(false, false, None, None).is_none());
        assert!(
            ConnectionForm::launch(false, true, Some("server".into()), Some("token".into()))
                .is_none()
        );
        let configured =
            ConnectionForm::launch(true, false, Some("server".into()), Some("token".into()))
                .unwrap();
        assert!(!configured.is_editing());
        assert_eq!(configured.values(), Some(("server", "token")));
    }

    #[test]
    fn only_changed_credentials_reset_the_workspace() {
        let mut form =
            ConnectionForm::launch(true, false, Some("first".into()), Some("one".into())).unwrap();
        form.edit();
        assert!(form.editing.as_ref().unwrap().token.is_empty());
        assert_eq!(form.accept(), None);
        form.editing.as_mut().unwrap().token = " one ".into();
        assert_eq!(form.accept(), Some(false));
        form.edit();
        form.editing.as_mut().unwrap().token = "two".into();
        assert_eq!(form.accept(), Some(true));
        form.edit();
        form.editing = Some(Credentials {
            url: "second".into(),
            token: "two".into(),
        });
        assert_eq!(form.accept(), Some(true));
    }

    #[test]
    fn connect_button_requires_both_fields_and_accepts_a_click() {
        let ctx = egui::Context::default();
        let mut credentials = Credentials {
            url: "https://example.test".into(),
            token: String::new(),
        };
        let frame = |data: &mut Credentials, events| {
            let mut state = (egui::Rect::NOTHING, false, false);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let button = data.fields(ui);
                    state = (button.rect, button.enabled(), button.clicked());
                },
            );
            output.textures_delta.clear();
            state
        };
        assert!(!frame(&mut credentials, vec![]).1);
        credentials.token = "example-token".into();
        let (rect, enabled, _) = frame(&mut credentials, vec![]);
        assert!(enabled);
        let pos = rect.center();
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            &mut credentials,
            vec![egui::Event::PointerMoved(pos), click(true)],
        );
        assert!(frame(&mut credentials, vec![click(false)]).2);
    }
}
