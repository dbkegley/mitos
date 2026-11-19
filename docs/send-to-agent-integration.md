# Send a selection and prompt to an agent

I’d borrow **Zed’s selection-as-context workflow** and use `:agent-select` to choose where the prompt goes. Zed lets you add a selection to a thread and write around it in a small composer. Mitos can offer the same interaction for a shell-launched agent. [Zed selection as context](https://zed.dev/docs/ai/agent-panel#selection-as-context)

## In Mitos

1. Select text and invoke a bindable `agent-send` command.
2. Open a small multiline composer showing the target agent and the attached file and line range. Capture the selected text when the composer opens, including unsaved edits.
3. On submit, save that snapshot as an MCP resource such as `mitos://selection/<id>`, readable by the chosen session. Send the prompt with the reference. Mitos leaves the surrounding text unchanged.
4. Show **Queued for Codex** or the equivalent delivery status. If sending fails, keep the draft open.

The snapshot matters because the agent may read it after you’ve moved the cursor or edited the buffer. Mitos’s current `mitos://editor/context` resource reads live state, so I’d add a selection resource alongside it. [Current Mitos resource](../crates/agent/src/client.rs#L297)

## Delivery per harness

| Harness | Initial delivery mechanism |
|---|---|
| **Codex** | Mitos queues the message on the chosen thread through the local App Server using `thread/queue/add`. |
| **Claude Code** | Try a Claude Code Channel. Channels push events into an already-running session via MCP. They’re in research preview, and channel delivery arrives as an event, which may behave differently from a typed prompt. [Claude Code Channels](https://code.claude.com/docs/en/channels) |

See [agent configuration and delivery](agent-integration.md#send-a-prompt-to-an-agent) for the current setup, destination selection rules and MCP approval requirements.
