# Tier 5 — OwO Control parity

Keep unit, integration, simulation/soak and agent fuzzing. For every new or changed product, map each human intent to one owning service through `owod`. Views render published state. They must send mutations through the same Control action available to a person and an agent.

## Replay from Core

```sh
cargo test --locked -p owo-mux --test control_parity -- --nocapture
```

The first CI gate also prints this audit and checks that the debt list stays sorted, shrinks monotonically, and stays disjoint from executable `CASES`. Read the JSON lines for route declarations, gaps and verified cases. A green run only means the registered cases and inventory checks passed.

[Inventory](inventory.json) groups actions by service. Each action inherits the group's human surface, observed result and source. Split a group into finer case evidence when controls have different effects. The runner expands `service.action` into expected `owo service action` and `owo_service_action` names. A generated name makes no claim about availability.

- **declared-only** records a candidate action from compiled Core manifests or a pinned companion snapshot. The human field names the surface to inspect.
- **verified** applies exclusively to a successful runtime case and revision. Only the test emits it. Other inputs and entry points stay unverified.
- **missing** identifies an absent owner route or direct bypass.
- **blocked** records a missing prerequisite or unavailable replay.
- **non-action** requires a reason explaining why there is no product intent.

The seven compiled Core manifests must exactly match the Core action inventory. Component IDs under `crates/*/owo-component.json` must match the inventoried Core services. Workspace manifests under `apps/*` and `swift/*` must also appear in the inventory. The unverified actions in [the debt list](debt-ed089b7.txt) may only shrink, and they must stay disjoint from executable `CASES`. An additional action requires an executable case in `CASES`, even after inventory updates. Register new service manifests in the [runner](../../crates/owo-mux/tests/control_parity.rs) too. Remove retired routes from current inventory and case registration.

Manifest comparison cannot discover a new UI-only bypass, changed semantics of an existing verb or a new use of a historical name. Review the diff against every button, shortcut, preference, file action and alternate entry point. Require a new replay for every changed intent, including legacy routes. Add unresolved gaps explicitly. Keep approval pending on missing or blocked product evidence.

## Runtime evidence

The reference case presses K1 through the production simulator event bridge and attach loop. It replays equivalent input through the CLI parser and dynamic dispatcher, then through MCP stdio JSON-RPC. Each starts a fresh `owod` hub on a private Unix socket, the same hardware service implementation, fixed clock, idle display and virtual Pad. This exercises the simulator event path and in-process command front ends. Physical hardware, window hit testing and executable startup remain outside this case.

Success requires one delivery and one emitted key event, an active display and matching CLI/MCP typed results. A transport conflict requires one delivery, zero emitted events, unchanged retained state and equivalent CLI/MCP errors. The simulator has no returned RPC body. Its observable outcome comes from the owner state and transport. The comparator must reject a synthetic extra effect. The inventory test also rejects an extra command and a missing case.

The session tile cases start a Mux bridge and a real PTY owner with one attached session per client. They use the production Mux save handler, read the visible catalog and inject picker actions for delete and launch. A separate subscriber checks catalog changes and retained session counts. A child process writes a marker to the selected directory so a duplicate launch or split argument is observable. A resolver returns a timeout on the launch after resolving the seed session. The replay waits past the bootstrap retry interval and checks that no second launch attempt or effect occurred. These tests cover the current-folder preset, without native window hit testing or packet loss.

The updater replay uses the terminal as the human surface. Both the scheduled command and the terminal run the same CLI action. Launchd configuration and bootstrap rollback are tested separately with disposable jobs. Each isolated CLI and MCP sequence compares the config revision and retained status. Duplicate enable or disable writes cost zero additional revisions. The check fixture rejects disabled, malformed and overlapping checks, then verifies one worker start and the final failure report. No live builds, launchd jobs or GUI controls are exercised in this replay.

## Adding a product or action

1. Record the exact gesture, service action, payload, initial fixture and owner observables in the ticket. Update inventory and the product manifest. Run the failing test before implementation.
2. Write a replay returning `Result<()>` in the runner or a test module and register `("service.action", check)` in `CASES`. Exercise all human entry points, CLI and MCP with equivalent isolated starting states. Drive production handlers. Observe from an independent Control subscriber or a retained-state read and an effect counter.
3. Compare domain results, error codes, events, retained state and durable effects. Ignore only documented volatile fields. Assert exactly one successful mutation, zero mutations for read-only actions and no duplicate delivery on rejected or timed-out calls. For asynchronous actions wait for completion with a deadline, then check final state including late effects. Include a deliberately divergent observation and show that comparison fails.
4. Attach the revision, commands, fixture, transcripts and unresolved cases to both ticket and PR. Scope every verified claim to the tested intent and conditions.

Swift and other companion repos should export their registered command names in product CI, compare against their own versioned inventory and fail on drift. Run the same scenario in XCTest or the native test framework against a temporary hub. Invoke the actual view action, then use `owo` and `owo mcp` against that same service implementation in equivalent fixtures. Publish the same JSON fields with the ticket evidence. Update Core snapshots after review.

Speak, Macros, and Frame snapshots come from structured `--manifest` dumps. Harness entries are projected from MCP tool names in the pinned Harness MCP tools source inside `OwO-Workshop/owo-harness`. Their source fields identify the reviewed commits. Core CI does not fetch or execute sibling repos. The hardware fixture, site and package tap have separate scope notes in the inventory. The CLI, MCP adapter, broker and SSH transport are infrastructure for the service actions. Review any independent human-facing operation they introduce separately.

## Offline companion comparison

From Core, compare in-repo products with `--monorepo`. Point `--harness` at the canonical Harness checkout. The Harness comparison reads the committed HEAD and ignores uncommitted edits.

```sh
python3 -B scripts/check_companions.py --monorepo --harness ../owo-harness
```

The comparison reads structured AbilityManifest dumps from in-repo products (`--manifest` for Swift, compiled dumps for Print and OSRS) and the pinned Harness MCP tool file. It fails on a different revision, changed action list, or duplicates. Review moved declarations and dynamic registration separately. CI exercises the comparator with fixtures without requiring sibling repositories. When a pin changes, check the declaration diff and rerun the affected product scenarios before updating the full commit and gap notes.

These are historical tests under specific conditions. The comparison itself emits only `declared-only`.

| Product | Evidence and limits |
| --- | --- |
| Speak | [Studio](https://github.com/OwO-Workshop/owo-speak/pull/37) used fixture audio. [Waveform](https://github.com/OwO-Workshop/owo-speak/pull/39) checked native 1× and 2× rendering. [Setup](https://github.com/OwO-Workshop/owo-speak/pull/41) compared Studio, CLI and MCP with simulated permissions. A pending camera request rejected a second request without a second effect. Live audio, macOS approval and video in another app remain unverified. |
| Macros | [Pause](https://github.com/OwO-Workshop/owo-macros/pull/23) used inert input. [Studio](https://github.com/OwO-Workshop/owo-macros/pull/25) followed 15 Control palettes. [UwU reset and trigger](https://github.com/OwO-Workshop/owo-macros/pull/27) preserved a custom binding and produced the same Speak toggle, Tab and Return through Studio, CLI and MCP. [UwU timing](https://github.com/OwO-Workshop/owo-macros/pull/29) replayed 20 ms and 850 ms F13 presses with a single tap assigned. Each release toggled Speak once despite repeated key-down events. Fixture audio and a test executor leave physical key assignments and delivery to another app unverified. |
| Harness | [Broker replay](https://github.com/OwO-Workshop/owo-harness/pull/169) exercised Monitor and reconnect. [Native setup](https://github.com/OwO-Workshop/owo-harness/pull/170) used a sync fixture. [Local HTML](https://github.com/OwO-Workshop/owo-harness/pull/171) used a counting viewer through Core's `ptyd.artifact_open`. Real upgrades and desktop associations remain unverified. |
| Simulator | [Core #266](https://github.com/OwO-Workshop/owo-core/pull/266) checked both flags and owner recovery with a virtual Pad. Physical Pad and firmware behavior require devices. |

### Broker inspection

The inventory's `broker` source covers the two read-only CLI flags and their MCP tools. The terminal is the human surface. No separate graphical action exists for these flags.

```sh
cargo test --locked -p owo-mux --test control_parity live_discovery_and_state -- --nocapture
cargo test --locked -p owo-cli --test rpc_capture_mcp
```

The isolated product registers twice with different schemas and publishes a timestamped projection. The replay compares CLI JSON against both forms of the MCP response and the retained broker entry. The same typed preview call reaches the product once from each adapter. The fixture checks that reads leave published state unchanged and that a removed product disappears. The CLI tests also exercise hidden plugins and invalid filters.
