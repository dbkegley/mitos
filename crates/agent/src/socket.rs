use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::future::Future;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::editor::query_on_editor;
use crate::tools::{Query, Request, Tool};
use view::callbacks::EditorCallbackSender;

use crate::{
    read_frame, response, write_frame, AgentSession, SelectionSnapshot, APPROVAL_PENDING,
    CONTEXT_METHOD, DELIVER_METHOD, MAX_FRAME, REGISTER_METHOD, SELECTION_METHOD, SELECTION_URI_PREFIX,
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
    /// The last connection number that the listener gave out.
    connections: u64,
    sessions: Vec<Connected>,
    /// Selection snapshots by URI. The random URI is the access key.
    snapshots: HashMap<String, Value>,
}

impl SessionRegistry {
    pub(crate) fn generation(&self) -> uuid::Uuid {
        self.generation
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.inner.lock().unwrap().closed
    }

    pub fn connected(&self) -> Vec<AgentSession> {
        let mut sessions: Vec<_> = (self.inner.lock().unwrap().sessions.iter())
            .map(|entry| entry.session.clone())
            .collect();
        sessions.sort_by(|a, b| a.address().cmp(&b.address()));
        sessions
    }

    pub fn is_connected(&self, target: &AgentSession) -> bool {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .iter()
            .any(|entry| entry.session.address() == target.address())
    }

    /// Gives a registered session the ID that discovery reports for its
    /// agent process. Claude Code keeps its adapter across `/clear` and
    /// `/resume`, so its registered ID can be stale. Approval belongs to the
    /// connection and does not change. Returns the session before the change.
    pub(crate) fn correct(&self, pid: u32, discovered: &AgentSession) -> Option<AgentSession> {
        let mut registry = self.inner.lock().unwrap();
        if (registry.sessions.iter()).any(|entry| entry.session.address() == discovered.address()) {
            return None;
        }
        let entry = registry.sessions.iter_mut().find(|entry| {
            entry.pid == Some(pid) && entry.session.harness == discovered.harness
        })?;
        let previous = entry.session.clone();
        entry.session.session_id.clone_from(&discovered.session_id);
        Some(previous)
    }

    #[cfg(test)]
    pub(crate) fn register_for_test(&self, session: AgentSession, pid: Option<u32>) {
        let mut registry = self.inner.lock().unwrap();
        registry.connections += 1;
        let connection = registry.connections;
        registry.sessions.push(Connected {
            connection,
            session,
            pid,
            outbox: mpsc::channel(1).0,
        });
    }

    /// Passes a prompt to the adapter connection that the target session
    /// registered. Succeeds when the adapter acknowledges the prompt.
    pub async fn deliver(&self, target: &AgentSession, prompt: &str) -> Result<()> {
        ensure!(
            serde_json::to_string(prompt)?.len() < MAX_FRAME - 1024,
            "The prompt is too large to send"
        );
        let outbox = (self.inner.lock().unwrap().sessions.iter())
            .find(|entry| entry.session.address() == target.address())
            .map(|entry| entry.outbox.clone())
            .context("The agent session has no Mitos MCP connection")?;
        let (reply, acknowledged) = oneshot::channel();
        outbox
            .try_send(Push {
                session: target.clone(),
                prompt: prompt.to_owned(),
                reply,
            })
            .map_err(|_| anyhow::anyhow!("The agent session has too many queued prompts"))?;
        timeout(DELIVERY_TIMEOUT, acknowledged)
            .await
            .map_err(|_| anyhow::anyhow!("The agent session did not acknowledge the prompt"))?
            .map_err(|_| anyhow::anyhow!("The agent session closed its Mitos connection"))?
    }

    pub fn attach(&self, snapshot: &SelectionSnapshot) -> Result<Attachment> {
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
        registry.snapshots.insert(uri.clone(), snapshot);
        Ok(Attachment {
            registry: self.clone(),
            uri,
            delivered: false,
        })
    }

    /// Any approved connection that presents the URI can read the snapshot.
    fn read_attachment(&self, uri: &str) -> Result<Value> {
        self.inner
            .lock()
            .unwrap()
            .snapshots
            .get(uri)
            .cloned()
            .context("Selection attachment is unavailable")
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

/// A prompt for a registered adapter, which passes it to its agent session.
struct Push {
    session: AgentSession,
    prompt: String,
    reply: oneshot::Sender<Result<()>>,
}

/// A registered session and the queue of prompts for its connection.
struct Connected {
    connection: u64,
    session: AgentSession,
    /// The agent process, as the adapter reports it.
    pid: Option<u32>,
    outbox: mpsc::Sender<Push>,
}

/// The registry entry of one connection. Discovery can correct the
/// session ID in the entry, so the entry is the only copy of it.
struct Registration<'a> {
    sessions: &'a SessionRegistry,
    changed: &'a (dyn Fn() + Sync),
    outbox: mpsc::Sender<Push>,
    connection: u64,
}

impl<'a> Registration<'a> {
    fn new(
        sessions: &'a SessionRegistry,
        changed: &'a (dyn Fn() + Sync),
        outbox: mpsc::Sender<Push>,
    ) -> Self {
        let connection = {
            let mut registry = sessions.inner.lock().unwrap();
            registry.connections += 1;
            registry.connections
        };
        Self {
            sessions,
            changed,
            outbox,
            connection,
        }
    }

    fn session(&self) -> Option<AgentSession> {
        (self.sessions.inner.lock().unwrap().sessions.iter())
            .find(|entry| entry.connection == self.connection)
            .map(|entry| entry.session.clone())
    }

    fn holds(&self, session: &AgentSession) -> bool {
        self.session()
            .is_some_and(|current| current.address() == session.address())
    }

    fn register(&mut self, session: AgentSession, pid: Option<u32>) -> Result<String> {
        let mut registry = self.sessions.inner.lock().unwrap();
        ensure!(!registry.closed, "editor disconnected");
        let sessions = &mut registry.sessions;
        ensure!(
            !sessions.iter().any(|entry| entry.connection != self.connection
                && entry.session.address() == session.address()),
            "session ID is already registered on another connection"
        );
        let session_id = session.session_id.clone();
        match sessions
            .iter_mut()
            .find(|entry| entry.connection == self.connection)
        {
            Some(entry) => {
                entry.session = session;
                entry.pid = pid;
            }
            None => sessions.push(Connected {
                connection: self.connection,
                session,
                pid,
                outbox: self.outbox.clone(),
            }),
        }
        drop(registry);
        (self.changed)();
        Ok(session_id)
    }

    fn disconnect(&mut self) {
        let mut registry = self.sessions.inner.lock().unwrap();
        let before = registry.sessions.len();
        (registry.sessions).retain(|entry| entry.connection != self.connection);
        let removed = registry.sessions.len() != before;
        drop(registry);
        if removed {
            (self.changed)();
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// How long one frame may take to arrive or to send.
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a read waits for the first approval decision before the adapter
/// learns that approval is pending.
const APPROVAL_WAIT: Duration = Duration::from_secs(40);
/// How long a prompt may wait for the adapter's acknowledgement.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// What the connection loop does after one event.
enum Step {
    Reply(Value, std::result::Result<Value, (i32, String)>),
    Decide(Value, Request, Approval),
}

/// Completes with the next approval decision. A closed decision channel
/// means No.
async fn next_decision(pending: &mut Option<mpsc::UnboundedReceiver<Approval>>) -> Approval {
    match pending {
        Some(receiver) => receiver.recv().await.unwrap_or(Approval::No),
        None => std::future::pending().await,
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
    let query = &query;
    let read = |request: Request| async move {
        let data = match request {
            Request::Register(..) => unreachable!("registration needs no approval"),
            Request::Selection(uri) => sessions.read_attachment(&uri),
            Request::Query(request) => timeout(FRAME_TIMEOUT, query(request))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("editor context request timed out"))),
        };
        data.map(|data| json!({"data": data}))
            .map_err(|err| (-32000, err.to_string()))
    };
    let mut stream = BufReader::new(stream);
    let (outbox, mut pushes) = mpsc::channel(8);
    let mut approved = false;
    let mut pending = None::<mpsc::UnboundedReceiver<Approval>>;
    // A read that waits for the first approval decision on this connection.
    let mut waiting = None::<(Value, Request, Instant)>;
    let mut deliveries = HashMap::<u64, oneshot::Sender<Result<()>>>::new();
    let mut next_delivery = 0;
    let mut registration = Registration::new(sessions, &changed, outbox);
    loop {
        // Registered or approved clients may wait between requests. Once a
        // frame starts, require the rest of it to arrive promptly.
        let may_idle = approved || pending.is_some() || registration.session().is_some();
        let deadline = waiting.as_ref().map(|(_, _, deadline)| *deadline);
        // Each branch writes whole frames, so replies and pushes never
        // interleave on the socket.
        let step = tokio::select! {
            ready = stream.fill_buf() => {
                if ready?.is_empty() {
                    break;
                }
                let frame = timeout(FRAME_TIMEOUT, read_frame(&mut stream))
                    .await??
                    .context("the adapter closed the connection inside a frame")?;
                if frame.get("method").is_none() {
                    // The adapter acknowledges a pushed prompt.
                    if let Some(reply) = frame["id"].as_u64().and_then(|id| deliveries.remove(&id)) {
                        let _ = reply.send(match frame["error"]["message"].as_str() {
                            Some(message) => Err(anyhow::anyhow!("{message}")),
                            None => Ok(()),
                        });
                    }
                    continue;
                }
                ensure!(waiting.is_none(), "the adapter sent a request before the previous reply");
                let id = frame["id"].clone();
                match parse_request(frame) {
                    Err(error) => Step::Reply(id, Err(error)),
                    // Registration makes a session reachable but grants no access.
                    Ok(Request::Register(session, pid)) => {
                        if registration.session().is_some() && !registration.holds(&session) {
                            // Approval covers the identity that the user saw.
                            registration.disconnect();
                            approved = false;
                            pending = None;
                        }
                        let result = registration
                            .register(session, pid)
                            .map(|session_id| {
                                json!({"data": {
                                    "session_id": session_id,
                                    "approval": if approved { "approved" } else { "required" },
                                }})
                            })
                            .map_err(|err| (-32000, err.to_string()));
                        Step::Reply(id, result)
                    }
                    Ok(request) if approved => Step::Decide(id, request, Approval::Yes),
                    Ok(request) => match &mut pending {
                        Some(receiver) => {
                            let approval = match receiver.try_recv() {
                                Ok(decision) => decision,
                                Err(mpsc::error::TryRecvError::Empty) => Approval::Deferred,
                                Err(mpsc::error::TryRecvError::Disconnected) => Approval::No,
                            };
                            Step::Decide(id, request, approval)
                        }
                        None => {
                            let (reply, receiver) = mpsc::unbounded_channel();
                            approve(registration.session(), reply).await;
                            pending = Some(receiver);
                            waiting = Some((id, request, Instant::now() + APPROVAL_WAIT));
                            continue;
                        }
                    },
                }
            }
            approval = next_decision(&mut pending), if deadline.is_some() => {
                let (id, request, _) = waiting.take().expect("a read is waiting");
                Step::Decide(id, request, approval)
            }
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                let (id, request, _) = waiting.take().expect("a read is waiting");
                Step::Decide(id, request, Approval::Deferred)
            }
            Some(push) = pushes.recv() => {
                if push.reply.is_closed() {
                    // The sender gave up before the prompt left the queue.
                    continue;
                }
                if !registration.holds(&push.session) {
                    let _ = push.reply.send(Err(anyhow::anyhow!(
                        "The agent session is no longer connected to Mitos"
                    )));
                    continue;
                }
                next_delivery += 1;
                let frame = json!({
                    "jsonrpc": "2.0", "id": next_delivery, "method": DELIVER_METHOD,
                    "params": {"version": WIRE_VERSION, "arguments": {"prompt": push.prompt}},
                });
                timeout(FRAME_TIMEOUT, write_frame(stream.get_mut(), frame)).await??;
                deliveries.insert(next_delivery, push.reply);
                continue;
            }
            () = sleep(FRAME_TIMEOUT), if !may_idle => {
                bail!("an unregistered connection must not idle");
            }
        };
        let mut close = false;
        let (id, result) = match step {
            Step::Reply(id, result) => (id, result),
            Step::Decide(id, request, Approval::Yes) => {
                pending = None;
                approved = true;
                (id, read(request).await)
            }
            Step::Decide(id, _, Approval::No) => {
                close = true;
                (id, Err((-32000, "editor access denied".into())))
            }
            Step::Decide(id, _, Approval::Deferred) => (
                id,
                Err((APPROVAL_PENDING, "editor approval is pending".into())),
            ),
        };
        timeout(
            FRAME_TIMEOUT,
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
    fn only_delivered_attachments_persist() -> Result<()> {
        let registry = SessionRegistry::default();
        let snapshot = SelectionSnapshot::fixture();
        let sent = registry.attach(&snapshot)?;
        let uri = sent.uri().to_owned();
        sent.delivered();
        let failed = registry.attach(&snapshot)?;
        let failed_uri = failed.uri().to_owned();
        drop(failed);
        assert!(registry.read_attachment(&failed_uri).is_err());
        assert_eq!(
            registry.read_attachment(&uri)?["ranges"][0]["text"],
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
    async fn prompts_reach_the_registered_connection_while_a_read_waits() -> Result<()> {
        let (server, client) = tokio::io::duplex(4096);
        let sessions = SessionRegistry::default();
        let decision = RefCell::new(None::<mpsc::UnboundedSender<Approval>>);
        let target = AgentSession {
            session_id: "conversation".into(),
            harness: Some("claude".into()),
            label: None,
        };
        let early = sessions.deliver(&target, "early").await;
        assert!(early.unwrap_err().to_string().contains("no Mitos MCP connection"));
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
                request(
                    "register",
                    json!({"session_id": "conversation", "harness": "claude"}),
                ),
            )
            .await?;
            read_frame(&mut client).await?.context("missing response")?;
            // This read waits for the user's decision.
            write_frame(client.get_mut(), request("focus", json!({}))).await?;
            let deliver = async {
                sessions.deliver(&target, "hello").await?;
                let refused = sessions.deliver(&target, "again").await;
                assert_eq!(refused.unwrap_err().to_string(), "not now");
                Ok::<_, anyhow::Error>(())
            };
            let adapter = async {
                for (prompt, reply) in [
                    ("hello", Ok(json!({}))),
                    ("again", Err((-32000, "not now".to_owned()))),
                ] {
                    let push = read_frame(&mut client).await?.context("missing push")?;
                    assert_eq!(push["method"], DELIVER_METHOD);
                    assert_eq!(push["params"]["arguments"]["prompt"], prompt);
                    write_frame(client.get_mut(), response(push["id"].clone(), reply)).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(deliver, adapter)?;
            assert!(decision
                .borrow_mut()
                .take()
                .unwrap()
                .send(Approval::Yes)
                .is_ok());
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
                    |_, reply| {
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
        let closed = sessions.deliver(&target, "late").await;
        assert!(closed.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_corrected_session_keeps_its_connection_and_approval() -> Result<()> {
        let (server, client) = tokio::io::duplex(4096);
        let sessions = SessionRegistry::default();
        let approvals = Cell::new(0);
        let claude = |id: &str| AgentSession {
            session_id: id.into(),
            harness: Some("claude".into()),
            label: None,
        };
        let exercise = async {
            let mut client = BufReader::new(client);
            let mut call = async |method: &str, arguments: Value| {
                write_frame(
                    client.get_mut(),
                    json!({
                        "jsonrpc": "2.0", "id": 1, "method": method,
                        "params": {"version": WIRE_VERSION, "arguments": arguments},
                    }),
                )
                .await?;
                read_frame(&mut client).await?.context("missing response")
            };
            let bad = call(
                "register",
                json!({"session_id": "before", "harness": "claude", "pid": "x"}),
            )
            .await?;
            assert!(bad["error"]["message"].as_str().unwrap().contains("process ID"));
            call(
                "register",
                json!({"session_id": "before", "harness": "claude", "pid": 42}),
            )
            .await?;
            assert!(call("focus", json!({})).await?["result"].is_object());
            assert_eq!(sessions.correct(42, &claude("after")), Some(claude("before")));
            assert_eq!(sessions.connected(), [claude("after")]);
            // Approval belongs to the connection, so the read needs no prompt.
            assert!(call("focus", json!({})).await?["result"].is_object());
            assert_eq!(approvals.get(), 1);
            let after = claude("after");
            let deliver = sessions.deliver(&after, "hello");
            let adapter = async {
                let push = read_frame(&mut client).await?.context("missing push")?;
                assert_eq!(push["params"]["arguments"]["prompt"], "hello");
                write_frame(client.get_mut(), response(push["id"].clone(), Ok(json!({})))).await
            };
            tokio::try_join!(deliver, adapter)?;
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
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
                    .insert(uri.clone(), snapshot.clone());
                // The URI is the access key, so every approved connection can read it.
                let read = request(SELECTION_METHOD, json!({"uri": uri}));
                for client in [&mut first, &mut second] {
                    let reply = call(client, read.clone()).await?;
                    assert_eq!(reply["result"]["data"], snapshot);
                }
                let unknown = request(
                    SELECTION_METHOD,
                    json!({"uri": format!("{SELECTION_URI_PREFIX}other")}),
                );
                assert!(call(&mut first, unknown).await?["error"].is_object());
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
