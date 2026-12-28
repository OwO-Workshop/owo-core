# OwO Macros

Native macOS (Apple Silicon, macOS 15+) macro & keypad app (`OwO Macros.app`) and shared `OwoCtlSwift` SwiftPM client library for the OwO Line.

## Install

### Homebrew (recommended)

```bash
brew tap OwO-Workshop/owo
brew install --cask owo-macros
```

### Build from Source

Requires Xcode / Swift 6.0+ on macOS 15+.

```bash
swift build -c release
bash scripts/bundle-app.sh           # signs with Developer ID Application -> Apple Development (unified -r DR)
bash scripts/bundle-app.sh --no-sign # cert-less CI / layout verification
```

This builds `.build/release/owo-macrosd` and assembles `.build/release/OwO Macros.app` (bundle identifier `dev.owo.macrosd`, `LSUIElement = true`).

## Input Sources & Hardware

- **Wooting UwU USB HID Keypad (`VID 0x31E3`)**: Native `IOHIDManager` listener supporting Wooting UwU (`0x1500` / `0x1510` / `0x1512`) and other USB HID keypads, with optional exclusive device seize (`kIOHIDOptionsTypeSeizeDevice`, controlled by `macros.seize_wooting_uwu`) so bound keys trigger macros without typing stray characters into focused apps.
- **Global Hotkeys (`CGEventTap`)**: Selective macOS `CGEventTap` interception for host-wide keybinds.
- A bound global shortcut is swallowed. If no binding uses a press (for example a single ⌘O when only ⌘O ×2 is bound), it is sent back to the focused app once the 280 ms double-tap window closes. A global single-tap or hold shell macro can also give its press back: exit with code 3 and the key goes to the focused app.
- **Hardware Chords & Gestures**: Converged gesture engine (`single_tap`, `double_tap`, `hold`, and multi-key `chord` windows) across USB HID keypads, `CGEventTap`, `hw.input.key` events over `owod`, and in-process `macros.inject` batches.
- A USB keypad tap fires on release unless the same key also has a double-tap binding. A longer press still counts as a tap when no matching hold or chord consumes it.

### Default Wooting UwU Preset

Seeded automatically on first run when `~/.owo/products/macros/macros.json` does not exist yet:

| Position | Key | Gesture | Action |
| --- | --- | --- | --- |
| Left | `z` | Single tap | `speak.dictation_toggle` |
| Left | `z` | Double tap | `speak.dictation_start` |
| Middle | `x` | Single tap | `sendKeystroke("tab")` (Tab) |
| Right | `c` | Single tap | `sendKeystroke("return")` (Enter) |
| Bottom-Left | `f13` | Single tap | `"ticket"` placeholder (`observeOnly`) |

First run seeds only these five device-scoped Wooting UwU bindings (zero global shortcut hijacks). Daemon start and `loadOrSeedDefaultBindings()` migrate `macros.json` files below schema 3 once, stripping the legacy auto-seeded global `⌘O` `compare-wispr` bindings while preserving every custom binding. `loadBindings()` is read-only and does not rewrite the file.

## Menu-Bar UI, Vault & RPC Surface

- **Menu-Bar `NSStatusItem` & Variant C Studio Window**: Monochrome top-bar status item (with connected/paused/recording indicators) and a minimal pinnable `660x462` Studio Window with three tabs (`Macros`, `Keypad`, `Settings`) plus press-to-record keybind capture.
- **Hardened `MacroVault`**: Stores `macros.json` and `lkg-config.json` under `~/.owo/products/macros/` using `0700` directories, `0600` atomic writes, `O_NOFOLLOW`, and ancestor symlink refusal.
- **15 `macros.*` RPCs** (exposed over `owod` `service_id: "macros"`):
  - `macros.status`, `macros.list`, `macros.upsert`, `macros.delete`, `macros.trigger`
  - `macros.set_paused`, `macros.reset_wooting`, `macros.request_permission`
  - `macros.devices`, `macros.list_layers`, `macros.inject`
  - `macros.capture_start`, `macros.capture_stop`, `macros.panel_open`, `macros.panel_close`
- **Standalone & Reconnect Resilience**: Includes `ReconnectMachine` (deterministic jittered exponential backoff with terminal fail-closed `.securityHalted` on host-security errors) so macros continue operating standalone when `owod` is offline and reconcile cleanly on reconnect.

### Studio and Control

Connected Studio sends edits, resets, triggers, capture and pause requests to the macro owner through `owod` using a separate client connection. In standalone mode it uses the same owner actions locally. Failed connected requests report an error and never retry locally.

Run `owo macros set_paused paused=true` to suspend gesture recognition and `owo macros set_paused paused=false` to resume. Repeated values are safe. The owner reports `paused` in `owo macros status` and publishes the `macros.paused` state on registration, reconnect and pause requests. Pause clears pending gestures. Explicit triggers and press-to-record remain available. Existing layouts stay unchanged on startup. Use **Keypad → Reset UwU Defaults** or `owo macros reset_wooting` to restore the five preset bindings, including replacing the former middle session shortcut with Tab. Other macro IDs are retained. Within the base layout, the restored bindings take precedence when gestures overlap.

## Shared `OwoCtlSwift` Library

This package exports `OwoCtlSwift` for Swift macOS apps talking to `owod` over `0600` `AF_UNIX` (`~/.owo/global/run/owod.sock`):

- Darwin `LOCAL_PEERPID` / `LOCAL_PEERTOKEN` (`audit_token_t`) peer verification and offline `Security.framework` code-signing identity checks.
- Wire codec & models with v2 `HelloSnapshot` and `AbilityManifest` interop.
- Shared `ReconnectMachine` with parity to Rust `owo_ctl::reconnect`.

## Security & Permissions

- **Zero Network Entitlements**: `owo-macrosd` and `OwoCtlSwift` perform zero outbound/inbound network I/O and communicate locally over `0600` Unix domain sockets.
- **macOS TCC Permissions (Fail-Closed)**:
  - **Accessibility** (`Privacy_Accessibility`) is required for global hotkeys (`CGEventTap`) and synthesized keystroke injection (`sendKeystroke`).
  - **Input Monitoring** (`Privacy_ListenEvent`) is required for `IOHIDManager` USB HID keypad capture.
  - Missing permissions fail closed cleanly without crashing or looping.

## Verification

```bash
swift test -Xswiftc -warnings-as-errors
swift build -c release -Xswiftc -warnings-as-errors
```
