# Saved session tiles

## Mux shortcuts and editor

Press ⌘N once to start a terminal. Mux waits 300 ms for a second press. A second tap before that deadline opens the session picker without starting a terminal. Holding the key down does not count as a second tap. Moving focus to a different window cancels a pending tap.

The default is a local shell. If you starred a preset or chose a default in settings, ⌘N still uses that selection.

In the picker, choose **+ New Preset** to name a command. Select **Edit** on a saved tile or use the arrow keys and ⌘Return. Change the name, command, workspace, or tile icon, then choose **Save Preset**. Cancel discards changes. Clicking the tile itself runs the saved command. The star (or ⌘⇧Return on the selected tile) chooses a default and × deletes the definition.

## OwO Control

OwO Control exposes the PTY host's saved sessions through `owo ptyd preset` and
`owo ptyd session_create`. The corresponding MCP tools are `owo_ptyd_preset` and
`owo_ptyd_session_create`. Use the same JSON objects for each tool's arguments.

```sh
owo ptyd preset --json '{"op":"upsert","preset":{"id":"project-shell","name":"Project shell","command":"/bin/zsh","args":["-l"]}}'
owo ptyd preset --op list
owo ptyd preset --op get --id project-shell
owo ptyd session_create --title "Project shell" --preset-id project-shell --cwd "$PWD"
owo ptyd preset --op remove --id project-shell
```

Upsert replaces the entire definition with the same ID. Changing the name does
not change its ID. Removing a tile leaves running sessions alone. To put a session
in an existing rail group, add `--folder-id`. Supply a unique `--session-id` to
reject duplicate launches with the same ID while that session exists.

The owner stores up to 32 definitions as a JSON array in
`$OWO_HOME/products/ptyd/session-presets.json`, normally
`~/.owo/products/ptyd/session-presets.json`. It imports existing
`mux.session_presets` on first registration when the file is missing.
Use an empty array to clear all entries. Keep the file private (0600).
The owner rereads the file for each operation. After a manual edit, refresh
Mux or reopen it. Invalid contents cause an error and are preserved for repair.

Each entry has an `id`, `name`, and `command`. The optional `args` array
preserves argument boundaries. The optional `icon` field selects an allowlisted
monochrome tile icon (`terminal`, `helper`, `buddy`, `folder`, `files`,
`ticket`, `gear`, `hardware`, `macros`, or `plug`; omitted defaults to
`terminal`). Optional `setup_commands` run as shell code
before the command. Review them before launching. The optional `workspace_mode`
controls where the command runs.

- `"current"` uses the supplied working directory. Mux supplies the active folder.
- `{"fixed_path":"~/Projects"}` requires an existing directory.
- `{"new_folder":{"parent_dir":"~/Projects","prefix":"review"}}` creates a unique
  folder at launch. A custom session title overrides the prefix.

Saving, inspecting and cancelling a picker never create a workspace. The owner
resolves the command and directory for local sessions. Remote launches remain
on the explicit SSH and SSM paths.
