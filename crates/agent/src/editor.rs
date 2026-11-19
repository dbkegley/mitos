use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use stdx::rope::{RopeExt, LINE_TYPE};
use tokio::sync::oneshot;
use view::{
    callbacks::{CallbackOutcome, EditorCallbackSender},
    Document, Editor, View,
};

use crate::{
    tools::{BufferTarget, Query},
    SessionRegistry, MAX_FRAME,
};
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

const MAX_TEXT_CHARS: usize = 4096;
const MAX_BUFFERS: usize = 16;
const MAX_DIAGNOSTICS: usize = 24;

/// Bind the query registry to an editor's existing callback queue.
pub(crate) async fn query_on_editor(
    editor: EditorCallbackSender,
    workspace: Arc<PathBuf>,
    sessions: SessionRegistry,
    query: Query,
) -> Result<Value> {
    let (reply, result) = oneshot::channel();
    editor
        .send(move |editor| {
            // A callback can outlive the listener that scheduled it.
            if !reply.is_closed()
                && editor.workspace().root() == workspace.as_path()
                && sessions.is_live()
            {
                let _ = reply.send(execute(editor, sessions.generation(), query));
            }
            CallbackOutcome::None
        })
        .await;
    result.await?
}

fn execute(editor: &Editor, generation: Uuid, query: Query) -> Result<Value> {
    match query {
        Query::Focus => focus(editor, generation),
        Query::Buffers => {
            let mut documents = editor.documents();
            let buffers: Vec<_> = documents
                .by_ref()
                .take(MAX_BUFFERS)
                .map(|doc| buffer_metadata(doc, generation))
                .collect();
            Ok(json!({"buffers": buffers, "truncated": documents.next().is_some()}))
        }
        Query::ReadBuffer(target, from_line, to_line) => read_buffer(
            find_buffer(editor, generation, target)?,
            generation,
            from_line,
            to_line,
        ),
        Query::Diagnostics(target) => {
            let entries = match target {
                Some(target) => diagnostics(
                    generation,
                    std::iter::once(find_buffer(editor, generation, target)?),
                ),
                None => diagnostics(generation, editor.documents()),
            };
            Ok(entries)
        }
    }
}

fn active(editor: &Editor) -> Result<(&View, &Document)> {
    ensure!(!editor.tree.is_empty(), "no active document");
    Ok(view::current_ref!(editor))
}

pub struct SelectionSnapshot {
    workspace: String,
    document: Value,
    text: editor_core::Rope,
    ranges: Vec<editor_core::Range>,
}

impl SessionRegistry {
    pub fn capture(&self, editor: &Editor) -> Option<SelectionSnapshot> {
        let (view, doc) = active(editor).ok()?;
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id);
        let primary = selection.primary();
        // In normal mode the block cursor itself spans one grapheme.
        if selection.ranges().len() == 1
            && editor.mode() != view::document::Mode::Select
            && primary.to() <= editor_core::graphemes::next_grapheme_boundary(text, primary.from())
        {
            return None;
        }
        // Keep a persistent rope snapshot. Even empty range metadata takes
        // more than 32 bytes on the wire, so cap the range list as well.
        let ranges: Vec<_> = selection
            .ranges()
            .iter()
            .copied()
            .filter(|range| !range.is_empty())
            .take(MAX_FRAME / 32 + 1)
            .collect();
        (!ranges.is_empty()).then(|| SelectionSnapshot {
            workspace: editor.workspace().root().to_string_lossy().into_owned(),
            document: buffer_metadata(doc, self.generation()),
            text: doc.text().clone(),
            ranges,
        })
    }
}

impl SelectionSnapshot {
    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            workspace: String::new(),
            document: Value::Null,
            text: editor_core::Rope::from_str("original"),
            ranges: vec![editor_core::Range::new(0, 8)],
        }
    }

    pub fn value(&self) -> Result<Value> {
        let text = self.text.slice(..);
        let mut bytes = 0;
        for range in &self.ranges {
            bytes += range.slice(text).len() + 32;
            ensure!(bytes < MAX_FRAME, "The selection is too large to attach");
        }
        let ranges: Vec<_> = self
            .ranges
            .iter()
            .map(|range| {
                let (first, last) = range.line_range(text);
                json!({
                    "anchor": range.anchor, "head": range.head,
                    "from_line": first + 1, "to_line": last + 1,
                    "text": range.slice(text).to_string(),
                })
            })
            .collect();
        Ok(json!({"workspace": self.workspace, "document": self.document, "ranges": ranges}))
    }

    pub fn description(&self) -> String {
        let path = self.document["path"].as_str().map(std::path::Path::new);
        let name = path
            .map(|path| path.strip_prefix(&self.workspace).unwrap_or(path))
            .map(|path| path.to_string_lossy())
            .unwrap_or_else(|| "Scratch buffer".into());
        let text = self.text.slice(..);
        let first = self.ranges.first().unwrap().line_range(text).0 + 1;
        let last = self.ranges.last().unwrap().line_range(text).1 + 1;
        if first == last {
            format!("{name}, line {first}")
        } else {
            format!("{name}, lines {first}–{last}")
        }
    }
}

fn find_buffer(editor: &Editor, generation: Uuid, target: BufferTarget) -> Result<&Document> {
    match target {
        BufferTarget::Active => Ok(active(editor)?.1),
        BufferTarget::Id(id) => {
            let id = local_id(generation, &id)?;
            editor
                .documents()
                .find(|doc| doc.id().to_string() == id)
                .context("buffer ID is no longer open; refresh buffers")
        }
        BufferTarget::Path(path) => {
            let path = stdx::path::normalize(editor.workspace().root().join(path));
            editor
                .document_by_path(path)
                .context("path is not an open buffer")
        }
    }
}

fn local_id(generation: Uuid, handle: &str) -> Result<&str> {
    let (owner, id) = handle
        .split_once('/')
        .context("invalid buffer ID; refresh buffers")?;
    ensure!(
        owner == generation.to_string(),
        "stale buffer ID; refresh buffers"
    );
    Ok(id)
}

fn buffer_id(doc: &Document, generation: Uuid) -> String {
    format!("{generation}/{}", doc.id())
}

fn buffer_metadata(doc: &Document, generation: Uuid) -> Value {
    json!({
        "id": buffer_id(doc, generation),
        "path": doc.path().map(|path| path.to_string_lossy()),
        "version": doc.version(),
        "modified": doc.is_modified()
    })
}

fn focus(editor: &Editor, generation: Uuid) -> Result<Value> {
    let (view, doc) = active(editor)?;
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id);
    let primary = selection.primary();
    let selected = primary.slice(text);
    let primary_text: String = selected.chars().take(MAX_TEXT_CHARS).collect();
    let cursor = primary.cursor(text);
    let line = text.char_to_line_idx(cursor);
    let selections: Vec<_> = selection
        .ranges()
        .iter()
        .enumerate()
        .take(16)
        .map(|(index, range)| {
            let selected = range.slice(text);
            let excerpt: String = selected.chars().take(128).collect();
            json!({
                "anchor": range.anchor, "head": range.head,
                "primary": index == selection.primary_index(),
                "text": excerpt, "truncated": selected.len_chars() > 128
            })
        })
        .collect();
    let diagnostic_count = doc.diagnostics().len();
    let diagnostics = diagnostics(generation, std::iter::once(doc));
    Ok(json!({
        "workspace": editor.workspace().root().to_string_lossy(),
        "document": buffer_metadata(doc, generation),
        "cursor": {"offset": cursor, "line": line + 1, "column": cursor - text.line_to_char_idx(line) + 1},
        "selection": {
            "anchor": primary.anchor, "head": primary.head,
            "text": primary_text, "truncated": selected.len_chars() > MAX_TEXT_CHARS
        },
        "selections": selections,
        "selections_truncated": selection.ranges().len() > selections.len(),
        "diagnostic_count": diagnostic_count,
        "diagnostics": diagnostics["diagnostics"],
        "diagnostics_truncated": diagnostics["truncated"]
    }))
}

fn read_buffer(
    doc: &Document,
    generation: Uuid,
    from_line: usize,
    to_line: Option<usize>,
) -> Result<Value> {
    let text = doc.text().slice(..);
    let line_count = text.len_lines(LINE_TYPE);
    ensure!(from_line <= line_count, "buffer has {line_count} lines");
    let requested_end = to_line.unwrap_or(line_count);
    let last_line = requested_end
        .min(line_count)
        .min(from_line.saturating_add(79));
    let start = text.line_to_char_idx(from_line - 1);
    let end = if last_line == line_count {
        text.len_chars()
    } else {
        text.line_to_char_idx(last_line)
    };
    let slice = text.slice_chars(start..end);
    let excerpt: String = slice.chars().take(MAX_TEXT_CHARS).collect();
    let returned_chars = excerpt.chars().count();
    let actual_last_line = if returned_chars == slice.len_chars() {
        last_line
    } else if returned_chars == 0 {
        from_line
    } else {
        text.char_to_line_idx(start + returned_chars - 1) + 1
    };
    Ok(json!({
        "document": buffer_metadata(doc, generation), "from_line": from_line, "to_line": actual_last_line,
        "line_count": line_count, "text": excerpt,
        "truncated": requested_end.min(line_count) > last_line || slice.len_chars() > returned_chars
    }))
}

fn diagnostics<'a>(generation: Uuid, documents: impl Iterator<Item = &'a Document>) -> Value {
    let mut entries =
        documents.flat_map(|doc| doc.diagnostics().iter().map(move |entry| (doc, entry)));
    let diagnostics: Vec<_> = entries
        .by_ref()
        .take(MAX_DIAGNOSTICS)
        .map(|(doc, entry)| {
            let message: String = entry.message.chars().take(256).collect();
            json!({
                "buffer_id": buffer_id(doc, generation),
                "path": doc.path().map(|path| path.to_string_lossy()),
                "start": entry.range.start, "end": entry.range.end, "line": entry.line + 1,
                "severity": entry.severity(), "source": entry.source, "code": entry.code,
                "message": message, "truncated": message.len() < entry.message.len()
            })
        })
        .collect();
    json!({"diagnostics": diagnostics, "truncated": entries.next().is_some()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_document_numbers_do_not_reuse_buffer_handles() {
        let first = SessionRegistry::default();
        let second = SessionRegistry::default();
        let handle = format!("{}/1", first.generation());
        assert_eq!(local_id(first.clone().generation(), &handle).unwrap(), "1");
        assert!(local_id(second.generation(), &handle).is_err());
        assert!(local_id(second.generation(), "1").is_err());
    }

    #[test]
    fn large_multibyte_selections_are_rejected_before_copying_text() {
        let text = editor_core::Rope::from_str(&"é".repeat(MAX_FRAME / 2));
        let snapshot = SelectionSnapshot {
            workspace: String::new(),
            document: Value::Null,
            text,
            ranges: vec![editor_core::Range::new(0, MAX_FRAME / 2)],
        };
        assert!(snapshot.value().is_err());
    }
}
