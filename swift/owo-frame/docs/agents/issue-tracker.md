# Issue Tracker — `owo-frame-v2`

Local single-actor tracker (`RULE-004`, `RULE-006`).

## Wave 1 — Replace Rectangle Pro (Window Snapping + Menu Bar + OwO Control)

### #1 — Scaffold `owo-frame-v2`, `OwoFrameCore`, macOS App, Packaging, and 5-Tier Tests
- **Status:** `done`
- **Wave:** 1
- **Tier:** Standard (new product)
- **Verification:** `swift build -Xswiftc -warnings-as-errors` (0 warnings), `swift test -Xswiftc -warnings-as-errors` (19/19 passed across Tiers 1–5: 9 Unit, 4 Integration, 1 Simulation [35 topologies × 50 snaps], 4 Fault/Fuzz, 1 Tier 5 OwO Control Parity + negative duplicate-effect comparator), `owo-component.json` validated against `owo-component.schema.json`, `bash scripts/bundle-app.sh --print-signing-plan` exit 0, `ADR-0002` & Zone B1 zero-network checks clean.
- **Scope:**
  - Pure Swift 6.0 package (`OwoFrameCore` library + `owo-frame` executable + `OwoFrameTests`) depending only on `OwoCtlSwift` (`OwO-Workshop/owo-macros`).
  - Pure functional geometry (`Geometry.swift`): idempotent `left`, `right`, `top`, `bottom`, `maximize` snaps, AppKit↔AX Y-flip, multi-monitor/notch/Dock/min-size/terminal edge alignment, and pixel↔point inverse math.
  - `PermissionCoordinator.swift`: unified OwO v1 `StateTable` `"permissions"` (`schema_version: 1`, `items: [accessibility, screen_recording]`), `frame.request_permission` (`auto|prompt|open_settings|recheck`), 5s debounce, never prompts at launch.
  - `FrameController.swift` + `FrameDaemonSession.swift`: `AbilityManifest` v2 (`frame.status`, `frame.screen_list`, `frame.window_list`, `frame.snap`, `frame.window_set_bounds`, `frame.request_permission`, `lifecycle.*`, `update.*`), dual-socket `OwoCtlSwift` + `ReconnectMachine` + `--window`/`--headless`/`--doctor`/`--manifest`.
  - `AXWindowBackend.swift`: 3-step `size -> position -> size`, `AXEnhancedUserInterface` safe toggle, `0.5s` `AXUIElementSetMessagingTimeout`, fullscreen/minimized/sheet/Dock guards, live `com.apple.accessibility.api` + 250ms auto-rearm.
  - `CarbonHotkeyBridge.swift`: zero-permission Carbon `RegisterEventHotKey` (`⌃⌥←`, `⌃⌥→`, `⌃⌥↑`, `⌃⌥↓`, `⌃⌥↩`) with `kEventHotKeyExclusive` conflict detection, routing through `owod` for Control parity.
  - `FrameStatusItemController.swift`: native AppKit `NSStatusItem` (`16x16` monochrome template icon + amber alert dot when AX missing/conflict) and clean `NSMenu` (Status, 1-click Accessibility fix, Quick Snaps, Quit).
  - `owo-component.json` (v2 schema), `Packaging/{Info.plist,OwoFrame.entitlements,AppIcon.icns}`, `scripts/bundle-app.sh` (Unified Dev↔Prod DR signing).
  - Full Tiers 1–5 `XCTest` suite (including real `AF_UNIX` mock hub parity tests and negative duplicate-effect comparator).

## Wave 2 — Agent Desktop Vision & Clicking (ScreenCaptureKit + CGEvent)

### #2 — Add Lazy `ScreenCaptureKit` Screenshots (`frame.screenshot`)
- **Status:** `done`
- **Wave:** 2
- **Verification:** `swift build -Xswiftc -warnings-as-errors` (0 warnings), `swift test -Xswiftc -warnings-as-errors` (21/21 passed across Tiers 1–5 including `testScreenshotValidationSecureStorageAndCoordinateRoundtrip`, `testDaemonSessionHandshakeRegisterServiceCallAndStatePublishOverUnixSocket` over `AF_UNIX`, and `testScreenRecordingDeniedLazyPreflightAndSequoia3801Mapping`).
- **Scope:** `SCScreenshotManager` screen/window/region capture (`LiveScreenCaptureBackend`), `FrameCaptureBackend` seam + `FrameCaptureStorage` (`0700` dir, atomic `0600` `O_NOFOLLOW` PNG output under `~/.owo/global/captures/`), strictly lazy `CGPreflightScreenCaptureAccess()` preflight + 5s-debounced prompt/Settings deep-link, exact `bounds_points` + `effective_scale_x/y` + `max_dim` downscaling, Sequoia `-3801` mapping.

### #3 — Add `CGEvent` Clicking, Scrolling, Focus, and Menu-Bar Safety Switch (`frame.click`, `frame.scroll`, `frame.window_focus`, `frame.set_agent_input`)
- **Status:** `done`
- **Wave:** 2
- **Verification:** `swift build -Xswiftc -warnings-as-errors` (0 warnings), `swift test -Xswiftc -warnings-as-errors` (25/25 passed across Tiers 1–5: 11 Unit, 4 Integration, 2 Simulation [35 topologies × 50 snaps + multi-monitor screenshot→pixel→click `<= 0.5 pt` accuracy], 6 Fault/Fuzz, 2 Tier 5 OwO Control Parity suites covering Menu Bar + Hotkey + CLI + MCP over isolated `AF_UNIX` hub), `bash scripts/bundle-app.sh --print-signing-plan` exit 0, `ADR-0002` & Zone B1 zero-network checks clean.
- **Scope:** Shared Accessibility TCC (zero extra permission), `FrameInputBackend` seam + `LiveInputSynthesisBackend` (`NSRunningApplication.activate` + `AXRaise`/`AXMain` + `CGEventSource(.privateState)` left/right/middle 1–3× click with modifiers & cursor restore + pixel scroll), `risk_tier: "privileged"` + `requires_approval: true` on `frame.click`/`frame.scroll`/`frame.set_agent_input`, fail-closed `agent_input_enabled` default `false` published in `status` & `StateTable`, `Allow Agent Input` Menu Bar checkmark routed through `owod` for Tier 5 parity.
