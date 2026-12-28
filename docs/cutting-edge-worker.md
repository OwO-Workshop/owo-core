# Development updates through Control

Use `owo updater status` to see the last result (including `installed_commits`). Run `owo updater check` to retry after fixing an error. The service must be enabled on that Mac. A check that has started runs to completion under a 25-minute process-group watchdog timeout. Disabling the channel stops new checks.

## What changes

This channel trusts code merged into the official default branches. Enabling it gives those builds the privileges of your local account. It never checks out a pull request or edits a developer checkout. The external worker queries GitHub over HTTPS, pins the returned SHA, fetches it into a temporary repository, and verifies the detached checkout.

| GitHub repository | Installed development target | Build |
| --- | --- | --- |
| OwO-Workshop/owo-core | Control, Mux, Buddy, updater and Core daemons | Cargo release with the lockfile, `scripts/codesign-owo.sh`, monotonic `CFBundleVersion` (`2.0.0.<unix_ts>`), and `scripts/package-owo.py` |
| OwO-Workshop/owo-speak | Speak and its XPC service | SwiftPM release and the signed app packager (`swift/owo-speak/scripts/bundle-app.sh`) |
| OwO-Workshop/owo-macros | Macros | SwiftPM release and the signed app packager (`swift/owo-macros/scripts/bundle-app.sh` with runtime, unified DR, and entitlements) |

### One Canonical Version & Release Layout

Releases are stored under `$OWO_HOME/global/releases/<YYYYMMDDTHHMMSSZ>-<seq>-<sha12>/` (defaulting `OWO_HOME` to `~/.owo`) with a `release.json` manifest and an atomic `releases/current` symlink, serialized across `owo activate`, `owo update`, `owo rollback`, `cutting_edge.py`, `scripts/dev-swap.sh`, and `scripts/install-updater.sh` via `$OWO_HOME/global/releases/.activate.lock`:

- **Canonical CLI & Daemons:** `bin/{owo,owod}`, `libexec/<daemon>` (`owo-ptyd`, `owo-authd`, `owo-buddyd`, `owo-hw-broker`, `owo-stats`, `owo-updater`, `owo-ssh-bridge`), and `share/owo/components/<service_id>.json`. GUI app binaries (`owo-mux`, `owo-buddy-app`, `owo-speak`, `owo-macrosd`) are never hardlinked into `libexec/` and no root-level daemon duplicates are written.
- **One Canonical `.app` Bundle on Disk:** GUI `.app` bundles (`OwO Mux.app`, `OwO Buddy.app`, `OwO Speak.app`, `OwO Macros.app`) are swapped into `/Applications/OwO <Name>.app` (falling back to `~/Applications/` only if `/Applications` is unwritable, never both) by native `owo activate --swap-app` using Darwin `renamex_np(RENAME_SWAP)`, pre-swap Designated Requirement continuity verification (`codesign --verify -R`), and `lsregister -u`/`-f`. Previous bundles are archived as non-`.app` directories under `releases/<id>/apps-archive/` with `.metadata_never_index` so LaunchServices and Spotlight never index stale copies.
- **Homebrew Activation:** `owo activate --from-homebrew` materializes a zero-symlink canonical release under `$OWO_HOME/global/releases/current` using the same `.activate.lock` and `release.json` format.
- **Signing & Entitlements:** `core` signs binaries and bundles via `scripts/codesign-owo.sh` (preferring `Developer ID Application`, then `Apple Development`, stamping unified Dev↔Prod DR and preserving entitlements). `speak` and `macros` sign through `scripts/package-owo.py` (product packagers remain at `swift/owo-speak/scripts/bundle-app.sh` and `swift/owo-macros/scripts/bundle-app.sh`) and are strictly verified without re-signing. A Speak bundle containing `Contents/Library/SystemExtensions` is never replaced.

## Durable State, Logs, Env & Watchdog

- **Watchdog:** `owo-updater` runs the external worker in an isolated process group with a 25-minute timeout (`SIGTERM` -> grace -> `SIGKILL`) and records `timed_out: true` on expiry.
- **Durable State:** `$OWO_HOME/global/updater-state.json` (`0600`, atomic rename) persists the latest worker report across daemon reloads.
- **Persistent Build Logs:** `$OWO_HOME/global/logs/updater/build-*.log` (`0600`) retains the 5 most recent worker build logs (including failures) and surfaces `log_path` in `updater:status`.
- **Persisted Env:** `scripts/install-updater.sh` persists the resolved environment into `$OWO_HOME/global/updater-env.json` (`0600`), which `owo-updater` loads before spawning the worker.

## Restarts and recovery

Only services already running from managed releases or canonical `/Applications/` are relaunched. On macOS, `.app` bundle services are relaunched through LaunchServices (`/usr/bin/open -n -g <bundle>`) so updated apps preserve macOS TCC permissions, while `OWO_LAUNCHCTL=forbid` and `OWO_APP_LAUNCH=forbid` fail closed in CI and tests. Core verifies a fresh `(hub_pid, hub_epoch)` after `owod` restarts, waits for `buddy` registration before opening `OwO Buddy.app`, accepts canonical `--socket $OWO_HOME/global/run/owod.sock` on LaunchAgent daemons, treats `OwO Speak` `state == "error"` as safe to restart, and auto-restarts `owo-ptyd` only when 0 live PTY sessions exist.

If startup fails, the worker restores the previous release pointer, restores any archived `.app` bundles, and relaunches prior processes. `owo rollback` reads `release.json` (`previous_release_id` and chronological creation order) alongside `db-versions.json` to select the true prior release. The worker retains the 3 newest previous cutting-edge releases plus any release with active processes.

## Replay

Run `python3 -B scripts/test_cutting_edge.py -v`, `python3 -B scripts/test_updater_install.py -v`, `cargo test -p owo-updater --locked`, and `cargo test -p owo-cli --test activate_single_version --locked`.
