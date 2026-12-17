#![cfg(unix)]

mod claude;
mod client;
#[cfg(feature = "codex")]
mod codex;
mod destinations;
mod editor;
mod send;
mod socket;
mod tools;

pub use client::dispatch;
pub use destinations::{Candidate, Discovery};
pub use editor::SelectionSnapshot;
pub use send::{Config, Sender};
pub use socket::{listen, Approval, Attachment, Server, SessionRegistry};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSession {
    pub session_id: String,
    pub harness: Option<String>,
    pub label: Option<String>,
}

impl AgentSession {
    fn address(&self) -> (&Option<String>, &str) {
        (&self.harness, &self.session_id)
    }
}

use anyhow::{ensure, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const CONTEXT_METHOD: &str = "context";
const REGISTER_METHOD: &str = "register";
/// The editor pushes a prompt to a registered adapter with this method.
const DELIVER_METHOD: &str = "deliver";
const APPROVAL_PENDING: i32 = -32001;
const SELECTION_METHOD: &str = "selection_snapshot";
const SELECTION_URI_PREFIX: &str = "mitos://selection/";
const CONTEXT_URI: &str = "mitos://editor/context";
const WIRE_VERSION: u32 = 1;
const MAX_FRAME: usize = 256 * 1024;

async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Value>> {
    let mut line = Vec::new();
    if reader
        .take(MAX_FRAME as u64 + 1)
        .read_until(b'\n', &mut line)
        .await?
        == 0
    {
        return Ok(None);
    }
    ensure!(
        line.len() <= MAX_FRAME && line.ends_with(b"\n"),
        "invalid frame length"
    );
    Ok(Some(serde_json::from_slice(&line)?))
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), value: Value) -> Result<()> {
    let mut line = serde_json::to_vec(&value)?;
    ensure!(line.len() < MAX_FRAME, "response exceeds frame limit");
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

fn response(id: Value, result: std::result::Result<Value, (i32, String)>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    }
}

fn resource_contents(uri: &str, value: &Value) -> Value {
    json!({"contents": [{
        "uri": uri, "mimeType": "application/json", "text": value.to_string()
    }]})
}
