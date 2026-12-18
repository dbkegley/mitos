use agent::{AgentSession, Attachment, Discovery, SelectionSnapshot, SessionRegistry};
use anyhow::{bail, Context as _, Result};
use tui::{buffer::Buffer, layout::Position, widgets::Widget};
use ui_core::{
    buffer::BufferExt,
    graphics::CursorKind,
    input::{KeyCode, KeyModifiers},
    keymap::{KeymapState, Lookup},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use view::{
    callbacks::CallbackOutcome,
    graphics::{Rect, RectExt as _},
};

use super::{agent_dialog, AgentDialog};

use crate::compositor::{Component, Context, Cursor, DrawContext, Event, EventResult};
use crate::job::Callback;
use crate::keymap::component::MenuAction;
use crate::ui::panel;

pub(super) const ID: &str = "agent-composer";
const SELECTION_MENTION: &str = "@selection";
type ComposerDialog = AgentDialog<Composer>;

fn mention_character(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '@' | '/')
}

fn mention_boundaries(before: &str, after: &str) -> bool {
    !before.chars().next_back().is_some_and(mention_character)
        && !after.chars().next().is_some_and(mention_character)
}

pub(crate) fn send_to_agent(cx: &mut Context, _: command_line::Args) -> Result<()> {
    let epoch = cx.jobs.agent.epoch;
    let workspace = cx.editor.workspace().root().to_owned();
    let open = move |discovery: Discovery, cwd| {
        Callback::ui(move |compositor, cx| {
            if cx.jobs.agent.epoch != epoch
                || cx.editor.workspace().root() != workspace
                || stdx::env::current_working_dir() != cwd
                || compositor.has_component::<ComposerDialog>()
            {
                return CallbackOutcome::None;
            }
            cx.jobs.agent.reconcile(&discovery);
            let registry = cx.jobs.agent.registry.clone();
            let Some(target) =
                discovery.target(registry.connected(), cx.jobs.agent.target.as_ref())
            else {
                cx.editor
                    .set_error(|| "Choose an agent with :agent-select first");
                return CallbackOutcome::Redraw;
            };
            let composer = Composer {
                selection: registry.capture(cx.editor),
                registry,
                target,
                draft: String::new(),
                offset: 0,
                completion_dismissed: false,
                completion_keys: KeymapState::default(),
                cursor: None,
                sending: false,
            };
            compositor.push(Box::new(agent_dialog(composer)));
            CallbackOutcome::Redraw
        })
    };
    let cwd = stdx::env::current_working_dir();
    if cx.jobs.agent.target.is_some() {
        cx.jobs.sender().enqueue(open(Discovery::default(), cwd));
    } else {
        cx.jobs
            .callback(async move { Ok(open(Discovery::discover(&cwd).await, cwd)) });
    }
    Ok(())
}

struct Composer {
    registry: SessionRegistry,
    target: AgentSession,
    selection: Option<SelectionSnapshot>,
    draft: String,
    offset: usize,
    completion_dismissed: bool,
    completion_keys: KeymapState,
    cursor: Option<Position>,
    sending: bool,
}

impl Composer {
    fn submit(&mut self, cx: &mut Context) -> Result<()> {
        if self.draft.trim().is_empty() {
            bail!("Enter a message to send");
        }
        let sender = super::load_config(cx.editor)?.sender(&self.target, &self.registry)?;
        let (message, attachment) = self.message()?;
        if attachment.is_some() && cx.jobs.agent.server.is_none() {
            bail!("Selection attachments require this editor to own the workspace agent socket");
        }
        let epoch = cx.jobs.agent.epoch;
        let target = self.target.clone();
        self.sending = true;
        cx.jobs.callback(async move {
            let result = sender.send(&target, &message).await;
            if result.is_ok()
                && let Some(attachment) = attachment
            {
                attachment.delivered();
            }
            Ok(Callback::ui(move |compositor, cx| {
                if cx.jobs.agent.epoch != epoch {
                    return CallbackOutcome::None;
                }
                match result {
                    Ok(()) => {
                        compositor.remove(ID);
                        let harness = match target.harness.as_deref() {
                            Some("codex") => "Codex",
                            Some("claude") => "Claude Code",
                            Some(harness) => harness,
                            None => "agent",
                        };
                        cx.editor.set_status(format!("Queued for {harness}"));
                    }
                    Err(err) => {
                        if let Some(dialog) = compositor.find_id::<ComposerDialog>(ID) {
                            dialog.content.sending = false;
                        }
                        cx.editor.set_error(move || format!("{err:#}"));
                    }
                }
                CallbackOutcome::Redraw
            }))
        });
        Ok(())
    }

    fn message(&self) -> Result<(String, Option<Attachment>)> {
        let mentions: Vec<_> = self
            .draft
            .match_indices(SELECTION_MENTION)
            .filter_map(|(start, mention)| {
                let end = start + mention.len();
                mention_boundaries(&self.draft[..start], &self.draft[end..]).then_some(start..end)
            })
            .collect();
        let mut message = self.draft.clone();
        if mentions.is_empty() {
            return Ok((message, None));
        }

        let snapshot = self
            .selection
            .as_ref()
            .context("No editor selection is available")?;
        let attachment = self.registry.attach(snapshot)?;
        let reference = format!("@{}", attachment.uri());
        for mention in mentions.into_iter().rev() {
            message.replace_range(mention, &reference);
        }
        Ok((message, Some(attachment)))
    }

    fn selection_completion(&self) -> Option<&'static str> {
        self.selection.as_ref()?;
        if self.completion_dismissed {
            return None;
        }
        let before = &self.draft[..self.offset];
        let start = before.rfind('@')?;
        let suffix = SELECTION_MENTION.strip_prefix(&before[start..])?;
        (!suffix.is_empty() && mention_boundaries(&before[..start], &self.draft[self.offset..]))
            .then_some(suffix)
    }

    fn insert(&mut self, text: &str) {
        self.draft.insert_str(self.offset, text);
        self.offset += text.len();
        self.completion_dismissed = false;
    }
}

impl Component for Composer {
    fn id(&self) -> Option<&'static str> {
        Some(ID)
    }

    fn owns_cursor(&self) -> bool {
        true
    }

    fn has_pending_keys(&self) -> bool {
        self.completion_keys.is_pending()
    }

    fn cursor(&self, _: Rect, _: &DrawContext) -> Cursor {
        self.cursor
            .map(|position| Cursor::Native(position, CursorKind::Bar))
            .unwrap_or_default()
    }

    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        match event {
            Event::Paste(_) | Event::Key(_) | Event::Mouse(_) if self.sending => {}
            Event::Paste(text) => {
                self.completion_keys.clear();
                let text: String = text
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .chars()
                    .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                    .collect();
                self.insert(&text);
            }
            Event::Key(key) => {
                if let Some(suffix) = self.selection_completion() {
                    match self
                        .completion_keys
                        .lookup(&cx.config.current.component_keys.menu, *key)
                    {
                        Lookup::Actions(actions) => {
                            for action in actions {
                                match action {
                                    MenuAction::Accept => {
                                        self.insert(suffix);
                                        break;
                                    }
                                    MenuAction::Cancel => {
                                        self.completion_dismissed = true;
                                        break;
                                    }
                                    MenuAction::MoveUp
                                    | MenuAction::MoveDown
                                    | MenuAction::PageUp
                                    | MenuAction::PageDown => {
                                        // The only resource is already highlighted.
                                    }
                                }
                            }
                            return EventResult::Consumed(None);
                        }
                        Lookup::Pending => return EventResult::Consumed(None),
                        Lookup::Unbound => {}
                    }
                }
                let previous_offset = self.offset;
                let previous_len = self.draft.len();
                let before = &self.draft[..self.offset];
                let after = &self.draft[self.offset..];
                let prev = before
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(i, _)| i);
                let next = self.offset + after.graphemes(true).next().map_or(0, str::len);
                match (key.code, key.modifiers) {
                    (KeyCode::Esc, KeyModifiers::NONE) => {
                        return EventResult::Consumed(Some(Box::new(|compositor, _| {
                            compositor.remove(ID);
                        })))
                    }
                    (KeyCode::Enter, KeyModifiers::CONTROL) => {
                        if let Err(err) = self.submit(cx) {
                            cx.editor.set_error(move || format!("{err:#}"));
                        }
                    }
                    (KeyCode::Enter, KeyModifiers::NONE | KeyModifiers::SHIFT) => self.insert("\n"),
                    (KeyCode::Left, KeyModifiers::NONE) => self.offset = prev,
                    (KeyCode::Right, KeyModifiers::NONE) => self.offset = next,
                    (KeyCode::Home, KeyModifiers::NONE) => {
                        self.offset = before.rfind('\n').map_or(0, |i| i + 1)
                    }
                    (KeyCode::End, KeyModifiers::NONE) => {
                        self.offset += after.find('\n').unwrap_or(after.len())
                    }
                    (KeyCode::Backspace, KeyModifiers::NONE) => {
                        self.draft.drain(prev..self.offset);
                        self.offset = prev;
                    }
                    (KeyCode::Delete, KeyModifiers::NONE) => {
                        self.draft.drain(self.offset..next);
                    }
                    (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT)
                        if !ch.is_control() =>
                    {
                        self.insert(ch.encode_utf8(&mut [0; 4]));
                    }
                    _ => {}
                }
                if self.offset != previous_offset || self.draft.len() != previous_len {
                    self.completion_dismissed = false;
                }
            }
            Event::Mouse(_) => {}
            _ => return EventResult::Ignored(None),
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, frame: &mut Buffer, cx: &mut DrawContext) {
        self.cursor = None;
        if area.width < 6 || area.height < 6 {
            return;
        }
        if !cx.is_cursor_owner {
            cx.exclude_cursor(area);
        }
        cx.hyperlinks.borrow_mut().clear(area);
        let theme = &cx.editor.theme;
        let border_style = cx.editor.config().border_style;
        let style = theme.get("ui.text");
        frame.clear_with(area, theme.get("ui.background"));
        let target = [
            self.target.harness.as_deref(),
            self.target.label.as_deref(),
            Some(self.target.session_id.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let block = panel::bordered(theme, border_style)
            .title(format!("Send to {target}"))
            .title_style(style);
        let inner = block.inner(area);
        block.render(area, frame);
        panel::top_border(theme.get("ui.background.separator"), border_style).render(
            Rect::new(inner.x, inner.bottom() - 2, inner.width, 1),
            frame,
        );
        let inner = inner.clip_left(1).clip_right(1);
        let hint = if self.sending {
            "Sending…"
        } else if self.selection.is_some() {
            "Esc cancel · Ctrl+Enter send · @ add reference"
        } else {
            "Esc cancel · Ctrl+Enter send"
        };
        frame.set_stringn(
            inner.x,
            inner.bottom() - 1,
            hint,
            inner.width as usize,
            style,
        );

        let width = usize::from(inner.width);
        let mut rows = vec![String::new()];
        let (mut col, mut cursor) = (0, (0, 0));
        for (offset, grapheme) in self
            .draft
            .grapheme_indices(true)
            .chain([(self.draft.len(), " ")])
        {
            let display = if grapheme == "\t" { "    " } else { grapheme };
            let cell_width = display.width();
            if grapheme != "\n" && col + cell_width > width {
                rows.push(String::new());
                col = 0;
            }
            if offset <= self.offset {
                cursor = (rows.len() - 1, col.min(width - 1));
            }
            if grapheme == "\n" {
                rows.push(String::new());
                col = 0;
            } else {
                rows.last_mut().unwrap().push_str(display);
                col += cell_width;
            }
        }
        let body_height = usize::from(inner.height - 2);
        let first = (cursor.0 + 1).saturating_sub(body_height);
        for (i, row) in rows.iter().skip(first).take(body_height).enumerate() {
            frame.set_stringn(inner.x, inner.y + i as u16, row, width, style);
        }
        if !self.sending {
            let cursor = Position::new(
                inner.x + cursor.1 as u16,
                inner.y + (cursor.0 - first) as u16,
            );
            self.cursor = Some(cursor);
            if let Some(selection) = self.selection.as_ref()
                && self.selection_completion().is_some()
            {
                let label = format!(" {SELECTION_MENTION}  {} ", selection.description());
                let width = label.width().min(width) as u16;
                let x = cursor.x.min(inner.right() - width);
                let y = if cursor.y + 1 < inner.bottom() - 2 {
                    cursor.y + 1
                } else {
                    cursor.y - 1
                };
                let style = theme
                    .try_get("ui.menu")
                    .unwrap_or(style)
                    .patch(theme.get("ui.menu.selected"));
                frame.clear_with(Rect::new(x, y, width, 1), style);
                frame.set_stringn(x, y, label, usize::from(width), style);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::TestApplication, config::Config};

    async fn keys(app: &mut TestApplication, input: &str) -> Result<()> {
        for key in ui_core::input::parse_macro(input)? {
            app.handle_terminal_events(Ok(termina::Event::Key(tui::backend::native::adapt(key))))
                .await;
            app.drain_ready_callbacks();
        }
        Ok(())
    }

    #[tokio::test]
    async fn composer_shows_selection_and_keeps_draft_on_send_error() -> Result<()> {
        let mut config = Config::default();
        config.component_keys.menu.merge(toml::from_str(
            "C-x = 'cancel'\nC-space = 'accept'\nret = 'no_op'",
        )?);
        config.editor.lsp.enable = false;
        config.editor.files.watch.enable = false;
        let mut app = TestApplication::new(
            crate::args::Args::default(),
            config,
            language::syntax::Loader::new(
                toml::from_str("language = []")?,
                loader::syntax::Resources::default(),
            )?,
            workspace::trust::WorkspaceTrust::fully_trusted(loader::workspace_trust_dir()),
        )?;
        keys(&mut app, "iunsaved<esc>gg").await?;
        assert!(app.jobs.agent.registry.capture(&app.editor).is_none());
        keys(&mut app, "v6l").await?;
        let selection = app
            .jobs
            .agent
            .registry
            .capture(&app.editor)
            .context("missing attachment")?;
        let snapshot = selection.value()?;
        assert_eq!(snapshot["ranges"][0]["text"], "unsaved");
        let target = AgentSession {
            session_id: "session".into(),
            harness: Some("codex".into()),
            label: None,
        };
        app.jobs.agent.target = Some(target.clone());
        keys(&mut app, ":agent-send<ret>ordinary prompt").await?;
        let composer = &mut app
            .compositor
            .find_id::<ComposerDialog>(ID)
            .context("a selected thread should open the composer without an MCP socket")?
            .content;
        assert_eq!(composer.target, target);
        assert!(composer.selection.is_some());
        assert_eq!(composer.message()?.0, "ordinary prompt");
        keys(&mut app, "<esc>").await?;
        keys(&mut app, ":agent-send<ret>").await?;
        let shows_text = |app: &mut TestApplication, text: &str| {
            let area = app.update_components();
            app.draw_frame(area);
            let buffer = app.terminal_backend().buffer();
            buffer
                .content
                .chunks(usize::from(buffer.area.width))
                .any(|row| {
                    row.iter()
                        .map(|cell| cell.symbol())
                        .collect::<String>()
                        .contains(text)
                })
        };
        assert!(shows_text(
            &mut app,
            "Esc cancel · Ctrl+Enter send · @ add reference"
        ));
        assert!(!shows_text(&mut app, "@selection  Scratch buffer"));
        keys(&mut app, "first<ret>second @sel").await?;
        assert!(shows_text(&mut app, "@selection  Scratch buffer"));
        keys(&mut app, "<C-x>").await?;
        assert!(!shows_text(&mut app, "@selection  Scratch buffer"));
        keys(
            &mut app,
            "<backspace>l<tab><ret><C-space>? (@sel<C-space>) x@selection @selection_backup<C-s>",
        )
        .await?;
        assert!(app.editor.get_status().is_none());
        keys(&mut app, "<C-ret>").await?;
        let area = app.update_components();
        app.draw_frame(area);

        let composer = &mut app
            .compositor
            .find_id::<ComposerDialog>(ID)
            .context("composer closed")?
            .content;
        assert_eq!(
            composer.draft,
            "first\nsecond @selection? (@selection) x@selection @selection_backup"
        );
        assert!(!composer.sending);
        assert!(app.terminal_backend().cursor_visible());
        assert!(app.editor.get_status().is_some());
        let composer = &mut app
            .compositor
            .find_id::<ComposerDialog>(ID)
            .unwrap()
            .content;
        assert!(!composer.registry.is_connected(&composer.target));
        let (message, attachment) = composer.message()?;
        let attachment = attachment.context("selection was not attached")?;
        assert!(message.contains(&format!("@{}", attachment.uri())));
        assert_eq!(message.matches(attachment.uri()).count(), 2);
        composer.draft = "ordinary prompt".into();
        assert_eq!(composer.message()?.0, "ordinary prompt");
        assert!(app.close().await.is_empty());
        Ok(())
    }
}
