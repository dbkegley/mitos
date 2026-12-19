use agent::{AgentSession, Approval, Candidate as AgentRow, Discovery, SessionRegistry};
use anyhow::Result;
use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
};
use tokio::sync::mpsc::UnboundedSender;
use tui::buffer::Buffer;
use view::{callbacks::CallbackOutcome, graphics::Rect};

use super::App;
use crate::{
    compositor::{Component, Compositor, Context, DrawContext, Event, EventResult},
    job::{Callback, JobSender},
    ui::{
        menu::{Item, Row},
        Prompt, PromptEvent, Select,
    },
};

mod composer;
mod dialog;
use dialog::{agent_dialog, AgentDialog};

pub(crate) use composer::send_to_agent;

#[derive(Default)]
pub(crate) struct AgentState {
    workspace: Option<PathBuf>,
    secondary: HashSet<PathBuf>,
    epoch: u64,
    server: Option<agent::Server>,
    registry: SessionRegistry,
    target: Option<AgentSession>,
    approvals: VecDeque<PendingApproval>,
}

#[derive(Clone)]
struct PendingApproval {
    session: Option<AgentSession>,
    reply: UnboundedSender<Approval>,
}

impl AgentState {
    /// Applies the session IDs that discovery found for registered agent
    /// processes. An explicit destination follows its session.
    fn reconcile(&mut self, discovery: &Discovery) {
        for (previous, corrected) in discovery.reconcile(&self.registry) {
            if self.target.as_ref().is_some_and(|target| {
                target.harness == previous.harness && target.session_id == previous.session_id
            }) {
                self.target = Some(corrected);
            }
        }
    }
}

fn load_config(editor: &view::Editor) -> Result<agent::Config> {
    let workspace = editor.workspace();
    let trust = &editor.workspace_trust;
    if trust.status(workspace.root()) == workspace::trust::TrustStatus::Trusted {
        // Recheck the approved configuration before reading a command that can be executed.
        trust.invalidate(workspace.root());
    }
    let sources = loader::config::ConfigSources::new(workspace, trust);
    let path = sources.local_file("agents.toml");
    agent::Config::load(&loader::config_dir(), path.as_deref())
}

impl<B: tui::backend::Backend + tui::backend::BackendExt> App<B> {
    pub(super) fn check_agent_workspace(&mut self) {
        if self
            .jobs
            .agent
            .workspace
            .as_deref()
            .is_some_and(|root| root != self.editor.workspace().root())
        {
            self.reconcile_agents();
        }
    }

    pub fn reconcile_agents(&mut self) {
        let enabled = match load_config(&self.editor) {
            Ok(config) => config.enabled(),
            Err(err) => {
                log::warn!("Could not load Mitos agent configuration: {err:#}");
                false
            }
        };
        self.update_agent_listener(enabled, |root, epoch, jobs| {
            let sender = jobs.sender();
            agent::listen(
                root,
                jobs.agent.registry.clone(),
                move |session, reply| {
                    approve_connection(sender.clone(), epoch, PendingApproval { session, reply })
                },
                jobs.editor_callback_sender(),
            )
        });
    }

    fn update_agent_listener(
        &mut self,
        enabled: bool,
        listen: impl FnOnce(&std::path::Path, u64, &crate::job::Jobs) -> Result<Option<agent::Server>>,
    ) {
        let root = self.editor.workspace().root();
        let state = &mut self.jobs.agent;
        if state.workspace.as_deref() != Some(root) || !enabled {
            state.epoch += 1;
            state.workspace = Some(root.to_owned());
            state.server = None;
            state.registry = SessionRegistry::default();
            state.target = None;
            state.approvals.clear();
            self.compositor.remove(APPROVAL_ID);
            self.compositor.remove(composer::ID);
            self.compositor.remove(dialog::PICKER_ID);
            if self
                .compositor
                .last_picker
                .as_ref()
                .is_some_and(|p| p.id() == Some(dialog::PICKER_ID))
            {
                self.compositor.last_picker = None;
            }
        }
        if !enabled || state.server.is_some() || state.secondary.contains(root) {
            return;
        }
        let epoch = state.epoch;
        match listen(root, epoch, &self.jobs) {
            Ok(Some(server)) => self.jobs.agent.server = Some(server),
            Ok(None) => {
                // A secondary editor must never silently take over this workspace.
                self.jobs.agent.secondary.insert(root.to_owned());
                log::warn!("Mitos agent socket already owned for {}", root.display());
            }
            Err(err) => log::warn!("Could not start Mitos agent socket: {err:#}"),
        }
    }
}

/// Keeps the sessions inside the working directory, and the current
/// destination wherever it runs. Returns the index of the current row.
fn visible_rows(rows: Vec<AgentRow>, cwd: &Path, all: bool) -> (Vec<AgentRow>, Option<usize>) {
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| all || row.current || row.cwd.as_deref().is_some_and(|dir| dir.starts_with(cwd)))
        .collect();
    let current = rows.iter().position(|row| row.current);
    (rows, current)
}

pub(crate) fn select_agent(cx: &mut Context, args: command_line::Args) -> Result<()> {
    let all = args.has_flag("all");
    let workspace = cx.editor.workspace().root().to_path_buf();
    let cwd = stdx::env::current_working_dir();
    let epoch = cx.jobs.agent.epoch;
    cx.jobs.callback(async move {
        let discovery = Discovery::discover(&cwd).await;
        Ok(Callback::ui(move |compositor, cx| {
            if cx.jobs.agent.epoch != epoch
                || cx.editor.workspace().root() != workspace
                || stdx::env::current_working_dir() != cwd
            {
                return CallbackOutcome::None;
            }
            cx.jobs.agent.reconcile(&discovery);
            let registry = cx.jobs.agent.registry.clone();
            let sessions = registry.connected();
            let selected = cx.jobs.agent.target.clone();
            let inside = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
            let (every, _) = discovery.resolve(sessions.clone(), selected.as_ref());
            let hidden = !every.is_empty();
            let (rows, current) = visible_rows(every, &inside, all);
            if rows.is_empty() {
                if let Some(error) = discovery.error {
                    cx.editor
                        .set_status(format!("No connected agents. {error:#}"));
                } else if hidden {
                    cx.editor.set_status(
                        "No agent sessions in this directory. Run :agent-select --all to list every session",
                    );
                } else {
                    cx.editor.set_status("No available agent sessions");
                }
                return CallbackOutcome::Redraw;
            }
            let mut previous = sessions;
            // A resumed picker must reflect the last choice made in it.
            let selected = std::rc::Rc::new(std::cell::RefCell::new(selected));
            let choice = selected.clone();
            let selection_registry = registry.clone();
            let picker = crate::ui::Picker::new(
                cx.editor.redraw().clone(),
                [
                    // Like the buffer picker: `+` marks a live MCP connection
                    // and `*` the current destination.
                    crate::ui::PickerColumn::new("flags", |row: &AgentRow, _| {
                        let mut flags = String::new();
                        if row.connected {
                            flags.push('+');
                        }
                        if row.current {
                            flags.push('*');
                        }
                        flags.into()
                    })
                    .without_filtering(),
                    crate::ui::PickerColumn::new("harness", |row: &AgentRow, _| {
                        row.session.harness.as_deref().unwrap_or("Unknown").into()
                    }),
                    crate::ui::PickerColumn::new("directory", |row: &AgentRow, _| {
                        let path = row
                            .cwd
                            .as_deref()
                            .map(|path| path.to_string_lossy())
                            .unwrap_or_default();
                        tui::table::Cell::from(path).with_trailing_graphemes(16)
                    }),
                    crate::ui::PickerColumn::new("label", |row: &AgentRow, _| {
                        row.session.label.as_deref().unwrap_or("").into()
                    }),
                ],
                3,
                rows,
                (),
                move |cx, row, _| {
                    if row.current
                        || row.discovered()
                        || selection_registry.is_connected(&row.session)
                    {
                        cx.jobs.agent.target = Some(row.session.clone());
                        choice.replace(cx.jobs.agent.target.clone());
                        cx.editor
                            .set_status(format!("Selected agent {}", row.session.session_id));
                    } else {
                        cx.editor
                            .set_error(|| "That agent session is no longer connected");
                    }
                },
            )
            .with_title("Agent sessions")
            .with_initial_cursor(current.unwrap_or(0) as u32)
            .with_editor_updates(move |cx| {
                let sessions = registry.connected();
                if sessions == previous && !cx.resumed {
                    return None;
                }
                previous.clone_from(&sessions);
                let (rows, _) = discovery.resolve(sessions, selected.borrow().as_ref());
                Some(visible_rows(rows, &inside, all).0)
            });
            compositor.push(Box::new(agent_dialog(picker)));
            CallbackOutcome::Redraw
        }))
    });
    Ok(())
}

const APPROVAL_ID: &str = "agent-approval";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    No,
    Yes,
}

impl Item for Choice {
    type Data = ();

    fn format(&self, _: &()) -> Row<'_> {
        Row::new([match self {
            Self::No => "No",
            Self::Yes => "Yes",
        }])
    }
}

struct ApprovalDialog {
    reply: UnboundedSender<Approval>,
    select: Select<Choice>,
}

impl Component for ApprovalDialog {
    fn id(&self) -> Option<&'static str> {
        Some(APPROVAL_ID)
    }

    fn owns_cursor(&self) -> bool {
        self.select.owns_cursor()
    }

    fn has_pending_keys(&self) -> bool {
        self.select.has_pending_keys()
    }

    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        self.select.handle_event(event, cx)
    }

    fn required_size(&mut self, viewport: (u16, u16)) -> Option<(u16, u16)> {
        self.select.required_size(viewport)
    }

    fn render(&mut self, area: Rect, frame: &mut Buffer, cx: &mut DrawContext) {
        self.select.render(area, frame, cx);
    }
}

fn approval_message(session: Option<&AgentSession>) -> String {
    let Some(session) = session else {
        return "Share editor context with this unregistered connection?".into();
    };
    let harness = session.harness.as_deref().unwrap_or("unspecified");
    let mut message = format!(
        "Share editor context?\nHarness  {harness}\nSession  {}",
        session.session_id
    );
    if let Some(label) = &session.label {
        message.push_str(&format!("\nLabel  {label}"));
    }
    message
}

fn show_approval(compositor: &mut Compositor, jobs: &JobSender, pending: PendingApproval) {
    let PendingApproval { session, reply } = pending;
    let decision_reply = reply.clone();
    let jobs = jobs.clone();
    let select = Select::new(
        approval_message(session.as_ref()),
        [Choice::No, Choice::Yes],
        (),
        move |editor, choice, event| {
            let decision = match event {
                PromptEvent::Validate if *choice == Choice::Yes => Approval::Yes,
                PromptEvent::Validate => Approval::No,
                PromptEvent::Abort => Approval::Deferred,
                PromptEvent::Update => return,
            };
            if matches!(decision, Approval::Deferred) {
                if decision_reply.send(decision).is_ok() {
                    editor.set_status("Agent approval pending. Run :agent-approve.");
                }
            } else {
                let request = decision_reply.clone();
                jobs.enqueue(Callback::ui(move |_, cx| {
                    cx.jobs
                        .agent
                        .approvals
                        .retain(|pending| !pending.reply.same_channel(&request));
                    CallbackOutcome::None
                }));
                let _ = decision_reply.send(decision);
            }
        },
    );
    compositor.push(Box::new(ApprovalDialog { reply, select }));
}

pub(crate) fn reopen_approval(cx: &mut Context, _: command_line::Args) -> Result<()> {
    cx.jobs.sender().enqueue(Callback::ui(|compositor, cx| {
        cx.jobs
            .agent
            .approvals
            .retain(|pending| !pending.reply.is_closed());
        if compositor.has_component::<ApprovalDialog>() {
            return CallbackOutcome::None;
        }
        if let Some(reply) = cx.jobs.agent.approvals.front().cloned() {
            show_approval(compositor, &cx.jobs.sender(), reply);
        } else {
            cx.editor.set_status("No pending agent approvals");
        }
        CallbackOutcome::Redraw
    }));
    Ok(())
}

async fn approve_connection(jobs: JobSender, epoch: u64, pending: PendingApproval) {
    let request = pending.reply.clone();
    jobs.send_callback(Callback::ui(move |compositor, cx| {
        if pending.reply.is_closed() || cx.jobs.agent.epoch != epoch {
            return CallbackOutcome::None;
        }
        cx.jobs
            .agent
            .approvals
            .retain(|pending| !pending.reply.is_closed());
        cx.jobs.agent.approvals.push_back(pending.clone());
        if compositor.has_component::<Prompt>() || compositor.has_component::<ApprovalDialog>() {
            let _ = pending.reply.send(Approval::Deferred);
            return CallbackOutcome::None;
        }
        show_approval(compositor, &cx.jobs.sender(), pending);
        CallbackOutcome::Redraw
    }))
    .await;
    tokio::spawn(async move {
        request.closed().await;
        jobs.send_callback(Callback::ui(move |compositor, cx| {
            cx.jobs
                .agent
                .approvals
                .retain(|pending| !pending.reply.same_channel(&request));
            if compositor
                .find_id::<ApprovalDialog>(APPROVAL_ID)
                .is_some_and(|dialog| dialog.reply.same_channel(&request))
            {
                compositor.remove(APPROVAL_ID);
                return CallbackOutcome::Redraw;
            }
            CallbackOutcome::None
        }))
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listener_follows_enablement_and_workspace_but_never_takes_over_a_lock() -> Result<()> {
        let mut app = crate::ui::picker::test::application(false)?;
        let root = app.editor.workspace().root().to_owned();
        app.update_agent_listener(false, |_, _, _| panic!("disabled"));
        app.update_agent_listener(true, |path, _, _| {
            assert_eq!(path, root);
            Ok(None)
        });
        app.update_agent_listener(true, |_, _, _| panic!("secondary editor retried"));
        app.update_agent_listener(false, |_, _, _| panic!("disabled"));
        app.update_agent_listener(true, |_, _, _| panic!("secondary editor retried"));
        app.jobs.agent.target = Some(AgentSession {
            session_id: "old".into(),
            harness: None,
            label: None,
        });
        let (reply, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let epoch = app.jobs.agent.epoch;
        approve_connection(
            app.jobs.sender(),
            epoch,
            PendingApproval {
                session: None,
                reply,
            },
        )
        .await;
        app.drain_ready_callbacks();
        assert!(app.compositor.has_component::<ApprovalDialog>());
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join(".mitos"))?;
        let workspace = workspace::ResolvedWorkspace::resolve(dir.path());
        let config = app.editor.config();
        app.editor.load_language_config(&config, workspace)?;
        app.update_agent_listener(true, |path, current, _| {
            assert_eq!(path, dir.path());
            assert_ne!(current, epoch);
            Ok(None)
        });
        assert!(app.jobs.agent.target.is_none());
        assert!(app.jobs.agent.approvals.is_empty());
        assert!(!app.compositor.has_component::<ApprovalDialog>());
        rx.close();
        assert!(app.close().await.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn dismissed_approval_can_be_reopened_from_the_command_line() -> Result<()> {
        let mut config = crate::config::Config::default();
        config.editor.lsp.enable = false;
        config.editor.files.watch.enable = false;
        let mut app = crate::application::TestApplication::new(
            crate::args::Args::default(),
            config,
            language::syntax::Loader::new(
                toml::from_str("language = []")?,
                loader::syntax::Resources::default(),
            )?,
            workspace::trust::WorkspaceTrust::fully_trusted(loader::workspace_trust_dir()),
        )?;
        let (reply, mut decisions) = tokio::sync::mpsc::unbounded_channel();
        let session = AgentSession {
            harness: Some("codex".into()),
            session_id: "thread-123".into(),
            label: Some("My session".into()),
        };
        let message = approval_message(Some(&session));
        assert_eq!(
            message,
            "Share editor context?\nHarness  codex\nSession  thread-123\nLabel  My session"
        );
        assert!(approval_message(None).contains("unregistered"));
        approve_connection(
            app.jobs.sender(),
            app.jobs.agent.epoch,
            PendingApproval {
                session: Some(session),
                reply,
            },
        )
        .await;
        app.drain_ready_callbacks();
        assert!(app.compositor.has_component::<ApprovalDialog>());

        for (keys, expected) in [
            ("<esc>", Approval::Deferred),
            (":agent-approve<ret><down><ret>", Approval::Yes),
        ] {
            for key in ui_core::input::parse_macro(keys)? {
                app.handle_terminal_events(Ok(termina::Event::Key(tui::backend::native::adapt(
                    key,
                ))))
                .await;
                app.drain_ready_callbacks();
            }
            assert_eq!(decisions.try_recv()?, expected);
            if expected == Approval::Deferred {
                assert_eq!(
                    app.editor.get_status().unwrap().0,
                    "Agent approval pending. Run :agent-approve."
                );
            }
            assert!(!app.compositor.has_component::<ApprovalDialog>());
        }
        assert!(app.jobs.agent.approvals.is_empty());
        drop(decisions);
        assert!(app.close().await.is_empty());
        Ok(())
    }
}
