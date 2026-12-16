# Session artifacts in OwO Control

Open **Files** in Mux or press ⌘R while Files is visible to request a fresh list. Switching sessions requests that session’s files. The viewer also shows live artifact references received through Control state and events. It no longer polls local directories.

| Intent | CLI | MCP |
| --- | --- | --- |
| List a session’s files | `owo ptyd artifact_list --json '{"session_id":"local-1"}'` | `owo_ptyd_artifact_list` |
| List global history | `owo ptyd artifact_list` | `owo_ptyd_artifact_list` |
| Update a local session’s CWD | `owo ptyd session_set_cwd --json '{"session_id":"local-1","cwd":"/abs/repo"}'` | `owo_ptyd_session_set_cwd` |
| Open a file or preview text | `owo ptyd artifact_open --json '{"path":"/tmp/report.html"}'` | `owo_ptyd_artifact_open` |

Use the same JSON arguments in MCP. Replace the example ID with the PTY session ID, pass an existing local directory for `session_set_cwd`, and pass the absolute path of an existing regular file for `artifact_open`. Mux may be closed. The OwO Control hub and PTY owner must be running.

The owner returns up to 25 most recent files from the selected session’s artifact directories, top-level `$OWO_HOME/artifacts` (regular non-symlink, non-dotfile entries such as `artifact.sh` reports and Proof Artifacts), and its local workspace. Sibling session subdirectories are never traversed, and invalid/traversal session identifiers fail closed. Local Mux sessions also propagate `OSC 7` working-directory updates through `ptyd.session_set_cwd` so workspace artifact discovery follows `cd`. A request without a session ID returns only top-level files from `$OWO_HOME/artifacts`. Live agent references come from the producers’ state and events, separately from filesystem discovery. Remote files still go through `ptyd.artifact_pull` before preview.

HTML, PNG and PDF opens return `opened: true` once the system accepts the request. Markdown, text, JSON and verified extensionless PTY cache files return `opened: false` and a bounded preview. The viewer never launches files on refresh. Check whether the file opened before manually retrying a timed-out call.

Run `cargo test --locked -p owo-mux --test control_parity -- --nocapture` for a replay against an isolated hub and real PTY service. The test replaces the desktop viewer with a counter and exercises a missing file, a viewer timeout and a disconnected owner. An offline service is absent from fresh MCP discovery, while the CLI and Mux can report it as unavailable.
