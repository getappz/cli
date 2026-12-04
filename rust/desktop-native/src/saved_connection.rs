use eframe::egui;
use keyring::{Entry, Error};
use serde::{Deserialize, Serialize};
use std::sync::mpsc::{self, Receiver};

#[derive(Serialize, Deserialize)]
pub struct Saved {
    pub url: String,
    pub token: String,
}

pub enum Operation {
    Load,
    Save(Saved),
    Forget,
}
pub enum Outcome {
    Loaded(Option<Saved>),
    Saved,
    Forgotten,
}

impl Operation {
    fn execute(self, entry: &Entry) -> Result<Outcome, &'static str> {
        match self {
            Self::Load => match entry.get_password() {
                Ok(value) => serde_json::from_str::<Saved>(&value)
                    .ok().filter(|c| !c.url.trim().is_empty() && !c.token.trim().is_empty())
                    .map(|c| Outcome::Loaded(Some(c)))
                    .ok_or("The saved connection could not be read. Enter the connection details again."),
                Err(Error::NoEntry) => Ok(Outcome::Loaded(None)),
                Err(_) => Err("Could not read the operating system keyring."),
            },
            Self::Save(saved) => {
                let text = serde_json::to_string(&saved).map_err(|_| "Could not encode the connection.")?;
                entry.set_password(&text).map(|_| Outcome::Saved)
                    .map_err(|_| "Could not save the connection in the operating system keyring.")
            }
            Self::Forget => match entry.delete_credential() {
                Ok(()) | Err(Error::NoEntry) => Ok(Outcome::Forgotten),
                Err(_) => Err("Could not remove the saved connection from the operating system keyring."),
            }
        }
    }
}

#[derive(Default)]
pub struct Keyring {
    loading: bool,
    pending: Option<Receiver<Result<Outcome, &'static str>>>,
}
impl Keyring {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn loading(&self) -> bool {
        self.busy() && self.loading
    }
    pub fn skip_load(&mut self) {
        if self.loading() {
            self.pending = None;
        }
    }
    pub fn start(&mut self, operation: Operation, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        self.loading = matches!(operation, Operation::Load);
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = Entry::new("T3 Code Native Desktop", "saved-connection")
                .map_err(|_| "Operating system keyring unavailable.")
                .and_then(|entry| operation.execute(&entry));
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self) -> Option<Result<Outcome, &'static str>> {
        let result = match self.pending.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("Operating system keyring unavailable."),
        };
        self.pending = None;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyring_keeps_the_origin_with_its_token_and_forgets_both() {
        let credential = keyring::mock::default_credential_builder()
            .build(None, "test", "temp")
            .unwrap();
        let entry = Entry::new_with_credential(credential);
        assert!(matches!(
            Operation::Load.execute(&entry),
            Ok(Outcome::Loaded(None))
        ));
        Operation::Save(Saved {
            url: "https://example.invalid".into(),
            token: "sample".into(),
        })
        .execute(&entry)
        .unwrap();
        let Ok(Outcome::Loaded(Some(saved))) = Operation::Load.execute(&entry) else {
            panic!("missing entry")
        };
        assert_eq!(
            (saved.url.as_str(), saved.token.as_str()),
            ("https://example.invalid", "sample")
        );
        entry.set_password("broken").unwrap();
        assert!(Operation::Load.execute(&entry).is_err());
        Operation::Forget.execute(&entry).unwrap();
        Operation::Forget.execute(&entry).unwrap();
        assert!(matches!(
            Operation::Load.execute(&entry),
            Ok(Outcome::Loaded(None))
        ));
    }
}
