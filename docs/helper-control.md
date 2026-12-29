# OwO Helper via Control

In Mux press ⌘K twice, type a question and press Return. The Helper shows the result when the host finishes. Submit `/clear` to clear the transcript and cancel a pending turn. Use `/brain <auto|buddy|agy|claude|codex|pi|off>` or click the `BRAIN:` pill in the Master OwO Helper header to switch brains; UI changes persist via `config.set("helper.agent", ...)`.

The local Buddy keeps its own `buddy.ask` route. External CLI turns use `owo ptyd helper` or MCP `owo_ptyd_helper`. The PTY host chooses the executable from its own PATH. Use `auto` for the first available agent in `agy`, `claude`, `codex`, `pi` order, or specify one of those agents explicitly.

Pass each JSON object via CLI `--json` or as MCP arguments. Supply an existing absolute working directory. Use the numeric ID returned by start in subsequent requests.

```json
{"op":"start","turn":{"agent":"auto","prompt":"Summarize the workspace","cwd":"/tmp","timeout_ms":90000}}
{"op":"start","turn":{"agent":"pi","prompt":"Summarize the workspace","cwd":"/tmp","timeout_ms":90000}}
{"op":"result","id":1}
{"op":"approve","id":1,"approval_id":"apr_0123456789abcdef0123456789abcdef","decision":"allow"}
{"op":"cancel","id":1}
```

The turn accepts an optional `workspace_summary`. The default timeout is 90 seconds, and the supported range is 1–300 seconds. Poll result until `done` is true, then read `reply` or `error` (or `pending_approval` while awaiting Pillar 5 approval). A cancel request signals the running job and fails closed on any pending approval. An already completed result remains unchanged. The service retains up to 16 recent turns in memory and permits four concurrent helpers. IDs refer to the current daemon lifetime only. Do not automatically repeat a start on a lost response because the process may already have started.

## `pi --mode rpc` Backend

When `agent` resolves to `pi`, `owo-ptyd` runs a per-turn `pi --mode rpc --no-session` subprocess in `cwd` inside its own process group (`process_group(0)`):

- **Framing:** Commands written to stdin (`prompt`, `abort`, `get_session_stats`, `extension_ui_response`) are terminated strictly by raw `0x0A` (LF, never CRLF). Stdout is framed strictly on raw `0x0A` bytes with a `1 MiB` per-frame and cumulative reply cap (lifting the 64 KiB plain-text truncation limit; responses transported over `owod.sock` remain bounded by `owo-ctl`'s `256 KiB` wire frame ceiling). Stderr is drained into a bounded `8 KiB` tail for error diagnostics.
- **Pillar 5 Micro-Approval Bridge (`extension_ui_request` <-> `op: "approve"`):**
  - When `pi` emits an interactive `extension_ui_request` (`confirm`, `select`, `input`, or `editor`), `owo-ptyd` mints a single-use CSPRNG `apr_<32 lowercase hex>`, strips ANSI escapes and Unicode bidi controls from untrusted display fields, publishes read-only `ptyd.helper.approvals` to `StateTable`, emits `ptyd.helper.approval_required`, and exposes `pending_approval` on `op: "result"`.
  - OwO Mux renders an inline Micro-Approval Card inside the Master OwO Helper modal (`Allow`/`Deny`/options/input, `Enter`/`Esc`) backed strictly by `ptyd.helper { op: "approve" }`.
  - `op: "approve"` (`{ "op": "approve", "id": <u64>, "approval_id": "apr_...", "decision": "allow"|"deny"|"value", "value"?: "..." }`) performs an atomic `Pending -> Resolved` transition writing strictly one `extension_ui_response` LF line (`{"confirmed":true|false}` for `confirm`, `{"value":...}` or `{"cancelled":true}` for `select`/`input`/`editor`). Replaying a resolved or expired `approval_id` returns `CONFLICT` with zero stdin writes.
  - Timeout or turn cancellation writes `{"type":"extension_ui_response","id":"...","cancelled":true}` fail-closed.
  - **Self-approval prevention:** `owod` stamps kernel-verified caller metadata (`caller_pid`, `caller_role`, `caller_service_id` from `LOCAL_PEERPID`/`SO_PEERCRED`) on forwarded `service.call` frames for peers negotiating the `caller_identity` `hello` feature (with `forward_caller_pid` retained as a legacy fallback for un-upgraded peers); `owo-ptyd` rejects `op: "approve"` from any caller inside the helper turn's process group (or descendant tree) with `PTY_ANCESTRY_DENIED`.
- **Usage telemetry:** After `agent_settled`, `owo-ptyd` issues `{"type":"get_session_stats"}` (bounded 500 ms read) and, when available, attaches an optional `usage` object to `op: "result"`:

```json
{"id":1,"agent":"pi","done":true,"reply":"...","usage":{"tokens":20,"cost":0.004,"context_pct":2.0}}
```

- **Cancel and timeout:** `owo-ptyd` fails closed on any pending approval, sends `{"type":"abort"}` over stdin, waits up to 500 ms for `agent_settled`, and escalates to `kill(-pid, SIGKILL)` so no child processes or file descriptors leak.
