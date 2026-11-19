//! Session discovery and destination policy shared by all frontends.
use std::path::PathBuf;

use crate::AgentSession;

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub session: AgentSession,
    pub cwd: Option<PathBuf>,
    pub status: Option<String>,
    pub current: bool,
    same_cwd: bool,
    has_label: bool,
}

impl Candidate {
    pub fn discovered(&self) -> bool {
        self.cwd.is_some()
    }
}

#[derive(Default)]
pub struct Discovery {
    candidates: Vec<Candidate>,
    pub error: Option<anyhow::Error>,
}

impl Discovery {
    #[cfg(feature = "codex")]
    pub async fn discover(cwd: &std::path::Path) -> Self {
        match crate::codex::loaded_threads().await {
            Ok(threads) => Self {
                candidates: {
                    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
                    threads
                        .into_iter()
                        .map(|thread| {
                            let directory = thread.cwd.canonicalize().unwrap_or(thread.cwd);
                            let name = thread.name.filter(|name| !name.trim().is_empty());
                            Candidate {
                                same_cwd: directory == cwd,
                                has_label: name.is_some(),
                                session: AgentSession {
                                    session_id: thread.id,
                                    harness: Some("codex".into()),
                                    label: name.or_else(|| {
                                        (!thread.preview.is_empty()).then_some(thread.preview)
                                    }),
                                },
                                current: false,
                                cwd: Some(directory),
                                status: Some(thread.status.kind),
                            }
                        })
                        .collect()
                },
                error: None,
            },
            Err(error) => Self {
                error: Some(error.context("Codex discovery")),
                ..Self::default()
            },
        }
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
            rows.split_first().and_then(|(first, rest)| {
                let ambiguous = first.has_label
                    && first.cwd.is_some()
                    && rest.iter().any(|row| row.has_label && row.cwd == first.cwd);
                (!ambiguous).then_some(0)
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
        }
    }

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
