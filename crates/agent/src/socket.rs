use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::future::Future;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::editor::query_on_editor;
use crate::tools::{Query, Request, Tool};
use view::callbacks::EditorCallbackSender;

use crate::{
    read_frame, response, write_frame, AgentSession, SelectionSnapshot, APPROVAL_PENDING,
    CONTEXT_METHOD, MAX_FRAME, REGISTER_METHOD, SELECTION_METHOD, SELECTION_URI_PREFIX,
    WIRE_VERSION,
};

/// Each agent session keeps one connection while it has an identity.
const MAX_CONNECTIONS: usize = 32;

pub(crate) fn runtime_dir() -> Result<PathBuf> {
    // SAFETY: geteuid has no arguments or memory effects.
    let uid = unsafe { libc::geteuid() };
    let runtime = if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        Some(PathBuf::from(runtime))
    } else {
        // Linux login sessions commonly use this directory. A client launched
        // with a filtered environment can still find the editor's socket there.
        #[cfg(target_os = "linux")]
        {
            let runtime = PathBuf::from(format!("/run/user/{uid}"));
            check_private(&runtime, uid).ok().map(|()| runtime)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    };
    let dir = if let Some(runtime) = runtime {
        ensure!(runtime.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
        check_private(&runtime, uid)?;
        runtime.join("mitos-agents")
    } else {
        PathBuf::from(format!("/tmp/mitos-agents-{uid}"))
    };
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err.into()),
    }
    check_private(&dir, uid)?;
    Ok(dir)
}

fn check_private(path: &Path, uid: libc::uid_t) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o777 == 0o700,
        "{} must be an owned directory with mode 0700",
        path.display()
    );
    Ok(())
}

pub struct Server {
    _owner: SocketOwner,
    task: tokio::task::JoinHandle<()>,
    sessions: SessionRegistry,
}

#[derive(Clone)]
pub struct SessionRegistry {
    inner: Arc<Mutex<Registry>>,
    generation: uuid::Uuid,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            generation: uuid::Uuid::new_v4(),
        }
    }
}

/// A reference is readable during delivery, but only successful delivery
/// keeps it in the registry beyond the lifetime of the send operation.
pub struct Attachment {
    registry: SessionRegistry,
    uri: String,
    delivered: bool,
}

impl Attachment {
    pub fn uri(&self) -> &str {
        &self.uri
    }

    pub fn delivered(mut self) {
        self.delivered = true;
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if !self.delivered {
            self.registry
                .inner
                .lock()
                .unwrap()
                .snapshots
                .remove(&self.uri);
        }
    }
}

#[derive(Default)]
struct Registry {
    closed: bool,
    sessions: Vec<AgentSession>,
    snapshots: HashMap<String, (AgentSession, Value)>,
}

impl SessionRegistry {
    pub(crate) fn generation(&self) -> uuid::Uuid {
        self.generation
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.inner.lock().unwrap().closed
    }

    pub fn connected(&self) -> Vec<AgentSession> {
        let mut sessions = self.inner.lock().unwrap().sessions.clone();
        sessions.sort_by(|a, b| a.address().cmp(&b.address()));
        sessions
    }

    pub fn is_connected(&self, target: &AgentSession) -> bool {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .iter()
            .any(|session| session.address() == target.address())
    }

    pub fn attach(
        &self,
        target: &AgentSession,
        snapshot: &SelectionSnapshot,
    ) -> Result<Attachment> {
        let uri = format!("{SELECTION_URI_PREFIX}{}", uuid::Uuid::new_v4());
        let snapshot = snapshot.value()?;
        // MCP encodes the JSON snapshot in a text field, which adds another layer of escaping.
        let contents = crate::resource_contents(&uri, &json!({"data": snapshot}));
        ensure!(
            serde_json::to_vec(&contents)?.len() < MAX_FRAME - 1024,
            "The selection is too large to attach"
        );
        let mut registry = self.inner.lock().unwrap();
        ensure!(!registry.closed, "The Mitos attachment registry is closed");
        registry
            .snapshots
            .insert(uri.clone(), (target.clone(), snapshot));
        Ok(Attachment {
            registry: self.clone(),
            uri,
            delivered: false,
        })
    }

    fn read_attachment(&self, session: &AgentSession, uri: &str) -> Result<Value> {
        self.inner
            .lock()
            .unwrap()
            .snapshots
            .get(uri)
            .filter(|(target, _)| target.address() == session.address())
            .map(|(_, snapshot)| snapshot.clone())
            .context("Selection attachment is unavailable for this session")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        *self.sessions.inner.lock().unwrap() = Registry {
            closed: true,
            ..Registry::default()
        };
    }
}

struct SocketOwner {
    path: PathBuf,
    _lock: File,
}

impl Drop for SocketOwner {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn workspace_id(workspace: &Path) -> Result<String> {
    let root = workspace.canonicalize()?;
    // A 128-bit prefix keeps the socket name within Unix path length limits.
    let digest = Sha256::digest(root.as_os_str().as_bytes());
    Ok(digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    Yes,
    No,
    Deferred,
}

pub fn listen<A>(
    workspace: &Path,
    sessions: SessionRegistry,
    approve: impl Fn(Option<AgentSession>, mpsc::UnboundedSender<Approval>) -> A + Send + Sync + 'static,
    editor: EditorCallbackSender,
) -> Result<Option<Server>>
where
    A: Future<Output = ()> + Send + 'static,
{
    let dir = runtime_dir()?;
    let id = workspace_id(workspace)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(format!("{id}.lock")))?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(err)) => return Err(err.into()),
    }
    let path = dir.join(format!("{id}.sock"));
    match fs::remove_file(&path) {
        Ok(()) => (),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    let listener =
        UnixListener::bind(&path).with_context(|| format!("could not bind {}", path.display()))?;
    let owner = SocketOwner { path, _lock: lock };
    fs::set_permissions(&owner.path, Permissions::from_mode(0o600))?;

    let live_sessions = sessions.clone();
    let workspace = Arc::new(workspace.to_owned());
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        let approve = Arc::new(approve);
        let sessions = live_sessions;
        loop {
            tokio::select! {
                Some(_) = clients.join_next(), if !clients.is_empty() => {}
                incoming = listener.accept(), if clients.len() < MAX_CONNECTIONS => {
                    let Ok((stream, _)) = incoming else { break };
                    let approve = approve.clone();
                    let sessions = sessions.clone();
                    let editor = editor.clone();
                    let workspace = workspace.clone();
                    clients.spawn(async move {
                        let _ = serve(
                            stream, &sessions, || editor.redraw().request(),
                            |session, reply| approve(session, reply),
                            |query| query_on_editor(editor.clone(), workspace.clone(), sessions.clone(), query),
                        ).await;
                    });
                }
            }
        }
    });
    Ok(Some(Server {
        task,
        sessions,
        _owner: owner,
    }))
}

struct Registration<'a> {
    sessions: &'a SessionRegistry,
    changed: &'a (dyn Fn() + Sync),
    session: Option<AgentSession>,
}

impl Registration<'_> {
    fn register(&mut self, session: AgentSession) -> Result<String> {
        let mut registry = self.sessions.inner.lock().unwrap();
        ensure!(!registry.closed, "editor disconnected");
        let sessions = &mut registry.sessions;
        let existing = sessions
            .iter_mut()
            .find(|entry| entry.address() == session.address());
        if let Some(existing) = existing {
            ensure!(
                self.session
                    .as_ref()
                    .is_some_and(|current| current.address() == session.address()),
                "session ID is already registered on another connection"
            );
            *existing = session.clone();
        } else {
            sessions.push(session.clone());
        }
        let session_id = session.session_id.clone();
        self.session = Some(session);
        drop(registry);
        (self.changed)();
        Ok(session_id)
    }

    fn disconnect(&mut self) {
        if let Some(session) = self.session.take() {
            self.sessions
                .inner
                .lock()
                .unwrap()
                .sessions
                .retain(|entry| entry.address() != session.address());
            (self.changed)();
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.disconnect();
    }
}

async fn serve<A, Q>(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    sessions: &SessionRegistry,
    changed: impl Fn() + Sync,
    approve: impl Fn(Option<AgentSession>, mpsc::UnboundedSender<Approval>) -> A,
    query: impl Fn(Query) -> Q,
) -> Result<()>
where
    A: Future<Output = ()>,
    Q: Future<Output = Result<Value>>,
{
    let mut stream = BufReader::new(stream);
    let mut approved = false;
    let mut pending = None::<mpsc::UnboundedReceiver<Approval>>;
    let mut registration = Registration {
        sessions,
        changed: &changed,
        session: None,
    };
    loop {
        // Registered or approved clients may wait between requests. Once a
        // frame starts, require the rest of it to arrive promptly.
        if (approved || pending.is_some() || registration.session.is_some())
            && stream.fill_buf().await?.is_empty()
        {
            break;
        }
        let Some(request) = timeout(Duration::from_secs(2), read_frame(&mut stream)).await?? else {
            break;
        };
        let id = request["id"].clone();
        let mut close = false;
        let result = match parse_request(request) {
            Err(error) => Err(error),
            // Registration makes a session reachable but grants no access.
            Ok(Request::Register(session)) => {
                if registration
                    .session
                    .as_ref()
                    .is_some_and(|current| current.address() != session.address())
                {
                    // Approval covers the identity that the user saw.
                    registration.disconnect();
                    approved = false;
                    pending = None;
                }
                registration
                    .register(session)
                    .map(|session_id| {
                        json!({"data": {
                            "session_id": session_id,
                            "approval": if approved { "approved" } else { "required" },
                        }})
                    })
                    .map_err(|err| (-32000, err.to_string()))
            }
            Ok(request) => {
                let approval = if approved {
                    Approval::Yes
                } else if let Some(receiver) = &mut pending {
                    match receiver.try_recv() {
                        Ok(decision) => decision,
                        Err(mpsc::error::TryRecvError::Empty) => Approval::Deferred,
                        Err(mpsc::error::TryRecvError::Disconnected) => Approval::No,
                    }
                } else {
                    let (reply, mut receiver) = mpsc::unbounded_channel();
                    approve(registration.session.clone(), reply).await;
                    let decision = timeout(Duration::from_secs(40), receiver.recv())
                        .await
                        .unwrap_or(Some(Approval::Deferred))
                        .unwrap_or(Approval::No);
                    if decision == Approval::Deferred {
                        pending = Some(receiver);
                    }
                    decision
                };
                match approval {
                    Approval::Yes => {
                        pending = None;
                        approved = true;
                        let data = match request {
                            Request::Register(_) => unreachable!("handled before approval"),
                            Request::Selection(uri) => registration
                                .session
                                .as_ref()
                                .context("Register this agent session before reading selection attachments")
                                .and_then(|session| sessions.read_attachment(session, &uri)),
                            Request::Query(query_request) => {
                                match timeout(Duration::from_secs(2), query(query_request)).await {
                                    Ok(result) => result,
                                    Err(_) => {
                                        Err(anyhow::anyhow!("editor context request timed out"))
                                    }
                                }
                            }
                        };
                        data.map(|data| json!({"data": data}))
                            .map_err(|err| (-32000, err.to_string()))
                    }
                    Approval::No => {
                        close = true;
                        Err((-32000, "editor access denied".into()))
                    }
                    Approval::Deferred => {
                        Err((APPROVAL_PENDING, "editor approval is pending".into()))
                    }
                }
            }
        };
        timeout(
            Duration::from_secs(2),
            write_frame(stream.get_mut(), response(id, result)),
        )
        .await??;
        if close {
            break;
        }
    }
    Ok(())
}

fn parse_request(mut request: Value) -> std::result::Result<Request, (i32, String)> {
    let id = &request["id"];
    if request["jsonrpc"] != "2.0" || !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Err((-32600, "invalid request".into()));
    }
    if request["params"]["version"] != WIRE_VERSION {
        return Err((
            -32602,
            format!("Mitos socket protocol version {WIRE_VERSION} required"),
        ));
    }
    let args = request
        .get_mut("params")
        .and_then(|params| params.get_mut("arguments"))
        .map(Value::take)
        .unwrap_or_default();
    let tool = match request["method"].as_str() {
        Some(SELECTION_METHOD) => {
            return args["uri"]
                .as_str()
                .filter(|uri| uri.starts_with(SELECTION_URI_PREFIX))
                .map(|uri| Request::Selection(uri.to_owned()))
                .ok_or_else(|| (-32602, "expected a Mitos selection resource URI".into()))
        }
        Some(REGISTER_METHOD) => {
            return crate::tools::parse_registration(args).map_err(|err| (-32602, err.to_string()))
        }
        Some(CONTEXT_METHOD) => Some(Tool::Focus),
        Some(name) => Tool::find(name),
        None => None,
    }
    .ok_or_else(|| (-32601, "unknown method".into()))?;
    tool.parse(args).map_err(|err| (-32602, err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn approval_can_follow_capture_and_only_delivered_attachments_persist() -> Result<()> {
        let registry = SessionRegistry::default();
        let session = AgentSession {
            harness: Some("codex".into()),
            session_id: "thread".into(),
            label: None,
        };
        let snapshot = SelectionSnapshot::fixture();
        let sent = registry.attach(&session, &snapshot)?;
        assert!(!registry.is_connected(&session));
        let uri = sent.uri().to_owned();
        sent.delivered();
        let mut registration = Registration {
            sessions: &registry,
            session: None,
            changed: &|| (),
        };
        registration.register(session.clone())?;
        let failed = registry.attach(&session, &snapshot)?;
        let failed_uri = failed.uri().to_owned();
        drop(failed);
        assert!(registry.read_attachment(&session, &failed_uri).is_err());
        assert_eq!(
            registry.read_attachment(&session, &uri)?["ranges"][0]["text"],
            "original"
        );
        Ok(())
    }

    #[tokio::test]
    async fn registration_needs_no_approval_but_reads_wait_for_it() -> Result<()> {
        let (server, client) = tokio::io::duplex(4096);
        let sessions = SessionRegistry::default();
        let decision = RefCell::new(None::<mpsc::UnboundedSender<Approval>>);
        let exercise = async {
            let mut client = BufReader::new(client);
            let request = |method, arguments| {
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": method,
                    "params": {"version": WIRE_VERSION, "arguments": arguments},
                })
            };
            write_frame(
                client.get_mut(),
                request("register", json!({"session_id": "session"})),
            )
            .await?;
            let reply = read_frame(&mut client).await?.context("missing response")?;
            assert_eq!(reply["result"]["data"]["approval"], "required");
            assert_eq!(sessions.connected()[0].session_id, "session");

            // A registered connection may stay idle without approval.
            tokio::time::sleep(Duration::from_millis(2100)).await;
            for _ in 0..2 {
                write_frame(client.get_mut(), request("focus", json!({}))).await?;
                let reply = read_frame(&mut client).await?.context("missing response")?;
                assert_eq!(reply["error"]["code"], APPROVAL_PENDING);
            }
            assert!(decision
                .borrow_mut()
                .take()
                .unwrap()
                .send(Approval::Yes)
                .is_ok());
            write_frame(client.get_mut(), request("focus", json!({}))).await?;
            let reply = read_frame(&mut client).await?.context("missing response")?;
            assert_eq!(reply["result"]["data"]["focused"], true);
            Ok(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                serve(
                    server,
                    &sessions,
                    || (),
                    |session, reply| {
                        assert_eq!(session.unwrap().session_id, "session");
                        assert!(reply.send(Approval::Deferred).is_ok());
                        assert!(decision.borrow_mut().replace(reply).is_none());
                        std::future::ready(())
                    },
                    |_| async { Ok(json!({"focused": true})) },
                ),
                exercise,
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert!(sessions.connected().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn unregistered_connections_must_not_idle() -> Result<()> {
        let (server, client) = tokio::io::duplex(4096);
        let sessions = SessionRegistry::default();
        let result = timeout(
            Duration::from_secs(5),
            serve(
                server,
                &sessions,
                || (),
                |_, _| async { unreachable!() },
                |_| async { unreachable!() },
            ),
        )
        .await?;
        assert!(result.is_err());
        drop(client);
        Ok(())
    }

    #[tokio::test]
    async fn approval_is_scoped_to_the_connection() -> Result<()> {
        let approvals = Cell::new(0);
        let queries = Cell::new(0);
        let sessions = SessionRegistry::default();

        for expected_approvals in 1..=2 {
            let (server, client) = tokio::io::duplex(4096);
            tokio::try_join!(
                serve(
                    server,
                    &sessions,
                    || (),
                    |_, reply| {
                        approvals.set(approvals.get() + 1);
                        reply.send(Approval::Yes).ok();
                        std::future::ready(())
                    },
                    |query| {
                        let queries = &queries;
                        async move {
                            queries.set(queries.get() + 1);
                            let name = match query {
                                Query::Focus => "focus",
                                Query::Diagnostics(None) => "diagnostics",
                                _ => unreachable!(),
                            };
                            Ok(json!({"name": name, "count": queries.get()}))
                        }
                    },
                ),
                async {
                    let mut client = BufReader::new(client);
                    for (id, method, arguments) in [
                        (1, CONTEXT_METHOD, json!({})),
                        (2, "diagnostics", json!({"all": true})),
                    ] {
                        write_frame(
                            client.get_mut(),
                            json!({
                                "jsonrpc": "2.0", "id": id, "method": method,
                                "params": {"version": WIRE_VERSION, "arguments": arguments},
                            }),
                        )
                        .await?;
                        let reply = timeout(Duration::from_secs(2), read_frame(&mut client))
                            .await??
                            .context("missing context reply")?;
                        let expected_name = if id == 1 { "focus" } else { method };
                        assert_eq!(reply["result"]["data"]["name"], expected_name);
                        assert_eq!(
                            reply["result"]["data"]["count"],
                            (expected_approvals - 1) * 2 + id
                        );
                        assert_eq!(approvals.get(), expected_approvals);
                    }
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn connected_sessions_are_scoped_to_their_connections() -> Result<()> {
        use tokio::{io::DuplexStream, sync::Notify};

        let sessions = SessionRegistry::default();
        let changed = Notify::new();
        let (first_server, first) = tokio::io::duplex(4096);
        let (second_server, second) = tokio::io::duplex(4096);
        let serve_client = |stream| {
            serve(
                stream,
                &sessions,
                || changed.notify_one(),
                |_, reply| async move {
                    reply.send(Approval::Yes).ok();
                },
                |_| async { Ok(json!({"focused": true})) },
            )
        };
        let request = |method, arguments| {
            json!({
                "jsonrpc": "2.0", "id": 1, "method": method,
                "params": {"version": WIRE_VERSION, "arguments": arguments},
            })
        };
        async fn call(client: &mut BufReader<DuplexStream>, request: Value) -> Result<Value> {
            write_frame(client.get_mut(), request).await?;
            timeout(Duration::from_secs(2), read_frame(client))
                .await??
                .context("missing editor reply")
        }

        tokio::try_join!(
            serve_client(first_server),
            serve_client(second_server),
            async {
                let mut first = BufReader::new(first);
                let mut second = BufReader::new(second);
                let codex = request(
                    "register",
                    json!({
                        "session_id": "same-id", "harness": "codex", "label": "First agent",
                    }),
                );
                assert!(call(&mut first, codex.clone()).await?["result"].is_object());
                assert!(call(&mut second, codex).await?["error"].is_object());
                let other = request(
                    "register",
                    json!({"session_id": "same-id", "harness": "other"}),
                );
                assert!(call(&mut second, other).await?["result"].is_object());

                let connected = sessions.connected();
                assert_eq!(connected.len(), 2);
                assert_eq!(connected[0].label.as_deref(), Some("First agent"));
                let uri = format!("{SELECTION_URI_PREFIX}test");
                let snapshot = json!({"ranges": [{"text": "unsaved selection"}]});
                sessions
                    .inner
                    .lock()
                    .unwrap()
                    .snapshots
                    .insert(uri.clone(), (connected[0].clone(), snapshot.clone()));
                let read = request(SELECTION_METHOD, json!({"uri": uri}));
                let own = call(&mut first, read.clone()).await?;
                assert_eq!(own["result"]["data"], snapshot);
                let denied = call(&mut second, read).await?;
                assert!(denied["error"].is_object());
                for client in [&mut first, &mut second] {
                    let reply = call(client, request("focus", json!({}))).await?;
                    assert_eq!(reply["result"]["data"]["focused"], true);
                }

                drop(first);
                timeout(Duration::from_secs(2), async {
                    while sessions.connected().len() == 2 {
                        changed.notified().await;
                    }
                })
                .await?;
                assert_eq!(sessions.connected(), [connected[1].clone()]);
                Ok(())
            }
        )?;
        assert!(sessions.connected().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_new_identity_needs_fresh_approval_and_disconnects() -> Result<()> {
        let sessions = SessionRegistry::default();
        let approvals = Cell::new(0);
        for steps in [
            &[
                ("first", "required"),
                ("focus", ""),
                ("first", "approved"),
                ("second", "required"),
                ("focus", ""),
            ][..],
            &[("second", "required")][..],
        ] {
            let (server, client) = tokio::io::duplex(4096);
            tokio::try_join!(
                serve(
                    server,
                    &sessions,
                    || (),
                    |_, reply| {
                        approvals.set(approvals.get() + 1);
                        reply.send(Approval::Yes).ok();
                        std::future::ready(())
                    },
                    |_| async { Ok(json!({"focused": true})) },
                ),
                async {
                    let mut client = BufReader::new(client);
                    for &(step, approval) in steps {
                        let (method, arguments) = if step == "focus" {
                            ("focus", json!({}))
                        } else {
                            ("register", json!({"session_id": step}))
                        };
                        write_frame(
                            client.get_mut(),
                            json!({
                                "jsonrpc": "2.0", "id": 1, "method": method,
                                "params": {"version": WIRE_VERSION, "arguments": arguments},
                            }),
                        )
                        .await?;
                        let reply = timeout(Duration::from_secs(2), read_frame(&mut client))
                            .await??
                            .context("missing reply")?;
                        if step == "focus" {
                            assert_eq!(reply["result"]["data"]["focused"], true);
                            continue;
                        }
                        assert_eq!(
                            reply["result"]["data"],
                            json!({"session_id": step, "approval": approval})
                        );
                        let sessions = sessions.connected();
                        assert_eq!(sessions.len(), 1);
                        assert_eq!(sessions[0].session_id, step);
                    }
                    Ok(())
                },
            )?;
            assert!(sessions.connected().is_empty());
        }
        assert_eq!(approvals.get(), 2);
        Ok(())
    }
}
