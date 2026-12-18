use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use crate::AgentSession;
use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub(crate) enum Tool {
    Focus,
    Buffers,
    ReadBuffer,
    Diagnostics,
}

impl Tool {
    pub(crate) const ALL: [Self; 4] = [
        Self::Focus,
        Self::Buffers,
        Self::ReadBuffer,
        Self::Diagnostics,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Focus => "focus",
            Self::Buffers => "buffers",
            Self::ReadBuffer => "read_buffer",
            Self::Diagnostics => "diagnostics",
        }
    }

    pub(crate) fn find(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }

    pub(crate) fn schema(self) -> Value {
        let (description, properties) = match self {
            Self::Focus => (
                "Use when the user refers to the current file, selection, cursor, or unsaved edits. Returns the active Mitos buffer and its editor context.",
                json!({}),
            ),
            Self::Buffers => (
                "List open editor buffers, including unsaved and unnamed buffers. Use their IDs with read_buffer or diagnostics.",
                json!({}),
            ),
            Self::ReadBuffer => (
                "Read live text from an open Mitos buffer, including unsaved edits. Defaults to the active buffer and returns a bounded range.",
                json!({
                    "buffer_id": {"type": "string", "description": "ID returned by focus or buffers."},
                    "path": {"type": "string", "description": "Workspace-relative or absolute open buffer path. Use either path or buffer_id."},
                    "from_line": {"type": "integer", "minimum": 1, "description": "First line, inclusive. Defaults to 1."},
                    "to_line": {"type": "integer", "minimum": 1, "description": "Last line, inclusive. Defaults to a bounded range."}
                }),
            ),
            Self::Diagnostics => (
                "Read current editor diagnostics for the active buffer, a specified open buffer, or all open buffers. Use for editor-reported problems.",
                json!({
                    "buffer_id": {"type": "string", "description": "ID returned by focus or buffers."},
                    "path": {"type": "string", "description": "Workspace-relative or absolute open buffer path. Use either path or buffer_id."},
                    "all": {"type": "boolean", "description": "Include all open buffers. Omit path and buffer_id when true."}
                }),
            ),
        };
        let input_schema =
            json!({"type": "object", "properties": properties, "additionalProperties": false});
        json!({
            "name": self.name(), "description": description, "inputSchema": input_schema,
            "annotations": {
                "readOnlyHint": true, "idempotentHint": true,
                "destructiveHint": false, "openWorldHint": false
            }
        })
    }

    pub(crate) fn parse(self, arguments: Value) -> Result<Request> {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        Ok(Request::Query(match self {
            Self::Focus | Self::Buffers => {
                ensure!(
                    arguments
                        .as_object()
                        .is_some_and(|values| values.is_empty()),
                    "this tool takes no arguments"
                );
                if matches!(self, Self::Focus) {
                    Query::Focus
                } else {
                    Query::Buffers
                }
            }
            Self::ReadBuffer => {
                let args: ReadArgs = serde_json::from_value(arguments)?;
                let from = args.from_line.unwrap_or(1);
                ensure!(
                    from != 0 && args.to_line.is_none_or(|to| to >= from),
                    "expected an inclusive line range starting at 1 or later"
                );
                Query::ReadBuffer(
                    BufferTarget::parse(args.buffer_id, args.path)?,
                    from,
                    args.to_line,
                )
            }
            Self::Diagnostics => {
                let args: DiagnosticArgs = serde_json::from_value(arguments)?;
                let target = BufferTarget::parse(args.buffer_id, args.path)?;
                if args.all {
                    ensure!(
                        matches!(target, BufferTarget::Active),
                        "all cannot be combined with a buffer selector"
                    );
                    Query::Diagnostics(None)
                } else {
                    Query::Diagnostics(Some(target))
                }
            }
        }))
    }
}

const MAX_SESSION_ID_LEN: usize = 256;

/// Parses the identity that an adapter registers on the editor socket.
pub(crate) fn parse_registration(mut arguments: Value) -> Result<Request> {
    // The process ID of the agent lets discovery find a renamed session.
    let pid = match arguments.as_object_mut().and_then(|args| args.remove("pid")) {
        None | Some(Value::Null) => None,
        Some(pid) => Some(
            pid.as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 1)
                .context("expected a process ID")?,
        ),
    };
    let session: AgentSession = serde_json::from_value(arguments)?;
    for value in std::iter::once(&session.session_id)
        .chain(session.harness.iter())
        .chain(session.label.iter())
    {
        ensure!(
            !value.trim().is_empty()
                && value.chars().count() <= MAX_SESSION_ID_LEN
                && !value.chars().any(char::is_control),
            "expected a nonblank session field of at most {MAX_SESSION_ID_LEN} characters without control characters"
        );
    }
    Ok(Request::Register(session, pid))
}

pub(crate) enum Request {
    Selection(String),
    Query(Query),
    Register(AgentSession, Option<u32>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    buffer_id: Option<String>,
    path: Option<String>,
    from_line: Option<usize>,
    to_line: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticArgs {
    buffer_id: Option<String>,
    path: Option<String>,
    #[serde(default)]
    all: bool,
}

pub(crate) enum BufferTarget {
    Active,
    Id(String),
    Path(String),
}

impl BufferTarget {
    fn parse(id: Option<String>, path: Option<String>) -> Result<Self> {
        ensure!(
            id.is_none() || path.is_none(),
            "use either buffer_id or path"
        );
        Ok(match (id, path) {
            (Some(id), _) => Self::Id(id),
            (_, Some(path)) => Self::Path(path),
            _ => Self::Active,
        })
    }
}

pub(crate) enum Query {
    Focus,
    Buffers,
    ReadBuffer(BufferTarget, usize, Option<usize>),
    Diagnostics(Option<BufferTarget>),
}
