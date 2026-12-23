# Using Ronin from another app over ACP

`ronin acp` is an [Agent Client Protocol](https://agentclientprotocol.com) server. An editor or app starts it and exchanges newline-delimited JSON-RPC messages over stdin and stdout, using stable protocol version 1. Diagnostics go to stderr.

## Connect

Run the command `ronin` with the argument `acp`, then:

1. Send `initialize` with `protocolVersion: 1`. Declare `auth.terminal` if you can open a terminal for sign-in, and `elicitation.form` if you can show forms. Without forms, the agent cannot ask the user questions.
2. Send `session/new` with an absolute `cwd` and any `mcpServers`. The reply contains the session ID, modes and configuration options.
3. Send `session/prompt`. Keep handling notifications and answering requests until the reply arrives.
4. Send `session/cancel` to stop a turn. Close stdin to stop Ronin and everything it started.

Error `-32000` means there is no usable model source. The user can sign in with `ronin acp --login` in a terminal, configure an [endpoint](extensions.md#custom-endpoints), or sign in to Codex, Claude Code or OpenCode.

## What is supported

| Area | Details |
|---|---|
| Prompts | Text, images (when the model accepts them), embedded resources and resource links. Audio is refused |
| Updates | Answer and reasoning text, tool calls with output, diffs and images, plans, usage, session title, available commands |
| Permissions | `allow_once`, `allow_always` and `reject_once`. `allow_always` is saved like "always allow" in the terminal interface, and is offered only where it can be saved |
| Modes | `default`, `accept-edits`, `plan`, `auto`. A change applies immediately, even during a turn |
| Options | `model`, `mode` and, for models with effort levels, `effort` |
| Sessions | New, load (replays the conversation), resume (does not), list, close and delete (moves to the trash). Several can run at once, in different folders |
| Commands | `/compact`, `/diff`, `/undo`, `/cost`, `/init` and one for each skill |
| MCP servers | stdio and streamable HTTP servers from the client, next to the user's own. SSE is refused |

Sessions are shared with the terminal interface, so `ronin --resume` can continue one after the app closes it. A session can be open in only one place at a time.

## Behaviour to know about

- A project's `ronin.toml` cannot start a session in `auto` mode. The user's own configuration or the client can.
- MCP servers and hooks from a project still need [approval](extensions.md#trusting-a-project) in a terminal.
- Usage reports a cost in USD only for custom endpoints. Hosted usage is in Ronin credits, under `_meta.credits`. When an endpoint does not report tokens, the update is marked `_meta.estimated`.
- Subagent tool calls are ordinary tool calls with `_meta.parentToolCallId`, `_meta.agent` and `_meta.runId`.
- `codex/`, `claude/` and `opencode/` models run their own tools and do not send permission requests through Ronin. What they may do follows the session mode, and changing the mode during a turn cancels that turn.
- An endpoint added to the configuration while Ronin is running needs a restart of `ronin acp`.
