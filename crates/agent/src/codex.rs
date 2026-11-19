//! Shared local Codex App Server connection for discovery and prompt delivery.
use std::{collections::HashSet, path::PathBuf, time::Duration};

use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UnixStream,
    time::timeout,
};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    WebSocketStream,
};
use uuid::Uuid;

const MAX_MESSAGE: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub id: String,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub preview: String,
    pub status: Status,
    can_accept_direct_input: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct Status {
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedPage {
    data: Vec<String>,
    next_cursor: Option<String>,
}

async fn connect() -> Result<WebSocketStream<UnixStream>> {
    let home = match std::env::var_os("CODEX_HOME").filter(|value| !value.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => stdx::path::home_dir()?.join(".codex"),
    };
    let path = home.join("app-server-control/app-server-control.sock");
    let stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("connecting to {}", path.display()))?;
    initialize(stream).await
}

async fn initialize<S: AsyncRead + AsyncWrite + Unpin>(stream: S) -> Result<WebSocketStream<S>> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let (mut socket, _) = client_async_with_config("ws://localhost/", stream, Some(config)).await?;
    rpc(
        &mut socket,
        1,
        "initialize",
        json!({
            "capabilities": {"experimentalApi": true},
            "clientInfo": {"name": "mitos", "version": env!("CARGO_PKG_VERSION")}
        }),
    )
    .await?;
    socket
        .send(Message::text(json!({"method": "initialized"}).to_string()))
        .await?;
    Ok(socket)
}

pub(crate) async fn loaded_threads() -> Result<Vec<Thread>> {
    timeout(Duration::from_secs(3), async {
        discover(&mut connect().await?).await
    })
    .await
    .context("Codex App Server discovery timed out")?
}

pub(crate) async fn queue(thread_id: &str, prompt: &str) -> Result<()> {
    timeout(Duration::from_secs(10), async {
        enqueue(&mut connect().await?, thread_id, prompt).await
    })
    .await
    .context("Codex App Server queue request timed out")?
}

async fn enqueue(
    socket: &mut WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    thread_id: &str,
    prompt: &str,
) -> Result<()> {
    let message_id = Uuid::new_v4().to_string();
    let result = rpc(
        socket,
        2,
        "thread/queue/add",
        json!({
            "threadId": thread_id,
            "clientUserMessageId": message_id,
            "input": [{"type": "text", "text": prompt}]
        }),
    )
    .await?;
    ensure!(
        result["queuedSubmission"]["clientUserMessageId"] == message_id,
        "Missing Codex queue acknowledgement"
    );
    Ok(())
}

async fn discover(
    socket: &mut WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
) -> Result<Vec<Thread>> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut request_id = 2;
    let mut threads = Vec::new();
    loop {
        let page: LoadedPage = serde_json::from_value(
            rpc(
                socket,
                request_id,
                "thread/loaded/list",
                json!({"cursor": cursor}),
            )
            .await?,
        )?;
        request_id += 1;
        for id in page.data {
            // Threads can unload between listing and reading.
            let reply = rpc(socket, request_id, "thread/read", json!({"threadId": id})).await;
            request_id += 1;
            let value = match reply {
                Ok(value) => value,
                Err(err) if err.is::<RpcError>() => continue,
                Err(err) => return Err(err),
            };
            let thread: Thread = serde_json::from_value(value["thread"].clone())?;
            if thread.can_accept_direct_input == Some(true)
                && matches!(thread.status.kind.as_str(), "idle" | "active")
            {
                threads.push(thread);
            }
        }
        let Some(next) = page.next_cursor else {
            return Ok(threads);
        };
        ensure!(
            seen.insert(next.clone()),
            "Codex repeated a thread-list cursor"
        );
        cursor = Some(next);
    }
}

#[derive(Debug)]
struct RpcError(String);

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RpcError {}

async fn rpc(
    socket: &mut WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let request = json!({"id": id, "method": method, "params": params});
    socket.send(Message::text(request.to_string())).await?;
    while let Some(message) = socket.next().await {
        let Message::Text(text) = message? else {
            continue;
        };
        let mut response: Value = serde_json::from_str(&text)?;
        if response.get("method").is_some() || response["id"] != id {
            continue;
        }
        if let Some(error) = response.get("error") {
            return Err(RpcError(format!("{method}: {error}")).into());
        }
        return response
            .get_mut("result")
            .map(Value::take)
            .context("missing Codex result");
    }
    anyhow::bail!("Codex closed the connection during {method}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    type Socket = WebSocketStream<DuplexStream>;

    async fn request(socket: &mut Socket, method: &str) -> Result<Value> {
        let text = socket
            .next()
            .await
            .context("missing request")??
            .into_text()?;
        let request: Value = serde_json::from_str(&text)?;
        assert_eq!(request["method"], method);
        Ok(request)
    }

    async fn reply(socket: &mut Socket, request: &Value, result: Value) -> Result<()> {
        let response = json!({"id": request["id"], "result": result});
        socket.send(Message::text(response.to_string())).await?;
        Ok(())
    }

    async fn accept(stream: DuplexStream) -> Result<Socket> {
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let init = request(&mut socket, "initialize").await?;
        assert_eq!(init["params"]["capabilities"]["experimentalApi"], true);
        reply(&mut socket, &init, json!({})).await?;
        request(&mut socket, "initialized").await?;
        Ok(socket)
    }

    #[tokio::test]
    async fn discovers_only_eligible_loaded_threads() -> Result<()> {
        let (client, server) = tokio::io::duplex(4096);
        let exchange = async {
            let mut socket = accept(server).await?;
            let list = request(&mut socket, "thread/loaded/list").await?;
            reply(
                &mut socket,
                &list,
                json!({
                    "data": ["unloaded", "fresh", "readonly"], "nextCursor": "next"
                }),
            )
            .await?;
            for (id, capability) in [
                ("unloaded", None),
                ("fresh", Some(true)),
                ("readonly", Some(false)),
            ] {
                let read = request(&mut socket, "thread/read").await?;
                assert_eq!(read["params"]["threadId"], id);
                let thread = json!({
                    "id": id, "cwd": "/workspace", "preview": "",
                    "status": {"type": "idle"}, "canAcceptDirectInput": capability
                });
                reply(&mut socket, &read, json!({"thread": thread})).await?;
            }
            let list = request(&mut socket, "thread/loaded/list").await?;
            assert_eq!(list["params"]["cursor"], "next");
            reply(&mut socket, &list, json!({"data": [], "nextCursor": null})).await
        };
        let (threads, ()) = tokio::try_join!(
            async { discover(&mut initialize(client).await?).await },
            exchange
        )?;
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, "fresh");
        assert_eq!(threads[0].cwd, PathBuf::from("/workspace"));
        Ok(())
    }

    #[tokio::test]
    async fn queue_targets_the_exact_thread_and_checks_the_acknowledgement() -> Result<()> {
        let prompt = "first\n@mitos://selection/id";
        for success in [true, false] {
            let (client, server) = tokio::io::duplex(4096);
            let exchange = async {
                let mut socket = accept(server).await?;
                let add = request(&mut socket, "thread/queue/add").await?;
                let params = &add["params"];
                assert_eq!(params["threadId"], "chosen");
                assert_eq!(params["input"], json!([{"type":"text","text":prompt}]));
                let id = params["clientUserMessageId"].as_str().unwrap();
                assert!(Uuid::parse_str(id).is_ok());
                reply(
                    &mut socket,
                    &add,
                    json!({"queuedSubmission":{
                        "clientUserMessageId": if success { id } else { "other" }
                    }}),
                )
                .await
            };
            let (result, server) = tokio::join!(
                async { enqueue(&mut initialize(client).await?, "chosen", prompt).await },
                exchange
            );
            server?;
            assert_eq!(result.is_ok(), success, "{result:?}");
        }
        Ok(())
    }
}
