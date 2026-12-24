# Running Ronin from scripts and CI

`ronin -p "…"` runs one task without the interactive interface and exits.

```sh
ronin -p "Fix the failing test" --allowed-tools "read_file,edit_file,bash" --max-rounds 20
git diff | ronin -p "Review this change" --permission-mode plan --output-format json
```

Piped input is added to the prompt.

## Flags

| Flag | Effect |
|---|---|
| `--output-format text\|json\|stream-json` | Answer text (default), one JSON object at the end, or one JSON event per line |
| `--allowed-tools a,b,prefix*` | Only these tools exist for the run, and they are approved in advance |
| `--permission-mode manual\|accept-edits\|plan\|auto` | Overrides the configured mode for this run |
| `--max-rounds N` | Stops after N model rounds |
| `--max-credits N` | Budget for the run, in Ronin credits. For custom endpoints the unit is USD, as reported by the endpoint or computed from configured prices |
| `--effort LEVEL` | Reasoning effort, for models that support it |
| `--image PATH` | Attaches a PNG, JPEG, GIF or WebP file up to 10 MB. Repeatable |

Ronin never prompts when the output format is `json` or `stream-json`, or when stdin or stderr is not a terminal. A tool call that needs approval is then denied, unless `--allowed-tools`, the permission mode or a stored grant allows it. `denied_tools` and `denied_commands` always win, and Plan mode stays read-only. To allow only some shell commands, set `allowed_commands` in the configuration; `--allowed-tools` takes tool names only.

The `codex/`, `claude/` and `opencode/` models run their own tools, so Ronin refuses `--allowed-tools` with them instead of ignoring it.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Completed |
| 1 | Error |
| 2 | Invalid flags or input |
| 3 | Round limit reached |
| 4 | Budget exhausted, including a custom endpoint that reports [no credits or a daily spending limit](extensions.md) |
| 5 | Stopped at the context limit |
| 6 | Not signed in, or no usable model |
| 7 | Completed, but at least one tool call was denied |
| 130 | Cancelled by Ctrl+C or SIGTERM |

## `stream-json` events

Every line on stdout is one JSON object with `version` (currently `1`) and `type`, plus `session_id` once a session exists. Diagnostics go to stderr. The last line is always a `result` event, including when the run fails before it starts. The exceptions are a killed process and a second Ctrl+C, which quits at once.

New event types and fields can be added without a version change, so ignore those you do not know. Removing or changing one raises `version`.

| `type` | Fields |
|---|---|
| `session_started` | `model`, `cwd`, `permission_mode`, `tools` |
| `text_delta`, `reasoning_delta` | `text` |
| `tool_requested` | `call_id`, `name`, `input` |
| `tool_denied` | `call_id`, `name`, `reason` |
| `tool_started` | `call_id`, `name` |
| `tool_finished` | `call_id`, `name`, `is_error`, `output`, `duration_ms`, `changed_files` |
| `plan` | `entries`, each with `content`, `status` and optional `priority` |
| `usage` | `input_tokens`, `output_tokens`, `context_percent`, `cost_credits` (total so far) |
| `compaction_started` | `model` |
| `compaction_finished` | `model`, `succeeded`, `cost_credits` |
| `subagent` | `agent`, `run_id`, `parent_call_id`, `event` (one of the events above) |
| `warning`, `error` | `code`, `message` |
| `result` | `stop_reason`, `text`, `rounds`, `cost_credits`, `usage`, `changed_files`, `commands`, `denied_tools`, `exit_code` |

A requested call ends with `tool_denied` or `tool_finished`. A call that never ran because its arguments were invalid gets `tool_finished` with `is_error: true` and no `tool_started`.
