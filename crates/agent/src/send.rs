use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use tokio::process::Command;

use crate::AgentSession;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Config {
    enabled: Option<bool>,
    #[serde(flatten)]
    harnesses: HashMap<String, Harness>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Harness {
    send: Option<CommandSender>,
}

const SESSION_ID: &str = "{session_id}";
const PROMPT: &str = "{prompt}";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandSender {
    command: PathBuf,
    args: Vec<String>,
}

pub enum Sender {
    #[cfg(feature = "codex")]
    Codex,
    Command {
        command: PathBuf,
        args: Vec<String>,
    },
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
        self.harnesses.extend(workspace.harnesses);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or_default()
    }

    pub fn sender(mut self, session: &AgentSession) -> Result<Sender> {
        ensure!(self.enabled(), "Agent integration is disabled");
        let harness = session
            .harness
            .as_deref()
            .context("The agent session did not register a harness")?;
        if harness == "codex" {
            #[cfg(feature = "codex")]
            return Ok(Sender::Codex);
            #[cfg(not(feature = "codex"))]
            anyhow::bail!("Codex support is disabled in this build");
        }
        let sender = self
            .harnesses
            .remove(harness)
            .and_then(|harness| harness.send)
            .with_context(|| format!("No sender configured for {harness} in agents.toml"))?;
        ensure!(
            !sender.command.as_os_str().is_empty(),
            "The agent sender has no executable"
        );
        ensure!(
            sender.args.iter().any(|arg| arg.ends_with(SESSION_ID))
                && sender.args.iter().any(|arg| arg.ends_with(PROMPT)),
            "Agent sender arguments must end with {SESSION_ID} and {PROMPT} placeholders",
        );
        Ok(Sender::Command {
            command: sender.command,
            args: sender.args,
        })
    }
}

impl Sender {
    pub async fn send(&self, session: &AgentSession, prompt: &str) -> Result<()> {
        let (command, args) = match self {
            #[cfg(feature = "codex")]
            Self::Codex => return crate::codex::queue(&session.session_id, prompt).await,
            Self::Command { command, args } => (command, args),
        };
        let args = args.iter().map(|arg| {
            if let Some(prefix) = arg.strip_suffix(SESSION_ID) {
                format!("{prefix}{}", session.session_id)
            } else if let Some(prefix) = arg.strip_suffix(PROMPT) {
                format!("{prefix}{prompt}")
            } else {
                arg.clone()
            }
        });
        let status = tokio::time::timeout(
            Duration::from_secs(30),
            Command::new(command)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .context("Agent sender timed out")?
        .with_context(|| format!("Could not run {}", command.display()))?;
        ensure!(status.success(), "Agent sender exited with {status}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "codex")]
    #[test]
    fn codex_always_uses_the_app_server() -> Result<()> {
        let session = AgentSession {
            session_id: "thread".into(),
            harness: Some("codex".into()),
            label: None,
        };
        for source in [
            "enabled = true",
            "enabled = true\n[codex.send]\ncommand = 'legacy'\nargs = []",
        ] {
            let config: Config = toml::from_str(source)?;
            assert!(matches!(config.sender(&session)?, Sender::Codex));
        }
        assert!(Config::default().sender(&session).is_err());
        Ok(())
    }

    #[test]
    fn workspace_overrides_harnesses_and_inherits_enabled() -> Result<()> {
        let mut config: Config = toml::from_str(
            r#"
enabled = true
[example.send]
command = "global-example"
args = ["{session_id}", "{prompt}"]
[other.send]
command = "global-other"
args = ["{session_id}", "{prompt}"]
"#,
        )?;
        config.apply_workspace(toml::from_str(
            r#"
[example.send]
command = "workspace-example"
args = ["--id={session_id}", "--message={prompt}"]
"#,
        )?);

        assert!(config.enabled());
        let example = config.harnesses["example"].send.as_ref().unwrap();
        assert_eq!(example.command, Path::new("workspace-example"));
        assert_eq!(example.args, ["--id={session_id}", "--message={prompt}"]);
        let other = config.harnesses["other"].send.as_ref().unwrap();
        assert_eq!(other.command, Path::new("global-other"));

        config.apply_workspace(toml::from_str("enabled = false")?);
        assert!(!config.enabled());
        Ok(())
    }

    #[tokio::test]
    async fn sender_substitutes_literal_arguments() -> Result<()> {
        let config: Config = toml::from_str(
            r#"
enabled = true

[test.send]
command = "/bin/sh"
args = ["-c", 'test "$1" = "thread=some id" && test "$2" = "$3"', "sender", "thread={session_id}", "{prompt}", "-first line\n$(false) {session_id}."]
"#,
        )?;
        let target = AgentSession {
            session_id: "some id".into(),
            harness: Some("test".into()),
            label: None,
        };
        config
            .sender(&target)?
            .send(&target, "-first line\n$(false) {session_id}.")
            .await
    }
}
