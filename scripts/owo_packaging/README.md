# owo_packaging

Single owner for OwO `.app` assembly, inside-out codesigning, Designated Requirement checks, and Zone-B1 entitlement lint.

## Seams

- `CodesignAdapter` — real `codesign` / `security` / `openssl` / `xattr` in production; tests inject a mock or PATH shims.
- Product registry — bundle identity, nested children, TCC keys, entitlements, and zone.

## Invariants

- Inside-out order is Frameworks, Helpers, XPCServices, SystemExtensions, then the outer `.app`. Check: `test_mux_signs_nested_pty_before_outer_app` and `test_speak_signs_nested_sysex_before_outer_app`.
- `--sign` appears before `--options runtime`. Check: `scripts/test_codesign_owo.py`.
- Unified DR includes Apple Development OIDs and a parseable `subject.OU`. Check: `test_dr_comment_spoof_fails_closed`.
- Zone B1 rejects `com.apple.security.network.client`. Check: `test_zone_b1_network_client_fails_closed`.
- Zone B1_SYSX requires App Sandbox and the SysEx allowlist. Check: `test_zone_b1_sysx_requires_sandbox_and_allowlist`.
- Bundle trees are `0755`/`0644` with zero symlinks. Check: `test_symlink_in_bundle_fails_closed`.
- Registry identifiers match each product `owo-component.json`. Check: `test_registry_matches_product_manifests`.
