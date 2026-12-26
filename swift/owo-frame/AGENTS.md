# Agent Guide — `OwO-Workshop/owo-frame`

Native macOS window snapping and desktop control menu-bar app (`Carbon RegisterEventHotKey` + `AXUIElement` + `ScreenCaptureKit` + `owo-ctl`) for **The OwO Line v2 ("Playfully Powerful")**.

## Before Making Any Change

1. **Zero Personal/Machine Paths (`ADR-0002`):** Never commit personal usernames, home directory paths, volume paths, hardcoded package-manager prefixes, Tailscale IPs, or secrets into tracked files.
2. **`owod` & TCC/Security Boundaries:**
   - Integrate with `owod` strictly over `0600` `AF_UNIX` (`owod.sock`) via `OwoCtlSwift` and an `AbilityManifest` v2 (`service_id: "frame"`).
   - Keep Zone B1 binaries zero-network (no HTTP/network clients) and fail closed when macOS Accessibility (`AXUIElement`) permissions are missing.
   - Keep Screen Recording (`ScreenCaptureKit`) strictly lazy/optional — never prompt on launch or during window snapping.
   - Isolate product state under `~/.owo/products/frame/` (`0700` dirs, `0600` files) and write captures with `0600` permissions under `~/.owo/global/captures/`.
   - Keep pure geometry and command dispatch display-blind inside `OwoFrameCore` with injectable seams for headless testing.
3. **Verify before committing or merging:** Run `swift test`, Swift 6 `-warnings-as-errors` build, `owo-component.json` schema validation, `scripts/bundle-app.sh --print-signing-plan`, and `ADR-0002` path leak checks.

## Tier 5 — OwO Control parity

Keep Tiers 1–4 and verify Tier 5 Control parity for every human and agent action. Menu Bar clicks, global hotkeys, `owo frame ...` CLI calls, and `owo mcp` (`owo_frame_*`) calls must all route through the same `FrameController` owner via `owod` with one effect per intent and zero duplicate mutations on rejected or timed-out calls.

## Ticket runbook

- Merge level: Free rein. Agents may merge after reviews and checks pass (`RULE-013`).
- Deploy: no deploy. Merging to `main` ships nothing on its own; releases are bottled separately via `OwO-Workshop/homebrew-owo`.
- Merge deploys: no.
- Autonomous deploy: no.
- Deploy window and freeze: none.
- Tracker: local markdown (`docs/agents/issue-tracker.md`, single-actor).
