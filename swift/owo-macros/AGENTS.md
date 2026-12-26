# Agent Guide — `OwO-Workshop/owo-macros`

Headless macOS global hotkey and macro daemon (`CGEventTap` + `owo-ctl`) for **The OwO Line v2 ("Playfully Powerful")**.

## Before Making Any Change

1. **Zero Personal/Machine Paths (`ADR-0002`):** Never commit personal usernames, home directory paths, volume paths, hardcoded package-manager prefixes, Tailscale IPs, or secrets into tracked files.
2. **`owod` & TCC/Security Boundaries:**
   - Integrate with `owod` strictly over `0600` `AF_UNIX` (`owod.sock`) via `owo-ctl` and an `AbilityManifest` v2 (`service_id: "macros"`), including `ttl_ms`-leased and `EVFILT_PROC`-guarded `macro_layers[]`.
   - Keep Zone B1 daemon binaries zero-network (no HTTP/network clients) and fail closed when macOS Accessibility (`CGEventTap`) permissions are missing.
   - Isolate product state under `~/.owo/products/macros/` (`0700` dirs, `0600` files) and keep core daemon logic display-blind.
3. **Verify before opening or merging any PR:** Run the repository test suite, linter, and `ADR-0002` path leak check.

## Ticket runbook

- Merge level: Free rein. Agents may merge after reviews and checks pass (`RULE-013`).
- Deploy: no deploy. Merging to `main` ships nothing on its own; releases are bottled separately via `OwO-Workshop/homebrew-owo`.
- Merge deploys: no.
- Autonomous deploy: no.
- Deploy window and freeze: none.
