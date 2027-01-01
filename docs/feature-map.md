# OwO Mux

## Switch sessions

| Mux | CLI | MCP |
| --- | --- | --- |
| Click the tile for session `local-1` (or click a linked session inside a Right Panel ticket fold-down) | `owo mux session_select --json '{"session_id":"local-1"}'` | `owo_mux_session_select` with `{"session_id":"local-1"}` |
| ⌘↓ or Down in the rail | `owo mux session_next` | `owo_mux_session_next` |
| ⌘↑ or Up in the rail | `owo mux session_prev` | `owo_mux_session_prev` |

Navigation goes through OwO Control. Tab and Shift-Tab use the same actions when Mux handles them as navigation. A disconnected window keeps its selection. A held shortcut cannot cycle repeatedly. Do not automatically retry a relative switch after a timeout.

## Cross-session tickets and session fold-down

Workspace tickets stay visible in the Right Panel Tickets tab across every surface that does not host a contextual chat (`Shell`, `Agent`, `ExternalApp`, non-git PTY, and empty rail; `Print` and context-providing registered surfaces keep their tab-less Contextual Agent). Tickets are aggregated across all open sessions' repositories (deduplicating GitHub issues across checkouts, subdirectories, and git worktrees by `owner/repo` + `#id`, and local markdown tickets by canonical root + `#id`), while Artifacts remain strictly scoped to the active session.

Each collapsed ticket card renders only its title, a fold-down chevron (plus linked session count when non-empty), and a compact details button (`↗`) for the `520px` Ticket Detail Modal. Click a ticket card (or press `Space`, `Right`, or `Left` while focused in the Right Panel) to expand or collapse its participating sessions in deterministic left-rail order, and click any session row (or press `Enter` on it) to switch directly to that session through `mux.session_select`.

Replay cross-session visibility, fold-down, and isolated Control parity with `cargo test --locked -p owo-mux --test control_parity cross_session_tickets_fold_down_and_session_select_parity -- --nocapture`.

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

## Semantic prompt jumping and command-output selection (OSC 133)

Shells that emit standard OSC 133 (`A`/`B`/`C`/`D`) markers record reflow-safe prompt and command-output boundaries directly inside `libghostty-vt`'s grid, so marks remain accurate across narrow and wide window resizes.

Press `⇧⌘↑` or `⇧⌘↓` to jump the viewport to the previous or next prompt in scrollback without colliding with `⌘↑` / `⌘↓` session-rail switching. Single-click any line of a command's output with `⇧⌘-Click` to select that entire command output block (including when the terminal program captures the mouse, without opening links under the pointer), or press `⇧⌘A` to select the latest command's output block. Press `⌘C` afterward to copy the selected output to the macOS clipboard.

All UI gestures route through OwO Control (`mux.prompt_jump`, `mux.select_output`). Control calls accept an optional `session` guard (rejecting stale focus with `InvalidParams`) and never read or mutate the macOS pasteboard. Oversized command output blocks stay fully selected locally for `⌘C`, while `mux.select_output` caps its RPC `text` field at 192 KiB JSON-encoded bytes (setting `"truncated": true`) so replies stay well below the 256 KiB Control frame limit. Missing OSC 133 prompts, non-output rows, or alternate-screen sessions return `{ "jumped": false, "scroll_offset": ... }` or `{ "selected": false }` without mutating viewport scroll or existing selection.

| Gesture | CLI | MCP with the same JSON |
| --- | --- | --- |
| `⇧⌘↑` | `owo mux prompt_jump --json '{"direction":"prev"}'` | `owo_mux_prompt_jump` |
| `⇧⌘↓` | `owo mux prompt_jump --json '{"direction":"next"}'` | `owo_mux_prompt_jump` |
| `⇧⌘-Click` on row `2` | `owo mux select_output --json '{"row":2}'` | `owo_mux_select_output` |
| `⇧⌘A` (latest output) | `owo mux select_output --json '{}'` | `owo_mux_select_output` |

Read the active viewport scrollback offset via `owo mux status` (`terminal_scroll_offset`) and the selected output text via `owo mux selection --json '{"session":"local-1"}'`.

Replay reflow, gesture, and isolated UI/CLI/MCP parity with `cargo test --locked -p owo-mux --test osc133_prompt_parity --test control_parity -- --nocapture`.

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

## System Health & Permissions (`⌘M`) and Settings Persistence

Press `⌘M` (or click **Open Monitor (`⌘M`)** on the `owod.system_health` Settings card) to open the strictly tab-less `680px` System Monitor (`has_tab_bar() == false`) with vertical body scrolling. The **SYSTEM HEALTH & VERSIONS** section merges live `service.component.list`, `service.health`, and `updater:status` (`installed_commits`), displaying version + build commit per daemon and actionable **Update Now** (`updater.check`) and **Restart** / **Start** (`service.stop` + `service.start`) buttons on mismatched or offline services. The **MACOS PERMISSIONS** section dynamically aggregates all `StateTable` `<svc>:permissions` entries (`speak`, `macros`, `hw`) and exposes **Request** / **Open Settings** buttons dispatching `<svc>.request_permission` through `owod`.

When any daemon has commit skew, a core daemon is offline, or a required permission needs action, the existing top-bar brand dot (`top_bar_brand_dot` / `top_bar_brand_icon`) tints amber or red while preserving `TOP_BAR_ITEM_COUNT == 3`. Settings (`⌘,`) persists all writable schema and plugin `settings_meta` keys (including `display.audio`, `speak.*`, `macros.*`, and `auth.*`) generically via `config.set` and routes Undo/Rollback through `config.undo` / `config.rollback`.

| Operation | Mux | CLI | MCP |
| --- | --- | --- | --- |
| Check/apply updates | `⌘M` → **Update Now** | `owo updater check` | `owo_updater_check` |
| Request macOS permission | `⌘M` → **Request** / **Open Settings** | `owo <svc> request_permission --json '{"permission":"...","mode":"auto"}'` | `owo_<svc>_request_permission` |
| Undo / rollback settings | `⌘,` → **Undo** / revision chip | `owo config undo` / `owo config rollback` | `owo_config_undo` / `owo_config_rollback` |
| Switch Biome | `⌘,` → **Biome** picker (`display.biome`) | `owo config set display.biome=minimal` | `owo_config_set` |
| Select Biome #1 Color Scheme | Top Bar Biome popover swatches or `⌘,` → `display.color_scheme` | `owo config set display.color_scheme=paper-light` | `owo_config_set` |
| Build Custom Color Scheme | `⌘,` → **Build Your Own Color Scheme** (`display.custom_palette`, WCAG 2.1 AA `>= 4.5:1`) | `owo config set display.color_scheme=custom display.custom_palette='{...}'` | `owo_config_set` |
| Open System Monitor from Metrics Strip | Click the `268×92` **SYSTEM METRICS** strip in Biome #1 (`habitat_stage`) | `owo mux inject` (`habitat_stage`) | `owo_mux_inject` |
| Open System Monitor from Bottom Context Bar | Click the `30px` terminal bottom context bar (`telemetry_bar`) | `owo mux inject` (`telemetry_bar`) | `owo_mux_inject` |
| Toggle OwO Buddy | `⌘,` → **Buddy Actor Enabled** (`buddy.enabled`) | `owo config set buddy.enabled=false` | `owo_config_set` |

## Terminal Bottom Context Bar (`telemetry_bar`)

Each terminal pane reserves a `30px` bottom context bar (`telemetry_bar`, `8px` below `terminal_main_frame`) whose frame geometry stays constant across plain shells, agent sessions, Minimal, and Pixel biomes (preserving VT row count and the Buddy roaming ledge). The bottom context bar renders only truthful optional agent gauges (`CTX`, `5H`, `7D`, `PACE`) when present (Pillar 6 omission — plain shells render the clean `30px` frame with `0` gauges, and narrow viewports drop `PACE` first when `4` columns would fall below `54px`). Host `CPU` (with Apple Silicon P/E clusters and per-core bars), `RAM`, and `SSD` telemetry live in `⌘M` System Monitor (opened by pressing `⌘M` or clicking `telemetry_bar`) and the Biome #1 left-rail `SYSTEM METRICS` card.

Replay bottom context bar rendering, plain-shell omission, narrow-width `PACE` drop, and isolated `telemetry_bar` click-to-`⌘M` parity with `cargo test --locked -p owo-mux --test v16_terminal_pane --test v16_live_workspace --test control_parity_telemetry -- --nocapture`.

## Unified Biomes, Biome #1 Color Schemes & Live System Metrics Strip

There is no Fun/Boring product split: **Biome #1 (`minimal` / Minimal Classic)** ships alongside the 10 pixel habitat biomes (`#2–#11`) in one unified biome picker with identical Variant `#16` layout geometry (`canonical_rects` invariant). Biome #1 supports 5 built-in WCAG-AA color scheme presets (`slate-dark` default, `graphite`, `paper-light`, `nord-clean`, `high-contrast`), user saved presets (`~/.owo/global/palettes/*.json`, mode `0600`), and an interactive **Build Your Own** custom color scheme builder (`display.custom_palette`) that fails closed with a 3-part `Error/Cause/Fix` notice and zero `config_rev` mutation whenever hex syntax or WCAG 2.1 AA contrast (`>= 4.5:1`) fails.

In Biome #1, the `268×92` left-rail top strip renders live **SYSTEM METRICS** (CPU with Apple Silicon P/E cluster split, RAM used/total, SSD used/total, active session count, truthful optional CTX/5H gauges, and `⌘M` hint) backed by `LiveDataPoller`, which parks unconditionally on a `Condvar` (`0.0%` idle CPU) whenever the Mux window is occluded, hidden, or minimized. Clicking the strip opens `⌘M` System Monitor.

Replay Biome #1 color-scheme, WCAG-AA fail-closed, live metrics strip, and isolated UI/CLI/MCP parity with `cargo test --locked --all-features -p owo-mux --test biome_catalog_isolation --test control_parity biome1_color_scheme_and_wcag_parity -- --nocapture`.

## Contextual Embedded PTY (Print & Buddy Surfaces)

Selecting a docked surface (`print:<device_id>`) or opening the Buddy Helper modal (`⌘K ×2`) binds a real embedded `owo-ptyd` contextual PTY (`session_role: "contextual"`) without emitting center-pane `terminal_pane`, `terminal_viewport`, or `telemetry_bar` chrome on top of the embedded viewport. Live output on the visible contextual PTY wakes the UI directly (`active_bytes > 0`) and survives primary `ptyd.session_list` refreshes without stream churn or overwriting `live_pty_session_id`.

Click inside `ctx_agent_terminal` (or `helper_terminal`) to focus and type directly with full VT encoding (`Ctrl`/`Alt`/`Shift+Tab`/`F1–F12`/`PageUp`/`PageDown`/Kitty `KeyUp` and repeat), `?2004h` bracketed paste (`⌘V`), drag / multi-click / Shift-extend selection (`⌘C`), hover scroll before focusing, in-terminal search (`⌘F` / `⌘G` / `⇧⌘G` / `Esc`), inline IME preedit, and independent embedded-rect grid resizing. When `context_agent.agent` is `"auto"`, `owo-ptyd` probes `HelperAgentKind::CLI_AUTO_ORDER` (`agy`, `claude`, `codex`, `pi`) across `PATH` plus standard user/Homebrew bin directories before falling back to `/bin/sh` with the redacted briefing passed in `OWO_CONTEXT_BRIEFING` (never injected as raw shell commands on stdin).

| Operation | Mux | CLI | MCP |
| --- | --- | --- | --- |
| Ensure contextual PTY | Select `print:<device>` or `⌘K ×2` | `owo ptyd session_create --json '{"session_role":"contextual","context_key":"print:h2c","spawn_pty":true}'` | `owo_ptyd_session_create` |
| List contextual PTYs | Visible in Right Panel / Helper Modal | `owo ptyd session_list --json '{"role":"contextual"}'` | `owo_ptyd_session_list` |
| Send input / inspect scrollback | Click embedded terminal and type | `owo ptyd session_send` / `owo ptyd session_scrollback` | `owo_ptyd_session_send` / `owo_ptyd_session_scrollback` |
| Pop out / Reset | Click **POP** (`ctx_agent_pop_out`) or **RST** (`ctx_agent_reset`) | `owo ptyd session_create` (`session_role: "primary"`) / `owo ptyd session_close` | `owo_ptyd_session_create` / `owo_ptyd_session_close` |

Replay embedded surface, wakeup, eviction, keyboard/search/selection/IME/sizing, and isolated Control parity with `cargo test --locked -p owo-mux --test v16_right_monitor_settings --test control_parity_contextual_pty ticket_683_ -- --nocapture` and `cargo test --locked -p owo-ptyd contextual_ -- --nocapture`.
