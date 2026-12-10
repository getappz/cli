use super::Provider;
use serde_json::Value;
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) struct Launch {
    pub executable: PathBuf,
    pub environment: Vec<(String, String)>,
    pub config: Value,
    pub args: Vec<String>,
    pi_entry: Option<PathBuf>,
    /// A managed Codex title owns its token listener and runtime until its children exit.
    managed: Option<(crate::codex_managed::Broker, File)>,
}

impl Launch {
    pub(crate) fn new(
        dir: &Path,
        id: &str,
        driver: &str,
        instance: &Value,
    ) -> Result<Self, String> {
        let mut filtered = instance.clone();
        // Excluded rows must not unlock a vault, so drop them before resolution.
        if let Some(rows) = filtered
            .get_mut("environment")
            .and_then(Value::as_array_mut)
        {
            rows.retain(|row| !row["name"].as_str().is_some_and(super::title_forbidden_env));
        }
        let environment = crate::serve::provider_configuration::environment(dir, id, &filtered)?;
        let config = crate::serve::provider_configuration::launch_config(
            dir,
            id,
            driver,
            instance["config"].clone(),
        )?;
        Ok(Self {
            executable: PathBuf::new(),
            environment,
            config,
            args: Vec::new(),
            pi_entry: None,
            managed: None,
        })
    }

    pub(crate) fn binary(&self, provider: Provider, name: &Path) -> Result<PathBuf, String> {
        super::binary(&super::binary_on_instance_path(
            provider,
            name.to_owned(),
            &self.environment,
        )?)
    }

    pub(crate) fn configure_pi(&mut self, name: &Path) -> Result<(), String> {
        let command = super::pi::command(name, &self.environment)?;
        self.executable = command.get_program().into();
        // The Windows npm shim runs as Node plus the package entry point.
        self.pi_entry = command.get_args().next().map(PathBuf::from);
        Ok(())
    }

    /// Prepares the same private runtime that managed Codex turns use.
    pub(crate) fn managed_codex(
        &mut self,
        dir: &Path,
        id: &str,
        instance: &Value,
    ) -> Result<(), String> {
        let broker = crate::codex_managed::Broker::default();
        let launch = broker.prepare(dir, id, instance, std::mem::take(&mut self.environment))?;
        self.executable = launch.executable;
        self.environment = launch.environment;
        self.args = launch.launch_args;
        self.managed = Some((broker, launch.runtime_lease));
        Ok(())
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = super::title_command(&self.executable, &self.environment);
        if self.managed.is_some() {
            crate::codex_managed::apply_environment(&mut command, &self.environment, &self.args);
        }
        if let Some(entry) = &self.pi_entry {
            command.arg(entry);
        }
        command
    }
}
