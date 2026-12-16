# Development updates through Control

Use `owo updater status` to see the last result. Run `owo updater check` to retry after fixing an error. The service must be enabled on that Mac. A check that has started runs to completion. Disabling the channel stops new checks.

## What changes

This channel trusts code merged into the official default branches. Enabling it gives those builds the privileges of your local account. It never checks out a pull request or edits a developer checkout. The external worker queries GitHub over HTTPS, pins the returned SHA, fetches it into a temporary repository, and verifies the detached checkout.

| GitHub repository | Installed development target | Build |
| --- | --- | --- |
| OwO-Workshop/owo-core | Control, Mux, updater and Core daemons | Cargo release with the lockfile, Mux development assets and the native app packager |
| OwO-Workshop/owo-speak | Speak and its XPC service | SwiftPM release and the signed app packager |
| OwO-Workshop/owo-macros | Macros | SwiftPM release and the native app packager |

The worker manages a development release under `$OWO_HOME/global/releases/current`, defaulting to `~/.owo` for the root. Standalone app installs, Homebrew casks and hardware firmware are outside this channel. Swift apps are included when installed in the release. A Speak bundle with a camera system extension requires the Xcode release flow and the worker leaves it intact.

The first check builds installed products without a verified revision receipt. Later checks skip matching revisions. Each changed product gets a private copy of the current release. Signing uses `OWO_CODESIGN_IDENTITY`, then `OWO_DEV_CERT`, then `Apple Development`. Choose a compatible signing identity for the whole installation before installing the updater. A missing or locked signing key blocks activation. The worker verifies signatures before atomically switching the release symlink.

## Restarts and recovery

Only services already running from this installation are relaunched. On macOS, `.app` bundle services are relaunched through LaunchServices (`/usr/bin/open -n -g <bundle>`) so updated apps preserve their own macOS TCC permissions (Accessibility, Input Monitoring, Microphone, Speech Recognition, Camera), while non-bundle daemons remain direct child spawns. Core waits for the hub and connected services to register again through Control. The independent PTY host stays up to protect terminal sessions. It loads its staged binary at its next normal start. Active dictation, meetings and macro capture defer affected updates. Use standard development launch flags. Custom socket overrides and duplicate processes can block a restart.

If startup fails, the worker restores the previous pointer and attempts to relaunch the prior processes. A failed revision gets no success receipt and will be retried. Check `owo --discover` for any missing service after a failed restart. If Control itself is unavailable, use the existing daemon start procedure against the retained release. There is no background recovery of Control.

The worker keeps the three latest previous worker-generated releases, plus older ones with active executable paths. It leaves the original development install intact. Look under `global/releases` for `edge-<product>-<revision>-*` and the per-product `.cutting-edge-*` receipts. The service reports the failing phase without publishing raw compiler or Git output.

## Replay

Run `python3 -B scripts/test_cutting_edge.py -v` for offline Git, failure, retry, process rollback and retention tests. After `cargo build --workspace --locked --bins`, run `OWO_TEST_BIN_DIR="${CARGO_TARGET_DIR:-target}/debug" python3 -B scripts/test_cutting_edge.py -v` for the additional real hub restart test. It copies binaries into a temporary home and verifies the socket owner, service registrations and PTY host continuity.
