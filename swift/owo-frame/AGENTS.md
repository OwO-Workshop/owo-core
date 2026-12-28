# Agent Guide — `swift/owo-frame` (`OwO-Workshop/owo-core`)

Native macOS window snapping, screenshot capture, and guarded desktop control menu-bar app (`Carbon RegisterEventHotKey` + `AXUIElement` + `ScreenCaptureKit` + `CGEvent` + `owo-ctl`) for **The OwO Line v2 ("Playfully Powerful")**, maintained inside the `OwO-Workshop/owo-core` monorepo.

## Before Making Any Change

1. **Zero Personal/Machine Paths (`ADR-0002`):** Never commit personal usernames, home directory paths, volume paths, hardcoded package-manager prefixes, Tailscale IPs, or secrets into tracked files.
2. **`owod` & TCC/Security Boundaries:**
   - Integrate with `owod` strictly over `0600` `AF_UNIX` (`owod.sock`) via `OwoCtlSwift` and the single-owner `FrameCommandRegistry` (`AbilityManifest` v2, `service_id: "frame"`, 15 commands: 11 `frame.*`, 2 `lifecycle.*`, 2 `update.*`).
   - Keep Zone B1 binaries zero-network (no `URLSession`, `Network`, or HTTP clients) and fail closed when macOS Accessibility (`AXUIElement`) permissions are missing (`frame.window_list`, `frame.snap`, `frame.window_set_bounds`, `frame.window_focus`, `frame.click`, `frame.scroll`).
   - Keep `agent_input_enabled` fail-closed (`false` by default) and retain `risk_tier: "privileged"`, `requires_approval: true` on `frame.click`, `frame.scroll`, and `frame.set_agent_input`.
   - Keep Screen Recording (`ScreenCaptureKit`) strictly lazy/optional — never prompt on launch or during window snapping.
   - Route all UI/hotkey actions (including Menu Bar `Quit`) through `FrameAppRuntime` + `FrameActionRouter` with zero `_ = try?` error swallowing; never fall back locally on connected `owod` errors or timeouts.
   - Isolate product state under `~/.owo/products/frame/` (`0700` dirs, `0600` files) and write captures with `0600` permissions under `~/.owo/global/captures/`.
   - Keep pure geometry, capture pipeline, and typed command dispatch display-blind inside `OwoFrameCore` with injectable seams for headless testing.
3. **Verify before committing or merging (run from monorepo root):**
   ```bash
   swift build --package-path swift/owo-frame -Xswiftc -warnings-as-errors
   swift test --package-path swift/owo-frame -Xswiftc -warnings-as-errors
   swift build --package-path swift/owo-frame -c release --product owo-frame -Xswiftc -warnings-as-errors
   bash swift/owo-frame/scripts/bundle-app.sh --no-sign
   bash swift/owo-frame/scripts/bundle-app.sh --print-signing-plan
   python3 scripts/validate-schemas.py
   ```
   Also run the Zone B1 zero-network grep and `ADR-0002` forbidden-path scan against `swift/owo-frame/`.

## Tier 5 — OwO Control parity

Keep Tiers 1–4 and verify Tier 5 Control parity for every human and agent action. Menu Bar clicks (including `Quit`), global hotkeys (`FrameHotkeySource`), `owo frame ...` CLI calls for the 11 `frame.*` commands, and `owo mcp` (`owo_frame_*`) calls must all route through `FrameAppRuntime` -> `FrameActionRouter` -> `owod` -> `FrameController` with strictly one effect per successful intent and zero mutations or local fallback termination on rejected or timed-out calls. Current CLI/MCP adapters do not advertise `lifecycle.*` or `update.*`.

## Ticket runbook

- Merge level: Free rein. Agents may merge after reviews and checks pass (`RULE-013`).
- Deploy: no deploy. Merging to `main` ships nothing on its own; releases are bottled separately via `OwO-Workshop/homebrew-owo`.
- Merge deploys: no.
- Autonomous deploy: no.
- Deploy window and freeze: none.
- Tracker: GitHub Issues on `OwO-Workshop/owo-core` (`swift/owo-frame/docs/agents/issue-tracker.md` is retained as historical Wave 1–2 archive only).
