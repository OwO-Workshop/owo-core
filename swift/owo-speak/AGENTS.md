# Agent Guide — `OwO-Workshop/owo-speak`

Local zero-network Apple Silicon voice dictation service (CoreML/ANE + unified `display.biome` pill) for **The OwO Line v2 ("Playfully Powerful")**.

## Before Making Any Change

1. **Zero Personal/Machine Paths (`ADR-0002`):** Never commit personal usernames, home directory paths, volume paths, hardcoded package-manager prefixes, Tailscale IPs, or secrets into tracked files.
2. **`owod` & Zero-Network Boundaries:**
   - Integrate with `owod` strictly over `0600` `AF_UNIX` (`owod.sock`) via `owo-ctl` and an `AbilityManifest` v2 (`service_id: "speak"`).
   - Keep voice inference and dictation 100% local and zero-network (Zone B1: zero HTTP/network clients in core audio/dictation daemons).
   - Isolate product state under `~/.owo/products/speak/` (`0700` dirs, `0600` files) and keep product logic display-blind (pill chrome derives strictly from `display.biome` in the display layer, subject to `NATIVE_MINIMAL_ONLY`).
3. **Verify before opening or merging any PR:** Run the repository test suite, linter, and `ADR-0002` path leak check.

## Ticket runbook

- Merge level: Free rein. Agents may merge after reviews and checks pass (`RULE-013`).
- Deploy: no deploy. Merging to `main` ships nothing on its own; releases are bottled separately via `OwO-Workshop/homebrew-owo`.
- Merge deploys: no.
- Autonomous deploy: no.
- Deploy window and freeze: none.
