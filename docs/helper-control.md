# OwO Helper via Control

In Mux press ⌘K twice, type a question and press Return. The Helper shows the result when the host finishes. Submit `/clear` to clear the transcript and cancel a pending turn.

The local Buddy keeps its own `buddy.ask` route. External CLI turns use `owo ptyd helper` or MCP `owo_ptyd_helper`. The PTY host chooses the executable from its own PATH. Use `auto` for the first available agent in agy, claude, codex order, or specify one of those agents.

Pass each JSON object via CLI `--json` or as MCP arguments. Supply an existing absolute working directory. Use the numeric ID returned by start in subsequent requests.

```json
{"op":"start","turn":{"agent":"auto","prompt":"Summarize the workspace","cwd":"/tmp","timeout_ms":90000}}
{"op":"result","id":1}
{"op":"cancel","id":1}
```

The turn accepts an optional `workspace_summary`. The default timeout is 90 seconds, and the supported range is 1–300 seconds. Poll result until `done` is true, then read `reply` or `error`. A cancel request signals the running job. An already completed result remains unchanged. The service retains up to 16 recent turns in memory and permits four concurrent helpers. IDs refer to the current daemon lifetime only. Do not automatically repeat a start on a lost response because the process may already have started.
