# OwO Frame (`owo-frame`)

Native macOS window-snapping menu-bar utility on the **OwO Line v2** Control Plane (`owod`), built with Swift 6.0, zero third-party dependencies, Carbon global hotkeys, and `AXUIElement` window positioning.

## Global Shortcuts

| Action | Shortcut | `frame.snap` Zone |
| --- | --- | --- |
| Left Half | `⌃⌥←` | `left` |
| Right Half | `⌃⌥→` | `right` |
| Top Half | `⌃⌥↑` | `top` |
| Bottom Half | `⌃⌥↓` | `bottom` |
| Maximize | `⌃⌥↩` | `maximize` |

Shortcuts are registered exclusively (`kEventHotKeyExclusive`) with zero special permissions required. If another window manager already owns the shortcut (`eventHotKeyExistsErr`), OwO Frame surfaces a `Hotkey Conflict` status and a `Retry Hotkeys` menu action.

## OwO Control CLI & MCP

Menu bar clicks, global hotkeys, CLI calls, and MCP tool calls all route through the same `FrameController` owner via `owod`:

```bash
# Inspect status and displays
owo frame status
owo frame screen_list
owo frame window_list

# Snap the focused window (idempotent)
owo frame snap --zone left
owo frame snap --zone right
owo frame snap --zone maximize

# Move and resize to exact AX top-left logical points
owo frame window_set_bounds --x 0 --y 25 --width 1200 --height 800

# Trigger or recheck Accessibility permission guidance
owo frame request_permission --permission accessibility --mode auto
```

MCP tool equivalents exposed by `owod`: `owo_frame_status`, `owo_frame_screen_list`, `owo_frame_window_list`, `owo_frame_snap`, `owo_frame_window_set_bounds`, `owo_frame_request_permission`.

## Build & Package

```bash
swift build -Xswiftc -warnings-as-errors
swift test
bash scripts/bundle-app.sh --print-signing-plan
```

## Invariants

- **Zone B1 Zero-Network:** Zero `URLSession`, `Network`, or HTTP client code exists anywhere in the package.
- **ADR-0002 Path Hygiene:** Zero personal usernames, home directories, volume paths, or hardcoded package-manager prefixes exist in tracked files.
- **Fail-Closed TCC:** Window mutations fail closed with zero `AXUIElement` writes when Accessibility permission is missing. Launch and read-only status checks never trigger OS permission popups; Screen Recording stays strictly lazy/optional.
- **Bounded AX Latency:** Every `AXUIElement` receives `AXUIElementSetMessagingTimeout(..., 0.5)` so a hung app never stalls the menu bar or `owod`.
- **Single-Effect Control Parity:** Menu bar clicks, Carbon hotkeys, `owo` CLI, and `owo mcp` share the same serialized `FrameController` via `owod`, producing strictly 1 mutation per successful intent and 0 mutations on rejected or timed-out calls.
- **Pure Geometry Core:** `OwoFrameCore` keeps AppKit↔AX Y-flip, split math, min-size clamping, terminal edge alignment, and pixel↔point inverse mapping pure and display-blind.
