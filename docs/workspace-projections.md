# Workspace tickets and provider observations

In live Mux, workspace tickets aggregate across all open sessions (capped at 16 unique TCC-allowed canonical roots, active root first then left-rail order) and stay visible on every non-context-chat surface (`right_panel.ctx_agent.is_none()`, including `Shell`, `Agent`, `ExternalApp`, non-git PTYs, non-context-chat registered surfaces, and an empty rail), while Artifacts stay strictly per-active-session. GitHub tickets deduplicate across main checkouts, subdirectories, and git worktrees by `(owner/repo, id)` and list all participating sessions inside each ticket's title-only fold-down; local markdown tickets deduplicate by `(canonical_root, id)`. Each root is independently TCC-gated before any `canonicalize` or RPC, polled serially (`1` in-flight `owo-authd` RPC at a time to honor the single-active-refresh lock with zero `Conflict` storms), auto-primed once per stale non-failed root with a 60-second per-root cooldown, and refreshed across all eligible open roots on ⌘R. The equivalent CLI requests are

```sh
owo auth workspace_refresh --json '{"cwd":"/absolute/workspace"}'
owo auth workspace_status --json '{"cwd":"/absolute/workspace"}'
```

MCP exposes `owo_auth_workspace_refresh` and `owo_auth_workspace_status` with the same arguments. A refresh returns immediately. Read status until `refreshing` is false. A request already in flight for the same directory shares its worker. A different directory must wait. Reads never start a worker.

Only refresh invokes the sibling `owo-auth-probe --workspace` helper. It uses the enabled GitHub, Antigravity and Tailscale tools, including the GitHub issue list for Git checkouts. This can contact those providers. The helper returns sanitized provider observations and up to 25 issues with 1,024-character body previews. Saved account profiles and authoritative quota projections still come from the auth owner. Local terminal telemetry stays separate.

The auth owner keeps the latest 32 workspace snapshots in memory. No ticket data is written to the profile database. A failed refresh retains the previous ticket timestamp and sets `failed` and `stale`. A missing snapshot or one older than five minutes is also stale. Cached results disappear on owner restart. If a refresh fails, check that the probe is installed beside `owo-authd`, the workspace is a local Git checkout, and the relevant provider is enabled and available. Retry with ⌘R.

Replay with `cargo test --locked -p owo-mux --test control_parity -- --nocapture`. The workspace replay uses an isolated hub, a live auth owner, the Mux bridge and a deterministic helper, including multi-repo cross-session aggregation and fold-down `mux.session_select` parity. External accounts and real issue data are excluded.
