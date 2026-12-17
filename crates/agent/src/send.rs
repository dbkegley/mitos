use std::{fs, io::ErrorKind, path::Path};

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;

use crate::{AgentSession, SessionRegistry};

/// Agent integration settings. Each supported harness has a built-in
/// delivery path, so the only setting is whether the integration is on.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    enabled: Option<bool>,
}

pub enum Sender {
    /// Codex queues the prompt through its App Server.
    #[cfg(feature = "codex")]
    Codex,
    /// The session's Mitos MCP connection passes the prompt to a Claude Code
    /// channel.
    Channel(SessionRegistry),
}

impl Config {
    pub fn load(config_dir: &Path, workspace_file: Option<&Path>) -> Result<Self> {
        let mut config = Self::read(&config_dir.join("agents.toml"))?;
        if let Some(path) = workspace_file {
            config.apply_workspace(Self::read(path)?);
        }
        Ok(config)
    }

    fn read(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(config) => {
                toml::from_str(&config).with_context(|| format!("reading {}", path.display()))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn apply_workspace(&mut self, workspace: Self) {
        self.enabled = workspace.enabled.or(self.enabled);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or_default()
    }

    pub fn sender(self, session: &AgentSession, registry: &SessionRegistry) -> Result<Sender> {
        ensure!(self.enabled(), "Agent integration is disabled");
        match session.harness.as_deref() {
            #[cfg(feature = "codex")]
            Some("codex") => Ok(Sender::Codex),
            #[cfg(not(feature = "codex"))]
            Some("codex") => bail!("Codex support is disabled in this build"),
            Some("claude") => Ok(Sender::Channel(registry.clone())),
            Some(harness) => bail!("Mitos does not support the {harness} harness"),
            None => bail!("The agent session did not register a harness"),
        }
    }
}

impl Sender {
    pub async fn send(&self, session: &AgentSession, prompt: &str) -> Result<()> {
        match self {
            #[cfg(feature = "codex")]
            Self::Codex => crate::codex::queue(&session.session_id, prompt).await,
            Self::Channel(registry) => registry.deliver(session, prompt).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(harness: &str) -> AgentSession {
        AgentSession {
            session_id: "session".into(),
            harness: Some(harness.into()),
            label: None,
        }
    }

    #[cfg(feature = "codex")]
    #[test]
    fn codex_uses_the_app_server() -> Result<()> {
        let registry = SessionRegistry::default();
        let config: Config = toml::from_str("enabled = true")?;
        assert!(matches!(
            config.sender(&session("codex"), &registry)?,
            Sender::Codex
        ));
        assert!(Config::default()
            .sender(&session("codex"), &registry)
            .is_err());
        Ok(())
    }

    #[test]
    fn claude_code_uses_a_channel() -> Result<()> {
        let registry = SessionRegistry::default();
        let config: Config = toml::from_str("enabled = true")?;
        assert!(matches!(
            config.sender(&session("claude"), &registry)?,
            Sender::Channel(_)
        ));
        Ok(())
    }

    #[test]
    fn other_harnesses_and_sender_settings_are_rejected() -> Result<()> {
        let config: Config = toml::from_str("enabled = true")?;
        assert!(config
            .sender(&session("other"), &SessionRegistry::default())
            .is_err());
        assert!(
            toml::from_str::<Config>("enabled = true\n[codex.send]\ncommand = 'codex'").is_err()
        );
        Ok(())
    }

    #[test]
    fn workspace_overrides_enabled() -> Result<()> {
        let mut config: Config = toml::from_str("enabled = true")?;
        config.apply_workspace(Config::default());
        assert!(config.enabled());
        config.apply_workspace(toml::from_str("enabled = false")?);
        assert!(!config.enabled());
        Ok(())
    }
}
