use crate::compositor::{Component, Context, Cursor, DrawContext, Event, EventResult};
use tui::buffer::Buffer;
use view::graphics::{Rect, RectExt as _};

pub(super) const PICKER_ID: &str = "agent-picker";

pub(super) struct AgentDialog<T> {
    pub(super) content: T,
}

pub(super) fn agent_dialog<T>(content: T) -> AgentDialog<T> {
    AgentDialog { content }
}

fn area(viewport: Rect, command_line: editor_config::CommandLineConfig) -> Rect {
    let available = viewport.clip_bottom(1 + command_line.reserved_height());
    let bound = |n: u16, max| ((u32::from(n) * 9 / 10) as u16).min(max);
    let width = bound(available.width, 80);
    let height = bound(available.height, 12);
    Rect::new(
        available.x + (available.width - width) / 2,
        available.y + (available.height - height) / 2,
        width,
        height,
    )
}

impl<T: Component + 'static> Component for AgentDialog<T> {
    fn id(&self) -> Option<&'static str> {
        match self.content.id() {
            Some(crate::ui::picker::ID) => Some(PICKER_ID),
            id => id,
        }
    }

    fn has_pending_render(&self) -> bool {
        self.content.has_pending_render()
    }

    fn owns_cursor(&self) -> bool {
        self.content.owns_cursor()
    }

    fn has_pending_keys(&self) -> bool {
        self.content.has_pending_keys()
    }

    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        self.content.handle_event(event, cx)
    }

    fn update(&mut self, viewport: Rect, cx: &mut Context) {
        let area = area(viewport, cx.editor.config().command_line);
        self.content.required_size((area.width, area.height));
        self.content.update(area, cx);
    }

    fn render(&mut self, viewport: Rect, frame: &mut Buffer, cx: &mut DrawContext) {
        let area = area(viewport, cx.editor.config().command_line);
        self.content.required_size((area.width, area.height));
        self.content.render(area, frame, cx);
    }

    fn cursor(&self, viewport: Rect, cx: &DrawContext) -> Cursor {
        self.content
            .cursor(area(viewport, cx.editor.config().command_line), cx)
    }
}

#[test]
fn dialogs_center_inside_the_available_viewport() {
    assert_eq!(
        area(Rect::new(0, 0, 120, 40), Default::default()),
        Rect::new(20, 13, 80, 12)
    );
    assert_eq!(
        area(Rect::new(0, 0, 40, 12), Default::default()),
        Rect::new(2, 0, 36, 9)
    );
}
