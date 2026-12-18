//! Claude Code session discovery through `claude agents --json`.
use std::{path::PathBuf, process::Stdio, time::Duration};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use tokio::{process::Command, time::timeout};

/// Mitos lists sessions without opening the agent view, so the user's
/// `disableAgentView` preference does not apply to this query.
const SETTINGS: &str = r#"{"disableAgentView":false}"#;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub session_id: Option<String>,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub status: Option<String>,
    pub(crate) pid: Option<u32>,
    kind: Option<String>,
}

pub(crate) async fn sessions() -> Result<Vec<Session>> {
    let output = timeout(
        Duration::from_secs(5),
        Command::new("claude")
            .args(["agents", "--json", "--settings", SETTINGS])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Claude Code discovery timed out")?
    .context("Could not run claude")?;
    ensure!(
        output.status.success(),
        "claude agents exited with {}: {}",
        output.status,
        first_line(&output.stderr)
    );
    parse(&output.stdout)
}

fn parse(stdout: &[u8]) -> Result<Vec<Session>> {
    let sessions: Vec<Session> = serde_json::from_slice(stdout).with_context(|| {
        format!(
            "Unexpected output from claude agents: {}",
            first_line(stdout)
        )
    })?;
    // Only a running process with a full session ID can receive a prompt.
    // Background sessions are hidden by default.
    Ok(sessions
        .into_iter()
        .filter(|session| {
            session.session_id.is_some()
                && session.pid.is_some()
                && session.kind.as_deref() == Some("interactive")
        })
        .collect())
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_running_interactive_sessions_with_a_session_id() -> Result<()> {
        let sessions = parse(
            br#"[
  {"pid": 1, "cwd": "/workspace", "kind": "interactive", "startedAt": 1,
   "sessionId": "running", "name": "Named", "status": "idle"},
  {"cwd": "/workspace", "kind": "background", "startedAt": 2,
   "id": "short", "sessionId": "exited", "state": "done"},
  {"pid": 3, "cwd": "/other", "kind": "interactive", "startedAt": 3},
  {"pid": 4, "cwd": "/other", "kind": "background", "startedAt": 4,
   "id": "short", "sessionId": "background", "state": "working", "status": "busy"}
]"#,
        )?;
        let ids: Vec<_> = sessions
            .iter()
            .map(|session| session.session_id.as_deref().unwrap())
            .collect();
        assert_eq!(ids, ["running"]);
        assert_eq!(sessions[0].name.as_deref(), Some("Named"));
        assert_eq!(sessions[0].status.as_deref(), Some("idle"));
        Ok(())
    }

    #[test]
    fn reports_a_disabled_listing() {
        let error =
            parse(b"'claude agents --json' is disabled by the 'disableAgentView' setting.\n")
                .unwrap_err();
        assert!(error.to_string().contains("disableAgentView"), "{error}");
    }
}
