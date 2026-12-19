# Agent integration plan

Status: proposal. This document records decisions and their reasons. It is not an implementation plan.

## Goal

Coding agents such as Claude Code run in a terminal beside the editor. They read files from disk, so they do not see unsaved changes, selections or language server diagnostics. The first goal is to give a running agent this editor state. The second goal is to let Mitos host an agent itself.

## Decision 1: One editor API, many adapters

All agent features use one API in a new crate. Adapters only translate between a client and this API, so one set of queries and tests serves every client. The first clients are `mitos ctl` and `mitos mcp`, through a socket. The ACP client comes later and calls the API inside the editor.

The API has queries (snapshots of editor state), edits and events (changes, merged over a short delay). Requests run one at a time on the editor thread through the existing callback channel, so each request sees a consistent state. Tools and resources live in one registry.

## Decision 2: One socket per workspace, with a stable ID

The socket lives in a private runtime directory and its ID comes from the workspace path. The first editor to acquire the workspace lock owns the socket. If the lock is held, subsequent editors log a warning and continue startup without a socket. They skip socket startup for that workspace for the rest of the run. Changing the workspace root closes the previous socket and clears registrations, approvals, snapshots and the selected destination. Mitos checks the new workspace configuration and lock before listening there. Trust decisions and `:config-reload` also refresh the listener. Several agents can connect to the owner and query its editor state. At process exit, including after a crash, the operating system releases the lock. Each listener generates a fresh UUID and includes it in every buffer handle. Requests with a handle from an earlier generation fail and must refresh the buffer list.

The socket speaks a versioned Mitos JSON-RPC, not MCP. MCP stays in `mitos mcp`, so changes to the MCP specification do not reach the editor. A version mismatch between a new client and an old editor fails with a clear error.

The adapter sends one request at a time and waits for the reply. The editor can also send a `deliver` request to a registered adapter, at any time, with a prompt for the agent. The adapter replies to each `deliver` request. While the editor waits for an approval decision, it still sends `deliver` requests and reads their replies.

## Decision 3: `mitos mcp` is a stdio server for each agent session

Each agent session starts its own `mitos mcp` over stdio, which every agent supports. A shared server needs supervision, a network transport and shared state. `mitos mcp` remembers the chosen editor and the identity of one agent session. It forwards opaque buffer handles for generation checks at the editor. If no editor runs, `mitos mcp` still starts. Agents mark a server that fails at startup as broken. Several agents thus run side by side without shared state.

The adapter answers MCP initialization with protocol revision `2025-06-18`. If a server negotiates `2026-07-28`, Codex shares one server process across threads. Claude Code does not register such a server as a channel. The older revision keeps one adapter for each session in both agents.

The agent harness supplies the session identity, so the model does not register the session:

- Claude Code sets `CLAUDE_CODE_SESSION_ID` in the environment of each stdio MCP server. At session start, the adapter registers this ID with harness `claude`.
- Codex identifies itself as `codex-mcp-client` in MCP initialization and adds `_meta.threadId` to every tool call. The adapter registers this ID with harness `codex` at the first tool call. Codex starts one adapter for each thread, and `/new` or `/clear` starts a new thread with a new adapter.
- Mitos supports no other agents yet. An adapter that another client starts has no identity. Its reads work after approval, but its session never appears as connected.

When the adapter has an identity, it keeps one socket connection open. If the editor closes the connection or restarts, the adapter connects again at once. If that attempt fails, it tries again after 1, 2 and 4 seconds, and then every 30 seconds at most. On each new connection, the adapter sends its registration again. If the editor rejects a registration, the adapter forgets the identity and stops reconnecting. An adapter without an identity connects on its first editor request.

A registration makes a session reachable but grants no access to editor state. The editor records the opaque ID in memory and lists the session as connected until the connection closes. One connection holds one identity. The editor refuses an identity that another open connection holds. A repeated identity changes nothing. Decision 8 describes approval.

The approval prompt shows the harness and session ID that the connection registered, or identifies an unregistered connection. The editor accepts these values as the adapter reports them. Press Esc to dismiss an approval prompt and run `:agent-approve` to reopen it. A dismissed request remains available while the adapter connection is open. Choose No to deny the request.

Use `:agent-select` to see agent sessions in a compact picker. By default, it lists only sessions whose directory is the editor's working directory or inside it, and the current destination. Run `:agent-select --all` to list sessions in every directory. The Flags column marks a session with a live MCP connection with `+` and the current destination with `*`, as the buffer picker marks modified and current buffers. The other columns are Harness, Directory and Label. Labels come from Codex thread names and Claude Code session names. The session ID and harness identify the destination for `:agent-send`. Editor reads work without registration.

Claude Code keeps its adapter across `/clear` and `/resume`, but the session ID changes. The adapter therefore also registers its parent process ID, which is the Claude Code process. Each time discovery runs, Mitos compares that process ID with the `pid` field from `claude agents --json`. If the session IDs differ, Mitos replaces the registered ID with the discovered one and keeps the connection open. An explicit choice in `:agent-select` follows the corrected session. Discovery runs when you open `:agent-select` or `:agent-send`, so until then the picker and the approval prompt show the old ID.

The picker also discovers live threads from the local Codex App Server daemon, including threads with no turns. Threads matching the editor's working directory appear first. A discovered thread can be selected before it has an MCP connection. Plain prompts can be sent to a selected thread immediately. Reading a shared selection requires an approved MCP connection.

The picker also lists running interactive Claude Code sessions from `claude agents --json`. If your Claude Code configuration turns off the agent view, the list still works. Mitos passes `--settings '{"disableAgentView":false}'` for this query only. The picker does not show background sessions. Claude Code names most sessions automatically, so a session name ranks like a Codex prompt preview. Mitos delivers a prompt to a Claude Code session through its MCP connection. Thus a discovered Claude Code session becomes the default destination only after it has a live MCP connection. You can still select one explicitly. The `+` marker shows each session with a live MCP connection, for Codex and for Claude Code.

## Decision 4: The editor choice is explicit or unique

`ms mcp --workspace <path>` and `ms ctl context --workspace <path>` resolve a directory to its workspace root and connect directly to that workspace's socket. Relative paths resolve from the client process's working directory. Use `--instance <id>` to select a socket by ID. The flags are mutually exclusive and either overrides `MITOS_INSTANCE`. Without a selector, both commands resolve their startup directory to a workspace. The MCP adapter keeps that workspace for its lifetime and connects as Decision 3 describes.

A shared, trusted Codex project can commit this entry in `.codex/config.toml`. Start Codex from the checkout and put an agent-enabled `ms` on its PATH.

```toml
[mcp_servers.mitos]
command = "ms"
args = ["mcp"]
```

When Mitos starts an agent itself, it sets `MITOS_INSTANCE` only if it owns the socket. A hosted agent in a secondary editor uses the in-process ACP API for that editor. The hosted agent receives the MCP adapter only when its editor owns the socket.

## Decision 5: `@` resource references first, not `/ide`

Agents pull editor state through MCP. The one push is a prompt for a Claude Code channel, which the section "Send a prompt to an agent" describes. Agents can call the read-only tools `focus`, `buffers`, `read_buffer`, and `diagnostics` when a task depends on live editor state. The `mitos://editor/context` resource shares the `focus` query and can be referenced with `@` in clients that support resource mentions. Server instructions tell agents when to call the tools and to notify the user if Mitos is waiting for approval.

A `UserPromptSubmit` hook that runs `mitos ctl context` is a later, optional addition. It sends context on every prompt, costs tokens, and you do not choose the content.

Mitos does not implement `/ide`, the private protocol of Claude Code. It has no public specification, works with one agent only, and needs a diff view that Mitos does not have.

## Decision 6: An ACP client comes second

With ACP (Agent Client Protocol), Mitos starts an agent and hosts it. Mitos serves file reads from buffers, applies writes as undoable edits, attaches the selection to prompts and asks you for permissions. If the editor owns the workspace socket, it gives the agent `mitos mcp --instance <id>`. ACP comes second because it needs a chat interface in the editor. It also cannot attach to an agent that already runs in a terminal.

## Decision 7: The agent crates follow the upstream plugin system

Upstream has no published plugin plan, so this plan assumes no plugin design. Until plugins exist, the agent crates use `Editor` and `view` through a thin layer. When upstream ships plugins, the agent crates move onto the plugin API as a built-in plugin. That move also removes most merge conflicts.

To prepare, registry entries have schemas that exist at runtime, and handlers can wait without blocking the editor thread. Only tools that their authors mark as exposed reach agents.

## Decision 8: Approve agent sessions at the editor socket

Socket access is opt-in through user or trusted workspace configuration. Every request that reads or writes editor state needs an approved connection. Today these requests are the tools `focus`, `buffers`, `read_buffer` and `diagnostics`, and reads of `mitos://editor/context` and `mitos://selection/<id>`. Registration needs no approval. Prompt delivery to a Claude Code channel needs no approval either, because it reads no editor state. The first request on a connection that reads editor state opens the approval prompt. The first version grants read access. Later, write access requires a separate grant under the same rules.

Approval belongs to one socket connection. It lasts as long as that connection, in both harnesses. Claude Code keeps its adapter across `/clear` and `/resume`, so approval survives them. Codex starts a new adapter for each thread, so `/new`, `/clear` and a switch to another thread ask again. These events end approval, and the next request asks again:

- The connection closes. The adapter process exits, Mitos exits, or the workspace root changes. A trust decision or `:config-reload` refreshes the listener. You turn off the integration.
- The adapter drops the connection because a request timed out or the editor sent an invalid reply.
- The adapter registers a different session ID or harness on the same connection. Neither harness does this today. When discovery corrects a session ID, approval does not change.
- You choose No. The editor then closes the connection.

The automatic reconnect after a Mitos restart is a new connection, so it needs fresh approval. Mitos has no command that revokes approval on an open connection. Workspace trust governs repository-controlled configuration and execution. It applies when repository-local settings can influence how Mitos launches a hosted agent. Socket access uses its own approval regardless of workspace trust.

On Linux, Mitos puts the Unix socket in an editor-user-owned directory with mode `0700` and restricts the socket to mode `0600`. Linux enforces these permissions at connection time. Processes running as the same user can still reach the socket unless the sandbox blocks access. The Unix socket uses filesystem permissions and editor session approval without a token. A TCP transport would require a token because filesystem permissions do not control TCP connections.

For a sandboxed agent, a trusted host launches `mitos mcp` outside the sandbox and gives the agent the MCP stdio channel. The sandbox must deny direct access to the socket path, prevent the agent from launching an unsandboxed helper, and keep the connected socket descriptor out of the agent process. The helper connects to the editor, which enforces the session's approved permissions. The sandbox is what makes the helper the only route to the socket for that agent.

Mitos marks returned content as data because files can contain instructions that target the agent. Limits on message size, connections and request time keep a slow client from stalling the editor.

## Decision 9: Writes carry the version that they read

The first version is read-only. Agents write files on disk, and editor queries return the current in-memory buffer. Auto-reload may be disabled, may still be pending, or may leave a buffer with unsaved changes open for the user to reconcile. Use a disk read to verify a disk write. If the next step depends on the editor reflecting that write, ask the user to reload or reconcile the buffer. The first version leaves reload decisions to the editor and the user.

Later, each write carries the document version that the agent read, and the editor rejects a write to a changed buffer. This rule covers two agents, or you and an agent, on one buffer. Each write is a normal undoable edit, and the agent crate records which agent made it.

## Implementation guidance: stay apart from upstream code

This fork merges upstream often, and each changed upstream line is a possible conflict. New files do not conflict.

1. Put all agent code in new crates, behind one cargo feature. A build without the feature matches upstream.
2. Call `Editor` and `view` only from the thin layer of Decision 7. When upstream ships plugins, only this layer changes.
3. Do not change existing types, signatures, handlers, keymaps or commands. Register hooks from the new crates.
4. Keep agent configuration in its own file, because the shared configuration types reject unknown fields.
5. Follow upstream plugin work, and do not build a second extension mechanism in this fork.
6. Keep each required upstream change, such as startup and subcommand dispatch, to one short block. Offer missing general interfaces upstream.

## Order of work

1. The editor API, the socket, `mitos ctl` and `mitos mcp`.
2. MCP resources for `@` references.
3. Write tools with the version rule, and a `propose` tool with a review view.
4. The ACP client, with a minimal chat interface.
5. The optional prompt hook.
6. After upstream ships plugins, the move onto the plugin API.

## Send a prompt to an agent

Build with the `agents` feature and set `enabled = true` in your user-level `agents.toml` or in `.mitos/agents.toml` at the root of a trusted workspace. The workspace setting overrides the user setting. The default is disabled. Codex and Claude Code need no other configuration, and Mitos rejects any other key.

```toml
enabled = true
```

Mitos connects to the shared [Codex App Server](https://developers.openai.com/codex/app-server/) over its local Unix socket. It discovers loaded threads that accept direct input and uses the experimental `thread/queue/add` method to queue the prompt on the chosen thread. The server must support this method. Mitos checks the acknowledgement before reporting success.

Mitos delivers a prompt to Claude Code through a channel (an MCP server that pushes messages into a running session). Claude Code channels are a research preview. The adapter declares the `claude/channel` capability only to Claude Code. To receive prompts, start Claude Code with this flag:

```sh
claude --dangerously-load-development-channels server:mitos
```

The name after `server:` must match the name of the Mitos server in your Claude Code MCP configuration. Without the flag, Claude Code does not register the channel. The adapter cannot detect this, so Mitos still reports success. On Team and Enterprise plans, an administrator must also set `channelsEnabled`. Claude Code ignores channels in `-p` mode.

When you send, the editor passes the prompt to the open adapter connection of the target session. The adapter writes a `notifications/claude/channel` message to Claude Code and acknowledges the prompt. Claude Code shows the prompt as a `<channel>` event, and the server instructions tell Claude to treat it as a message from you. Mitos reports success after the acknowledgement. If the session has no connection, or the adapter does not acknowledge the prompt within 10 seconds, `:agent-send` reports an error and keeps the draft.

Mitos sends the prompt to whichever connection registered the session ID. The editor accepts the ID as the adapter reports it, so another local process can claim an ID that no open connection holds. That process then receives the prompt and any selection URI in it. It cannot read the selection without your approval.

Run `:agent-send` to open the composer. An explicit choice in `:agent-select` takes priority. Otherwise, Mitos prefers sessions in the editor's exact working directory and then sessions with a Codex thread name. A prompt preview can appear in the picker without counting as a label. Mitos uses the first session in this order unless it and another labeled session share a directory. In that case, choose one with `:agent-select`. Its `*` marker follows the same rules. Use Enter for a new line, Ctrl+Enter to send, and Esc to cancel.

The composer captures a local snapshot of the current selection, including unsaved changes, when it opens. Type `@` to open the resource completion menu. It uses the same `[keys.menu]` bindings as editor completion, with Enter to accept and Esc to dismiss by default. You can also type the full mention.

Sending plain text requires no MCP approval. Sending `@selection` queues a reference. The editor asks for approval when the agent first tries to read it on an unapproved connection. Mitos expands each mention in place to `@mitos://selection/<id>`, where `<id>` is a random UUID. The URI is the access key for the snapshot. Any approved connection that presents the URI can read the snapshot, with or without a registration. Thus a Codex thread can read a selection as its first Mitos request, before it has an identity. The snapshot survives edits and reconnection for the life of the workspace listener. If delivery fails, Mitos removes the resource and keeps the draft.

## Future work: Send through ACP

Mitos could send the prompt and selection as an ACP user turn to a session exposed on its ACP connection. A compatible agent or external adapter handles agent-specific behavior, and Mitos can show structured session updates and permission requests. Loading a saved conversation, when supported, is separate from joining a live session in an independently launched terminal.

## Open questions

1. Can `claude-agent-acp` load a session from the Claude Code terminal interface?
2. Which small interfaces can go upstream?
3. Which transport and which lock does Windows use?
4. Which agents support MCP resources and notifications that the tool list changed?

## References

- Greed agents documentation: https://github.com/johnae/greed/blob/main/runtime/docs/agents.md
- Agent Client Protocol: https://agentclientprotocol.com
- Zed Inline Assistant: https://zed.dev/docs/ai/inline-assistant
