# OwO Frame (`swift/owo-frame`)

Native macOS window-snapping, screenshot capture, and guarded desktop control menu-bar app on the **OwO Line v2** Control Plane (`owod`), built with Swift 6.0, zero third-party dependencies, Carbon global hotkeys, `AXUIElement`, `ScreenCaptureKit`, and `CGEvent`.

## Global Shortcuts

| Action | Shortcut | `frame.snap` Zone |
| --- | --- | --- |
| Left Half | `⌃⌥←` | `left` |
| Right Half | `⌃⌥→` | `right` |
| Top Half | `⌃⌥↑` | `top` |
| Bottom Half | `⌃⌥↓` | `bottom` |
| Maximize | `⌃⌥↩` | `maximize` |

Shortcuts are registered exclusively (`kEventHotKeyExclusive`) with zero special permissions required. If another window manager already owns a shortcut (`eventHotKeyExistsErr`), OwO Frame surfaces a `Hotkey Conflict` status and a `Retry Hotkeys` menu action.

## OwO Control Commands, CLI & MCP

Menu bar clicks (including `Quit OwO Frame`) and global hotkeys route through `FrameAppRuntime` -> `FrameActionRouter` -> `owod` -> serialized `FrameController` (`FrameCommandRegistry`). The `owo` CLI and `owo mcp` currently advertise the 11 `frame.*` commands as `owo frame <action>` and `owo_frame_<action>`; those calls reach the same owner through `owod`.

### Registered Commands (15 Total: 11 `frame.*`, 2 `lifecycle.*`, 2 `update.*`)

| Command | Risk Tier | Approval | TCC / Safety Gate | Summary |
| --- | --- | --- | --- | --- |
| `frame.status` | `read_only` | No | None | Health, TCC status, hotkey state, display/snap/in-flight/error/latency telemetry |
| `frame.screen_list` | `read_only` | No | None | Connected displays in AX global top-left logical points |
| `frame.window_list` | `read_only` | No | Accessibility TCC (fail-closed) | Visible application windows with optional `screen_id`, `app`, `on_screen_only` filters |
| `frame.snap` | `write` | No | Accessibility TCC | Idempotently snap focused or `window_id` window (`left\|right\|top\|bottom\|maximize`) |
| `frame.window_set_bounds` | `write` | No | Accessibility TCC | Move/resize focused or `window_id` window to exact AX logical point bounds |
| `frame.screenshot` | `read_only` | No | Lazy Screen Recording TCC | Capture `screen`, `window`, or `region` PNG (`0600`) to `~/.owo/global/captures/` with scale metadata |
| `frame.window_focus` | `write` | No | Accessibility TCC | Activate and raise a window by `window_id` or `app` (`anyOf` required) |
| `frame.click` | `privileged` | **Yes** | Accessibility TCC + `agent_input_enabled == true` | Synthesize `CGEvent` mouse click (`left\|right\|middle`, `1...3` clicks, modifiers, `restore_cursor`) |
| `frame.scroll` | `privileged` | **Yes** | Accessibility TCC + `agent_input_enabled == true` | Synthesize `CGEvent` pixel scroll (`dx`, `dy`) at AX logical points |
| `frame.set_agent_input` | `privileged` | **Yes** | Service-side gate (defaults `false`) | Arm or disarm `Allow Agent Input` for `frame.click` and `frame.scroll` |
| `frame.request_permission` | `privileged` | No | Rejects while draining | Request, open Settings for, or recheck `accessibility` or `screen_recording` |
| `lifecycle.quit` | `write` | No | Drains & unregisters hotkeys | Gracefully drain in-flight captures and terminate (`service.call` action `quit` or direct RPC) |
| `lifecycle.close_windows` | `write` | No | None | Close auxiliary OwO Frame windows while keeping the service running |
| `update.prepare` | `write` | No | None | Report `ready` (`!draining && in_flight_operations == 0`), `draining`, and `in_flight_operations` |
| `update.drain` | `write` | No | Unregisters hotkeys & waits | Drain for update (`{}`) or un-drain an aborted update (`{"rollback": true}`) |

### Safety Gate Rules
- **`agent_input_enabled` defaults to `false`** (fail-closed): `frame.click` and `frame.scroll` return `FORBIDDEN` (`FrameError.agentInputDisabled`) with zero `CGEvent` synthesis until explicitly armed via the `Allow Agent Input` menu-bar toggle or approved `frame.set_agent_input`.
- **`requires_approval: true`** is declared on `frame.click`, `frame.scroll`, and `frame.set_agent_input` (`risk_tier: "privileged"`).
- **Zero silent dispatch errors:** UI and hotkey failures emit structured `FrameRuntimeErrorEvent` records with monotonic `op_id`s, increment `frame.status` `error_count` / `last_error` / `last_error_op_id`, and send `log.emit` frames over `owod` when connected.

### CLI & MCP Examples

```bash
# Inspect status, displays, and windows
owo frame status
owo frame screen_list
owo frame window_list --app Ghostty

# Snap, resize, and focus windows
owo frame snap --zone left
owo frame window_set_bounds --x 0 --y 25 --width 1200 --height 800
owo frame window_focus --app Ghostty

# Capture screenshots (lazy Screen Recording TCC)
owo frame screenshot --target screen --max_dim 1568

# Guarded desktop input (requires Allow Agent Input armed + Accessibility TCC)
owo frame set_agent_input --enabled true
owo frame click --x 320 --y 240 --button left --clicks 1
owo frame scroll --x 320 --y 240 --dy -120

# Permission guidance
owo frame request_permission --permission accessibility --mode auto
```

MCP tools exposed by `owod` / `owo mcp` for `service_id: "frame"`: `owo_frame_status`, `owo_frame_screen_list`, `owo_frame_window_list`, `owo_frame_snap`, `owo_frame_window_set_bounds`, `owo_frame_screenshot`, `owo_frame_window_focus`, `owo_frame_click`, `owo_frame_scroll`, `owo_frame_set_agent_input`, `owo_frame_request_permission`.

`lifecycle.quit`, `lifecycle.close_windows`, `update.prepare`, and `update.drain` stay registered on the Frame owner. Menu Bar Quit sends `service.call(service_id: "frame", action: "quit")`. The current CLI adapter only strips the `frame.` prefix, and MCP tool names require the command prefix to equal `service_id`, so those four commands are not CLI or MCP tools.

## Build, Test & Package (Monorepo Root)

```bash
swift build --package-path swift/owo-frame -Xswiftc -warnings-as-errors
swift test --package-path swift/owo-frame -Xswiftc -warnings-as-errors
swift build --package-path swift/owo-frame -c release --product owo-frame -Xswiftc -warnings-as-errors
bash swift/owo-frame/scripts/bundle-app.sh --no-sign
bash swift/owo-frame/scripts/bundle-app.sh --print-signing-plan
python3 scripts/validate-schemas.py
```

## Seams & Invariants

- **Testable Runtime Seam (`FrameAppRuntime`):** Production `--window` wiring (`OwoFrameMain`) delegates menu-bar actions, `FrameHotkeySource` (`CarbonHotkeyBridge` in prod, `MockHotkeySource` in tests), `AccessibilityTrustWatcher`, structured error telemetry, and `FrameDaemonSession` lifecycle to `FrameAppRuntime`. Enforced by `FrameAppRuntimeAndCommandsTests` and `FaultFuzzAndControlParityTests`.
- **Single-Owner Typed Command Registry (`FrameCommandRegistry`):** All 15 commands co-locate their `CommandSpec`, strict `Codable` input struct (unknown-key rejection + domain validation), TCC policy, and drain policy in one table. `FrameController.handleCommand` enforces those declared policies before invoke; handlers re-check under `serialLock` at commit time. Enforced by `testAllFifteenCommandsStrictCodableDecoderMatrix`, `testManifestSchemasMatchWindowFocusAndStatusContracts`, and `testRegistryDrainAndPermissionPoliciesMatchAllFifteenCommands`.
- **Bounded Status Telemetry:** `frame.status.last_error` and `last_error_op_id` truncate by UTF-8 bytes so a combining-mark error string cannot exceed `MAX_STATE_PAYLOAD_BYTES`. Enforced by `testLastErrorTruncationBoundsUTF8BytesAndKeepsStatusPublishValid`.
- **Zone B1 Zero-Network:** Zero `URLSession`, `Network`, or HTTP client code exists anywhere in `swift/owo-frame/Sources`. Enforced by `.github/workflows/ci.yml` hygiene gate.
- **ADR-0002 Path Hygiene:** Zero personal usernames, home directories, volume paths, or hardcoded package-manager prefixes exist in tracked files. Enforced by `scripts/ci.sh` Gate 8.
- **Fail-Closed TCC & Agent Input Gate:** Window inspection (`frame.window_list`) and mutations (`frame.snap`, `frame.window_set_bounds`, `frame.window_focus`, `frame.click`, `frame.scroll`) fail closed with zero backend effects when Accessibility is missing; `frame.click` and `frame.scroll` additionally require `agent_input_enabled == true`. Launch and read-only `frame.status` never trigger OS permission popups; Screen Recording stays strictly lazy/optional. Enforced by `FrameAppRuntimeAndCommandsTests`, `GeometryAndPermissionsUnitTests`, and `FaultFuzzAndControlParityTests`.
- **Bounded AX & Capture Latency:** Every `AXUIElement` receives `AXUIElementSetMessagingTimeout(..., 0.5)` and `FrameCapturePipeline` bounds captures with task cancellation (`FrameError.captureTimeout`) so hung apps or ScreenCaptureKit stalls never wedge `owod`. Enforced by `CapturePipelineTests`.
- **Single-Effect Control Parity (Including Quit):** Menu bar clicks (including `Quit OwO Frame`) and Carbon hotkeys traverse `owod` when connected. The 11 `frame.*` commands also traverse `owod` from `owo` CLI and `owo mcp`. Successful intents produce strictly 1 effect; rejected or timed-out calls produce 0 effects and no local fallback termination. Current CLI/MCP adapters do not expose `lifecycle.*` or `update.*`. Enforced by `FaultFuzzAndControlParityTests` and `FrameAppRuntimeAndCommandsTests`.
- **Drain, Hotkey Unregistration & Rollback Safety:** `update.prepare` accurately reports `!draining && in_flight_operations == 0`; `update.drain` unregisters hotkeys, rejects mutations (including `frame.request_permission` and `frame.window_list`) with `FrameError.serviceDraining`, and waits for in-flight captures; `update.drain(rollback: true)` / `rollbackDrain()` restores hotkeys and command acceptance cleanly unless `lifecycle.quit` has committed. Enforced by `FrameAppRuntimeAndCommandsTests` and `CapturePipelineTests`.
- **Pure Geometry Core:** `OwoFrameCore` keeps AppKit↔AX Y-flip, split math, min-size clamping, terminal edge alignment, and pixel↔point inverse mapping pure and display-blind. Enforced by `GeometryAndPermissionsUnitTests`, `WindowAndInputSeamTests`, and `IntegrationAndSimulationTests`.
