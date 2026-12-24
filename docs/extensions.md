# Custom endpoints, MCP servers, hooks, skills and agents

User settings live in `~/.ronin/config.toml`. Project settings live in `ronin.toml` at the project root.

## Custom endpoints

Ronin can use any server that implements streaming OpenAI-compatible Chat Completions, without a Ronin account.

```toml
# ~/.ronin/config.toml
[endpoints.local]
base_url = "http://localhost:8000/v1"

[endpoints.work]
base_url = "https://models.example.com/v1"
api_key_env = "WORK_MODELS_KEY"

[[endpoints.work.models]]
id = "coder-large"
context_window = 200000
supports_images = true
reasoning_efforts = ["low", "high"]
input_price_per_million = 1.0    # USD
output_price_per_million = 4.0
```

Select a model with `ronin --model custom/work/coder-large`. Ronin also reads the endpoint's `/models` list; values in the configuration win over it. A model found in neither place still works, with a warning and an assumed context window of 32,768 tokens.

The key comes from the variable named in `api_key_env`, or from the OS credential store after `ronin endpoints login work`. Ronin refuses to load a configuration file that contains a literal key.

For CI, one endpoint can be set with environment variables only: `RONIN_ENDPOINT_URL`, `RONIN_ENDPOINT_API_KEY`, `RONIN_ENDPOINT_MODEL`, `RONIN_ENDPOINT_CONTEXT_WINDOW` and `RONIN_ENDPOINT_IMAGES`. Its models are named `custom/env/MODEL_ID`.

- Only user configuration and the environment can define endpoints. An `[endpoints]` table in a project's `ronin.toml` is ignored with a warning, and a stored key is tied to its URL, so a project cannot send your key to another host.
- Keys are never sent over plain HTTP, except to the local machine, and redirects are not followed.
- Requests are retried only after a failed connection, HTTP 429 or HTTP 503. A 503 with the error code `ai_unavailable`, or one whose body cannot be read, is not retried: the request may already have been charged, so check your usage before trying again.
- A 402 or 403 with the error code `ai_insufficient_credits` or `ai_daily_limit` stops the run as budget exhausted (headless exit code 4). Add credits, raise the daily limit, or wait until it resets at midnight UTC.
- A budget needs a known cost. If the endpoint does not report one, set both prices for the model. With an input price, Ronin estimates the prompt's cost first and stops the run if the rest of the budget can't cover it.

## MCP servers

```sh
ronin mcp add files -- npx -y some-mcp-server ./docs
ronin mcp add search --url https://mcp.example.com/mcp --header 'Authorization=Bearer ${SEARCH_TOKEN}'
ronin mcp list
ronin mcp test files
ronin mcp remove files
```

Add `--project` to `add` or `remove` to use the project's `ronin.toml`. The same settings can be written by hand:

```toml
[mcp_servers.files]
command = "npx"
args = ["-y", "some-mcp-server", "./docs"]
env = { API_TOKEN = "${FILES_TOKEN}" }
startup_timeout_seconds = 20
tool_timeout_seconds = 120
```

Servers can use stdio or streamable HTTP. `${NAME}` reads an environment variable in `args`, `env` and `headers`. Tools appear as `mcp__SERVER__TOOL`, and every call goes through the same permission checks as built-in tools. MCP tools are not available in Plan mode. Headers are never sent over plain HTTP, except to the local machine.

## Trusting a project

MCP servers and hooks run programs, so those defined in a project's `ronin.toml` do nothing until you approve them:

```sh
ronin mcp trust      # shows the definitions and asks
ronin hooks list
ronin hooks trust
```

An approval covers that folder and that exact definition. If the definition changes, Ronin asks again. `ronin mcp untrust` and `ronin hooks untrust` each remove every approval for the folder, for both kinds.

## Hooks

```toml
[[hooks]]
event = "before_tool"
matcher = "bash"            # exact tool name, or a prefix ending in *
command = "./scripts/check-command.sh"
timeout_seconds = 10        # 1 to 300, default 30
```

| Event | When it runs | Can block |
|---|---|---|
| `session_start` | A new session starts; stdout is added to the context | No |
| `prompt_submit` | Before a prompt is sent; stdout is added to the context | Yes |
| `before_tool` | Before a tool call and its permission check | Yes |
| `after_tool` | After a tool call | No |
| `after_edit` | After a tool call that changed files | No |
| `stop` | A turn ends | No |
| `error` | A turn fails | No |

The command receives one JSON object on stdin with `version`, `event`, `session_id`, `cwd` and the details of the event. Where blocking is possible, exit code 2 blocks and stderr is given as the reason. A blocking hook that times out or cannot start also blocks. A hook can refuse a tool call but never approve one.

## Skills

A skill is a folder with a `SKILL.md` file, in `~/.ronin/skills/` or the project's `.ronin/skills/`:

```markdown
---
name: release-notes
description: Write release notes from merged changes.
---
Read the commits since the last tag, then…
```

The model sees only names and descriptions, and loads the instructions when it needs them. Run one yourself with `/release-notes ARGUMENTS`, or list them with `/skills` or `ronin skills list`. A project skill replaces a user skill of the same name.

## Agents and subagents

The model can hand tasks to subagents, one at a time or in parallel. Each works in its own context and returns only its result. Ronin includes a `general` agent. Define others in `~/.ronin/agents/NAME.md` or the project's `.ronin/agents/NAME.md`:

```markdown
---
name: reviewer
description: Reviews a change without editing files.
tools: [read_file, grep, glob]
permission_mode: plan
max_rounds: 10
max_credits: 0.5
---
Look for correctness bugs first…
```

`model` is optional. A subagent never gets more than its parent: tools, permission mode, rounds and budget can only be narrowed. Parallel subagents split the remaining budget equally. Subagents can start their own subagents one level deep, and at most three run at once. List agents with `/agents` or `ronin agents list`.

Hooks, MCP servers, skills and subagents do not apply to the `codex/`, `claude/` and `opencode/` models, which run their own tools. Ronin refuses to run those models while a `before_tool` hook is active, because it could not enforce it.
