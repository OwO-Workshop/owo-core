# OwO Mux terminal links

Every agent profile uses the same terminal gesture. Click a web address, an OSC 8 label or a local path. Hold Command while clicking when the terminal program captures the mouse. Dragging selects text. Changing sessions, losing focus or replacing the target before release cancels the open.

The native window sends a one-shot request through OwO Control. The owner reads the active viewport at the specified zero-based row and column, including scrollback. Pass the optional session ID and expected link text to reject stale requests.

| Surface | Activate the link at row zero, column two |
| --- | --- |
| Mux | Click the third cell on the first visible line |
| CLI | `owo mux open_link --json '{"row":0,"column":2}'` |
| MCP | `owo_mux_open_link` with `{"row":0,"column":2}` |

HTTP and HTTPS links open in the default browser. Local paths open in the system handler. Quote paths with spaces or escape spaces with a backslash. Relative paths use the terminal’s local OSC 7 working directory when reported, otherwise the session directory. Line and column suffixes like `src/lib.rs:23:7` identify the file. The handler receives the file path alone.

File activation requires a local session. Missing files, remote authorities, executable files and app bundles are unavailable. The terminal never passes displayed text to a shell. A reported timeout does not trigger a retry. An interactive window and a connected OwO Control hub are required.

Replay with `cargo test --locked -p owo-mux --test control_parity -- --nocapture`. The test records native open attempts with a substitute handler and compares all three surfaces through an isolated hub.
