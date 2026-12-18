//! Session discovery and destination policy shared by all frontends.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::{AgentSession, SessionRegistry};

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub session: AgentSession,
    pub cwd: Option<PathBuf>,
    pub status: Option<String>,
    pub current: bool,
    /// The session has a live Mitos MCP connection.
    pub connected: bool,
    same_cwd: bool,
    has_label: bool,
    /// The agent process, when discovery reports it.
    pid: Option<u32>,
}

impl Candidate {
    pub fn discovered(&self) -> bool {
        self.cwd.is_some()
    }

    /// Whether `:agent-send` can deliver to this session. Codex delivery goes
    /// through the App Server, but every other harness needs the MCP connection.
    fn can_send(&self) -> bool {
        self.connected
            || (cfg!(feature = "codex") && self.session.harness.as_deref() == Some("codex"))
    }
}

struct Found {
    harness: &'static str,
    id: String,
    cwd: PathBuf,
    name: Option<String>,
    preview: Option<String>,
    status: String,
    pid: Option<u32>,
}

impl Found {
    fn candidate(self, cwd: &Path) -> Candidate {
        let directory = self.cwd.canonicalize().unwrap_or(self.cwd);
        let name = self.name.filter(|name| !name.trim().is_empty());
        let preview = self.preview.filter(|preview| !preview.trim().is_empty());
        Candidate {
            same_cwd: directory == cwd,
            has_label: name.is_some(),
            session: AgentSession {
                session_id: self.id,
                harness: Some(self.harness.into()),
                label: name.or(preview),
            },
            current: false,
            cwd: Some(directory),
            status: Some(self.status),
            connected: false,
            pid: self.pid,
        }
    }
}

#[cfg(feature = "codex")]
async fn codex(cwd: &Path) -> Result<Vec<Candidate>> {
    let threads = crate::codex::loaded_threads()
        .await
        .context("Codex discovery")?;
    Ok(threads
        .into_iter()
        .map(|thread| {
            Found {
                harness: "codex",
                id: thread.id,
                cwd: thread.cwd,
                name: thread.name,
                preview: Some(thread.preview),
                status: thread.status.kind,
                pid: None,
            }
            .candidate(cwd)
        })
        .collect())
}

#[cfg(not(feature = "codex"))]
async fn codex(_: &Path) -> Result<Vec<Candidate>> {
    Ok(Vec::new())
}

async fn claude(cwd: &Path) -> Result<Vec<Candidate>> {
    let sessions = crate::claude::sessions()
        .await
        .context("Claude Code discovery")?;
    Ok(sessions
        .into_iter()
        .filter_map(|session| {
            Some(
                Found {
                    harness: "claude",
                    id: session.session_id?,
                    cwd: session.cwd,
                    // Claude Code names most sessions automatically, so a name
                    // ranks like a Codex preview, not like a chosen label.
                    name: None,
                    preview: session.name,
                    status: session.status.unwrap_or_default(),
                    pid: session.pid,
                }
                .candidate(cwd),
            )
        })
        .collect())
}

#[derive(Default)]
pub struct Discovery {
    candidates: Vec<Candidate>,
    pub error: Option<anyhow::Error>,
}

impl Discovery {
    pub async fn discover(cwd: &Path) -> Self {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
        let (codex, claude) = tokio::join!(codex(&cwd), claude(&cwd));
        let mut discovery = Self::default();
        let mut errors = Vec::new();
        for result in [codex, claude] {
            match result {
                Ok(candidates) => discovery.candidates.extend(candidates),
                Err(error) => errors.push(format!("{error:#}")),
            }
        }
        if !errors.is_empty() {
            discovery.error = Some(anyhow::anyhow!(errors.join("; ")));
        }
        discovery
    }

    /// Corrects registrations whose agent process now runs a different
    /// session, as after `/clear` or `/resume` in Claude Code. Returns each
    /// session before and after its correction.
    pub fn reconcile(&self, registry: &SessionRegistry) -> Vec<(AgentSession, AgentSession)> {
        self.candidates
            .iter()
            .filter_map(|row| {
                let previous = registry.correct(row.pid?, &row.session)?;
                let mut corrected = previous.clone();
                corrected.session_id.clone_from(&row.session.session_id);
                Some((previous, corrected))
            })
            .collect()
    }

    pub fn target(
        &self,
        connected: Vec<AgentSession>,
        selected: Option<&AgentSession>,
    ) -> Option<AgentSession> {
        let (rows, index) = self.resolve(connected, selected);
        Some(rows.into_iter().nth(index?)?.session)
    }

    pub fn resolve(
        &self,
        connected: Vec<AgentSession>,
        selected: Option<&AgentSession>,
    ) -> (Vec<Candidate>, Option<usize>) {
        let mut rows = self.candidates.clone();
        for session in connected {
            if let Some(row) = rows
                .iter_mut()
                .find(|row| row.session.address() == session.address())
            {
                row.connected = true;
                if !row.has_label && session.label.is_some() {
                    row.session.label = session.label;
                    row.has_label = true;
                }
            } else {
                rows.push(Candidate {
                    has_label: session.label.is_some(),
                    session,
                    cwd: None,
                    status: None,
                    same_cwd: false,
                    current: false,
                    connected: true,
                    pid: None,
                });
            }
        }
        if let Some(selected) = selected
            && !rows
                .iter()
                .any(|row| row.session.address() == selected.address())
        {
            rows.push(Candidate {
                session: selected.clone(),
                cwd: None,
                status: Some("Selected".into()),
                same_cwd: false,
                has_label: selected.label.is_some(),
                current: false,
                connected: false,
                pid: None,
            });
        }
        rows.sort_by(|a, b| {
            (!a.same_cwd, !a.has_label, a.session.address()).cmp(&(
                !b.same_cwd,
                !b.has_label,
                b.session.address(),
            ))
        });
        // Never silently redirect an explicit destination that disappeared.
        let current = if let Some(selected) = selected {
            rows.iter()
                .position(|row| row.session.address() == selected.address())
        } else {
            let mut sendable = rows.iter().enumerate().filter(|(_, row)| row.can_send());
            sendable.next().and_then(|(index, first)| {
                let ambiguous = first.has_label
                    && first.cwd.is_some()
                    && sendable.any(|(_, row)| row.has_label && row.cwd == first.cwd);
                (!ambiguous).then_some(index)
            })
        };
        if let Some(index) = current {
            rows[index].current = true;
        }
        (rows, current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, same_cwd: bool) -> Candidate {
        Candidate {
            session: AgentSession {
                session_id: id.into(),
                harness: Some("codex".into()),
                label: None,
            },
            current: false,
            cwd: Some(if same_cwd { "/workspace" } else { "/other" }.into()),
            status: Some("idle".into()),
            same_cwd,
            has_label: false,
            connected: false,
            pid: None,
        }
    }

    #[test]
    fn discovery_corrects_a_renamed_claude_session_in_place() {
        let registry = SessionRegistry::default();
        let claude = |id: &str| AgentSession {
            session_id: id.into(),
            harness: Some("claude".into()),
            label: None,
        };
        registry.register_for_test(claude("before"), Some(42));
        registry.register_for_test(claude("other"), Some(7));
        let mut renamed = row("after", true);
        renamed.session = claude("after");
        renamed.pid = Some(42);
        // A Codex row with the same ID as another process changes nothing.
        let mut unrelated = row("other", true);
        unrelated.pid = Some(42);
        let discovery = Discovery {
            candidates: vec![renamed, unrelated],
            error: None,
        };
        assert_eq!(
            discovery.reconcile(&registry),
            [(claude("before"), claude("after"))]
        );
        assert_eq!(registry.connected(), [claude("after"), claude("other")]);
        assert!(discovery.reconcile(&registry).is_empty());
        let (rows, _) = discovery.resolve(registry.connected(), None);
        let after: Vec<_> = (rows.iter())
            .filter(|row| row.session.session_id == "after")
            .collect();
        assert_eq!(after.len(), 1);
        assert!(after[0].connected && after[0].discovered());
    }

    // Codex rows can receive prompts only in builds with Codex support.
    #[cfg(feature = "codex")]
    #[test]
    fn working_directory_takes_priority_over_labels_and_other_registrations() {
        let inside = row("inside", true);
        let mut outside = row("outside", false);
        outside.has_label = true;
        outside.session.label = Some("Named elsewhere".into());
        let mut discovery = Discovery {
            candidates: vec![inside.clone()],
            error: None,
        };
        for sessions in [
            vec![],
            vec![outside.session.clone()],
            vec![inside.session.clone()],
        ] {
            assert_eq!(
                discovery.target(sessions.clone(), None).unwrap(),
                inside.session
            );
            let (rows, current) = discovery.resolve(sessions, None);
            assert_eq!(current, Some(0));
            assert!(rows[0].current);
            assert_eq!(rows[0].session, inside.session);
        }
        discovery.candidates.insert(0, outside.clone());
        let (rows, current) = discovery.resolve(vec![inside.session], Some(&outside.session));
        assert_eq!(rows.len(), 2);
        assert_eq!(current, Some(1));
    }

    // Codex rows can receive prompts only in builds with Codex support.
    #[cfg(feature = "codex")]
    #[test]
    fn a_label_wins_within_a_directory_and_multiple_labels_require_a_choice() {
        let first = row("first", true);
        let mut second = row("second", true);
        second.session.label = Some("Prompt preview".into());
        let mut discovery = Discovery {
            candidates: vec![second.clone(), first.clone()],
            error: None,
        };

        // A preview doesn't give an unnamed thread priority over another one.
        assert_eq!(discovery.target(vec![], None), Some(first.session.clone()));

        let mut registered = second.session.clone();
        registered.label = Some("Registered label".into());
        assert_eq!(
            discovery.target(vec![registered.clone()], None),
            Some(registered.clone())
        );

        discovery.candidates[1].has_label = true;
        discovery.candidates[1].session.label = Some("Named thread".into());
        assert_eq!(discovery.target(vec![registered.clone()], None), None);
        assert_eq!(
            discovery.target(vec![registered.clone()], Some(&registered)),
            Some(registered)
        );
    }

    // Codex rows can receive prompts only in builds with Codex support.
    #[cfg(feature = "codex")]
    #[test]
    fn claude_sessions_become_the_default_only_when_connected() {
        let codex = row("thread", true);
        let mut claude = row("conversation", true);
        claude.session.harness = Some("claude".into());
        let discovery = Discovery {
            candidates: vec![codex.clone(), claude.clone()],
            error: None,
        };
        let (rows, current) = discovery.resolve(vec![], None);
        assert_eq!(rows[0].session, claude.session);
        assert!(!rows[0].connected);
        assert_eq!(current, Some(1));
        assert_eq!(discovery.target(vec![], None), Some(codex.session));

        let mut connected = claude.session.clone();
        connected.label = Some("Registered".into());
        let (rows, current) = discovery.resolve(vec![connected.clone()], None);
        assert!(rows[0].connected && !rows[1].connected);
        assert_eq!(current, Some(0));
        assert_eq!(rows[0].session, connected);

        let only_claude = Discovery {
            candidates: vec![claude.clone()],
            error: None,
        };
        assert_eq!(only_claude.target(vec![], None), None);
        assert_eq!(
            only_claude.target(vec![], Some(&claude.session)),
            Some(claude.session)
        );
    }

    // Codex rows can receive prompts only in builds with Codex support.
    #[cfg(feature = "codex")]
    #[test]
    fn sessions_in_other_directories_can_supply_a_default() {
        let mut discovery = Discovery {
            candidates: vec![row("first", false), row("second", false)],
            error: None,
        };
        assert_eq!(discovery.resolve(vec![], None).1, Some(0));

        discovery.candidates[1].has_label = true;
        assert_eq!(
            discovery.target(vec![], None),
            Some(discovery.candidates[1].session.clone())
        );

        discovery.candidates[0].cwd = Some("/another".into());
        discovery.candidates[0].has_label = true;
        assert_eq!(
            discovery.target(vec![], None),
            Some(discovery.candidates[0].session.clone())
        );
    }

    #[test]
    fn explicit_destinations_match_by_address_and_never_fall_back() {
        let selected = row("same-id", true).session;
        let other = AgentSession {
            harness: Some("other".into()),
            ..selected.clone()
        };
        let updated = AgentSession {
            label: Some("Updated".into()),
            ..selected.clone()
        };
        let discovery = Discovery::default();
        assert_eq!(discovery.resolve(vec![other.clone()], None).1, Some(0));
        assert_eq!(
            discovery.target(vec![other.clone()], Some(&selected)),
            Some(selected.clone())
        );
        let (rows, current) = discovery.resolve(vec![other, updated], Some(&selected));
        assert_eq!(current, Some(0));
        assert!(rows[0].current);
        assert!(!rows[1].current);
    }
}
