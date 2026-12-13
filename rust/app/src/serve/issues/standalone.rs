//! Node's standalone trackers, the ones connected in settings rather than found on a checkout.
use super::{jira, linear};
use serde_json::Value;
use std::path::Path;

pub(crate) use linear::{Api, Failure};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standalone {
    Linear,
    Jira,
}

impl Standalone {
    /// The order Node's registry lists them in.
    pub(crate) const ALL: [Self; 2] = [Self::Linear, Self::Jira];

    pub(crate) fn of(tracker: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.tracker() == tracker)
    }

    pub(crate) fn tracker(self) -> &'static str {
        match self {
            Self::Linear => linear::TRACKER,
            Self::Jira => jira::TRACKER,
        }
    }

    pub(crate) fn host(self) -> &'static str {
        match self {
            Self::Linear => linear::HOST,
            Self::Jira => jira::HOST,
        }
    }

    pub(crate) fn capabilities(self) -> Value {
        match self {
            Self::Linear => linear::capabilities(),
            Self::Jira => jira::capabilities(),
        }
    }

    pub(crate) fn secret_name(self, account: Option<&str>) -> String {
        match self {
            Self::Linear => linear::secret_name(account),
            Self::Jira => jira::secret_name(account),
        }
    }

    /// An issue's link, as the workspace, scope and key it names.
    pub(crate) fn parse_url(self, url: &str) -> Option<(String, String, String)> {
        match self {
            Self::Linear => linear::parse_url(url),
            Self::Jira => jira::parse_url(url),
        }
    }

    /// The operations of one saved account.
    pub(crate) fn api(self, dir: &Path, account: Option<&str>) -> Box<Api<'static>> {
        match self {
            Self::Linear => Box::new(linear::api(dir, account)),
            Self::Jira => Box::new(jira::api(dir, account)),
        }
    }

    /// The handle listings name the signed-in person by.
    pub(crate) fn viewer(self, api: &Api) -> Result<String, Failure> {
        match self {
            Self::Linear => linear::viewer(api),
            Self::Jira => jira::viewer(api),
        }
    }

    pub(crate) fn list(
        self,
        api: &Api,
        scope: &str,
        input: &Value,
        viewer: Option<&str>,
        cursor: Option<&Value>,
        limit: u64,
    ) -> Result<(Vec<Value>, Value), Failure> {
        match self {
            Self::Linear => linear::list(api, scope, input, viewer, cursor, limit),
            // JQL names the signed-in person itself.
            Self::Jira => jira::list(api, scope, input, cursor, limit),
        }
    }

    pub(crate) fn detail(self, api: &Api, key: &str) -> Result<Value, Failure> {
        match self {
            Self::Linear => linear::detail(api, key),
            Self::Jira => jira::detail(api, key),
        }
    }

    pub(crate) fn run(
        self,
        name: &str,
        scope: &str,
        input: &Value,
        api: &Api,
    ) -> Result<Value, Failure> {
        match self {
            Self::Linear => linear::run(name, scope, input, api),
            Self::Jira => jira::run(name, scope, input, api),
        }
    }
}
