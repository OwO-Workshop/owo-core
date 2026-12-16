# OwO Mux

## Switch sessions

| Mux | CLI | MCP |
| --- | --- | --- |
| Click the tile for session `local-1` | `owo mux session_select --json '{"session_id":"local-1"}'` | `owo_mux_session_select` with `{"session_id":"local-1"}` |
| ⌘↓ or Down in the rail | `owo mux session_next` | `owo_mux_session_next` |
| ⌘↑ or Up in the rail | `owo mux session_prev` | `owo_mux_session_prev` |

Navigation goes through OwO Control. Tab and Shift-Tab use the same actions when Mux handles them as navigation. A disconnected window keeps its selection. A held shortcut cannot cycle repeatedly. Do not automatically retry a relative switch after a timeout.

Use `owo mux status` or `owo_mux_status` for the selected tile (`active_session_id`), its mapped PTY (`pty_session_id`, when known) and attachment (`pty_attached`). The process counts explicit switches that changed selection in `selection_revision` and records the most recent action in `last_selection_action`. Workspace restoration, session creation and fallback when a session closes are separate lifecycle events. Refreshing saved preferences leaves a valid selection in place.

Replay in isolation with `cargo test --locked -p owo-mux --test session_switch --test control_parity -- --show-output`.

## Terminal links

Every agent profile uses the same terminal gesture. Hover over a web address, an OSC 8 label, or a local path to preview its underline highlight, then Command-click to open it (including when the terminal program captures the mouse). Plain dragging selects text without opening links. Changing sessions, losing focus, or replacing the target before release cancels the open. The same rules apply to sessions opened with [⌘N or a saved tile](session-presets.md).

The native window sends a one-shot request through OwO Control. The owner reads the active viewport at the specified zero-based row and column, including scrollback. Pass the optional session ID and expected link text to reject stale requests.

| Surface | Activate the link at row zero, column two |
| --- | --- |
| Mux | Command-click the third cell on the first visible line |
| CLI | `owo mux open_link --json '{"row":0,"column":2}'` |
| MCP | `owo_mux_open_link` with `{"row":0,"column":2}` |

HTTP and HTTPS links open in the default browser. Local paths open in the system handler. Quote paths with spaces or escape spaces with a backslash. Relative paths use the terminal’s local OSC 7 working directory when reported, otherwise the session directory. Line and column suffixes like `src/lib.rs:23:7` identify the file. The handler receives the file path alone.

File activation requires a local session. Missing files, remote authorities, executable files and app bundles are unavailable. The terminal never passes displayed text to a shell. A reported timeout does not trigger a retry. An interactive window and a connected OwO Control hub are required.

Replay with `cargo test --locked -p owo-mux --test control_parity -- --nocapture`. The test records native open attempts with a substitute handler and compares all three surfaces through an isolated hub.

## Caffeine

Open Settings with ⌘, and search for **Caffeine**. Click the selector or focus the card and press Return to cycle through Always, AC only, Battery only and Off. The card reports whether Mux currently holds an idle sleep assertion. Always is the default, including on battery. Keeping a Mac awake can significantly reduce battery life.

With the Mux window process running, read the effective state or change the saved preference through OwO Control.

| Operation | CLI | MCP |
| --- | --- | --- |
| Read | `owo mux status` | `owo_mux_status` |
| Save | `owo mux caffeine --json '{"mode":"AC only"}'` | `owo_mux_caffeine` with `{"mode":"AC only"}` |

The response includes `caffeine.mode`, `active`, `window` and `error`. A failed assertion is retried. A failed save leaves the previous mode in force. Control stores the preference as `mux.caffeine` and restores it on connected launch. An offline launch without a saved setting from Control falls back to Always. Reopen Mux with Control running to recover the persisted mode.

Hiding or minimizing Mux and closing terminal sessions leave the policy in force. Quitting releases the assertion. Headless capture never takes one. The display can still sleep and the screen can lock. Manual sleep, lid closure and macOS power overrides still apply.

### Verify

Run `cargo test --locked -p owo-mux --test control_parity -- --nocapture` for isolated click, keyboard, CLI and MCP replays with a fake power source. On macOS use `pmset -g assertions` to check for one `OwO Mux Caffeine` entry for the window process under Always, the same entry while hidden, and no entry after Off or quit. Restore the desired preference after the check.

## Terminal selection, search, scroll and paste

Drag across text and press ⌘C. Double-click selects a word, triple-click selects a logical line across soft wraps, Shift-click extends the current selection, Option-drag selects a rectangular column block, and dragging past the top or bottom viewport edge auto-scrolls scrollback. ⌘A selects all retained terminal text. Hold Shift while dragging or scrolling when a coding agent captures the mouse. Shift-drag also selects links without opening them. Ctrl-C still sends an interrupt. Copy joins soft-wrapped rows and preserves explicit line breaks; rectangular block copy preserves column slices per row.

Trackpad scrolling accumulates sub-line vertical and horizontal deltas smoothly without rounding jitter, translates wheel gestures to Up/Down/Left/Right keys in alternate-screen `?1007h` mode, and emits proportional wheel bursts in mouse reporting mode. Press ⌘F to search terminal scrollback and the active viewport (`⌘G` / `⇧⌘G` or `Enter` / `Shift-Enter` cycle matches; `Esc` closes). Press ⌘⌥K (or choose **Clear Terminal Scrollback** in the Command Palette) to clear primary scrollback.

⌘V pastes once into the focused editor or terminal. In bracketed paste mode (`?2004h`), the terminal receives a single framed paste (`\x1b[200~...\x1b[201~`); otherwise Mux writes the pasted bytes directly to the attached PTY, matching native macOS terminals. Switching session or focus during a native clipboard read cancels that paste.

Use the current `pty_session_id` from `owo mux status` in place of `local-1`. The Control actions use the current terminal selection and explicit text. They never read or change the macOS clipboard. `mux.inject` accepts Shift/Option key, multi-click, scroll, and pointer events to select text or navigate remotely.

| Gesture | CLI | MCP with the same JSON |
| --- | --- | --- |
| ⌘C (drag / double / triple / Shift-click / Option-block / ⌘A) | `owo mux selection --json '{"session":"local-1"}'` | `owo_mux_selection` |
| ⌘V | `owo mux paste --json '{"session":"local-1","text":"hello"}'` | `owo_mux_paste` |

Replay all nine profiles with `cargo test --locked -p owo-mux --test terminal_clipboard` and the isolated Control and PTY paths with `cargo test --locked -p owo-mux --test control_parity -- --nocapture`.

## Terminal typography and zoom

The terminal viewport shapes contiguous runs through CoreText (`CTLine` / `CTRun`), enabling programming ligatures (`->`, `=>`, `!=`, `!==`, `===`, `|>`, `<=`) in bundled `0xProto` and configured monospace fonts while splitting ligatures cleanly whenever the live cursor sits inside them. Cell advances snap to physical pixels so columns never jitter on Retina displays, italic overhangs stay unclipped at run edges, monochrome text uses luminance-aware gamma-1.8 blending identically on Metal GPU and CPU raster, blinking cursors honor `DEC ?12h/l` without spinning at idle, and selected text enforces WCAG AA foreground contrast.

Press `⌘+` or `⌘=` to zoom in, `⌘-` to zoom out, and `⌘0` to reset to `13pt`, or edit **Terminal Font Family** (`mux.font_family`) and **Terminal Font Size** (`mux.font_size`, `8–36 pt`) in Settings (`⌘,`). Zoom and font changes immediately recompute `(cols, rows)` and send `ptyd.session_resize` with updated `(xpixel, ypixel)`. Missing font families fall back cleanly to bundled `0xProto`. UI chrome stays locked on `0xProto` to preserve Variant `#16` layout invariants.

| Operation | Mux | CLI | MCP |
| --- | --- | --- | --- |
| Zoom font size | `⌘+` / `⌘=` / `⌘-` / `⌘0` or Settings `mux.font_size` | `owo config set mux.font_size=15` | `owo_config_set` with `{"entries":[{"key":"mux.font_size","value":15}]}` |
| Change font family | Settings `mux.font_family` | `owo config set mux.font_family=Menlo` | `owo_config_set` with `{"entries":[{"key":"mux.font_family","value":"Menlo"}]}` |
| Read active metrics | Settings (`⌘,`) | `owo mux status` | `owo_mux_status` |

Replay typography, ligature, gamma-blending, cursor blink, and isolated Control parity tests with `cargo test --locked -p owo-mux --test terminal_glyph_atlas --test metal_renderer --test typography_zoom_parity -- --nocapture`.

## Option-as-Alt and macOS keyboard host

Open Settings with ⌘, and search for **Left Option as Alt/Meta** (`mux.left_option_as_alt`) or **Right Option as Alt/Meta** (`mux.right_option_as_alt`). Both default to `false` so non-US composed characters (`@{}[]\|~`) and dead keys work out of the box. Enable either key independently to send Escape/Alt sequences for that physical Option key while preserving composed input on the other.

| Operation | CLI | MCP |
| --- | --- | --- |
| Read | `owo config get` | `owo_config_get` |
| Save | `owo config set mux.left_option_as_alt=true` | `owo_config_set` with `{"entries":[{"key":"mux.left_option_as_alt","value":true}]}` |

Live windows wake on incoming PTY `socketpair` bytes via `kqueue` (`EVFILT_READ` + `EV_DISPATCH`), pace active frames via demand-driven `CVDisplayLink` (parked at `0 fps` when occluded and `0.0%` idle CPU when idle), forward `NSEvent.isARepeat` as Kitty `:2` repeats while disabling macOS `PressAndHold` accent hijack in focused terminals, render inline IME preedit at the live cursor cell, and switch `NSCursor` between I-beam, pointing hand over links, and arrow over chrome.

Replay in isolation with `cargo test --locked -p owo-mux --test appkit_host_parity -- --nocapture`.
